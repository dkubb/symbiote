//! Shared Verus-verified domain types and exclusive single-writer file locking
//! helpers used across `symbiote-babl-runner` and Tier 5 CLI callers.

use core::num::{NonZeroU16, NonZeroU32};
use std::fs::File;
use std::io;

use symbiote_adapter_cli::CommandArg;
use symbiote_babl::GitOid;
use symbiote_runtime::LogTailHealth;
use symbiote_runtime::sync_probe::truncate_and_sync_file;
#[cfg(verus_keep_ghost)]
use vstd::prelude::{View, int};

use crate::error::RunnerError;

/// Validated non-empty path to a `dag-chart` `plan.yaml` file (`1..=4096` printable bytes).
#[verin::domain(normalize(trim_ascii), bytes(1..=4096), printable_line)]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PlanPath(String);

/// Convert a validated lowercase hexadecimal [`GitOid`] into a NUL-free [`CommandArg`].
#[must_use]
pub(crate) fn git_oid_command_arg(oid: &GitOid) -> CommandArg {
    match oid {
        GitOid::Sha1(sha1) => CommandArg::from_domain(sha1),
        GitOid::Sha256(sha256) => CommandArg::from_domain(sha256),
    }
}

/// Bounded polling interval in milliseconds (`1..=60_000`).
///
/// Backed by [`NonZeroU16`] so `0` is unrepresentable in layout and
/// `Option<PollIntervalMs>` carries zero size overhead.
#[verin::domain(1..=60_000)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PollIntervalMs(NonZeroU16);

const _: () = assert!(
    core::mem::size_of::<Option<PollIntervalMs>>() == core::mem::size_of::<PollIntervalMs>()
);
const _: () = assert!(core::mem::size_of::<PollIntervalMs>() == core::mem::size_of::<u16>());

/// Bounded positive DST seed count (`1..=100_000`).
///
/// Backed by [`NonZeroU32`] so `0` is unrepresentable in layout and
/// `Option<SeedCount>` carries zero size overhead.
#[verin::domain(1..=100_000)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SeedCount(NonZeroU32);

const _: () =
    assert!(core::mem::size_of::<Option<SeedCount>>() == core::mem::size_of::<SeedCount>());
const _: () = assert!(core::mem::size_of::<SeedCount>() == core::mem::size_of::<u32>());

verin::verus! {
    impl PollIntervalMs {
        /// Return the underlying poll interval in milliseconds as `u16` (`1..=60_000`).
        #[inline]
        #[must_use]
        pub const fn as_u16(self) -> (out: u16)
            ensures
                out == self@,
                1 <= out && out <= 60_000,
        {
            self.as_inner().get()
        }

        /// Return the underlying poll interval in milliseconds widened to `u64` (`1..=60_000`).
        #[inline]
        #[must_use]
        pub const fn as_u64(self) -> (out: u64)
            ensures
                out == self@,
                1 <= out && out <= 60_000,
        {
            self.as_u16() as u64
        }
    }

    impl SeedCount {
        /// Return the underlying DST seed count as `u32` (`1..=100_000`).
        #[inline]
        #[must_use]
        pub const fn as_u32(self) -> (out: u32)
            ensures
                out == self@,
                1 <= out && out <= 100_000,
        {
            self.as_inner().get()
        }

        /// Return the underlying DST seed count widened to `u64` (`1..=100_000`).
        #[inline]
        #[must_use]
        pub const fn as_u64(self) -> (out: u64)
            ensures
                out == self@,
                1 <= out && out <= 100_000,
        {
            self.as_u32() as u64
        }
    }
}

/// Closed set selecting text vs. JSON CLI output formatting.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum OutputFormat {
    /// Human-readable plain text summary output.
    #[verin(wire = "text")]
    Text,
    /// Pretty-printed structured JSON output.
    #[verin(wire = "json")]
    Json,
}

