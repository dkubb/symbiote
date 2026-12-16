//! Durable content-addressed on-disk [`ArtifactStore`] backed by `<session_dir>/artifacts/<digest>`.

use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use symbiote_kernel::ArtifactDigest;

use crate::artifact_store::{
    ArtifactLookup, ArtifactStore, ArtifactStoreError, DEFAULT_MAX_ARTIFACT_BYTES,
};
use crate::domain::ArtifactStatus;
use crate::event_store::StoreError;

use super::locking::{ensure_session_dir, remove_path};
use super::platform::sync_dir;

/// Directory name holding content-addressed durable artifacts inside a `Session` directory.
pub const ARTIFACTS_DIR_NAME: &str = "artifacts";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ArtifactStoreAccessMode {
    ReadWrite,
    ReadOnly,
}

/// Durable content-addressed [`ArtifactStore`] storing immutable blobs at
/// `<dir>/<digest>` with atomic temp-file write + `sync_all` + rename and
/// digest verification on read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileArtifactStore {
    dir: PathBuf,
    max_bytes: usize,
    mode: ArtifactStoreAccessMode,
    next_tmp_seq: u64,
    synced_digests: BTreeSet<ArtifactDigest>,
}

impl FileArtifactStore {
    /// Open or initialize a writable [`FileArtifactStore`] rooted at `dir` with
    /// [`DEFAULT_MAX_ARTIFACT_BYTES`].
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Backend`] when `dir` is invalid or cannot be created.
    pub fn open(dir: impl AsRef<Path>) -> Result<Self, StoreError> {
        Self::open_with_max_bytes(dir, DEFAULT_MAX_ARTIFACT_BYTES)
    }

    /// Open or initialize a writable [`FileArtifactStore`] rooted at `dir` with an
    /// explicit per-artifact byte cap.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Backend`] when `dir` is invalid or cannot be created.
    pub fn open_with_max_bytes(
        dir: impl AsRef<Path>,
        max_bytes: usize,
    ) -> Result<Self, StoreError> {
        let dir = dir.as_ref().to_path_buf();
        ensure_session_dir(&dir)?;
        sync_dir(&dir)?;
        let store = Self {
            dir,
            max_bytes,
            mode: ArtifactStoreAccessMode::ReadWrite,
            next_tmp_seq: 0,
            synced_digests: BTreeSet::new(),
        };
        store.check_directory_health()?;
        Ok(store)
    }

    /// Open a lock-free read-only [`FileArtifactStore`] rooted at `dir` without
    /// creating directories or mutating disk state.
    ///
    /// Lookups against a missing directory cleanly return
    /// [`ArtifactLookup::Unavailable`] with [`ArtifactStatus::DurablyMissing`],
    /// and any [`ArtifactStore::put`] attempt fails closed.
    #[inline]
    #[must_use]
    pub fn open_readonly(dir: impl AsRef<Path>) -> Self {
        Self::open_readonly_with_max_bytes(dir, DEFAULT_MAX_ARTIFACT_BYTES)
    }

    /// Open a lock-free read-only [`FileArtifactStore`] rooted at `dir` with an
    /// explicit per-artifact read byte cap.
    #[inline]
    #[must_use]
    pub fn open_readonly_with_max_bytes(dir: impl AsRef<Path>, max_bytes: usize) -> Self {
        Self {
            dir: dir.as_ref().to_path_buf(),
            max_bytes,
            mode: ArtifactStoreAccessMode::ReadOnly,
            next_tmp_seq: 0,
            synced_digests: BTreeSet::new(),
        }
    }

    /// Validate that the artifact root directory is either absent or a readable,
    /// traversable directory without mutating disk state.
    ///
    /// Absent directories return `Ok(())` so read-only inspection accepts a
    /// `Session` whose `artifacts` directory has not yet been initialized.
    /// Regular files, dangling links, non-directory entries, and unreadable or
    /// non-traversable directories fail closed with [`StoreError::Backend`].
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Backend`] when the root path is empty, exists as a
    /// non-directory or dangling link, or cannot be read and traversed.
    pub fn check_directory_health(&self) -> Result<(), StoreError> {
        if self.dir.as_os_str().is_empty() {
            return Err(StoreError::Backend(
                "artifact directory path must not be empty".to_owned(),
            ));
        }
        match fs::symlink_metadata(&self.dir) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(err) => {
                return Err(StoreError::Backend(format!(
                    "failed to inspect artifact directory `{}`: {err}",
                    self.dir.display()
                )));
            }
            Ok(_) => {}
        }
        let meta = fs::metadata(&self.dir).map_err(|err| {
            StoreError::Backend(format!(
                "failed to resolve artifact directory `{}`: {err}",
                self.dir.display()
            ))
        })?;
        if !meta.is_dir() {
            return Err(StoreError::Backend(format!(
                "artifact path `{}` is not a directory",
                self.dir.display()
            )));
        }
        let _entries = fs::read_dir(&self.dir).map_err(|err| {
            StoreError::Backend(format!(
                "failed to read artifact directory `{}`: {err}",
                self.dir.display()
            ))
        })?;
        #[cfg(unix)]
        {
            let _dot = fs::symlink_metadata(self.dir.join(".")).map_err(|err| {
                StoreError::Backend(format!(
                    "failed to traverse artifact directory `{}`: {err}",
                    self.dir.display()
                ))
            })?;
        }
        Ok(())
    }

    /// Borrow the root directory path holding content-addressed artifact files.
    #[inline]
    #[must_use]
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Return the exact on-disk path for the artifact identified by `digest`.
    ///
    /// Because [`ArtifactDigest`] is `verin`-bounded to 32 lowercase ASCII hex
    /// bytes, `digest.as_str()` is always a single safe filename component.
    #[inline]
    #[must_use]
    pub fn artifact_path(&self, digest: &ArtifactDigest) -> PathBuf {
        self.dir.join(digest.as_str())
    }

    /// Return the configured maximum payload byte length.
    #[inline]
    #[must_use]
    pub const fn max_bytes(&self) -> usize {
        self.max_bytes
    }

    /// Return `true` when this store was opened read-only.
    #[inline]
    #[must_use]
    pub const fn is_read_only(&self) -> bool {
        matches!(self.mode, ArtifactStoreAccessMode::ReadOnly)
    }

    fn read_bounded_file(&self, path: &Path) -> Result<Vec<u8>, ArtifactStatus> {
        let file = match File::open(path) {
            Ok(file) => file,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                return Err(ArtifactStatus::DurablyMissing);
            }
            Err(_) => return Err(ArtifactStatus::TransientlyUnavailable),
        };
        let meta = file.metadata().map_err(|_| ArtifactStatus::TransientlyUnavailable)?;
        if !meta.is_file() {
            return Err(ArtifactStatus::Invalid);
        }
        let cap = u64::try_from(self.max_bytes).unwrap_or(u64::MAX).saturating_add(1);
        let mut buf = Vec::new();
        file.take(cap).read_to_end(&mut buf).map_err(|_| ArtifactStatus::TransientlyUnavailable)?;
        if buf.len() > self.max_bytes {
            return Err(ArtifactStatus::Invalid);
        }
        Ok(buf)
    }

    fn allocate_temp_path(&mut self, digest: &ArtifactDigest) -> PathBuf {
        let seq = self.next_tmp_seq;
        self.next_tmp_seq = self.next_tmp_seq.wrapping_add(1);
        let pid = std::process::id();
        self.dir.join(format!(".tmp-{}-{pid}-{seq}", digest.as_str()))
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "internal helper coordinates temp file publish, rename cleanup, and directory sync hooks"
    )]
    fn publish_temp_artifact_with(
        mut tmp_file: File,
        tmp_path: &Path,
        target: &Path,
        dir: &Path,
        bytes: &[u8],
        write_fn: &mut dyn FnMut(&mut File, &[u8]) -> io::Result<()>,
        rename_fn: &mut dyn FnMut(&Path, &Path) -> io::Result<()>,
        sync_dir_fn: &mut dyn FnMut(&Path) -> Result<(), StoreError>,
    ) -> Result<(), ArtifactStoreError> {
        if let Err(err) = write_fn(&mut tmp_file, bytes) {
            drop(tmp_file);
            drop(remove_path(tmp_path));
            return Err(ArtifactStoreError::Backend(format!(
                "failed to write temp artifact `{}`: {err}",
                tmp_path.display()
            )));
        }
        drop(tmp_file);
        if let Err(err) = rename_fn(tmp_path, target) {
            drop(remove_path(tmp_path));
            return Err(ArtifactStoreError::Backend(format!(
                "failed to publish artifact `{}`: {err}",
                target.display()
            )));
        }
        sync_dir_fn(dir).map_err(|err| ArtifactStoreError::Backend(err.to_string()))
    }
    fn put_with_sync_dir(
        &mut self,
        bytes: &[u8],
        sync_dir_fn: &mut dyn FnMut(&Path) -> Result<(), StoreError>,
    ) -> Result<ArtifactDigest, ArtifactStoreError> {
        if self.is_read_only() {
            return Err(ArtifactStoreError::Backend(format!(
                "artifact store `{}` is opened read-only",
                self.dir.display()
            )));
        }
        if bytes.len() > self.max_bytes {
            return Err(ArtifactStoreError::PayloadTooLarge {
                size: bytes.len(),
                max_bytes: self.max_bytes,
            });
        }
        let digest =
            ArtifactDigest::from_bytes(bytes).map_err(ArtifactStoreError::InvalidDigest)?;
        ensure_session_dir(&self.dir)
            .map_err(|err| ArtifactStoreError::Backend(err.to_string()))?;
        let target = self.artifact_path(&digest);
        match self.read_bounded_file(&target) {
            Ok(existing) if existing == bytes => {
                if !self.synced_digests.contains(&digest) {
                    sync_dir_fn(&self.dir)
                        .map_err(|err| ArtifactStoreError::Backend(err.to_string()))?;
                    let _ = self.synced_digests.insert(digest.clone());
                }
                return Ok(digest);
            }
            Ok(_) => {
                return Err(ArtifactStoreError::Backend(format!(
                    "existing artifact `{}` does not match content for digest {digest}",
                    target.display()
                )));
            }
            Err(ArtifactStatus::DurablyMissing) => {}
            Err(status) => {
                return Err(ArtifactStoreError::Backend(format!(
                    "existing artifact path `{}` is unreadable or invalid ({status})",
                    target.display()
                )));
            }
        }

        let tmp_path = self.allocate_temp_path(&digest);
        let tmp_file =
            OpenOptions::new().write(true).create_new(true).open(&tmp_path).map_err(|err| {
                ArtifactStoreError::Backend(format!(
                    "failed to create temp artifact `{}`: {err}",
                    tmp_path.display()
                ))
            })?;
        Self::publish_temp_artifact_with(
            tmp_file,
            &tmp_path,
            &target,
            &self.dir,
            bytes,
            &mut |file, data| file.write_all(data).and_then(|()| file.sync_all()),
            &mut |src, dst| fs::rename(src, dst),
            sync_dir_fn,
        )?;
        let _ = self.synced_digests.insert(digest.clone());
        Ok(digest)
    }
}

impl ArtifactStore for FileArtifactStore {
    fn put(&mut self, bytes: &[u8]) -> Result<ArtifactDigest, ArtifactStoreError> {
        self.put_with_sync_dir(bytes, &mut sync_dir)
    }

    fn get(&self, digest: &ArtifactDigest) -> ArtifactLookup {
        let target = self.artifact_path(digest);
        let bytes = match self.read_bounded_file(&target) {
            Ok(bytes) => bytes,
            Err(status) => return ArtifactLookup::Unavailable(status),
        };
        if ArtifactDigest::from_bytes(&bytes).ok().as_ref() == Some(digest) {
            ArtifactLookup::Available(bytes)
        } else {
            ArtifactLookup::Unavailable(ArtifactStatus::Invalid)
        }
    }
}

#[cfg(test)]
#[path = "../../tests/unit/file_store/artifact.rs"]
mod tests;

#[cfg(test)]
#[path = "../../tests/property/file_store/artifact.rs"]
mod proptests;
