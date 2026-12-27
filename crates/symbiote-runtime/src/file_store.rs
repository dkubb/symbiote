//! Durable on-disk persistence implementations for `Session` crash recovery.

mod append_log;
mod artifact;
mod locked;
mod locking;
mod platform;
mod snapshot;
mod wire;

use core::hash::{BuildHasher as _, Hash};
use std::collections::hash_map::RandomState;
use std::collections::{BTreeMap, HashMap};
use std::fs::File;
use std::io::{self, BufReader};
use std::path::{Path, PathBuf};

use symbiote_context::{
    Context, ContextError, ContextId, ContextItemBytes, ContextStore, MAX_CONTEXT_STORE_ENTRIES,
    MAX_CONTEXT_TOTAL_BYTES,
};
use symbiote_event_log::{Accepted, EventCapacity, EventId};
use symbiote_kernel::{Fact, JobId};

use crate::domain::{
    FormatVersion, InvalidRecordReason, JobReportCursor, LogDigestStatus, LogIntegrity,
    LogTailHealth, PersistedArtifactKind, StoreCapacityResource, StoreIoErrorKind, StoreIoOp,
    StoreKind, StorePathError, StoreRollbackPhase,
};
use crate::event_ledger::{AdmitMode, EventLedger, RejectedEntry};
use crate::event_store::{
    AcceptedReportMetadata, ContextStoreSink, EventLogSnapshot, EventLogStore,
    MAX_REJECTED_REASON_TOTAL_BYTES, MAX_REPORT_CURSOR_RECORDS, StoreContextIntegrityError,
    StoreError, bound_rejected_reason, validate_accepted_report_metadata, validate_rejected_cursor,
};
use crate::report_cursors::ReportCursors;
use crate::sync_probe::{Synced, truncate_and_sync_file};
use crate::temp_id::{OsTempIdPort, TempIdPort};

pub use self::artifact::{ARTIFACTS_DIR_NAME, FileArtifactStore};
pub use self::snapshot::{load_context_store, save_context_store, save_context_store_with_temp_id};