/// Closed outcome of one locked append-and-sync attempt with truncation rollback on failure.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum LockedAppendOutcome {
    /// Payload was written and synced durably; caller may advance its sequence cursor.
    #[verin(wire = "committed")]
    Committed,
    /// Write or sync failed and truncation back to the pre-append length synced cleanly;
    /// caller keeps its pre-append sequence cursor with zero residual bytes on disk.
    #[verin(wire = "rolled_back")]
    RolledBack,
    /// Write or sync failed and rollback truncation or sync also failed;
    /// caller must fail closed because uncounted bytes may remain on disk.
    #[verin(wire = "rollback_failed")]
    RollbackFailed,
}

verin::verus! {
    /// Verified post-append cursor and on-disk consistency settlement for a locked JSONL append.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct LockedAppendSettlement {
        /// Closed append/rollback outcome classification.
        pub outcome: LockedAppendOutcome,
        /// Sequence cursor to retain after the operation (`candidate_seq` only when `Committed`).
        pub next_seq: u64,
        /// `true` iff the on-disk file length matches the caller's sequence cursor cleanly
        /// (either `Committed` or `RolledBack`, never `RollbackFailed`).
        pub file_matches_cursor: bool,
    }

    /// Derive the post-append sequence cursor and on-disk consistency guarantee
    /// from `prior_seq`, `candidate_seq`, and the closed [`LockedAppendOutcome`].
    #[must_use]
    pub(crate) const fn settle_locked_append_cursor(
        prior_seq: u64,
        candidate_seq: u64,
        outcome: LockedAppendOutcome,
    ) -> (out: LockedAppendSettlement)
        ensures
            out.outcome == outcome,
            outcome == LockedAppendOutcome::Committed ==> (
                out.next_seq == candidate_seq && out.file_matches_cursor
            ),
            outcome == LockedAppendOutcome::RolledBack ==> (
                out.next_seq == prior_seq && out.file_matches_cursor
            ),
            outcome == LockedAppendOutcome::RollbackFailed ==> (
                out.next_seq == prior_seq && !out.file_matches_cursor
            ),
    {
        match outcome {
            LockedAppendOutcome::Committed => LockedAppendSettlement {
                outcome,
                next_seq: candidate_seq,
                file_matches_cursor: true,
            },
            LockedAppendOutcome::RolledBack => LockedAppendSettlement {
                outcome,
                next_seq: prior_seq,
                file_matches_cursor: true,
            },
            LockedAppendOutcome::RollbackFailed => LockedAppendSettlement {
                outcome,
                next_seq: prior_seq,
                file_matches_cursor: false,
            },
        }
    }
}

/// Operation labels reported in [`RunnerError::Io`] during a locked append with rollback.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LockedAppendOps {
    /// Operation name when inspecting the pre-append file length.
    pub inspect: &'static str,
    /// Operation name when syncing the appended bytes.
    pub sync: &'static str,
    /// Operation name when rollback truncation or rollback sync fails.
    pub rollback: &'static str,
}

/// Closed execution result of one locked append-and-sync attempt with rollback on failure.
///
/// Separates durable commit ([`Self::Committed`]), clean rollback to the
/// pre-append byte length ([`Self::RolledBack`]), and failed rollback
/// ([`Self::RollbackFailed`]) so callers settle sequence cursors through
/// Verus-verified `settle_locked_append_cursor` and fail closed when rollback
/// itself fails.
#[derive(Debug, Clone, PartialEq, Eq)]
#[must_use]
pub enum LockedAppendResult {
    /// Payload was written and synced durably.
    Committed,
    /// Write or sync failed and truncation back to pre-append length synced cleanly.
    RolledBack(RunnerError),
    /// Write or sync failed and rollback truncation or sync also failed.
    RollbackFailed(RunnerError),
}

