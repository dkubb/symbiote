//! Durable content-addressed on-disk [`ArtifactStore`] backed by `<session_dir>/artifacts/<digest>`.

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use symbiote_event_log::EventCapacity;
use symbiote_kernel::{ArtifactDigest, ArtifactDigestError, DigestAlgorithm};
#[cfg(verus_keep_ghost)]
use vstd::prelude::int;

use crate::artifact_store::{ArtifactLookup, ArtifactStore, ArtifactStoreError};
use crate::domain::{ArtifactStatus, StoreIoOp, StorePathError};
use crate::event_store::StoreError;
use crate::temp_id::{OsTempIdPort, TempIdPort};

use super::locking::{ensure_session_dir, io_store_error, remove_path};
use super::platform::{OpenReadOnlyRegularError, open_readonly_regular_file, sync_dir};

/// Directory name holding content-addressed durable artifacts inside a `Session` directory.
pub const ARTIFACTS_DIR_NAME: &str = "artifacts";

verin::verus! {
    /// Calibrated default maximum payload byte length per durable file artifact (`256 KiB`).
    ///
    /// Sized to 2x the `128 KiB` outbound prompt ceiling so every valid prompt,
    /// standing instruction policy, and `ProducerDescriptor` fits with headroom
    /// while preventing single-blob disk abuse.
    pub const DEFAULT_MAX_FILE_ARTIFACT_BYTES: usize = 256 * 1024;

    /// Calibrated default maximum persisted artifact file count in one `Session`
    /// artifact directory (`65,536`, matching `DEFAULT_MAX_EVENTS`).
    pub const DEFAULT_MAX_FILE_ARTIFACTS: usize = 65_536;

    /// Calibrated default maximum aggregate byte volume across one `Session`
    /// artifact directory (`128 MiB`, 2x `MAX_CONTEXTS_FILE_BYTES`).
    pub const DEFAULT_MAX_FILE_ARTIFACT_TOTAL_BYTES: u64 = 128 * 1024 * 1024;

    /// Closed classification of an artifact store write-bound violation.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) enum ArtifactAdmissionError {
        PayloadTooLarge,
        FileCountLimitExceeded,
        TotalBytesLimitExceeded,
    }

    /// Verified post-admission aggregate counters for a durable artifact store.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) struct AdmittedArtifactUsage {
        pub(crate) next_files: usize,
        pub(crate) next_total_bytes: u64,
    }

    /// Check per-artifact byte, aggregate file-count, and aggregate total-byte
    /// bounds without arithmetic overflow before writing a fresh artifact file.
    pub(crate) const fn check_artifact_store_admission(
        current_files: usize,
        current_total_bytes: u64,
        payload_bytes: u64,
        max_bytes: u64,
        max_artifacts: usize,
        max_total_bytes: u64,
    ) -> (out: Result<AdmittedArtifactUsage, ArtifactAdmissionError>)
        ensures
            payload_bytes > max_bytes
                ==> out == Err(ArtifactAdmissionError::PayloadTooLarge),
            payload_bytes <= max_bytes && current_files >= max_artifacts
                ==> out == Err(ArtifactAdmissionError::FileCountLimitExceeded),
            payload_bytes <= max_bytes
                && current_files < max_artifacts
                && (current_total_bytes as int) + (payload_bytes as int)
                    > (max_total_bytes as int)
                ==> out == Err(ArtifactAdmissionError::TotalBytesLimitExceeded),
            payload_bytes <= max_bytes
                && current_files < max_artifacts
                && (current_total_bytes as int) + (payload_bytes as int)
                    <= (max_total_bytes as int)
                ==> match out {
                    Ok(usage) => {
                        usage.next_files == current_files + 1
                            && usage.next_files <= max_artifacts
                            && (usage.next_total_bytes as int)
                                == (current_total_bytes as int) + (payload_bytes as int)
                            && usage.next_total_bytes <= max_total_bytes
                    }
                    Err(_) => false,
                },
    {
        if payload_bytes > max_bytes {
            return Err(ArtifactAdmissionError::PayloadTooLarge);
        }
        if current_files >= max_artifacts {
            return Err(ArtifactAdmissionError::FileCountLimitExceeded);
        }
        if current_total_bytes > max_total_bytes {
            return Err(ArtifactAdmissionError::TotalBytesLimitExceeded);
        }
        let remaining = max_total_bytes - current_total_bytes;
        if payload_bytes > remaining {
            return Err(ArtifactAdmissionError::TotalBytesLimitExceeded);
        }
        Ok(AdmittedArtifactUsage {
            next_files: current_files + 1,
            next_total_bytes: current_total_bytes + payload_bytes,
        })
    }

    /// Closed classification of a single temporary-artifact publication step.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) enum TempPublishPhase {
        NotPublished,
        PublishedUnsynced,
        PublishedSynced,
    }

    /// Verified post-publish aggregate counter and durability-cache update.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) struct ArtifactPublishAccounting {
        pub(crate) next_files: usize,
        pub(crate) next_total_bytes: u64,
        pub(crate) record_synced: bool,
    }

    /// Derive post-publish aggregate counters and durability-cache membership
    /// from the pre-write usage, verified post-admission usage, and closed
    /// publish phase.
    pub(crate) const fn settle_artifact_publish_accounting(
        current_files: usize,
        current_total_bytes: u64,
        admitted: AdmittedArtifactUsage,
        phase: TempPublishPhase,
    ) -> (out: ArtifactPublishAccounting)
        ensures
            phase == TempPublishPhase::NotPublished ==> (
                out.next_files == current_files
                    && out.next_total_bytes == current_total_bytes
                    && !out.record_synced
            ),
            phase == TempPublishPhase::PublishedUnsynced ==> (
                out.next_files == admitted.next_files
                    && out.next_total_bytes == admitted.next_total_bytes
                    && !out.record_synced
            ),
            phase == TempPublishPhase::PublishedSynced ==> (
                out.next_files == admitted.next_files
                    && out.next_total_bytes == admitted.next_total_bytes
                    && out.record_synced
            ),
    {
        match phase {
            TempPublishPhase::NotPublished => ArtifactPublishAccounting {
                next_files: current_files,
                next_total_bytes: current_total_bytes,
                record_synced: false,
            },
            TempPublishPhase::PublishedUnsynced => ArtifactPublishAccounting {
                next_files: admitted.next_files,
                next_total_bytes: admitted.next_total_bytes,
                record_synced: false,
            },
            TempPublishPhase::PublishedSynced => ArtifactPublishAccounting {
                next_files: admitted.next_files,
                next_total_bytes: admitted.next_total_bytes,
                record_synced: true,
            },
        }
    }
}

