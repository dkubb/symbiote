//! Durable on-disk persistence implementations for `Session` crash recovery.

use core::hash::{BuildHasher as _, Hash};
use std::collections::hash_map::RandomState;
use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use symbiote_context::{
    Context, ContextError, ContextId, ContextItemBytes, ContextStore, MAX_CONTEXT_STORE_ENTRIES,
    MAX_CONTEXT_TOTAL_BYTES,
};
use symbiote_event_log::{Accepted, CausalDepth, DEFAULT_MAX_EVENTS, EventId, EventLog, Proposal};
use symbiote_kernel::{Fact, JobId};
use symbiote_petri::GuardTag;

use crate::domain::{JobReportSeq, LogTailHealth, WorkerReportDigest};
use crate::event_store::{
    AcceptedReportMetadata, ContextStoreSink, EventLogSnapshot, EventLogStore,
    ExpansionProposalIdentity, MAX_REJECTED_EVENTS, MAX_REJECTED_REASON_TOTAL_BYTES, StoreError,
    advance_cursor, bound_rejected_reason, check_rejected_bounds,
};

/// File name of the append-only JSONL `EventLog` inside a `Session` directory.
pub const EVENT_LOG_FILE_NAME: &str = "event_log.jsonl";

/// File name of the atomic JSON `ContextStore` snapshot inside a `Session` directory.
pub const CONTEXTS_FILE_NAME: &str = "contexts.json";

/// File name of the append-only JSONL `ContextStore` log inside a `Session` directory.
pub const CONTEXT_LOG_FILE_NAME: &str = "contexts.jsonl";

/// Maximum permitted serialized line length (in bytes, including `\n`) in `event_log.jsonl`.
pub const MAX_EVENT_LOG_LINE_BYTES: usize = 4 * 1024 * 1024;

/// Worst-case JSON string escape expansion per raw UTF-8 byte (`\u00XX` = 6 bytes).
const MAX_JSON_ESCAPE_EXPANSION: usize = 6;

/// Worst-case JSON wrapper and item delimiter overhead for one `contexts.jsonl` entry line.
const MAX_CONTEXT_LOG_OVERHEAD_BYTES: usize = 128 + symbiote_context::MAX_CONTEXT_ITEMS * 3;

/// Maximum permitted serialized line length (in bytes, including `\n`) in `contexts.jsonl`.
///
/// Sized to `16 MiB` so every [`Context<String>`] admitted under
/// [`MAX_CONTEXT_TOTAL_BYTES`] (`2 MiB`) fits even under worst-case `6x` JSON
/// control-character escaping (`\u0000`).
pub const MAX_CONTEXT_LOG_LINE_BYTES: usize = 16 * 1024 * 1024;

const _: () = assert!(
    MAX_CONTEXT_LOG_LINE_BYTES
        >= MAX_CONTEXT_TOTAL_BYTES * MAX_JSON_ESCAPE_EXPANSION + MAX_CONTEXT_LOG_OVERHEAD_BYTES
);

/// Maximum permitted stored [`Context`] entry count in `contexts.jsonl`.
pub const MAX_CONTEXT_LOG_ENTRIES: usize = MAX_CONTEXT_STORE_ENTRIES;

const _: () = assert!(MAX_CONTEXT_LOG_ENTRIES == DEFAULT_MAX_EVENTS + 1);

/// Maximum permitted total JSONL record count (entries plus watermarks) in `contexts.jsonl`.
pub const MAX_CONTEXT_LOG_LINES: usize = MAX_CONTEXT_LOG_ENTRIES * 2;

/// Maximum permitted serialized file size (in bytes) for `contexts.json`.
pub const MAX_CONTEXTS_FILE_BYTES: usize = 64 * 1024 * 1024;

/// Maximum permitted JSON container nesting depth for persisted records (safely below `serde_json`'s 128 limit).
pub const MAX_JSON_NESTING_DEPTH: usize = 100;

static TMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct WorkerReportDigestWire {
    high: u64,
    low: u64,
}

impl From<WorkerReportDigest> for WorkerReportDigestWire {
    fn from(digest: WorkerReportDigest) -> Self {
        Self { high: digest.high(), low: digest.low() }
    }
}

impl From<WorkerReportDigestWire> for WorkerReportDigest {
    fn from(wire: WorkerReportDigestWire) -> Self {
        Self::from_parts(wire.high, wire.low)
    }
}

#[derive(serde::Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum EventLogLineRef<'a> {
    Accepted {
        event: &'a Accepted<Fact>,
        #[serde(skip_serializing_if = "Option::is_none")]
        report_digest: Option<WorkerReportDigestWire>,
        #[serde(skip_serializing_if = "Option::is_none")]
        expansion_identity: Option<&'a ExpansionProposalIdentity>,
        #[serde(skip_serializing_if = "Option::is_none")]
        succeeded_outcome: Option<GuardTag>,
        #[serde(skip_serializing_if = "Option::is_none")]
        job_report_cursor: Option<(JobId, JobReportSeq)>,
    },
    Rejected {
        id: EventId,
        reason: &'a str,
        #[serde(skip_serializing_if = "Option::is_none")]
        job_report_cursor: Option<(JobId, JobReportSeq)>,
    },
    ReportCursor {
        job: JobId,
        next_expected: JobReportSeq,
    },
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct AcceptedFactWire {
    id: EventId,
    payload: Fact,
    depth: CausalDepth,
}

#[derive(serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum EventLogLine {
    Accepted {
        event: AcceptedFactWire,
        #[serde(default)]
        report_digest: Option<WorkerReportDigestWire>,
        #[serde(default)]
        expansion_identity: Option<ExpansionProposalIdentity>,
        #[serde(default)]
        succeeded_outcome: Option<GuardTag>,
        #[serde(default)]
        job_report_cursor: Option<(JobId, JobReportSeq)>,
    },
    Rejected {
        id: EventId,
        reason: String,
        #[serde(default)]
        job_report_cursor: Option<(JobId, JobReportSeq)>,
    },
    ReportCursor {
        job: JobId,
        next_expected: JobReportSeq,
    },
}

struct ReplayedLog {
    causal_log: EventLog<Fact>,
    rejected: Vec<(EventId, String)>,
    rejected_reason_bytes: usize,
    accepted_metadata: BTreeMap<EventId, AcceptedReportMetadata>,
    job_report_cursors: BTreeMap<JobId, JobReportSeq>,
    committed_len: u64,
    tail_health: LogTailHealth,
}

impl ReplayedLog {
    const fn empty() -> Self {
        Self {
            causal_log: EventLog::new(),
            rejected: Vec::new(),
            rejected_reason_bytes: 0,
            accepted_metadata: BTreeMap::new(),
            job_report_cursors: BTreeMap::new(),
            committed_len: 0,
            tail_health: LogTailHealth::Clean,
        }
    }
}

/// Durable append-only JSONL [`EventLogStore`] backed by `<session_dir>/event_log.jsonl`.
///
/// Holds an exclusive OS file lock for its lifetime so concurrent writers to
/// the same `Session` directory fail closed. Every persisted [`Accepted`]
/// [`Fact`] or rejected [`EventId`] is written as a single newline-terminated
/// tagged JSON line and flushed via [`File::sync_data`] before the validated
/// in-memory mirror updates.
#[derive(Debug)]
pub struct FileEventLogStore {
    dir: PathBuf,
    path: PathBuf,
    file: LockedFile,
    committed_len: u64,
    poisoned_reason: Option<String>,
    max_line_bytes: usize,
    max_rejected_events: usize,
    max_rejected_reason_bytes: usize,
    causal_log: EventLog<Fact>,
    rejected: Vec<(EventId, String)>,
    rejected_reason_bytes: usize,
    accepted_metadata: BTreeMap<EventId, AcceptedReportMetadata>,
    job_report_cursors: BTreeMap<JobId, JobReportSeq>,
}

impl FileEventLogStore {
    /// Open or initialize a durable [`FileEventLogStore`] inside `dir`.
    ///
    /// Creates `dir` when absent, opens `event_log.jsonl` in read/append mode,
    /// acquires an exclusive non-blocking OS file lock, and replays/validates
    /// all existing lines (failing closed on lock contention, malformed JSON,
    /// unknown fields, truncated trailing lines, duplicate [`EventId`]s, broken
    /// causality, or mismatched [`CausalDepth`]).
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Backend`] when `dir` is invalid, another active
    /// writer holds the lock, I/O fails, or existing log content fails validation.
    pub fn open(dir: impl AsRef<Path>) -> Result<Self, StoreError> {
        let dir = dir.as_ref().to_path_buf();
        ensure_session_dir(&dir)?;
        let canonical_dir = canonicalize_session_dir(&dir)?;
        let path = dir.join(EVENT_LOG_FILE_NAME);
        let lock_path = canonical_dir.join(EVENT_LOG_FILE_NAME);
        let mut file = LockedFile::open_or_create_locked(&lock_path, "open event log")?;
        sync_dir(&canonical_dir)?;
        let replayed = parse_event_log_reader_with_policy(
            BufReader::new(file.as_file()),
            &path,
            EventLogReplayLimits {
                line_bytes: MAX_EVENT_LOG_LINE_BYTES,
                rejected_events: MAX_REJECTED_EVENTS,
                rejected_reason_bytes: MAX_REJECTED_REASON_TOTAL_BYTES,
            },
            TrailingLinePolicy::IgnoreIncomplete,
        )?;
        if replayed.tail_health.is_torn() {
            file.as_file_mut()
                .set_len(replayed.committed_len)
                .and_then(|()| file.as_file_mut().sync_data())
                .map_err(|err| {
                    io_backend_error("truncate incomplete trailing event log line", &path, &err)
                })?;
        }

        Ok(Self::from_locked_replayed(dir, path, file, replayed))
    }

    fn from_locked_replayed(
        dir: PathBuf,
        path: PathBuf,
        file: LockedFile,
        replayed: ReplayedLog,
    ) -> Self {
        Self {
            dir,
            path,
            file,
            committed_len: replayed.committed_len,
            poisoned_reason: None,
            max_line_bytes: MAX_EVENT_LOG_LINE_BYTES,
            max_rejected_events: MAX_REJECTED_EVENTS,
            max_rejected_reason_bytes: MAX_REJECTED_REASON_TOTAL_BYTES,
            causal_log: replayed.causal_log,
            rejected: replayed.rejected,
            rejected_reason_bytes: replayed.rejected_reason_bytes,
            accepted_metadata: replayed.accepted_metadata,
            job_report_cursors: replayed.job_report_cursors,
        }
    }

    /// Read and validate `<dir>/event_log.jsonl` without acquiring the exclusive
    /// writer lock, enabling live read-only observability while a `Session` runs.
    ///
    /// Complete newline-terminated lines undergo the exact same causal, depth,
    /// duplicate, and size checks as [`Self::open`].
    ///
    /// # Eventual Consistency
    ///
    /// This lock-free reader is strictly for live observability and status
    /// inspection, never for durable recovery or write authority. Because an
    /// active writer appends via `write_all` followed by `sync_data` (rolling
    /// back on I/O failure), a concurrent reader may observe a freshly appended
    /// newline-terminated line before `sync_data` finishes. An incomplete
    /// trailing line without a terminating newline (observed mid-flush) is
    /// ignored rather than treated as corruption.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Backend`] when `dir` is invalid or missing,
    /// `event_log.jsonl` does not exist or cannot be read, or any complete line
    /// fails validation.
    pub fn load_snapshot_readonly(dir: impl AsRef<Path>) -> Result<EventLogSnapshot, StoreError> {
        Self::load_snapshot_readonly_with_health(dir).map(|(snapshot, _)| snapshot)
    }

    /// Read and validate `<dir>/event_log.jsonl` without acquiring the exclusive
    /// writer lock, returning both the [`EventLogSnapshot`] and [`LogTailHealth`].
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Backend`] when `dir` is invalid or missing,
    /// `event_log.jsonl` does not exist or cannot be read, or any complete line
    /// fails validation.
    pub fn load_snapshot_readonly_with_health(
        dir: impl AsRef<Path>,
    ) -> Result<(EventLogSnapshot, LogTailHealth), StoreError> {
        let dir = dir.as_ref();
        ensure_existing_session_dir(dir)?;
        let path = dir.join(EVENT_LOG_FILE_NAME);
        let file = File::open(&path)
            .map_err(|err| io_backend_error("open event log read-only", &path, &err))?;
        let replayed = parse_event_log_reader_with_policy(
            BufReader::new(&file),
            &path,
            EventLogReplayLimits {
                line_bytes: MAX_EVENT_LOG_LINE_BYTES,
                rejected_events: MAX_REJECTED_EVENTS,
                rejected_reason_bytes: MAX_REJECTED_REASON_TOTAL_BYTES,
            },
            TrailingLinePolicy::IgnoreIncomplete,
        )?;
        Ok((
            EventLogSnapshot {
                accepted: replayed.causal_log.accepted().to_vec(),
                rejected: replayed.rejected.into_iter().map(|(id, _)| id).collect(),
            },
            replayed.tail_health,
        ))
    }

    fn ensure_not_poisoned(&self) -> Result<(), StoreError> {
        if let Some(reason) = &self.poisoned_reason {
            return Err(StoreError::Backend(format!("event log store is poisoned: {reason}")));
        }
        Ok(())
    }

    fn append_with_op(
        &mut self,
        expected_len: usize,
        write_op: impl FnOnce(&mut File) -> io::Result<()>,
    ) -> Result<(), StoreError> {
        match append_with_rollback(
            self.file.as_file_mut(),
            self.committed_len,
            &self.path,
            write_op,
        ) {
            Ok(()) => {
                self.committed_len = self
                    .committed_len
                    .saturating_add(u64::try_from(expected_len).unwrap_or(u64::MAX));
                Ok(())
            }
            Err(AppendRollbackError::RolledBack(err)) => Err(err),
            Err(AppendRollbackError::Poisoned(err)) => {
                self.poisoned_reason = Some(err.to_string());
                Err(err)
            }
        }
    }

    /// Borrow the owning `Session` directory path.
    #[inline]
    #[must_use]
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Borrow the full path to `event_log.jsonl`.
    #[inline]
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Borrow all durably persisted [`Accepted`] [`Fact`]s in append order.
    #[inline]
    #[must_use]
    pub fn accepted(&self) -> &[Accepted<Fact>] {
        self.causal_log.accepted()
    }

    /// Borrow all durably persisted `(EventId, reason)` refusal pairs in append order.
    #[inline]
    #[must_use]
    pub fn rejected_reasons(&self) -> &[(EventId, String)] {
        &self.rejected
    }

    /// Return `true` when zero accepted or rejected events have been persisted.
    #[inline]
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.causal_log.is_empty() && self.rejected.is_empty()
    }

    /// Return `true` when a failed write rollback poisoned this store against further mutations.
    #[inline]
    #[must_use]
    pub const fn is_poisoned(&self) -> bool {
        self.poisoned_reason.is_some()
    }
}

impl EventLogStore for FileEventLogStore {
    fn load_snapshot(&self) -> Result<EventLogSnapshot, StoreError> {
        Ok(EventLogSnapshot {
            accepted: self.causal_log.accepted().to_vec(),
            rejected: self.rejected.iter().map(|(id, _)| *id).collect(),
        })
    }

    fn persist_accepted(&mut self, event: &Accepted<Fact>) -> Result<(), StoreError> {
        self.persist_accepted_with_metadata(event, &AcceptedReportMetadata::default())
    }

    fn persist_accepted_with_metadata(
        &mut self,
        event: &Accepted<Fact>,
        metadata: &AcceptedReportMetadata,
    ) -> Result<(), StoreError> {
        self.ensure_not_poisoned()?;
        let id = event.id();
        if self.causal_log.contains_accepted(id) || self.causal_log.contains_rejected(id) {
            return Err(StoreError::DuplicateEvent(id));
        }
        let expected_depth = event.depth();
        let path = &self.path;
        let max_line_bytes = self.max_line_bytes;
        let file = &mut self.file;
        let committed_len = &mut self.committed_len;
        let poisoned_reason = &mut self.poisoned_reason;
        match self.causal_log.admit_with_persist(
            Proposal::new(id, event.payload().clone()),
            |_, _| Ok::<(), core::convert::Infallible>(()),
            |decision| match decision {
                Ok(validated) => {
                    if validated.depth() != expected_depth {
                        return Err(StoreError::Backend(format!(
                            "causal depth mismatch for {id} in `{}`: expected {}, got {expected_depth}",
                            path.display(),
                            validated.depth(),
                        )));
                    }
                    let line = encode_jsonl_line(
                        &EventLogLineRef::Accepted {
                            event,
                            report_digest: metadata.report_digest.map(WorkerReportDigestWire::from),
                            expansion_identity: metadata.expansion_identity.as_ref(),
                            succeeded_outcome: metadata.succeeded_outcome,
                            job_report_cursor: metadata.job_report_cursor,
                        },
                        max_line_bytes,
                    )?;
                    append_file_bytes(file, committed_len, poisoned_reason, path, &line)
                }
                Err((_, refusal)) => Err(StoreError::Backend(format!(
                    "invalid causal event {id} in `{}`: {refusal}",
                    path.display(),
                ))),
            },
        )? {
            Ok(_) => {
                if !metadata.is_empty() {
                    drop(self.accepted_metadata.insert(id, metadata.clone()));
                }
                if let Some((job, next_expected)) = metadata.job_report_cursor {
                    advance_cursor(&mut self.job_report_cursors, job, next_expected);
                }
                Ok(())
            }
            Err(refusal) => Err(StoreError::Backend(format!(
                "invalid causal event {id} in `{}`: {refusal}",
                path.display(),
            ))),
        }
    }

    fn accepted_report_metadata(&self, event_id: EventId) -> Option<AcceptedReportMetadata> {
        self.accepted_metadata.get(&event_id).cloned()
    }

    fn persist_rejected(&mut self, id: EventId, reason: &str) -> Result<(), StoreError> {
        self.persist_rejected_with_cursor(id, reason, None)
    }

    fn persist_rejected_with_cursor(
        &mut self,
        id: EventId,
        reason: &str,
        cursor: Option<(JobId, JobReportSeq)>,
    ) -> Result<(), StoreError> {
        self.ensure_not_poisoned()?;
        if self.causal_log.contains_accepted(id) {
            return Err(StoreError::DuplicateEvent(id));
        }
        if self.causal_log.contains_rejected(id) {
            if let Some((job, next_expected)) = cursor {
                return self.persist_job_report_cursor(job, next_expected);
            }
            return Ok(());
        }
        let prebounded_reason = bound_rejected_reason(reason);
        let (bounded_reason, line) =
            encode_rejected_line_bounded(id, prebounded_reason, cursor, self.max_line_bytes)?;
        let next_reason_bytes = check_rejected_bounds(
            self.rejected.len(),
            self.rejected_reason_bytes,
            bounded_reason.len(),
            self.max_rejected_events,
            self.max_rejected_reason_bytes,
        )?;
        self.append_with_op(line.len(), |file| {
            file.write_all(&line).and_then(|()| file.sync_data())
        })?;
        let _ = self.causal_log.record_rejected(id);
        self.rejected.push((id, bounded_reason));
        self.rejected_reason_bytes = next_reason_bytes;
        if let Some((job, next_expected)) = cursor {
            advance_cursor(&mut self.job_report_cursors, job, next_expected);
        }
        Ok(())
    }

    fn persist_job_report_cursor(
        &mut self,
        job: JobId,
        next_expected: JobReportSeq,
    ) -> Result<(), StoreError> {
        self.ensure_not_poisoned()?;
        if self.job_report_cursors.get(&job).is_some_and(|&cur| cur >= next_expected) {
            return Ok(());
        }
        let line = encode_jsonl_line(
            &EventLogLineRef::ReportCursor { job, next_expected },
            self.max_line_bytes,
        )?;
        self.append_with_op(line.len(), |file| {
            file.write_all(&line).and_then(|()| file.sync_data())
        })?;
        advance_cursor(&mut self.job_report_cursors, job, next_expected);
        Ok(())
    }

    fn job_report_cursors(&self) -> BTreeMap<JobId, JobReportSeq> {
        self.job_report_cursors.clone()
    }
}

fn append_file_bytes(
    file: &mut LockedFile,
    committed_len: &mut u64,
    poisoned_reason: &mut Option<String>,
    path: &Path,
    line: &[u8],
) -> Result<(), StoreError> {
    match append_with_rollback(file.as_file_mut(), *committed_len, path, |f| {
        f.write_all(line).and_then(|()| f.sync_data())
    }) {
        Ok(()) => {
            *committed_len =
                committed_len.saturating_add(u64::try_from(line.len()).unwrap_or(u64::MAX));
            Ok(())
        }
        Err(AppendRollbackError::RolledBack(err)) => Err(err),
        Err(AppendRollbackError::Poisoned(err)) => {
            *poisoned_reason = Some(err.to_string());
            Err(err)
        }
    }
}

fn io_backend_error(operation: &str, path: &Path, err: &io::Error) -> StoreError {
    StoreError::Backend(format!("failed to {operation} `{}`: {err}", path.display()))
}

const MAX_LOCK_IDENTITY_ATTEMPTS: usize = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PathIdentityCheck {
    Matches,
    #[cfg(unix)]
    Missing,
    #[cfg(unix)]
    Mismatch,
}

#[cfg(unix)]
fn locked_file_identity_check(
    fd_meta: io::Result<fs::Metadata>,
    path_meta: io::Result<fs::Metadata>,
    path: &Path,
) -> Result<PathIdentityCheck, StoreError> {
    use std::os::unix::fs::MetadataExt as _;

    let fd_meta = fd_meta.map_err(|err| io_backend_error("verify locked file", path, &err))?;
    match path_meta {
        Ok(path_meta) => {
            if (fd_meta.dev(), fd_meta.ino()) == (path_meta.dev(), path_meta.ino()) {
                Ok(PathIdentityCheck::Matches)
            } else {
                Ok(PathIdentityCheck::Mismatch)
            }
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(PathIdentityCheck::Missing),
        Err(err) => Err(io_backend_error("verify locked file path", path, &err)),
    }
}

#[cfg(unix)]
fn locked_file_path_identity(file: &File, path: &Path) -> Result<PathIdentityCheck, StoreError> {
    locked_file_identity_check(file.metadata(), fs::symlink_metadata(path), path)
}

#[cfg(not(unix))]
const fn locked_file_path_identity(
    _file: &File,
    _path: &Path,
) -> Result<PathIdentityCheck, StoreError> {
    Ok(PathIdentityCheck::Matches)
}

fn locked_file_matches_path(file: &File, path: &Path) -> Result<bool, StoreError> {
    Ok(locked_file_path_identity(file, path)? == PathIdentityCheck::Matches)
}

#[cfg(unix)]
#[expect(
    clippy::too_many_arguments,
    reason = "internal helper coordinates anchor, paths, checks, and rollback callbacks"
)]
fn finalize_published_locked_file_with<R, S>(
    dir_anchor: &DirAnchor,
    parent_dir: &Path,
    locked: LockedFile,
    dir_check: Result<(), StoreError>,
    file_check: Result<PathIdentityCheck, StoreError>,
    path: &Path,
    op: &str,
    remove_fn: &mut R,
    sync_dir_fn: &mut S,
) -> Result<LockedFile, StoreError>
where
    R: FnMut(&Path) -> io::Result<()>,
    S: FnMut(&DirAnchor, &Path) -> Result<(), StoreError>,
{
    if let Err(err) = dir_check {
        return Err(rollback_published_log_error(
            dir_anchor,
            parent_dir,
            locked.as_file(),
            path,
            err,
            remove_fn,
            sync_dir_fn,
        ));
    }
    match file_check {
        Ok(PathIdentityCheck::Matches) => Ok(locked),
        Ok(PathIdentityCheck::Missing | PathIdentityCheck::Mismatch) => {
            Err(StoreError::Backend(format!(
                "failed to {op} `{}`: published destination identity does not match locked descriptor",
                path.display()
            )))
        }
        Err(err) => Err(rollback_published_log_error(
            dir_anchor,
            parent_dir,
            locked.as_file(),
            path,
            err,
            remove_fn,
            sync_dir_fn,
        )),
    }
}

#[cfg(not(unix))]
#[expect(
    clippy::too_many_arguments,
    reason = "matches Unix helper signature for cross-platform callers"
)]
fn finalize_published_locked_file_with<R, S>(
    dir_anchor: &DirAnchor,
    parent_dir: &Path,
    locked: LockedFile,
    dir_check: Result<(), StoreError>,
    file_check: Result<PathIdentityCheck, StoreError>,
    path: &Path,
    _op: &str,
    remove_fn: &mut R,
    sync_dir_fn: &mut S,
) -> Result<LockedFile, StoreError>
where
    R: FnMut(&Path) -> io::Result<()>,
    S: FnMut(&DirAnchor, &Path) -> Result<(), StoreError>,
{
    if let Err(err) = dir_check {
        return Err(rollback_published_log_error(
            dir_anchor,
            parent_dir,
            locked.as_file(),
            path,
            err,
            remove_fn,
            sync_dir_fn,
        ));
    }
    match file_check {
        Ok(PathIdentityCheck::Matches) => Ok(locked),
        Err(err) => Err(rollback_published_log_error(
            dir_anchor,
            parent_dir,
            locked.as_file(),
            path,
            err,
            remove_fn,
            sync_dir_fn,
        )),
    }
}

fn remove_owned_locked_file_for_check<R>(
    check: Result<PathIdentityCheck, StoreError>,
    path: &Path,
    remove_fn: &mut R,
) -> Result<bool, StoreError>
where
    R: FnMut(&Path) -> io::Result<()>,
{
    match check {
        Ok(PathIdentityCheck::Matches) => {
            remove_file_ignoring_not_found_with(path, remove_fn)
                .map_err(|err| io_backend_error("roll back newly created log", path, &err))?;
            Ok(true)
        }
        #[cfg(unix)]
        Ok(PathIdentityCheck::Missing) => Ok(false),
        #[cfg(unix)]
        Ok(PathIdentityCheck::Mismatch) => Err(StoreError::Backend(format!(
            "refused to roll back replaced log `{}`",
            path.display()
        ))),
        Err(err) => Err(err),
    }
}

fn remove_owned_locked_file_with<R>(
    file: &File,
    path: &Path,
    remove_fn: &mut R,
) -> Result<bool, StoreError>
where
    R: FnMut(&Path) -> io::Result<()>,
{
    remove_owned_locked_file_for_check(locked_file_path_identity(file, path), path, remove_fn)
}

fn remove_owned_locked_file_in_dir_with<R>(
    dir_anchor: &DirAnchor,
    dir: &Path,
    file: &File,
    path: &Path,
    remove_fn: &mut R,
) -> Result<bool, StoreError>
where
    R: FnMut(&Path) -> io::Result<()>,
{
    if let Err(err) = dir_anchor.ensure_matches(dir) {
        return Err(StoreError::Backend(format!("{err}; refused to unlink logs")));
    }
    remove_owned_locked_file_with(file, path, remove_fn)
}

#[cfg(unix)]
fn ensure_locked_file_still_at_path_for_check(
    check: Result<PathIdentityCheck, StoreError>,
    path: &Path,
) -> Result<(), StoreError> {
    match check {
        Ok(PathIdentityCheck::Matches) => Ok(()),
        Ok(PathIdentityCheck::Missing | PathIdentityCheck::Mismatch) => Err(StoreError::Backend(
            format!("session log `{}` was unlinked or replaced", path.display()),
        )),
        Err(err) => Err(err),
    }
}

#[cfg(unix)]
fn ensure_locked_file_still_at_path(file: &File, path: &Path) -> Result<(), StoreError> {
    ensure_locked_file_still_at_path_for_check(locked_file_path_identity(file, path), path)
}

#[cfg(not(unix))]
const fn ensure_locked_file_still_at_path(_file: &File, _path: &Path) -> Result<(), StoreError> {
    Ok(())
}

#[cfg(unix)]
fn ensure_dir_identity_matches(
    check: Result<PathIdentityCheck, StoreError>,
    dir: &Path,
) -> Result<(), StoreError> {
    match check {
        Ok(PathIdentityCheck::Matches) => Ok(()),
        Ok(PathIdentityCheck::Missing | PathIdentityCheck::Mismatch) => Err(StoreError::Backend(
            format!("session directory `{}` was removed or replaced", dir.display()),
        )),
        Err(err) => Err(err),
    }
}

#[cfg(unix)]
fn dir_identity_check(
    expected: (u64, u64),
    path_meta: io::Result<fs::Metadata>,
    dir: &Path,
) -> Result<PathIdentityCheck, StoreError> {
    use std::os::unix::fs::MetadataExt as _;

    match path_meta {
        Ok(meta) if (meta.dev(), meta.ino()) == expected => Ok(PathIdentityCheck::Matches),
        Ok(_) => Ok(PathIdentityCheck::Mismatch),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(PathIdentityCheck::Missing),
        Err(err) => Err(io_backend_error("verify session directory", dir, &err)),
    }
}

#[cfg(unix)]
#[derive(Debug)]
struct DirAnchor {
    handle: File,
    dev: u64,
    ino: u64,
}

#[cfg(unix)]
impl DirAnchor {
    fn open_with<'a, O, M>(dir: &'a Path, open_fn: O, meta_fn: M) -> Result<Self, StoreError>
    where
        O: FnOnce(&'a Path) -> io::Result<File>,
        M: FnOnce(&File) -> io::Result<fs::Metadata>,
    {
        use std::os::unix::fs::MetadataExt as _;

        let handle =
            open_fn(dir).map_err(|err| io_backend_error("open session directory", dir, &err))?;
        let meta = meta_fn(&handle)
            .map_err(|err| io_backend_error("inspect session directory", dir, &err))?;
        Ok(Self { handle, dev: meta.dev(), ino: meta.ino() })
    }

    fn open(dir: &Path) -> Result<Self, StoreError> {
        Self::open_with(dir, File::open, File::metadata)
    }

    fn ensure_matches(&self, dir: &Path) -> Result<(), StoreError> {
        ensure_dir_identity_matches(
            dir_identity_check((self.dev, self.ino), fs::symlink_metadata(dir), dir),
            dir,
        )
    }

    fn sync_all_with<F>(&self, dir: &Path, sync_fn: F) -> Result<(), StoreError>
    where
        F: FnOnce(&File) -> io::Result<()>,
    {
        sync_fn(&self.handle).map_err(|err| io_backend_error("sync directory", dir, &err))
    }

    fn sync_all(&self, dir: &Path) -> Result<(), StoreError> {
        self.sync_all_with(dir, File::sync_all)
    }
}

#[cfg(not(unix))]
#[derive(Debug)]
struct DirAnchor;

#[cfg(not(unix))]
impl DirAnchor {
    const fn open(_dir: &Path) -> Result<Self, StoreError> {
        Ok(Self)
    }

    const fn ensure_matches(&self, _dir: &Path) -> Result<(), StoreError> {
        Ok(())
    }

    const fn sync_all(&self, _dir: &Path) -> Result<(), StoreError> {
        Ok(())
    }
}

fn canonicalize_session_dir(dir: &Path) -> Result<PathBuf, StoreError> {
    fs::canonicalize(dir)
        .map_err(|err| io_backend_error("canonicalize session directory", dir, &err))
}

fn canonicalize_and_anchor_dir_with<A>(
    dir: &Path,
    anchor_fn: A,
) -> Result<(PathBuf, DirAnchor), StoreError>
where
    A: FnOnce(&Path) -> Result<DirAnchor, StoreError>,
{
    let canonical_dir = canonicalize_session_dir(dir)?;
    let dir_anchor = anchor_fn(&canonical_dir)?;
    Ok((canonical_dir, dir_anchor))
}

fn canonicalize_and_anchor_dir(dir: &Path) -> Result<(PathBuf, DirAnchor), StoreError> {
    canonicalize_and_anchor_dir_with(dir, DirAnchor::open)
}

fn remove_path(path: &Path) -> io::Result<()> {
    fs::remove_file(path)
}

fn hard_link_path(src: &Path, dst: &Path) -> io::Result<()> {
    fs::hard_link(src, dst)
}

fn remove_file_ignoring_not_found_with<R>(path: &Path, mut remove_fn: R) -> io::Result<()>
where
    R: FnMut(&Path) -> io::Result<()>,
{
    match remove_fn(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

fn attach_cleanup_error(
    primary: &StoreError,
    label: &str,
    path: &Path,
    err: &io::Error,
) -> StoreError {
    StoreError::Backend(format!("{primary}; failed to {label} `{}`: {err}", path.display()))
}

struct MaterializedLogPair {
    event_file: LockedFile,
    context_file: LockedFile,
    created_event: bool,
    created_context: bool,
}

impl MaterializedLogPair {
    fn verify_identities(
        &self,
        dir_anchor: &DirAnchor,
        dir: &Path,
        event_path: &Path,
        context_path: &Path,
    ) -> Result<(), StoreError> {
        dir_anchor.ensure_matches(dir)?;
        ensure_locked_file_still_at_path(self.event_file.as_file(), event_path)?;
        ensure_locked_file_still_at_path(self.context_file.as_file(), context_path)?;
        Ok(())
    }

    fn rollback_created_with<R, S>(
        &self,
        dir_anchor: &DirAnchor,
        dir: &Path,
        event_path: &Path,
        context_path: &Path,
        mut remove_fn: R,
        mut sync_dir_fn: S,
    ) -> Result<(), String>
    where
        R: FnMut(&Path) -> io::Result<()>,
        S: FnMut(&DirAnchor, &Path) -> Result<(), StoreError>,
    {
        if !self.created_event && !self.created_context {
            return Ok(());
        }
        let mut failures = Vec::new();
        let mut unlinked_any = false;
        if self.created_event {
            match remove_owned_locked_file_in_dir_with(
                dir_anchor,
                dir,
                self.event_file.as_file(),
                event_path,
                &mut remove_fn,
            ) {
                Ok(removed) => unlinked_any |= removed,
                Err(err) => failures.push(err.to_string()),
            }
        }
        if self.created_context {
            match remove_owned_locked_file_in_dir_with(
                dir_anchor,
                dir,
                self.context_file.as_file(),
                context_path,
                &mut remove_fn,
            ) {
                Ok(removed) => unlinked_any |= removed,
                Err(err) => failures.push(err.to_string()),
            }
        }
        if unlinked_any && let Err(err) = sync_dir_fn(dir_anchor, dir) {
            failures.push(format!("sync directory: {err}"));
        }
        if failures.is_empty() { Ok(()) } else { Err(failures.join("; ")) }
    }
}

fn rollback_pair_error<R, S>(
    pair: &MaterializedLogPair,
    dir_anchor: &DirAnchor,
    spec: &PairMaterializeSpec<'_>,
    primary: StoreError,
    remove_fn: R,
    sync_dir_fn: S,
) -> StoreError
where
    R: FnMut(&Path) -> io::Result<()>,
    S: FnMut(&DirAnchor, &Path) -> Result<(), StoreError>,
{
    match pair.rollback_created_with(
        dir_anchor,
        spec.dir,
        spec.event_path,
        spec.context_path,
        remove_fn,
        sync_dir_fn,
    ) {
        Ok(()) => primary,
        Err(cleanup_err) => {
            StoreError::Backend(format!("{primary}; failed to roll back logs: {cleanup_err}"))
        }
    }
}

fn rollback_single_event_error<R, S>(
    dir_anchor: &DirAnchor,
    dir: &Path,
    event_file: &File,
    event_path: &Path,
    primary: StoreError,
    remove_fn: &mut R,
    sync_dir_fn: &mut S,
) -> StoreError
where
    R: FnMut(&Path) -> io::Result<()>,
    S: FnMut(&DirAnchor, &Path) -> Result<(), StoreError>,
{
    if let Err(err) = dir_anchor.ensure_matches(dir) {
        return StoreError::Backend(format!(
            "{primary}; failed to roll back newly created event log `{}`: {err}",
            event_path.display()
        ));
    }
    match remove_owned_locked_file_with(event_file, event_path, remove_fn) {
        Ok(true) => match sync_dir_fn(dir_anchor, dir) {
            Ok(()) => primary,
            Err(sync_err) => StoreError::Backend(format!(
                "{primary}; failed to sync directory after rolling back `{}`: {sync_err}",
                event_path.display()
            )),
        },
        Ok(false) => primary,
        Err(cleanup_err) => StoreError::Backend(format!(
            "{primary}; failed to roll back newly created event log `{}`: {cleanup_err}",
            event_path.display()
        )),
    }
}

fn rollback_published_log_error<R, S>(
    dir_anchor: &DirAnchor,
    dir: &Path,
    file: &File,
    path: &Path,
    primary: StoreError,
    remove_fn: &mut R,
    sync_dir_fn: &mut S,
) -> StoreError
where
    R: FnMut(&Path) -> io::Result<()>,
    S: FnMut(&DirAnchor, &Path) -> Result<(), StoreError>,
{
    if let Err(err) = dir_anchor.ensure_matches(dir) {
        return StoreError::Backend(format!(
            "{primary}; refused to roll back newly created log `{}`: {err}",
            path.display()
        ));
    }
    match remove_owned_locked_file_with(file, path, remove_fn) {
        Ok(true) => match sync_dir_fn(dir_anchor, dir) {
            Ok(()) => primary,
            Err(sync_err) => StoreError::Backend(format!(
                "{primary}; failed to sync directory after rolling back `{}`: {sync_err}",
                path.display()
            )),
        },
        Ok(false) => primary,
        Err(rollback_err) => StoreError::Backend(format!("{primary}; {rollback_err}")),
    }
}

struct PairMaterializeSpec<'a> {
    dir: &'a Path,
    event_path: &'a Path,
    context_path: &'a Path,
    event_truncate_len: Option<u64>,
    context_truncate_len: Option<u64>,
}

struct PairMaterializeOps<S, T, R> {
    sync_dir: S,
    truncate: T,
    remove: R,
}

fn truncate_and_sync_file(file: &mut File, len: u64) -> io::Result<()> {
    file.set_len(len).and_then(|()| file.sync_data())
}

enum CreateLockedError {
    AlreadyExists(StoreError),
    Fatal(StoreError),
}

impl CreateLockedError {
    fn into_store_error(self) -> StoreError {
        match self {
            Self::AlreadyExists(err) | Self::Fatal(err) => err,
        }
    }
}

#[derive(Debug)]
struct LockedFile(File);

impl LockedFile {
    fn lock_ref(file: &File, path: &Path) -> Result<(), StoreError> {
        file.try_lock().map_err(|err| {
            StoreError::Backend(format!(
                "failed to acquire exclusive lock on `{}`: {err}",
                path.display()
            ))
        })
    }

    fn lock(file: File, path: &Path) -> Result<Self, StoreError> {
        Self::lock_ref(&file, path)?;
        Ok(Self(file))
    }

    fn try_open_existing_locked_in_dir_with_hook<F>(
        dir_anchor: &DirAnchor,
        parent_dir: &Path,
        path: &Path,
        op: &str,
        mut before_lock: F,
    ) -> Result<Option<Self>, StoreError>
    where
        F: FnMut(),
    {
        for _ in 0..MAX_LOCK_IDENTITY_ATTEMPTS {
            dir_anchor.ensure_matches(parent_dir)?;
            let file = match OpenOptions::new().read(true).append(true).open(path) {
                Ok(file) => file,
                Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
                Err(err) => return Err(io_backend_error(op, path, &err)),
            };
            before_lock();
            let locked = Self::lock(file, path)?;
            dir_anchor.ensure_matches(parent_dir)?;
            if locked_file_matches_path(locked.as_file(), path)? {
                return Ok(Some(locked));
            }
            drop(locked);
        }
        Err(StoreError::Backend(format!(
            "failed to {op} `{}`: file was unlinked or replaced while acquiring exclusive lock",
            path.display()
        )))
    }

    #[cfg(test)]
    fn try_open_existing_locked_with_hook<F>(
        path: &Path,
        op: &str,
        before_lock: F,
    ) -> Result<Option<Self>, StoreError>
    where
        F: FnMut(),
    {
        let parent_dir = parent_dir_or_dot(path);
        let dir_anchor = DirAnchor::open(parent_dir)?;
        Self::try_open_existing_locked_in_dir_with_hook(
            &dir_anchor,
            parent_dir,
            path,
            op,
            before_lock,
        )
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "internal helper threads anchor, paths, and injectable filesystem ops cleanly"
    )]
    fn create_new_locked_in_dir_result_with_ops<F, L, H, R>(
        dir_anchor: &DirAnchor,
        parent_dir: &Path,
        path: &Path,
        op: &str,
        before_publish: F,
        lock_fn: L,
        link_fn: H,
        mut remove_fn: R,
    ) -> Result<Self, CreateLockedError>
    where
        F: FnOnce(&Path),
        L: FnOnce(&File, &Path) -> Result<(), StoreError>,
        H: FnOnce(&Path, &Path) -> io::Result<()>,
        R: FnMut(&Path) -> io::Result<()>,
    {
        dir_anchor.ensure_matches(parent_dir).map_err(CreateLockedError::Fatal)?;
        let file_name = path.file_name().and_then(|name| name.to_str()).unwrap_or("session_log");
        let tmp_path = next_temp_path(parent_dir, file_name);
        let file = OpenOptions::new()
            .create_new(true)
            .read(true)
            .append(true)
            .open(&tmp_path)
            .map_err(|err| CreateLockedError::Fatal(io_backend_error(op, path, &err)))?;
        if let Err(err) = lock_fn(&file, path) {
            let err = match remove_owned_locked_file_in_dir_with(
                dir_anchor,
                parent_dir,
                &file,
                &tmp_path,
                &mut remove_fn,
            ) {
                Ok(_) => err,
                Err(cleanup_err) => StoreError::Backend(format!(
                    "{err}; failed to remove temporary log file `{}`: {cleanup_err}",
                    tmp_path.display()
                )),
            };
            return Err(CreateLockedError::Fatal(err));
        }
        let locked = Self(file);
        before_publish(&tmp_path);
        dir_anchor.ensure_matches(parent_dir).map_err(CreateLockedError::Fatal)?;
        ensure_locked_file_still_at_path(locked.as_file(), &tmp_path).map_err(|err| {
            CreateLockedError::Fatal(StoreError::Backend(format!(
                "failed to {op} `{}`: {err}",
                path.display()
            )))
        })?;
        let link_res = link_fn(&tmp_path, path);
        let unlink_res = remove_owned_locked_file_in_dir_with(
            dir_anchor,
            parent_dir,
            locked.as_file(),
            &tmp_path,
            &mut remove_fn,
        );
        match (link_res, unlink_res) {
            (Ok(()), Ok(_)) => {
                let dir_check = dir_anchor.ensure_matches(parent_dir);
                let file_check = locked_file_path_identity(locked.as_file(), path);
                let mut sync_fn = DirAnchor::sync_all;
                finalize_published_locked_file_with(
                    dir_anchor,
                    parent_dir,
                    locked,
                    dir_check,
                    file_check,
                    path,
                    op,
                    &mut remove_fn,
                    &mut sync_fn,
                )
                .map_err(CreateLockedError::Fatal)
            }
            (Ok(()), Err(unlink_err)) => {
                let err = StoreError::Backend(format!(
                    "failed to remove temporary log file `{}`: {unlink_err}",
                    tmp_path.display()
                ));
                let mut sync_fn = DirAnchor::sync_all;
                Err(CreateLockedError::Fatal(rollback_published_log_error(
                    dir_anchor,
                    parent_dir,
                    locked.as_file(),
                    path,
                    err,
                    &mut remove_fn,
                    &mut sync_fn,
                )))
            }
            (Err(link_err), Ok(_)) => {
                let err = io_backend_error(op, path, &link_err);
                if link_err.kind() == io::ErrorKind::AlreadyExists {
                    dir_anchor.ensure_matches(parent_dir).map_err(CreateLockedError::Fatal)?;
                    Err(CreateLockedError::AlreadyExists(err))
                } else {
                    Err(CreateLockedError::Fatal(err))
                }
            }
            (Err(link_err), Err(unlink_err)) => {
                Err(CreateLockedError::Fatal(StoreError::Backend(format!(
                    "{}; failed to remove temporary log file `{}`: {unlink_err}",
                    io_backend_error(op, path, &link_err),
                    tmp_path.display()
                ))))
            }
        }
    }

    #[cfg(test)]
    fn create_new_locked_result_with_ops<F, L, H, R>(
        path: &Path,
        op: &str,
        before_publish: F,
        lock_fn: L,
        link_fn: H,
        remove_fn: R,
    ) -> Result<Self, CreateLockedError>
    where
        F: FnOnce(&Path),
        L: FnOnce(&File, &Path) -> Result<(), StoreError>,
        H: FnOnce(&Path, &Path) -> io::Result<()>,
        R: FnMut(&Path) -> io::Result<()>,
    {
        let parent_dir = parent_dir_or_dot(path);
        let dir_anchor = DirAnchor::open(parent_dir).map_err(CreateLockedError::Fatal)?;
        Self::create_new_locked_in_dir_result_with_ops(
            &dir_anchor,
            parent_dir,
            path,
            op,
            before_publish,
            lock_fn,
            link_fn,
            remove_fn,
        )
    }

    #[cfg(test)]
    fn create_new_locked_with_ops<F, L, R>(
        path: &Path,
        op: &str,
        before_publish: F,
        lock_fn: L,
        remove_fn: R,
    ) -> Result<Self, StoreError>
    where
        F: FnOnce(&Path),
        L: FnOnce(&File, &Path) -> Result<(), StoreError>,
        R: FnMut(&Path) -> io::Result<()>,
    {
        Self::create_new_locked_result_with_ops(
            path,
            op,
            before_publish,
            lock_fn,
            hard_link_path,
            remove_fn,
        )
        .map_err(CreateLockedError::into_store_error)
    }

    #[cfg(test)]
    fn create_new_locked_with_hook<F>(
        path: &Path,
        op: &str,
        before_publish: F,
    ) -> Result<Self, StoreError>
    where
        F: FnOnce(&Path),
    {
        Self::create_new_locked_with_ops(path, op, before_publish, Self::lock_ref, remove_path)
    }

    fn create_new_locked_in_dir(
        dir_anchor: &DirAnchor,
        parent_dir: &Path,
        path: &Path,
        op: &str,
    ) -> Result<Self, StoreError> {
        Self::create_new_locked_in_dir_result_with_ops(
            dir_anchor,
            parent_dir,
            path,
            op,
            |_| {},
            Self::lock_ref,
            hard_link_path,
            remove_path,
        )
        .map_err(CreateLockedError::into_store_error)
    }

    #[cfg(test)]
    fn create_new_locked(path: &Path, op: &str) -> Result<Self, StoreError> {
        Self::create_new_locked_with_hook(path, op, |_| {})
    }

    fn open_or_create_locked_with_ops<L, P, K, H, R>(
        path: &Path,
        op: &str,
        mut before_lock: L,
        before_publish: P,
        lock_fn: K,
        link_fn: H,
        remove_fn: R,
    ) -> Result<Self, StoreError>
    where
        L: FnMut(),
        P: FnOnce(&Path),
        K: FnOnce(&File, &Path) -> Result<(), StoreError>,
        H: FnOnce(&Path, &Path) -> io::Result<()>,
        R: FnMut(&Path) -> io::Result<()>,
    {
        let parent_dir = parent_dir_or_dot(path);
        let dir_anchor = DirAnchor::open(parent_dir)?;
        if let Some(existing) = Self::try_open_existing_locked_in_dir_with_hook(
            &dir_anchor,
            parent_dir,
            path,
            op,
            &mut before_lock,
        )? {
            return Ok(existing);
        }
        match Self::create_new_locked_in_dir_result_with_ops(
            &dir_anchor,
            parent_dir,
            path,
            op,
            before_publish,
            lock_fn,
            link_fn,
            remove_fn,
        ) {
            Ok(created) => Ok(created),
            Err(CreateLockedError::AlreadyExists(create_err)) => {
                Self::try_open_existing_locked_in_dir_with_hook(
                    &dir_anchor,
                    parent_dir,
                    path,
                    op,
                    &mut before_lock,
                )?
                .ok_or(create_err)
            }
            Err(CreateLockedError::Fatal(create_err)) => Err(create_err),
        }
    }

    fn open_or_create_locked_with_hooks<L, P>(
        path: &Path,
        op: &str,
        before_lock: L,
        before_publish: P,
    ) -> Result<Self, StoreError>
    where
        L: FnMut(),
        P: FnOnce(&Path),
    {
        Self::open_or_create_locked_with_ops(
            path,
            op,
            before_lock,
            before_publish,
            Self::lock_ref,
            hard_link_path,
            remove_path,
        )
    }

    #[cfg(test)]
    fn open_or_create_locked_with_hook<F>(
        path: &Path,
        op: &str,
        before_publish: F,
    ) -> Result<Self, StoreError>
    where
        F: FnOnce(&Path),
    {
        Self::open_or_create_locked_with_hooks(path, op, || {}, before_publish)
    }

    fn open_or_create_locked(path: &Path, op: &str) -> Result<Self, StoreError> {
        Self::open_or_create_locked_with_hooks(path, op, || {}, |_| {})
    }

    fn repair_pair_torn_tails_with_ops<S, T, R>(
        pair: &mut MaterializedLogPair,
        spec: &PairMaterializeSpec<'_>,
        dir_anchor: &DirAnchor,
        ops: &mut PairMaterializeOps<S, T, R>,
    ) -> Result<(), StoreError>
    where
        S: FnMut(&DirAnchor, &Path) -> Result<(), StoreError>,
        T: FnMut(&mut File, u64) -> io::Result<()>,
        R: FnMut(&Path) -> io::Result<()>,
    {
        if (spec.event_truncate_len.is_some() || spec.context_truncate_len.is_some())
            && let Err(err) =
                pair.verify_identities(dir_anchor, spec.dir, spec.event_path, spec.context_path)
        {
            return Err(rollback_pair_error(
                pair,
                dir_anchor,
                spec,
                err,
                &mut ops.remove,
                &mut ops.sync_dir,
            ));
        }
        if let Some(len) = spec.event_truncate_len
            && let Err(err) = (ops.truncate)(pair.event_file.as_file_mut(), len)
        {
            let primary = io_backend_error(
                "truncate incomplete trailing event log line",
                spec.event_path,
                &err,
            );
            return Err(rollback_pair_error(
                pair,
                dir_anchor,
                spec,
                primary,
                &mut ops.remove,
                &mut ops.sync_dir,
            ));
        }
        if let Some(len) = spec.context_truncate_len
            && let Err(err) = (ops.truncate)(pair.context_file.as_file_mut(), len)
        {
            let primary = io_backend_error(
                "truncate incomplete trailing context log line",
                spec.context_path,
                &err,
            );
            return Err(rollback_pair_error(
                pair,
                dir_anchor,
                spec,
                primary,
                &mut ops.remove,
                &mut ops.sync_dir,
            ));
        }
        Ok(())
    }

    fn materialize_and_repair_pair_with_ops<S, T, R, B>(
        spec: &PairMaterializeSpec<'_>,
        dir_anchor: &DirAnchor,
        event_existing: Option<Self>,
        context_existing: Option<Self>,
        before_context_create: B,
        ops: &mut PairMaterializeOps<S, T, R>,
    ) -> Result<MaterializedLogPair, StoreError>
    where
        S: FnMut(&DirAnchor, &Path) -> Result<(), StoreError>,
        T: FnMut(&mut File, u64) -> io::Result<()>,
        R: FnMut(&Path) -> io::Result<()>,
        B: FnOnce(&Path),
    {
        let created_event = event_existing.is_none();
        let created_context = context_existing.is_none();
        let event_file = match event_existing {
            Some(file) => file,
            None => Self::create_new_locked_in_dir(
                dir_anchor,
                spec.dir,
                spec.event_path,
                "create event log",
            )?,
        };
        before_context_create(spec.dir);
        let context_file = match context_existing {
            Some(file) => file,
            None => match Self::create_new_locked_in_dir(
                dir_anchor,
                spec.dir,
                spec.context_path,
                "create context log",
            ) {
                Ok(locked) => locked,
                Err(err) => {
                    return Err(if created_event {
                        rollback_single_event_error(
                            dir_anchor,
                            spec.dir,
                            event_file.as_file(),
                            spec.event_path,
                            err,
                            &mut ops.remove,
                            &mut ops.sync_dir,
                        )
                    } else {
                        err
                    });
                }
            },
        };
        let mut pair =
            MaterializedLogPair { event_file, context_file, created_event, created_context };
        if let Err(err) = (ops.sync_dir)(dir_anchor, spec.dir) {
            return Err(rollback_pair_error(
                &pair,
                dir_anchor,
                spec,
                err,
                &mut ops.remove,
                &mut ops.sync_dir,
            ));
        }
        Self::repair_pair_torn_tails_with_ops(&mut pair, spec, dir_anchor, ops)?;
        if let Err(err) =
            pair.verify_identities(dir_anchor, spec.dir, spec.event_path, spec.context_path)
        {
            return Err(rollback_pair_error(
                &pair,
                dir_anchor,
                spec,
                err,
                &mut ops.remove,
                &mut ops.sync_dir,
            ));
        }
        Ok(pair)
    }

    const fn as_file(&self) -> &File {
        &self.0
    }

    const fn as_file_mut(&mut self) -> &mut File {
        &mut self.0
    }
}

impl Drop for LockedFile {
    fn drop(&mut self) {
        drop(self.0.unlock());
    }
}

#[cfg(unix)]
fn sync_dir(dir: &Path) -> Result<(), StoreError> {
    File::open(dir)
        .and_then(|dir_file| dir_file.sync_all())
        .map_err(|err| io_backend_error("sync directory", dir, &err))
}

#[cfg(not(unix))]
const fn sync_dir(_dir: &Path) -> Result<(), StoreError> {
    Ok(())
}

fn parent_dir_or_dot(path: &Path) -> &Path {
    path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."))
}

fn collect_missing_dir_chain(dir: &Path) -> (Vec<PathBuf>, Option<PathBuf>) {
    let mut missing = Vec::new();
    let mut current = dir.to_path_buf();
    while !current.exists() {
        missing.push(current.clone());
        match current.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => current = parent.to_path_buf(),
            _ => return (missing, Some(PathBuf::from("."))),
        }
    }
    (missing, Some(current))
}

fn ensure_dir_durable_with<F>(dir: &Path, operation: &str, mut sync_fn: F) -> Result<(), StoreError>
where
    F: FnMut(&Path) -> Result<(), StoreError>,
{
    if dir.as_os_str().is_empty() {
        return Err(StoreError::Backend("session directory path must not be empty".to_owned()));
    }
    let (missing_chain, existing_parent) = collect_missing_dir_chain(dir);
    fs::create_dir_all(dir).map_err(|err| io_backend_error(operation, dir, &err))?;
    if !missing_chain.is_empty() {
        for created in &missing_chain {
            sync_fn(created)?;
        }
        if let Some(parent) = existing_parent {
            sync_fn(&parent)?;
        }
    }
    Ok(())
}

fn ensure_session_dir(dir: &Path) -> Result<(), StoreError> {
    ensure_dir_durable_with(dir, "create session directory", sync_dir)
}

fn ensure_existing_session_dir(dir: &Path) -> Result<(), StoreError> {
    if dir.as_os_str().is_empty() {
        return Err(StoreError::Backend("session directory path must not be empty".to_owned()));
    }
    if !dir.is_dir() {
        return Err(StoreError::Backend(format!(
            "session directory `{}` does not exist or is not a directory",
            dir.display()
        )));
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TrailingLinePolicy {
    #[cfg(test)]
    FailClosed,
    IgnoreIncomplete,
}

enum BoundedLine {
    Eof,
    Complete(Vec<u8>),
    IncompleteTrailing,
}

fn read_bounded_line<R: BufRead>(
    reader: &mut R,
    path: &Path,
    max_line_bytes: usize,
    line_num: usize,
    trailing_policy: TrailingLinePolicy,
) -> Result<BoundedLine, StoreError> {
    let limit = u64::try_from(max_line_bytes).unwrap_or(u64::MAX).saturating_add(1);
    let mut buf = Vec::new();
    let read = reader
        .take(limit)
        .read_until(b'\n', &mut buf)
        .map_err(|err| io_backend_error("read event log", path, &err))?;
    if read == 0 {
        return Ok(BoundedLine::Eof);
    }
    if buf.len() > max_line_bytes {
        return Err(StoreError::Backend(format!(
            "event log `{}` line {line_num} exceeds {max_line_bytes} bytes",
            path.display()
        )));
    }
    if !buf.ends_with(b"\n") {
        return match trailing_policy {
            TrailingLinePolicy::IgnoreIncomplete => Ok(BoundedLine::IncompleteTrailing),
            #[cfg(test)]
            TrailingLinePolicy::FailClosed => Err(StoreError::Backend(format!(
                "event log `{}` line {line_num} is truncated without trailing newline",
                path.display()
            ))),
        };
    }
    let _ = buf.pop();
    Ok(BoundedLine::Complete(buf))
}

#[derive(Clone, Copy)]
struct EventLogReplayLimits {
    line_bytes: usize,
    rejected_events: usize,
    rejected_reason_bytes: usize,
}

#[cfg(test)]
fn parse_event_log_reader<R: BufRead>(
    reader: R,
    path: &Path,
    limits: EventLogReplayLimits,
) -> Result<ReplayedLog, StoreError> {
    parse_event_log_reader_with_policy(reader, path, limits, TrailingLinePolicy::FailClosed)
}

fn parse_event_log_reader_with_policy<R: BufRead>(
    mut reader: R,
    path: &Path,
    limits: EventLogReplayLimits,
    trailing_policy: TrailingLinePolicy,
) -> Result<ReplayedLog, StoreError> {
    let mut replayed = ReplayedLog::empty();
    let mut line_num = 0usize;

    loop {
        let line = match read_bounded_line(
            &mut reader,
            path,
            limits.line_bytes,
            line_num + 1,
            trailing_policy,
        )? {
            BoundedLine::Eof => break,
            BoundedLine::IncompleteTrailing => {
                replayed.tail_health = LogTailHealth::TornTrailingLine;
                break;
            }
            BoundedLine::Complete(line) => line,
        };
        line_num += 1;
        let raw_line_len = u64::try_from(line.len()).unwrap_or(u64::MAX).saturating_add(1);
        replayed.committed_len = replayed.committed_len.saturating_add(raw_line_len);
        let parsed: EventLogLine = serde_json::from_slice(&line).map_err(|err| {
            StoreError::Backend(format!(
                "corrupt event log `{}` line {line_num}: {err}",
                path.display()
            ))
        })?;
        apply_replayed_event_log_line(&mut replayed, parsed, path, line_num, limits)?;
    }

    Ok(replayed)
}

fn apply_replayed_event_log_line(
    replayed: &mut ReplayedLog,
    parsed: EventLogLine,
    path: &Path,
    line_num: usize,
    limits: EventLogReplayLimits,
) -> Result<(), StoreError> {
    match parsed {
        EventLogLine::Accepted {
            event,
            report_digest,
            expansion_identity,
            succeeded_outcome,
            job_report_cursor,
        } => {
            if replayed.causal_log.contains_accepted(event.id)
                || replayed.causal_log.contains_rejected(event.id)
            {
                return Err(StoreError::Backend(format!(
                    "duplicate event id {} in `{}` line {line_num}",
                    event.id,
                    path.display()
                )));
            }
            let restored = replayed.causal_log.restore_accepted(event.id, event.payload).map_err(
                |refusal| {
                    StoreError::Backend(format!(
                        "invalid causal event {} in `{}` line {line_num}: {refusal}",
                        event.id,
                        path.display()
                    ))
                },
            )?;
            if restored.depth() != event.depth {
                return Err(StoreError::Backend(format!(
                    "causal depth mismatch for {} in `{}` line {line_num}: expected {}, got {}",
                    event.id,
                    path.display(),
                    restored.depth(),
                    event.depth
                )));
            }
            let metadata = AcceptedReportMetadata {
                report_digest: report_digest.map(WorkerReportDigest::from),
                expansion_identity,
                succeeded_outcome,
                job_report_cursor,
            };
            if !metadata.is_empty() {
                drop(replayed.accepted_metadata.insert(event.id, metadata));
            }
            if let Some((job, next_expected)) = job_report_cursor {
                advance_cursor(&mut replayed.job_report_cursors, job, next_expected);
            }
        }
        EventLogLine::Rejected { id, reason, job_report_cursor } => {
            if replayed.causal_log.contains_accepted(id)
                || replayed.causal_log.contains_rejected(id)
            {
                return Err(StoreError::Backend(format!(
                    "duplicate rejected event id {id} in `{}` line {line_num}",
                    path.display()
                )));
            }
            replayed.rejected_reason_bytes = check_rejected_bounds(
                replayed.rejected.len(),
                replayed.rejected_reason_bytes,
                reason.len(),
                limits.rejected_events,
                limits.rejected_reason_bytes,
            )?;
            let _ = replayed.causal_log.record_rejected(id);
            replayed.rejected.push((id, reason));
            if let Some((job, next_expected)) = job_report_cursor {
                advance_cursor(&mut replayed.job_report_cursors, job, next_expected);
            }
        }
        EventLogLine::ReportCursor { job, next_expected } => {
            advance_cursor(&mut replayed.job_report_cursors, job, next_expected);
        }
    }
    Ok(())
}

fn json_nesting_depth(bytes: &[u8]) -> usize {
    let mut in_string = false;
    let mut escaped = false;
    let mut depth = 0usize;
    let mut max_depth = 0usize;
    for &byte in bytes {
        if in_string {
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == b'"' {
                in_string = false;
            }
        } else {
            match byte {
                b'"' => in_string = true,
                b'{' | b'[' => {
                    depth += 1;
                    max_depth = max_depth.max(depth);
                }
                b'}' | b']' => depth = depth.saturating_sub(1),
                _ => {}
            }
        }
    }
    max_depth
}

fn check_json_nesting_depth(bytes: &[u8], max_depth: usize) -> Result<(), StoreError> {
    let depth = json_nesting_depth(bytes);
    if depth > max_depth {
        return Err(StoreError::InvalidRecord(format!(
            "serialized JSON nesting depth {depth} exceeds maximum {max_depth}"
        )));
    }
    Ok(())
}

fn encode_jsonl_line<T: serde::Serialize>(
    value: &T,
    max_line_bytes: usize,
) -> Result<Vec<u8>, StoreError> {
    let mut bytes = serde_json::to_vec(value).map_err(|err| {
        StoreError::InvalidRecord(format!("failed to serialize event log line: {err}"))
    })?;
    bytes.push(b'\n');
    if bytes.len() > max_line_bytes {
        return Err(StoreError::RecordTooLarge { actual: bytes.len(), limit: max_line_bytes });
    }
    check_json_nesting_depth(&bytes, MAX_JSON_NESTING_DEPTH)?;
    Ok(bytes)
}

fn encode_rejected_line_bounded(
    id: EventId,
    reason: &str,
    job_report_cursor: Option<(JobId, JobReportSeq)>,
    max_line_bytes: usize,
) -> Result<(String, Vec<u8>), StoreError> {
    match encode_jsonl_line(
        &EventLogLineRef::Rejected { id, reason, job_report_cursor },
        max_line_bytes,
    ) {
        Ok(line) => Ok((reason.to_owned(), line)),
        Err(StoreError::RecordTooLarge { .. }) if !reason.is_empty() => {
            let empty_line = encode_jsonl_line(
                &EventLogLineRef::Rejected { id, reason: "", job_report_cursor },
                max_line_bytes,
            )?;
            let mut low = 0usize;
            let mut high = reason.len();
            let mut best_end = 0usize;
            let mut best_line = empty_line;
            while low < high {
                let mid = low + (high - low).div_ceil(2);
                let cut = reason.floor_char_boundary(mid);
                if cut == low {
                    break;
                }
                match encode_jsonl_line(
                    &EventLogLineRef::Rejected { id, reason: &reason[..cut], job_report_cursor },
                    max_line_bytes,
                ) {
                    Ok(line) => {
                        best_end = cut;
                        best_line = line;
                        low = cut;
                    }
                    Err(StoreError::RecordTooLarge { .. }) => {
                        high = cut.saturating_sub(1);
                    }
                    Err(other) => return Err(other),
                }
            }
            Ok((reason[..best_end].to_owned(), best_line))
        }
        Err(err) => Err(err),
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ContextEntryWire<Item> {
    id: ContextId,
    context: Context<Item>,
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ContextStoreSnapshotWire<Item> {
    next_id: Option<ContextId>,
    entries: Vec<ContextEntryWire<Item>>,
}

/// Atomically persist `store` as JSON to `path` via temp-file, [`File::sync_all`],
/// and [`fs::rename`].
///
/// Creates the parent directory when absent and preserves exact [`ContextId`]
/// assignments in ascending order.
///
/// # Errors
///
/// Returns [`StoreError::RecordTooLarge`] when serialization exceeds
/// [`MAX_CONTEXTS_FILE_BYTES`], or [`StoreError::Backend`] when `path` is
/// invalid or disk write, sync, or atomic rename fails.
pub fn save_context_store<Item: Clone + Eq + serde::Serialize>(
    path: impl AsRef<Path>,
    store: &ContextStore<Item>,
) -> Result<(), StoreError> {
    save_context_store_with_limit(path.as_ref(), store, MAX_CONTEXTS_FILE_BYTES)
}

fn save_context_store_with_limit<Item: Clone + Eq + serde::Serialize>(
    path: &Path,
    store: &ContextStore<Item>,
    max_bytes: usize,
) -> Result<(), StoreError> {
    let (parent, file_name) = resolve_context_target(path)?;

    let snapshot = ContextStoreSnapshotWire {
        next_id: store.next_id(),
        entries: store
            .entries()
            .into_iter()
            .map(|(id, context)| ContextEntryWire { id, context })
            .collect(),
    };
    let bytes = encode_context_snapshot(&snapshot, max_bytes)?;
    ensure_dir_durable_with(parent, "create context store directory", sync_dir)?;
    let tmp_path = next_temp_path(parent, file_name);
    write_temp_and_rename(&tmp_path, path, &bytes)
}

fn resolve_context_target(path: &Path) -> Result<(&Path, &str), StoreError> {
    let Some(file_name) = path.file_name().and_then(|name| name.to_str()) else {
        return Err(StoreError::Backend(format!(
            "context store path `{}` must end with a valid UTF-8 file name",
            path.display()
        )));
    };
    let parent = parent_dir_or_dot(path);
    Ok((parent, file_name))
}

/// Load a durable [`ContextStore`] JSON snapshot from `path`.
///
/// Returns an empty [`ContextStore`] when `path` does not yet exist. Fails closed
/// on corrupt or truncated JSON, unknown fields, duplicate [`ContextId`]s,
/// [`Context`] payloads exceeding `MAX_CONTEXT_ITEMS`, or files larger than
/// [`MAX_CONTEXTS_FILE_BYTES`].
///
/// # Errors
///
/// Returns [`StoreError::Backend`] when reading or validating `path` fails.
pub fn load_context_store<Item: serde::de::DeserializeOwned + Eq + Hash + ContextItemBytes>(
    path: impl AsRef<Path>,
) -> Result<ContextStore<Item>, StoreError> {
    load_context_store_with_limit(path.as_ref(), MAX_CONTEXTS_FILE_BYTES)
}

fn encode_context_snapshot<T: serde::Serialize>(
    snapshot: &T,
    max_bytes: usize,
) -> Result<Vec<u8>, StoreError> {
    let bytes = serde_json::to_vec(snapshot).map_err(|err| {
        StoreError::InvalidRecord(format!("failed to serialize context store: {err}"))
    })?;
    if bytes.len() > max_bytes {
        return Err(StoreError::RecordTooLarge { actual: bytes.len(), limit: max_bytes });
    }
    check_json_nesting_depth(&bytes, MAX_JSON_NESTING_DEPTH)?;
    Ok(bytes)
}

fn next_temp_path(parent: &Path, file_name: &str) -> PathBuf {
    let seq = TMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
    parent.join(format!(".{file_name}.tmp.{}.{seq}", std::process::id()))
}

fn write_temp_and_rename(
    tmp_path: &Path,
    target_path: &Path,
    bytes: &[u8],
) -> Result<(), StoreError> {
    let tmp_file =
        OpenOptions::new().create_new(true).write(true).open(tmp_path).map_err(|err| {
            io_backend_error("create temporary context store file", tmp_path, &err)
        })?;
    write_sync_and_rename(tmp_file, tmp_path, target_path, bytes)
}

fn write_sync_and_rename(
    tmp_file: File,
    tmp_path: &Path,
    target_path: &Path,
    bytes: &[u8],
) -> Result<(), StoreError> {
    write_sync_and_rename_with_remove(tmp_file, tmp_path, target_path, bytes, remove_path)
}

fn write_sync_and_rename_with_remove<R>(
    mut tmp_file: File,
    tmp_path: &Path,
    target_path: &Path,
    bytes: &[u8],
    mut remove_fn: R,
) -> Result<(), StoreError>
where
    R: FnMut(&Path) -> io::Result<()>,
{
    let write_res = tmp_file
        .write_all(bytes)
        .and_then(|()| tmp_file.sync_all())
        .map_err(|err| io_backend_error("write temporary context store file", tmp_path, &err));
    drop(tmp_file);

    if let Err(err) = write_res {
        return Err(match remove_file_ignoring_not_found_with(tmp_path, &mut remove_fn) {
            Ok(()) => err,
            Err(cleanup_err) => attach_cleanup_error(
                &err,
                "remove temporary context store file",
                tmp_path,
                &cleanup_err,
            ),
        });
    }

    if let Err(err) = fs::rename(tmp_path, target_path) {
        let primary = io_backend_error("atomically rename context store", target_path, &err);
        return Err(match remove_file_ignoring_not_found_with(tmp_path, &mut remove_fn) {
            Ok(()) => primary,
            Err(cleanup_err) => attach_cleanup_error(
                &primary,
                "remove temporary context store file",
                tmp_path,
                &cleanup_err,
            ),
        });
    }
    sync_dir(parent_dir_or_dot(target_path))
}

fn load_context_store_with_limit<
    Item: serde::de::DeserializeOwned + Eq + Hash + ContextItemBytes,
>(
    path: &Path,
    max_bytes: usize,
) -> Result<ContextStore<Item>, StoreError> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(ContextStore::new()),
        Err(err) => return Err(io_backend_error("open context store", path, &err)),
    };

    let limit = u64::try_from(max_bytes).unwrap_or(u64::MAX).saturating_add(1);
    let mut bytes = Vec::new();
    let _ = file
        .take(limit)
        .read_to_end(&mut bytes)
        .map_err(|err| io_backend_error("read context store", path, &err))?;
    if bytes.len() > max_bytes {
        return Err(StoreError::Backend(format!(
            "context store `{}` exceeds {max_bytes} bytes",
            path.display()
        )));
    }

    let snapshot: ContextStoreSnapshotWire<Item> =
        serde_json::from_slice(&bytes).map_err(|err| {
            StoreError::Backend(format!("corrupt context store `{}`: {err}", path.display()))
        })?;
    ContextStore::from_entries_with_next_id(
        snapshot.entries.into_iter().map(|entry| (entry.id, entry.context)),
        snapshot.next_id,
    )
    .map_err(|err| {
        StoreError::Backend(format!("invalid context store `{}`: {err}", path.display()))
    })
}

#[derive(serde::Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum ContextLogLineRef<'a, Item> {
    Entry { id: ContextId, context: &'a Context<Item> },
    Watermark { next_id: Option<ContextId> },
}

enum ContextLogLine<Item> {
    Entry { id: ContextId, context: Context<Item> },
    Watermark { next_id: Option<ContextId> },
}

#[derive(Clone, Copy)]
enum ContextLogKind {
    Entry,
    Watermark,
}

impl<'de> serde::Deserialize<'de> for ContextLogKind {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct KindVisitor;

        impl serde::de::Visitor<'_> for KindVisitor {
            type Value = ContextLogKind;

            fn expecting(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
                f.write_str("`entry` or `watermark`")
            }

            fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<Self::Value, E> {
                match value {
                    "entry" => Ok(ContextLogKind::Entry),
                    "watermark" => Ok(ContextLogKind::Watermark),
                    other => Err(E::unknown_variant(other, &["entry", "watermark"])),
                }
            }
        }

        deserializer.deserialize_str(KindVisitor)
    }
}

impl<'de, Item: serde::Deserialize<'de>> serde::Deserialize<'de> for ContextLogLine<Item> {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct LineVisitor<Item>(core::marker::PhantomData<Item>);

        impl<'de, Item: serde::Deserialize<'de>> serde::de::Visitor<'de> for LineVisitor<Item> {
            type Value = ContextLogLine<Item>;

            fn expecting(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
                f.write_str("a context log JSON object")
            }

            fn visit_map<M>(self, mut map: M) -> Result<Self::Value, M::Error>
            where
                M: serde::de::MapAccess<'de>,
            {
                let mut kind: Option<ContextLogKind> = None;
                let mut id: Option<ContextId> = None;
                let mut context: Option<Context<Item>> = None;
                let mut next_id: Option<Option<ContextId>> = None;

                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "kind" => {
                            if kind.is_some() {
                                return Err(serde::de::Error::duplicate_field("kind"));
                            }
                            kind = Some(map.next_value()?);
                        }
                        "id" => {
                            if id.is_some() {
                                return Err(serde::de::Error::duplicate_field("id"));
                            }
                            id = Some(map.next_value()?);
                        }
                        "context" => {
                            if context.is_some() {
                                return Err(serde::de::Error::duplicate_field("context"));
                            }
                            context = Some(map.next_value()?);
                        }
                        "next_id" => {
                            if next_id.is_some() {
                                return Err(serde::de::Error::duplicate_field("next_id"));
                            }
                            next_id = Some(map.next_value()?);
                        }
                        other => {
                            return Err(serde::de::Error::unknown_field(
                                other,
                                &["kind", "id", "context", "next_id"],
                            ));
                        }
                    }
                }

                match kind.ok_or_else(|| serde::de::Error::missing_field("kind"))? {
                    ContextLogKind::Entry => {
                        if next_id.is_some() {
                            return Err(serde::de::Error::unknown_field(
                                "next_id",
                                &["kind", "id", "context"],
                            ));
                        }
                        let id = id.ok_or_else(|| serde::de::Error::missing_field("id"))?;
                        let context =
                            context.ok_or_else(|| serde::de::Error::missing_field("context"))?;
                        Ok(ContextLogLine::Entry { id, context })
                    }
                    ContextLogKind::Watermark => {
                        if id.is_some() {
                            return Err(serde::de::Error::unknown_field(
                                "id",
                                &["kind", "next_id"],
                            ));
                        }
                        if context.is_some() {
                            return Err(serde::de::Error::unknown_field(
                                "context",
                                &["kind", "next_id"],
                            ));
                        }
                        let next_id =
                            next_id.ok_or_else(|| serde::de::Error::missing_field("next_id"))?;
                        Ok(ContextLogLine::Watermark { next_id })
                    }
                }
            }
        }

        deserializer.deserialize_map(LineVisitor(core::marker::PhantomData))
    }
}

/// Durable append-only JSONL [`ContextStoreSink`] backed by `<session_dir>/contexts.jsonl`.
///
/// Bound to a single typed `Item` domain, holds an exclusive OS file lock for its
/// lifetime, enforces the `ContextId <-> Context<Item>` bijection via Rust value
/// equality (`Eq`), verifies decode-on-write round-trip parity before appending
/// with [`File::sync_data`], and rolls back or poisons on write failure so
/// referencing `Fact`s never outrun durable context persistence.
#[derive(Debug)]
pub struct FileContextLog<Item = String> {
    dir: PathBuf,
    path: PathBuf,
    file: LockedFile,
    committed_len: u64,
    line_count: usize,
    poisoned_reason: Option<String>,
    max_line_bytes: usize,
    max_entries: usize,
    max_lines: usize,
    hash_builder: RandomState,
    persisted_entries: HashMap<ContextId, Context<Item>>,
    persisted_index: HashMap<u64, Vec<ContextId>>,
}

impl<Item: Clone + Eq + Hash + ContextItemBytes + serde::de::DeserializeOwned>
    FileContextLog<Item>
{
    /// Open or initialize `<dir>/contexts.jsonl` with an exclusive OS file lock and
    /// replay all persisted entries into a restored [`ContextStore`].
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Backend`] when `dir` is invalid, another writer holds
    /// the lock, I/O fails, or existing log content fails validation.
    pub fn open(dir: impl AsRef<Path>) -> Result<(Self, ContextStore<Item>), StoreError> {
        let dir = dir.as_ref().to_path_buf();
        ensure_session_dir(&dir)?;
        let canonical_dir = canonicalize_session_dir(&dir)?;
        let path = dir.join(CONTEXT_LOG_FILE_NAME);
        let lock_path = canonical_dir.join(CONTEXT_LOG_FILE_NAME);
        let mut file = LockedFile::open_or_create_locked(&lock_path, "open context log")?;
        sync_dir(&canonical_dir)?;
        let replayed = parse_context_log_reader_with_policy::<_, Item>(
            BufReader::new(file.as_file()),
            &path,
            MAX_CONTEXT_LOG_LINE_BYTES,
            MAX_CONTEXT_LOG_ENTRIES,
            MAX_CONTEXT_LOG_LINES,
            TrailingLinePolicy::IgnoreIncomplete,
        )?;
        if replayed.tail_health.is_torn() {
            file.as_file_mut()
                .set_len(replayed.committed_len)
                .and_then(|()| file.as_file_mut().sync_data())
                .map_err(|err| {
                    io_backend_error("truncate incomplete trailing context log line", &path, &err)
                })?;
        }
        Ok(Self::from_locked_replayed(dir, path, file, replayed))
    }

    fn from_locked_replayed(
        dir: PathBuf,
        path: PathBuf,
        file: LockedFile,
        replayed: ReplayedContextLog<Item>,
    ) -> (Self, ContextStore<Item>) {
        let hash_builder = RandomState::new();
        let mut persisted_index: HashMap<u64, Vec<ContextId>> =
            HashMap::with_capacity(replayed.persisted_entries.len());
        for (&id, ctx) in &replayed.persisted_entries {
            let hash = hash_builder.hash_one(ctx);
            persisted_index.entry(hash).or_default().push(id);
        }
        (
            Self {
                dir,
                path,
                file,
                committed_len: replayed.committed_len,
                line_count: replayed.line_count,
                poisoned_reason: None,
                max_line_bytes: MAX_CONTEXT_LOG_LINE_BYTES,
                max_entries: MAX_CONTEXT_LOG_ENTRIES,
                max_lines: MAX_CONTEXT_LOG_LINES,
                hash_builder,
                persisted_entries: replayed.persisted_entries,
                persisted_index,
            },
            replayed.store,
        )
    }

    /// Read and replay `<dir>/contexts.jsonl` without acquiring the exclusive
    /// writer lock, enabling live read-only observability while a `Session` runs.
    ///
    /// Returns an empty [`ContextStore`] when `contexts.jsonl` does not yet exist.
    ///
    /// # Eventual Consistency
    ///
    /// This lock-free reader is strictly for live observability and status
    /// inspection, never for durable recovery or write authority. Because an
    /// active writer appends via `write_all` followed by `sync_data` (rolling
    /// back on I/O failure), a concurrent reader may observe a freshly appended
    /// newline-terminated line before `sync_data` finishes. An incomplete
    /// trailing line without `\n` observed mid-flush is ignored while corrupt
    /// complete lines and bound violations fail closed.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Backend`] when `dir` is invalid or missing, I/O fails,
    /// or any complete line fails validation.
    pub fn load_readonly(dir: impl AsRef<Path>) -> Result<ContextStore<Item>, StoreError> {
        Self::load_readonly_with_health(dir).map(|(store, _)| store)
    }

    /// Read and replay `<dir>/contexts.jsonl` without acquiring the exclusive
    /// writer lock, returning both the [`ContextStore`] and [`LogTailHealth`].
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Backend`] when `dir` is invalid or missing, I/O fails,
    /// or any complete line fails validation.
    pub fn load_readonly_with_health(
        dir: impl AsRef<Path>,
    ) -> Result<(ContextStore<Item>, LogTailHealth), StoreError> {
        let dir = dir.as_ref();
        ensure_existing_session_dir(dir)?;
        let path = dir.join(CONTEXT_LOG_FILE_NAME);
        let file = match File::open(&path) {
            Ok(file) => file,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                return Ok((ContextStore::new(), LogTailHealth::Clean));
            }
            Err(err) => return Err(io_backend_error("open context log read-only", &path, &err)),
        };
        let replayed = parse_context_log_reader_with_policy::<_, Item>(
            BufReader::new(&file),
            &path,
            MAX_CONTEXT_LOG_LINE_BYTES,
            MAX_CONTEXT_LOG_ENTRIES,
            MAX_CONTEXT_LOG_LINES,
            TrailingLinePolicy::IgnoreIncomplete,
        )?;
        Ok((replayed.store, replayed.tail_health))
    }
}

impl<Item> FileContextLog<Item> {
    fn ensure_not_poisoned(&self) -> Result<(), StoreError> {
        if let Some(reason) = &self.poisoned_reason {
            return Err(StoreError::Backend(format!("context log is poisoned: {reason}")));
        }
        Ok(())
    }

    fn ensure_line_capacity(&self) -> Result<(), StoreError> {
        if self.line_count >= self.max_lines {
            return Err(StoreError::Backend(format!(
                "context log `{}` line count exceeds maximum {}",
                self.path.display(),
                self.max_lines
            )));
        }
        Ok(())
    }

    fn append_with_op(
        &mut self,
        expected_len: usize,
        write_op: impl FnOnce(&mut File) -> io::Result<()>,
    ) -> Result<(), StoreError> {
        match append_with_rollback(
            self.file.as_file_mut(),
            self.committed_len,
            &self.path,
            write_op,
        ) {
            Ok(()) => {
                self.committed_len = self
                    .committed_len
                    .saturating_add(u64::try_from(expected_len).unwrap_or(u64::MAX));
                self.line_count = self.line_count.saturating_add(1);
                Ok(())
            }
            Err(AppendRollbackError::RolledBack(err)) => Err(err),
            Err(AppendRollbackError::Poisoned(err)) => {
                self.poisoned_reason = Some(err.to_string());
                Err(err)
            }
        }
    }

    /// Durably record an explicit `next_id` allocation watermark in `contexts.jsonl`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the log is poisoned, at its line cap, exceeds
    /// the line byte budget, or disk persistence fails.
    pub fn persist_watermark(&mut self, next_id: Option<ContextId>) -> Result<(), StoreError> {
        self.ensure_not_poisoned()?;
        self.ensure_line_capacity()?;
        let line = encode_jsonl_line(
            &ContextLogLineRef::<()>::Watermark { next_id },
            self.max_line_bytes,
        )?;
        self.append_with_op(line.len(), |file| {
            file.write_all(&line).and_then(|()| file.sync_data())
        })
    }

    /// Borrow the owning `Session` directory path.
    #[inline]
    #[must_use]
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Borrow the full path to `contexts.jsonl`.
    #[inline]
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Return the number of distinct [`ContextId`] entries durably persisted in this log.
    #[inline]
    #[must_use]
    pub fn len(&self) -> usize {
        self.persisted_entries.len()
    }

    /// Return `true` when zero context entries have been persisted.
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.persisted_entries.is_empty()
    }

    /// Return `true` when a failed write rollback poisoned this log against further writes.
    #[inline]
    #[must_use]
    pub const fn is_poisoned(&self) -> bool {
        self.poisoned_reason.is_some()
    }
}

struct ReplayedContextLog<Item> {
    store: ContextStore<Item>,
    persisted_entries: HashMap<ContextId, Context<Item>>,
    committed_len: u64,
    line_count: usize,
    tail_health: LogTailHealth,
}

impl<Item> ReplayedContextLog<Item> {
    fn empty() -> Self {
        Self {
            store: ContextStore::new(),
            persisted_entries: HashMap::new(),
            committed_len: 0,
            line_count: 0,
            tail_health: LogTailHealth::Clean,
        }
    }
}

impl<Item: Clone + Eq + Hash + ContextItemBytes + serde::Serialize + serde::de::DeserializeOwned>
    ContextStoreSink<Item> for FileContextLog<Item>
{
    fn persist_context(
        &mut self,
        id: ContextId,
        context: &Context<Item>,
    ) -> Result<(), StoreError> {
        self.ensure_not_poisoned()?;
        self.ensure_line_capacity()?;
        if context.check_byte_limit().is_err() {
            return Err(StoreError::RecordTooLarge {
                actual: context.total_payload_bytes(),
                limit: MAX_CONTEXT_TOTAL_BYTES,
            });
        }
        if self.persisted_entries.contains_key(&id) {
            return Err(StoreError::Backend(format!(
                "context id {id} is already persisted in `{}`",
                self.path.display()
            )));
        }
        if self.persisted_entries.len() >= self.max_entries {
            return Err(StoreError::Backend(format!(
                "context log `{}` entry count exceeds maximum {}",
                self.path.display(),
                self.max_entries
            )));
        }
        let hash = self.hash_builder.hash_one(context);
        if let Some(existing) = self.persisted_index.get(&hash).and_then(|bucket| {
            bucket.iter().copied().find(|existing_id| {
                self.persisted_entries.get(existing_id).is_some_and(|stored| stored == context)
            })
        }) {
            return Err(StoreError::Backend(format!(
                "duplicate context value already persisted under id {existing} in `{}`",
                self.path.display()
            )));
        }
        let line =
            encode_jsonl_line(&ContextLogLineRef::Entry { id, context }, self.max_line_bytes)?;
        let raw_body = &line[..line.len().saturating_sub(1)];
        match serde_json::from_slice::<ContextLogLine<Item>>(raw_body) {
            Ok(ContextLogLine::Entry { id: decoded_id, context: decoded_ctx })
                if decoded_id == id && decoded_ctx == *context => {}
            Ok(_) => {
                return Err(StoreError::InvalidRecord(format!(
                    "context entry {id} failed round-trip decode equality in `{}`",
                    self.path.display()
                )));
            }
            Err(err) => {
                return Err(StoreError::InvalidRecord(format!(
                    "context entry {id} is not readable by context log decoder in `{}`: {err}",
                    self.path.display()
                )));
            }
        }
        self.append_with_op(line.len(), |file| {
            file.write_all(&line).and_then(|()| file.sync_data())
        })?;
        drop(self.persisted_entries.insert(id, context.clone()));
        self.persisted_index.entry(hash).or_default().push(id);
        Ok(())
    }

    fn ensure_persisted(
        &mut self,
        id: ContextId,
        context: &Context<Item>,
    ) -> Result<(), StoreError> {
        self.ensure_not_poisoned()?;
        match self.persisted_entries.get(&id) {
            Some(existing) if existing == context => Ok(()),
            Some(_) => Err(StoreError::Backend(format!(
                "context id {id} in memory does not match durable entry in `{}`",
                self.path.display()
            ))),
            None => Err(StoreError::Backend(format!(
                "context id {id} is not durably persisted in `{}`",
                self.path.display()
            ))),
        }
    }
}

#[cfg(test)]
fn parse_context_log_reader<
    R: BufRead,
    Item: Clone + Eq + Hash + ContextItemBytes + serde::de::DeserializeOwned,
>(
    reader: R,
    path: &Path,
    max_line_bytes: usize,
    max_entries: usize,
    max_lines: usize,
) -> Result<ReplayedContextLog<Item>, StoreError> {
    parse_context_log_reader_with_policy(
        reader,
        path,
        max_line_bytes,
        max_entries,
        max_lines,
        TrailingLinePolicy::FailClosed,
    )
}

fn parse_context_log_reader_with_policy<
    R: BufRead,
    Item: Clone + Eq + Hash + ContextItemBytes + serde::de::DeserializeOwned,
>(
    mut reader: R,
    path: &Path,
    max_line_bytes: usize,
    max_entries: usize,
    max_lines: usize,
    trailing_policy: TrailingLinePolicy,
) -> Result<ReplayedContextLog<Item>, StoreError> {
    let mut entries = Vec::new();
    let mut watermark: Option<Option<ContextId>> = None;
    let mut committed_len = 0u64;
    let mut line_num = 0usize;
    let mut tail_health = LogTailHealth::Clean;

    loop {
        let line = match read_bounded_line(
            &mut reader,
            path,
            max_line_bytes,
            line_num + 1,
            trailing_policy,
        )? {
            BoundedLine::Eof => break,
            BoundedLine::IncompleteTrailing => {
                tail_health = LogTailHealth::TornTrailingLine;
                break;
            }
            BoundedLine::Complete(line) => line,
        };
        if line_num >= max_lines {
            return Err(StoreError::Backend(format!(
                "context log `{}` line count exceeds maximum {max_lines}",
                path.display()
            )));
        }
        line_num += 1;
        let raw_line_len = u64::try_from(line.len()).unwrap_or(u64::MAX).saturating_add(1);
        committed_len = committed_len.saturating_add(raw_line_len);
        let parsed: ContextLogLine<Item> = serde_json::from_slice(&line).map_err(|err| {
            StoreError::Backend(format!(
                "corrupt context log `{}` line {line_num}: {err}",
                path.display()
            ))
        })?;
        match parsed {
            ContextLogLine::Entry { id, context } => {
                if entries.len() >= max_entries {
                    return Err(StoreError::Backend(format!(
                        "context log `{}` entry count exceeds maximum {max_entries}",
                        path.display()
                    )));
                }
                if context.check_byte_limit().is_err() {
                    let err = symbiote_context::ContextStoreError::ByteLimitExceeded {
                        id,
                        actual: context.total_payload_bytes(),
                        max: MAX_CONTEXT_TOTAL_BYTES,
                    };
                    return Err(StoreError::Backend(format!(
                        "invalid context log `{}` line {line_num}: {err}",
                        path.display()
                    )));
                }
                entries.push((id, context));
            }
            ContextLogLine::Watermark { next_id } => {
                watermark = Some(next_id);
            }
        }
    }

    let max_id = entries.iter().map(|(id, _)| *id).max();
    let store = match watermark {
        Some(explicit_next_id) => {
            let effective_next = match (max_id, explicit_next_id) {
                (Some(hi), Some(w)) if w <= hi => ContextId::try_new(hi.into_inner() + 1).ok(),
                (_, w) => w,
            };
            ContextStore::from_entries_with_next_id(entries, effective_next)
        }
        None => ContextStore::from_entries(entries),
    }
    .map_err(|err| {
        StoreError::Backend(format!("invalid context log `{}`: {err}", path.display()))
    })?;

    let persisted_entries: HashMap<ContextId, Context<Item>> =
        store.entries().into_iter().collect();

    Ok(ReplayedContextLog {
        store,
        persisted_entries,
        committed_len,
        line_count: line_num,
        tail_health,
    })
}

/// Single durable owner coupling a typed [`ContextStore<Item>`] with its
/// append-only [`FileContextLog<Item>`].
///
/// Exposes read-only lookup and a single durable [`Self::intern`] operation so
/// callers cannot intern unlogged [`Context`] values ahead of durable
/// persistence.
#[derive(Debug)]
pub struct DurableContextStore<Item = String> {
    log: FileContextLog<Item>,
    store: ContextStore<Item>,
}

impl<Item: Clone + Eq + Hash + ContextItemBytes + serde::de::DeserializeOwned>
    DurableContextStore<Item>
{
    /// Open or initialize `<dir>/contexts.jsonl` and construct a coupled
    /// [`DurableContextStore`] owning both the replayed [`ContextStore`] and
    /// its exclusive-locked [`FileContextLog`].
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the context log cannot be opened, locked, or
    /// validated.
    pub fn open(dir: impl AsRef<Path>) -> Result<Self, StoreError> {
        let (log, store) = FileContextLog::<Item>::open(dir)?;
        Ok(Self { log, store })
    }
}

impl<Item: Clone + Eq + Hash + ContextItemBytes + serde::Serialize + serde::de::DeserializeOwned>
    DurableContextStore<Item>
{
    /// Intern `context`, persisting any newly allocated binding to
    /// `contexts.jsonl` before committing it to the local [`ContextStore`].
    ///
    /// Existing equal [`Context`] values reuse their first [`ContextId`] without
    /// appending duplicate lines.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when durable persistence fails. Returns
    /// `Ok(Err(ContextError))` when [`ContextId`] space or store capacity is exhausted.
    pub fn intern(
        &mut self,
        context: Context<Item>,
    ) -> Result<Result<ContextId, ContextError>, StoreError> {
        let log = &mut self.log;
        self.store.intern_with_persist(context, |id, ctx| log.persist_context(id, ctx))
    }
}

impl<Item: Eq + Hash> DurableContextStore<Item> {
    /// Look up the [`ContextId`] of an already-persisted [`Context`] by value equality.
    #[inline]
    #[must_use]
    pub fn find_id(&self, context: &Context<Item>) -> Option<ContextId> {
        self.store.find_id(context)
    }
}

impl<Item> DurableContextStore<Item> {
    /// Look up an interned [`Context`] by [`ContextId`].
    #[inline]
    #[must_use]
    pub fn get(&self, id: ContextId) -> Option<&Context<Item>> {
        self.store.get(id)
    }

    /// Return the number of durably interned [`Context`] entries.
    #[inline]
    #[must_use]
    pub fn len(&self) -> usize {
        self.store.len()
    }

    /// Return `true` when zero [`Context`] entries have been interned.
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.store.is_empty()
    }

    /// Return the next [`ContextId`] that will be allocated on a fresh [`Self::intern`].
    #[inline]
    #[must_use]
    pub const fn next_id(&self) -> Option<ContextId> {
        self.store.next_id()
    }

    /// Borrow the underlying [`ContextStore`] read-only.
    #[inline]
    #[must_use]
    pub const fn contexts(&self) -> &ContextStore<Item> {
        &self.store
    }

    /// Borrow the underlying [`FileContextLog`] read-only.
    #[inline]
    #[must_use]
    pub const fn log(&self) -> &FileContextLog<Item> {
        &self.log
    }

    /// Decompose into the owned `(FileContextLog, ContextStore)` pair.
    #[inline]
    #[must_use]
    pub fn into_parts(self) -> (FileContextLog<Item>, ContextStore<Item>) {
        (self.log, self.store)
    }
}

struct PreparedSessionLogs<Item> {
    canonical_dir: PathBuf,
    dir_anchor: DirAnchor,
    event_path: PathBuf,
    context_path: PathBuf,
    pair: MaterializedLogPair,
    replayed_events: ReplayedLog,
    replayed_contexts: ReplayedContextLog<Item>,
}

impl<Item> PreparedSessionLogs<Item> {
    fn verify_identities(&self) -> Result<(), StoreError> {
        self.pair.verify_identities(
            &self.dir_anchor,
            &self.canonical_dir,
            &self.event_path,
            &self.context_path,
        )
    }
}

impl<Item: Clone + Eq + Hash + ContextItemBytes + serde::de::DeserializeOwned>
    PreparedSessionLogs<Item>
{
    fn into_stores(self) -> (FileEventLogStore, FileContextLog<Item>, ContextStore<Item>) {
        let event_store = FileEventLogStore::from_locked_replayed(
            self.canonical_dir.clone(),
            self.event_path,
            self.pair.event_file,
            self.replayed_events,
        );
        let (context_log, contexts) = FileContextLog::from_locked_replayed(
            self.canonical_dir,
            self.context_path,
            self.pair.context_file,
            self.replayed_contexts,
        );
        (event_store, context_log, contexts)
    }
}

/// Durable on-disk persistence bundle for one `Session` directory.
///
/// Manages `<dir>/event_log.jsonl` (via [`FileEventLogStore`]),
/// `<dir>/contexts.jsonl` (via [`FileContextLog`]), and
/// `<dir>/contexts.json` (via [`save_context_store`] and [`load_context_store`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionPersistence {
    dir: PathBuf,
}

impl SessionPersistence {
    /// Validate and initialize (creating if absent) a durable `Session` directory at `dir`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Backend`] when `dir` is empty or cannot be created.
    pub fn open(dir: impl AsRef<Path>) -> Result<Self, StoreError> {
        let dir = dir.as_ref().to_path_buf();
        ensure_session_dir(&dir)?;
        Ok(Self { dir })
    }

    /// Validate an existing `Session` directory at `dir` without creating it or
    /// acquiring any writer locks.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Backend`] when `dir` is empty, does not exist, or is not a directory.
    pub fn open_readonly(dir: impl AsRef<Path>) -> Result<Self, StoreError> {
        let dir = dir.as_ref().to_path_buf();
        ensure_existing_session_dir(&dir)?;
        Ok(Self { dir })
    }

    /// Borrow the `Session` directory path.
    #[inline]
    #[must_use]
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Return the path to `<dir>/event_log.jsonl`.
    #[inline]
    #[must_use]
    pub fn event_log_path(&self) -> PathBuf {
        self.dir.join(EVENT_LOG_FILE_NAME)
    }

    /// Return the path to `<dir>/contexts.json`.
    #[inline]
    #[must_use]
    pub fn contexts_path(&self) -> PathBuf {
        self.dir.join(CONTEXTS_FILE_NAME)
    }

    /// Return the path to `<dir>/contexts.jsonl`.
    #[inline]
    #[must_use]
    pub fn context_log_path(&self) -> PathBuf {
        self.dir.join(CONTEXT_LOG_FILE_NAME)
    }

    /// Open and replay the session's durable [`FileEventLogStore`].
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the log file cannot be opened or fails validation.
    pub fn open_event_log(&self) -> Result<FileEventLogStore, StoreError> {
        FileEventLogStore::open(&self.dir)
    }

    /// Open and replay the session's append-only [`FileContextLog`] alongside
    /// its restored [`ContextStore`].
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the context log cannot be opened, locked, or validated.
    pub fn open_context_log<
        Item: Clone + Eq + Hash + ContextItemBytes + serde::Serialize + serde::de::DeserializeOwned,
    >(
        &self,
    ) -> Result<(FileContextLog<Item>, ContextStore<Item>), StoreError> {
        FileContextLog::<Item>::open(&self.dir)
    }

    /// Acquire exclusive writer locks on both `event_log.jsonl` and
    /// `contexts.jsonl` before validating either log or truncating any torn
    /// trailing line.
    ///
    /// Existing files are locked first without creating missing files so lock
    /// contention or validation failure on either log fails closed with zero
    /// new files and zero mutated or truncated bytes.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when acquiring either exclusive lock, parsing
    /// either log, or syncing/truncating fails.
    pub fn open_session_logs<
        Item: Clone + Eq + Hash + ContextItemBytes + serde::de::DeserializeOwned,
    >(
        &self,
    ) -> Result<(FileEventLogStore, FileContextLog<Item>, ContextStore<Item>), StoreError> {
        self.open_session_logs_with_guard::<Item, StoreError, _>(|_, _| Ok(()))
    }

    /// Acquire exclusive writer locks on both `event_log.jsonl` and
    /// `contexts.jsonl`, parse and validate both logs without mutating either
    /// file, invoke `guard(&event_snapshot, &contexts)` under both locks, and
    /// only create missing log files or truncate torn trailing lines once
    /// `guard` succeeds.
    ///
    /// # Errors
    ///
    /// Returns `E` when locking, parsing, `guard`, or durability sync fails;
    /// any failure prior to `guard` returning `Ok(())` leaves persisted files
    /// byte-for-byte unchanged.
    pub fn open_session_logs_with_guard<Item, E, F>(
        &self,
        guard: F,
    ) -> Result<(FileEventLogStore, FileContextLog<Item>, ContextStore<Item>), E>
    where
        Item: Clone + Eq + Hash + ContextItemBytes + serde::de::DeserializeOwned,
        E: From<StoreError>,
        F: FnOnce(&EventLogSnapshot, &ContextStore<Item>) -> Result<(), E>,
    {
        self.open_session_logs_with_ops(
            |_canonical_dir, snapshot, contexts| guard(snapshot, contexts),
            PairMaterializeOps {
                sync_dir: DirAnchor::sync_all,
                truncate: truncate_and_sync_file,
                remove: remove_path,
            },
        )
    }

    /// Acquire exclusive writer locks on both `event_log.jsonl` and
    /// `contexts.jsonl` inside one canonicalized directory identity, invoke
    /// `guard(&canonical_dir, &event_snapshot, &contexts)` before any mutation,
    /// materialize missing logs and repair torn trailing lines, verify both log
    /// identities, and invoke `commit(&canonical_dir, &verify_logs)` while both
    /// exclusive locks remain held.
    ///
    /// If final log identity verification fails after `commit` succeeds,
    /// `rollback_commit` runs while both exclusive locks remain held before
    /// newly created log files are rolled back.
    ///
    /// # Errors
    ///
    /// Returns `E` when locking, parsing, `guard`, materialization, durability
    /// sync, `commit`, or post-commit verification fails. If rolling back the
    /// committed artifact or newly created logs also fails, returns
    /// `E::from(StoreError::Backend(...))` detailing every error.
    pub fn open_session_logs_with_commit<Item, E, G, C, RB, T>(
        &self,
        guard: G,
        commit: C,
        rollback_commit: RB,
    ) -> Result<(FileEventLogStore, FileContextLog<Item>, ContextStore<Item>), E>
    where
        Item: Clone + Eq + Hash + ContextItemBytes + serde::de::DeserializeOwned,
        E: From<StoreError> + core::fmt::Display,
        G: FnOnce(&Path, &EventLogSnapshot, &ContextStore<Item>) -> Result<(), E>,
        C: FnOnce(&Path, &dyn Fn() -> Result<(), StoreError>) -> Result<T, E>,
        RB: FnOnce(T) -> Result<(), E>,
    {
        self.open_session_logs_with_commit_ops(
            guard,
            commit,
            rollback_commit,
            PairMaterializeOps {
                sync_dir: DirAnchor::sync_all,
                truncate: truncate_and_sync_file,
                remove: remove_path,
            },
            remove_path,
        )
    }

    fn open_session_logs_with_commit_ops<Item, E, G, C, RB, T, S, TR, R, CR>(
        &self,
        guard: G,
        commit: C,
        rollback_commit: RB,
        mut ops: PairMaterializeOps<S, TR, R>,
        commit_remove: CR,
    ) -> Result<(FileEventLogStore, FileContextLog<Item>, ContextStore<Item>), E>
    where
        Item: Clone + Eq + Hash + ContextItemBytes + serde::de::DeserializeOwned,
        E: From<StoreError> + core::fmt::Display,
        G: FnOnce(&Path, &EventLogSnapshot, &ContextStore<Item>) -> Result<(), E>,
        C: FnOnce(&Path, &dyn Fn() -> Result<(), StoreError>) -> Result<T, E>,
        RB: FnOnce(T) -> Result<(), E>,
        S: FnMut(&DirAnchor, &Path) -> Result<(), StoreError>,
        TR: FnMut(&mut File, u64) -> io::Result<()>,
        R: FnMut(&Path) -> io::Result<()>,
        CR: FnMut(&Path) -> io::Result<()>,
    {
        let prepared = self.prepare_session_logs_with_ops(guard, &mut ops)?;
        let verify_logs = || prepared.verify_identities();
        let commit_res = match commit(&prepared.canonical_dir, &verify_logs) {
            Ok(committed) => match prepared.verify_identities().map_err(E::from) {
                Ok(()) => {
                    drop(committed);
                    Ok(())
                }
                Err(verify_err) => Err(match rollback_commit(committed) {
                    Ok(()) => verify_err,
                    Err(rb_err) => E::from(StoreError::Backend(format!(
                        "{verify_err}; failed to roll back commit: {rb_err}"
                    ))),
                }),
            },
            Err(err) => Err(err),
        };
        if let Err(err) = commit_res {
            return Err(
                match prepared.pair.rollback_created_with(
                    &prepared.dir_anchor,
                    &prepared.canonical_dir,
                    &prepared.event_path,
                    &prepared.context_path,
                    commit_remove,
                    &mut ops.sync_dir,
                ) {
                    Ok(()) => err,
                    Err(cleanup_err) => E::from(StoreError::Backend(format!(
                        "{err}; failed to roll back logs: {cleanup_err}"
                    ))),
                },
            );
        }
        Ok(prepared.into_stores())
    }

    #[cfg(test)]
    fn open_session_logs_with_hook_and_ops<Item, E, F, B, S, T, R>(
        &self,
        guard: F,
        before_context_create: B,
        mut ops: PairMaterializeOps<S, T, R>,
    ) -> Result<(FileEventLogStore, FileContextLog<Item>, ContextStore<Item>), E>
    where
        Item: Clone + Eq + Hash + ContextItemBytes + serde::de::DeserializeOwned,
        E: From<StoreError>,
        F: FnOnce(&Path, &EventLogSnapshot, &ContextStore<Item>) -> Result<(), E>,
        B: FnOnce(&Path),
        S: FnMut(&DirAnchor, &Path) -> Result<(), StoreError>,
        T: FnMut(&mut File, u64) -> io::Result<()>,
        R: FnMut(&Path) -> io::Result<()>,
    {
        self.prepare_session_logs_with_hook_and_ops(guard, before_context_create, &mut ops)
            .map(PreparedSessionLogs::into_stores)
    }

    fn open_session_logs_with_ops<Item, E, F, S, T, R>(
        &self,
        guard: F,
        mut ops: PairMaterializeOps<S, T, R>,
    ) -> Result<(FileEventLogStore, FileContextLog<Item>, ContextStore<Item>), E>
    where
        Item: Clone + Eq + Hash + ContextItemBytes + serde::de::DeserializeOwned,
        E: From<StoreError>,
        F: FnOnce(&Path, &EventLogSnapshot, &ContextStore<Item>) -> Result<(), E>,
        S: FnMut(&DirAnchor, &Path) -> Result<(), StoreError>,
        T: FnMut(&mut File, u64) -> io::Result<()>,
        R: FnMut(&Path) -> io::Result<()>,
    {
        self.prepare_session_logs_with_ops(guard, &mut ops).map(PreparedSessionLogs::into_stores)
    }

    fn prepare_session_logs_with_ops<Item, E, F, S, T, R>(
        &self,
        guard: F,
        ops: &mut PairMaterializeOps<S, T, R>,
    ) -> Result<PreparedSessionLogs<Item>, E>
    where
        Item: Clone + Eq + Hash + ContextItemBytes + serde::de::DeserializeOwned,
        E: From<StoreError>,
        F: FnOnce(&Path, &EventLogSnapshot, &ContextStore<Item>) -> Result<(), E>,
        S: FnMut(&DirAnchor, &Path) -> Result<(), StoreError>,
        T: FnMut(&mut File, u64) -> io::Result<()>,
        R: FnMut(&Path) -> io::Result<()>,
    {
        self.prepare_session_logs_with_hook_and_ops(guard, |_| {}, ops)
    }

    fn prepare_session_logs_with_hook_and_ops<Item, E, F, B, S, T, R>(
        &self,
        guard: F,
        before_context_create: B,
        ops: &mut PairMaterializeOps<S, T, R>,
    ) -> Result<PreparedSessionLogs<Item>, E>
    where
        Item: Clone + Eq + Hash + ContextItemBytes + serde::de::DeserializeOwned,
        E: From<StoreError>,
        F: FnOnce(&Path, &EventLogSnapshot, &ContextStore<Item>) -> Result<(), E>,
        B: FnOnce(&Path),
        S: FnMut(&DirAnchor, &Path) -> Result<(), StoreError>,
        T: FnMut(&mut File, u64) -> io::Result<()>,
        R: FnMut(&Path) -> io::Result<()>,
    {
        ensure_session_dir(&self.dir).map_err(E::from)?;
        let (canonical_dir, dir_anchor) =
            canonicalize_and_anchor_dir(&self.dir).map_err(E::from)?;
        let event_path = canonical_dir.join(EVENT_LOG_FILE_NAME);
        let context_path = canonical_dir.join(CONTEXT_LOG_FILE_NAME);

        let event_existing = LockedFile::try_open_existing_locked_in_dir_with_hook(
            &dir_anchor,
            &canonical_dir,
            &event_path,
            "open event log",
            || {},
        )
        .map_err(E::from)?;
        let context_existing = LockedFile::try_open_existing_locked_in_dir_with_hook(
            &dir_anchor,
            &canonical_dir,
            &context_path,
            "open context log",
            || {},
        )
        .map_err(E::from)?;

        let replayed_events = match &event_existing {
            Some(file) => parse_event_log_reader_with_policy(
                BufReader::new(file.as_file()),
                &event_path,
                EventLogReplayLimits {
                    line_bytes: MAX_EVENT_LOG_LINE_BYTES,
                    rejected_events: MAX_REJECTED_EVENTS,
                    rejected_reason_bytes: MAX_REJECTED_REASON_TOTAL_BYTES,
                },
                TrailingLinePolicy::IgnoreIncomplete,
            )
            .map_err(E::from)?,
            None => ReplayedLog::empty(),
        };
        let replayed_contexts = match &context_existing {
            Some(file) => parse_context_log_reader_with_policy::<_, Item>(
                BufReader::new(file.as_file()),
                &context_path,
                MAX_CONTEXT_LOG_LINE_BYTES,
                MAX_CONTEXT_LOG_ENTRIES,
                MAX_CONTEXT_LOG_LINES,
                TrailingLinePolicy::IgnoreIncomplete,
            )
            .map_err(E::from)?,
            None => ReplayedContextLog::empty(),
        };

        let snapshot = EventLogSnapshot {
            accepted: replayed_events.causal_log.accepted().to_vec(),
            rejected: replayed_events.rejected.iter().map(|(id, _)| *id).collect(),
        };
        guard(&canonical_dir, &snapshot, &replayed_contexts.store)?;
        dir_anchor.ensure_matches(&canonical_dir).map_err(E::from)?;
        if let Some(ref file) = event_existing {
            ensure_locked_file_still_at_path(file.as_file(), &event_path).map_err(E::from)?;
        }
        if let Some(ref file) = context_existing {
            ensure_locked_file_still_at_path(file.as_file(), &context_path).map_err(E::from)?;
        }

        let spec = PairMaterializeSpec {
            dir: &canonical_dir,
            event_path: &event_path,
            context_path: &context_path,
            event_truncate_len: replayed_events
                .tail_health
                .is_torn()
                .then_some(replayed_events.committed_len),
            context_truncate_len: replayed_contexts
                .tail_health
                .is_torn()
                .then_some(replayed_contexts.committed_len),
        };
        let pair = LockedFile::materialize_and_repair_pair_with_ops(
            &spec,
            &dir_anchor,
            event_existing,
            context_existing,
            before_context_create,
            ops,
        )
        .map_err(E::from)?;

        Ok(PreparedSessionLogs {
            canonical_dir,
            dir_anchor,
            event_path,
            context_path,
            pair,
            replayed_events,
            replayed_contexts,
        })
    }

    /// Open and replay the session's coupled [`DurableContextStore`] owning both
    /// the typed [`ContextStore`] and its exclusive-locked [`FileContextLog`].
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the context log cannot be opened, locked, or validated.
    pub fn open_durable_context_store<
        Item: Clone + Eq + Hash + ContextItemBytes + serde::de::DeserializeOwned,
    >(
        &self,
    ) -> Result<DurableContextStore<Item>, StoreError> {
        DurableContextStore::<Item>::open(&self.dir)
    }

    /// Atomically persist `contexts` to `<dir>/contexts.json`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when serialization, sync, or atomic rename fails.
    pub fn save_contexts<Item: Clone + Eq + serde::Serialize>(
        &self,
        contexts: &ContextStore<Item>,
    ) -> Result<(), StoreError> {
        save_context_store(self.contexts_path(), contexts)
    }

    /// Load the durable [`ContextStore`] snapshot from `<dir>/contexts.json`.
    ///
    /// Returns an empty [`ContextStore`] when the file does not yet exist.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the snapshot fails reading or validation.
    pub fn load_contexts<Item: serde::de::DeserializeOwned + Eq + Hash + ContextItemBytes>(
        &self,
    ) -> Result<ContextStore<Item>, StoreError> {
        load_context_store(self.contexts_path())
    }

    /// Read and validate `<dir>/event_log.jsonl` without acquiring the exclusive
    /// writer lock, allowing live observability while a `Session` runs.
    ///
    /// Delegates to [`FileEventLogStore::load_snapshot_readonly`]; because no
    /// writer lock is held, a concurrent reader may observe an appended line
    /// before `sync_data` completes and ignores an incomplete trailing line
    /// caught mid-flush.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the event log is missing, unreadable, or corrupt.
    pub fn load_readonly_event_log_snapshot(&self) -> Result<EventLogSnapshot, StoreError> {
        FileEventLogStore::load_snapshot_readonly(&self.dir)
    }

    /// Read and validate `<dir>/event_log.jsonl` without acquiring the exclusive
    /// writer lock, returning both the [`EventLogSnapshot`] and [`LogTailHealth`].
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the event log is missing, unreadable, or corrupt.
    pub fn load_readonly_event_log_snapshot_with_health(
        &self,
    ) -> Result<(EventLogSnapshot, LogTailHealth), StoreError> {
        FileEventLogStore::load_snapshot_readonly_with_health(&self.dir)
    }

    /// Read and replay `<dir>/contexts.jsonl` (falling back to `<dir>/contexts.json`
    /// when no append-only context log exists) without acquiring writer locks.
    ///
    /// Delegates to [`FileContextLog::load_readonly`] when `contexts.jsonl`
    /// exists; because no writer lock is held, a concurrent reader may observe
    /// an appended line before `sync_data` completes and ignores an incomplete
    /// trailing line caught mid-flush.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the stored contexts fail reading or validation.
    pub fn load_readonly_contexts<
        Item: Clone + Eq + Hash + ContextItemBytes + serde::Serialize + serde::de::DeserializeOwned,
    >(
        &self,
    ) -> Result<ContextStore<Item>, StoreError> {
        self.load_readonly_contexts_with_health().map(|(store, _)| store)
    }

    /// Read and replay `<dir>/contexts.jsonl` (or legacy `<dir>/contexts.json`)
    /// without acquiring writer locks, returning both the [`ContextStore`] and
    /// [`LogTailHealth`].
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the stored contexts fail reading or validation.
    pub fn load_readonly_contexts_with_health<
        Item: Clone + Eq + Hash + ContextItemBytes + serde::Serialize + serde::de::DeserializeOwned,
    >(
        &self,
    ) -> Result<(ContextStore<Item>, LogTailHealth), StoreError> {
        if self.context_log_path().exists() {
            FileContextLog::<Item>::load_readonly_with_health(&self.dir)
        } else {
            self.load_contexts().map(|store| (store, LogTailHealth::Clean))
        }
    }
}

enum AppendRollbackError {
    RolledBack(StoreError),
    Poisoned(StoreError),
}

fn append_with_rollback(
    file: &mut File,
    prev_len: u64,
    path: &Path,
    write_op: impl FnOnce(&mut File) -> io::Result<()>,
) -> Result<(), AppendRollbackError> {
    match write_op(file) {
        Ok(()) => Ok(()),
        Err(write_err) => {
            let original = io_backend_error("persist log line", path, &write_err);
            match file.set_len(prev_len).and_then(|()| file.sync_data()) {
                Ok(()) => Err(AppendRollbackError::RolledBack(original)),
                Err(rollback_err) => {
                    Err(AppendRollbackError::Poisoned(StoreError::Backend(format!(
                        "failed to persist log line `{}` ({write_err}) and rollback to offset {prev_len} failed ({rollback_err})",
                        path.display()
                    ))))
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs::{self, File};
    use std::io::{self, Cursor};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    use symbiote_context::{Context, ContextId, ContextStore};
    use symbiote_event_log::{Accepted, EventId, Proposal};
    use symbiote_kernel::{
        CapabilityId, Command, ExecutionState, Fact, JobId, ROOT_SCOPE_ID, SessionId,
    };
    use symbiote_petri::{
        GuardTag, InputPort, PetriNet, PlaceId, Transition, TransitionId, WorkflowNet,
    };

    use super::{
        CONTEXT_LOG_FILE_NAME, CONTEXTS_FILE_NAME, DurableContextStore, EVENT_LOG_FILE_NAME,
        EventLogReplayLimits, FileContextLog, FileEventLogStore, LockedFile, SessionPersistence,
        encode_context_snapshot, encode_jsonl_line, load_context_store,
        load_context_store_with_limit, parse_context_log_reader, parse_event_log_reader,
        resolve_context_target, save_context_store, sync_dir, write_sync_and_rename,
        write_temp_and_rename,
    };
    use crate::domain::LogTailHealth;
    use crate::event_store::{ContextStoreSink, EventLogSnapshot, EventLogStore, StoreError};

    static TEMP_DIR_COUNTER: AtomicU64 = AtomicU64::new(0);
    const MAX_TEMP_DIR_ATTEMPTS: usize = 64;

    struct TempSessionDir {
        owned_parent: PathBuf,
        session_path: PathBuf,
    }

    impl TempSessionDir {
        fn new(label: &str) -> io::Result<Self> {
            Self::create_in(&std::env::temp_dir(), label, &TEMP_DIR_COUNTER, MAX_TEMP_DIR_ATTEMPTS)
        }

        fn create_in(
            base: &Path,
            label: &str,
            counter: &AtomicU64,
            max_attempts: usize,
        ) -> io::Result<Self> {
            let pid = std::process::id();
            for _ in 0..max_attempts {
                let seq = counter.fetch_add(1, Ordering::Relaxed);
                let owned_parent = base.join(format!("symbiote-runtime-{label}-{pid}-{seq}"));
                match fs::create_dir(&owned_parent) {
                    Ok(()) => {
                        let session_path = owned_parent.join("session");
                        return Ok(Self { owned_parent, session_path });
                    }
                    Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(err) => return Err(err),
                }
            }
            Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!(
                    "failed to create exclusive temp session dir under `{}` after {max_attempts} attempts",
                    base.display()
                ),
            ))
        }

        fn path(&self) -> &Path {
            &self.session_path
        }

        fn parent_path(&self) -> &Path {
            &self.owned_parent
        }
    }

    impl Drop for TempSessionDir {
        fn drop(&mut self) {
            drop(fs::remove_dir_all(&self.owned_parent));
        }
    }

    fn sample_two_accepted() -> Option<(Accepted<Fact>, Accepted<Fact>)> {
        let p1 = PlaceId::const_new::<1>();
        let p2 = PlaceId::const_new::<2>();
        let t1 = TransitionId::const_new::<1>();
        let tr = Transition::try_atomic(
            t1,
            vec![InputPort::dependency(p1, None)],
            vec![p2],
            CapabilityId::const_new::<1>(),
        )
        .ok()?;
        let net = PetriNet::try_new(vec![p1, p2], vec![tr]).ok()?;
        let workflow = WorkflowNet::try_new(net, p1, p2, Vec::new()).ok()?;
        let e1 = EventId::try_new(1, 1).ok()?;
        let e2 = EventId::try_new(1, 2).ok()?;
        let mut state = ExecutionState::new();
        let a1 = state
            .apply(Proposal::new(
                e1,
                Command::StartSession {
                    session: SessionId::const_new::<1>(),
                    workflow,
                    initial_context_id: ContextId::const_new::<1>(),
                    entry_outcome: GuardTag::const_new::<1>(),
                    run_salt: None,
                },
            ))
            .ok()?;
        let a2 = state
            .apply(Proposal::new(
                e2,
                Command::CreateJob {
                    scope: ROOT_SCOPE_ID,
                    job: JobId::const_new::<1>(),
                    transition: t1,
                    selected_indices: vec![0],
                },
            ))
            .ok()?;
        Some((a1, a2))
    }

    const fn test_limits(line_bytes: usize) -> EventLogReplayLimits {
        EventLogReplayLimits { line_bytes, rejected_events: 1024, rejected_reason_bytes: 64 * 1024 }
    }

    #[derive(Clone, PartialEq, Eq, Hash)]
    struct FailingSerialize;

    impl symbiote_context::ContextItemBytes for FailingSerialize {
        fn context_item_bytes(&self) -> usize {
            1
        }
    }

    impl serde::Serialize for FailingSerialize {
        fn serialize<S: serde::Serializer>(&self, _serializer: S) -> Result<S::Ok, S::Error> {
            Err(serde::ser::Error::custom("cannot serialize"))
        }
    }

    struct FailingReader;

    impl std::io::Read for FailingReader {
        fn read(&mut self, _buf: &mut [u8]) -> std::io::Result<usize> {
            Err(std::io::Error::other("simulated read failure"))
        }
    }

    mod file_event_log_store {
        use super::*;

        mod event_log_store {
            use std::collections::BTreeMap;

            use symbiote_atlas::{PatternId, PatternVersion};
            use symbiote_kernel::JobId;
            use symbiote_petri::GuardTag;

            use super::*;
            use crate::{
                AcceptedReportMetadata, ExpansionProposalIdentity, JobReportSeq, WorkerReportDigest,
            };

            mod persist_accepted_with_metadata {
                use super::*;

                #[test]
                fn persists_report_identity_atomically_across_reopen() {
                    let checked = (|| -> Option<()> {
                        let dir = TempSessionDir::new("event-metadata-roundtrip").ok()?;
                        let (ev1, ev2) = sample_two_accepted()?;
                        let pid = PatternId::try_new("pat/a".to_owned()).ok()?;
                        let j1 = JobId::const_new::<1>();
                        let s2 = JobReportSeq::const_new::<2>();
                        let meta = AcceptedReportMetadata {
                            report_digest: Some(WorkerReportDigest::from_parts(11, 22)),
                            expansion_identity: Some(ExpansionProposalIdentity::PatternRef {
                                id: pid,
                                version: Some(PatternVersion::const_new::<3>()),
                            }),
                            succeeded_outcome: Some(GuardTag::const_new::<1>()),
                            job_report_cursor: Some((j1, s2)),
                        };
                        {
                            let mut store = FileEventLogStore::open(dir.path()).ok()?;
                            assert_eq!(store.persist_accepted(&ev1), Ok(()));
                            assert_eq!(store.persist_accepted_with_metadata(&ev2, &meta), Ok(()));
                            assert_eq!(store.accepted_report_metadata(ev1.id()), None);
                            assert_eq!(
                                store.accepted_report_metadata(ev2.id()),
                                Some(meta.clone())
                            );
                            assert_eq!(store.job_report_cursors(), BTreeMap::from([(j1, s2)]));
                        }
                        let reopened = FileEventLogStore::open(dir.path()).ok()?;
                        assert_eq!(reopened.accepted_report_metadata(ev1.id()), None);
                        assert_eq!(reopened.accepted_report_metadata(ev2.id()), Some(meta));
                        assert_eq!(reopened.job_report_cursors(), BTreeMap::from([(j1, s2)]));
                        Some(())
                    })();
                    assert_eq!(checked, Some(()));
                }
            }

            mod accepted_report_metadata {
                use super::*;

                #[test]
                fn returns_none_for_missing_and_exact_persisted_metadata_after_reopen() {
                    let checked = (|| -> Option<()> {
                        let dir = TempSessionDir::new("event-metadata-lookup").ok()?;
                        let (ev1, _) = sample_two_accepted()?;
                        let meta = AcceptedReportMetadata {
                            report_digest: Some(WorkerReportDigest::from_u128(0xdead_beef)),
                            expansion_identity: Some(ExpansionProposalIdentity::Inline),
                            succeeded_outcome: Some(GuardTag::const_new::<2>()),
                            job_report_cursor: None,
                        };
                        {
                            let mut store = FileEventLogStore::open(dir.path()).ok()?;
                            assert_eq!(store.accepted_report_metadata(ev1.id()), None);
                            assert_eq!(store.persist_accepted_with_metadata(&ev1, &meta), Ok(()));
                        }
                        let reopened = FileEventLogStore::open(dir.path()).ok()?;
                        assert_eq!(reopened.accepted_report_metadata(ev1.id()), Some(meta));
                        assert_eq!(
                            reopened.accepted_report_metadata(EventId::try_new(9, 9).ok()?),
                            None
                        );
                        Some(())
                    })();
                    assert_eq!(checked, Some(()));
                }
            }

            mod persist_rejected_with_cursor {
                use super::*;

                #[test]
                fn persists_rejected_cursor_atomically_across_reopen() {
                    let checked = (|| -> Option<()> {
                        let dir = TempSessionDir::new("event-rejected-cursor").ok()?;
                        let j1 = JobId::const_new::<1>();
                        let s2 = JobReportSeq::const_new::<2>();
                        let s4 = JobReportSeq::const_new::<4>();
                        let rej = EventId::try_new(2, 1).ok()?;
                        {
                            let mut store = FileEventLogStore::open(dir.path()).ok()?;
                            assert_eq!(
                                store.persist_rejected_with_cursor(rej, "stale", Some((j1, s2))),
                                Ok(())
                            );
                            // Duplicate rejected ID with higher cursor still persists cursor advancement.
                            assert_eq!(
                                store.persist_rejected_with_cursor(rej, "stale", Some((j1, s4))),
                                Ok(())
                            );
                            assert_eq!(store.job_report_cursors(), BTreeMap::from([(j1, s4)]));
                        }
                        let reopened = FileEventLogStore::open(dir.path()).ok()?;
                        assert_eq!(reopened.job_report_cursors(), BTreeMap::from([(j1, s4)]));
                        Some(())
                    })();
                    assert_eq!(checked, Some(()));
                }
            }

            mod persist_job_report_cursor {
                use super::*;

                #[test]
                fn persists_standalone_cursor_monotonically_across_reopen() {
                    let checked = (|| -> Option<()> {
                        let dir = TempSessionDir::new("event-standalone-cursor").ok()?;
                        let j1 = JobId::const_new::<1>();
                        let s3 = JobReportSeq::const_new::<3>();
                        let s5 = JobReportSeq::const_new::<5>();
                        {
                            let mut store = FileEventLogStore::open(dir.path()).ok()?;
                            assert_eq!(store.persist_job_report_cursor(j1, s5), Ok(()));
                            // Non-advancing cursor is an idempotent no-op.
                            assert_eq!(store.persist_job_report_cursor(j1, s3), Ok(()));
                            assert_eq!(store.job_report_cursors(), BTreeMap::from([(j1, s5)]));
                        }
                        let reopened = FileEventLogStore::open(dir.path()).ok()?;
                        assert_eq!(reopened.job_report_cursors(), BTreeMap::from([(j1, s5)]));
                        Some(())
                    })();
                    assert_eq!(checked, Some(()));
                }
            }

            mod job_report_cursors {
                use super::*;

                #[test]
                fn merges_accepted_rejected_and_standalone_cursors_across_reopen() {
                    let checked = (|| -> Option<()> {
                        let dir = TempSessionDir::new("event-merged-cursors").ok()?;
                        let (ev1, _) = sample_two_accepted()?;
                        let rej = EventId::try_new(2, 1).ok()?;
                        let j1 = JobId::const_new::<1>();
                        let j2 = JobId::const_new::<2>();
                        let s2 = JobReportSeq::const_new::<2>();
                        let s3 = JobReportSeq::const_new::<3>();
                        let s6 = JobReportSeq::const_new::<6>();
                        {
                            let mut store = FileEventLogStore::open(dir.path()).ok()?;
                            assert!(store.job_report_cursors().is_empty());
                            let meta = AcceptedReportMetadata {
                                job_report_cursor: Some((j1, s2)),
                                ..AcceptedReportMetadata::default()
                            };
                            assert_eq!(store.persist_accepted_with_metadata(&ev1, &meta), Ok(()));
                            assert_eq!(
                                store.persist_rejected_with_cursor(rej, "refused", Some((j1, s3))),
                                Ok(())
                            );
                            assert_eq!(store.persist_job_report_cursor(j2, s6), Ok(()));
                        }
                        let reopened = FileEventLogStore::open(dir.path()).ok()?;
                        assert_eq!(
                            reopened.job_report_cursors(),
                            BTreeMap::from([(j1, s3), (j2, s6)])
                        );
                        Some(())
                    })();
                    assert_eq!(checked, Some(()));
                }
            }
        }

        mod open {
            use std::io::Write as _;

            use super::*;

            #[test]
            fn opens_replays_truncates_torn_tail_and_rejects_lock_contention() {
                let checked = (|| -> Option<()> {
                    let dir = TempSessionDir::new("event-open-isolated").ok()?;
                    assert!(matches!(FileEventLogStore::open(""), Err(StoreError::Backend(_))));

                    let blocker = TempSessionDir::new("event-open-dir-blocker").ok()?;
                    fs::create_dir_all(blocker.path().join(EVENT_LOG_FILE_NAME)).ok()?;
                    assert!(matches!(
                        FileEventLogStore::open(blocker.path()),
                        Err(StoreError::Backend(_))
                    ));

                    let (ev1, _) = sample_two_accepted()?;
                    let mut store = FileEventLogStore::open(dir.path()).ok()?;
                    assert!(matches!(
                        FileEventLogStore::open(dir.path()),
                        Err(StoreError::Backend(ref msg)) if msg.contains("exclusive lock")
                    ));
                    assert_eq!(store.persist_accepted(&ev1), Ok(()));
                    let log_path = store.path().to_path_buf();
                    drop(store);

                    let clean_bytes = fs::read(&log_path).ok()?;
                    let mut f = fs::OpenOptions::new().append(true).open(&log_path).ok()?;
                    f.write_all(b"{\"kind\":\"accepted\",\"torn").ok()?;
                    drop(f);
                    assert!(fs::read(&log_path).ok()?.len() > clean_bytes.len());

                    let reopened = FileEventLogStore::open(dir.path()).ok()?;
                    assert_eq!(reopened.accepted(), &[ev1]);
                    drop(reopened);
                    assert_eq!(fs::read(&log_path).ok()?, clean_bytes);

                    let corrupt_dir = TempSessionDir::new("event-open-corrupt").ok()?;
                    fs::create_dir_all(corrupt_dir.path()).ok()?;
                    fs::write(corrupt_dir.path().join(EVENT_LOG_FILE_NAME), b"{corrupt\n").ok()?;
                    assert!(matches!(
                        FileEventLogStore::open(corrupt_dir.path()),
                        Err(StoreError::Backend(_))
                    ));
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }

            #[cfg(unix)]
            #[test]
            fn detects_unlinked_inode_before_lock_and_never_writes_to_unlinked_file() {
                use std::io::Read as _;

                let checked = (|| -> Option<()> {
                    let dir = TempSessionDir::new("unlinked-inode-race").ok()?;
                    fs::create_dir_all(dir.path()).ok()?;
                    let path = dir.path().join(EVENT_LOG_FILE_NAME);
                    let (ev1, _) = sample_two_accepted()?;

                    // Writer A creates and locks event_log.jsonl; Writer B opens it before
                    // locking; Writer A unlinks it during rollback and drops its lock.
                    // Writer B detects the unlinked inode, publishes a fresh linked file,
                    // and never writes to Writer A's unreachable unlinked inode.
                    let mut writer_a =
                        Some(LockedFile::create_new_locked(&path, "create event log").ok()?);
                    let mut unlinked_probe = File::open(&path).ok()?;
                    let mut hook_ran = false;
                    let locked_b = LockedFile::open_or_create_locked_with_hooks(
                        &path,
                        "open event log",
                        || {
                            if !hook_ran {
                                hook_ran = true;
                                drop(fs::remove_file(&path));
                                drop(writer_a.take());
                            }
                        },
                        |_| {},
                    )
                    .ok()?;
                    assert!(hook_ran);
                    let mut store_b = FileEventLogStore::from_locked_replayed(
                        dir.path().to_path_buf(),
                        path,
                        locked_b,
                        super::super::super::ReplayedLog::empty(),
                    );
                    assert_eq!(store_b.persist_accepted(&ev1), Ok(()));
                    drop(store_b);

                    let mut unlinked_bytes = Vec::new();
                    unlinked_probe.read_to_end(&mut unlinked_bytes).ok()?;
                    assert_eq!(unlinked_bytes, Vec::<u8>::new());

                    let recovered = FileEventLogStore::open(dir.path()).ok()?;
                    assert_eq!(recovered.accepted(), &[ev1]);
                    drop(recovered);
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }

            #[cfg(unix)]
            #[test]
            fn fails_closed_when_inode_replaced_or_metadata_check_errors() {
                use std::io::Write as _;

                let checked = (|| -> Option<()> {
                    let dir = TempSessionDir::new("replaced-inode-race").ok()?;
                    fs::create_dir_all(dir.path()).ok()?;

                    let replaced_path = dir.path().join("replaced.jsonl");
                    let mut holder_a = Some(
                        LockedFile::create_new_locked(&replaced_path, "create replaced log")
                            .ok()?,
                    );
                    let mut holder_c: Option<LockedFile> = None;
                    let mut swapped = false;
                    let res_replaced = LockedFile::try_open_existing_locked_with_hook(
                        &replaced_path,
                        "open replaced log",
                        || {
                            if !swapped {
                                swapped = true;
                                drop(fs::remove_file(&replaced_path));
                                drop(holder_a.take());
                                holder_c = LockedFile::create_new_locked(
                                    &replaced_path,
                                    "create replacement log",
                                )
                                .ok();
                            }
                        },
                    );
                    assert!(swapped);
                    assert!(matches!(
                        res_replaced,
                        Err(StoreError::Backend(ref msg)) if msg.contains("exclusive lock")
                    ));
                    drop(holder_c);

                    let churn_path = dir.path().join("churn.jsonl");
                    fs::write(&churn_path, b"").ok()?;
                    let res_churn = LockedFile::try_open_existing_locked_with_hook(
                        &churn_path,
                        "open churn log",
                        || {
                            drop(fs::remove_file(&churn_path));
                            if let Ok(mut f) = File::create(&churn_path) {
                                drop(f.write_all(b""));
                            }
                        },
                    );
                    assert!(matches!(
                        res_churn,
                        Err(StoreError::Backend(ref msg)) if msg.contains("unlinked or replaced")
                    ));

                    let existing_meta = fs::metadata(&churn_path).ok()?;
                    assert!(matches!(
                        super::super::super::locked_file_identity_check(
                            Err(io::Error::other("fd stat fail")),
                            Ok(existing_meta),
                            &churn_path,
                        ),
                        Err(StoreError::Backend(ref msg)) if msg.contains("verify locked file")
                    ));
                    let existing_meta2 = fs::metadata(&churn_path).ok()?;
                    assert!(matches!(
                        super::super::super::locked_file_identity_check(
                            Ok(existing_meta2),
                            Err(io::Error::new(io::ErrorKind::PermissionDenied, "denied")),
                            &churn_path,
                        ),
                        Err(StoreError::Backend(ref msg))
                            if msg.contains("verify locked file path")
                    ));

                    let probe_path = dir.path().join("verify_helper.jsonl");
                    assert_eq!(
                        super::super::super::remove_owned_locked_file_for_check(
                            Ok(super::super::super::PathIdentityCheck::Missing),
                            &probe_path,
                            &mut super::super::super::remove_path,
                        ),
                        Ok(false)
                    );
                    assert!(matches!(
                        super::super::super::remove_owned_locked_file_for_check(
                            Err(StoreError::Backend("check error".to_owned())),
                            &probe_path,
                            &mut super::super::super::remove_path,
                        ),
                        Err(StoreError::Backend(ref msg)) if msg == "check error"
                    ));
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }

            #[cfg(unix)]
            #[test]
            fn finalize_published_locked_file_recovers_on_metadata_errors() {
                let checked = (|| -> Option<()> {
                    let dir = TempSessionDir::new("finalize-pub-meta-err").ok()?;
                    fs::create_dir_all(dir.path()).ok()?;
                    let probe_anchor = super::super::super::DirAnchor::open(dir.path()).ok()?;
                    let mut probe_rm = super::super::super::remove_path;
                    let mut probe_sync = super::super::super::DirAnchor::sync_all;
                    let probe_path = dir.path().join("verify_helper.jsonl");
                    let probe_locked =
                        LockedFile::create_new_locked(&probe_path, "create probe").ok()?;
                    assert!(matches!(
                        super::super::super::finalize_published_locked_file_with(
                            &probe_anchor,
                            dir.path(),
                            probe_locked,
                            Ok(()),
                            Err(StoreError::Backend("stat failure".to_owned())),
                            &probe_path,
                            "create probe",
                            &mut probe_rm,
                            &mut probe_sync,
                        ),
                        Err(StoreError::Backend(ref msg)) if msg == "stat failure"
                    ));
                    assert!(!probe_path.exists());

                    let probe_dir_path = dir.path().join("verify_dir_helper.jsonl");
                    let probe_dir_locked =
                        LockedFile::create_new_locked(&probe_dir_path, "create probe dir").ok()?;
                    assert!(matches!(
                        super::super::super::finalize_published_locked_file_with(
                            &probe_anchor,
                            dir.path(),
                            probe_dir_locked,
                            Err(StoreError::Backend("dir stat failure".to_owned())),
                            Ok(super::super::super::PathIdentityCheck::Matches),
                            &probe_dir_path,
                            "create probe dir",
                            &mut probe_rm,
                            &mut probe_sync,
                        ),
                        Err(StoreError::Backend(ref msg)) if msg == "dir stat failure"
                    ));
                    assert!(!probe_dir_path.exists());

                    let probe_fail_path = dir.path().join("verify_cleanup_fail.jsonl");
                    let probe_fail_locked =
                        LockedFile::create_new_locked(&probe_fail_path, "create probe fail")
                            .ok()?;
                    assert!(matches!(
                        super::super::super::finalize_published_locked_file_with(
                            &probe_anchor,
                            dir.path(),
                            probe_fail_locked,
                            Ok(()),
                            Err(StoreError::Backend("stat failure".to_owned())),
                            &probe_fail_path,
                            "create probe fail",
                            &mut |_: &Path| Err(io::Error::other("rollback unlink denied")),
                            &mut probe_sync,
                        ),
                        Err(StoreError::Backend(ref msg))
                            if msg.contains("stat failure")
                                && msg.contains("rollback unlink denied")
                    ));
                    assert!(probe_fail_path.is_file());
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }

            #[cfg(unix)]
            #[test]
            fn create_new_locked_rejects_replaced_temp_inode_and_preserves_destination() {
                let checked = (|| -> Option<()> {
                    let dir = TempSessionDir::new("publish-replaced-tmp").ok()?;
                    fs::create_dir_all(dir.path()).ok()?;

                    // 1. Pass 54 P1 #3: before_publish removes tmp_path and recreates a
                    //    replacement file there. create_new_locked MUST fail closed BEFORE
                    //    hard_link, leaving target absent and replacement temp bytes untouched!
                    let target = dir.path().join("replaced_publish.jsonl");
                    let replacement_bytes = b"{\"kind\":\"replacement\"}\n";
                    let mut captured_tmp: Option<PathBuf> = None;
                    let res = LockedFile::create_new_locked_with_hook(
                        &target,
                        "create event log",
                        |tmp_path| {
                            captured_tmp = Some(tmp_path.to_path_buf());
                            drop(fs::remove_file(tmp_path));
                            drop(fs::write(tmp_path, replacement_bytes));
                        },
                    );
                    assert!(matches!(
                        res,
                        Err(StoreError::Backend(ref msg)) if msg.contains("unlinked or replaced")
                    ));
                    assert!(!target.exists());
                    let replaced_tmp = captured_tmp?;
                    assert_eq!(
                        fs::read(&replaced_tmp).ok().as_deref(),
                        Some(&replacement_bytes[..])
                    );

                    // 2. Post-link replacement (during temp unlink after hard_link) MUST fail
                    //    closed on destination identity verification and preserve target untouched!
                    let target_post = dir.path().join("replaced_post_link.jsonl");
                    let res_post = LockedFile::create_new_locked_with_ops(
                        &target_post,
                        "create event log",
                        |_| {},
                        LockedFile::lock_ref,
                        |tmp_path: &Path| {
                            fs::remove_file(tmp_path)?;
                            fs::remove_file(&target_post)?;
                            fs::write(&target_post, replacement_bytes)
                        },
                    );
                    assert!(matches!(
                        res_post,
                        Err(StoreError::Backend(ref msg))
                            if msg.contains("published destination identity does not match")
                    ));
                    assert_eq!(
                        fs::read(&target_post).ok().as_deref(),
                        Some(&replacement_bytes[..])
                    );

                    // A second writer can acquire the exclusive lock on the preserved destination.
                    let second = File::open(&target_post).ok()?;
                    assert!(second.try_lock().is_ok());
                    drop(second.unlock());
                    drop(second);

                    // 3. If temp removal fails AND target was replaced after hard_link, rollback
                    //    MUST refuse to unlink the replacement destination!
                    let target_rb = dir.path().join("replaced_publish_rollback.jsonl");
                    let res_rb = LockedFile::create_new_locked_with_ops(
                        &target_rb,
                        "create event log",
                        |_| {},
                        LockedFile::lock_ref,
                        |_: &Path| {
                            drop(fs::remove_file(&target_rb));
                            drop(fs::write(&target_rb, replacement_bytes));
                            Err(io::Error::other("tmp unlink failed"))
                        },
                    );
                    assert!(matches!(
                        res_rb,
                        Err(StoreError::Backend(ref msg))
                            if msg.contains("remove temporary log file")
                                && msg.contains("refused to roll back replaced log")
                    ));
                    assert_eq!(fs::read(&target_rb).ok().as_deref(), Some(&replacement_bytes[..]));
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }
        }

        #[test]
        fn opens_creates_persists_detects_duplicates_and_replays_across_reopen() {
            let checked = (|| -> Option<()> {
                let dir = TempSessionDir::new("event-log-roundtrip").ok()?;
                let (ev1, ev2) = sample_two_accepted()?;
                let rej_id = EventId::try_new(2, 1).ok()?;

                let mut store = FileEventLogStore::open(dir.path()).ok()?;
                assert_ne!(format!("{store:?}"), "");
                assert_eq!(store.dir(), dir.path());
                assert_eq!(store.path(), dir.path().join(EVENT_LOG_FILE_NAME));
                assert!(store.is_empty());
                assert_eq!(store.accepted(), []);
                assert_eq!(store.rejected_reasons(), []);
                assert_eq!(store.load_snapshot(), Ok(EventLogSnapshot::new()));

                // Persist accepted and rejected events, enforcing duplicate/disjoint rules.
                assert_eq!(store.persist_accepted(&ev1), Ok(()));
                assert!(!store.is_empty());
                assert_eq!(store.persist_accepted(&ev1), Err(StoreError::DuplicateEvent(ev1.id())));
                assert_eq!(
                    store.persist_rejected(ev1.id(), "conflict"),
                    Err(StoreError::DuplicateEvent(ev1.id()))
                );

                assert_eq!(store.persist_rejected(rej_id, "stale worker report"), Ok(()));
                // Idempotent duplicate rejection does not append a duplicate line.
                assert_eq!(store.persist_rejected(rej_id, "ignored duplicate"), Ok(()));
                assert_eq!(store.rejected_reasons(), &[(rej_id, "stale worker report".to_owned())]);

                assert_eq!(store.persist_accepted(&ev2), Ok(()));
                assert_eq!(store.accepted(), &[ev1.clone(), ev2.clone()]);

                let expected_snapshot = EventLogSnapshot {
                    accepted: vec![ev1.clone(), ev2.clone()],
                    rejected: vec![rej_id],
                };
                assert_eq!(store.load_snapshot(), Ok(expected_snapshot.clone()));
                drop(store);

                // Re-open fresh instance from disk and confirm exact snapshot parity.
                let mut reopened = FileEventLogStore::open(dir.path()).ok()?;
                assert_eq!(reopened.load_snapshot(), Ok(expected_snapshot));
                assert_eq!(reopened.accepted(), &[ev1, ev2]);
                assert_eq!(
                    reopened.rejected_reasons(),
                    &[(rej_id, "stale worker report".to_owned())]
                );

                // Rejecting an already-rejected ID on a separate store rejects subsequent accepted ID.
                let dir2 = TempSessionDir::new("event-log-rej-first").ok()?;
                let mut conflict_store = FileEventLogStore::open(dir2.path()).ok()?;
                let ev_conflict = sample_two_accepted()?.0;
                assert_eq!(
                    conflict_store.persist_rejected(ev_conflict.id(), "rejected first"),
                    Ok(())
                );
                assert!(!conflict_store.is_empty());
                assert_eq!(
                    conflict_store.persist_accepted(&ev_conflict),
                    Err(StoreError::DuplicateEvent(ev_conflict.id()))
                );
                // Reopened store retains the rejected-before-accepted conflict guard.
                assert_eq!(
                    reopened.persist_accepted(&ev_conflict),
                    Err(StoreError::DuplicateEvent(ev_conflict.id()))
                );
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn rejects_missing_cause_child_without_writing() {
            let checked = (|| -> Option<()> {
                let (ev1, ev2) = sample_two_accepted()?;
                let dir = TempSessionDir::new("event-log-foreign-causal").ok()?;
                let mut store = FileEventLogStore::open(dir.path()).ok()?;

                assert!(matches!(
                    store.persist_accepted(&ev2),
                    Err(StoreError::Backend(msg)) if msg.contains("invalid causal event")
                ));
                assert!(store.is_empty());
                assert_eq!(fs::metadata(store.path()).ok()?.len(), 0);

                assert_eq!(store.persist_accepted(&ev1), Ok(()));
                assert_eq!(store.persist_accepted(&ev2), Ok(()));
                drop(store);
                let reopened = FileEventLogStore::open(dir.path()).ok()?;
                assert_eq!(reopened.accepted(), &[ev1, ev2]);
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        fn mint_root_and_child(
            root_id: EventId,
            child_id: EventId,
        ) -> Option<(Accepted<Fact>, Accepted<Fact>)> {
            let p1 = PlaceId::const_new::<1>();
            let p2 = PlaceId::const_new::<2>();
            let t1 = TransitionId::const_new::<1>();
            let wf = WorkflowNet::try_new(
                PetriNet::try_new(
                    vec![p1, p2],
                    vec![
                        Transition::try_atomic(
                            t1,
                            vec![InputPort::dependency(p1, None)],
                            vec![p2],
                            CapabilityId::const_new::<1>(),
                        )
                        .ok()?,
                    ],
                )
                .ok()?,
                p1,
                p2,
                Vec::new(),
            )
            .ok()?;

            let mut state = ExecutionState::new();
            let root = state
                .apply(Proposal::new(
                    root_id,
                    Command::StartSession {
                        session: SessionId::const_new::<1>(),
                        workflow: wf,
                        initial_context_id: ContextId::const_new::<1>(),
                        entry_outcome: GuardTag::const_new::<1>(),
                        run_salt: None,
                    },
                ))
                .ok()?;
            let child = state
                .apply(Proposal::new(
                    child_id,
                    Command::CreateJob {
                        scope: ROOT_SCOPE_ID,
                        job: JobId::const_new::<1>(),
                        transition: t1,
                        selected_indices: vec![0],
                    },
                ))
                .ok()?;
            Some((root, child))
        }

        #[test]
        fn rejects_depth_mismatch_and_non_monotonic_clock_without_writing() {
            let checked = (|| -> Option<()> {
                let (dest_root, dest_child) = mint_root_and_child(
                    EventId::try_new(1, 5).ok()?,
                    EventId::try_new(2, 1).ok()?,
                )?;
                let (_, foreign_depth_child) = mint_root_and_child(
                    EventId::try_new(2, 1).ok()?,
                    EventId::try_new(2, 2).ok()?,
                )?;
                let (_, foreign_clock_child) = mint_root_and_child(
                    EventId::try_new(2, 1).ok()?,
                    EventId::try_new(1, 4).ok()?,
                )?;

                let dir = TempSessionDir::new("event-log-depth-clock").ok()?;
                let mut store = FileEventLogStore::open(dir.path()).ok()?;
                assert_eq!(store.persist_accepted(&dest_root), Ok(()));
                assert_eq!(store.persist_accepted(&dest_child), Ok(()));
                let committed_bytes = fs::metadata(store.path()).ok()?.len();

                assert!(matches!(
                    store.persist_accepted(&foreign_depth_child),
                    Err(StoreError::Backend(msg)) if msg.contains("causal depth mismatch")
                ));
                assert!(matches!(
                    store.persist_accepted(&foreign_clock_child),
                    Err(StoreError::Backend(msg)) if msg.contains("invalid causal event")
                ));
                assert_eq!(store.accepted(), &[dest_root.clone(), dest_child.clone()]);
                assert_eq!(fs::metadata(store.path()).ok()?.len(), committed_bytes);
                drop(store);

                let reopened = FileEventLogStore::open(dir.path()).ok()?;
                assert_eq!(reopened.accepted(), &[dest_root, dest_child]);
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn fails_closed_on_invalid_paths_and_io_errors() {
            let checked = (|| -> Option<()> {
                // Empty directory path fails closed.
                assert!(matches!(FileEventLogStore::open(""), Err(StoreError::Backend(_))));

                // Non-directory session path fails closed.
                let file_as_dir = TempSessionDir::new("file-as-dir").ok()?;
                fs::create_dir_all(file_as_dir.path()).ok()?;
                let blocker = file_as_dir.path().join("not_a_dir");
                fs::write(&blocker, b"file").ok()?;
                assert!(matches!(FileEventLogStore::open(&blocker), Err(StoreError::Backend(_))));

                // Directory in place of event_log.jsonl fails open/read.
                let dir_as_log = TempSessionDir::new("dir-as-log").ok()?;
                fs::create_dir_all(dir_as_log.path().join(EVENT_LOG_FILE_NAME)).ok()?;
                assert!(matches!(
                    FileEventLogStore::open(dir_as_log.path()),
                    Err(StoreError::Backend(_))
                ));

                // Second concurrent writer on the same session directory fails closed on OS lock.
                let lock_dir = TempSessionDir::new("exclusive-lock").ok()?;
                let locked = FileEventLogStore::open(lock_dir.path()).ok()?;
                assert!(matches!(
                    FileEventLogStore::open(lock_dir.path()),
                    Err(StoreError::Backend(msg)) if msg.contains("exclusive lock")
                ));
                drop(locked);
                assert!(FileEventLogStore::open(lock_dir.path()).is_ok());

                // Containing directory sync succeeds on existing dir and fails closed on missing dir (Unix).
                assert_eq!(sync_dir(lock_dir.path()), Ok(()));
                #[cfg(unix)]
                assert!(matches!(
                    sync_dir(&lock_dir.path().join("nonexistent-subdir")),
                    Err(StoreError::Backend(_))
                ));

                // Read error during replay fails closed.
                assert!(matches!(
                    parse_event_log_reader(
                        std::io::BufReader::new(FailingReader),
                        Path::new("event_log.jsonl"),
                        test_limits(1024),
                    ),
                    Err(StoreError::Backend(_))
                ));

                // Encoder errors (failing Serialize + size cap).
                let bad_enc = encode_jsonl_line(&FailingSerialize, 1024);
                assert!(matches!(bad_enc, Err(StoreError::InvalidRecord(_))));
                assert_eq!(
                    encode_jsonl_line(&"0123456789", 4),
                    Err(StoreError::RecordTooLarge { actual: 13, limit: 4 })
                );

                let ro_dir = TempSessionDir::new("ro-append").ok()?;
                fs::create_dir_all(ro_dir.path()).ok()?;
                let ro_path = ro_dir.path().join(EVENT_LOG_FILE_NAME);
                fs::write(&ro_path, b"").ok()?;

                // Read-only event_log.jsonl fails open for append.
                let orig_perms = fs::metadata(&ro_path).ok()?.permissions();
                let mut perms = orig_perms.clone();
                perms.set_readonly(true);
                fs::set_permissions(&ro_path, perms).ok()?;
                let open_res = FileEventLogStore::open(ro_dir.path());
                fs::set_permissions(&ro_path, orig_perms).ok()?;
                assert!(matches!(open_res, Err(StoreError::Backend(_))));

                // Write/size failure leaves in-memory mirror unchanged and store healthy.
                let (ev1, ev2) = sample_two_accepted()?;
                let rej_id = EventId::try_new(2, 9).ok()?;
                let mut fail_store = FileEventLogStore::open(ro_dir.path()).ok()?;
                assert!(!fail_store.is_poisoned());
                fail_store.max_line_bytes = 8;
                assert!(matches!(
                    fail_store.persist_rejected(rej_id, "too-long-for-cap"),
                    Err(StoreError::RecordTooLarge { limit: 8, .. })
                ));
                assert_eq!(fail_store.rejected_reasons(), []);
                assert!(!fail_store.is_poisoned());

                // Partial write followed by simulated sync failure rolls back torn bytes cleanly
                // so the store stays healthy and subsequent persist + reopen succeeds.
                fail_store.max_line_bytes = super::super::MAX_EVENT_LOG_LINE_BYTES;
                assert_eq!(fail_store.persist_accepted(&ev1), Ok(()));
                let len_after_ev1 = fs::metadata(&ro_path).ok()?.len();
                let partial_res = fail_store.append_with_op(16, |file| {
                    use std::io::Write as _;
                    file.write_all(b"{\"partial\":true")?;
                    Err(std::io::Error::other("simulated sync_data failure"))
                });
                assert!(matches!(partial_res, Err(StoreError::Backend(_))));
                assert!(!fail_store.is_poisoned());
                assert_eq!(fs::metadata(&ro_path).ok()?.len(), len_after_ev1);
                assert_eq!(fail_store.persist_accepted(&ev2), Ok(()));
                drop(fail_store);
                let reopened = FileEventLogStore::open(ro_dir.path()).ok()?;
                assert_eq!(reopened.accepted(), &[ev1.clone(), ev2]);
                drop(reopened);

                // Failed write + failed rollback (read-only handle) poisons the store permanently
                // so all subsequent mutations fail closed even before duplicate checks.
                let poison_dir = TempSessionDir::new("poison-store").ok()?;
                let mut poison_store = FileEventLogStore::open(poison_dir.path()).ok()?;
                let poison_path = poison_dir.path().join(EVENT_LOG_FILE_NAME);
                poison_store.file = LockedFile(File::open(&poison_path).ok()?);
                assert!(matches!(
                    poison_store.persist_accepted(&ev1),
                    Err(StoreError::Backend(msg)) if msg.contains("rollback")
                ));
                assert!(poison_store.is_poisoned());
                assert_eq!(poison_store.accepted(), []);
                assert!(matches!(
                    poison_store.persist_accepted(&ev1),
                    Err(StoreError::Backend(msg)) if msg.contains("poisoned")
                ));
                assert!(matches!(
                    poison_store.persist_rejected(rej_id, "after poison"),
                    Err(StoreError::Backend(msg)) if msg.contains("poisoned")
                ));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn fails_closed_on_corrupt_truncated_duplicate_and_causal_mismatch_lines() {
            let checked = (|| -> Option<()> {
                let (ev1, ev2) = sample_two_accepted()?;
                let rej_id = EventId::try_new(2, 1).ok()?;

                // Corrupt JSON, unknown fields, truncated trailing line, and oversized line.
                let p = Path::new("event_log.jsonl");
                for (raw, cap) in [
                    (&b"{not-json\n"[..], 1024),
                    (
                        br#"{"kind":"rejected","id":{"producer":1,"seq":1},"reason":"x","extra":1}
"#,
                        1024,
                    ),
                    (br#"{"kind":"rejected","id":{"producer":1,"seq":1},"reason":"x"}"#, 1024),
                    (
                        br#"{"kind":"rejected","id":{"producer":1,"seq":1},"reason":"too-long"}
"#,
                        16,
                    ),
                ] {
                    assert!(matches!(
                        parse_event_log_reader(Cursor::new(raw), p, test_limits(cap)),
                        Err(StoreError::Backend(_))
                    ));
                }

                // Duplicate accepted ID, duplicate rejected ID, accepted-vs-rejected conflict.
                let enc_acc = |event: &Accepted<Fact>| {
                    encode_jsonl_line(
                        &super::super::EventLogLineRef::Accepted {
                            event,
                            report_digest: None,
                            expansion_identity: None,
                            succeeded_outcome: None,
                            job_report_cursor: None,
                        },
                        1024 * 1024,
                    )
                    .ok()
                };
                let enc_rej = |id: EventId, reason: &str| {
                    encode_jsonl_line(
                        &super::super::EventLogLineRef::Rejected {
                            id,
                            reason,
                            job_report_cursor: None,
                        },
                        1024,
                    )
                    .ok()
                };
                let ev1_line = enc_acc(&ev1)?;
                let ev2_line = enc_acc(&ev2)?;
                let rej_line = enc_rej(rej_id, "bad")?;
                let rej_ev1_line = enc_rej(ev1.id(), "dup")?;

                let mut dup_acc = ev1_line.clone();
                dup_acc.extend_from_slice(&ev1_line);
                assert!(matches!(
                    parse_event_log_reader(Cursor::new(dup_acc), p, test_limits(1024 * 1024)),
                    Err(StoreError::Backend(_))
                ));

                let mut dup_rej = rej_line.clone();
                dup_rej.extend_from_slice(&rej_line);
                assert!(matches!(
                    parse_event_log_reader(Cursor::new(dup_rej), p, test_limits(1024 * 1024)),
                    Err(StoreError::Backend(_))
                ));

                let mut acc_then_rej = ev1_line.clone();
                acc_then_rej.extend_from_slice(&rej_ev1_line);
                assert!(matches!(
                    parse_event_log_reader(Cursor::new(acc_then_rej), p, test_limits(1024 * 1024)),
                    Err(StoreError::Backend(_))
                ));

                let mut rej_then_acc = rej_ev1_line;
                rej_then_acc.extend_from_slice(&ev1_line);
                assert!(matches!(
                    parse_event_log_reader(Cursor::new(rej_then_acc), p, test_limits(1024 * 1024)),
                    Err(StoreError::Backend(_))
                ));

                // Missing causal ancestor (ev2 without ev1) fails closed.
                assert!(matches!(
                    parse_event_log_reader(Cursor::new(ev2_line), p, test_limits(1024 * 1024)),
                    Err(StoreError::Backend(_))
                ));

                // Tampered causal depth fails closed.
                let ev1_str = String::from_utf8(ev1_line).ok()?;
                let tampered = ev1_str.replacen(r#""depth":0"#, r#""depth":1"#, 1);
                assert_ne!(tampered, ev1_str);
                assert!(matches!(
                    parse_event_log_reader(
                        Cursor::new(tampered.into_bytes()),
                        p,
                        test_limits(1024 * 1024),
                    ),
                    Err(StoreError::Backend(_))
                ));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn fails_closed_when_rejected_count_or_reason_bytes_exceed_caps() {
            let checked = (|| -> Option<()> {
                let p = Path::new("event_log.jsonl");
                let r1 = EventId::try_new(2, 1).ok()?;
                let r2 = EventId::try_new(2, 2).ok()?;
                let mut two_lines = encode_jsonl_line(
                    &super::super::EventLogLineRef::Rejected {
                        id: r1,
                        reason: "abcd",
                        job_report_cursor: None,
                    },
                    1024,
                )
                .ok()?;
                two_lines.extend_from_slice(
                    &encode_jsonl_line(
                        &super::super::EventLogLineRef::Rejected {
                            id: r2,
                            reason: "efgh",
                            job_report_cursor: None,
                        },
                        1024,
                    )
                    .ok()?,
                );

                // Replay fails closed when rejected record count exceeds max_rejected_events.
                assert!(matches!(
                    parse_event_log_reader(
                        Cursor::new(two_lines.clone()),
                        p,
                        EventLogReplayLimits {
                            line_bytes: 1024,
                            rejected_events: 1,
                            rejected_reason_bytes: 1024,
                        },
                    ),
                    Err(StoreError::Backend(msg)) if msg.contains("rejected event count")
                ));

                // Replay fails closed when cumulative rejected reason bytes exceed cap.
                assert!(matches!(
                    parse_event_log_reader(
                        Cursor::new(two_lines),
                        p,
                        EventLogReplayLimits {
                            line_bytes: 1024,
                            rejected_events: 10,
                            rejected_reason_bytes: 6,
                        },
                    ),
                    Err(StoreError::Backend(msg)) if msg.contains("rejected reason byte total")
                ));

                // Live persist_rejected enforces both caps before writing to disk.
                let dir = TempSessionDir::new("rejected-caps").ok()?;
                let mut store = FileEventLogStore::open(dir.path()).ok()?;
                store.max_rejected_events = 1;
                assert_eq!(store.persist_rejected(r1, "abcd"), Ok(()));
                assert!(matches!(
                    store.persist_rejected(r2, "x"),
                    Err(StoreError::Backend(msg)) if msg.contains("rejected event count")
                ));
                assert_eq!(store.rejected_reasons().len(), 1);

                store.max_rejected_events = 10;
                store.max_rejected_reason_bytes = 6;
                assert!(matches!(
                    store.persist_rejected(r2, "efgh"),
                    Err(StoreError::Backend(msg)) if msg.contains("rejected reason byte total")
                ));
                assert_eq!(store.rejected_reasons().len(), 1);
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn enforces_json_nesting_depth_and_rejects_misspelled_fact_fields_on_reopen() {
            let checked = (|| -> Option<()> {
                // Deeply nested JSON values (past MAX_JSON_NESTING_DEPTH) fail before disk write.
                let mut deep = serde_json::Value::Null;
                for _ in 0..=super::super::MAX_JSON_NESTING_DEPTH {
                    deep = serde_json::Value::Array(vec![deep]);
                }
                assert!(matches!(
                    encode_jsonl_line(&deep, 64 * 1024),
                    Err(StoreError::InvalidRecord(msg)) if msg.contains("nesting depth")
                ));
                assert!(matches!(
                    encode_context_snapshot(&deep, 64 * 1024),
                    Err(StoreError::InvalidRecord(msg)) if msg.contains("nesting depth")
                ));
                // Escaped braces inside strings do not count toward JSON container nesting depth.
                let escaped_braces = format!("\"\\{{{}}}\"", "[".repeat(120));
                assert!(encode_jsonl_line(&escaped_braces, 1024).is_ok());

                // MAX_COMPOSITE_DEPTH-deep WorkflowNet persists and reopens cleanly.
                let p1 = PlaceId::const_new::<1>();
                let p2 = PlaceId::const_new::<2>();
                let t1 = TransitionId::const_new::<1>();
                let mut wf = WorkflowNet::try_new(
                    PetriNet::try_new(
                        vec![p1, p2],
                        vec![
                            Transition::try_atomic(
                                t1,
                                vec![InputPort::dependency(p1, None)],
                                vec![p2],
                                CapabilityId::const_new::<1>(),
                            )
                            .ok()?,
                        ],
                    )
                    .ok()?,
                    p1,
                    p2,
                    Vec::new(),
                )
                .ok()?;
                for _ in 0..symbiote_petri::MAX_COMPOSITE_DEPTH {
                    let tr = Transition::try_composite(
                        t1,
                        vec![InputPort::dependency(p1, None)],
                        vec![p2],
                        wf,
                    )
                    .ok()?;
                    wf = WorkflowNet::try_new(
                        PetriNet::try_new(vec![p1, p2], vec![tr]).ok()?,
                        p1,
                        p2,
                        Vec::new(),
                    )
                    .ok()?;
                }
                let mut state = ExecutionState::new();
                let accepted = state
                    .apply(Proposal::new(
                        EventId::try_new(1, 1).ok()?,
                        Command::StartSession {
                            session: SessionId::const_new::<1>(),
                            workflow: wf,
                            initial_context_id: ContextId::const_new::<1>(),
                            entry_outcome: GuardTag::const_new::<1>(),
                            run_salt: None,
                        },
                    ))
                    .ok()?;
                let deep_dir = TempSessionDir::new("max-composite-depth").ok()?;
                let mut store = FileEventLogStore::open(deep_dir.path()).ok()?;
                assert_eq!(store.persist_accepted(&accepted), Ok(()));
                drop(store);
                let reopened = FileEventLogStore::open(deep_dir.path()).ok()?;
                assert_eq!(reopened.accepted(), &[accepted]);
                drop(reopened);

                // Misspelling optional `proposed_expansion` in event_log.jsonl fails closed on reopen.
                let typo_dir = TempSessionDir::new("misspelled-fact-field").ok()?;
                fs::create_dir_all(typo_dir.path()).ok()?;
                fs::write(
                    typo_dir.path().join(EVENT_LOG_FILE_NAME),
                    concat!(
                        r#"{"kind":"accepted","event":{"id":{"producer":1,"seq":1},"payload":{"JobSucceeded":{"job":1,"outcome":1,"output_context_id":1,"proposed_expansoin":null,"causes":[]}},"depth":0}}"#,
                        "\n"
                    ),
                )
                .ok()?;
                assert!(matches!(
                    FileEventLogStore::open(typo_dir.path()),
                    Err(StoreError::Backend(_))
                ));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[cfg(unix)]
        #[test]
        fn releases_exclusive_lock_on_drop_even_with_duplicated_descriptor() {
            let checked = (|| -> Option<()> {
                let dir = TempSessionDir::new("event-log-dup-fd-unlock").ok()?;
                let store = FileEventLogStore::open(dir.path()).ok()?;
                let dup_fd = store.file.as_file().try_clone().ok()?;
                drop(store);
                let reopened = FileEventLogStore::open(dir.path());
                assert!(reopened.is_ok(), "reopen failed while dup fd lived: {reopened:?}");
                drop(reopened);
                drop(dup_fd);
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[cfg(unix)]
        #[test]
        fn reopens_without_ewouldblock_under_concurrent_fork_spawns() {
            use std::process::{Command, Stdio};
            use std::sync::Arc;
            use std::sync::atomic::{AtomicBool, Ordering};
            use std::thread;

            struct StopOnDrop(Arc<AtomicBool>);

            impl Drop for StopOnDrop {
                fn drop(&mut self) {
                    self.0.store(true, Ordering::Release);
                }
            }

            let checked = (|| -> Option<()> {
                let dir = TempSessionDir::new("flock-fork-reopen").ok()?;
                let corrupt_dir = TempSessionDir::new("flock-fork-corrupt").ok()?;
                let spawn_dir = TempSessionDir::new("flock-fork-cwd").ok()?;
                fs::create_dir_all(dir.path()).ok()?;
                fs::create_dir_all(corrupt_dir.path()).ok()?;
                fs::create_dir_all(spawn_dir.path()).ok()?;

                let stop = Arc::new(AtomicBool::new(false));
                let worker_stop = Arc::clone(&stop);
                let worker_cwd = spawn_dir.path().to_path_buf();
                let spawner = thread::spawn(move || {
                    while !worker_stop.load(Ordering::Acquire) {
                        let mut cmd = Command::new("/bin/sh");
                        let _ = cmd
                            .arg("-c")
                            .arg("exit 0")
                            .current_dir(&worker_cwd)
                            .stdin(Stdio::null())
                            .stdout(Stdio::null())
                            .stderr(Stdio::null());
                        drop(cmd.status());
                    }
                });
                let stop_guard = StopOnDrop(stop);

                for _ in 0..200usize {
                    assert_eq!(FileEventLogStore::open(dir.path()).map(|_| ()), Ok(()));
                    assert_eq!(FileContextLog::<String>::open(dir.path()).map(|_| ()), Ok(()));
                }

                let corrupt_event_path = corrupt_dir.path().join(EVENT_LOG_FILE_NAME);
                let corrupt_ctx_path = corrupt_dir.path().join(CONTEXT_LOG_FILE_NAME);
                for _ in 0..32usize {
                    fs::write(&corrupt_event_path, b"{corrupt\n").ok()?;
                    fs::write(&corrupt_ctx_path, b"{corrupt\n").ok()?;
                    assert!(matches!(
                        FileEventLogStore::open(corrupt_dir.path()),
                        Err(StoreError::Backend(msg)) if msg.contains("corrupt")
                    ));
                    assert!(matches!(
                        FileContextLog::<String>::open(corrupt_dir.path()),
                        Err(StoreError::Backend(msg)) if msg.contains("corrupt")
                    ));
                    fs::write(&corrupt_event_path, b"").ok()?;
                    fs::write(&corrupt_ctx_path, b"").ok()?;
                    assert_eq!(FileEventLogStore::open(corrupt_dir.path()).map(|_| ()), Ok(()));
                    assert_eq!(
                        FileContextLog::<String>::open(corrupt_dir.path()).map(|_| ()),
                        Ok(())
                    );
                }

                drop(stop_guard);
                assert!(spawner.join().is_ok());
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn persist_accepted_fails_closed_on_missing_cause_at_rejected_cap() {
            let checked = (|| -> Option<()> {
                let dir = TempSessionDir::new("event-log-rejected-cap-accepted").ok()?;
                let (_ev1, ev2_missing_cause) = sample_two_accepted()?;
                let rej_id = EventId::try_new(9, 1).ok()?;

                let mut store = FileEventLogStore::open(dir.path()).ok()?;
                store.causal_log = symbiote_event_log::EventLog::with_limits(
                    symbiote_event_log::DEFAULT_MAX_EVENTS,
                    1,
                );
                store.max_rejected_events = 1;
                assert_eq!(store.persist_rejected(rej_id, "at cap"), Ok(()));

                let res = store.persist_accepted(&ev2_missing_cause);
                assert!(
                    matches!(res, Err(StoreError::Backend(ref msg)) if msg.contains("invalid causal event")),
                    "expected fail-closed Backend error at rejected cap, got {res:?}"
                );
                assert_eq!(store.accepted(), []);
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }
    }

    mod save_context_store {
        use super::*;

        #[test]
        fn validates_encoding_before_creating_parent_directory_and_saves_valid_snapshots() {
            let checked = (|| -> Option<()> {
                let dir = TempSessionDir::new("save-ctx-preencode").ok()?;
                let never_dir = dir.path().join("never-created-dir");
                let never_path = never_dir.join(CONTEXTS_FILE_NAME);

                // Non-serializable snapshot fails before creating missing parent dir.
                let mut failing_store = ContextStore::<FailingSerialize>::new();
                let fail_ctx = Context::try_new(vec![FailingSerialize]).ok()?;
                let _ = failing_store.intern(fail_ctx).ok()?;
                assert!(matches!(
                    save_context_store(&never_path, &failing_store),
                    Err(StoreError::InvalidRecord(_))
                ));
                assert!(!never_dir.exists());

                // Oversized snapshot fails with RecordTooLarge before creating missing parent dir.
                let mut large_store = ContextStore::<String>::new();
                let ctx =
                    Context::try_new(vec!["payload-exceeding-small-limit".to_owned()]).ok()?;
                let _ = large_store.intern(ctx).ok()?;
                assert!(matches!(
                    super::super::save_context_store_with_limit(&never_path, &large_store, 16),
                    Err(StoreError::RecordTooLarge { limit: 16, .. })
                ));
                assert!(!never_dir.exists());

                // Valid snapshot creates parent dir and round-trips cleanly.
                let valid_path = dir.path().join("created-dir").join(CONTEXTS_FILE_NAME);
                assert_eq!(save_context_store(&valid_path, &large_store), Ok(()));
                let loaded: ContextStore<String> = load_context_store(&valid_path).ok()?;
                assert_eq!(loaded, large_store);
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }
    }

    mod context_store_persistence {
        use super::*;

        #[test]
        fn saves_atomically_overwrites_cleanly_and_preserves_exact_ids_and_watermark() {
            let checked = (|| -> Option<()> {
                let dir = TempSessionDir::new("contexts-roundtrip").ok()?;
                let path = dir.path().join(CONTEXTS_FILE_NAME);
                // Missing snapshot loads cleanly as empty ContextStore.
                let missing: ContextStore<String> = load_context_store(&path).ok()?;
                assert!(missing.is_empty());

                // Empty store with custom start_id preserves its allocation watermark across save/load.
                let empty_custom =
                    ContextStore::<String>::with_start_id(ContextId::const_new::<7>());
                assert_eq!(save_context_store(&path, &empty_custom), Ok(()));
                let mut loaded_custom: ContextStore<String> = load_context_store(&path).ok()?;
                assert!(loaded_custom.is_empty());
                assert_eq!(loaded_custom.next_id(), Some(ContextId::const_new::<7>()));
                let first_ctx = Context::try_new(vec!["first".to_owned()]).ok()?;
                assert_eq!(loaded_custom.intern(first_ctx), Ok(ContextId::const_new::<7>()));

                // Save and reload non-contiguous IDs.
                let c1 = Context::try_new(vec!["goal".to_owned()]).ok()?;
                let c2 = Context::try_new(vec!["goal".to_owned(), "plan".to_owned()]).ok()?;
                let id2 = ContextId::const_new::<2>();
                let id5 = ContextId::const_new::<5>();
                let original =
                    ContextStore::from_entries(vec![(id2, c1.clone()), (id5, c2.clone())]).ok()?;
                assert_eq!(save_context_store(&path, &original), Ok(()));

                let mut loaded: ContextStore<String> = load_context_store(&path).ok()?;
                assert_eq!(loaded.entries(), vec![(id2, c1.clone()), (id5, c2)]);
                let c3 = Context::try_new(vec!["done".to_owned()]).ok()?;
                assert_eq!(loaded.intern(c3), Ok(ContextId::const_new::<6>()));

                // Overwriting replaces atomically with zero leftover temporary files.
                assert_eq!(save_context_store(&path, &loaded), Ok(()));
                let reloaded: ContextStore<String> = load_context_store(&path).ok()?;
                assert_eq!(reloaded.entries(), loaded.entries());
                let file_names: Vec<String> = fs::read_dir(dir.path())
                    .ok()?
                    .flatten()
                    .filter_map(|e| e.file_name().into_string().ok())
                    .collect();
                assert_eq!(file_names, vec![CONTEXTS_FILE_NAME.to_owned()]);
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn fails_closed_on_invalid_paths_corrupt_truncated_duplicate_and_oversized_snapshots() {
            let checked = (|| -> Option<()> {
                let dir = TempSessionDir::new("contexts-errors").ok()?;
                fs::create_dir_all(dir.path()).ok()?;
                let empty_store = ContextStore::<String>::new();

                // Bare filename resolves parent directory to current directory.
                assert_eq!(
                    resolve_context_target(Path::new(CONTEXTS_FILE_NAME)),
                    Ok((Path::new("."), CONTEXTS_FILE_NAME))
                );

                // Invalid path with no file name and non-directory parent fail closed.
                assert!(matches!(
                    save_context_store("", &empty_store),
                    Err(StoreError::Backend(_))
                ));
                let blocker = dir.path().join("blocker");
                fs::write(&blocker, b"x").ok()?;
                assert!(matches!(
                    save_context_store(blocker.join(CONTEXTS_FILE_NAME), &empty_store),
                    Err(StoreError::Backend(_))
                ));

                // Encoder errors: failing Serialize and byte limit.
                assert!(matches!(
                    encode_context_snapshot(&FailingSerialize, 1024),
                    Err(StoreError::InvalidRecord(_))
                ));
                assert!(matches!(
                    encode_context_snapshot(&"0123456789", 4),
                    Err(StoreError::RecordTooLarge { actual: 12, limit: 4 })
                ));

                // Temp creation failure (missing parent) and atomic rename failure (target is a dir).
                assert!(matches!(
                    write_temp_and_rename(
                        &dir.path().join("missing-subdir").join("tmp"),
                        &dir.path().join("target.json"),
                        b"{}",
                    ),
                    Err(StoreError::Backend(_))
                ));
                // Write failure removes temporary file cleanly before returning error.
                let ro_tmp = dir.path().join("ro-write.tmp");
                fs::write(&ro_tmp, b"").ok()?;
                let ro_handle = File::open(&ro_tmp).ok()?;
                assert!(matches!(
                    write_sync_and_rename(
                        ro_handle,
                        &ro_tmp,
                        &dir.path().join("never-created.json"),
                        b"{}",
                    ),
                    Err(StoreError::Backend(_))
                ));
                assert!(!ro_tmp.exists());

                let target_dir = dir.path().join("target-is-dir");
                fs::create_dir_all(&target_dir).ok()?;
                let tmp_path = dir.path().join("rename-src.tmp");
                assert!(matches!(
                    write_temp_and_rename(&tmp_path, &target_dir, b"{}"),
                    Err(StoreError::Backend(_))
                ));
                assert!(!tmp_path.exists());

                // Load errors: bad path (null byte), directory read error, byte cap, truncated, corrupt, unknown field, duplicate ID.
                assert!(matches!(
                    load_context_store::<String>("bad\0path"),
                    Err(StoreError::Backend(_))
                ));
                assert!(matches!(
                    load_context_store::<String>(&target_dir),
                    Err(StoreError::Backend(_))
                ));

                let bad_file = dir.path().join("bad_contexts.json");
                for invalid in [
                    &b""[..],
                    br#"{"entries":["#,
                    br#"{"next_id":1,"entries":[],"extra":true}"#,
                    br#"{"next_id":2,"entries":[{"id":1,"context":["a"]},{"id":1,"context":["b"]}]}"#,
                    br#"{"next_id":1,"entries":[{"id":1,"context":["a"]}]}"#,
                ] {
                    fs::write(&bad_file, invalid).ok()?;
                    assert!(matches!(
                        load_context_store::<String>(&bad_file),
                        Err(StoreError::Backend(_))
                    ));
                }

                fs::write(
                    &bad_file,
                    br#"{"next_id":2,"entries":[{"id":1,"context":["oversized-payload"]}]}"#,
                )
                .ok()?;
                assert!(matches!(
                    load_context_store_with_limit::<String>(&bad_file, 16),
                    Err(StoreError::Backend(_))
                ));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn persists_100_sequential_4kib_steps_without_hitting_16_mib_wall() {
            let checked = (|| -> Option<()> {
                let dir = TempSessionDir::new("contexts-100-steps").ok()?;
                let path = dir.path().join(CONTEXTS_FILE_NAME);
                let mut store = ContextStore::<String>::new();
                let mut current = Context::<String>::empty();
                let chunk = "x".repeat(4096);
                for _ in 0..100 {
                    current = current.extend(core::slice::from_ref(&chunk)).ok()?;
                    let _ = store.intern(current.clone()).ok()?;
                }
                assert_eq!(store.len(), 100);
                assert_eq!(save_context_store(&path, &store), Ok(()));
                let loaded: ContextStore<String> = load_context_store(&path).ok()?;
                assert_eq!(loaded.len(), 100);
                assert_eq!(loaded.next_id(), Some(ContextId::const_new::<101>()));
                assert_eq!(loaded.get(ContextId::const_new::<100>()), Some(&current));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }
    }

    mod session_persistence {
        use super::*;

        #[test]
        fn manages_event_log_and_context_store_in_one_directory() {
            let checked = (|| -> Option<()> {
                let dir = TempSessionDir::new("session-bundle").ok()?;
                assert!(matches!(SessionPersistence::open(""), Err(StoreError::Backend(_))));

                let bundle = SessionPersistence::open(dir.path()).ok()?;
                assert_eq!(bundle.clone(), bundle);
                assert_ne!(format!("{bundle:?}"), "");
                assert_eq!(bundle.dir(), dir.path());
                assert_eq!(bundle.event_log_path(), dir.path().join(EVENT_LOG_FILE_NAME));
                assert_eq!(bundle.contexts_path(), dir.path().join(CONTEXTS_FILE_NAME));
                assert_eq!(bundle.context_log_path(), dir.path().join(CONTEXT_LOG_FILE_NAME));

                let mut log = bundle.open_event_log().ok()?;
                let (ev1, _) = sample_two_accepted()?;
                assert_eq!(log.persist_accepted(&ev1), Ok(()));
                drop(log);

                let (mut ctx_log, mut streamed_contexts) =
                    bundle.open_context_log::<String>().ok()?;
                let ctx = Context::try_new(vec!["goal".to_owned()]).ok()?;
                let streamed_id = streamed_contexts
                    .intern_with_persist(ctx.clone(), |id, c| ctx_log.persist_context(id, c))
                    .ok()?
                    .ok()?;
                assert_eq!(streamed_id, ContextId::const_new::<1>());
                drop(ctx_log);

                let mut contexts = ContextStore::<String>::new();
                assert_eq!(contexts.intern(ctx), Ok(ContextId::const_new::<1>()));
                assert_eq!(bundle.save_contexts(&contexts), Ok(()));

                let reopened = SessionPersistence::open(dir.path()).ok()?;
                let recovered_log = reopened.open_event_log().ok()?;
                let recovered_contexts: ContextStore<String> = reopened.load_contexts().ok()?;
                let (_reopened_ctx_log, replayed_contexts) =
                    reopened.open_context_log::<String>().ok()?;
                assert_eq!(recovered_log.accepted(), &[ev1]);
                assert_eq!(recovered_contexts, contexts);
                assert_eq!(replayed_contexts, streamed_contexts);
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        mod open_session_logs {
            use super::*;

            #[test]
            fn locks_both_files_before_truncating_torn_tails() {
                use std::io::Write as _;

                let checked = (|| -> Option<()> {
                    let dir = TempSessionDir::new("paired-lock-no-trunc").ok()?;
                    let bundle = SessionPersistence::open(dir.path()).ok()?;
                    let (mut ev_store, mut ctx_log, mut ctxs) =
                        bundle.open_session_logs::<String>().ok()?;
                    let (ev1, _) = sample_two_accepted()?;
                    ev_store.persist_accepted(&ev1).ok()?;
                    let c1 = Context::try_new(vec!["goal".to_owned()]).ok()?;
                    let _ = ctxs
                        .intern_with_persist(c1, |id, c| ctx_log.persist_context(id, c))
                        .ok()?
                        .ok()?;
                    drop((ev_store, ctx_log));

                    // Append torn trailing lines to BOTH event_log.jsonl and contexts.jsonl.
                    let mut ev_f =
                        fs::OpenOptions::new().append(true).open(bundle.event_log_path()).ok()?;
                    ev_f.write_all(b"{\"kind\":\"accepted\",\"torn_ev").ok()?;
                    let mut ctx_f =
                        fs::OpenOptions::new().append(true).open(bundle.context_log_path()).ok()?;
                    ctx_f.write_all(b"{\"kind\":\"entry\",\"torn_ctx").ok()?;
                    drop((ev_f, ctx_f));

                    let ev_bytes_before = fs::read(bundle.event_log_path()).ok()?;
                    let ctx_bytes_before = fs::read(bundle.context_log_path()).ok()?;

                    // 1. Hold an exclusive lock on contexts.jsonl -> open_session_logs MUST NOT truncate event_log.jsonl!
                    let ctx_holder = fs::OpenOptions::new()
                        .read(true)
                        .append(true)
                        .open(bundle.context_log_path())
                        .ok()?;
                    ctx_holder.try_lock().ok()?;
                    assert!(matches!(
                        bundle.open_session_logs::<String>(),
                        Err(StoreError::Backend(ref msg)) if msg.contains("exclusive lock")
                    ));
                    drop(ctx_holder.unlock());
                    drop(ctx_holder);
                    assert_eq!(fs::read(bundle.event_log_path()).ok()?, ev_bytes_before);
                    assert_eq!(fs::read(bundle.context_log_path()).ok()?, ctx_bytes_before);

                    // 2. Hold an exclusive lock on event_log.jsonl -> open_session_logs MUST NOT truncate contexts.jsonl!
                    let ev_holder = fs::OpenOptions::new()
                        .read(true)
                        .append(true)
                        .open(bundle.event_log_path())
                        .ok()?;
                    ev_holder.try_lock().ok()?;
                    assert!(matches!(
                        bundle.open_session_logs::<String>(),
                        Err(StoreError::Backend(ref msg)) if msg.contains("exclusive lock")
                    ));
                    drop(ev_holder.unlock());
                    drop(ev_holder);
                    assert_eq!(fs::read(bundle.event_log_path()).ok()?, ev_bytes_before);
                    assert_eq!(fs::read(bundle.context_log_path()).ok()?, ctx_bytes_before);

                    // 3. Once unlocked, both torn tails are truncated cleanly!
                    let (reopened_ev, reopened_ctx_log, reopened_ctxs) =
                        bundle.open_session_logs::<String>().ok()?;
                    assert_eq!(reopened_ev.accepted(), &[ev1]);
                    assert_eq!(reopened_ctxs.len(), 1);
                    drop((reopened_ev, reopened_ctx_log));
                    assert!(fs::read(bundle.event_log_path()).ok()?.len() < ev_bytes_before.len());
                    assert!(
                        fs::read(bundle.context_log_path()).ok()?.len() < ctx_bytes_before.len()
                    );
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }

            #[test]
            fn create_new_locked_publishes_already_locked_against_concurrent_shared_probe() {
                use std::sync::mpsc;

                let checked = (|| -> Option<()> {
                    let dir = TempSessionDir::new("publish-already-locked").ok()?;
                    fs::create_dir_all(dir.path()).ok()?;
                    let target = dir.path().join(EVENT_LOG_FILE_NAME);

                    let (pre_tx, pre_rx) = mpsc::channel::<PathBuf>();
                    let (post_tx, post_rx) = mpsc::channel::<()>();
                    let (ack_tx, ack_rx) = mpsc::channel::<()>();

                    let reader_target = target.clone();
                    let reader = std::thread::spawn(move || -> Option<()> {
                        let tmp_path = pre_rx.recv().ok()?;
                        assert_eq!(
                            fs::File::open(&reader_target).err().map(|e| e.kind()),
                            Some(io::ErrorKind::NotFound)
                        );
                        let tmp_probe = fs::File::open(&tmp_path).ok()?;
                        assert!(matches!(
                            tmp_probe.try_lock_shared(),
                            Err(fs::TryLockError::WouldBlock)
                        ));
                        drop(tmp_probe);
                        ack_tx.send(()).ok()?;

                        post_rx.recv().ok()?;
                        let target_probe = fs::File::open(&reader_target).ok()?;
                        assert!(matches!(
                            target_probe.try_lock_shared(),
                            Err(fs::TryLockError::WouldBlock)
                        ));
                        assert!(!tmp_path.exists());
                        drop(target_probe);
                        ack_tx.send(()).ok()?;
                        Some(())
                    });

                    let mut pre_ack_ok = false;
                    let locked = super::super::super::LockedFile::create_new_locked_with_hook(
                        &target,
                        "create event log",
                        |tmp_path| {
                            if pre_tx.send(tmp_path.to_path_buf()).is_ok() {
                                pre_ack_ok = ack_rx.recv().is_ok();
                            }
                        },
                    );
                    drop(pre_tx);
                    let post_ack_ok = locked.is_ok()
                        && pre_ack_ok
                        && post_tx.send(()).is_ok()
                        && ack_rx.recv().is_ok();
                    drop(post_tx);
                    assert_eq!(reader.join().ok()?, Some(()));
                    assert!(pre_ack_ok);
                    assert!(post_ack_ok);
                    let locked = locked.ok()?;
                    drop(locked);

                    let after_drop = fs::File::open(&target).ok()?;
                    assert!(after_drop.try_lock_shared().is_ok());
                    drop(after_drop.unlock());
                    drop(after_drop);
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }
        }

        mod open_session_logs_with_guard {
            use super::*;

            #[test]
            fn failing_guard_preserves_torn_tails_and_handles_competitor_rollback() {
                use std::io::Write as _;

                let checked = (|| -> Option<()> {
                    let dir = TempSessionDir::new("guard-no-trunc").ok()?;
                    let bundle = SessionPersistence::open(dir.path()).ok()?;
                    let (mut ev_store, mut ctx_log, mut ctxs) = bundle
                        .open_session_logs_with_guard::<String, StoreError, _>(|_, _| Ok(()))
                        .ok()?;
                    let (ev1, _) = sample_two_accepted()?;
                    ev_store.persist_accepted(&ev1).ok()?;
                    let c1 = Context::try_new(vec!["goal".to_owned()]).ok()?;
                    let _ = ctxs
                        .intern_with_persist(c1, |id, c| ctx_log.persist_context(id, c))
                        .ok()?
                        .ok()?;
                    drop((ev_store, ctx_log));

                    let mut ev_f =
                        fs::OpenOptions::new().append(true).open(bundle.event_log_path()).ok()?;
                    ev_f.write_all(b"{\"kind\":\"accepted\",\"torn_ev").ok()?;
                    let mut ctx_f =
                        fs::OpenOptions::new().append(true).open(bundle.context_log_path()).ok()?;
                    ctx_f.write_all(b"{\"kind\":\"entry\",\"torn_ctx").ok()?;
                    drop((ev_f, ctx_f));

                    let ev_bytes_before = fs::read(bundle.event_log_path()).ok()?;
                    let ctx_bytes_before = fs::read(bundle.context_log_path()).ok()?;

                    let guard_res =
                        bundle.open_session_logs_with_guard::<String, StoreError, _>(|_, _| {
                            Err(StoreError::Backend("guard refused".to_owned()))
                        });
                    assert!(matches!(
                        guard_res,
                        Err(StoreError::Backend(ref msg)) if msg == "guard refused"
                    ));
                    assert_eq!(fs::read(bundle.event_log_path()).ok()?, ev_bytes_before);
                    assert_eq!(fs::read(bundle.context_log_path()).ok()?, ctx_bytes_before);

                    let (reopened_ev, reopened_ctx_log, reopened_ctxs) = bundle
                        .open_session_logs_with_guard::<String, StoreError, _>(|snap, ctx| {
                            assert_eq!(snap.accepted, core::slice::from_ref(&ev1));
                            assert_eq!(ctx.len(), 1);
                            Ok(())
                        })
                        .ok()?;
                    assert_eq!(reopened_ev.accepted(), &[ev1]);
                    assert_eq!(reopened_ctxs.len(), 1);
                    drop((reopened_ev, reopened_ctx_log));
                    assert!(fs::read(bundle.event_log_path()).ok()?.len() < ev_bytes_before.len());
                    assert!(
                        fs::read(bundle.context_log_path()).ok()?.len() < ctx_bytes_before.len()
                    );
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }

            #[test]
            fn open_or_create_locked_handles_competitor_and_pair_rolls_back_partial_create() {
                let checked = (|| -> Option<()> {
                    let dir = TempSessionDir::new("competitor-and-rollback").ok()?;
                    fs::create_dir_all(dir.path()).ok()?;

                    let raced_locked = dir.path().join("raced_locked.jsonl");
                    let mut holder: Option<fs::File> = None;
                    let res_locked =
                        super::super::super::LockedFile::open_or_create_locked_with_hook(
                            &raced_locked,
                            "open raced log",
                            |_| {
                                if let Ok(f) = fs::OpenOptions::new()
                                    .create_new(true)
                                    .read(true)
                                    .append(true)
                                    .open(&raced_locked)
                                    && f.try_lock().is_ok()
                                {
                                    holder = Some(f);
                                }
                            },
                        );
                    assert!(matches!(
                        res_locked,
                        Err(StoreError::Backend(ref msg)) if msg.contains("exclusive lock")
                    ));
                    drop(holder);

                    let raced_unlocked = dir.path().join("raced_unlocked.jsonl");
                    let res_unlocked =
                        super::super::super::LockedFile::open_or_create_locked_with_hook(
                            &raced_unlocked,
                            "open raced unlocked log",
                            |_| {
                                drop(fs::write(&raced_unlocked, b""));
                            },
                        );
                    assert!(res_unlocked.is_ok());
                    drop(res_unlocked);

                    let pair_dir = TempSessionDir::new("rollback-partial-pair").ok()?;
                    let bundle = SessionPersistence::open(pair_dir.path()).ok()?;
                    let ctx_path = bundle.context_log_path();
                    let pair_res =
                        bundle.open_session_logs_with_guard::<String, StoreError, _>(|_, _| {
                            fs::write(&ctx_path, b"raced")
                                .map_err(|err| StoreError::Backend(err.to_string()))
                        });
                    assert!(matches!(pair_res, Err(StoreError::Backend(_))));
                    assert!(!bundle.event_log_path().exists());
                    assert_eq!(fs::read(&ctx_path).ok().as_deref(), Some(&b"raced"[..]));
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }

            #[test]
            fn rolls_back_newly_created_partner_log_when_torn_tail_repair_or_dir_sync_fails() {
                use super::super::super::{PairMaterializeOps, remove_path};

                let checked = (|| -> Option<()> {
                    // 1. Torn event_log.jsonl + absent contexts.jsonl -> failing event truncation
                    //    rolls back newly created contexts.jsonl while preserving event_log.jsonl.
                    let dir_ev = TempSessionDir::new("rollback-torn-ev").ok()?;
                    let bundle_ev = SessionPersistence::open(dir_ev.path()).ok()?;
                    let torn_ev = b"{\"kind\":\"accepted\",\"torn";
                    fs::write(bundle_ev.event_log_path(), torn_ev).ok()?;
                    let res_ev = bundle_ev
                        .open_session_logs_with_ops::<String, StoreError, _, _, _, _>(
                            |_, _, _| Ok(()),
                            PairMaterializeOps {
                                sync_dir: super::super::super::DirAnchor::sync_all,
                                truncate: |_: &mut File, _| {
                                    Err(io::Error::other("simulated set_len fail"))
                                },
                                remove: remove_path,
                            },
                        );
                    assert!(matches!(
                        res_ev,
                        Err(StoreError::Backend(ref msg))
                            if msg.contains("truncate incomplete trailing event log line")
                    ));
                    assert!(!bundle_ev.context_log_path().exists());
                    assert_eq!(
                        fs::read(bundle_ev.event_log_path()).ok().as_deref(),
                        Some(&torn_ev[..])
                    );

                    // 2. Symmetric: torn contexts.jsonl + absent event_log.jsonl -> failing context
                    //    truncation rolls back newly created event_log.jsonl while preserving contexts.jsonl.
                    let dir_ctx = TempSessionDir::new("rollback-torn-ctx").ok()?;
                    let bundle_ctx = SessionPersistence::open(dir_ctx.path()).ok()?;
                    let torn_ctx = b"{\"kind\":\"entry\",\"torn";
                    fs::write(bundle_ctx.context_log_path(), torn_ctx).ok()?;
                    let res_ctx = bundle_ctx
                        .open_session_logs_with_ops::<String, StoreError, _, _, _, _>(
                            |_, _, _| Ok(()),
                            PairMaterializeOps {
                                sync_dir: super::super::super::DirAnchor::sync_all,
                                truncate: |_: &mut File, _| {
                                    Err(io::Error::other("simulated ctx set_len fail"))
                                },
                                remove: remove_path,
                            },
                        );
                    assert!(matches!(
                        res_ctx,
                        Err(StoreError::Backend(ref msg))
                            if msg.contains("truncate incomplete trailing context log line")
                    ));
                    assert!(!bundle_ctx.event_log_path().exists());
                    assert_eq!(
                        fs::read(bundle_ctx.context_log_path()).ok().as_deref(),
                        Some(&torn_ctx[..])
                    );
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }

            #[test]
            fn rolls_back_fresh_pair_and_surfaces_cleanup_failure_when_dir_sync_fails() {
                use super::super::super::{PairMaterializeOps, remove_path};

                let checked = (|| -> Option<()> {
                    // 1. Failing sync_dir on fresh pair rolls back BOTH newly created logs and
                    //    syncs the directory after rollback.
                    let dir_sync = TempSessionDir::new("rollback-sync-dir").ok()?;
                    let bundle_sync = SessionPersistence::open(dir_sync.path()).ok()?;
                    let mut sync_calls = 0usize;
                    let res_sync = bundle_sync
                        .open_session_logs_with_ops::<String, StoreError, _, _, _, _>(
                            |_, _, _| Ok(()),
                            PairMaterializeOps {
                                sync_dir: |anchor: &super::super::super::DirAnchor, d: &Path| {
                                    sync_calls += 1;
                                    if sync_calls == 1 {
                                        Err(StoreError::Backend("simulated dir sync fail".into()))
                                    } else {
                                        anchor.sync_all(d)
                                    }
                                },
                                truncate: super::super::super::truncate_and_sync_file,
                                remove: remove_path,
                            },
                        );
                    assert_eq!(sync_calls, 2);
                    assert!(matches!(
                        res_sync,
                        Err(StoreError::Backend(ref msg)) if msg == "simulated dir sync fail"
                    ));
                    assert!(!bundle_sync.event_log_path().exists());
                    assert!(!bundle_sync.context_log_path().exists());

                    // 2. Cleanup failure during rollback is surfaced in the returned error.
                    let dir_clean = TempSessionDir::new("rollback-cleanup-err").ok()?;
                    let bundle_clean = SessionPersistence::open(dir_clean.path()).ok()?;
                    let res_clean = bundle_clean
                        .open_session_logs_with_ops::<String, StoreError, _, _, _, _>(
                            |_, _, _| Ok(()),
                            PairMaterializeOps {
                                sync_dir: |_: &super::super::super::DirAnchor, _: &Path| {
                                    Err(StoreError::Backend("primary sync fail".to_owned()))
                                },
                                truncate: super::super::super::truncate_and_sync_file,
                                remove: |_: &Path| {
                                    Err(io::Error::new(
                                        io::ErrorKind::PermissionDenied,
                                        "unlink denied",
                                    ))
                                },
                            },
                        );
                    assert!(matches!(
                        res_clean,
                        Err(StoreError::Backend(ref msg))
                            if msg.contains("primary sync fail")
                                && msg.contains("failed to roll back logs")
                                && msg.contains("unlink denied")
                    ));
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }

            #[test]
            fn surfaces_temp_file_cleanup_errors_on_create_and_lock_failures() {
                use super::super::super::remove_path;

                let checked = (|| -> Option<()> {
                    let dir = TempSessionDir::new("cleanup-error-paths").ok()?;
                    fs::create_dir_all(dir.path()).ok()?;

                    assert!(
                        super::super::super::remove_file_ignoring_not_found_with(
                            dir.path(),
                            |_: &Path| Err(io::Error::new(io::ErrorKind::NotFound, "already gone")),
                        )
                        .is_ok()
                    );

                    let p_lock_ok = dir.path().join("lock_fail_ok.jsonl");
                    let err_lock_ok = LockedFile::create_new_locked_with_ops(
                        &p_lock_ok,
                        "create lock fail",
                        |_| {},
                        |_, _| Err(StoreError::Backend("lock refused".to_owned())),
                        remove_path,
                    );
                    assert!(matches!(
                        err_lock_ok,
                        Err(StoreError::Backend(ref msg)) if msg == "lock refused"
                    ));

                    let p_lock_err = dir.path().join("lock_fail_clean_err.jsonl");
                    let err_lock_clean = LockedFile::create_new_locked_with_ops(
                        &p_lock_err,
                        "create lock fail",
                        |_| {},
                        |_, _| Err(StoreError::Backend("lock refused".to_owned())),
                        |_: &Path| Err(io::Error::other("tmp unlink failed")),
                    );
                    assert!(matches!(
                        err_lock_clean,
                        Err(StoreError::Backend(ref msg))
                            if msg.contains("lock refused") && msg.contains("tmp unlink failed")
                    ));

                    let p_unlink_rb = dir.path().join("unlink_rb.jsonl");
                    let err_unlink_rb = LockedFile::create_new_locked_with_ops(
                        &p_unlink_rb,
                        "create unlink rb",
                        |_| {},
                        LockedFile::lock_ref,
                        |p: &Path| {
                            if p == p_unlink_rb {
                                fs::remove_file(p)
                            } else {
                                Err(io::Error::other("tmp remove denied"))
                            }
                        },
                    );
                    assert!(matches!(
                        err_unlink_rb,
                        Err(StoreError::Backend(ref msg)) if msg.contains("tmp remove denied")
                    ));
                    assert!(!p_unlink_rb.exists());

                    let p_unlink_rb_err = dir.path().join("unlink_rb_err.jsonl");
                    let err_unlink_rb_err = LockedFile::create_new_locked_with_ops(
                        &p_unlink_rb_err,
                        "create unlink rb err",
                        |_| {},
                        LockedFile::lock_ref,
                        |_: &Path| Err(io::Error::other("all unlinks denied")),
                    );
                    assert!(matches!(
                        err_unlink_rb_err,
                        Err(StoreError::Backend(ref msg))
                            if msg.contains("remove temporary log file")
                                && msg.contains("roll back newly created log")
                    ));

                    let p_exists = dir.path().join("already_exists.jsonl");
                    fs::write(&p_exists, b"").ok()?;
                    let err_link_clean = LockedFile::create_new_locked_with_ops(
                        &p_exists,
                        "create existing",
                        |_| {},
                        LockedFile::lock_ref,
                        |_: &Path| Err(io::Error::other("cleanup failed after link")),
                    );
                    assert!(matches!(
                        err_link_clean,
                        Err(StoreError::Backend(ref msg))
                            if msg.contains("cleanup failed after link")
                    ));
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }

            #[test]
            fn open_or_create_locked_only_falls_back_on_clean_already_exists() {
                let checked = (|| -> Option<()> {
                    let dir = TempSessionDir::new("outer-opener-fallback").ok()?;
                    fs::create_dir_all(dir.path()).ok()?;

                    // 1. Leaked destination after temp-remove + rollback failure MUST propagate
                    //    both cleanup errors through the outer opener rather than reopening!
                    let p_leaked = dir.path().join("leaked_cleanup.jsonl");
                    let err_leaked = LockedFile::open_or_create_locked_with_ops(
                        &p_leaked,
                        "open leaked log",
                        || {},
                        |_| {},
                        LockedFile::lock_ref,
                        super::super::super::hard_link_path,
                        |_: &Path| Err(io::Error::other("all unlinks denied")),
                    );
                    assert!(matches!(
                        err_leaked,
                        Err(StoreError::Backend(ref msg))
                            if msg.contains("remove temporary log file")
                                && msg.contains("roll back newly created log")
                                && msg.contains("all unlinks denied")
                    ));
                    assert!(p_leaked.is_file());

                    // 2. AlreadyExists with failing temp cleanup MUST NOT fall back and swallow it.
                    let p_raced_clean = dir.path().join("raced_cleanup.jsonl");
                    let err_raced_clean = LockedFile::open_or_create_locked_with_ops(
                        &p_raced_clean,
                        "open raced cleanup log",
                        || {},
                        |_| {
                            drop(fs::write(&p_raced_clean, b"competitor"));
                        },
                        LockedFile::lock_ref,
                        super::super::super::hard_link_path,
                        |_: &Path| Err(io::Error::other("temp cleanup denied")),
                    );
                    assert!(matches!(
                        err_raced_clean,
                        Err(StoreError::Backend(ref msg))
                            if msg.contains("remove temporary log file")
                                && msg.contains("temp cleanup denied")
                    ));

                    // 3. Non-AlreadyExists hard_link failure returns Fatal without falling back.
                    let p_non_exists = dir.path().join("non_exists_link.jsonl");
                    let err_non_exists = LockedFile::open_or_create_locked_with_ops(
                        &p_non_exists,
                        "open missing tmp log",
                        || {},
                        |_| {},
                        LockedFile::lock_ref,
                        |_, _| Err(io::Error::other("simulated hard_link failure")),
                        super::super::super::remove_path,
                    );
                    assert!(matches!(
                        err_non_exists,
                        Err(StoreError::Backend(ref msg))
                            if msg.contains("open missing tmp log")
                                && msg.contains("simulated hard_link failure")
                    ));

                    // 4. Clean AlreadyExists falls back, and surfaces AlreadyExists on Unix if
                    //    a competitor unlinks the file before fallback lock completes.
                    #[cfg(unix)]
                    {
                        let p_vanished = dir.path().join("vanished_competitor.jsonl");
                        let err_vanished = LockedFile::open_or_create_locked_with_hooks(
                            &p_vanished,
                            "open vanished competitor log",
                            || {
                                drop(fs::remove_file(&p_vanished));
                            },
                            |_| {
                                drop(fs::write(&p_vanished, b"transient"));
                            },
                        );
                        assert!(matches!(
                            err_vanished,
                            Err(StoreError::Backend(ref msg))
                                if msg.contains("open vanished competitor log")
                        ));
                    }
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }

            #[cfg(unix)]
            #[test]
            fn open_or_create_locked_rejects_replaced_temp_before_linking() {
                let checked = (|| -> Option<()> {
                    let dir = TempSessionDir::new("locked-open-hijacked-temp").ok()?;
                    fs::create_dir_all(dir.path()).ok()?;
                    let p_hijacked = dir.path().join("hijacked_outer.jsonl");
                    let mut captured_hijacked: Option<PathBuf> = None;
                    let err_hijacked = LockedFile::open_or_create_locked_with_hooks(
                        &p_hijacked,
                        "open hijacked log",
                        || {},
                        |tmp_path| {
                            captured_hijacked = Some(tmp_path.to_path_buf());
                            drop(fs::remove_file(tmp_path));
                            drop(fs::write(tmp_path, b"hijacked"));
                        },
                    );
                    assert!(matches!(
                        err_hijacked,
                        Err(StoreError::Backend(ref msg))
                            if msg.contains("open hijacked log")
                                && msg.contains("unlinked or replaced")
                    ));
                    assert!(!p_hijacked.exists());
                    let hijacked_tmp = captured_hijacked?;
                    assert_eq!(fs::read(&hijacked_tmp).ok().as_deref(), Some(&b"hijacked"[..]));
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }

            #[test]
            fn surfaces_cleanup_errors_on_pair_create_and_snapshot_rename_failures() {
                let checked = (|| -> Option<()> {
                    let pair_dir = TempSessionDir::new("pair-ctx-fail-clean").ok()?;
                    let bundle = SessionPersistence::open(pair_dir.path()).ok()?;
                    let ctx_path = bundle.context_log_path();
                    let pair_err = bundle
                        .open_session_logs_with_ops::<String, StoreError, _, _, _, _>(
                            |_, _, _| {
                                fs::write(&ctx_path, b"raced")
                                    .map_err(|err| StoreError::Backend(err.to_string()))
                            },
                            super::super::super::PairMaterializeOps {
                                sync_dir: super::super::super::DirAnchor::sync_all,
                                truncate: super::super::super::truncate_and_sync_file,
                                remove: |_: &Path| Err(io::Error::other("event rollback denied")),
                            },
                        );
                    assert!(matches!(
                        pair_err,
                        Err(StoreError::Backend(ref msg))
                            if msg.contains("roll back newly created event log")
                                && msg.contains("event rollback denied")
                    ));

                    let dir = TempSessionDir::new("snapshot-cleanup-err").ok()?;
                    fs::create_dir_all(dir.path()).ok()?;
                    let write_tmp = dir.path().join("ro-clean-err.tmp");
                    fs::write(&write_tmp, b"").ok()?;
                    let write_handle = File::open(&write_tmp).ok()?;
                    let err_wr = super::super::super::write_sync_and_rename_with_remove(
                        write_handle,
                        &write_tmp,
                        &dir.path().join("target.json"),
                        b"{}",
                        |_: &Path| Err(io::Error::other("ro tmp remove fail")),
                    );
                    assert!(matches!(
                        err_wr,
                        Err(StoreError::Backend(ref msg)) if msg.contains("ro tmp remove fail")
                    ));

                    let target_dir = dir.path().join("rename-target-dir");
                    fs::create_dir_all(&target_dir).ok()?;
                    let rename_tmp = dir.path().join("rn-clean-err.tmp");
                    let rename_handle = fs::OpenOptions::new()
                        .create_new(true)
                        .write(true)
                        .open(&rename_tmp)
                        .ok()?;
                    let err_rn = super::super::super::write_sync_and_rename_with_remove(
                        rename_handle,
                        &rename_tmp,
                        &target_dir,
                        b"{}",
                        |_: &Path| Err(io::Error::other("rn tmp remove fail")),
                    );
                    assert!(matches!(
                        err_rn,
                        Err(StoreError::Backend(ref msg)) if msg.contains("rn tmp remove fail")
                    ));
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }

            #[cfg(unix)]
            #[test]
            fn canonicalizes_symlink_directory_once_before_guard_and_log_creation() {
                use std::os::unix::fs::symlink;

                let checked = (|| -> Option<()> {
                    let root = TempSessionDir::new("symlink-canonical-once").ok()?;
                    let dir_a = root.parent_path().join("dir-a");
                    let dir_b = root.parent_path().join("dir-b");
                    let link = root.parent_path().join("current");
                    fs::create_dir_all(&dir_a).ok()?;
                    fs::create_dir_all(&dir_b).ok()?;
                    symlink(&dir_a, &link).ok()?;

                    let bundle = SessionPersistence::open(&link).ok()?;
                    let (ev_store, ctx_log, _) = bundle
                        .open_session_logs_with_guard::<String, StoreError, _>(|_, _| {
                            // Redirect `current` symlink from dir_a to dir_b mid-initialization!
                            fs::remove_file(&link)
                                .and_then(|()| symlink(&dir_b, &link))
                                .map_err(|err| StoreError::Backend(err.to_string()))
                        })
                        .ok()?;

                    let canonical_a = fs::canonicalize(&dir_a).ok()?;
                    assert_eq!(ev_store.dir(), canonical_a);
                    assert_eq!(ctx_log.dir(), canonical_a);
                    assert!(dir_a.join(EVENT_LOG_FILE_NAME).is_file());
                    assert!(dir_a.join(CONTEXT_LOG_FILE_NAME).is_file());
                    assert!(!dir_b.join(EVENT_LOG_FILE_NAME).exists());
                    assert!(!dir_b.join(CONTEXT_LOG_FILE_NAME).exists());
                    drop((ev_store, ctx_log));
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }

            #[cfg(unix)]
            #[test]
            fn guard_only_open_rejects_replaced_logs_and_directory_between_creations() {
                use super::super::super::{
                    DirAnchor, PairMaterializeOps, remove_path, truncate_and_sync_file,
                };

                let checked = (|| -> Option<()> {
                    // 1. Pass 54 P1 #1a: replacing an existing torn event log during guard while
                    //    retaining the directory MUST fail closed BEFORE torn-tail truncation or
                    //    partner creation, preserving both moved original and replacement untouched.
                    let d1 = TempSessionDir::new("guard-replace-ev").ok()?;
                    let b1 = SessionPersistence::open(d1.path()).ok()?;
                    let torn_orig = b"{\"kind\":\"accepted\",\"torn_ev";
                    let rep_ev = b"{\"kind\":\"replacement-ev\"}\n";
                    fs::write(b1.event_log_path(), torn_orig).ok()?;
                    let moved_ev = d1.path().join("event_log.orig");
                    let res1 = b1.open_session_logs_with_guard::<String, StoreError, _>(|_, _| {
                        fs::rename(b1.event_log_path(), &moved_ev)
                            .and_then(|()| fs::write(b1.event_log_path(), rep_ev))
                            .map_err(|err| StoreError::Backend(err.to_string()))
                    });
                    assert!(matches!(
                        res1,
                        Err(StoreError::Backend(ref msg)) if msg.contains("unlinked or replaced")
                    ));
                    assert_eq!(fs::read(&moved_ev).ok().as_deref(), Some(&torn_orig[..]));
                    assert_eq!(fs::read(b1.event_log_path()).ok().as_deref(), Some(&rep_ev[..]));
                    assert!(!b1.context_log_path().exists());

                    // 2. Symmetric: replacing an existing context log during guard fails closed.
                    let d2 = TempSessionDir::new("guard-replace-ctx").ok()?;
                    let b2 = SessionPersistence::open(d2.path()).ok()?;
                    let rep_ctx = b"{\"kind\":\"replacement-ctx\"}\n";
                    fs::write(b2.context_log_path(), b"").ok()?;
                    let res2 = b2.open_session_logs_with_guard::<String, StoreError, _>(|_, _| {
                        fs::remove_file(b2.context_log_path())
                            .and_then(|()| fs::write(b2.context_log_path(), rep_ctx))
                            .map_err(|err| StoreError::Backend(err.to_string()))
                    });
                    assert!(matches!(
                        res2,
                        Err(StoreError::Backend(ref msg)) if msg.contains("unlinked or replaced")
                    ));
                    assert_eq!(fs::read(b2.context_log_path()).ok().as_deref(), Some(&rep_ctx[..]));
                    assert!(!b2.event_log_path().exists());

                    // 3. Pass 54 P1 #1b: replacing the directory between event creation and context
                    //    creation MUST fail closed instead of returning split-directory stores!
                    let d3 = TempSessionDir::new("guard-swap-between-creates").ok()?;
                    let state3 = d3.path().join("state");
                    let old3 = d3.path().join("old");
                    let other3 = d3.path().join("other");
                    fs::create_dir_all(&state3).ok()?;
                    fs::create_dir_all(&other3).ok()?;
                    let b3 = SessionPersistence::open(&state3).ok()?;
                    let res3 = b3
                        .open_session_logs_with_hook_and_ops::<String, StoreError, _, _, _, _, _>(
                            |_, _, _| Ok(()),
                            |canonical_dir| {
                                drop(fs::rename(canonical_dir, &old3));
                                drop(fs::rename(&other3, canonical_dir));
                            },
                            PairMaterializeOps {
                                sync_dir: DirAnchor::sync_all,
                                truncate: truncate_and_sync_file,
                                remove: remove_path,
                            },
                        );
                    assert!(matches!(
                        res3,
                        Err(StoreError::Backend(ref msg)) if msg.contains("removed or replaced")
                    ));
                    assert!(!state3.join(EVENT_LOG_FILE_NAME).exists());
                    assert!(!state3.join(CONTEXT_LOG_FILE_NAME).exists());
                    assert!(old3.join(EVENT_LOG_FILE_NAME).is_file());
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }

            #[cfg(unix)]
            #[test]
            fn guard_only_open_verifies_identities_after_dir_sync() {
                use super::super::super::{
                    DirAnchor, PairMaterializeOps, remove_path, truncate_and_sync_file,
                };

                let checked = (|| -> Option<()> {
                    let torn_orig = b"{\"kind\":\"accepted\",\"torn_ev";
                    let rep_ev = b"{\"kind\":\"replacement-ev\"}\n";

                    // 1. Replacing a torn event log during dir sync fails closed BEFORE truncation
                    //    and rolls back the newly created partner context log.
                    let d4 = TempSessionDir::new("sync-replace-torn-ev").ok()?;
                    let b4 = SessionPersistence::open(d4.path()).ok()?;
                    fs::write(b4.event_log_path(), torn_orig).ok()?;
                    let moved_ev4 = d4.path().join("event_log.moved");
                    let mut sync_count4 = 0usize;
                    let res4 = b4.open_session_logs_with_ops::<String, StoreError, _, _, _, _>(
                        |_, _, _| Ok(()),
                        PairMaterializeOps {
                            sync_dir: |anchor: &DirAnchor, dir: &Path| {
                                sync_count4 += 1;
                                anchor.sync_all(dir)?;
                                if sync_count4 == 1 {
                                    fs::rename(dir.join(EVENT_LOG_FILE_NAME), &moved_ev4)
                                        .and_then(|()| {
                                            fs::write(dir.join(EVENT_LOG_FILE_NAME), rep_ev)
                                        })
                                        .map_err(|err| StoreError::Backend(err.to_string()))?;
                                }
                                Ok(())
                            },
                            truncate: truncate_and_sync_file,
                            remove: remove_path,
                        },
                    );
                    assert!(matches!(
                        res4,
                        Err(StoreError::Backend(ref msg)) if msg.contains("unlinked or replaced")
                    ));
                    assert_eq!(fs::read(&moved_ev4).ok().as_deref(), Some(&torn_orig[..]));
                    assert_eq!(fs::read(b4.event_log_path()).ok().as_deref(), Some(&rep_ev[..]));
                    assert!(!b4.context_log_path().exists());

                    // 2. Replacing a freshly created event log during dir sync (no torn tails)
                    //    fails closed BEFORE guard-only open returns and rolls back contexts.jsonl.
                    let d5 = TempSessionDir::new("sync-replace-fresh-ev").ok()?;
                    let b5 = SessionPersistence::open(d5.path()).ok()?;
                    let mut sync_count5 = 0usize;
                    let res5 = b5.open_session_logs_with_ops::<String, StoreError, _, _, _, _>(
                        |_, _, _| Ok(()),
                        PairMaterializeOps {
                            sync_dir: |anchor: &DirAnchor, dir: &Path| {
                                sync_count5 += 1;
                                anchor.sync_all(dir)?;
                                if sync_count5 == 1 {
                                    fs::remove_file(dir.join(EVENT_LOG_FILE_NAME))
                                        .and_then(|()| {
                                            fs::write(dir.join(EVENT_LOG_FILE_NAME), rep_ev)
                                        })
                                        .map_err(|err| StoreError::Backend(err.to_string()))?;
                                }
                                Ok(())
                            },
                            truncate: truncate_and_sync_file,
                            remove: remove_path,
                        },
                    );
                    assert!(matches!(
                        res5,
                        Err(StoreError::Backend(ref msg))
                            if msg.contains("unlinked or replaced")
                                && msg.contains("refused to roll back replaced log")
                    ));
                    assert_eq!(fs::read(b5.event_log_path()).ok().as_deref(), Some(&rep_ev[..]));
                    assert!(!b5.context_log_path().exists());
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }
        }

        mod open_session_logs_with_commit {
            use super::*;

            #[test]
            fn rolls_back_newly_created_logs_while_locked_and_preserves_existing_on_commit_error() {
                let checked = (|| -> Option<()> {
                    // 1. Fresh dir: commit runs while both logs hold exclusive locks; on commit
                    //    error both newly created empty logs are rolled back cleanly so a
                    //    subsequent fresh open succeeds.
                    let dir = TempSessionDir::new("commit-rollback-fresh").ok()?;
                    let bundle = SessionPersistence::open(dir.path()).ok()?;
                    let mut guard_dir = None;
                    let mut commit_dir = None;
                    let res = bundle
                        .open_session_logs_with_commit::<String, StoreError, _, _, _, ()>(
                            |canonical_dir, snap, ctx| {
                                assert!(snap.is_empty());
                                assert!(ctx.is_empty());
                                guard_dir = Some(canonical_dir.to_path_buf());
                                Ok(())
                            },
                            |canonical_dir, verify_logs| {
                                commit_dir = Some(canonical_dir.to_path_buf());
                                verify_logs()?;
                                let ev_probe = File::open(canonical_dir.join(EVENT_LOG_FILE_NAME))
                                    .map_err(|err| StoreError::Backend(err.to_string()))?;
                                let ctx_probe =
                                    File::open(canonical_dir.join(CONTEXT_LOG_FILE_NAME))
                                        .map_err(|err| StoreError::Backend(err.to_string()))?;
                                assert!(matches!(
                                    ev_probe.try_lock_shared(),
                                    Err(fs::TryLockError::WouldBlock)
                                ));
                                assert!(matches!(
                                    ctx_probe.try_lock_shared(),
                                    Err(fs::TryLockError::WouldBlock)
                                ));
                                drop((ev_probe, ctx_probe));
                                Err(StoreError::Backend("binding publish failed".to_owned()))
                            },
                            |()| Ok(()),
                        );
                    assert!(matches!(
                        res,
                        Err(StoreError::Backend(ref msg)) if msg == "binding publish failed"
                    ));
                    assert_eq!(guard_dir, commit_dir);
                    assert!(!bundle.event_log_path().exists());
                    assert!(!bundle.context_log_path().exists());

                    // 2. Subsequent commit succeeds and persists marker in the canonical dir.
                    let (mut ev_store, ctx_log, _) = bundle
                        .open_session_logs_with_commit::<String, StoreError, _, _, _, ()>(
                            |_, _, _| Ok(()),
                            |canonical_dir, verify_logs| {
                                verify_logs()?;
                                fs::write(canonical_dir.join("marker.json"), b"{}")
                                    .map_err(|err| StoreError::Backend(err.to_string()))
                            },
                            |()| Ok(()),
                        )
                        .ok()?;
                    let (ev1, _) = sample_two_accepted()?;
                    assert_eq!(ev_store.persist_accepted(&ev1), Ok(()));
                    drop((ev_store, ctx_log));

                    // 3. Existing logs are NOT unlinked when commit fails.
                    let ev_before = fs::read(bundle.event_log_path()).ok()?;
                    let ctx_before = fs::read(bundle.context_log_path()).ok()?;
                    let existing_res = bundle
                        .open_session_logs_with_commit::<String, StoreError, _, _, _, ()>(
                            |_, _, _| Ok(()),
                            |_, _| Err(StoreError::Backend("post-existing commit fail".to_owned())),
                            |()| Ok(()),
                        );
                    assert!(matches!(
                        existing_res,
                        Err(StoreError::Backend(ref msg)) if msg == "post-existing commit fail"
                    ));
                    assert_eq!(fs::read(bundle.event_log_path()).ok()?, ev_before);
                    assert_eq!(fs::read(bundle.context_log_path()).ok()?, ctx_before);

                    // 4. Commit rollback cleanup error surfaces both primary and cleanup errors.
                    let err_dir = TempSessionDir::new("commit-rollback-cleanup-err").ok()?;
                    let err_bundle = SessionPersistence::open(err_dir.path()).ok()?;
                    let cleanup_res = err_bundle
                        .open_session_logs_with_commit_ops::<String, StoreError, _, _, _, (), _, _, _, _>(
                            |_, _, _| Ok(()),
                            |_, _| Err(StoreError::Backend("commit boom".to_owned())),
                            |()| Ok(()),
                            super::super::super::PairMaterializeOps {
                                sync_dir: super::super::super::DirAnchor::sync_all,
                                truncate: super::super::super::truncate_and_sync_file,
                                remove: super::super::super::remove_path,
                            },
                            |_: &Path| Err(io::Error::other("rollback unlink denied")),
                        );
                    assert!(matches!(
                        cleanup_res,
                        Err(StoreError::Backend(ref msg))
                            if msg.contains("commit boom")
                                && msg.contains("failed to roll back logs")
                                && msg.contains("rollback unlink denied")
                    ));
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }

            #[test]
            fn syncs_directory_after_rollback_unlinks_and_surfaces_sync_error() {
                use super::super::super::{
                    PairMaterializeOps, remove_path, truncate_and_sync_file,
                };

                let checked = (|| -> Option<()> {
                    // 1. Fresh commit failure unlinks both logs AND invokes sync_dir afterward.
                    let dir = TempSessionDir::new("commit-rollback-fsync").ok()?;
                    let bundle = SessionPersistence::open(dir.path()).ok()?;
                    let mut sync_calls = 0usize;
                    let mut saw_logs_absent_during_rollback_sync = false;
                    let res = bundle
                        .open_session_logs_with_commit_ops::<String, StoreError, _, _, _, (), _, _, _, _>(
                            |_, _, _| Ok(()),
                            |_, _| Err(StoreError::Backend("commit rejected".to_owned())),
                            |()| Ok(()),
                            PairMaterializeOps {
                                sync_dir: |anchor: &super::super::super::DirAnchor, d: &Path| {
                                    sync_calls += 1;
                                    if sync_calls == 2 {
                                        saw_logs_absent_during_rollback_sync =
                                            !d.join(EVENT_LOG_FILE_NAME).exists()
                                                && !d.join(CONTEXT_LOG_FILE_NAME).exists();
                                    }
                                    anchor.sync_all(d)
                                },
                                truncate: truncate_and_sync_file,
                                remove: remove_path,
                            },
                            remove_path,
                        );
                    assert!(matches!(
                        res,
                        Err(StoreError::Backend(ref msg)) if msg == "commit rejected"
                    ));
                    assert_eq!(sync_calls, 2);
                    assert!(saw_logs_absent_during_rollback_sync);

                    // 2. Rollback directory-sync failure is surfaced alongside the primary error.
                    let dir_err = TempSessionDir::new("commit-rollback-fsync-err").ok()?;
                    let bundle_err = SessionPersistence::open(dir_err.path()).ok()?;
                    let mut err_sync_calls = 0usize;
                    let res_err = bundle_err
                        .open_session_logs_with_commit_ops::<String, StoreError, _, _, _, (), _, _, _, _>(
                            |_, _, _| Ok(()),
                            |_, _| Err(StoreError::Backend("commit rejected".to_owned())),
                            |()| Ok(()),
                            PairMaterializeOps {
                                sync_dir: |anchor: &super::super::super::DirAnchor, d: &Path| {
                                    err_sync_calls += 1;
                                    if err_sync_calls == 1 {
                                        anchor.sync_all(d)
                                    } else {
                                        Err(StoreError::Backend("rollback fsync failed".to_owned()))
                                    }
                                },
                                truncate: truncate_and_sync_file,
                                remove: remove_path,
                            },
                            remove_path,
                        );
                    assert_eq!(err_sync_calls, 2);
                    assert!(matches!(
                        res_err,
                        Err(StoreError::Backend(ref msg))
                            if msg.contains("commit rejected")
                                && msg.contains("failed to roll back logs")
                                && msg.contains("sync directory")
                                && msg.contains("rollback fsync failed")
                    ));
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }

            #[test]
            fn skips_rollback_sync_for_existing_logs_and_surfaces_partial_create_sync_error() {
                use super::super::super::{
                    PairMaterializeOps, remove_path, truncate_and_sync_file,
                };

                let checked = (|| -> Option<()> {
                    // 1. Existing logs commit failure unlinks nothing and skips rollback sync.
                    let existing_dir =
                        TempSessionDir::new("existing-commit-no-rollback-sync").ok()?;
                    let existing_bundle = SessionPersistence::open(existing_dir.path()).ok()?;
                    drop(existing_bundle.open_session_logs::<String>().ok()?);
                    let mut existing_sync_calls = 0usize;
                    let res_existing = existing_bundle
                        .open_session_logs_with_commit_ops::<String, StoreError, _, _, _, (), _, _, _, _>(
                            |_, _, _| Ok(()),
                            |_, _| Err(StoreError::Backend("existing commit fail".to_owned())),
                            |()| Ok(()),
                            PairMaterializeOps {
                                sync_dir: |anchor: &super::super::super::DirAnchor, d: &Path| {
                                    existing_sync_calls += 1;
                                    anchor.sync_all(d)
                                },
                                truncate: truncate_and_sync_file,
                                remove: remove_path,
                            },
                            remove_path,
                        );
                    assert!(matches!(
                        res_existing,
                        Err(StoreError::Backend(ref msg)) if msg == "existing commit fail"
                    ));
                    assert_eq!(existing_sync_calls, 1);

                    // 2. Partial-create rollback (event created, context create fails) syncs dir
                    //    and surfaces rollback dir-sync failures.
                    let partial_dir = TempSessionDir::new("partial-rollback-fsync-err").ok()?;
                    let partial_bundle = SessionPersistence::open(partial_dir.path()).ok()?;
                    let partial_ctx = partial_bundle.context_log_path();
                    let mut partial_sync_calls = 0usize;
                    let res_partial = partial_bundle
                        .open_session_logs_with_ops::<String, StoreError, _, _, _, _>(
                            |_, _, _| {
                                fs::write(&partial_ctx, b"raced")
                                    .map_err(|err| StoreError::Backend(err.to_string()))
                            },
                            PairMaterializeOps {
                                sync_dir: |_: &super::super::super::DirAnchor, _: &Path| {
                                    partial_sync_calls += 1;
                                    Err(StoreError::Backend(
                                        "partial rollback fsync err".to_owned(),
                                    ))
                                },
                                truncate: truncate_and_sync_file,
                                remove: remove_path,
                            },
                        );
                    assert_eq!(partial_sync_calls, 1);
                    assert!(matches!(
                        res_partial,
                        Err(StoreError::Backend(ref msg))
                            if msg.contains("failed to sync directory after rolling back")
                                && msg.contains("partial rollback fsync err")
                    ));
                    assert!(!partial_bundle.event_log_path().exists());
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }

            #[cfg(unix)]
            #[test]
            fn refuses_split_and_preserves_replacement_logs_when_directory_is_replaced() {
                let checked = (|| -> Option<()> {
                    // 1. Populated replacement + failing commit -> replacement logs stay intact!
                    let root = TempSessionDir::new("dir-replace-populated").ok()?;
                    let state = root.parent_path().join("state");
                    let old = root.parent_path().join("old");
                    let other = root.parent_path().join("other");
                    fs::create_dir_all(&state).ok()?;
                    fs::create_dir_all(&other).ok()?;
                    let other_ev = b"{\"kind\":\"other-ev\"}\n";
                    let other_ctx = b"{\"kind\":\"other-ctx\"}\n";
                    fs::write(other.join(EVENT_LOG_FILE_NAME), other_ev).ok()?;
                    fs::write(other.join(CONTEXT_LOG_FILE_NAME), other_ctx).ok()?;

                    let bundle = SessionPersistence::open(&state).ok()?;
                    let res = bundle
                        .open_session_logs_with_commit::<String, StoreError, _, _, _, ()>(
                            |_, _, _| Ok(()),
                            |canonical_dir, _| {
                                fs::rename(canonical_dir, &old)
                                    .and_then(|()| fs::rename(&other, canonical_dir))
                                    .map_err(|err| StoreError::Backend(err.to_string()))?;
                                Err(StoreError::Backend("bindings exist".to_owned()))
                            },
                            |()| Ok(()),
                        );
                    assert!(matches!(
                        res,
                        Err(StoreError::Backend(ref msg))
                            if msg.contains("bindings exist")
                                && msg.contains("removed or replaced")
                                && msg.contains("refused to unlink logs")
                    ));
                    assert_eq!(
                        fs::read(state.join(EVENT_LOG_FILE_NAME)).ok().as_deref(),
                        Some(&other_ev[..])
                    );
                    assert_eq!(
                        fs::read(state.join(CONTEXT_LOG_FILE_NAME)).ok().as_deref(),
                        Some(&other_ctx[..])
                    );
                    assert!(old.join(EVENT_LOG_FILE_NAME).is_file());

                    // 2. Empty replacement + succeeding commit -> fails closed, invokes
                    //    rollback_commit, and surfaces rollback_commit errors cleanly!
                    let root2 = TempSessionDir::new("dir-replace-empty").ok()?;
                    let state2 = root2.parent_path().join("state2");
                    let old2 = root2.parent_path().join("old2");
                    let empty2 = root2.parent_path().join("empty2");
                    fs::create_dir_all(&state2).ok()?;
                    fs::create_dir_all(&empty2).ok()?;
                    let bundle2 = SessionPersistence::open(&state2).ok()?;
                    let mut rolled_back_commit = false;
                    let res2 = bundle2
                        .open_session_logs_with_commit::<String, StoreError, _, _, _, &'static str>(
                            |_, _, _| Ok(()),
                            |canonical_dir, _| {
                                fs::rename(canonical_dir, &old2)
                                    .and_then(|()| fs::rename(&empty2, canonical_dir))
                                    .map_err(|err| StoreError::Backend(err.to_string()))?;
                                Ok("artifact")
                            },
                            |token| {
                                assert_eq!(token, "artifact");
                                rolled_back_commit = true;
                                Err(StoreError::Backend("commit rollback refused".to_owned()))
                            },
                        );
                    assert!(rolled_back_commit);
                    assert!(matches!(
                        res2,
                        Err(StoreError::Backend(ref msg))
                            if msg.contains("removed or replaced")
                                && msg.contains("failed to roll back commit")
                                && msg.contains("commit rollback refused")
                    ));
                    assert!(!state2.join(EVENT_LOG_FILE_NAME).exists());
                    assert!(!state2.join(CONTEXT_LOG_FILE_NAME).exists());

                    // 3. Directory replaced during guard -> fails closed before creating logs!
                    let root3 = TempSessionDir::new("dir-replace-guard").ok()?;
                    let state3 = root3.parent_path().join("state3");
                    let old3 = root3.parent_path().join("old3");
                    let empty3 = root3.parent_path().join("empty3");
                    fs::create_dir_all(&state3).ok()?;
                    fs::create_dir_all(&empty3).ok()?;
                    let bundle3 = SessionPersistence::open(&state3).ok()?;
                    let res3 = bundle3
                        .open_session_logs_with_commit::<String, StoreError, _, _, _, ()>(
                            |canonical_dir, _, _| {
                                fs::rename(canonical_dir, &old3)
                                    .and_then(|()| fs::rename(&empty3, canonical_dir))
                                    .map_err(|err| StoreError::Backend(err.to_string()))
                            },
                            |_, _| Ok(()),
                            |()| Ok(()),
                        );
                    assert!(matches!(
                        res3,
                        Err(StoreError::Backend(ref msg)) if msg.contains("removed or replaced")
                    ));
                    assert!(!state3.join(EVENT_LOG_FILE_NAME).exists());
                    assert!(!state3.join(CONTEXT_LOG_FILE_NAME).exists());
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }

            #[cfg(unix)]
            #[test]
            fn preserves_replaced_log_files_during_commit_rollback() {
                let checked = (|| -> Option<()> {
                    // 1. Replacing event_log.jsonl inside the same dir during commit fails closed
                    //    and preserves the replacement event_log while rolling back contexts.jsonl.
                    let d1 = TempSessionDir::new("replace-ev-file").ok()?;
                    let b1 = SessionPersistence::open(d1.path()).ok()?;
                    let rep_ev = b"{\"replaced\":\"ev\"}\n";
                    let r1 = b1.open_session_logs_with_commit::<String, StoreError, _, _, _, ()>(
                        |_, _, _| Ok(()),
                        |dir, _| {
                            fs::remove_file(dir.join(EVENT_LOG_FILE_NAME))
                                .and_then(|()| fs::write(dir.join(EVENT_LOG_FILE_NAME), rep_ev))
                                .map_err(|err| StoreError::Backend(err.to_string()))
                        },
                        |()| Ok(()),
                    );
                    assert!(matches!(
                        r1,
                        Err(StoreError::Backend(ref msg))
                            if msg.contains("unlinked or replaced")
                                && msg.contains("refused to roll back replaced log")
                    ));
                    assert_eq!(fs::read(b1.event_log_path()).ok().as_deref(), Some(&rep_ev[..]));
                    assert!(!b1.context_log_path().exists());

                    // 2. Replacing contexts.jsonl inside the same dir during commit fails closed
                    //    and preserves the replacement contexts.jsonl while rolling back event_log.
                    let d2 = TempSessionDir::new("replace-ctx-file").ok()?;
                    let b2 = SessionPersistence::open(d2.path()).ok()?;
                    let rep_ctx = b"{\"replaced\":\"ctx\"}\n";
                    let r2 = b2.open_session_logs_with_commit::<String, StoreError, _, _, _, ()>(
                        |_, _, _| Ok(()),
                        |dir, _| {
                            fs::remove_file(dir.join(CONTEXT_LOG_FILE_NAME))
                                .and_then(|()| fs::write(dir.join(CONTEXT_LOG_FILE_NAME), rep_ctx))
                                .map_err(|err| StoreError::Backend(err.to_string()))
                        },
                        |()| Ok(()),
                    );
                    assert!(matches!(
                        r2,
                        Err(StoreError::Backend(ref msg))
                            if msg.contains("unlinked or replaced")
                                && msg.contains("refused to roll back replaced log")
                    ));
                    assert_eq!(fs::read(b2.context_log_path()).ok().as_deref(), Some(&rep_ctx[..]));
                    assert!(!b2.event_log_path().exists());
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }

            #[cfg(unix)]
            #[test]
            fn rollback_preserves_symlink_and_mid_rollback_replaced_directory() {
                let checked = (|| -> Option<()> {
                    // 1. Pass 54 P1 #4a: replacing event_log.jsonl with a symlink pointing to the
                    //    renamed original inode MUST fail identity check and preserve the symlink.
                    let d3 = TempSessionDir::new("replace-ev-symlink").ok()?;
                    let b3 = SessionPersistence::open(d3.path()).ok()?;
                    let r3 = b3.open_session_logs_with_commit::<String, StoreError, _, _, _, ()>(
                        |_, _, _| Ok(()),
                        |dir, _| {
                            let ev = dir.join(EVENT_LOG_FILE_NAME);
                            let moved = dir.join("event_log.orig");
                            fs::rename(&ev, &moved)
                                .and_then(|()| std::os::unix::fs::symlink(&moved, &ev))
                                .map_err(|err| StoreError::Backend(err.to_string()))
                        },
                        |()| Ok(()),
                    );
                    assert!(matches!(
                        r3,
                        Err(StoreError::Backend(ref msg))
                            if msg.contains("unlinked or replaced")
                                && msg.contains("refused to roll back replaced log")
                    ));
                    assert!(
                        fs::symlink_metadata(b3.event_log_path()).ok()?.file_type().is_symlink()
                    );
                    assert!(b3.dir().join("event_log.orig").is_file());
                    assert!(!b3.context_log_path().exists());

                    // 2. Pass 54 P1 #4b: replacing the directory between event-log rollback unlink
                    //    and context-log rollback unlink MUST preserve the replacement directory's
                    //    contexts.jsonl while syncing the original DirAnchor for the unlinked event.
                    let d4 = TempSessionDir::new("dir-swap-mid-rollback").ok()?;
                    let state4 = d4.path().join("state");
                    let old4 = d4.path().join("old");
                    let other4 = d4.path().join("other");
                    fs::create_dir_all(&state4).ok()?;
                    fs::create_dir_all(&other4).ok()?;
                    let other_ctx = b"{\"other\":\"mid-rollback-ctx\"}\n";
                    fs::write(other4.join(CONTEXT_LOG_FILE_NAME), other_ctx).ok()?;
                    let b4 = SessionPersistence::open(&state4).ok()?;
                    let canonical4 = fs::canonicalize(&state4).ok()?;
                    let mut sync_calls4 = 0usize;
                    let r4 = b4
                        .open_session_logs_with_commit_ops::<String, StoreError, _, _, _, (), _, _, _, _>(
                            |_, _, _| Ok(()),
                            |_, _| Err(StoreError::Backend("commit rejected".to_owned())),
                            |()| Ok(()),
                            super::super::super::PairMaterializeOps {
                                sync_dir: |anchor: &super::super::super::DirAnchor, d: &Path| {
                                    sync_calls4 += 1;
                                    anchor.sync_all(d)
                                },
                                truncate: super::super::super::truncate_and_sync_file,
                                remove: super::super::super::remove_path,
                            },
                            |p: &Path| {
                                fs::remove_file(p)?;
                                if p.file_name() == Some(std::ffi::OsStr::new(EVENT_LOG_FILE_NAME))
                                {
                                    fs::rename(&canonical4, &old4)?;
                                    fs::rename(&other4, &canonical4)?;
                                }
                                Ok(())
                            },
                        );
                    assert!(matches!(
                        r4,
                        Err(StoreError::Backend(ref msg))
                            if msg.contains("commit rejected")
                                && msg.contains("removed or replaced")
                                && msg.contains("refused to unlink logs")
                    ));
                    assert_eq!(sync_calls4, 2);
                    assert_eq!(
                        fs::read(state4.join(CONTEXT_LOG_FILE_NAME)).ok().as_deref(),
                        Some(&other_ctx[..])
                    );
                    assert!(!old4.join(EVENT_LOG_FILE_NAME).exists());
                    assert!(old4.join(CONTEXT_LOG_FILE_NAME).is_file());
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }

            #[cfg(unix)]
            #[test]
            fn covers_dir_anchor_and_single_event_rollback_identity_guards() {
                use super::super::super::{
                    DirAnchor, PathIdentityCheck, canonicalize_and_anchor_dir_with,
                    dir_identity_check, ensure_dir_identity_matches,
                    ensure_locked_file_still_at_path_for_check, remove_path,
                    rollback_single_event_error,
                };

                let checked = (|| -> Option<()> {
                    let d3 = TempSessionDir::new("dir-anchor-helpers").ok()?;
                    fs::create_dir_all(d3.path()).ok()?;
                    let anchor = DirAnchor::open(d3.path()).ok()?;
                    let meta_ok = fs::metadata(d3.path()).ok()?;
                    assert_eq!(
                        dir_identity_check((0, 0), Ok(meta_ok), d3.path()),
                        Ok(PathIdentityCheck::Mismatch)
                    );
                    assert_eq!(
                        dir_identity_check(
                            (0, 0),
                            Err(io::Error::new(io::ErrorKind::NotFound, "missing")),
                            d3.path(),
                        ),
                        Ok(PathIdentityCheck::Missing)
                    );
                    assert!(matches!(
                        dir_identity_check(
                            (0, 0),
                            Err(io::Error::new(io::ErrorKind::PermissionDenied, "denied")),
                            d3.path(),
                        ),
                        Err(StoreError::Backend(ref msg)) if msg.contains("verify session directory")
                    ));
                    assert!(matches!(
                        ensure_dir_identity_matches(
                            Err(StoreError::Backend("dir err".into())),
                            d3.path(),
                        ),
                        Err(StoreError::Backend(ref msg)) if msg == "dir err"
                    ));
                    assert!(matches!(
                        ensure_locked_file_still_at_path_for_check(
                            Err(StoreError::Backend("file err".into())),
                            d3.path(),
                        ),
                        Err(StoreError::Backend(ref msg)) if msg == "file err"
                    ));
                    assert!(DirAnchor::open(&d3.path().join("missing")).is_err());
                    assert!(
                        DirAnchor::open_with(d3.path(), File::open, |_| {
                            Err(io::Error::other("meta err"))
                        })
                        .is_err()
                    );
                    assert!(
                        canonicalize_and_anchor_dir_with(
                            &d3.path().join("missing"),
                            DirAnchor::open,
                        )
                        .is_err()
                    );
                    assert!(
                        canonicalize_and_anchor_dir_with(d3.path(), |_| {
                            Err(StoreError::Backend("anchor err".into()))
                        })
                        .is_err()
                    );

                    let ev_path = d3.path().join(EVENT_LOG_FILE_NAME);
                    let ev_file = File::create(&ev_path).ok()?;
                    fs::remove_file(&ev_path).ok()?;
                    let mut rm = remove_path;
                    let mut sd = DirAnchor::sync_all;
                    let res_missing = rollback_single_event_error(
                        &anchor,
                        d3.path(),
                        &ev_file,
                        &ev_path,
                        StoreError::Backend("primary".into()),
                        &mut rm,
                        &mut sd,
                    );
                    assert_eq!(res_missing, StoreError::Backend("primary".into()));
                    let other_dir = d3.parent_path().join("other-anchor");
                    fs::create_dir_all(&other_dir).ok()?;
                    let res_wrong_dir = rollback_single_event_error(
                        &anchor,
                        &other_dir,
                        &ev_file,
                        &other_dir.join(EVENT_LOG_FILE_NAME),
                        StoreError::Backend("primary".into()),
                        &mut rm,
                        &mut sd,
                    );
                    assert!(matches!(
                        res_wrong_dir,
                        StoreError::Backend(ref msg) if msg.contains("removed or replaced")
                    ));
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }

            #[cfg(unix)]
            #[test]
            fn dir_anchor_sync_all_syncs_retained_handle_and_maps_errors() {
                use super::super::super::DirAnchor;

                let checked = (|| -> Option<()> {
                    let d3 = TempSessionDir::new("dir-anchor-sync-all").ok()?;
                    fs::create_dir_all(d3.path()).ok()?;
                    let anchor = DirAnchor::open(d3.path()).ok()?;
                    assert!(matches!(
                        anchor.sync_all_with(d3.path(), |_| Err(io::Error::other("fd sync fail"))),
                        Err(StoreError::Backend(ref msg)) if msg.contains("fd sync fail")
                    ));
                    let vanished_dir = d3.parent_path().join("vanished-after-open");
                    fs::create_dir_all(&vanished_dir).ok()?;
                    let vanished_anchor = DirAnchor::open(&vanished_dir).ok()?;
                    fs::remove_dir(&vanished_dir).ok()?;
                    assert_eq!(vanished_anchor.sync_all(&vanished_dir), Ok(()));
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }

            #[cfg(unix)]
            #[test]
            fn covers_create_new_locked_parent_dir_anchor_and_rollback_sync() {
                use super::super::super::{DirAnchor, remove_path, rollback_published_log_error};

                let checked = (|| -> Option<()> {
                    let d3 = TempSessionDir::new("create-parent-anchor").ok()?;
                    fs::create_dir_all(d3.path()).ok()?;
                    let anchor = DirAnchor::open(d3.path()).ok()?;
                    let other_dir = d3.parent_path().join("other-parent-anchor");
                    fs::create_dir_all(&other_dir).ok()?;
                    let mut rm = remove_path;
                    let mut sd = DirAnchor::sync_all;

                    let pub_path = d3.path().join("pub_rb.jsonl");
                    let pub_file = File::create(&pub_path).ok()?;
                    let res_pub_sync = rollback_published_log_error(
                        &anchor,
                        d3.path(),
                        &pub_file,
                        &pub_path,
                        StoreError::Backend("primary".into()),
                        &mut rm,
                        &mut |_: &DirAnchor, _: &Path| {
                            Err(StoreError::Backend("pub sync fail".into()))
                        },
                    );
                    assert!(matches!(
                        res_pub_sync,
                        StoreError::Backend(ref msg) if msg.contains("pub sync fail")
                    ));
                    let res_pub_missing = rollback_published_log_error(
                        &anchor,
                        d3.path(),
                        &pub_file,
                        &pub_path,
                        StoreError::Backend("primary".into()),
                        &mut rm,
                        &mut sd,
                    );
                    assert_eq!(res_pub_missing, StoreError::Backend("primary".into()));
                    let res_pub_dir = rollback_published_log_error(
                        &anchor,
                        &other_dir,
                        &pub_file,
                        &other_dir.join("pub_rb.jsonl"),
                        StoreError::Backend("primary".into()),
                        &mut rm,
                        &mut sd,
                    );
                    assert!(matches!(
                        res_pub_dir,
                        StoreError::Backend(ref msg) if msg.contains("removed or replaced")
                    ));

                    // 1. Pass 54 P1 #3: replacing the parent directory before publication MUST
                    //    leave BOTH the replacement dir's temp file AND its absent event_log
                    //    completely untouched!
                    let swap_state = d3.parent_path().join("create-swap-state");
                    let swap_old = d3.parent_path().join("create-swap-old");
                    let swap_other = d3.parent_path().join("create-swap-other");
                    fs::create_dir_all(&swap_state).ok()?;
                    fs::create_dir_all(&swap_other).ok()?;
                    let swap_target = swap_state.join(EVENT_LOG_FILE_NAME);
                    let mut captured_tmp_name: Option<std::ffi::OsString> = None;
                    let res_swap = LockedFile::create_new_locked_with_hook(
                        &swap_target,
                        "create event log",
                        |tmp_path| {
                            if let Some(name) = tmp_path.file_name() {
                                captured_tmp_name = Some(name.to_os_string());
                                drop(fs::write(swap_other.join(name), b"other-tmp"));
                            }
                            drop(fs::rename(&swap_state, &swap_old));
                            drop(fs::rename(&swap_other, &swap_state));
                        },
                    );
                    assert!(matches!(
                        res_swap,
                        Err(StoreError::Backend(ref msg)) if msg.contains("removed or replaced")
                    ));
                    assert!(!swap_target.exists());
                    let swap_tmp_name = captured_tmp_name?;
                    assert_eq!(
                        fs::read(swap_state.join(&swap_tmp_name)).ok().as_deref(),
                        Some(&b"other-tmp"[..])
                    );

                    let pre_ev_dir = TempSessionDir::new("existing-ev-raced-ctx").ok()?;
                    let pre_ev_bundle = SessionPersistence::open(pre_ev_dir.path()).ok()?;
                    fs::write(pre_ev_bundle.event_log_path(), b"").ok()?;
                    let pre_ctx = pre_ev_bundle.context_log_path();
                    let res_pre = pre_ev_bundle
                        .open_session_logs_with_guard::<String, StoreError, _>(|_, _| {
                            fs::write(&pre_ctx, b"raced")
                                .map_err(|err| StoreError::Backend(err.to_string()))
                        });
                    assert!(res_pre.is_err());
                    assert!(pre_ev_bundle.event_log_path().is_file());
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }

            #[cfg(unix)]
            #[test]
            fn open_or_create_locked_rejects_parent_swap_with_existing_log() {
                let checked = (|| -> Option<()> {
                    // Pass 54 P1 #3 sibling counterexample: when the replacement directory ALSO
                    // has an existing event_log.jsonl, open_or_create_locked MUST NOT treat it
                    // as clean AlreadyExists contention, delete the replacement temp file, or
                    // reopen the other session's event log!
                    let d3 = TempSessionDir::new("create-parent-swap-existing").ok()?;
                    let swap_state2 = d3.parent_path().join("create-swap-state-2");
                    let swap_old2 = d3.parent_path().join("create-swap-old-2");
                    let swap_other2 = d3.parent_path().join("create-swap-other-2");
                    fs::create_dir_all(&swap_state2).ok()?;
                    fs::create_dir_all(&swap_other2).ok()?;
                    let other_existing = b"{\"other\":\"existing\"}\n";
                    fs::write(swap_other2.join(EVENT_LOG_FILE_NAME), other_existing).ok()?;
                    let swap_target2 = swap_state2.join(EVENT_LOG_FILE_NAME);
                    let mut captured_tmp_name2: Option<std::ffi::OsString> = None;
                    let res_swap2 = LockedFile::open_or_create_locked_with_hook(
                        &swap_target2,
                        "open event log",
                        |tmp_path| {
                            if let Some(name) = tmp_path.file_name() {
                                captured_tmp_name2 = Some(name.to_os_string());
                                drop(fs::write(swap_other2.join(name), b"other-tmp-2"));
                            }
                            drop(fs::rename(&swap_state2, &swap_old2));
                            drop(fs::rename(&swap_other2, &swap_state2));
                        },
                    );
                    assert!(matches!(
                        res_swap2,
                        Err(StoreError::Backend(ref msg)) if msg.contains("removed or replaced")
                    ));
                    assert_eq!(fs::read(&swap_target2).ok().as_deref(), Some(&other_existing[..]));
                    let swap_tmp_name2 = captured_tmp_name2?;
                    assert_eq!(
                        fs::read(swap_state2.join(&swap_tmp_name2)).ok().as_deref(),
                        Some(&b"other-tmp-2"[..])
                    );
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }
        }
    }

    mod file_context_log {
        use super::*;

        mod open {
            use std::io::Write as _;

            use super::*;

            #[test]
            fn opens_replays_truncates_torn_tail_and_rejects_lock_contention() {
                let checked = (|| -> Option<()> {
                    let dir = TempSessionDir::new("context-open-isolated").ok()?;
                    assert!(matches!(
                        FileContextLog::<String>::open(""),
                        Err(StoreError::Backend(_))
                    ));

                    let blocker = TempSessionDir::new("context-open-dir-blocker").ok()?;
                    fs::create_dir_all(blocker.path().join(CONTEXT_LOG_FILE_NAME)).ok()?;
                    assert!(matches!(
                        FileContextLog::<String>::open(blocker.path()),
                        Err(StoreError::Backend(_))
                    ));

                    let (mut log, mut store) = FileContextLog::<String>::open(dir.path()).ok()?;
                    assert!(matches!(
                        FileContextLog::<String>::open(dir.path()),
                        Err(StoreError::Backend(ref msg)) if msg.contains("exclusive lock")
                    ));
                    let c1 = Context::try_new(vec!["goal".to_owned()]).ok()?;
                    let id1 = store
                        .intern_with_persist(c1.clone(), |id, c| log.persist_context(id, c))
                        .ok()?
                        .ok()?;
                    assert_eq!(id1, ContextId::const_new::<1>());
                    let log_path = log.path().to_path_buf();
                    drop(log);

                    let clean_bytes = fs::read(&log_path).ok()?;
                    let mut f = fs::OpenOptions::new().append(true).open(&log_path).ok()?;
                    f.write_all(b"{\"kind\":\"entry\",\"torn").ok()?;
                    drop(f);
                    assert!(fs::read(&log_path).ok()?.len() > clean_bytes.len());

                    let (reopened_log, reopened_store) =
                        FileContextLog::<String>::open(dir.path()).ok()?;
                    assert_eq!(reopened_store.get(id1), Some(&c1));
                    drop(reopened_log);
                    assert_eq!(fs::read(&log_path).ok()?, clean_bytes);

                    let corrupt_dir = TempSessionDir::new("context-open-corrupt").ok()?;
                    fs::create_dir_all(corrupt_dir.path()).ok()?;
                    fs::write(corrupt_dir.path().join(CONTEXT_LOG_FILE_NAME), b"{corrupt\n")
                        .ok()?;
                    assert!(matches!(
                        FileContextLog::<String>::open(corrupt_dir.path()),
                        Err(StoreError::Backend(_))
                    ));
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }
        }

        #[test]
        fn appends_entries_preserves_watermarks_and_scales_past_100_4kib_steps() {
            let checked = (|| -> Option<()> {
                let dir = TempSessionDir::new("context-log-roundtrip").ok()?;
                let (mut log, store) = FileContextLog::<String>::open(dir.path()).ok()?;
                assert_ne!(format!("{log:?}"), "");
                assert_eq!(log.dir(), dir.path());
                assert_eq!(log.path(), dir.path().join(CONTEXT_LOG_FILE_NAME));
                assert!(log.is_empty());
                assert_eq!(log.len(), 0);
                assert!(!log.is_poisoned());
                assert!(store.is_empty());

                // Persist an explicit watermark on an empty log and verify reopen preserves it.
                assert_eq!(log.persist_watermark(Some(ContextId::const_new::<7>())), Ok(()));
                drop(log);
                let (mut log, mut store) = FileContextLog::<String>::open(dir.path()).ok()?;
                assert!(store.is_empty());
                assert_eq!(store.next_id(), Some(ContextId::const_new::<7>()));

                // Append 100 sequential 4 KiB steps in O(1) per step; watermark advances past 7.
                let mut current = Context::<String>::empty();
                let chunk = "y".repeat(4096);
                for _ in 0..100 {
                    current = current.extend(core::slice::from_ref(&chunk)).ok()?;
                    let _ = store
                        .intern_with_persist(current.clone(), |id, c| log.persist_context(id, c))
                        .ok()?
                        .ok()?;
                }
                assert_eq!(log.len(), 100);
                assert!(!log.is_empty());
                drop(log);

                let (reopened_log, reopened_store) =
                    FileContextLog::<String>::open(dir.path()).ok()?;
                assert_eq!(reopened_log.len(), 100);
                assert_eq!(reopened_store.len(), 100);
                assert_eq!(reopened_store.next_id(), Some(ContextId::const_new::<107>()));
                assert_eq!(reopened_store.get(ContextId::const_new::<106>()), Some(&current));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn enforces_lock_caps_rollback_poisoning_and_corrupt_replay_checks() {
            let checked = (|| -> Option<()> {
                let dir = TempSessionDir::new("context-log-errors").ok()?;
                assert!(matches!(FileContextLog::<String>::open(""), Err(StoreError::Backend(_))));
                let dir_as_file = TempSessionDir::new("context-log-dir-blocker").ok()?;
                fs::create_dir_all(dir_as_file.path().join(CONTEXT_LOG_FILE_NAME)).ok()?;
                assert!(matches!(
                    FileContextLog::<String>::open(dir_as_file.path()),
                    Err(StoreError::Backend(_))
                ));

                // Exclusive OS lock rejects concurrent writers.
                let (mut log, _) = FileContextLog::<String>::open(dir.path()).ok()?;
                assert!(matches!(
                    FileContextLog::<String>::open(dir.path()),
                    Err(StoreError::Backend(msg)) if msg.contains("exclusive lock")
                ));

                let c1 = Context::try_new(vec!["a".to_owned()]).ok()?;
                let c2 = Context::try_new(vec!["b".to_owned()]).ok()?;
                assert_eq!(log.persist_context(ContextId::const_new::<1>(), &c1), Ok(()));
                // Duplicate ID fails closed.
                assert!(matches!(
                    log.persist_context(ContextId::const_new::<1>(), &c1),
                    Err(StoreError::Backend(msg)) if msg.contains("already persisted")
                ));

                // Entry count cap, line count cap, and line byte cap fail closed before writing.
                log.max_entries = 1;
                assert!(matches!(
                    log.persist_context(ContextId::const_new::<2>(), &c2),
                    Err(StoreError::Backend(msg)) if msg.contains("entry count")
                ));
                log.max_entries = super::super::MAX_CONTEXT_LOG_ENTRIES;
                log.max_lines = 1;
                assert!(matches!(
                    log.persist_context(ContextId::const_new::<2>(), &c2),
                    Err(StoreError::Backend(msg)) if msg.contains("line count")
                ));
                assert!(matches!(
                    log.persist_watermark(Some(ContextId::const_new::<9>())),
                    Err(StoreError::Backend(msg)) if msg.contains("line count")
                ));
                log.max_lines = super::super::MAX_CONTEXT_LOG_LINES;
                log.max_line_bytes = 8;
                assert!(matches!(
                    log.persist_context(ContextId::const_new::<2>(), &c2),
                    Err(StoreError::RecordTooLarge { limit: 8, .. })
                ));
                assert!(matches!(
                    log.persist_watermark(Some(ContextId::const_new::<9>())),
                    Err(StoreError::RecordTooLarge { limit: 8, .. })
                ));
                log.max_line_bytes = super::super::MAX_CONTEXT_LOG_LINE_BYTES;

                // Simulated partial write + sync failure rolls back cleanly without poisoning.
                let len_before = fs::metadata(log.path()).ok()?.len();
                assert!(matches!(
                    log.append_with_op(12, |f| {
                        use std::io::Write as _;
                        f.write_all(b"{\"partial\":")?;
                        Err(std::io::Error::other("sync fail"))
                    }),
                    Err(StoreError::Backend(_))
                ));
                assert!(!log.is_poisoned());
                assert_eq!(fs::metadata(log.path()).ok()?.len(), len_before);

                // Failed write + failed rollback poisons the context log permanently.
                let log_path = log.path().to_path_buf();
                log.file = LockedFile(File::open(&log_path).ok()?);
                assert!(matches!(
                    log.persist_watermark(Some(ContextId::const_new::<9>())),
                    Err(StoreError::Backend(msg)) if msg.contains("rollback")
                ));
                assert!(log.is_poisoned());
                assert!(matches!(
                    log.persist_context(ContextId::const_new::<2>(), &c2),
                    Err(StoreError::Backend(msg)) if msg.contains("poisoned")
                ));
                assert!(matches!(
                    log.persist_watermark(None),
                    Err(StoreError::Backend(msg)) if msg.contains("poisoned")
                ));
                drop(log);
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn enforces_replay_caps_and_watermark_edge_cases() {
            let checked = (|| -> Option<()> {
                // Corrupt contexts.jsonl fails FileContextLog::open closed.
                let corrupt_dir = TempSessionDir::new("context-log-corrupt-open").ok()?;
                fs::create_dir_all(corrupt_dir.path()).ok()?;
                fs::write(corrupt_dir.path().join(CONTEXT_LOG_FILE_NAME), b"{corrupt\n").ok()?;
                assert!(matches!(
                    FileContextLog::<String>::open(corrupt_dir.path()),
                    Err(StoreError::Backend(_))
                ));

                // Corrupt, truncated, unknown field, duplicate ID, entry cap, and watermark flood fail replay closed.
                let p = Path::new(CONTEXT_LOG_FILE_NAME);
                for raw in [
                    &b"{bad\n"[..],
                    br#"{"kind":"watermark","next_id":1}"#,
                    br#"{"kind":"watermark","next_id":1,"extra":true}
"#,
                    br#"{"kind":"entry","id":1,"context":["a"]}
{"kind":"entry","id":1,"context":["b"]}
"#,
                ] {
                    assert!(matches!(
                        parse_context_log_reader::<_, String>(Cursor::new(raw), p, 1024, 16, 32),
                        Err(StoreError::Backend(_))
                    ));
                }
                assert!(matches!(
                    parse_context_log_reader::<_, String>(
                        Cursor::new(
                            br#"{"kind":"entry","id":1,"context":["a"]}
{"kind":"entry","id":2,"context":["b"]}
"#
                        ),
                        p,
                        1024,
                        1,
                        32,
                    ),
                    Err(StoreError::Backend(msg)) if msg.contains("entry count")
                ));
                assert!(matches!(
                    parse_context_log_reader::<_, String>(
                        Cursor::new(
                            br#"{"kind":"watermark","next_id":1}
{"kind":"watermark","next_id":2}
"#
                        ),
                        p,
                        1024,
                        16,
                        1,
                    ),
                    Err(StoreError::Backend(msg)) if msg.contains("line count")
                ));

                // Watermark > max_id and exhausted watermark (None) with existing entries restore cleanly.
                let above_replayed = parse_context_log_reader::<_, String>(
                    Cursor::new(
                        br#"{"kind":"entry","id":1,"context":["a"]}
{"kind":"watermark","next_id":10}
"#,
                    ),
                    p,
                    1024,
                    16,
                    32,
                )
                .ok()?;
                assert_eq!(above_replayed.store.next_id(), Some(ContextId::const_new::<10>()));
                let none_replayed = parse_context_log_reader::<_, String>(
                    Cursor::new(
                        br#"{"kind":"entry","id":1,"context":["a"]}
{"kind":"watermark","next_id":null}
"#,
                    ),
                    p,
                    1024,
                    16,
                    32,
                )
                .ok()?;
                assert_eq!(none_replayed.store.next_id(), None);
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[derive(Clone, PartialEq, Eq, Hash, serde::Deserialize)]
        struct FailSerializeItem;

        impl symbiote_context::ContextItemBytes for FailSerializeItem {
            fn context_item_bytes(&self) -> usize {
                0
            }
        }

        impl serde::Serialize for FailSerializeItem {
            fn serialize<S: serde::Serializer>(&self, _serializer: S) -> Result<S::Ok, S::Error> {
                Err(serde::ser::Error::custom("injected serialize failure"))
            }
        }

        #[test]
        fn enforces_write_side_context_bijection_and_reopen_parity() {
            let checked = (|| -> Option<()> {
                let dir = TempSessionDir::new("context-log-write-bijection").ok()?;
                let (mut log, _) = FileContextLog::<String>::open(dir.path()).ok()?;

                let c1 = Context::try_new(vec!["alpha".to_owned(), "beta".to_owned()]).ok()?;
                let c2 = Context::try_new(vec!["alpha".to_owned(), "gamma".to_owned()]).ok()?;
                let id1 = ContextId::const_new::<1>();
                let id2 = ContextId::const_new::<2>();
                let id3 = ContextId::const_new::<3>();

                assert_eq!(log.persist_context(id1, &c1), Ok(()));
                assert_eq!(log.ensure_persisted(id1, &c1), Ok(()));
                assert!(matches!(
                    log.ensure_persisted(id1, &c2),
                    Err(StoreError::Backend(msg)) if msg.contains("does not match durable entry")
                ));
                assert!(matches!(
                    log.ensure_persisted(id2, &c2),
                    Err(StoreError::Backend(msg)) if msg.contains("is not durably persisted")
                ));
                let len_after_first = fs::metadata(log.path()).ok()?.len();

                // Direct write of identical Context under a distinct ContextId fails closed before appending.
                assert!(matches!(
                    log.persist_context(id2, &c1),
                    Err(StoreError::Backend(msg)) if msg.contains("duplicate context value")
                ));
                assert_eq!(log.len(), 1);
                assert_eq!(fs::metadata(log.path()).ok()?.len(), len_after_first);

                // Typed serialization failure fails closed before writing.
                let bad_dir = TempSessionDir::new("context-log-bad-ser").ok()?;
                let (mut bad_log, _) =
                    FileContextLog::<FailSerializeItem>::open(bad_dir.path()).ok()?;
                let bad_ctx = Context::try_new(vec![FailSerializeItem]).ok()?;
                assert!(matches!(
                    bad_log.persist_context(id1, &bad_ctx),
                    Err(StoreError::InvalidRecord(msg)) if msg.contains("serialize")
                ));
                assert_eq!(bad_log.len(), 0);
                drop(bad_log);

                // Distinct Context still appends and reopens cleanly.
                assert_eq!(log.persist_context(id2, &c2), Ok(()));
                drop(log);

                let (mut reopened_log, reopened_store) =
                    FileContextLog::<String>::open(dir.path()).ok()?;
                assert_eq!(reopened_log.len(), 2);
                assert_eq!(reopened_store.get(id1), Some(&c1));
                assert_eq!(reopened_store.get(id2), Some(&c2));
                assert_eq!(reopened_store.find_id(&c1), Some(id1));
                assert_eq!(reopened_store.find_id(&c2), Some(id2));

                // Reopened log still enforces write-side bijection against previously persisted entries.
                let len_before_reopened_dup = fs::metadata(reopened_log.path()).ok()?.len();
                assert!(matches!(
                    reopened_log.persist_context(id3, &c1),
                    Err(StoreError::Backend(msg)) if msg.contains("duplicate context value")
                ));
                assert_eq!(reopened_log.len(), 2);
                assert_eq!(fs::metadata(reopened_log.path()).ok()?.len(), len_before_reopened_dup);
                drop(reopened_log);

                // Non-canonical whitespace on disk still canonicalizes on open and rejects duplicates.
                let spaced_dir = TempSessionDir::new("context-log-spaced-bijection").ok()?;
                fs::create_dir_all(spaced_dir.path()).ok()?;
                fs::write(
                    spaced_dir.path().join(CONTEXT_LOG_FILE_NAME),
                    b"{ \"kind\" : \"entry\" , \"id\" : 1 , \"context\" : [ \"alpha\" , \"beta\" ] }\n",
                )
                .ok()?;
                let (mut spaced_log, spaced_store) =
                    FileContextLog::<String>::open(spaced_dir.path()).ok()?;
                assert_eq!(spaced_store.get(id1), Some(&c1));
                assert!(matches!(
                    spaced_log.persist_context(id2, &c1),
                    Err(StoreError::Backend(msg)) if msg.contains("duplicate context value")
                ));
                drop(spaced_log);

                // Final reopen parity check.
                let (final_log, final_store) = FileContextLog::<String>::open(dir.path()).ok()?;
                assert_eq!(final_log.len(), 2);
                assert_eq!(final_store, reopened_store);
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
        #[serde(transparent)]
        struct TestJsonValue(serde_json::Value);

        impl symbiote_context::ContextItemBytes for TestJsonValue {
            fn context_item_bytes(&self) -> usize {
                self.0.to_string().len()
            }
        }

        #[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
        #[serde(transparent)]
        struct TestMarking(symbiote_petri::Marking<u8>);

        impl symbiote_context::ContextItemBytes for TestMarking {
            fn context_item_bytes(&self) -> usize {
                self.0.total_tokens()
            }
        }

        #[test]
        fn enforces_value_equality_bijection_and_streaming_round_trip_for_generic_items() {
            let checked = (|| -> Option<()> {
                let id1 = ContextId::const_new::<1>();
                let id2 = ContextId::const_new::<2>();

                // 1. Signed zero serde_json::Value: [0.0] and [-0.0] compare equal in Rust Eq
                //    despite distinct JSON bytes and must be rejected as duplicate values.
                let zero_dir = TempSessionDir::new("context-log-signed-zero").ok()?;
                let (mut zero_log, _) =
                    FileContextLog::<TestJsonValue>::open(zero_dir.path()).ok()?;
                let pos_zero =
                    Context::try_new(vec![TestJsonValue(serde_json::json!(0.0))]).ok()?;
                let neg_zero =
                    Context::try_new(vec![TestJsonValue(serde_json::json!(-0.0))]).ok()?;
                assert_eq!(pos_zero, neg_zero);
                assert_eq!(zero_log.persist_context(id1, &pos_zero), Ok(()));
                assert!(matches!(
                    zero_log.persist_context(id2, &neg_zero),
                    Err(StoreError::Backend(msg)) if msg.contains("duplicate context value")
                ));
                drop(zero_log);
                let (_, re_zero_store) =
                    FileContextLog::<TestJsonValue>::open(zero_dir.path()).ok()?;
                assert_eq!(re_zero_store.get(id1), Some(&pos_zero));

                // 2. Context<u128> round-trips through JSONL without internal-tag buffering failures.
                let u128_dir = TempSessionDir::new("context-log-u128").ok()?;
                let (mut u128_log, mut u128_store) =
                    FileContextLog::<u128>::open(u128_dir.path()).ok()?;
                let big = Context::try_new(vec![1u128, u128::MAX]).ok()?;
                let big_id = u128_store
                    .intern_with_persist(big.clone(), |id, c| u128_log.persist_context(id, c))
                    .ok()?
                    .ok()?;
                drop(u128_log);
                let (_, re_u128_store) = FileContextLog::<u128>::open(u128_dir.path()).ok()?;
                assert_eq!(re_u128_store.get(big_id), Some(&big));

                // 3. Context<Marking<u8>> round-trips through JSONL (string map keys -> PlaceId u16)
                //    while duplicate JSON place keys are rejected.
                assert!(
                    serde_json::from_str::<symbiote_petri::Marking<u8>>(
                        r#"{"places":{"1":[7],"1":[]}}"#,
                    )
                    .is_err()
                );
                let mark_dir = TempSessionDir::new("context-log-marking").ok()?;
                let (mut mark_log, mut mark_store) =
                    FileContextLog::<TestMarking>::open(mark_dir.path()).ok()?;
                let filled = Context::try_new(vec![TestMarking(
                    symbiote_petri::Marking::with_token(PlaceId::const_new::<1>(), 7u8),
                )])
                .ok()?;
                let mark_id = mark_store
                    .intern_with_persist(filled.clone(), |id, c| mark_log.persist_context(id, c))
                    .ok()?
                    .ok()?;
                drop(mark_log);
                let (_, re_mark_store) =
                    FileContextLog::<TestMarking>::open(mark_dir.path()).ok()?;
                assert_eq!(re_mark_store.get(mark_id), Some(&filled));

                // 4. Lossy JSON round-trip (Some(()) -> null -> None) fails closed before writing.
                let opt_dir = TempSessionDir::new("context-log-some-unit").ok()?;
                let (mut opt_log, _) = FileContextLog::<Option<()>>::open(opt_dir.path()).ok()?;
                let lossy = Context::try_new(vec![Some(())]).ok()?;
                assert!(matches!(
                    opt_log.persist_context(id1, &lossy),
                    Err(StoreError::InvalidRecord(msg)) if msg.contains("round-trip decode equality")
                ));
                assert!(opt_log.is_empty());
                assert_eq!(fs::metadata(opt_log.path()).ok()?.len(), 0);
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
        struct CollidingLogItem(u8);

        impl core::hash::Hash for CollidingLogItem {
            fn hash<H: core::hash::Hasher>(&self, state: &mut H) {
                state.write_u8(0);
            }
        }

        impl symbiote_context::ContextItemBytes for CollidingLogItem {
            fn context_item_bytes(&self) -> usize {
                1
            }
        }

        #[test]
        fn resolves_hash_collisions_and_matches_context_store_entry_cap() {
            assert_eq!(crate::MAX_CONTEXT_LOG_ENTRIES, symbiote_context::MAX_CONTEXT_STORE_ENTRIES);
            let checked = (|| -> Option<()> {
                let dir = TempSessionDir::new("context-log-hash-collision").ok()?;
                let (mut log, _) = FileContextLog::<CollidingLogItem>::open(dir.path()).ok()?;
                let id1 = ContextId::const_new::<1>();
                let id2 = ContextId::const_new::<2>();
                let id3 = ContextId::const_new::<3>();
                let c1 = Context::try_new(vec![CollidingLogItem(1)]).ok()?;
                let c2 = Context::try_new(vec![CollidingLogItem(2)]).ok()?;

                assert_eq!(log.persist_context(id1, &c1), Ok(()));
                assert_eq!(log.persist_context(id2, &c2), Ok(()));
                assert!(matches!(
                    log.persist_context(id3, &c1),
                    Err(StoreError::Backend(msg)) if msg.contains("duplicate context value")
                ));
                assert!(matches!(
                    log.persist_context(id3, &c2),
                    Err(StoreError::Backend(msg)) if msg.contains("duplicate context value")
                ));
                drop(log);

                let (mut reopened, store) =
                    FileContextLog::<CollidingLogItem>::open(dir.path()).ok()?;
                assert_eq!(store.find_id(&c1), Some(id1));
                assert_eq!(store.find_id(&c2), Some(id2));
                assert!(matches!(
                    reopened.persist_context(id3, &c2),
                    Err(StoreError::Backend(msg)) if msg.contains("duplicate context value")
                ));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn enforces_unified_max_context_total_bytes_before_writing() {
            let checked = (|| -> Option<()> {
                let dir = TempSessionDir::new("context-log-byte-cap").ok()?;
                let mut durable = DurableContextStore::<String>::open(dir.path()).ok()?;
                let exact =
                    Context::try_new(vec!["x".repeat(symbiote_context::MAX_CONTEXT_TOTAL_BYTES)])
                        .ok()?;
                let oversized = Context::try_new(vec![
                    "x".repeat(symbiote_context::MAX_CONTEXT_TOTAL_BYTES),
                    "y".to_owned(),
                ])
                .ok()?;

                assert_eq!(durable.intern(exact.clone()), Ok(Ok(ContextId::const_new::<1>())));
                let size_after_exact = fs::metadata(durable.log().path()).ok()?.len();

                assert_eq!(
                    durable.intern(oversized.clone()),
                    Ok(Err(symbiote_context::ContextError::ByteLimitExceeded))
                );
                assert_eq!(durable.len(), 1);
                assert_eq!(fs::metadata(durable.log().path()).ok()?.len(), size_after_exact);

                let (mut log, _) = durable.into_parts();
                assert_eq!(
                    log.persist_context(ContextId::const_new::<2>(), &oversized),
                    Err(StoreError::RecordTooLarge {
                        actual: symbiote_context::MAX_CONTEXT_TOTAL_BYTES + 1,
                        limit: symbiote_context::MAX_CONTEXT_TOTAL_BYTES,
                    })
                );
                assert_eq!(log.len(), 1);
                assert_eq!(fs::metadata(log.path()).ok()?.len(), size_after_exact);
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn persists_worst_case_escaped_max_context_total_bytes_payload_across_reopen() {
            let checked = (|| -> Option<()> {
                let dir = TempSessionDir::new("context-log-escaped-parity").ok()?;
                let mut durable = DurableContextStore::<String>::open(dir.path()).ok()?;
                let worst_case_nul = Context::try_new(vec![
                    "\u{0000}".repeat(symbiote_context::MAX_CONTEXT_TOTAL_BYTES),
                ])
                .ok()?;
                assert_eq!(
                    durable.intern(worst_case_nul.clone()),
                    Ok(Ok(ContextId::const_new::<1>()))
                );
                drop(durable);

                let (_reopened_log, reopened_store) =
                    FileContextLog::<String>::open(dir.path()).ok()?;
                assert_eq!(reopened_store.get(ContextId::const_new::<1>()), Some(&worst_case_nul));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn rejects_oversized_raw_entry_before_parsing_later_lines() {
            let checked = (|| -> Option<()> {
                let dir = TempSessionDir::new("context-log-early-byte-reject").ok()?;
                fs::create_dir_all(dir.path()).ok()?;
                let path = dir.path().join(CONTEXT_LOG_FILE_NAME);
                let five_mib = "a".repeat(5 * 1024 * 1024);
                let line1 = format!(r#"{{"kind":"entry","id":1,"context":["{five_mib}"]}}"#);
                let payload = format!("{line1}\n{{malformed-line-2\n");
                fs::write(&path, payload).ok()?;

                let open_err = FileContextLog::<String>::open(dir.path());
                assert!(matches!(
                    open_err,
                    Err(StoreError::Backend(ref msg))
                        if msg.contains("line 1") && msg.contains("payload size")
                ));
                let readonly_err = FileContextLog::<String>::load_readonly(dir.path());
                assert!(matches!(
                    readonly_err,
                    Err(StoreError::Backend(ref msg))
                        if msg.contains("line 1") && msg.contains("payload size")
                ));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn context_log_line_visitor_rejects_missing_duplicate_and_mismatched_fields() {
            let bad_lines: &[&[u8]] = &[
                b"{\"kind\":\"watermark\"}\n",
                b"{\"kind\":\"watermark\",\"next_id\":1,\"id\":1}\n",
                b"{\"kind\":\"watermark\",\"next_id\":1,\"context\":[]}\n",
                b"{\"kind\":\"entry\",\"id\":1,\"context\":[],\"next_id\":2}\n",
                b"{\"kind\":\"entry\",\"kind\":\"entry\",\"id\":1,\"context\":[]}\n",
                b"{\"kind\":\"entry\",\"id\":1,\"id\":2,\"context\":[]}\n",
                b"{\"kind\":\"entry\",\"id\":1,\"context\":[],\"context\":[]}\n",
                b"{\"kind\":\"watermark\",\"next_id\":1,\"next_id\":2}\n",
                b"{\"kind\":\"unknown\",\"id\":1}\n",
                b"{\"id\":1,\"context\":[]}\n",
                b"{\"kind\":\"entry\",\"context\":[]}\n",
                b"{\"kind\":\"entry\",\"id\":1}\n",
                b"[]\n",
            ];
            for &line in bad_lines {
                assert!(
                    parse_context_log_reader::<_, String>(
                        Cursor::new(line),
                        Path::new(CONTEXT_LOG_FILE_NAME),
                        1024,
                        16,
                        32,
                    )
                    .is_err(),
                    "expected corrupt line rejection for {:?}",
                    String::from_utf8_lossy(line),
                );
            }
        }

        #[test]
        fn durable_context_store_couples_interning_lookup_and_reopen_parity() {
            let checked = (|| -> Option<()> {
                let dir = TempSessionDir::new("durable-context-store").ok()?;
                let persistence = SessionPersistence::open(dir.path()).ok()?;
                let mut durable = persistence.open_durable_context_store::<String>().ok()?;
                assert!(durable.is_empty());
                assert_eq!(durable.len(), 0);
                assert_eq!(durable.next_id(), Some(ContextId::const_new::<1>()));

                let c1 = Context::try_new(vec!["seed".to_owned()]).ok()?;
                let c2 = Context::try_new(vec!["seed".to_owned(), "next".to_owned()]).ok()?;
                let id1 = durable.intern(c1.clone()).ok()?.ok()?;
                assert_eq!(durable.intern(c1.clone()).ok()?.ok()?, id1);
                let id2 = durable.intern(c2.clone()).ok()?.ok()?;
                assert_ne!(id1, id2);
                assert_eq!(durable.len(), 2);
                assert!(!durable.is_empty());
                assert_eq!(durable.get(id1), Some(&c1));
                assert_eq!(durable.find_id(&c2), Some(id2));
                assert_eq!(durable.contexts().len(), 2);
                assert_eq!(durable.log().len(), 2);
                assert_eq!(durable.next_id(), Some(ContextId::const_new::<3>()));
                drop(durable);

                let reopened = DurableContextStore::<String>::open(dir.path()).ok()?;
                assert_eq!(reopened.get(id1), Some(&c1));
                assert_eq!(reopened.get(id2), Some(&c2));
                assert_eq!(reopened.next_id(), Some(ContextId::const_new::<3>()));
                let (log, store) = reopened.into_parts();
                assert_eq!(log.len(), 2);
                assert_eq!(store.len(), 2);
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[cfg(unix)]
        #[test]
        fn releases_exclusive_lock_on_drop_even_with_duplicated_descriptor() {
            let checked = (|| -> Option<()> {
                let dir = TempSessionDir::new("context-log-dup-fd-unlock").ok()?;
                let (log, _store) = FileContextLog::<String>::open(dir.path()).ok()?;
                let dup_fd = log.file.as_file().try_clone().ok()?;
                drop(log);
                let reopened = FileContextLog::<String>::open(dir.path());
                assert!(reopened.is_ok(), "reopen failed while dup fd lived: {reopened:?}");
                drop(reopened);
                drop(dup_fd);
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }
    }

    mod readonly_inspection {
        use std::io::Write as _;

        use super::*;

        #[test]
        fn inspects_live_locked_session_and_ignores_incomplete_trailing_line() {
            let checked = (|| -> Option<()> {
                let dir = TempSessionDir::new("readonly-live").ok()?;
                let (ev1, ev2) = sample_two_accepted()?;
                let rej_id = EventId::try_new(2, 1).ok()?;
                let persistence = SessionPersistence::open(dir.path()).ok()?;

                // Hold both exclusive writer locks simultaneously.
                let mut event_store = persistence.open_event_log().ok()?;
                let (mut context_log, mut contexts) =
                    persistence.open_context_log::<String>().ok()?;

                let c1 = Context::try_new(vec!["goal".to_owned()]).ok()?;
                let id1 = contexts
                    .intern_with_persist(c1.clone(), |id, ctx| context_log.persist_context(id, ctx))
                    .ok()?
                    .ok()?;
                assert_eq!(event_store.persist_accepted(&ev1), Ok(()));
                assert_eq!(event_store.persist_rejected(rej_id, "late"), Ok(()));
                assert_eq!(event_store.persist_accepted(&ev2), Ok(()));

                // On Windows, LockFileEx rejects second-handle reads while exclusively locked.
                #[cfg(not(unix))]
                {
                    drop(event_store);
                    drop(context_log);
                }

                // Live read-only inspection succeeds without lock contention on Unix.
                let ro = SessionPersistence::open_readonly(dir.path()).ok()?;
                let snap = ro.load_readonly_event_log_snapshot().ok()?;
                assert_eq!(snap.accepted, vec![ev1.clone(), ev2.clone()]);
                assert_eq!(snap.rejected, vec![rej_id]);

                let ro_contexts = ro.load_readonly_contexts::<String>().ok()?;
                assert_eq!(ro_contexts.get(id1), Some(&c1));

                // Simulate mid-flush partial trailing line without '\n' on both logs.
                let ev_clean_len = fs::metadata(ro.event_log_path()).ok()?.len();
                let ctx_clean_len = fs::metadata(ro.context_log_path()).ok()?.len();
                #[cfg(unix)]
                {
                    drop(event_store);
                    drop(context_log);
                }
                let mut ev_append =
                    fs::OpenOptions::new().append(true).open(ro.event_log_path()).ok()?;
                ev_append.write_all(br#"{"kind":"rejected","id":"partial"#).ok()?;
                let mut ctx_append =
                    fs::OpenOptions::new().append(true).open(ro.context_log_path()).ok()?;
                ctx_append.write_all(br#"{"kind":"entry","id":99"#).ok()?;

                // Read-only inspection reports torn trailing line health while preserving committed lines.
                let (partial_snap, ev_health) =
                    ro.load_readonly_event_log_snapshot_with_health().ok()?;
                assert_eq!(ev_health, LogTailHealth::TornTrailingLine);
                assert_eq!(partial_snap.accepted, vec![ev1.clone(), ev2.clone()]);
                assert_eq!(partial_snap.rejected, vec![rej_id]);
                let (partial_ctx, ctx_health) =
                    ro.load_readonly_contexts_with_health::<String>().ok()?;
                assert_eq!(ctx_health, LogTailHealth::TornTrailingLine);
                assert_eq!(partial_ctx.get(id1), Some(&c1));

                // Writable open auto-truncates the unacknowledged trailing partial line and fsyncs,
                // aligning status and resume while keeping subsequent appends clean.
                let mut recovered_ev = FileEventLogStore::open(dir.path()).ok()?;
                let (mut recovered_ctx_log, recovered_contexts) =
                    FileContextLog::<String>::open(dir.path()).ok()?;
                assert_eq!(fs::metadata(ro.event_log_path()).ok()?.len(), ev_clean_len);
                assert_eq!(fs::metadata(ro.context_log_path()).ok()?.len(), ctx_clean_len);
                assert_eq!(recovered_ev.accepted(), &[ev1.clone(), ev2.clone()]);
                assert_eq!(recovered_contexts.get(id1), Some(&c1));
                let rej2 = EventId::try_new(2, 2).ok()?;
                assert_eq!(recovered_ev.persist_rejected(rej2, "after-truncate"), Ok(()));
                let c2 = Context::try_new(vec!["after-truncate".to_owned()]).ok()?;
                assert_eq!(
                    recovered_ctx_log.persist_context(ContextId::const_new::<2>(), &c2),
                    Ok(())
                );
                drop(recovered_ev);
                drop(recovered_ctx_log);

                let (clean_snap, clean_ev_health) =
                    ro.load_readonly_event_log_snapshot_with_health().ok()?;
                assert_eq!(clean_ev_health, LogTailHealth::Clean);
                assert_eq!(clean_snap.accepted, vec![ev1, ev2]);
                assert_eq!(clean_snap.rejected, vec![rej_id, rej2]);
                let (clean_ctx, clean_ctx_health) =
                    ro.load_readonly_contexts_with_health::<String>().ok()?;
                assert_eq!(clean_ctx_health, LogTailHealth::Clean);
                assert_eq!(clean_ctx.get(id1), Some(&c1));
                assert_eq!(clean_ctx.get(ContextId::const_new::<2>()), Some(&c2));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn falls_back_to_contexts_json_and_fails_closed_on_missing_or_corrupt_files() {
            let checked = (|| -> Option<()> {
                // Empty and nonexistent paths fail closed without creating directories.
                assert!(matches!(
                    SessionPersistence::open_readonly(""),
                    Err(StoreError::Backend(_))
                ));
                let missing = TempSessionDir::new("readonly-missing").ok()?;
                assert!(matches!(
                    SessionPersistence::open_readonly(missing.path()),
                    Err(StoreError::Backend(_))
                ));
                assert!(!missing.path().exists());

                // Existing directory without event_log.jsonl fails event log read-only load,
                // returns empty ContextStore for FileContextLog::load_readonly, and loads
                // contexts.json fallback via SessionPersistence::load_readonly_contexts.
                let dir = TempSessionDir::new("readonly-fallback").ok()?;
                let persistence = SessionPersistence::open(dir.path()).ok()?;
                let ro = SessionPersistence::open_readonly(dir.path()).ok()?;
                assert!(matches!(
                    ro.load_readonly_event_log_snapshot(),
                    Err(StoreError::Backend(_))
                ));
                assert_eq!(
                    FileContextLog::<String>::load_readonly(dir.path()).map(|c| c.entries().len()),
                    Ok(0)
                );

                let mut store = ContextStore::new();
                let ctx = Context::try_new(vec!["snapshot-only".to_owned()]).ok()?;
                let id = store.intern(ctx.clone()).ok()?;
                assert_eq!(persistence.save_contexts(&store), Ok(()));
                let fallback = ro.load_readonly_contexts::<String>().ok()?;
                assert_eq!(fallback.get(id), Some(&ctx));

                // Directory in place of contexts.jsonl fails closed on open.
                let bad_ctx_dir = TempSessionDir::new("readonly-bad-ctx").ok()?;
                fs::create_dir_all(bad_ctx_dir.path().join(CONTEXT_LOG_FILE_NAME)).ok()?;
                assert!(matches!(
                    FileContextLog::<String>::load_readonly(bad_ctx_dir.path()),
                    Err(StoreError::Backend(_))
                ));
                assert!(matches!(
                    SessionPersistence::open_readonly(bad_ctx_dir.path())
                        .and_then(|p| p.load_readonly_contexts::<String>()),
                    Err(StoreError::Backend(_))
                ));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn temp_session_dir_preserves_preexisting_marker_on_collision_and_early_error() {
            let checked = (|| -> Option<()> {
                let sandbox = TempSessionDir::new("collision-sandbox").ok()?;
                let base = sandbox.parent_path();
                let pid = std::process::id();
                let colliding = base.join(format!("symbiote-runtime-audit-{pid}-0"));
                let marker = colliding.join("owner");
                fs::create_dir(&colliding).ok()?;
                fs::write(&marker, b"previous owner").ok()?;

                // 1. Normal completion: retries past colliding candidate, keeps session child absent,
                //    cleans only owned parent on drop, and preserves pre-existing marker.
                let counter_ok = AtomicU64::new(0);
                let owned = TempSessionDir::create_in(base, "audit", &counter_ok, 4).ok()?;
                assert!(!owned.path().exists());
                assert_ne!(owned.parent_path(), colliding);
                let owned_parent = owned.parent_path().to_path_buf();
                assert!(SessionPersistence::open_readonly(owned.path()).is_err());
                drop(owned);
                assert!(!owned_parent.exists());
                assert_eq!(fs::read_to_string(&marker).ok().as_deref(), Some("previous owner"));

                // 2. Early-error startup path (exhausted retry budget): Drop is never armed and marker survives.
                let counter_err = AtomicU64::new(0);
                assert!(TempSessionDir::create_in(base, "audit", &counter_err, 1).is_err());
                assert_eq!(fs::read_to_string(&marker).ok().as_deref(), Some("previous owner"));

                // 3. Early-error path after exclusive creation (non-directory blocker inside owned session):
                let counter_early = AtomicU64::new(0);
                let owned_early =
                    TempSessionDir::create_in(base, "audit", &counter_early, 4).ok()?;
                let early_parent = owned_early.parent_path().to_path_buf();
                fs::write(owned_early.path(), b"blocker").ok()?;
                assert!(FileEventLogStore::open(owned_early.path()).is_err());
                drop(owned_early);
                assert!(!early_parent.exists());
                assert_eq!(fs::read_to_string(&marker).ok().as_deref(), Some("previous owner"));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn persist_rejected_truncates_oversized_reason_when_envelope_fits() {
            let checked = (|| -> Option<()> {
                let dir = TempSessionDir::new("rej-trunc").ok()?;
                let mut trunc_store = FileEventLogStore::open(dir.path()).ok()?;
                trunc_store.max_line_bytes = 96;
                let long_rej_id = EventId::try_new(9, 1).ok()?;
                let long_reason = "r".repeat(512);
                assert_eq!(trunc_store.persist_rejected(long_rej_id, &long_reason), Ok(()));
                assert!(
                    trunc_store
                        .rejected_reasons()
                        .iter()
                        .any(|(id, r)| *id == long_rej_id && r.len() < 96)
                );
                drop(trunc_store);
                let reopened_trunc = FileEventLogStore::open(dir.path()).ok()?;
                assert!(reopened_trunc.rejected_reasons().iter().any(|(id, _)| *id == long_rej_id));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn ensure_dir_durable_syncs_created_directories_and_preexisting_parent() {
            let checked = (|| -> Option<()> {
                let sandbox = TempSessionDir::new("parent-sync").ok()?;
                let nested = sandbox.parent_path().join("nested").join("session");
                let mut synced = Vec::new();
                assert_eq!(
                    super::super::ensure_dir_durable_with(&nested, "create test dir", |p| {
                        synced.push(p.to_path_buf());
                        Ok(())
                    }),
                    Ok(())
                );
                assert_eq!(
                    synced,
                    vec![
                        nested.clone(),
                        sandbox.parent_path().join("nested"),
                        sandbox.parent_path().to_path_buf(),
                    ]
                );

                // Already-existing directory requires zero extra parent syncs.
                synced.clear();
                assert_eq!(
                    super::super::ensure_dir_durable_with(&nested, "create test dir", |p| {
                        synced.push(p.to_path_buf());
                        Ok(())
                    }),
                    Ok(())
                );
                assert_eq!(synced, Vec::<PathBuf>::new());

                // Parent sync failure propagates fail-closed.
                let nested_fail = sandbox.parent_path().join("fail-parent-sync");
                let fail_res =
                    super::super::ensure_dir_durable_with(&nested_fail, "create test dir", |p| {
                        if p == sandbox.parent_path() {
                            return Err(StoreError::Backend(
                                "simulated parent sync error".to_owned(),
                            ));
                        }
                        Ok(())
                    });
                assert!(matches!(
                    fail_res,
                    Err(StoreError::Backend(msg)) if msg.contains("simulated parent sync error")
                ));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }
    }
}

#[cfg(test)]
mod proptests {
    use std::fs;
    use std::io;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    use proptest::prelude::*;
    use symbiote_context::{Context, ContextId, ContextStore};
    use symbiote_event_log::EventId;

    use super::{
        CONTEXT_LOG_FILE_NAME, CONTEXTS_FILE_NAME, EVENT_LOG_FILE_NAME, FileContextLog,
        FileEventLogStore, SessionPersistence, load_context_store, save_context_store,
    };
    use crate::event_store::{ContextStoreSink as _, EventLogStore, StoreError};

    static PROP_DIR_COUNTER: AtomicU64 = AtomicU64::new(0);
    const MAX_PROP_DIR_ATTEMPTS: usize = 64;

    struct PropTempDir {
        owned_parent: PathBuf,
        session_path: PathBuf,
    }

    impl PropTempDir {
        fn new() -> io::Result<Self> {
            Self::create_in(&std::env::temp_dir(), &PROP_DIR_COUNTER, MAX_PROP_DIR_ATTEMPTS)
        }

        fn create_in(base: &Path, counter: &AtomicU64, max_attempts: usize) -> io::Result<Self> {
            let pid = std::process::id();
            for _ in 0..max_attempts {
                let seq = counter.fetch_add(1, Ordering::Relaxed);
                let owned_parent = base.join(format!("symbiote-file-store-prop-{pid}-{seq}"));
                match fs::create_dir(&owned_parent) {
                    Ok(()) => {
                        let session_path = owned_parent.join("session");
                        return Ok(Self { owned_parent, session_path });
                    }
                    Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(err) => return Err(err),
                }
            }
            Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!(
                    "failed to create exclusive prop temp dir under `{}` after {max_attempts} attempts",
                    base.display()
                ),
            ))
        }

        fn path(&self) -> &Path {
            &self.session_path
        }

        fn parent_path(&self) -> &Path {
            &self.owned_parent
        }
    }

    impl Drop for PropTempDir {
        fn drop(&mut self) {
            drop(fs::remove_dir_all(&self.owned_parent));
        }
    }

    mod file_event_log_store {
        use super::*;

        mod event_log_store {
            use std::collections::BTreeMap;

            use symbiote_atlas::{PatternId, PatternVersion, sequence};
            use symbiote_event_log::Proposal;
            use symbiote_kernel::{CapabilityId, Command, ExecutionState, JobId, SessionId};
            use symbiote_petri::GuardTag;

            use super::*;
            use crate::{
                AcceptedReportMetadata, ExpansionProposalIdentity, JobReportSeq, WorkerReportDigest,
            };

            mod persist_accepted_with_metadata {
                use super::*;

                proptest! {
                    #![proptest_config(ProptestConfig::with_cases(12))]

                    #[test]
                    fn round_trips_any_report_metadata_across_close_and_reopen(
                        high in any::<u64>(),
                        low in any::<u64>(),
                        suffix in "[a-z0-9]{1,8}",
                        ver_raw in prop::option::of(1u16..=32),
                        outcome_raw in 1u16..=16,
                        cursor_raw in 1u64..=64,
                    ) {
                        if let (Ok(dir), Ok(wf), Ok(pid), Ok(ev_id), Ok(outcome), Ok(cursor_seq)) = (
                            PropTempDir::new(),
                            sequence(vec![CapabilityId::const_new::<1>()]),
                            PatternId::try_new(format!("pat/{suffix}")),
                            EventId::try_new(1, 1),
                            GuardTag::try_new(outcome_raw),
                            JobReportSeq::try_new(cursor_raw),
                        ) {
                            let mut state = ExecutionState::new();
                            let Ok(ev) = state.apply(Proposal::new(
                                ev_id,
                                Command::StartSession {
                                    session: SessionId::const_new::<1>(),
                                    workflow: wf,
                                    initial_context_id: ContextId::const_new::<1>(),
                                    entry_outcome: GuardTag::const_new::<1>(),
                                    run_salt: None,
                                },
                            )) else {
                                return Err(TestCaseError::fail("StartSession apply failed"));
                            };
                            let version = ver_raw.and_then(|v| PatternVersion::try_new(v).ok());
                            let j1 = JobId::const_new::<1>();
                            let meta = AcceptedReportMetadata {
                                report_digest: Some(WorkerReportDigest::from_parts(high, low)),
                                expansion_identity: Some(ExpansionProposalIdentity::PatternRef {
                                    id: pid,
                                    version,
                                }),
                                succeeded_outcome: Some(outcome),
                                job_report_cursor: Some((j1, cursor_seq)),
                            };
                            {
                                let Ok(mut store) = FileEventLogStore::open(dir.path()) else {
                                    return Err(TestCaseError::fail("open failed"));
                                };
                                prop_assert_eq!(
                                    store.persist_accepted_with_metadata(&ev, &meta),
                                    Ok(())
                                );
                                prop_assert_eq!(
                                    store.accepted_report_metadata(ev.id()),
                                    Some(meta.clone())
                                );
                                prop_assert_eq!(
                                    store.job_report_cursors(),
                                    BTreeMap::from([(j1, cursor_seq)])
                                );
                            }
                            let Ok(reopened) = FileEventLogStore::open(dir.path()) else {
                                return Err(TestCaseError::fail("reopen failed"));
                            };
                            prop_assert_eq!(reopened.accepted_report_metadata(ev.id()), Some(meta));
                            prop_assert_eq!(
                                reopened.job_report_cursors(),
                                BTreeMap::from([(j1, cursor_seq)])
                            );
                        }
                    }
                }
            }

            mod accepted_report_metadata {
                use super::*;

                proptest! {
                    #![proptest_config(ProptestConfig::with_cases(12))]

                    #[test]
                    fn returns_none_for_unrecorded_ids_and_exact_metadata_when_recorded(
                        raw_digest in any::<u128>(),
                    ) {
                        if let (Ok(dir), Ok(wf), Ok(ev_id), Ok(other_id)) = (
                            PropTempDir::new(),
                            sequence(vec![CapabilityId::const_new::<1>()]),
                            EventId::try_new(1, 1),
                            EventId::try_new(2, 99),
                        ) {
                            let mut state = ExecutionState::new();
                            let Ok(ev) = state.apply(Proposal::new(
                                ev_id,
                                Command::StartSession {
                                    session: SessionId::const_new::<1>(),
                                    workflow: wf,
                                    initial_context_id: ContextId::const_new::<1>(),
                                    entry_outcome: GuardTag::const_new::<1>(),
                                    run_salt: None,
                                },
                            )) else {
                                return Err(TestCaseError::fail("StartSession apply failed"));
                            };
                            let meta = AcceptedReportMetadata {
                                report_digest: Some(WorkerReportDigest::from_u128(raw_digest)),
                                expansion_identity: Some(ExpansionProposalIdentity::Inline),
                                succeeded_outcome: Some(GuardTag::const_new::<1>()),
                                job_report_cursor: None,
                            };
                            let Ok(mut store) = FileEventLogStore::open(dir.path()) else {
                                return Err(TestCaseError::fail("open failed"));
                            };
                            prop_assert_eq!(store.accepted_report_metadata(ev_id), None);
                            prop_assert_eq!(
                                store.persist_accepted_with_metadata(&ev, &meta),
                                Ok(())
                            );
                            drop(store);
                            let Ok(reopened) = FileEventLogStore::open(dir.path()) else {
                                return Err(TestCaseError::fail("reopen failed"));
                            };
                            prop_assert_eq!(reopened.accepted_report_metadata(ev_id), Some(meta));
                            prop_assert_eq!(reopened.accepted_report_metadata(other_id), None);
                        }
                    }
                }
            }

            mod persist_rejected_with_cursor {
                use super::*;

                proptest! {
                    #![proptest_config(ProptestConfig::with_cases(12))]

                    #[test]
                    fn persists_rejected_cursors_monotonically_across_reopen(
                        updates in prop::collection::vec((1u64..=8, 1u64..=32), 1..=8)
                    ) {
                        if let Ok(dir) = PropTempDir::new() {
                            let j1 = JobId::const_new::<1>();
                            let mut max_seq = None::<JobReportSeq>;
                            {
                                let Ok(mut store) = FileEventLogStore::open(dir.path()) else {
                                    return Err(TestCaseError::fail("open failed"));
                                };
                                for (ev_seq, cursor_raw) in updates {
                                    if let (Ok(id), Ok(seq)) = (
                                        EventId::try_new(2, ev_seq),
                                        JobReportSeq::try_new(cursor_raw),
                                    ) {
                                        prop_assert_eq!(
                                            store.persist_rejected_with_cursor(
                                                id,
                                                "refused",
                                                Some((j1, seq)),
                                            ),
                                            Ok(())
                                        );
                                        max_seq = Some(match max_seq {
                                            Some(prev) => prev.max(seq),
                                            None => seq,
                                        });
                                    }
                                }
                            }
                            let Ok(reopened) = FileEventLogStore::open(dir.path()) else {
                                return Err(TestCaseError::fail("reopen failed"));
                            };
                            if let Some(expected) = max_seq {
                                prop_assert_eq!(
                                    reopened.job_report_cursors().get(&j1).copied(),
                                    Some(expected)
                                );
                            }
                        }
                    }
                }
            }

            mod persist_job_report_cursor {
                use super::*;

                proptest! {
                    #![proptest_config(ProptestConfig::with_cases(12))]

                    #[test]
                    fn persists_standalone_cursors_monotonically_across_reopen(
                        updates in prop::collection::vec((1u64..=3, 1u64..=32), 1..=8)
                    ) {
                        if let Ok(dir) = PropTempDir::new() {
                            let mut expected: BTreeMap<JobId, JobReportSeq> = BTreeMap::new();
                            {
                                let Ok(mut store) = FileEventLogStore::open(dir.path()) else {
                                    return Err(TestCaseError::fail("open failed"));
                                };
                                for (job_raw, seq_raw) in updates {
                                    if let (Ok(job), Ok(seq)) =
                                        (JobId::try_new(job_raw), JobReportSeq::try_new(seq_raw))
                                    {
                                        prop_assert_eq!(
                                            store.persist_job_report_cursor(job, seq),
                                            Ok(())
                                        );
                                        let _ = expected
                                            .entry(job)
                                            .and_modify(|cur| *cur = (*cur).max(seq))
                                            .or_insert(seq);
                                    }
                                }
                            }
                            let Ok(reopened) = FileEventLogStore::open(dir.path()) else {
                                return Err(TestCaseError::fail("reopen failed"));
                            };
                            prop_assert_eq!(reopened.job_report_cursors(), expected);
                        }
                    }
                }
            }

            mod job_report_cursors {
                use super::*;

                proptest! {
                    #![proptest_config(ProptestConfig::with_cases(12))]

                    #[test]
                    fn matches_maximum_persisted_cursor_after_reopen(
                        pairs in prop::collection::vec((1u64..=3, 1u64..=32), 0..=8)
                    ) {
                        if let Ok(dir) = PropTempDir::new() {
                            let mut expected: BTreeMap<JobId, JobReportSeq> = BTreeMap::new();
                            {
                                let Ok(mut store) = FileEventLogStore::open(dir.path()) else {
                                    return Err(TestCaseError::fail("open failed"));
                                };
                                for (job_raw, seq_raw) in pairs {
                                    if let (Ok(job), Ok(seq)) =
                                        (JobId::try_new(job_raw), JobReportSeq::try_new(seq_raw))
                                    {
                                        prop_assert_eq!(
                                            store.persist_job_report_cursor(job, seq),
                                            Ok(())
                                        );
                                        let _ = expected
                                            .entry(job)
                                            .and_modify(|cur| *cur = (*cur).max(seq))
                                            .or_insert(seq);
                                    }
                                }
                            }
                            let Ok(reopened) = FileEventLogStore::open(dir.path()) else {
                                return Err(TestCaseError::fail("reopen failed"));
                            };
                            prop_assert_eq!(reopened.job_report_cursors(), expected);
                        }
                    }
                }
            }
        }

        #[test]
        fn prop_temp_dir_preserves_preexisting_marker_on_collision_and_early_error() {
            let sandbox = PropTempDir::new();
            assert!(sandbox.is_ok());
            if let Ok(sandbox) = sandbox {
                let base = sandbox.parent_path();
                let pid = std::process::id();
                let colliding = base.join(format!("symbiote-file-store-prop-{pid}-0"));
                let marker = colliding.join("owner");
                assert!(fs::create_dir(&colliding).is_ok());
                assert!(fs::write(&marker, b"previous owner").is_ok());

                assert!(PropTempDir::create_in(base, &AtomicU64::new(0), 1).is_err());
                assert_eq!(fs::read_to_string(&marker).ok().as_deref(), Some("previous owner"));

                let owned = PropTempDir::create_in(base, &AtomicU64::new(0), 4);
                assert!(owned.is_ok());
                if let Ok(dir) = owned {
                    let owned_parent = dir.parent_path().to_path_buf();
                    assert!(!dir.path().exists());
                    assert!(fs::write(dir.path(), b"blocker").is_ok());
                    assert!(FileEventLogStore::open(dir.path()).is_err());
                    drop(dir);
                    assert!(!owned_parent.exists());
                }
                assert_eq!(fs::read_to_string(&marker).ok().as_deref(), Some("previous owner"));
            }
        }

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(16))]

            #[test]
            fn persists_distinct_rejected_ids_and_reopens_with_exact_order(
                seqs in prop::collection::vec(1u64..=32, 0..=16)
            ) {
                let dir = PropTempDir::new();
                prop_assert!(dir.is_ok());
                if let Ok(dir) = dir {
                    let opened = FileEventLogStore::open(dir.path());
                    prop_assert!(opened.is_ok());
                    if let Ok(mut store) = opened {
                        let mut expected = Vec::new();
                        for seq in seqs {
                            if let Ok(id) = EventId::try_new(2, seq) {
                                prop_assert_eq!(store.persist_rejected(id, "refused"), Ok(()));
                                if !expected.contains(&id) {
                                    expected.push(id);
                                }
                            }
                        }
                        drop(store);

                        let reopened = FileEventLogStore::open(dir.path());
                        prop_assert!(reopened.is_ok());
                        if let Ok(after) = reopened {
                            let snap = after.load_snapshot();
                            prop_assert!(snap.is_ok());
                            if let Ok(snapshot) = snap {
                                prop_assert_eq!(snapshot.rejected, expected);
                                prop_assert!(snapshot.accepted.is_empty());
                            }
                        }
                    }
                }
            }
        }
        mod open {
            use std::io::Write as _;

            use super::*;

            proptest! {
                #![proptest_config(ProptestConfig::with_cases(12))]

                #[test]
                fn replays_truncates_torn_tail_and_rejects_lock_contention(
                    seqs in prop::collection::vec(1u64..=32, 0..=8),
                    torn_tail in any::<bool>(),
                ) {
                    let dir = PropTempDir::new();
                    prop_assert!(dir.is_ok());
                    if let Ok(dir) = dir {
                        let opened = FileEventLogStore::open(dir.path());
                        prop_assert!(opened.is_ok());
                        if let Ok(mut store) = opened {
                            let mut expected = Vec::new();
                            for seq in seqs {
                                let id = EventId::try_new(2, seq);
                                prop_assert!(id.is_ok());
                                if let Ok(id) = id {
                                    prop_assert_eq!(store.persist_rejected(id, "refused"), Ok(()));
                                    if !expected.contains(&id) {
                                        expected.push(id);
                                    }
                                }
                            }
                            prop_assert!(matches!(
                                FileEventLogStore::open(dir.path()),
                                Err(StoreError::Backend(ref msg)) if msg.contains("exclusive lock")
                            ));
                            drop(store);

                            let log_path = dir.path().join(EVENT_LOG_FILE_NAME);
                            let clean_bytes = fs::read(&log_path);
                            prop_assert!(clean_bytes.is_ok());
                            if let Ok(clean_bytes) = clean_bytes {
                                if torn_tail {
                                    let f = fs::OpenOptions::new().append(true).open(&log_path);
                                    prop_assert!(f.is_ok());
                                    if let Ok(mut f) = f {
                                        let wrote =
                                            f.write_all(b"{\"kind\":\"rejected\",\"torn").is_ok();
                                        prop_assert!(wrote);
                                    }
                                }

                                let reopened = FileEventLogStore::open(dir.path());
                                prop_assert!(reopened.is_ok());
                                if let Ok(after) = reopened {
                                    prop_assert_eq!(
                                        after.load_snapshot().map(|s| s.rejected),
                                        Ok(expected)
                                    );
                                    drop(after);
                                    prop_assert_eq!(fs::read(&log_path).ok(), Some(clean_bytes));
                                }
                            }
                        }
                    }
                }

                #[cfg(unix)]
                #[test]
                fn rejects_replaced_temp_publication_and_preserves_any_replacement_bytes(
                    payload in prop::collection::vec(any::<u8>(), 0..=64),
                ) {
                    let Ok(dir) = PropTempDir::new() else {
                        return Err(TestCaseError::fail("failed to create temp dir"));
                    };
                    prop_assert!(fs::create_dir_all(dir.path()).is_ok());
                    let target = dir.path().join(EVENT_LOG_FILE_NAME);
                    let replacement = payload.clone();
                    let mut captured_tmp: Option<PathBuf> = None;
                    let res = super::super::super::LockedFile::create_new_locked_with_hook(
                        &target,
                        "create event log",
                        |tmp_path| {
                            captured_tmp = Some(tmp_path.to_path_buf());
                            drop(fs::remove_file(tmp_path));
                            drop(fs::write(tmp_path, &replacement));
                        },
                    );
                    let is_mismatch = matches!(
                        res,
                        Err(StoreError::Backend(ref msg)) if msg.contains("unlinked or replaced")
                    );
                    prop_assert!(is_mismatch);
                    prop_assert!(!target.exists());
                    let Some(replaced_tmp) = captured_tmp else {
                        return Err(TestCaseError::fail("before_publish did not run"));
                    };
                    prop_assert_eq!(fs::read(&replaced_tmp).ok(), Some(payload));
                }

                #[test]
                fn outer_opener_propagates_cleanup_errors_without_reopening_leaked_file(
                    reason in "[a-z0-9_-]{3,24}",
                    race_competitor in any::<bool>(),
                ) {
                    let Ok(dir) = PropTempDir::new() else {
                        return Err(TestCaseError::fail("failed to create temp dir"));
                    };
                    prop_assert!(fs::create_dir_all(dir.path()).is_ok());
                    let target = dir.path().join(EVENT_LOG_FILE_NAME);
                    let target_for_publish = target.clone();
                    let err_label = reason.clone();
                    let res = super::super::super::LockedFile::open_or_create_locked_with_ops(
                        &target,
                        "open prop log",
                        || {},
                        move |_| {
                            if race_competitor {
                                drop(fs::write(&target_for_publish, b"raced"));
                            }
                        },
                        super::super::super::LockedFile::lock_ref,
                        super::super::super::hard_link_path,
                        move |_: &Path| Err(io::Error::other(err_label.clone())),
                    );
                    let has_cleanup_err = matches!(
                        res,
                        Err(StoreError::Backend(ref msg))
                            if msg.contains("remove temporary log file") && msg.contains(&reason)
                    );
                    prop_assert!(has_cleanup_err);
                }
            }
        }
    }

    mod file_context_log {
        use super::*;

        mod open {
            use std::io::Write as _;

            use super::*;

            proptest! {
                #![proptest_config(ProptestConfig::with_cases(12))]

                #[test]
                fn replays_truncates_torn_tail_and_rejects_lock_contention(
                    entries in prop::collection::vec(prop::collection::vec("[a-z]{1,6}", 1..=3), 0..=6),
                    torn_tail in any::<bool>(),
                ) {
                    let dir = PropTempDir::new();
                    prop_assert!(dir.is_ok());
                    if let Ok(dir) = dir {
                        let opened = FileContextLog::<String>::open(dir.path());
                        prop_assert!(opened.is_ok());
                        if let Ok((mut log, mut store)) = opened {
                            let mut expected_contexts = Vec::new();
                            for items in entries {
                                let ctx = Context::try_new(items);
                                prop_assert!(ctx.is_ok());
                                if let Ok(ctx) = ctx {
                                    let interned = store.intern_with_persist(ctx.clone(), |id, c| {
                                        log.persist_context(id, c)
                                    });
                                    let Ok(Ok(id)) = interned else {
                                        return Err(TestCaseError::fail(format!(
                                            "intern_with_persist failed: {interned:?}"
                                        )));
                                    };
                                    prop_assert_eq!(store.get(id), Some(&ctx));
                                    if !expected_contexts.contains(&ctx) {
                                        expected_contexts.push(ctx);
                                    }
                                }
                            }
                            let expected_entries = store.entries();
                            prop_assert_eq!(expected_entries.len(), expected_contexts.len());
                            prop_assert!(matches!(
                                FileContextLog::<String>::open(dir.path()),
                                Err(StoreError::Backend(ref msg)) if msg.contains("exclusive lock")
                            ));
                            drop(log);

                            let log_path = dir.path().join(CONTEXT_LOG_FILE_NAME);
                            let clean_bytes = fs::read(&log_path);
                            prop_assert!(clean_bytes.is_ok());
                            if let Ok(clean_bytes) = clean_bytes {
                                if torn_tail {
                                    let f = fs::OpenOptions::new().append(true).open(&log_path);
                                    prop_assert!(f.is_ok());
                                    if let Ok(mut f) = f {
                                        let wrote =
                                            f.write_all(b"{\"kind\":\"entry\",\"torn").is_ok();
                                        prop_assert!(wrote);
                                    }
                                }

                                let reopened = FileContextLog::<String>::open(dir.path());
                                prop_assert!(reopened.is_ok());
                                if let Ok((after_log, after_store)) = reopened {
                                    prop_assert_eq!(after_store.entries(), expected_entries);
                                    drop(after_log);
                                    prop_assert_eq!(fs::read(&log_path).ok(), Some(clean_bytes));
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    mod save_context_store {
        use super::*;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(12))]

            #[test]
            fn rejects_oversized_snapshot_without_creating_parent_dir_and_saves_valid(
                items in prop::collection::vec("[a-z]{4,12}", 1..=4),
            ) {
                let dir = PropTempDir::new();
                prop_assert!(dir.is_ok());
                if let Ok(dir) = dir {
                    let ctx = Context::try_new(items);
                    prop_assert!(ctx.is_ok());
                    if let Ok(ctx) = ctx {
                        let mut store = ContextStore::<String>::new();
                        prop_assert!(store.intern(ctx).is_ok());

                        let missing_parent = dir.path().join("oversized-parent");
                        let oversized_path = missing_parent.join(CONTEXTS_FILE_NAME);
                        let is_too_large = matches!(
                            super::super::save_context_store_with_limit(
                                &oversized_path,
                                &store,
                                8,
                            ),
                            Err(StoreError::RecordTooLarge { limit: 8, .. })
                        );
                        prop_assert!(is_too_large);
                        prop_assert!(!missing_parent.exists());

                        let valid_path = dir.path().join("valid-parent").join(CONTEXTS_FILE_NAME);
                        prop_assert_eq!(save_context_store(&valid_path, &store), Ok(()));
                        prop_assert_eq!(load_context_store::<String>(&valid_path), Ok(store));
                    }
                }
            }
        }
    }

    mod context_store_persistence {
        use super::*;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(16))]

            #[test]
            fn save_then_load_round_trips_exact_entries_and_next_id(
                pairs in prop::collection::btree_map(
                    1_u64..=128,
                    prop::collection::vec("[a-z]{1,6}", 0..=4),
                    0..=8,
                ),
            ) {
                let dir = PropTempDir::new();
                prop_assert!(dir.is_ok());
                if let Ok(dir) = dir {
                    let path = dir.path().join(CONTEXTS_FILE_NAME);
                    let mut entries: Vec<(ContextId, Context<String>)> = Vec::new();
                    for (raw_id, items) in pairs {
                        if let (Ok(id), Ok(ctx)) = (ContextId::try_new(raw_id), Context::try_new(items))
                            && !entries.iter().any(|(_, existing)| existing == &ctx)
                        {
                            entries.push((id, ctx));
                        }
                    }
                    let original = ContextStore::from_entries(entries.clone());
                    prop_assert!(original.is_ok());
                    if let Ok(store) = original {
                        prop_assert_eq!(save_context_store(&path, &store), Ok(()));
                        let loaded = load_context_store::<String>(&path);
                        prop_assert!(loaded.is_ok());
                        if let Ok(mut restored) = loaded {
                            prop_assert_eq!(restored.entries(), entries.clone());
                            let max_id =
                                entries.iter().map(|(id, _)| id.into_inner()).max().unwrap_or(0);
                            if let Ok(fresh) = Context::try_new(vec!["fresh-item".to_owned()]) {
                                prop_assert_eq!(
                                    restored.intern(fresh).map(ContextId::into_inner),
                                    Ok(max_id + 1)
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    mod session_persistence {
        use super::*;

        mod open_session_logs {
            use std::io::Write as _;

            use super::*;

            proptest! {
                #![proptest_config(ProptestConfig::with_cases(12))]

                #[test]
                fn round_trips_paired_logs_truncates_torn_tails_and_respects_locks(
                    seqs in prop::collection::vec(1u64..=32, 0..=6),
                    ctx_items in prop::collection::vec("[a-z]{1,6}", 1..=4),
                    torn_event in any::<bool>(),
                    torn_context in any::<bool>(),
                    lock_context in any::<bool>(),
                ) {
                    let Ok(dir) = PropTempDir::new() else {
                        return Err(TestCaseError::fail("failed to create temp dir"));
                    };
                    let Ok(bundle) = SessionPersistence::open(dir.path()) else {
                        return Err(TestCaseError::fail("failed to open SessionPersistence"));
                    };
                    let Ok((mut ev_store, mut ctx_log, mut ctxs)) =
                        bundle.open_session_logs::<String>()
                    else {
                        return Err(TestCaseError::fail("initial open_session_logs failed"));
                    };

                    let mut expected_rejected = Vec::new();
                    for seq in seqs {
                        let Ok(id) = EventId::try_new(2, seq) else {
                            return Err(TestCaseError::fail("invalid EventId"));
                        };
                        prop_assert_eq!(ev_store.persist_rejected(id, "refused"), Ok(()));
                        if !expected_rejected.contains(&id) {
                            expected_rejected.push(id);
                        }
                    }
                    let Ok(ctx) = Context::try_new(ctx_items) else {
                        return Err(TestCaseError::fail("invalid Context"));
                    };
                    let interned = ctxs
                        .intern_with_persist(ctx.clone(), |id, c| ctx_log.persist_context(id, c));
                    let Ok(Ok(ctx_id)) = interned else {
                        return Err(TestCaseError::fail(format!(
                            "intern_with_persist failed: {interned:?}"
                        )));
                    };
                    prop_assert_eq!(ctxs.get(ctx_id), Some(&ctx));
                    prop_assert_eq!(ctxs.len(), 1);
                    drop((ev_store, ctx_log));

                    let Ok(ev_clean_bytes) = fs::read(bundle.event_log_path()) else {
                        return Err(TestCaseError::fail("failed to read clean event log"));
                    };
                    let Ok(ctx_clean_bytes) = fs::read(bundle.context_log_path()) else {
                        return Err(TestCaseError::fail("failed to read clean context log"));
                    };

                    if torn_event {
                        let Ok(mut f) =
                            fs::OpenOptions::new().append(true).open(bundle.event_log_path())
                        else {
                            return Err(TestCaseError::fail("failed to append torn event tail"));
                        };
                        let wrote = f.write_all(b"{\"kind\":\"rejected\",\"torn").is_ok();
                        prop_assert!(wrote);
                    }
                    if torn_context {
                        let Ok(mut f) =
                            fs::OpenOptions::new().append(true).open(bundle.context_log_path())
                        else {
                            return Err(TestCaseError::fail("failed to append torn context tail"));
                        };
                        let wrote = f.write_all(b"{\"kind\":\"entry\",\"torn").is_ok();
                        prop_assert!(wrote);
                    }
                    let Ok(ev_before) = fs::read(bundle.event_log_path()) else {
                        return Err(TestCaseError::fail("failed to read pre-lock event log"));
                    };
                    let Ok(ctx_before) = fs::read(bundle.context_log_path()) else {
                        return Err(TestCaseError::fail("failed to read pre-lock context log"));
                    };

                    let lock_path = if lock_context {
                        bundle.context_log_path()
                    } else {
                        bundle.event_log_path()
                    };
                    let Ok(holder) =
                        fs::OpenOptions::new().read(true).append(true).open(&lock_path)
                    else {
                        return Err(TestCaseError::fail("failed to open lock holder"));
                    };
                    prop_assert!(holder.try_lock().is_ok());
                    prop_assert!(matches!(
                        bundle.open_session_logs::<String>(),
                        Err(StoreError::Backend(ref msg)) if msg.contains("exclusive lock")
                    ));
                    drop(holder.unlock());
                    drop(holder);
                    prop_assert_eq!(fs::read(bundle.event_log_path()).ok(), Some(ev_before));
                    prop_assert_eq!(fs::read(bundle.context_log_path()).ok(), Some(ctx_before));

                    let Ok((ev_after, ctx_log_after, ctx_after)) =
                        bundle.open_session_logs::<String>()
                    else {
                        return Err(TestCaseError::fail("reopen open_session_logs failed"));
                    };
                    prop_assert_eq!(
                        ev_after.load_snapshot().map(|s| s.rejected),
                        Ok(expected_rejected)
                    );
                    prop_assert_eq!(ctx_after.len(), 1);
                    prop_assert_eq!(ctx_after.get(ctx_id), Some(&ctx));
                    drop((ev_after, ctx_log_after));

                    let Ok(ev_after_bytes) = fs::read(bundle.event_log_path()) else {
                        return Err(TestCaseError::fail("failed to read truncated event log"));
                    };
                    let Ok(ctx_after_bytes) = fs::read(bundle.context_log_path()) else {
                        return Err(TestCaseError::fail("failed to read truncated context log"));
                    };
                    prop_assert_eq!(ev_after_bytes, ev_clean_bytes);
                    prop_assert_eq!(ctx_after_bytes, ctx_clean_bytes);
                }
            }
        }

        mod open_session_logs_with_guard {
            use std::io::Write as _;

            use super::*;

            proptest! {
                #![proptest_config(ProptestConfig::with_cases(12))]

                #[test]
                fn refused_guard_preserves_files_and_accepted_guard_sees_exact_snapshot(
                    seqs in prop::collection::vec(1u64..=32, 0..=6),
                    ctx_items in prop::collection::vec("[a-z]{1,6}", 1..=4),
                    accept_guard in any::<bool>(),
                    torn_tail in any::<bool>(),
                ) {
                    let Ok(dir) = PropTempDir::new() else {
                        return Err(TestCaseError::fail("failed to create temp dir"));
                    };
                    let Ok(bundle) = SessionPersistence::open(dir.path()) else {
                        return Err(TestCaseError::fail("failed to open SessionPersistence"));
                    };

                    // Refusing guard on fresh dir creates zero log files.
                    let fresh_refused = bundle
                        .open_session_logs_with_guard::<String, StoreError, _>(|snap, ctx| {
                            if snap.is_empty() && ctx.is_empty() {
                                Err(StoreError::Backend("refuse fresh".to_owned()))
                            } else {
                                Ok(())
                            }
                        });
                    prop_assert!(fresh_refused.is_err());
                    prop_assert!(!bundle.event_log_path().exists());
                    prop_assert!(!bundle.context_log_path().exists());

                    let mut expected_rejected = Vec::new();
                    let Ok((mut ev_store, mut ctx_log, mut ctxs)) = bundle
                        .open_session_logs_with_guard::<String, StoreError, _>(|_, _| Ok(()))
                    else {
                        return Err(TestCaseError::fail("initial guarded open failed"));
                    };
                    for seq in seqs {
                        let Ok(id) = EventId::try_new(2, seq) else {
                            return Err(TestCaseError::fail("invalid EventId"));
                        };
                        prop_assert_eq!(ev_store.persist_rejected(id, "refused"), Ok(()));
                        if !expected_rejected.contains(&id) {
                            expected_rejected.push(id);
                        }
                    }
                    let Ok(ctx) = Context::try_new(ctx_items) else {
                        return Err(TestCaseError::fail("invalid Context"));
                    };
                    let interned = ctxs
                        .intern_with_persist(ctx.clone(), |id, c| ctx_log.persist_context(id, c));
                    let Ok(Ok(ctx_id)) = interned else {
                        return Err(TestCaseError::fail(format!(
                            "intern_with_persist failed: {interned:?}"
                        )));
                    };
                    prop_assert_eq!(ctxs.get(ctx_id), Some(&ctx));
                    prop_assert_eq!(ctxs.len(), 1);
                    drop((ev_store, ctx_log));

                    let Ok(ev_clean_bytes) = fs::read(bundle.event_log_path()) else {
                        return Err(TestCaseError::fail("failed to read clean event log"));
                    };

                    if torn_tail {
                        let Ok(mut f) =
                            fs::OpenOptions::new().append(true).open(bundle.event_log_path())
                        else {
                            return Err(TestCaseError::fail("failed to append torn tail"));
                        };
                        let wrote = f.write_all(b"{\"kind\":\"rejected\",\"torn").is_ok();
                        prop_assert!(wrote);
                    }
                    let Ok(ev_before) = fs::read(bundle.event_log_path()) else {
                        return Err(TestCaseError::fail("failed to read pre-guard event log"));
                    };

                    let mut observed_rejected = None;
                    let mut observed_ctx_len = None;
                    let mut observed_ctx = None;
                    let res = bundle.open_session_logs_with_guard::<String, StoreError, _>(
                        |snap, stored_ctx| {
                            observed_rejected = Some(snap.rejected.clone());
                            observed_ctx_len = Some(stored_ctx.len());
                            observed_ctx = stored_ctx.get(ctx_id).cloned();
                            if accept_guard {
                                Ok(())
                            } else {
                                Err(StoreError::Backend("guard denied".to_owned()))
                            }
                        },
                    );
                    prop_assert_eq!(observed_rejected, Some(expected_rejected));
                    prop_assert_eq!(observed_ctx_len, Some(1));
                    prop_assert_eq!(observed_ctx, Some(ctx));
                    if accept_guard {
                        prop_assert!(res.is_ok());
                        drop(res);
                        let Ok(ev_after) = fs::read(bundle.event_log_path()) else {
                            return Err(TestCaseError::fail("failed to read post-guard event log"));
                        };
                        prop_assert_eq!(ev_after.as_slice(), ev_clean_bytes.as_slice());
                        if torn_tail {
                            prop_assert!(ev_after.len() < ev_before.len());
                        }
                    } else {
                        prop_assert!(res.is_err());
                        let Ok(ev_after) = fs::read(bundle.event_log_path()) else {
                            return Err(TestCaseError::fail("failed to read refused event log"));
                        };
                        prop_assert_eq!(ev_after, ev_before);
                    }
                }
            }
        }

        mod open_session_logs_with_commit {
            use super::*;

            proptest! {
                #![proptest_config(ProptestConfig::with_cases(12))]

                #[test]
                fn rolls_back_only_newly_created_logs_when_commit_fails_and_shares_canonical_dir(
                    seqs in prop::collection::vec(1u64..=32, 0..=4),
                    preseed in any::<bool>(),
                    commit_ok in any::<bool>(),
                ) {
                    let Ok(dir) = PropTempDir::new() else {
                        return Err(TestCaseError::fail("failed to create temp dir"));
                    };
                    let Ok(bundle) = SessionPersistence::open(dir.path()) else {
                        return Err(TestCaseError::fail("failed to open SessionPersistence"));
                    };

                    let mut expected_rejected = Vec::new();
                    let mut preseeded_ev_bytes = None;
                    if preseed {
                        let Ok((mut ev_store, ctx_log, _)) = bundle.open_session_logs::<String>()
                        else {
                            return Err(TestCaseError::fail("preseed open_session_logs failed"));
                        };
                        for seq in seqs {
                            let Ok(id) = EventId::try_new(2, seq) else {
                                return Err(TestCaseError::fail("invalid EventId"));
                            };
                            prop_assert_eq!(ev_store.persist_rejected(id, "refused"), Ok(()));
                            if !expected_rejected.contains(&id) {
                                expected_rejected.push(id);
                            }
                        }
                        drop((ev_store, ctx_log));
                        let Ok(bytes) = fs::read(bundle.event_log_path()) else {
                            return Err(TestCaseError::fail("failed to read preseeded event log"));
                        };
                        preseeded_ev_bytes = Some(bytes);
                    }

                    let mut guard_dir = None;
                    let mut commit_dir = None;
                    let mut observed_rejected = None;
                    let res = bundle.open_session_logs_with_commit::<String, StoreError, _, _, _, ()>(
                        |canonical_dir, snap, _| {
                            guard_dir = Some(canonical_dir.to_path_buf());
                            observed_rejected = Some(snap.rejected.clone());
                            Ok(())
                        },
                        |canonical_dir, verify_logs| {
                            commit_dir = Some(canonical_dir.to_path_buf());
                            verify_logs()?;
                            if commit_ok {
                                fs::write(canonical_dir.join("commit.marker"), b"ok")
                                    .map_err(|err| StoreError::Backend(err.to_string()))
                            } else {
                                Err(StoreError::Backend("simulated commit failure".to_owned()))
                            }
                        },
                        |()| Ok(()),
                    );
                    prop_assert_eq!(observed_rejected, Some(expected_rejected));
                    prop_assert_eq!(guard_dir.as_ref(), commit_dir.as_ref());
                    prop_assert!(guard_dir.is_some());

                    if commit_ok {
                        let Ok((ev_store, ctx_log, _)) = res else {
                            return Err(TestCaseError::fail("expected commit Ok"));
                        };
                        prop_assert_eq!(Some(ev_store.dir().to_path_buf()), commit_dir.clone());
                        prop_assert_eq!(Some(ctx_log.dir().to_path_buf()), commit_dir);
                        prop_assert!(bundle.dir().join("commit.marker").is_file());
                        drop((ev_store, ctx_log));
                    } else {
                        prop_assert!(res.is_err());
                        if let Some(expected_bytes) = preseeded_ev_bytes {
                            let Ok(actual_bytes) = fs::read(bundle.event_log_path()) else {
                                return Err(TestCaseError::fail(
                                    "preseeded event log disappeared on commit failure",
                                ));
                            };
                            prop_assert_eq!(actual_bytes, expected_bytes);
                        } else {
                            prop_assert!(!bundle.event_log_path().exists());
                            prop_assert!(!bundle.context_log_path().exists());
                        }
                    }
                }

                #[test]
                fn syncs_directory_after_rollback_iff_newly_created_logs_were_unlinked(
                    preseed in any::<bool>(),
                    fail_rollback_sync in any::<bool>(),
                ) {
                    let Ok(dir) = PropTempDir::new() else {
                        return Err(TestCaseError::fail("failed to create temp dir"));
                    };
                    let Ok(bundle) = SessionPersistence::open(dir.path()) else {
                        return Err(TestCaseError::fail("failed to open SessionPersistence"));
                    };
                    if preseed {
                        let Ok(opened) = bundle.open_session_logs::<String>() else {
                            return Err(TestCaseError::fail("preseed open failed"));
                        };
                        drop(opened);
                    }
                    let mut sync_calls = 0usize;
                    let res = bundle
                        .open_session_logs_with_commit_ops::<String, StoreError, _, _, _, (), _, _, _, _>(
                            |_, _, _| Ok(()),
                            |_, _| Err(StoreError::Backend("prop commit fail".to_owned())),
                            |()| Ok(()),
                            super::super::super::PairMaterializeOps {
                                sync_dir: |anchor: &super::super::super::DirAnchor, d: &Path| {
                                    sync_calls += 1;
                                    if sync_calls == 2 && fail_rollback_sync {
                                        Err(StoreError::Backend("prop rollback sync fail".to_owned()))
                                    } else {
                                        anchor.sync_all(d)
                                    }
                                },
                                truncate: super::super::super::truncate_and_sync_file,
                                remove: super::super::super::remove_path,
                            },
                            super::super::super::remove_path,
                        );
                    let expected_syncs = if preseed { 1 } else { 2 };
                    prop_assert_eq!(sync_calls, expected_syncs);
                    if !preseed && fail_rollback_sync {
                        let surfaced = matches!(
                            res,
                            Err(StoreError::Backend(ref msg))
                                if msg.contains("prop commit fail")
                                    && msg.contains("prop rollback sync fail")
                        );
                        prop_assert!(surfaced);
                    } else {
                        let primary_only = matches!(
                            res,
                            Err(StoreError::Backend(ref msg)) if msg == "prop commit fail"
                        );
                        prop_assert!(primary_only);
                    }
                }

                #[cfg(unix)]
                #[test]
                fn preserves_replacement_session_logs_across_directory_replacement(
                    ev_payload in prop::collection::vec(any::<u8>(), 0..=48),
                    ctx_payload in prop::collection::vec(any::<u8>(), 0..=48),
                    commit_ok in any::<bool>(),
                ) {
                    let Ok(root) = PropTempDir::new() else {
                        return Err(TestCaseError::fail("failed to create temp dir"));
                    };
                    let state = root.parent_path().join("state");
                    let old = root.parent_path().join("old");
                    let other = root.parent_path().join("other");
                    prop_assert!(fs::create_dir_all(&state).is_ok());
                    prop_assert!(fs::create_dir_all(&other).is_ok());
                    prop_assert!(fs::write(other.join(EVENT_LOG_FILE_NAME), &ev_payload).is_ok());
                    prop_assert!(fs::write(other.join(CONTEXT_LOG_FILE_NAME), &ctx_payload).is_ok());

                    let Ok(bundle) = SessionPersistence::open(&state) else {
                        return Err(TestCaseError::fail("failed to open SessionPersistence"));
                    };
                    let res = bundle.open_session_logs_with_commit::<String, StoreError, _, _, _, ()>(
                        |_, _, _| Ok(()),
                        |canonical_dir, _| {
                            fs::rename(canonical_dir, &old)
                                .and_then(|()| fs::rename(&other, canonical_dir))
                                .map_err(|err| StoreError::Backend(err.to_string()))?;
                            if commit_ok {
                                Ok(())
                            } else {
                                Err(StoreError::Backend("commit failed".to_owned()))
                            }
                        },
                        |()| Ok(()),
                    );
                    let failed_closed = matches!(
                        res,
                        Err(StoreError::Backend(ref msg)) if msg.contains("removed or replaced")
                    );
                    prop_assert!(failed_closed);
                    prop_assert_eq!(fs::read(state.join(EVENT_LOG_FILE_NAME)).ok(), Some(ev_payload));
                    prop_assert_eq!(
                        fs::read(state.join(CONTEXT_LOG_FILE_NAME)).ok(),
                        Some(ctx_payload)
                    );
                }
            }
        }
    }
}