impl LockedAppendResult {
    /// Return the closed [`LockedAppendOutcome`] for this result.
    #[must_use]
    pub const fn outcome(&self) -> LockedAppendOutcome {
        match self {
            Self::Committed => LockedAppendOutcome::Committed,
            Self::RolledBack(_) => LockedAppendOutcome::RolledBack,
            Self::RollbackFailed(_) => LockedAppendOutcome::RollbackFailed,
        }
    }

    /// Settle `last_seq` against `candidate_seq` through Verus-verified
    /// `settle_locked_append_cursor` and return the settlement on commit or
    /// the failure error otherwise.
    ///
    /// # Errors
    ///
    /// Returns the primary or rollback-failure [`RunnerError`] when the append
    /// did not commit.
    pub fn settle_cursor(
        self,
        last_seq: &mut u64,
        candidate_seq: u64,
    ) -> Result<LockedAppendSettlement, RunnerError> {
        let settlement = settle_locked_append_cursor(*last_seq, candidate_seq, self.outcome());
        *last_seq = settlement.next_seq;
        match self {
            Self::Committed => Ok(settlement),
            Self::RolledBack(err) | Self::RollbackFailed(err) => Err(err),
        }
    }

    /// Convert into `Ok(())` on commit or `Err(err)` on rollback or rollback failure.
    ///
    /// # Errors
    ///
    /// Returns the primary or rollback-failure [`RunnerError`] when the append
    /// did not commit.
    pub fn into_result(self) -> Result<(), RunnerError> {
        match self {
            Self::Committed => Ok(()),
            Self::RolledBack(err) | Self::RollbackFailed(err) => Err(err),
        }
    }
}

verin::verus! {
    /// Return the byte length of the maximal committed JSONL prefix of `bytes`
    /// (up to and including the final `b'\n'`, or `0` when `bytes` contains no
    /// `b'\n'`).
    ///
    /// Any trailing bytes after the returned offset lacked their terminating
    /// newline and were therefore never acknowledged as a committed record.
    #[must_use]
    pub fn committed_jsonl_prefix_len(bytes: &[u8]) -> (out: usize)
        ensures
            out <= bytes@.len(),
            out == 0 || bytes@[out - 1] == b'\n',
            forall|i: int| out <= i < bytes@.len() ==> #[trigger] bytes@[i] != b'\n',
    {
        let mut idx = bytes.len();
        while idx > 0
            invariant
                0 <= idx <= bytes@.len(),
                forall|i: int| idx <= i < bytes@.len() ==> #[trigger] bytes@[i] != b'\n',
            decreases idx,
        {
            idx -= 1;
            if bytes[idx] == b'\n' {
                return idx + 1;
            }
        }
        0
    }
}

/// Split `bytes` into its committed `\n`-terminated UTF-8 prefix and
/// [`LogTailHealth`] (`Clean` when all bytes are committed, `TornTrailingLine`
/// when uncommitted trailing bytes follow the final `\n`).
///
/// Fails closed with [`RunnerError::InvalidConfig`] if any byte inside the
/// committed prefix is invalid UTF-8; invalid UTF-8 strictly inside an
/// uncommitted torn tail is discarded.
///
/// # Errors
///
/// Returns [`RunnerError::InvalidConfig`] when the committed prefix is not valid UTF-8.
pub fn committed_jsonl_prefix_utf8<'a>(
    bytes: &'a [u8],
    field: &'static str,
) -> Result<(&'a str, LogTailHealth), RunnerError> {
    let committed_len = committed_jsonl_prefix_len(bytes);
    let tail_health = if committed_len < bytes.len() {
        LogTailHealth::TornTrailingLine
    } else {
        LogTailHealth::Clean
    };
    let text = core::str::from_utf8(&bytes[..committed_len]).map_err(|err| {
        RunnerError::InvalidConfig {
            field,
            detail: format!("invalid UTF-8 in committed signal log prefix: {err}"),
        }
    })?;
    Ok((text, tail_health))
}