const _: () = assert!(
    DEFAULT_MAX_FILE_ARTIFACTS == EventCapacity::MAX.as_usize(),
    "DEFAULT_MAX_FILE_ARTIFACTS must match EventCapacity::MAX"
);
const _: () = assert!(
    (DEFAULT_MAX_FILE_ARTIFACT_BYTES as u64) <= DEFAULT_MAX_FILE_ARTIFACT_TOTAL_BYTES,
    "per-artifact byte ceiling must fit within aggregate byte ceiling"
);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ArtifactStoreAccessMode {
    ReadWrite,
    ReadOnly,
}

/// Closed outcome of publishing one temporary artifact file into the store directory.
///
/// Separates pre-rename failures ([`Self::NotPublished`]) from post-rename directory-sync
/// failures ([`Self::PublishedUnsynced`]) so callers cannot use `?` to skip aggregate
/// counter updates after the blob is already on disk.
#[derive(Debug, PartialEq, Eq)]
#[must_use]
enum TempArtifactPublishOutcome {
    NotPublished(ArtifactStoreError),
    PublishedUnsynced(ArtifactStoreError),
    PublishedSynced,
}

impl TempArtifactPublishOutcome {
    fn settle(
        self,
        usage: AdmittedArtifactUsage,
        digest: ArtifactDigest,
        stored_artifacts: &mut usize,
        stored_total_bytes: &mut u64,
        synced_digests: &mut BTreeSet<ArtifactDigest>,
    ) -> Result<ArtifactDigest, ArtifactStoreError> {
        let (phase, result) = match self {
            Self::NotPublished(err) => (TempPublishPhase::NotPublished, Err(err)),
            Self::PublishedUnsynced(err) => (TempPublishPhase::PublishedUnsynced, Err(err)),
            Self::PublishedSynced => (TempPublishPhase::PublishedSynced, Ok(digest.clone())),
        };
        let settled = settle_artifact_publish_accounting(
            *stored_artifacts,
            *stored_total_bytes,
            usage,
            phase,
        );
        *stored_artifacts = settled.next_files;
        *stored_total_bytes = settled.next_total_bytes;
        if settled.record_synced {
            let _ = synced_digests.insert(digest);
        }
        result
    }
}

/// Durable content-addressed [`ArtifactStore`] storing immutable blobs at
/// `<dir>/<digest>` with atomic temp-file write + `sync_all` + rename and
/// digest verification on read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileArtifactStore<T = OsTempIdPort> {
    dir: PathBuf,
    max_bytes: usize,
    max_artifacts: usize,
    max_total_bytes: u64,
    stored_artifacts: usize,
    stored_total_bytes: u64,
    mode: ArtifactStoreAccessMode,
    temp_id: T,
    synced_digests: BTreeSet<ArtifactDigest>,
}