use self::append_log::AppendLog;
#[cfg(all(test, unix))]
use self::locking::{
    CreateLockedError, canonicalize_and_anchor_dir_with, remove_owned_locked_file_for_check,
    remove_temp_after_link_with_checks, rollback_published_log_error, rollback_single_event_error,
    verify_temp_locked_file_with_recovery,
};
use self::locking::{
    LockedFile, MaterializedLogPair, PairMaterializeOps, PairMaterializeSpec,
    canonicalize_and_anchor_dir, ensure_existing_session_dir, ensure_session_dir, io_store_error,
    remove_path,
};
#[cfg(test)]
use self::locking::{ensure_dir_durable_with, hard_link_path, remove_file_ignoring_not_found_with};
#[cfg(test)]
use self::platform::sync_dir;
use self::platform::{
    DirAnchor, OpenReadOnlyRegularError, ensure_locked_file_still_at_path,
    open_readonly_regular_file,
};
#[cfg(all(test, unix))]
use self::platform::{
    PathIdentityCheck, dir_identity_check, ensure_dir_identity_matches,
    ensure_locked_file_still_at_path_for_check, finalize_published_locked_file_with,
    locked_file_identity_check,
};
#[cfg(test)]
use self::snapshot::{
    ContextStoreSnapshotWire, encode_context_snapshot, load_context_store_with_limit,
    resolve_context_target, save_context_store_with_limit, write_sync_and_rename,
    write_sync_and_rename_with_remove, write_temp_and_rename,
};
use self::wire::{
    ContextLogLine, ContextLogLineRef, EventLogLineRef, EventLogReplayLimits, LineChainTip,
    ReplayedContextLog, ReplayedLog, SealedJsonlLine, TrailingLinePolicy, WorkerReportDigestWire,
    encode_jsonl_line_chained, encode_rejected_line_bounded, parse_context_log_reader_with_policy,
    parse_event_log_reader_with_policy, verify_and_decode_jsonl_line,
};
#[cfg(test)]
use self::wire::{
    EventLogLine, encode_jsonl_line, parse_context_log_reader, parse_event_log_reader,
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

/// Worst-case JSON wrapper, `line_digest`, and item delimiter overhead for one `contexts.jsonl` entry line.
const MAX_CONTEXT_LOG_OVERHEAD_BYTES: usize = 256 + symbiote_context::MAX_CONTEXT_ITEMS * 3;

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

/// Maximum permitted stored [`Context`] entry count in `contexts.jsonl`
/// (`65_537`), derived directly from [`EventCapacity::MAX`] (`1` initial
/// context plus at most one newly derived context per admitted event).
pub const MAX_CONTEXT_LOG_ENTRIES: usize = EventCapacity::MAX.as_usize() + 1;

const _: () = assert!(MAX_CONTEXT_LOG_ENTRIES == MAX_CONTEXT_STORE_ENTRIES);

/// Maximum permitted total JSONL record count (entries plus watermarks) in `contexts.jsonl`.
pub const MAX_CONTEXT_LOG_LINES: usize = MAX_CONTEXT_LOG_ENTRIES * 2;

/// Maximum permitted serialized file size (in bytes) for `contexts.json`.
pub const MAX_CONTEXTS_FILE_BYTES: usize = 64 * 1024 * 1024;

/// Maximum permitted JSON container nesting depth for persisted records (safely below `serde_json`'s 128 limit).
pub const MAX_JSON_NESTING_DEPTH: usize = 100;

fn verify_standalone_log_identity(
    dir_anchor: &DirAnchor,
    canonical_dir: &Path,
    file: &File,
    lock_path: &Path,
) -> Result<(), StoreError> {
    dir_anchor.ensure_matches(canonical_dir)?;
    ensure_locked_file_still_at_path(file, lock_path)
}

fn truncate_torn_log_tail(file: &mut File, committed_len: u64) -> Result<(), StoreError> {
    truncate_and_sync_file(file, committed_len)
        .map(|Synced { .. }| ())
        .map_err(|err| io_store_error(StoreIoOp::TruncateFile, &err))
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
    log: AppendLog,
    max_line_bytes: usize,
    events: EventLedger,
    accepted_metadata: BTreeMap<EventId, AcceptedReportMetadata>,
    report_cursors: ReportCursors,
    digest_status: LogDigestStatus,
}

impl FileEventLogStore {
    /// Open or initialize a durable [`FileEventLogStore`] inside `dir`.
    ///
    /// Creates `dir` when absent, opens `event_log.jsonl` in read/append mode,
    /// acquires an exclusive non-blocking OS file lock, replays/validates all
    /// complete newline-terminated lines, and truncates and syncs any
    /// incomplete trailing line without `\n` (failing closed on lock
    /// contention, malformed complete JSON lines, unknown fields, duplicate
    /// [`EventId`]s, broken causality, or mismatched
    /// [`symbiote_event_log::CausalDepth`]).
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when `dir` is invalid, another active
    /// writer holds the lock, I/O fails, or existing log content fails validation.
    pub fn open(dir: impl AsRef<Path>) -> Result<Self, StoreError> {
        Self::open_with_temp_id(dir, &OsTempIdPort::new())
    }

    /// Open or initialize a durable [`FileEventLogStore`] inside `dir`,
    /// routing atomic initial log creation temp-file naming through `temp_id`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when `dir` is invalid, another active
    /// writer holds the lock, I/O fails, or existing log content fails validation.
    pub fn open_with_temp_id(
        dir: impl AsRef<Path>,
        temp_id: &dyn TempIdPort,
    ) -> Result<Self, StoreError> {
        Self::open_path_with_ops_dyn(dir.as_ref(), temp_id, &mut DirAnchor::sync_all, &mut |_| {})
    }

    #[cfg(all(test, unix))]
    fn open_with_ops<S, H>(
        dir: impl AsRef<Path>,
        mut sync_dir_fn: S,
        mut before_finish: H,
    ) -> Result<Self, StoreError>
    where
        S: FnMut(&DirAnchor, &Path) -> Result<(), StoreError>,
        H: FnMut(&Path),
    {
        Self::open_path_with_ops_dyn(
            dir.as_ref(),
            &OsTempIdPort::new(),
            &mut sync_dir_fn,
            &mut before_finish,
        )
    }

    fn open_path_with_ops_dyn(
        dir: &Path,
        temp_id: &dyn TempIdPort,
        sync_dir_fn: &mut dyn FnMut(&DirAnchor, &Path) -> Result<(), StoreError>,
        before_finish: &mut dyn FnMut(&Path),
    ) -> Result<Self, StoreError> {
        let dir = dir.to_path_buf();
        ensure_session_dir(&dir)?;
        let (canonical_dir, dir_anchor) = canonicalize_and_anchor_dir(&dir)?;
        let path = dir.join(EVENT_LOG_FILE_NAME);
        let lock_path = canonical_dir.join(EVENT_LOG_FILE_NAME);
        let mut file = LockedFile::open_or_create_locked_in_dir(
            &dir_anchor,
            &canonical_dir,
            &lock_path,
            temp_id,
        )?;
        sync_dir_fn(&dir_anchor, &canonical_dir)?;
        let replayed = parse_event_log_reader_with_policy(
            BufReader::new(file.as_file()),
            &path,
            EventLogReplayLimits {
                line_bytes: MAX_EVENT_LOG_LINE_BYTES,
                rejected_events: EventCapacity::MAX,
                rejected_reason_bytes: MAX_REJECTED_REASON_TOTAL_BYTES,
                report_cursor_records: MAX_REPORT_CURSOR_RECORDS,
            },
            TrailingLinePolicy::IgnoreIncomplete,
        )?;
        before_finish(&canonical_dir);
        if replayed.tail_health.is_torn() {
            verify_standalone_log_identity(&dir_anchor, &canonical_dir, file.as_file(), &lock_path)
                .and_then(|()| {
                    truncate_torn_log_tail(file.as_file_mut(), replayed.committed_len)
                })?;
        }
        verify_standalone_log_identity(&dir_anchor, &canonical_dir, file.as_file(), &lock_path)?;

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
            log: AppendLog::new(
                StoreKind::EventLog,
                path,
                file,
                replayed.committed_len,
                replayed.chain_tip,
            ),
            max_line_bytes: MAX_EVENT_LOG_LINE_BYTES,
            events: replayed.events,
            accepted_metadata: replayed.accepted_metadata,
            report_cursors: replayed.report_cursors,
            digest_status: replayed.digest_status,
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
    /// Returns [`StoreError`] when `dir` is invalid or missing,
    /// `event_log.jsonl` does not exist or cannot be read, or any complete line
    /// fails validation.
    pub fn load_snapshot_readonly(dir: impl AsRef<Path>) -> Result<EventLogSnapshot, StoreError> {
        Self::load_snapshot_readonly_with_integrity(dir).map(|(snapshot, _)| snapshot)
    }

    /// Read and validate `<dir>/event_log.jsonl` without acquiring the exclusive
    /// writer lock, returning both the [`EventLogSnapshot`] and [`LogTailHealth`].
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when `dir` is invalid or missing,
    /// `event_log.jsonl` does not exist or cannot be read, or any complete line
    /// fails validation.
    pub fn load_snapshot_readonly_with_health(
        dir: impl AsRef<Path>,
    ) -> Result<(EventLogSnapshot, LogTailHealth), StoreError> {
        Self::load_snapshot_readonly_with_integrity(dir)
            .map(|(snapshot, integrity)| (snapshot, integrity.tail_health))
    }

    /// Read and validate `<dir>/event_log.jsonl` without acquiring the exclusive
    /// writer lock, returning both the [`EventLogSnapshot`] and combined
    /// [`LogIntegrity`] (tail health plus line-digest verification status).
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when `dir` is invalid or missing,
    /// `event_log.jsonl` does not exist or cannot be read, or any complete line
    /// fails validation.
    pub fn load_snapshot_readonly_with_integrity(
        dir: impl AsRef<Path>,
    ) -> Result<(EventLogSnapshot, LogIntegrity), StoreError> {
        Self::load_snapshot_readonly_with_integrity_path(dir.as_ref())
    }

    fn load_snapshot_readonly_with_integrity_path(
        dir: &Path,
    ) -> Result<(EventLogSnapshot, LogIntegrity), StoreError> {
        ensure_existing_session_dir(dir)?;
        let path = dir.join(EVENT_LOG_FILE_NAME);
        let file = match open_readonly_regular_file(&path) {
            Ok(file) => file,
            Err(OpenReadOnlyRegularError::NotFound) => {
                return Err(StoreError::Io {
                    op: StoreIoOp::OpenFile,
                    kind: StoreIoErrorKind::NotFound,
                });
            }
            Err(OpenReadOnlyRegularError::NonRegular) => {
                return Err(StoreError::InvalidPath(StorePathError::NotARegularFile));
            }
            Err(
                OpenReadOnlyRegularError::DanglingSymlink(err) | OpenReadOnlyRegularError::Io(err),
            ) => {
                return Err(io_store_error(StoreIoOp::OpenFile, &err));
            }
        };
        let replayed = parse_event_log_reader_with_policy(
            BufReader::new(&file),
            &path,
            EventLogReplayLimits {
                line_bytes: MAX_EVENT_LOG_LINE_BYTES,
                rejected_events: EventCapacity::MAX,
                rejected_reason_bytes: MAX_REJECTED_REASON_TOTAL_BYTES,
                report_cursor_records: MAX_REPORT_CURSOR_RECORDS,
            },
            TrailingLinePolicy::IgnoreIncomplete,
        )?;
        Ok((
            replayed.events.snapshot(),
            LogIntegrity {
                tail_health: replayed.tail_health,
                digest_status: replayed.digest_status,
            },
        ))
    }

    /// Return whether every complete line replayed from `event_log.jsonl` carried
    /// a verified cryptographic `line_digest` or included legacy unchecked lines.
    #[inline]
    #[must_use]
    pub const fn digest_status(&self) -> LogDigestStatus {
        self.digest_status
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
        self.log.path()
    }

    /// Borrow all durably persisted [`Accepted`] [`Fact`]s in append order.
    #[inline]
    #[must_use]
    pub fn accepted(&self) -> &[Accepted<Fact>] {
        self.events.accepted()
    }

    /// Borrow all durably persisted `(EventId, reason)` refusal pairs in append order.
    #[inline]
    #[must_use]
    pub fn rejected_reasons(&self) -> &[(EventId, String)] {
        self.events.rejected_reasons()
    }

    /// Return `true` when zero accepted or rejected events have been persisted.
    #[inline]
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.events.is_empty()
    }

    /// Return `true` when a failed write rollback poisoned this store against further mutations.
    #[inline]
    #[must_use]
    pub const fn is_poisoned(&self) -> bool {
        self.log.is_poisoned()
    }
}

impl EventLogStore for FileEventLogStore {
    fn load_snapshot(&self) -> Result<EventLogSnapshot, StoreError> {
        Ok(self.events.snapshot())
    }

    fn persist_accepted(&mut self, event: &Accepted<Fact>) -> Result<(), StoreError> {
        self.persist_accepted_with_metadata(event, &AcceptedReportMetadata::default())
    }

    fn persist_accepted_with_metadata(
        &mut self,
        event: &Accepted<Fact>,
        metadata: &AcceptedReportMetadata,
    ) -> Result<(), StoreError> {
        let prev_tip = self.log.chain_tip()?;
        validate_accepted_report_metadata(event, metadata).map_err(StoreError::InvalidRecord)?;
        let id = event.id();
        if self.events.contains(id) {
            return Err(StoreError::DuplicateEvent(id));
        }
        let max_line_bytes = self.max_line_bytes;
        let log = &mut self.log;
        drop(self.events.admit(
            id,
            event.payload().clone(),
            event.depth(),
            AdmitMode::Live,
            &mut || {
                let line = encode_jsonl_line_chained(
                    &EventLogLineRef::Accepted {
                        format_version: FormatVersion::CURRENT,
                        event,
                        report_digest: metadata.report_digest.map(WorkerReportDigestWire::from),
                        expansion_identity: metadata.expansion_identity.as_ref(),
                        resolved_pattern: metadata.resolved_pattern.as_ref(),
                        succeeded_outcome: metadata.succeeded_outcome,
                        job_report_cursor: metadata.job_report_cursor,
                    },
                    prev_tip,
                    max_line_bytes,
                )?;
                log.append_sealed(&line)
            },
        )?);
        if !metadata.is_empty() {
            drop(self.accepted_metadata.insert(id, metadata.clone()));
        }
        if let Some((job, next_expected)) = metadata.job_report_cursor {
            self.report_cursors.advance(job, next_expected);
        }
        Ok(())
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
        cursor: Option<(JobId, JobReportCursor)>,
    ) -> Result<(), StoreError> {
        let prev_tip = self.log.chain_tip()?;
        validate_rejected_cursor(id, cursor).map_err(StoreError::InvalidRecord)?;
        match self.events.rejected_entry(id)? {
            RejectedEntry::AlreadyAccepted => return Err(StoreError::DuplicateEvent(id)),
            RejectedEntry::AlreadyRejected => {
                return cursor.map_or(Ok(()), |(job, next_expected)| {
                    self.persist_job_report_cursor(job, next_expected)
                });
            }
            RejectedEntry::Fresh(fresh) => {
                let (bounded_reason, line) = encode_rejected_line_bounded(
                    id,
                    bound_rejected_reason(reason),
                    cursor,
                    prev_tip,
                    self.max_line_bytes,
                )?;
                let slot = fresh.reserve(bounded_reason)?;
                self.log.append_sealed(&line)?;
                slot.commit();
            }
        }
        if let Some((job, next_expected)) = cursor {
            self.report_cursors.advance(job, next_expected);
        }
        Ok(())
    }

    fn persist_job_report_cursor(
        &mut self,
        job: JobId,
        next_expected: JobReportCursor,
    ) -> Result<(), StoreError> {
        let prev_tip = self.log.chain_tip()?;
        if self.report_cursors.covers(job, next_expected) {
            return Ok(());
        }
        let slot = self.report_cursors.reserve_record(job, next_expected).map_err(|limit| {
            StoreError::CapacityExceeded {
                resource: StoreCapacityResource::ReportCursorRecords,
                limit,
            }
        })?;
        let line = encode_jsonl_line_chained(
            &EventLogLineRef::ReportCursor {
                format_version: FormatVersion::CURRENT,
                job,
                next_expected,
            },
            prev_tip,
            self.max_line_bytes,
        )?;
        let log = &mut self.log;
        slot.commit_after(|| log.append_sealed(&line))
    }

    fn job_report_cursors(&self) -> BTreeMap<JobId, JobReportCursor> {
        self.report_cursors.to_map()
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
    log: AppendLog,
    line_count: usize,
    max_line_bytes: usize,
    max_entries: usize,
    max_lines: usize,
    hash_builder: RandomState,
    persisted_entries: HashMap<ContextId, Context<Item>>,
    persisted_index: HashMap<u64, Vec<ContextId>>,
    digest_status: LogDigestStatus,
}

impl<Item: Clone + Eq + Hash + ContextItemBytes + serde::de::DeserializeOwned>
    FileContextLog<Item>
{
    /// Open or initialize `<dir>/contexts.jsonl` with an exclusive OS file lock and
    /// replay all persisted entries into a restored [`ContextStore`].
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when `dir` is invalid, another writer holds
    /// the lock, I/O fails, or existing log content fails validation.
    pub fn open(dir: impl AsRef<Path>) -> Result<(Self, ContextStore<Item>), StoreError> {
        Self::open_with_temp_id(dir, &OsTempIdPort::new())
    }

    /// Open or initialize `<dir>/contexts.jsonl` with an exclusive OS file lock,
    /// routing atomic initial log creation temp-file naming through `temp_id`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when `dir` is invalid, another writer holds
    /// the lock, I/O fails, or existing log content fails validation.
    pub fn open_with_temp_id(
        dir: impl AsRef<Path>,
        temp_id: &dyn TempIdPort,
    ) -> Result<(Self, ContextStore<Item>), StoreError> {
        Self::open_path_with_ops_dyn(dir.as_ref(), temp_id, &mut DirAnchor::sync_all, &mut |_| {})
    }

    #[cfg(all(test, unix))]
    fn open_with_ops<S, H>(
        dir: impl AsRef<Path>,
        mut sync_dir_fn: S,
        mut before_finish: H,
    ) -> Result<(Self, ContextStore<Item>), StoreError>
    where
        S: FnMut(&DirAnchor, &Path) -> Result<(), StoreError>,
        H: FnMut(&Path),
    {
        Self::open_path_with_ops_dyn(
            dir.as_ref(),
            &OsTempIdPort::new(),
            &mut sync_dir_fn,
            &mut before_finish,
        )
    }

    fn open_path_with_ops_dyn(
        dir: &Path,
        temp_id: &dyn TempIdPort,
        sync_dir_fn: &mut dyn FnMut(&DirAnchor, &Path) -> Result<(), StoreError>,
        before_finish: &mut dyn FnMut(&Path),
    ) -> Result<(Self, ContextStore<Item>), StoreError> {
        let dir = dir.to_path_buf();
        ensure_session_dir(&dir)?;
        let (canonical_dir, dir_anchor) = canonicalize_and_anchor_dir(&dir)?;
        let path = dir.join(CONTEXT_LOG_FILE_NAME);
        let lock_path = canonical_dir.join(CONTEXT_LOG_FILE_NAME);
        let mut file = LockedFile::open_or_create_locked_in_dir(
            &dir_anchor,
            &canonical_dir,
            &lock_path,
            temp_id,
        )?;
        sync_dir_fn(&dir_anchor, &canonical_dir)?;
        let replayed = parse_context_log_reader_with_policy::<_, Item>(
            BufReader::new(file.as_file()),
            &path,
            MAX_CONTEXT_LOG_LINE_BYTES,
            MAX_CONTEXT_LOG_ENTRIES,
            MAX_CONTEXT_LOG_LINES,
            TrailingLinePolicy::IgnoreIncomplete,
        )?;
        before_finish(&canonical_dir);
        if replayed.tail_health.is_torn() {
            verify_standalone_log_identity(&dir_anchor, &canonical_dir, file.as_file(), &lock_path)
                .and_then(|()| {
                    truncate_torn_log_tail(file.as_file_mut(), replayed.committed_len)
                })?;
        }
        verify_standalone_log_identity(&dir_anchor, &canonical_dir, file.as_file(), &lock_path)?;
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
                log: AppendLog::new(
                    StoreKind::ContextLog,
                    path,
                    file,
                    replayed.committed_len,
                    replayed.chain_tip,
                ),
                line_count: replayed.line_count,
                max_line_bytes: MAX_CONTEXT_LOG_LINE_BYTES,
                max_entries: MAX_CONTEXT_LOG_ENTRIES,
                max_lines: MAX_CONTEXT_LOG_LINES,
                hash_builder,
                persisted_entries: replayed.persisted_entries,
                persisted_index,
                digest_status: replayed.digest_status,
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
    /// Returns [`StoreError`] when `dir` is invalid or missing, I/O fails,
    /// or any complete line fails validation.
    pub fn load_readonly(dir: impl AsRef<Path>) -> Result<ContextStore<Item>, StoreError> {
        Self::load_readonly_with_integrity(dir).map(|(store, _)| store)
    }

    /// Read and replay `<dir>/contexts.jsonl` without acquiring the exclusive
    /// writer lock, returning both the [`ContextStore`] and [`LogTailHealth`].
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when `dir` is invalid or missing, I/O fails,
    /// or any complete line fails validation.
    pub fn load_readonly_with_health(
        dir: impl AsRef<Path>,
    ) -> Result<(ContextStore<Item>, LogTailHealth), StoreError> {
        Self::load_readonly_with_integrity(dir)
            .map(|(store, integrity)| (store, integrity.tail_health))
    }

    /// Read and replay `<dir>/contexts.jsonl` without acquiring the exclusive
    /// writer lock, returning both the [`ContextStore`] and combined
    /// [`LogIntegrity`] (tail health plus line-digest verification status).
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when `dir` is invalid or missing, I/O fails,
    /// or any complete line fails validation.
    pub fn load_readonly_with_integrity(
        dir: impl AsRef<Path>,
    ) -> Result<(ContextStore<Item>, LogIntegrity), StoreError> {
        Self::load_readonly_with_integrity_path(dir.as_ref())
    }

    fn load_readonly_with_integrity_path(
        dir: &Path,
    ) -> Result<(ContextStore<Item>, LogIntegrity), StoreError> {
        ensure_existing_session_dir(dir)?;
        let path = dir.join(CONTEXT_LOG_FILE_NAME);
        let file = match open_readonly_regular_file(&path) {
            Ok(file) => file,
            Err(OpenReadOnlyRegularError::NotFound) => {
                return Ok((
                    ContextStore::new(),
                    LogIntegrity {
                        tail_health: LogTailHealth::Clean,
                        digest_status: LogDigestStatus::Verified,
                    },
                ));
            }
            Err(OpenReadOnlyRegularError::NonRegular) => {
                return Err(StoreError::InvalidPath(StorePathError::NotARegularFile));
            }
            Err(
                OpenReadOnlyRegularError::DanglingSymlink(err) | OpenReadOnlyRegularError::Io(err),
            ) => {
                return Err(io_store_error(StoreIoOp::OpenFile, &err));
            }
        };
        let replayed = parse_context_log_reader_with_policy::<_, Item>(
            BufReader::new(&file),
            &path,
            MAX_CONTEXT_LOG_LINE_BYTES,
            MAX_CONTEXT_LOG_ENTRIES,
            MAX_CONTEXT_LOG_LINES,
            TrailingLinePolicy::IgnoreIncomplete,
        )?;
        Ok((
            replayed.store,
            LogIntegrity {
                tail_health: replayed.tail_health,
                digest_status: replayed.digest_status,
            },
        ))
    }
}

impl<Item> FileContextLog<Item> {
    const fn ensure_line_capacity(&self) -> Result<(), StoreError> {
        if self.line_count >= self.max_lines {
            return Err(StoreError::CapacityExceeded {
                resource: StoreCapacityResource::ContextLogLines,
                limit: self.max_lines,
            });
        }
        Ok(())
    }

    fn append_sealed(&mut self, line: &SealedJsonlLine) -> Result<(), StoreError> {
        self.log.append_sealed(line)?;
        self.line_count = self.line_count.saturating_add(1);
        Ok(())
    }

    /// Durably record an explicit `next_id` allocation watermark in `contexts.jsonl`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the log is poisoned, at its line cap, exceeds
    /// the line byte budget, or disk persistence fails.
    pub fn persist_watermark(&mut self, next_id: Option<ContextId>) -> Result<(), StoreError> {
        let prev_tip = self.log.chain_tip()?;
        self.ensure_line_capacity()?;
        let line = encode_jsonl_line_chained(
            &ContextLogLineRef::<()>::Watermark { format_version: FormatVersion::CURRENT, next_id },
            prev_tip,
            self.max_line_bytes,
        )?;
        self.append_sealed(&line)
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
        self.log.path()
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
        self.log.is_poisoned()
    }

    /// Return whether every complete line replayed from `contexts.jsonl` carried
    /// a verified cryptographic `line_digest` or included legacy unchecked lines.
    #[inline]
    #[must_use]
    pub const fn digest_status(&self) -> LogDigestStatus {
        self.digest_status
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
        let prev_tip = self.log.chain_tip()?;
        self.ensure_line_capacity()?;
        if self.persisted_entries.contains_key(&id) {
            return Err(StoreError::ContextIntegrity(
                StoreContextIntegrityError::DuplicateContextId(id),
            ));
        }
        if self.persisted_entries.len() >= self.max_entries {
            return Err(StoreError::CapacityExceeded {
                resource: StoreCapacityResource::ContextLogEntries,
                limit: self.max_entries,
            });
        }
        let hash = self.hash_builder.hash_one(context);
        if let Some(existing) = self.persisted_index.get(&hash).and_then(|bucket| {
            bucket.iter().copied().find(|existing_id| {
                self.persisted_entries.get(existing_id).is_some_and(|stored| stored == context)
            })
        }) {
            return Err(StoreError::ContextIntegrity(
                StoreContextIntegrityError::DuplicateContextValue { existing },
            ));
        }
        let line = encode_jsonl_line_chained(
            &ContextLogLineRef::Entry { format_version: FormatVersion::CURRENT, id, context },
            prev_tip,
            self.max_line_bytes,
        )?;
        let bytes = line.bytes();
        let mut raw_body = bytes[..bytes.len().saturating_sub(1)].to_vec();
        verify_context_entry_round_trip(
            verify_and_decode_jsonl_line::<ContextLogLine<Item>>(
                &mut raw_body,
                prev_tip,
                PersistedArtifactKind::ContextLog,
                self.line_count.saturating_add(1),
            ),
            id,
            context,
        )
        .and_then(|()| self.append_sealed(&line))?;
        drop(self.persisted_entries.insert(id, context.clone()));
        self.persisted_index.entry(hash).or_default().push(id);
        Ok(())
    }

    fn ensure_persisted(
        &mut self,
        id: ContextId,
        context: &Context<Item>,
    ) -> Result<(), StoreError> {
        self.log.ensure_writable()?;
        match self.persisted_entries.get(&id) {
            Some(existing) if existing == context => Ok(()),
            Some(_) => {
                Err(StoreError::ContextIntegrity(StoreContextIntegrityError::ContextMismatch(id)))
            }
            None => Err(StoreError::ContextIntegrity(
                StoreContextIntegrityError::MissingDurableContext(id),
            )),
        }
    }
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
        Self::open_with_temp_id(dir, &OsTempIdPort::new())
    }

    /// Open or initialize `<dir>/contexts.jsonl` using an injected [`TempIdPort`]
    /// for atomic initial log creation temp-file naming.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the context log cannot be opened, locked, or
    /// validated.
    pub fn open_with_temp_id(
        dir: impl AsRef<Path>,
        temp_id: &dyn TempIdPort,
    ) -> Result<Self, StoreError> {
        let (log, store) = FileContextLog::<Item>::open_with_temp_id(dir, temp_id)?;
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

struct ReplayedExistingSessionLogs<Item> {
    canonical_dir: PathBuf,
    dir_anchor: DirAnchor,
    event_path: PathBuf,
    context_path: PathBuf,
    event_existing: Option<LockedFile>,
    context_existing: Option<LockedFile>,
    replayed_events: ReplayedLog,
    replayed_contexts: ReplayedContextLog<Item>,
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
/// `<dir>/contexts.jsonl` (via [`FileContextLog`]), `<dir>/artifacts`
/// (via [`FileArtifactStore`]), and `<dir>/contexts.json` (via
/// [`save_context_store_with_temp_id`] and [`load_context_store`]), routing
/// temporary file naming through an injectable [`TempIdPort`] (defaulting to
/// [`OsTempIdPort`] via [`SessionPersistence::open`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionPersistence<T = OsTempIdPort> {
    dir: PathBuf,
    temp_id: T,
}

fn open_session_dir_path(dir: &Path) -> Result<PathBuf, StoreError> {
    ensure_session_dir(dir)?;
    Ok(dir.to_path_buf())
}

fn open_readonly_session_dir_path(dir: &Path) -> Result<PathBuf, StoreError> {
    ensure_existing_session_dir(dir)?;
    Ok(dir.to_path_buf())
}

fn open_and_replay_existing_session_logs_for_dir<Item>(
    dir: &Path,
) -> Result<ReplayedExistingSessionLogs<Item>, StoreError>
where
    Item: Clone + Eq + Hash + ContextItemBytes + serde::de::DeserializeOwned,
{
    ensure_session_dir(dir)?;
    let (canonical_dir, dir_anchor) = canonicalize_and_anchor_dir(dir)?;
    let event_path = canonical_dir.join(EVENT_LOG_FILE_NAME);
    let context_path = canonical_dir.join(CONTEXT_LOG_FILE_NAME);

    let event_existing = LockedFile::try_open_existing_locked_in_dir_with_hook(
        &dir_anchor,
        &canonical_dir,
        &event_path,
        &mut || {},
    )?;
    let context_existing = LockedFile::try_open_existing_locked_in_dir_with_hook(
        &dir_anchor,
        &canonical_dir,
        &context_path,
        &mut || {},
    )?;

    let replayed_events = match &event_existing {
        Some(file) => parse_event_log_reader_with_policy(
            BufReader::new(file.as_file()),
            &event_path,
            EventLogReplayLimits {
                line_bytes: MAX_EVENT_LOG_LINE_BYTES,
                rejected_events: EventCapacity::MAX,
                rejected_reason_bytes: MAX_REJECTED_REASON_TOTAL_BYTES,
                report_cursor_records: MAX_REPORT_CURSOR_RECORDS,
            },
            TrailingLinePolicy::IgnoreIncomplete,
        )?,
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
        )?,
        None => ReplayedContextLog::empty(),
    };

    Ok(ReplayedExistingSessionLogs {
        canonical_dir,
        dir_anchor,
        event_path,
        context_path,
        event_existing,
        context_existing,
        replayed_events,
        replayed_contexts,
    })
}

fn materialize_prepared_session_logs_for_dir<Item>(
    replayed: ReplayedExistingSessionLogs<Item>,
    temp_id: &dyn TempIdPort,
    before_context_create: &mut dyn FnMut(&Path),
    sync_dir: &mut dyn FnMut(&DirAnchor, &Path) -> Result<(), StoreError>,
    truncate: &mut dyn FnMut(&mut File, u64) -> io::Result<Synced>,
    remove: &mut dyn FnMut(&Path) -> io::Result<()>,
) -> Result<PreparedSessionLogs<Item>, StoreError> {
    let ReplayedExistingSessionLogs {
        canonical_dir,
        dir_anchor,
        event_path,
        context_path,
        event_existing,
        context_existing,
        replayed_events,
        replayed_contexts,
    } = replayed;
    dir_anchor.ensure_matches(&canonical_dir)?;
    if let Some(ref file) = event_existing {
        ensure_locked_file_still_at_path(file.as_file(), &event_path)?;
    }
    if let Some(ref file) = context_existing {
        ensure_locked_file_still_at_path(file.as_file(), &context_path)?;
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
    let pair = LockedFile::materialize_and_repair_pair_with_ops_dyn(
        &spec,
        &dir_anchor,
        temp_id,
        event_existing,
        context_existing,
        before_context_create,
        sync_dir,
        truncate,
        remove,
    )?;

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

fn prepare_session_logs_with_hook_and_ops_for_dir<Item, E, F>(
    dir: &Path,
    temp_id: &dyn TempIdPort,
    guard: F,
    before_context_create: &mut dyn FnMut(&Path),
    sync_dir: &mut dyn FnMut(&DirAnchor, &Path) -> Result<(), StoreError>,
    truncate: &mut dyn FnMut(&mut File, u64) -> io::Result<Synced>,
    remove: &mut dyn FnMut(&Path) -> io::Result<()>,
) -> Result<PreparedSessionLogs<Item>, E>
where
    Item: Clone + Eq + Hash + ContextItemBytes + serde::de::DeserializeOwned,
    E: From<StoreError>,
    F: FnOnce(&Path, &EventLogSnapshot, &ContextStore<Item>) -> Result<(), E>,
{
    open_and_replay_existing_session_logs_for_dir::<Item>(dir)
        .map_err(E::from)
        .and_then(|replayed| {
            let snapshot = replayed.replayed_events.events.snapshot();
            guard(&replayed.canonical_dir, &snapshot, &replayed.replayed_contexts.store)
                .map(|()| replayed)
        })
        .and_then(|replayed| {
            materialize_prepared_session_logs_for_dir(
                replayed,
                temp_id,
                before_context_create,
                sync_dir,
                truncate,
                remove,
            )
            .map_err(E::from)
        })
}

fn finish_session_logs_commit_for_dir<Item, E>(
    prepared: PreparedSessionLogs<Item>,
    commit_res: Result<(), E>,
    primary_store_kind: Option<crate::StoreErrorKind>,
    commit_remove: &mut dyn FnMut(&Path) -> io::Result<()>,
    sync_dir: &mut dyn FnMut(&DirAnchor, &Path) -> Result<(), StoreError>,
) -> Result<(FileEventLogStore, FileContextLog<Item>, ContextStore<Item>), E>
where
    Item: Clone + Eq + Hash + ContextItemBytes + serde::de::DeserializeOwned,
    E: From<StoreError>,
{
    if let Err(err) = commit_res {
        return Err(
            match prepared.pair.rollback_created_with(
                &prepared.dir_anchor,
                &prepared.canonical_dir,
                &prepared.event_path,
                &prepared.context_path,
                commit_remove,
                sync_dir,
            ) {
                Ok(()) => err,
                Err(phase) => {
                    E::from(StoreError::RollbackFailed { primary: primary_store_kind, phase })
                }
            },
        );
    }
    Ok(prepared.into_stores())
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal helper coordinates non-T-generic commit/rollback closures and durability ops"
)]
fn open_session_logs_with_commit_ops_for_dir<Item, E, G, C, RB, T>(
    dir: &Path,
    temp_id: &dyn TempIdPort,
    guard: G,
    commit: C,
    rollback_commit: RB,
    sync_dir: &mut dyn FnMut(&DirAnchor, &Path) -> Result<(), StoreError>,
    truncate: &mut dyn FnMut(&mut File, u64) -> io::Result<Synced>,
    remove: &mut dyn FnMut(&Path) -> io::Result<()>,
    commit_remove: &mut dyn FnMut(&Path) -> io::Result<()>,
) -> Result<(FileEventLogStore, FileContextLog<Item>, ContextStore<Item>), E>
where
    Item: Clone + Eq + Hash + ContextItemBytes + serde::de::DeserializeOwned,
    E: From<StoreError> + core::fmt::Display,
    G: FnOnce(&Path, &EventLogSnapshot, &ContextStore<Item>) -> Result<(), E>,
    C: FnOnce(&Path, &dyn Fn() -> Result<(), StoreError>) -> Result<T, E>,
    RB: FnOnce(T) -> Result<(), E>,
{
    prepare_session_logs_with_hook_and_ops_for_dir(
        dir,
        temp_id,
        guard,
        &mut |_| {},
        sync_dir,
        truncate,
        remove,
    )
    .and_then(|prepared| {
        let verify_logs = || prepared.verify_identities();
        let (commit_res, primary_store_kind) = match commit(&prepared.canonical_dir, &verify_logs) {
            Ok(committed) => match prepared.verify_identities() {
                Ok(()) => {
                    drop(committed);
                    (Ok(()), None)
                }
                Err(verify_err) => {
                    let kind = verify_err.kind();
                    let err = match rollback_commit(committed) {
                        Ok(()) => E::from(verify_err),
                        Err(_) => E::from(StoreError::RollbackFailed {
                            primary: Some(kind),
                            phase: StoreRollbackPhase::CommitRollback,
                        }),
                    };
                    (Err(err), Some(kind))
                }
            },
            Err(err) => (Err(err), None),
        };
        finish_session_logs_commit_for_dir(
            prepared,
            commit_res,
            primary_store_kind,
            commit_remove,
            sync_dir,
        )
    })
}

impl SessionPersistence<OsTempIdPort> {
    /// Validate and initialize (creating if absent) a durable `Session` directory at `dir`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when `dir` is empty or cannot be created.
    pub fn open(dir: impl AsRef<Path>) -> Result<Self, StoreError> {
        Self::open_with_temp_id(dir, OsTempIdPort::new())
    }

    /// Validate an existing `Session` directory at `dir` without creating it or
    /// acquiring any writer locks.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when `dir` is empty, does not exist, or is not a directory.
    pub fn open_readonly(dir: impl AsRef<Path>) -> Result<Self, StoreError> {
        Self::open_readonly_with_temp_id(dir, OsTempIdPort::new())
    }
}

impl<T: TempIdPort> SessionPersistence<T> {
    /// Validate and initialize (creating if absent) a durable `Session`
    /// directory at `dir` backed by an explicit [`TempIdPort`].
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when `dir` is empty or cannot be created.
    pub fn open_with_temp_id(dir: impl AsRef<Path>, temp_id: T) -> Result<Self, StoreError> {
        let dir = open_session_dir_path(dir.as_ref())?;
        Ok(Self { dir, temp_id })
    }

    /// Validate an existing `Session` directory at `dir` without creating it or
    /// acquiring any writer locks, carrying an explicit [`TempIdPort`].
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when `dir` is empty, does not exist, or is not a directory.
    pub fn open_readonly_with_temp_id(
        dir: impl AsRef<Path>,
        temp_id: T,
    ) -> Result<Self, StoreError> {
        let dir = open_readonly_session_dir_path(dir.as_ref())?;
        Ok(Self { dir, temp_id })
    }

    /// Open or initialize the durable writable [`FileArtifactStore`] under `<dir>/artifacts`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when `<dir>/artifacts` cannot be created or synced.
    pub fn open_artifact_store(&self) -> Result<FileArtifactStore<T>, StoreError>
    where
        T: Clone,
    {
        FileArtifactStore::open_with_temp_id(self.artifacts_dir(), self.temp_id.clone())
    }

    /// Open a lock-free read-only [`FileArtifactStore`] over `<dir>/artifacts` without
    /// creating directories or mutating disk state.
    #[inline]
    #[must_use]
    pub fn open_readonly_artifact_store(&self) -> FileArtifactStore<T>
    where
        T: Clone,
    {
        FileArtifactStore::open_readonly_with_max_bytes_and_temp_id(
            self.artifacts_dir(),
            FileArtifactStore::DEFAULT_MAX_ARTIFACT_BYTES,
            self.temp_id.clone(),
        )
    }

    /// Open and replay the session's durable [`FileEventLogStore`].
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the log file cannot be opened or fails validation.
    pub fn open_event_log(&self) -> Result<FileEventLogStore, StoreError> {
        FileEventLogStore::open_with_temp_id(&self.dir, &self.temp_id)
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
        FileContextLog::<Item>::open_with_temp_id(&self.dir, &self.temp_id)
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
    /// `E::from(StoreError::RollbackFailed { .. })`.
    pub fn open_session_logs_with_commit<Item, E, G, C, RB, Out>(
        &self,
        guard: G,
        commit: C,
        rollback_commit: RB,
    ) -> Result<(FileEventLogStore, FileContextLog<Item>, ContextStore<Item>), E>
    where
        Item: Clone + Eq + Hash + ContextItemBytes + serde::de::DeserializeOwned,
        E: From<StoreError> + core::fmt::Display,
        G: FnOnce(&Path, &EventLogSnapshot, &ContextStore<Item>) -> Result<(), E>,
        C: FnOnce(&Path, &dyn Fn() -> Result<(), StoreError>) -> Result<Out, E>,
        RB: FnOnce(Out) -> Result<(), E>,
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

    fn open_session_logs_with_commit_ops<Item, E, G, C, RB, Out, S, TR, R, CR>(
        &self,
        guard: G,
        commit: C,
        rollback_commit: RB,
        mut ops: PairMaterializeOps<S, TR, R>,
        mut commit_remove: CR,
    ) -> Result<(FileEventLogStore, FileContextLog<Item>, ContextStore<Item>), E>
    where
        Item: Clone + Eq + Hash + ContextItemBytes + serde::de::DeserializeOwned,
        E: From<StoreError> + core::fmt::Display,
        G: FnOnce(&Path, &EventLogSnapshot, &ContextStore<Item>) -> Result<(), E>,
        C: FnOnce(&Path, &dyn Fn() -> Result<(), StoreError>) -> Result<Out, E>,
        RB: FnOnce(Out) -> Result<(), E>,
        S: FnMut(&DirAnchor, &Path) -> Result<(), StoreError>,
        TR: FnMut(&mut File, u64) -> io::Result<Synced>,
        R: FnMut(&Path) -> io::Result<()>,
        CR: FnMut(&Path) -> io::Result<()>,
    {
        open_session_logs_with_commit_ops_for_dir(
            &self.dir,
            &self.temp_id,
            guard,
            commit,
            rollback_commit,
            &mut ops.sync_dir,
            &mut ops.truncate,
            &mut ops.remove,
            &mut commit_remove,
        )
    }

    #[cfg(all(test, unix))]
    fn open_session_logs_with_hook_and_ops<Item, E, F, B, S, TR, R>(
        &self,
        guard: F,
        mut before_context_create: B,
        mut ops: PairMaterializeOps<S, TR, R>,
    ) -> Result<(FileEventLogStore, FileContextLog<Item>, ContextStore<Item>), E>
    where
        Item: Clone + Eq + Hash + ContextItemBytes + serde::de::DeserializeOwned,
        E: From<StoreError>,
        F: FnOnce(&Path, &EventLogSnapshot, &ContextStore<Item>) -> Result<(), E>,
        B: FnMut(&Path),
        S: FnMut(&DirAnchor, &Path) -> Result<(), StoreError>,
        TR: FnMut(&mut File, u64) -> io::Result<Synced>,
        R: FnMut(&Path) -> io::Result<()>,
    {
        prepare_session_logs_with_hook_and_ops_for_dir(
            &self.dir,
            &self.temp_id,
            guard,
            &mut before_context_create,
            &mut ops.sync_dir,
            &mut ops.truncate,
            &mut ops.remove,
        )
        .map(PreparedSessionLogs::into_stores)
    }

    fn open_session_logs_with_ops<Item, E, F, S, TR, R>(
        &self,
        guard: F,
        mut ops: PairMaterializeOps<S, TR, R>,
    ) -> Result<(FileEventLogStore, FileContextLog<Item>, ContextStore<Item>), E>
    where
        Item: Clone + Eq + Hash + ContextItemBytes + serde::de::DeserializeOwned,
        E: From<StoreError>,
        F: FnOnce(&Path, &EventLogSnapshot, &ContextStore<Item>) -> Result<(), E>,
        S: FnMut(&DirAnchor, &Path) -> Result<(), StoreError>,
        TR: FnMut(&mut File, u64) -> io::Result<Synced>,
        R: FnMut(&Path) -> io::Result<()>,
    {
        prepare_session_logs_with_hook_and_ops_for_dir(
            &self.dir,
            &self.temp_id,
            guard,
            &mut |_| {},
            &mut ops.sync_dir,
            &mut ops.truncate,
            &mut ops.remove,
        )
        .map(PreparedSessionLogs::into_stores)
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
        DurableContextStore::<Item>::open_with_temp_id(&self.dir, &self.temp_id)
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
        save_context_store_with_temp_id(self.contexts_path(), contexts, &self.temp_id)
    }
}

impl<T> SessionPersistence<T> {
    /// Borrow the injected [`TempIdPort`].
    #[inline]
    #[must_use]
    pub const fn temp_id(&self) -> &T {
        &self.temp_id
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

    /// Return the path to `<dir>/artifacts`.
    #[inline]
    #[must_use]
    pub fn artifacts_dir(&self) -> PathBuf {
        self.dir.join(ARTIFACTS_DIR_NAME)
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

    /// Read and validate `<dir>/event_log.jsonl` without acquiring the exclusive
    /// writer lock, returning both the [`EventLogSnapshot`] and combined
    /// [`LogIntegrity`] (tail health plus line-digest verification status).
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the event log is missing, unreadable, or corrupt.
    pub fn load_readonly_event_log_snapshot_with_integrity(
        &self,
    ) -> Result<(EventLogSnapshot, LogIntegrity), StoreError> {
        FileEventLogStore::load_snapshot_readonly_with_integrity(&self.dir)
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
        self.load_readonly_contexts_with_integrity().map(|(store, _)| store)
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
        self.load_readonly_contexts_with_integrity()
            .map(|(store, integrity)| (store, integrity.tail_health))
    }

    /// Read and replay `<dir>/contexts.jsonl` (or legacy `<dir>/contexts.json`)
    /// without acquiring writer locks, returning both the [`ContextStore`] and
    /// combined [`LogIntegrity`].
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the stored contexts fail reading or validation.
    pub fn load_readonly_contexts_with_integrity<
        Item: Clone + Eq + Hash + ContextItemBytes + serde::Serialize + serde::de::DeserializeOwned,
    >(
        &self,
    ) -> Result<(ContextStore<Item>, LogIntegrity), StoreError> {
        if self.context_log_path().exists() {
            FileContextLog::<Item>::load_readonly_with_integrity(&self.dir)
        } else {
            self.load_contexts().map(|store| {
                let digest_status = if store.is_empty() {
                    LogDigestStatus::Verified
                } else {
                    LogDigestStatus::LegacyUnchecked
                };
                (store, LogIntegrity { tail_health: LogTailHealth::Clean, digest_status })
            })
        }
    }
}

fn ensure_round_trip_matches(matches: bool) -> Result<(), StoreError> {
    if matches {
        Ok(())
    } else {
        Err(StoreError::InvalidRecord(InvalidRecordReason::RoundTripMismatch))
    }
}

fn verify_context_entry_round_trip<Item: Eq>(
    decoded: Result<(ContextLogLine<Item>, LogDigestStatus, LineChainTip), StoreError>,
    expected_id: ContextId,
    expected_context: &Context<Item>,
) -> Result<(), StoreError> {
    match decoded {
        Ok((
            ContextLogLine::Entry {
                format_version: decoded_version,
                id: decoded_id,
                context: decoded_ctx,
            },
            LogDigestStatus::Verified,
            _,
        )) => ensure_round_trip_matches(
            (decoded_version, decoded_id, &decoded_ctx)
                == (FormatVersion::CURRENT, expected_id, expected_context),
        ),
        Ok(_) => Err(StoreError::InvalidRecord(InvalidRecordReason::RoundTripMismatch)),
        Err(_) => Err(StoreError::InvalidRecord(InvalidRecordReason::RoundTripDecodeFailed)),
    }
}

#[cfg(test)]
#[path = "../tests/unit/file_store.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/file_store.rs"]
mod proptests;