/// Operation labels reported in [`RunnerError::Io`] when repairing a locked JSONL file tail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LockedTailRepairOps {
    /// Operation name when reading the locked file to inspect its trailing bytes.
    pub read: &'static str,
    /// Operation name when truncating and syncing an uncommitted torn trailing line.
    pub truncate: &'static str,
}

/// Read a locked JSONL file, and if uncommitted trailing bytes follow the final
/// `b'\n'`, truncate the file to the committed prefix length and sync durably via
/// `truncate_sync_fn`, returning the committed prefix bytes and observed [`LogTailHealth`].
///
/// # Errors
///
/// Returns [`RunnerError::Io`] if reading or truncating/syncing a torn tail fails.
pub fn read_and_repair_locked_jsonl_with_io(
    file: &mut File,
    ops: LockedTailRepairOps,
    read_fn: &mut dyn FnMut(&mut File, &mut Vec<u8>) -> io::Result<usize>,
    truncate_sync_fn: &mut dyn FnMut(&mut File, u64) -> io::Result<()>,
) -> Result<(Vec<u8>, LogTailHealth), RunnerError> {
    let mut bytes = Vec::new();
    let _ = read_fn(file, &mut bytes)
        .map_err(|err| RunnerError::Io { operation: ops.read, detail: err.to_string() })?;
    let committed_len = committed_jsonl_prefix_len(&bytes);
    if committed_len < bytes.len() {
        let committed_u64 = u64::try_from(committed_len).unwrap_or(u64::MAX);
        truncate_sync_fn(file, committed_u64)
            .map_err(|err| RunnerError::Io { operation: ops.truncate, detail: err.to_string() })?;
        bytes.truncate(committed_len);
        return Ok((bytes, LogTailHealth::TornTrailingLine));
    }
    Ok((bytes, LogTailHealth::Clean))
}

/// Read a locked JSONL file from offset `0` and durably truncate and sync any
/// uncommitted torn trailing line after the final `b'\n'` using
/// [`truncate_and_sync_file`], positioning the cursor at EOF afterward.
///
/// # Errors
///
/// Returns [`RunnerError::Io`] if seeking, reading, or truncating/syncing a torn tail fails.
pub fn read_and_repair_locked_jsonl(
    file: &mut File,
    ops: LockedTailRepairOps,
) -> Result<(Vec<u8>, LogTailHealth), RunnerError> {
    read_and_repair_locked_jsonl_with_io(
        file,
        ops,
        &mut |f, buf| {
            io::Seek::seek(f, io::SeekFrom::Start(0)).and_then(|_| io::Read::read_to_end(f, buf))
        },
        &mut |f, len| {
            truncate_and_sync_file(f, len)
                .and_then(|_| io::Seek::seek(f, io::SeekFrom::End(0)))
                .map(|_| ())
        },
    )
}

/// Read a locked JSONL file from offset `0` and decode its committed
/// `\n`-terminated UTF-8 prefix via `decode_fn` without mutating the file.
///
/// Returns the decoded value together with the committed prefix byte length
/// when an uncommitted torn trailing line is present (`Some(len)`), or `None`
/// when the file ends cleanly on a newline (or is empty).
///
/// # Errors
///
/// Returns [`RunnerError::Io`] if seeking or reading fails, or propagates
/// [`RunnerError`] from UTF-8 validation or `decode_fn`.
pub fn read_locked_jsonl_prefix<T>(
    file: &mut File,
    field: &'static str,
    read_op: &'static str,
    decode_fn: &mut dyn FnMut(&str) -> Result<T, RunnerError>,
) -> Result<(T, Option<u64>), RunnerError> {
    let mut bytes = Vec::new();
    let _ = io::Seek::seek(file, io::SeekFrom::Start(0))
        .and_then(|_| io::Read::read_to_end(file, &mut bytes))
        .map_err(|err| RunnerError::Io { operation: read_op, detail: err.to_string() })?;
    let (committed, tail_health) = committed_jsonl_prefix_utf8(&bytes, field)?;
    let decoded = decode_fn(committed)?;
    let torn_len =
        tail_health.is_torn().then(|| u64::try_from(committed.len()).unwrap_or(u64::MAX));
    Ok((decoded, torn_len))
}

