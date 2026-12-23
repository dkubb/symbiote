//! Cut-guarded append-only log file holding its durable length or unknown-tail state.

use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};

use crate::domain::{StoreIoOp, StoreKind};
use crate::event_store::StoreError;
use crate::sync_probe::{Synced, truncate_and_sync_file, write_and_sync_file};

use super::locking::{LockedFile, io_store_error};

/// Known state of the end of an append-only log file.
#[derive(Debug, PartialEq, Eq)]
enum Tail {
    /// Complete, synced lines occupy the first `u64` bytes with nothing after them.
    Durable(u64),
    /// A write failed and cutting the file back to the last durable length also failed.
    Unknown,
}

/// Append-only log file that refuses all further writes after a failed rollback cut.
///
/// A failed write is truncated back to the last durable length and synced. If
/// truncation or sync also fails, [`Tail::Unknown`] replaces the durable length
/// so every subsequent append or writable check fails closed with
/// [`StoreError::Poisoned`].
#[derive(Debug)]
pub(super) struct AppendLog {
    kind: StoreKind,
    path: PathBuf,
    file: LockedFile,
    tail: Tail,
}

impl AppendLog {
    /// Wrap a locked log file whose first `durable_len` bytes are whole, synced lines.
    pub(super) const fn new(
        kind: StoreKind,
        path: PathBuf,
        file: LockedFile,
        durable_len: u64,
    ) -> Self {
        Self { kind, path, file, tail: Tail::Durable(durable_len) }
    }

    pub(super) fn path(&self) -> &Path {
        &self.path
    }

    /// Return `true` when the end of the file is unknown and every write is refused.
    pub(super) const fn is_poisoned(&self) -> bool {
        matches!(self.tail, Tail::Unknown)
    }

    /// Refuse further mutations when the log tail is unknown.
    pub(super) const fn ensure_writable(&self) -> Result<(), StoreError> {
        match self.durable_len() {
            Ok(_) => Ok(()),
            Err(err) => Err(err),
        }
    }

    const fn durable_len(&self) -> Result<u64, StoreError> {
        match self.tail {
            Tail::Durable(len) => Ok(len),
            Tail::Unknown => Err(StoreError::Poisoned(self.kind)),
        }
    }

    /// Write `line` at EOF and sync it, rolling back on failure or poisoning if rollback fails.
    pub(super) fn append(&mut self, line: &[u8]) -> Result<(), StoreError> {
        self.append_with_op(line.len(), &mut |file| write_and_sync_file(file, line))
    }

    fn append_with_op(
        &mut self,
        line_len: usize,
        write_op: &mut dyn FnMut(&mut File) -> io::Result<Synced>,
    ) -> Result<(), StoreError> {
        let len = self.durable_len()?;
        let file = self.file.as_file_mut();
        let Err(write_err) = write_op(file).map(|Synced { .. }| ()) else {
            let line_len = u64::try_from(line_len).unwrap_or(u64::MAX);
            self.tail = Tail::Durable(len.saturating_add(line_len));
            return Ok(());
        };
        if let Ok(Synced { .. }) = truncate_and_sync_file(file, len) {
            Err(io_store_error(StoreIoOp::WriteFile, &write_err))
        } else {
            self.tail = Tail::Unknown;
            Err(StoreError::Poisoned(self.kind))
        }
    }
}

#[cfg(test)]
impl AppendLog {
    pub(super) const fn as_file(&self) -> &File {
        self.file.as_file()
    }

    /// Replace the underlying handle in tests to induce write and rollback failures.
    pub(super) fn replace_file(&mut self, file: LockedFile) {
        self.file = file;
    }

    /// Execute an append using a caller-supplied write closure in tests.
    pub(super) fn append_by(
        &mut self,
        line_len: usize,
        mut write_op: impl FnMut(&mut File) -> io::Result<Synced>,
    ) -> Result<(), StoreError> {
        self.append_with_op(line_len, &mut write_op)
    }
}