impl FileArtifactStore<OsTempIdPort> {
    /// Calibrated default maximum payload byte length per durable file artifact (`256 KiB`).
    pub const DEFAULT_MAX_ARTIFACT_BYTES: usize = DEFAULT_MAX_FILE_ARTIFACT_BYTES;

    /// Calibrated default maximum persisted artifact file count per directory (`65,536`).
    pub const DEFAULT_MAX_ARTIFACTS: usize = DEFAULT_MAX_FILE_ARTIFACTS;

    /// Calibrated default maximum aggregate byte volume per directory (`128 MiB`).
    pub const DEFAULT_MAX_TOTAL_BYTES: u64 = DEFAULT_MAX_FILE_ARTIFACT_TOTAL_BYTES;

    /// Open or initialize a writable [`FileArtifactStore`] rooted at `dir` with
    /// calibrated default per-artifact (`256 KiB`), file-count (`65,536`), and
    /// aggregate total-byte (`128 MiB`) bounds.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when `dir` is invalid or cannot be created.
    pub fn open(dir: impl AsRef<Path>) -> Result<Self, StoreError> {
        Self::open_with_limits(
            dir,
            Self::DEFAULT_MAX_ARTIFACT_BYTES,
            Self::DEFAULT_MAX_ARTIFACTS,
            Self::DEFAULT_MAX_TOTAL_BYTES,
        )
    }

    /// Open or initialize a writable [`FileArtifactStore`] rooted at `dir` with an
    /// explicit per-artifact byte cap and default aggregate limits.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when `dir` is invalid or cannot be created.
    pub fn open_with_max_bytes(
        dir: impl AsRef<Path>,
        max_bytes: usize,
    ) -> Result<Self, StoreError> {
        let min_total = u64::try_from(max_bytes).unwrap_or(u64::MAX);
        Self::open_with_limits(
            dir,
            max_bytes,
            Self::DEFAULT_MAX_ARTIFACTS,
            Self::DEFAULT_MAX_TOTAL_BYTES.max(min_total),
        )
    }

    /// Open or initialize a writable [`FileArtifactStore`] rooted at `dir` with
    /// explicit per-artifact byte, aggregate file-count, and aggregate total-byte
    /// ceilings.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when `dir` is invalid, cannot be created,
    /// or cannot be read and synced.
    pub fn open_with_limits(
        dir: impl AsRef<Path>,
        max_bytes: usize,
        max_artifacts: usize,
        max_total_bytes: u64,
    ) -> Result<Self, StoreError> {
        Self::open_with_limits_and_temp_id(
            dir,
            max_bytes,
            max_artifacts,
            max_total_bytes,
            OsTempIdPort::new(),
        )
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
        Self::open_readonly_with_max_bytes(dir, Self::DEFAULT_MAX_ARTIFACT_BYTES)
    }

    /// Open a lock-free read-only [`FileArtifactStore`] rooted at `dir` with an
    /// explicit per-artifact read byte cap.
    #[inline]
    #[must_use]
    pub fn open_readonly_with_max_bytes(dir: impl AsRef<Path>, max_bytes: usize) -> Self {
        Self::open_readonly_with_max_bytes_and_temp_id(dir, max_bytes, OsTempIdPort::new())
    }

    fn read_bounded_bytes(
        reader: &mut dyn Read,
        max_bytes: usize,
    ) -> Result<Vec<u8>, ArtifactStatus> {
        let cap = u64::try_from(max_bytes).unwrap_or(u64::MAX).saturating_add(1);
        let mut buf = Vec::new();
        reader
            .take(cap)
            .read_to_end(&mut buf)
            .map_err(|_| ArtifactStatus::TransientlyUnavailable)?;
        if buf.len() > max_bytes {
            return Err(ArtifactStatus::Invalid);
        }
        Ok(buf)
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
    ) -> TempArtifactPublishOutcome {
        if let Err(err) = write_fn(&mut tmp_file, bytes) {
            drop(tmp_file);
            drop(remove_path(tmp_path));
            return TempArtifactPublishOutcome::NotPublished(ArtifactStoreError::Backend(format!(
                "failed to write temp artifact `{}`: {err}",
                tmp_path.display()
            )));
        }
        drop(tmp_file);
        if let Err(err) = rename_fn(tmp_path, target) {
            drop(remove_path(tmp_path));
            return TempArtifactPublishOutcome::NotPublished(ArtifactStoreError::Backend(format!(
                "failed to publish artifact `{}`: {err}",
                target.display()
            )));
        }
        match sync_dir_fn(dir) {
            Ok(()) => TempArtifactPublishOutcome::PublishedSynced,
            Err(err) => TempArtifactPublishOutcome::PublishedUnsynced(ArtifactStoreError::Backend(
                err.to_string(),
            )),
        }
    }
}