/// Read a locked JSONL file from offset `0`, decode and validate its committed
/// `\n`-terminated UTF-8 prefix via `decode_fn`, and only if `decode_fn` succeeds
/// and an uncommitted trailing line without `\n` is present, durably truncate and
/// sync the file after its final `\n`.
///
/// Because `decode_fn` runs before truncation, a log containing a damaged
/// `\n`-terminated line fails closed without mutating the file on disk.
///
/// # Errors
///
/// Returns [`RunnerError::Io`] if seeking, reading, or truncating/syncing fails,
/// or propagates [`RunnerError`] from UTF-8 validation or `decode_fn`.
pub fn load_and_repair_locked_jsonl<T>(
    file: &mut File,
    field: &'static str,
    ops: LockedTailRepairOps,
    decode_fn: &mut dyn FnMut(&str) -> Result<T, RunnerError>,
) -> Result<(T, LogTailHealth), RunnerError> {
    let (decoded, torn_len) = read_locked_jsonl_prefix(file, field, ops.read, decode_fn)?;
    if let Some(committed_u64) = torn_len {
        let _ = truncate_and_sync_file(file, committed_u64)
            .and_then(|_| io::Seek::seek(file, io::SeekFrom::End(0)))
            .map_err(|err| RunnerError::Io { operation: ops.truncate, detail: err.to_string() })?;
        return Ok((decoded, LogTailHealth::TornTrailingLine));
    }
    Ok((decoded, LogTailHealth::Clean))
}

/// Write `bytes` to `writer`, mapping I/O failures into [`RunnerError::Io`].
///
/// # Errors
///
/// Returns [`RunnerError::Io`] on write failure.
pub fn write_locked_bytes(
    writer: &mut dyn io::Write,
    bytes: &[u8],
    operation: &'static str,
) -> Result<(), RunnerError> {
    writer.write_all(bytes).map_err(|err| RunnerError::Io { operation, detail: err.to_string() })
}

/// Capture the pre-append length of a locked file, run `write_fn` and `sync_fn`,
/// and roll back via `truncate_fn` plus `sync_fn` on write or sync failure.
///
/// Returns [`LockedAppendResult::RollbackFailed`] with an explicit rollback
/// failure [`RunnerError::Io`] when both the append and rollback fail so callers
/// never treat a dirty file as cleanly rolled back.
///
/// # Errors
///
/// Returns [`RunnerError::Io`] if pre-append length inspection fails before any
/// write is attempted.
pub fn append_locked_file_with_io(
    file: &mut File,
    ops: LockedAppendOps,
    len_fn: &mut dyn FnMut(&File) -> io::Result<u64>,
    write_fn: &mut dyn FnMut(&mut File) -> Result<(), RunnerError>,
    sync_fn: &mut dyn FnMut(&File) -> io::Result<()>,
    truncate_fn: &mut dyn FnMut(&File, u64) -> io::Result<()>,
) -> Result<LockedAppendResult, RunnerError> {
    let pre_len = len_fn(file)
        .map_err(|err| RunnerError::Io { operation: ops.inspect, detail: err.to_string() })?;
    let failure = match write_fn(file) {
        Ok(()) => match sync_fn(file) {
            Ok(()) => return Ok(LockedAppendResult::Committed),
            Err(err) => RunnerError::Io { operation: ops.sync, detail: err.to_string() },
        },
        Err(err) => err,
    };
    match truncate_fn(file, pre_len).and_then(|()| sync_fn(file)) {
        Ok(()) => Ok(LockedAppendResult::RolledBack(failure)),
        Err(rollback_err) => Ok(LockedAppendResult::RollbackFailed(RunnerError::Io {
            operation: ops.rollback,
            detail: format!("{failure}; rollback to {pre_len} bytes failed: {rollback_err}"),
        })),
    }
}

