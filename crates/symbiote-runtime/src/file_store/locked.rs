//! The exclusive handle that every session log writer needs.

use std::fs::File;
use std::io;

/// A file that this process has locked. The lock ends with this value.
///
/// Closing the file is not enough: a child process that was just forked may still hold a
/// copy of the handle, and with it the lock.
#[derive(Debug)]
pub(super) struct FileLock(File);

impl FileLock {
    /// Take a file whose lock this process has just acquired.
    pub(super) const fn held(file: File) -> Self {
        Self(file)
    }

    pub(super) const fn as_file(&self) -> &File {
        &self.0
    }
}

impl Drop for FileLock {
    fn drop(&mut self) {
        drop(self.0.unlock());
    }
}

/// An exclusively locked session log whose content was durable when it was opened.
///
/// Replay treats every line it reads as durable, but a killed writer may have left lines
/// that only the page cache holds. The field is private to this small module, so a log that
/// existed before gets a handle by [`Self::reopened`], which syncs it.
#[derive(Debug)]
pub(super) struct LockedFile(FileLock);

impl LockedFile {
    /// Take a locked log that this process created, and that is still empty.
    pub(super) const fn created(lock: FileLock) -> Self {
        Self(lock)
    }

    /// Sync a locked log that existed before and take it.
    pub(super) fn reopened(lock: FileLock) -> io::Result<Self> {
        crate::sync_probe::sync_data(lock.as_file())?;
        Ok(Self(lock))
    }

    /// Take a file that is neither locked nor synced, to make writes fail.
    #[cfg(test)]
    pub(super) const fn unchecked(file: File) -> Self {
        Self(FileLock::held(file))
    }

    pub(super) const fn as_file(&self) -> &File {
        self.0.as_file()
    }

    pub(super) const fn as_file_mut(&mut self) -> &mut File {
        &mut self.0.0
    }
}