fn initialize_writable_artifact_dir(dir: &Path, owner_id: u32) -> Result<(usize, u64), StoreError> {
    ensure_session_dir(dir)
        .and_then(|()| check_artifact_directory_health_path(dir))
        .and_then(|()| sweep_stale_temp_files(dir, owner_id))
        .and_then(|_swept| sync_dir(dir))
        .and_then(|()| scan_directory_usage(dir))
}

fn check_artifact_directory_health_path(dir: &Path) -> Result<(), StoreError> {
    if dir.as_os_str().is_empty() {
        return Err(StoreError::InvalidPath(StorePathError::EmptyPath));
    }
    match fs::symlink_metadata(dir) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(io_store_error(StoreIoOp::InspectDirectory, &err)),
        Ok(_) => {}
    }
    let meta =
        fs::metadata(dir).map_err(|err| io_store_error(StoreIoOp::InspectDirectory, &err))?;
    if !meta.is_dir() {
        return Err(StoreError::InvalidPath(StorePathError::NotADirectory));
    }
    let _entries =
        fs::read_dir(dir).map_err(|err| io_store_error(StoreIoOp::ReadDirectory, &err))?;
    #[cfg(unix)]
    {
        let _dot = fs::symlink_metadata(dir.join("."))
            .map_err(|err| io_store_error(StoreIoOp::InspectDirectory, &err))?;
    }
    Ok(())
}

fn read_bounded_artifact_file(path: &Path, max_bytes: usize) -> Result<Vec<u8>, ArtifactStatus> {
    let mut file = match open_readonly_regular_file(path) {
        Ok(file) => file,
        Err(OpenReadOnlyRegularError::NotFound | OpenReadOnlyRegularError::DanglingSymlink(_)) => {
            return Err(ArtifactStatus::DurablyMissing);
        }
        Err(OpenReadOnlyRegularError::NonRegular) => return Err(ArtifactStatus::Invalid),
        Err(OpenReadOnlyRegularError::Io(_)) => {
            return Err(ArtifactStatus::TransientlyUnavailable);
        }
    };
    FileArtifactStore::read_bounded_bytes(&mut file, max_bytes)
}

fn map_artifact_admission_error(
    dir: &Path,
    max_bytes: usize,
    max_artifacts: usize,
    max_total_bytes: u64,
    err: ArtifactAdmissionError,
    size: usize,
) -> ArtifactStoreError {
    match err {
        ArtifactAdmissionError::PayloadTooLarge => {
            ArtifactStoreError::PayloadTooLarge { size, max_bytes }
        }
        ArtifactAdmissionError::FileCountLimitExceeded => ArtifactStoreError::Backend(format!(
            "artifact store `{}` reached maximum {} files",
            dir.display(),
            max_artifacts
        )),
        ArtifactAdmissionError::TotalBytesLimitExceeded => ArtifactStoreError::Backend(format!(
            "artifact store `{}` would exceed maximum {} total bytes",
            dir.display(),
            max_total_bytes
        )),
    }
}

struct ArtifactPutState<'a> {
    dir: &'a Path,
    max_bytes: usize,
    max_artifacts: usize,
    max_total_bytes: u64,
    stored_artifacts: &'a mut usize,
    stored_total_bytes: &'a mut u64,
    mode: ArtifactStoreAccessMode,
    temp_id: &'a dyn TempIdPort,
    synced_digests: &'a mut BTreeSet<ArtifactDigest>,
}

