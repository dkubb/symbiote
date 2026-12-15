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

use crate::domain::{
    FormatVersion, JobReportSeq, LogTailHealth, PersistedArtifactKind, WorkerReportDigest,
};
use crate::event_store::{
    AcceptedReportMetadata, ContextStoreSink, EventLogSnapshot, EventLogStore,
    ExpansionProposalIdentity, MAX_REJECTED_EVENTS, MAX_REJECTED_REASON_TOTAL_BYTES, StoreError,
    advance_cursor, bound_rejected_reason, check_rejected_bounds,
};
use crate::format_version::{FormatVersionProbeError, probe_json_format_version};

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

fn probe_store_format_version(
    bytes: &[u8],
    artifact: PersistedArtifactKind,
    context_label: &str,
) -> Result<FormatVersion, StoreError> {
    probe_json_format_version(bytes, artifact).map_err(|err| match err {
        FormatVersionProbeError::Unsupported(unsupported) => {
            StoreError::UnsupportedFormatVersion(unsupported)
        }
        FormatVersionProbeError::InvalidField(msg)
        | FormatVersionProbeError::MalformedJson(msg) => {
            StoreError::Backend(format!("corrupt {context_label}: {msg}"))
        }
    })
}

#[derive(serde::Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum EventLogLineRef<'a> {
    Accepted {
        format_version: FormatVersion,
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
        format_version: FormatVersion,
        id: EventId,
        reason: &'a str,
        #[serde(skip_serializing_if = "Option::is_none")]
        job_report_cursor: Option<(JobId, JobReportSeq)>,
    },
    ReportCursor {
        format_version: FormatVersion,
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
        #[serde(default = "FormatVersion::legacy_v0")]
        format_version: FormatVersion,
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
        #[serde(default = "FormatVersion::legacy_v0")]
        format_version: FormatVersion,
        id: EventId,
        reason: String,
        #[serde(default)]
        job_report_cursor: Option<(JobId, JobReportSeq)>,
    },
    ReportCursor {
        #[serde(default = "FormatVersion::legacy_v0")]
        format_version: FormatVersion,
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
                            format_version: FormatVersion::CURRENT,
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
            &EventLogLineRef::ReportCursor {
                format_version: FormatVersion::CURRENT,
                job,
                next_expected,
            },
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
        let _format_version = probe_store_format_version(
            &line,
            PersistedArtifactKind::EventLog,
            &format!("event log `{}` line {line_num}", path.display()),
        )?;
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
            format_version,
            event,
            report_digest,
            expansion_identity,
            succeeded_outcome,
            job_report_cursor,
        } => {
            let _ = format_version;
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
        EventLogLine::Rejected { format_version, id, reason, job_report_cursor } => {
            let _ = format_version;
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
        EventLogLine::ReportCursor { format_version, job, next_expected } => {
            let _ = format_version;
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
        &EventLogLineRef::Rejected {
            format_version: FormatVersion::CURRENT,
            id,
            reason,
            job_report_cursor,
        },
        max_line_bytes,
    ) {
        Ok(line) => Ok((reason.to_owned(), line)),
        Err(StoreError::RecordTooLarge { .. }) if !reason.is_empty() => {
            let empty_line = encode_jsonl_line(
                &EventLogLineRef::Rejected {
                    format_version: FormatVersion::CURRENT,
                    id,
                    reason: "",
                    job_report_cursor,
                },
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
                    &EventLogLineRef::Rejected {
                        format_version: FormatVersion::CURRENT,
                        id,
                        reason: &reason[..cut],
                        job_report_cursor,
                    },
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
    #[serde(default = "FormatVersion::legacy_v0")]
    format_version: FormatVersion,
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
        format_version: FormatVersion::CURRENT,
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

    let _format_version = probe_store_format_version(
        &bytes,
        PersistedArtifactKind::ContextSnapshot,
        &format!("context store `{}`", path.display()),
    )?;
    let snapshot: ContextStoreSnapshotWire<Item> =
        serde_json::from_slice(&bytes).map_err(|err| {
            StoreError::Backend(format!("corrupt context store `{}`: {err}", path.display()))
        })?;
    let _ = snapshot.format_version;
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
    Entry { format_version: FormatVersion, id: ContextId, context: &'a Context<Item> },
    Watermark { format_version: FormatVersion, next_id: Option<ContextId> },
}

enum ContextLogLine<Item> {
    Entry { format_version: FormatVersion, id: ContextId, context: Context<Item> },
    Watermark { format_version: FormatVersion, next_id: Option<ContextId> },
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
                let mut format_version: Option<FormatVersion> = None;
                let mut kind: Option<ContextLogKind> = None;
                let mut id: Option<ContextId> = None;
                let mut context: Option<Context<Item>> = None;
                let mut next_id: Option<Option<ContextId>> = None;

                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "format_version" => {
                            if format_version.is_some() {
                                return Err(serde::de::Error::duplicate_field("format_version"));
                            }
                            format_version = Some(map.next_value()?);
                        }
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
                                &["format_version", "kind", "id", "context", "next_id"],
                            ));
                        }
                    }
                }

                let format_version = format_version.unwrap_or(FormatVersion::LEGACY_V0);
                match kind.ok_or_else(|| serde::de::Error::missing_field("kind"))? {
                    ContextLogKind::Entry => {
                        if next_id.is_some() {
                            return Err(serde::de::Error::unknown_field(
                                "next_id",
                                &["format_version", "kind", "id", "context"],
                            ));
                        }
                        let id = id.ok_or_else(|| serde::de::Error::missing_field("id"))?;
                        let context =
                            context.ok_or_else(|| serde::de::Error::missing_field("context"))?;
                        Ok(ContextLogLine::Entry { format_version, id, context })
                    }
                    ContextLogKind::Watermark => {
                        if id.is_some() {
                            return Err(serde::de::Error::unknown_field(
                                "id",
                                &["format_version", "kind", "next_id"],
                            ));
                        }
                        if context.is_some() {
                            return Err(serde::de::Error::unknown_field(
                                "context",
                                &["format_version", "kind", "next_id"],
                            ));
                        }
                        let next_id =
                            next_id.ok_or_else(|| serde::de::Error::missing_field("next_id"))?;
                        Ok(ContextLogLine::Watermark { format_version, next_id })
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
            &ContextLogLineRef::<()>::Watermark { format_version: FormatVersion::CURRENT, next_id },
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
        let line = encode_jsonl_line(
            &ContextLogLineRef::Entry { format_version: FormatVersion::CURRENT, id, context },
            self.max_line_bytes,
        )?;
        let raw_body = &line[..line.len().saturating_sub(1)];
        match serde_json::from_slice::<ContextLogLine<Item>>(raw_body) {
            Ok(ContextLogLine::Entry {
                format_version: decoded_version,
                id: decoded_id,
                context: decoded_ctx,
            }) if (decoded_version, decoded_id, &decoded_ctx)
                == (FormatVersion::CURRENT, id, context) => {}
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
        let _format_version = probe_store_format_version(
            &line,
            PersistedArtifactKind::ContextLog,
            &format!("context log `{}` line {line_num}", path.display()),
        )?;
        let parsed: ContextLogLine<Item> = serde_json::from_slice(&line).map_err(|err| {
            StoreError::Backend(format!(
                "corrupt context log `{}` line {line_num}: {err}",
                path.display()
            ))
        })?;
        match parsed {
            ContextLogLine::Entry { format_version, id, context } => {
                let _ = format_version;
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
            ContextLogLine::Watermark { format_version, next_id } => {
                let _ = format_version;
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
#[path = "../tests/unit/file_store.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/file_store.rs"]
mod proptests;
