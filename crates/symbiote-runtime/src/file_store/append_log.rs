//! Cut-guarded append-only log file holding its durable length or unknown-tail state.

use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};

use crate::domain::{StoreIoOp, StoreKind};
use crate::event_store::StoreError;
use crate::sync_probe::{Synced, truncate_and_sync_file, write_and_sync_file};

use super::locking::{LockedFile, io_store_error};
use super::wire::{LineChainTip, SealedJsonlLine};

/// Known state of the end of an append-only log file.
#[derive(Debug, PartialEq, Eq)]
enum Tail {
    /// Complete, synced lines occupy the first `len` bytes ending at `chain_tip`.
    Durable { len: u64, chain_tip: LineChainTip },
    /// A write failed and cutting the file back to the last durable length also failed.
    Unknown,
}

/// Append-only log file that refuses all further writes after a failed rollback cut.
///
/// A failed write is truncated back to the last durable length and synced. If
/// truncation or sync also fails, [`Tail::Unknown`] replaces the durable tail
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
    /// Wrap a locked log file whose first `durable_len` bytes are whole, synced
    /// lines ending at `chain_tip`.
    pub(super) const fn new(
        kind: StoreKind,
        path: PathBuf,
        file: LockedFile,
        durable_len: u64,
        chain_tip: LineChainTip,
    ) -> Self {
        Self { kind, path, file, tail: Tail::Durable { len: durable_len, chain_tip } }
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
        match self.durable_tail() {
            Ok(_) => Ok(()),
            Err(err) => Err(err),
        }
    }

    /// Return the current durable [`LineChainTip`], or fail closed when poisoned.
    pub(super) const fn chain_tip(&self) -> Result<LineChainTip, StoreError> {
        match self.durable_tail() {
            Ok((_, chain_tip)) => Ok(chain_tip),
            Err(err) => Err(err),
        }
    }

    const fn durable_tail(&self) -> Result<(u64, LineChainTip), StoreError> {
        match self.tail {
            Tail::Durable { len, chain_tip } => Ok((len, chain_tip)),
            Tail::Unknown => Err(StoreError::Poisoned(self.kind)),
        }
    }

    /// Write `line` at EOF, sync it, and advance the durable length and chain tip
    /// atomically on success, rolling back on failure or poisoning if rollback fails.
    pub(super) fn append_sealed(&mut self, line: &SealedJsonlLine) -> Result<(), StoreError> {
        let bytes = line.bytes();
        self.append_with_op(bytes.len(), line.next_tip(), &mut |file| {
            write_and_sync_file(file, bytes)
        })
    }

    fn append_with_op(
        &mut self,
        line_len: usize,
        next_tip: LineChainTip,
        write_op: &mut dyn FnMut(&mut File) -> io::Result<Synced>,
    ) -> Result<(), StoreError> {
        let (len, _) = self.durable_tail()?;
        let file = self.file.as_file_mut();
        let Err(write_err) = write_op(file).map(|Synced { .. }| ()) else {
            let line_len = u64::try_from(line_len).unwrap_or(u64::MAX);
            self.tail = Tail::Durable { len: len.saturating_add(line_len), chain_tip: next_tip };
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
        let next_tip = self.chain_tip().unwrap_or(LineChainTip::GENESIS);
        self.append_with_op(line_len, next_tip, &mut write_op)
    }
}