fn put_artifact_dyn(
    state: &mut ArtifactPutState<'_>,
    bytes: &[u8],
    compute_digest: fn(&[u8]) -> Result<ArtifactDigest, ArtifactDigestError>,
    sync_dir_fn: &mut dyn FnMut(&Path) -> Result<(), StoreError>,
) -> Result<ArtifactDigest, ArtifactStoreError> {
    if matches!(state.mode, ArtifactStoreAccessMode::ReadOnly) {
        return Err(ArtifactStoreError::Backend(format!(
            "artifact store `{}` is opened read-only",
            state.dir.display()
        )));
    }
    if bytes.len() > state.max_bytes {
        return Err(ArtifactStoreError::PayloadTooLarge {
            size: bytes.len(),
            max_bytes: state.max_bytes,
        });
    }
    let digest = compute_digest(bytes).map_err(ArtifactStoreError::InvalidDigest)?;
    ensure_session_dir(state.dir).map_err(|err| ArtifactStoreError::Backend(err.to_string()))?;
    let target = state.dir.join(digest.storage_file_name());
    match read_bounded_artifact_file(&target, state.max_bytes) {
        Ok(existing) if existing == bytes => {
            if !state.synced_digests.contains(&digest) {
                sync_dir_fn(state.dir)
                    .map_err(|err| ArtifactStoreError::Backend(err.to_string()))?;
                let _ = state.synced_digests.insert(digest.clone());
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

    let payload_u64 = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    let max_bytes_u64 = u64::try_from(state.max_bytes).unwrap_or(u64::MAX);
    let usage = check_artifact_store_admission(
        *state.stored_artifacts,
        *state.stored_total_bytes,
        payload_u64,
        max_bytes_u64,
        state.max_artifacts,
        state.max_total_bytes,
    )
    .map_err(|err| {
        map_artifact_admission_error(
            state.dir,
            state.max_bytes,
            state.max_artifacts,
            state.max_total_bytes,
            err,
            bytes.len(),
        )
    })?;

    let pid = state.temp_id.owner_id().get();
    let seq = state.temp_id.next_seq();
    let tmp_path = state.dir.join(format!(".tmp-{}-{pid}-{seq}", digest.storage_file_name()));
    let tmp_file =
        OpenOptions::new().write(true).create_new(true).open(&tmp_path).map_err(|err| {
            ArtifactStoreError::Backend(format!(
                "failed to create temp artifact `{}`: {err}",
                tmp_path.display()
            ))
        })?;
    FileArtifactStore::publish_temp_artifact_with(
        tmp_file,
        &tmp_path,
        &target,
        state.dir,
        bytes,
        &mut |file, data| file.write_all(data).and_then(|()| crate::sync_probe::sync_all(file)),
        &mut |src, dst| fs::rename(src, dst),
        sync_dir_fn,
    )
    .settle(
        usage,
        digest,
        state.stored_artifacts,
        state.stored_total_bytes,
        state.synced_digests,
    )
}

fn get_artifact_dyn(dir: &Path, max_bytes: usize, digest: &ArtifactDigest) -> ArtifactLookup {
    let target = dir.join(digest.storage_file_name());
    let bytes = match read_bounded_artifact_file(&target, max_bytes) {
        Ok(bytes) => bytes,
        Err(status) => return ArtifactLookup::Unavailable(status),
    };
    if digest.verify_bytes(&bytes) {
        ArtifactLookup::Available(bytes)
    } else {
        ArtifactLookup::Unavailable(ArtifactStatus::Invalid)
    }
}

impl<T: TempIdPort> FileArtifactStore<T> {
    /// Open or initialize a writable [`FileArtifactStore`] rooted at `dir`
    /// with default limits and an explicit [`TempIdPort`].
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when `dir` is invalid, cannot be created,
    /// or cannot be read and synced.
    pub fn open_with_temp_id(dir: impl AsRef<Path>, temp_id: T) -> Result<Self, StoreError> {
        Self::open_with_limits_and_temp_id(
            dir,
            FileArtifactStore::DEFAULT_MAX_ARTIFACT_BYTES,
            FileArtifactStore::DEFAULT_MAX_ARTIFACTS,
            FileArtifactStore::DEFAULT_MAX_TOTAL_BYTES,
            temp_id,
        )
    }

    /// Open or initialize a writable [`FileArtifactStore`] rooted at `dir` with
    /// explicit limits and an injected [`TempIdPort`].
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when `dir` is invalid, cannot be created,
    /// or cannot be read and synced.
    pub fn open_with_limits_and_temp_id(
        dir: impl AsRef<Path>,
        max_bytes: usize,
        max_artifacts: usize,
        max_total_bytes: u64,
        temp_id: T,
    ) -> Result<Self, StoreError> {
        let dir = dir.as_ref().to_path_buf();
        let (stored_artifacts, stored_total_bytes) =
            initialize_writable_artifact_dir(&dir, temp_id.owner_id().get())?;
        Ok(Self {
            dir,
            max_bytes,
            max_artifacts,
            max_total_bytes,
            stored_artifacts,
            stored_total_bytes,
            mode: ArtifactStoreAccessMode::ReadWrite,
            temp_id,
            synced_digests: BTreeSet::new(),
        })
    }
}

impl<T> FileArtifactStore<T> {
    /// Open a lock-free read-only [`FileArtifactStore`] rooted at `dir` with an
    /// explicit per-artifact read byte cap and [`TempIdPort`].
    #[inline]
    #[must_use]
    pub fn open_readonly_with_max_bytes_and_temp_id(
        dir: impl AsRef<Path>,
        max_bytes: usize,
        temp_id: T,
    ) -> Self {
        Self {
            dir: dir.as_ref().to_path_buf(),
            max_bytes,
            max_artifacts: FileArtifactStore::DEFAULT_MAX_ARTIFACTS,
            max_total_bytes: FileArtifactStore::DEFAULT_MAX_TOTAL_BYTES,
            stored_artifacts: 0,
            stored_total_bytes: 0,
            mode: ArtifactStoreAccessMode::ReadOnly,
            temp_id,
            synced_digests: BTreeSet::new(),
        }
    }

    /// Borrow the injected [`TempIdPort`].
    #[inline]
    #[must_use]
    pub const fn temp_id(&self) -> &T {
        &self.temp_id
    }

    /// Validate that the artifact root directory is either absent or a readable,
    /// traversable directory without mutating disk state.
    ///
    /// Absent directories return `Ok(())` so read-only inspection accepts a
    /// `Session` whose `artifacts` directory has not yet been initialized.
    /// Regular files, dangling links, non-directory entries, and unreadable or
    /// non-traversable directories fail closed with [`StoreError`].
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when the root path is empty, exists as a
    /// non-directory or dangling link, or cannot be read and traversed.
    pub fn check_directory_health(&self) -> Result<(), StoreError> {
        check_artifact_directory_health_path(&self.dir)
    }

    /// Borrow the root directory path holding content-addressed artifact files.
    #[inline]
    #[must_use]
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Return the exact on-disk path for the artifact identified by `digest`.
    ///
    /// Maps validated [`ArtifactDigest`] values to cross-platform portable
    /// filenames via [`ArtifactDigest::storage_file_name`] (`<32-hex>`,
    /// `fnv1a128_<32-hex>`, or `sha256_<64-hex>`), avoiding `:` path
    /// portability hazards across filesystems.
    #[inline]
    #[must_use]
    pub fn artifact_path(&self, digest: &ArtifactDigest) -> PathBuf {
        self.dir.join(digest.storage_file_name())
    }

    /// Return the configured maximum payload byte length.
    #[inline]
    #[must_use]
    pub const fn max_bytes(&self) -> usize {
        self.max_bytes
    }

    /// Return the configured maximum aggregate artifact file count.
    #[inline]
    #[must_use]
    pub const fn max_artifacts(&self) -> usize {
        self.max_artifacts
    }

    /// Return the configured maximum aggregate byte volume across all stored artifacts.
    #[inline]
    #[must_use]
    pub const fn max_total_bytes(&self) -> u64 {
        self.max_total_bytes
    }

    /// Return the tracked count of persisted entries in this artifact directory.
    #[inline]
    #[must_use]
    pub const fn stored_artifacts(&self) -> usize {
        self.stored_artifacts
    }

    /// Return the tracked aggregate byte volume across persisted files in this artifact directory.
    #[inline]
    #[must_use]
    pub const fn stored_total_bytes(&self) -> u64 {
        self.stored_total_bytes
    }

    /// Return `true` when this store was opened read-only.
    #[inline]
    #[must_use]
    pub const fn is_read_only(&self) -> bool {
        matches!(self.mode, ArtifactStoreAccessMode::ReadOnly)
    }

    #[cfg(test)]
    fn map_admission_error(&self, err: ArtifactAdmissionError, size: usize) -> ArtifactStoreError {
        map_artifact_admission_error(
            &self.dir,
            self.max_bytes,
            self.max_artifacts,
            self.max_total_bytes,
            err,
            size,
        )
    }
}

impl<T: TempIdPort> FileArtifactStore<T> {
    /// Store `bytes` durably under an explicitly algorithm-labeled
    /// [`ArtifactDigest`] using `algorithm`.
    ///
    /// # Errors
    ///
    /// Returns [`ArtifactStoreError`] when the store is read-only, `bytes`
    /// exceeds configured limits, or durable filesystem publication fails.
    pub fn put_with_algorithm(
        &mut self,
        algorithm: DigestAlgorithm,
        bytes: &[u8],
    ) -> Result<ArtifactDigest, ArtifactStoreError> {
        let compute_digest = match algorithm {
            DigestAlgorithm::Fnv1a128 => ArtifactDigest::fnv1a128_from_bytes,
            DigestAlgorithm::Sha256 => ArtifactDigest::sha256_from_bytes,
        };
        self.put_with_digest_and_sync_dir(bytes, compute_digest, &mut sync_dir)
    }

    /// Store `bytes` durably under an explicitly algorithm-labeled cryptographic
    /// SHA-256 [`ArtifactDigest`] (`sha256:<64-hex>`).
    ///
    /// # Errors
    ///
    /// Returns [`ArtifactStoreError`] when the store is read-only, `bytes`
    /// exceeds configured limits, or durable filesystem publication fails.
    pub fn put_sha256(&mut self, bytes: &[u8]) -> Result<ArtifactDigest, ArtifactStoreError> {
        self.put_with_algorithm(DigestAlgorithm::Sha256, bytes)
    }

    fn put_with_sync_dir(
        &mut self,
        bytes: &[u8],
        sync_dir_fn: &mut dyn FnMut(&Path) -> Result<(), StoreError>,
    ) -> Result<ArtifactDigest, ArtifactStoreError> {
        self.put_with_digest_and_sync_dir(bytes, ArtifactDigest::from_bytes, sync_dir_fn)
    }

    fn put_with_digest_and_sync_dir(
        &mut self,
        bytes: &[u8],
        compute_digest: fn(&[u8]) -> Result<ArtifactDigest, ArtifactDigestError>,
        sync_dir_fn: &mut dyn FnMut(&Path) -> Result<(), StoreError>,
    ) -> Result<ArtifactDigest, ArtifactStoreError> {
        put_artifact_dyn(
            &mut ArtifactPutState {
                dir: &self.dir,
                max_bytes: self.max_bytes,
                max_artifacts: self.max_artifacts,
                max_total_bytes: self.max_total_bytes,
                stored_artifacts: &mut self.stored_artifacts,
                stored_total_bytes: &mut self.stored_total_bytes,
                mode: self.mode,
                temp_id: &self.temp_id,
                synced_digests: &mut self.synced_digests,
            },
            bytes,
            compute_digest,
            sync_dir_fn,
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PidLiveness {
    Alive,
    Dead,
    Unknown,
}

fn parse_artifact_temp_file_name(file_name: &str) -> Option<u32> {
    let rest = file_name.strip_prefix(".tmp-")?;
    let (digest_part, after_digest) = rest.split_once('-')?;
    if ArtifactDigest::from_storage_file_name(digest_part).is_err() {
        return None;
    }
    let (pid_part, seq_part) = after_digest.split_once('-')?;
    if pid_part.is_empty()
        || !pid_part.bytes().all(|b| b.is_ascii_digit())
        || seq_part.is_empty()
        || !seq_part.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let pid = pid_part.parse::<u32>().ok()?;
    let _seq = seq_part.parse::<u64>().ok()?;
    (pid > 0).then_some(pid)
}

/// Classify the outcome of Unix `kill(pid, 0)`: `Ok(())` and `EPERM` indicate a live
/// process, `ESRCH` indicates a dead process, and any other error stays unknown.
#[cfg(unix)]
const fn liveness_from_signal_zero(sent: nix::Result<()>) -> PidLiveness {
    match sent {
        Ok(()) | Err(nix::errno::Errno::EPERM) => PidLiveness::Alive,
        Err(nix::errno::Errno::ESRCH) => PidLiveness::Dead,
        Err(_) => PidLiveness::Unknown,
    }
}

/// Without `/proc`, probe PID liveness directly via `kill(pid, 0)` so opening never
/// spawns or waits on an external helper process. Reject `0` and values above `i32::MAX`
/// because raw `kill` treats non-positive targets as process groups.
#[cfg(unix)]
fn probe_pid_liveness_with(pid: u32, self_pid: u32, proc_dir: &Path) -> PidLiveness {
    if pid == self_pid {
        return PidLiveness::Alive;
    }
    if proc_dir.is_dir() {
        return match fs::symlink_metadata(proc_dir.join(pid.to_string())) {
            Ok(_) => PidLiveness::Alive,
            Err(err) if err.kind() == io::ErrorKind::NotFound => PidLiveness::Dead,
            Err(_) => PidLiveness::Unknown,
        };
    }
    i32::try_from(pid).ok().filter(|raw| *raw > 0).map_or(PidLiveness::Unknown, |raw| {
        liveness_from_signal_zero(nix::sys::signal::kill(nix::unistd::Pid::from_raw(raw), None))
    })
}

#[cfg(unix)]
fn probe_pid_liveness(pid: u32, self_pid: u32) -> PidLiveness {
    probe_pid_liveness_with(pid, self_pid, Path::new("/proc"))
}

#[cfg(not(unix))]
fn probe_pid_liveness(pid: u32, self_pid: u32) -> PidLiveness {
    if pid == self_pid { PidLiveness::Alive } else { PidLiveness::Unknown }
}

fn open_artifact_read_dir(dir: &Path) -> Result<fs::ReadDir, StoreError> {
    fs::read_dir(dir).map_err(|err| io_store_error(StoreIoOp::ReadDirectory, &err))
}

fn map_read_dir_entry(entry: io::Result<fs::DirEntry>) -> io::Result<(OsString, PathBuf)> {
    entry.map(|dir_entry| (dir_entry.file_name(), dir_entry.path()))
}

fn sweep_stale_temp_entries_with(
    _dir: &Path,
    entries: &mut dyn Iterator<Item = io::Result<(OsString, PathBuf)>>,
    metadata_fn: &mut dyn FnMut(&Path) -> io::Result<fs::Metadata>,
    liveness_fn: &mut dyn FnMut(u32) -> PidLiveness,
    remove_fn: &mut dyn FnMut(&Path) -> io::Result<()>,
) -> Result<usize, StoreError> {
    let mut swept = 0usize;
    for entry in entries {
        let (file_name, path) =
            entry.map_err(|err| io_store_error(StoreIoOp::ReadDirectory, &err))?;
        let Some(name_str) = file_name.to_str() else {
            continue;
        };
        let Some(pid) = parse_artifact_temp_file_name(name_str) else {
            continue;
        };
        let meta = match metadata_fn(&path) {
            Ok(meta) => meta,
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(err) => return Err(io_store_error(StoreIoOp::InspectFile, &err)),
        };
        if !meta.file_type().is_file() {
            continue;
        }
        if liveness_fn(pid) != PidLiveness::Dead {
            continue;
        }
        match remove_fn(&path) {
            Ok(()) => swept = swept.saturating_add(1),
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(io_store_error(StoreIoOp::RemoveFile, &err)),
        }
    }
    Ok(swept)
}

fn symlink_metadata_path(path: &Path) -> io::Result<fs::Metadata> {
    fs::symlink_metadata(path)
}

fn sweep_stale_temp_files_with(
    dir: &Path,
    liveness_fn: &mut dyn FnMut(u32) -> PidLiveness,
    remove_fn: &mut dyn FnMut(&Path) -> io::Result<()>,
) -> Result<usize, StoreError> {
    let mut entries = open_artifact_read_dir(dir)?.map(map_read_dir_entry);
    sweep_stale_temp_entries_with(
        dir,
        &mut entries,
        &mut symlink_metadata_path,
        liveness_fn,
        remove_fn,
    )
}

fn sweep_stale_temp_files(dir: &Path, self_pid: u32) -> Result<usize, StoreError> {
    sweep_stale_temp_files_with(dir, &mut |pid| probe_pid_liveness(pid, self_pid), &mut remove_path)
}

fn scan_directory_entries_with(
    _dir: &Path,
    entries: &mut dyn Iterator<Item = io::Result<(OsString, PathBuf)>>,
    metadata_fn: &mut dyn FnMut(&Path) -> io::Result<fs::Metadata>,
) -> Result<(usize, u64), StoreError> {
    let mut file_count = 0usize;
    let mut total_bytes = 0u64;
    for entry in entries {
        let (_file_name, path) =
            entry.map_err(|err| io_store_error(StoreIoOp::ReadDirectory, &err))?;
        let meta = match metadata_fn(&path) {
            Ok(meta) => meta,
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(err) => return Err(io_store_error(StoreIoOp::InspectFile, &err)),
        };
        file_count = file_count.saturating_add(1);
        if meta.file_type().is_file() {
            total_bytes = total_bytes.saturating_add(meta.len());
        }
    }
    Ok((file_count, total_bytes))
}

fn scan_directory_usage(dir: &Path) -> Result<(usize, u64), StoreError> {
    let mut entries = open_artifact_read_dir(dir)?.map(map_read_dir_entry);
    scan_directory_entries_with(dir, &mut entries, &mut symlink_metadata_path)
}

impl<T: TempIdPort> ArtifactStore for FileArtifactStore<T> {
    fn put(&mut self, bytes: &[u8]) -> Result<ArtifactDigest, ArtifactStoreError> {
        self.put_with_sync_dir(bytes, &mut sync_dir)
    }

    fn get(&self, digest: &ArtifactDigest) -> ArtifactLookup {
        get_artifact_dyn(&self.dir, self.max_bytes, digest)
    }
}

#[cfg(test)]
#[path = "../../tests/unit/file_store/artifact.rs"]
mod tests;

#[cfg(test)]
#[path = "../../tests/property/file_store/artifact.rs"]
mod proptests;