/// Execute one locked append-and-sync operation with OS metadata length capture
/// and `File::set_len` rollback on write or sync failure.
///
/// # Errors
///
/// Returns [`RunnerError::Io`] if inspecting the pre-append file length fails.
pub fn append_locked_file(
    file: &mut File,
    ops: LockedAppendOps,
    write_fn: &mut dyn FnMut(&mut File) -> Result<(), RunnerError>,
    sync_fn: &mut dyn FnMut(&File) -> io::Result<()>,
) -> Result<LockedAppendResult, RunnerError> {
    append_locked_file_with_io(
        file,
        ops,
        &mut |f| f.metadata().map(|meta| meta.len()),
        write_fn,
        sync_fn,
        &mut File::set_len,
    )
}

/// RAII guard owning a locked [`File`] and releasing the exclusive OS lock on drop.
#[derive(Debug)]
pub struct ExclusiveFileGuard(File);

impl ExclusiveFileGuard {
    /// Acquire a non-blocking exclusive OS file lock on `file`.
    ///
    /// # Errors
    ///
    /// Returns [`std::fs::TryLockError`] on lock contention or OS locking failure.
    pub fn try_lock(file: File) -> Result<Self, std::fs::TryLockError> {
        file.try_lock().map(|()| Self(file))
    }

    /// Borrow the underlying locked [`File`].
    #[inline]
    #[must_use]
    pub const fn file(&self) -> &File {
        &self.0
    }

    /// Mutably borrow the underlying locked [`File`].
    #[inline]
    #[must_use]
    pub const fn file_mut(&mut self) -> &mut File {
        &mut self.0
    }
}

impl Drop for ExclusiveFileGuard {
    fn drop(&mut self) {
        drop(self.0.unlock());
    }
}

/// Acquire a non-blocking exclusive OS file lock on `file`, failing closed with
/// [`RunnerError::Io`] if another active writer holds the lock.
///
/// # Errors
///
/// Returns [`RunnerError::Io`] on lock contention or OS locking failure.
pub fn lock_exclusive_file(
    file: File,
    operation: &'static str,
) -> Result<ExclusiveFileGuard, RunnerError> {
    file.try_lock()
        .map_err(|err| RunnerError::Io { operation, detail: err.to_string() })
        .map(|()| ExclusiveFileGuard(file))
}
/// Map a non-blocking exclusive signal-log lock failure into
/// [`RunnerError::SignalLogLocked`] on lock contention (`WouldBlock`) or
/// [`RunnerError::Io`] on underlying OS locking errors.
#[must_use]
pub fn map_signal_log_lock_error(
    signal_log: &str,
    operation: &'static str,
    err: std::fs::TryLockError,
) -> RunnerError {
    match err {
        std::fs::TryLockError::WouldBlock => {
            RunnerError::SignalLogLocked { signal_log: signal_log.to_owned() }
        }
        std::fs::TryLockError::Error(io_err) => {
            RunnerError::Io { operation, detail: io_err.to_string() }
        }
    }
}

/// Acquire a non-blocking exclusive OS file lock on `file` for `signal_log`,
/// returning [`RunnerError::SignalLogLocked`] on contention or
/// [`RunnerError::Io`] on underlying OS locking failure.
///
/// # Errors
///
/// Returns [`RunnerError::SignalLogLocked`] when another active writer holds
/// the exclusive lock, or [`RunnerError::Io`] on OS locking failure.
pub fn lock_signal_log_file(
    file: File,
    signal_log: &std::path::Path,
    operation: &'static str,
) -> Result<ExclusiveFileGuard, RunnerError> {
    let label = signal_log.display().to_string();
    ExclusiveFileGuard::try_lock(file)
        .map_err(|err| map_signal_log_lock_error(&label, operation, err))
}
