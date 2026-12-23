//! Exclusive file locking, atomic pair materialization, rollback, and directory durability.

use std::fs::{self, File, OpenOptions, TryLockError};
use std::io;
use std::path::{Path, PathBuf};

use crate::domain::{
    StoreIdentityTarget, StoreIoErrorKind, StoreIoOp, StoreKind, StorePathError, StoreRollbackPhase,
};
use crate::event_store::StoreError;
use crate::sync_probe::{Synced, truncate_and_sync_file, write_and_sync_file};

use super::platform::{
    DirAnchor, DirLockGuard, FileIdentityOutcome, PathIdentityCheck,
    classify_dir_and_file_identity, ensure_locked_file_still_at_path,
    finalize_published_locked_file_locked, locked_file_matches_path, locked_file_path_identity,
    sync_dir,
};
use super::snapshot::next_temp_path;

pub(super) fn append_file_bytes(
    file: &mut LockedFile,
    committed_len: &mut u64,
    poisoned: &mut bool,
    store_kind: StoreKind,
    line: &[u8],
) -> Result<(), StoreError> {
    match append_with_rollback(file.as_file_mut(), *committed_len, store_kind, |f| {
        write_and_sync_file(f, line)
    }) {
        Ok(()) => {
            *committed_len =
                committed_len.saturating_add(u64::try_from(line.len()).unwrap_or(u64::MAX));
            Ok(())
        }
        Err(AppendRollbackError::RolledBack(err)) => Err(err),
        Err(AppendRollbackError::Poisoned(err)) => {
            *poisoned = true;
            Err(err)
        }
    }
}

pub(super) fn io_store_error(op: StoreIoOp, err: &io::Error) -> StoreError {
    StoreError::Io { op, kind: StoreIoErrorKind::from_io_error_kind(err.kind()) }
}

pub(super) const MAX_LOCK_IDENTITY_ATTEMPTS: usize = 4;

pub(super) fn remove_owned_locked_file_for_check(
    check: Result<PathIdentityCheck, StoreError>,
    path: &Path,
    remove_fn: &mut dyn FnMut(&Path) -> io::Result<()>,
) -> Result<bool, StoreError> {
    match check {
        Ok(PathIdentityCheck::Matches) => match remove_fn(path) {
            Ok(()) => Ok(true),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(err) => Err(io_store_error(StoreIoOp::RemoveFile, &err)),
        },
        #[cfg(unix)]
        Ok(PathIdentityCheck::Missing) => Ok(false),
        #[cfg(unix)]
        Ok(PathIdentityCheck::Mismatch) => {
            Err(StoreError::IdentityLost(StoreIdentityTarget::LogFile))
        }
        Err(err) => Err(err),
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal helper coordinates held dir lock, anchor, paths, checks, and cleanup callback"
)]
fn verify_temp_locked_file_with_recovery_locked(
    dir_lock: &DirLockGuard<'_>,
    dir_anchor: &DirAnchor,
    parent_dir: &Path,
    file: &File,
    dir_check: Result<PathIdentityCheck, StoreError>,
    file_check: Result<PathIdentityCheck, StoreError>,
    tmp_path: &Path,
    remove_fn: &mut dyn FnMut(&Path) -> io::Result<()>,
) -> Result<(), StoreError> {
    match classify_dir_and_file_identity(dir_check, file_check, StoreIdentityTarget::TempFile) {
        FileIdentityOutcome::Matches => Ok(()),
        #[cfg(unix)]
        FileIdentityOutcome::Unowned(err) => Err(err),
        FileIdentityOutcome::MetadataError(primary) => {
            match remove_owned_locked_file_in_dir_locked(
                dir_lock, dir_anchor, parent_dir, file, tmp_path, remove_fn,
            ) {
                Ok(_) => Err(primary),
                Err(_) => Err(StoreError::RollbackFailed {
                    primary: Some(primary.kind()),
                    phase: StoreRollbackPhase::TempFileCleanup,
                }),
            }
        }
    }
}

#[cfg(all(test, unix))]
pub(super) fn verify_temp_locked_file_with_recovery(
    dir_anchor: &DirAnchor,
    parent_dir: &Path,
    file: &File,
    dir_check: Result<PathIdentityCheck, StoreError>,
    file_check: Result<PathIdentityCheck, StoreError>,
    tmp_path: &Path,
    remove_fn: &mut dyn FnMut(&Path) -> io::Result<()>,
) -> Result<(), StoreError> {
    let dir_lock = dir_anchor.lock_exclusive(parent_dir)?;
    verify_temp_locked_file_with_recovery_locked(
        &dir_lock, dir_anchor, parent_dir, file, dir_check, file_check, tmp_path, remove_fn,
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal helper coordinates held dir lock, anchor, paths, checks, and cleanup callback"
)]
fn remove_temp_after_link_locked(
    dir_lock: &DirLockGuard<'_>,
    dir_anchor: &DirAnchor,
    parent_dir: &Path,
    file: &File,
    dir_check: Result<PathIdentityCheck, StoreError>,
    file_check: Result<PathIdentityCheck, StoreError>,
    tmp_path: &Path,
    remove_fn: &mut dyn FnMut(&Path) -> io::Result<()>,
) -> Result<bool, StoreError> {
    let dir_meta_err = match dir_check {
        Ok(PathIdentityCheck::Matches) => None,
        #[cfg(unix)]
        Ok(PathIdentityCheck::Missing | PathIdentityCheck::Mismatch) => {
            return Err(StoreError::IdentityLost(StoreIdentityTarget::SessionDirectory));
        }
        Err(err) => Some(err),
    };
    let primary = if let Some(err) = dir_meta_err {
        err
    } else {
        match file_check {
            Ok(check) => return remove_owned_locked_file_for_check(Ok(check), tmp_path, remove_fn),
            Err(err) => err,
        }
    };
    match remove_owned_locked_file_in_dir_locked(
        dir_lock, dir_anchor, parent_dir, file, tmp_path, remove_fn,
    ) {
        Ok(_) => Err(primary),
        Err(_) => Err(StoreError::RollbackFailed {
            primary: Some(primary.kind()),
            phase: StoreRollbackPhase::TempFileCleanup,
        }),
    }
}

#[cfg(all(test, unix))]
pub(super) fn remove_temp_after_link_with_checks(
    dir_anchor: &DirAnchor,
    parent_dir: &Path,
    file: &File,
    dir_check: Result<PathIdentityCheck, StoreError>,
    file_check: Result<PathIdentityCheck, StoreError>,
    tmp_path: &Path,
    remove_fn: &mut dyn FnMut(&Path) -> io::Result<()>,
) -> Result<bool, StoreError> {
    let dir_lock = dir_anchor.lock_exclusive(parent_dir)?;
    remove_temp_after_link_locked(
        &dir_lock, dir_anchor, parent_dir, file, dir_check, file_check, tmp_path, remove_fn,
    )
}

pub(super) fn remove_owned_locked_file_with(
    file: &File,
    path: &Path,
    remove_fn: &mut dyn FnMut(&Path) -> io::Result<()>,
) -> Result<bool, StoreError> {
    remove_owned_locked_file_for_check(locked_file_path_identity(file, path), path, remove_fn)
}

pub(super) fn remove_owned_locked_file_in_dir_locked(
    _dir_lock: &DirLockGuard<'_>,
    dir_anchor: &DirAnchor,
    dir: &Path,
    file: &File,
    path: &Path,
    remove_fn: &mut dyn FnMut(&Path) -> io::Result<()>,
) -> Result<bool, StoreError> {
    dir_anchor.ensure_matches(dir)?;
    remove_owned_locked_file_with(file, path, remove_fn)
}

pub(super) fn remove_owned_locked_file_in_dir_with(
    dir_anchor: &DirAnchor,
    dir: &Path,
    file: &File,
    path: &Path,
    remove_fn: &mut dyn FnMut(&Path) -> io::Result<()>,
) -> Result<bool, StoreError> {
    let dir_lock = dir_anchor.lock_exclusive(dir)?;
    remove_owned_locked_file_in_dir_locked(&dir_lock, dir_anchor, dir, file, path, remove_fn)
}

pub(super) fn canonicalize_session_dir(dir: &Path) -> Result<PathBuf, StoreError> {
    fs::canonicalize(dir).map_err(|err| io_store_error(StoreIoOp::CanonicalizeDirectory, &err))
}

fn canonicalize_and_anchor_dir_with_dyn(
    dir: &Path,
    anchor_fn: &mut dyn FnMut(&Path) -> Result<DirAnchor, StoreError>,
) -> Result<(PathBuf, DirAnchor), StoreError> {
    let canonical_dir = canonicalize_session_dir(dir)?;
    let dir_anchor = anchor_fn(&canonical_dir)?;
    Ok((canonical_dir, dir_anchor))
}

#[cfg(all(test, unix))]
pub(super) fn canonicalize_and_anchor_dir_with<A>(
    dir: &Path,
    mut anchor_fn: A,
) -> Result<(PathBuf, DirAnchor), StoreError>
where
    A: FnMut(&Path) -> Result<DirAnchor, StoreError>,
{
    canonicalize_and_anchor_dir_with_dyn(dir, &mut anchor_fn)
}

pub(super) fn canonicalize_and_anchor_dir(dir: &Path) -> Result<(PathBuf, DirAnchor), StoreError> {
    canonicalize_and_anchor_dir_with_dyn(dir, &mut DirAnchor::open)
}

pub(super) fn remove_path(path: &Path) -> io::Result<()> {
    fs::remove_file(path)
}

pub(super) fn hard_link_path(src: &Path, dst: &Path) -> io::Result<()> {
    fs::hard_link(src, dst)
}

pub(super) fn remove_file_ignoring_not_found_with<R>(
    path: &Path,
    mut remove_fn: R,
) -> io::Result<()>
where
    R: FnMut(&Path) -> io::Result<()>,
{
    remove_file_ignoring_not_found_dyn(path, &mut remove_fn)
}

fn remove_file_ignoring_not_found_dyn(
    path: &Path,
    remove_fn: &mut dyn FnMut(&Path) -> io::Result<()>,
) -> io::Result<()> {
    match remove_fn(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

pub(super) const fn attach_cleanup_error(
    primary: StoreError,
    phase: StoreRollbackPhase,
) -> StoreError {
    StoreError::RollbackFailed { primary: Some(primary.kind()), phase }
}

pub(super) struct MaterializedLogPair {
    pub(super) event_file: LockedFile,
    pub(super) context_file: LockedFile,
    pub(super) created_event: bool,
    pub(super) created_context: bool,
}

impl MaterializedLogPair {
    pub(super) fn verify_identities(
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

    pub(super) fn rollback_created_with(
        &self,
        dir_anchor: &DirAnchor,
        dir: &Path,
        event_path: &Path,
        context_path: &Path,
        remove_fn: &mut dyn FnMut(&Path) -> io::Result<()>,
        sync_dir_fn: &mut dyn FnMut(&DirAnchor, &Path) -> Result<(), StoreError>,
    ) -> Result<(), StoreRollbackPhase> {
        if !self.created_event && !self.created_context {
            return Ok(());
        }
        let dir_lock =
            dir_anchor.lock_exclusive(dir).map_err(|_| StoreRollbackPhase::LockDirectory)?;
        let mut first_failure: Option<StoreRollbackPhase> = None;
        let mut unlinked_any = false;
        let classify_remove_err = |err: StoreError| match err {
            StoreError::IdentityLost(StoreIdentityTarget::SessionDirectory) => {
                StoreRollbackPhase::DirectoryIdentityCheck
            }
            _ => StoreRollbackPhase::LogRollback,
        };
        if self.created_event {
            match remove_owned_locked_file_in_dir_locked(
                &dir_lock,
                dir_anchor,
                dir,
                self.event_file.as_file(),
                event_path,
                remove_fn,
            ) {
                Ok(removed) => unlinked_any |= removed,
                Err(err) => first_failure = Some(classify_remove_err(err)),
            }
        }
        if self.created_context {
            match remove_owned_locked_file_in_dir_locked(
                &dir_lock,
                dir_anchor,
                dir,
                self.context_file.as_file(),
                context_path,
                remove_fn,
            ) {
                Ok(removed) => unlinked_any |= removed,
                Err(err) => {
                    let _ = first_failure.get_or_insert_with(|| classify_remove_err(err));
                }
            }
        }
        if unlinked_any && sync_dir_fn(dir_anchor, dir).is_err() {
            let _ = first_failure.get_or_insert(StoreRollbackPhase::DirectorySync);
        }
        match first_failure {
            None => Ok(()),
            Some(phase) => Err(phase),
        }
    }
}

pub(super) fn rollback_pair_error(
    pair: &MaterializedLogPair,
    dir_anchor: &DirAnchor,
    spec: &PairMaterializeSpec<'_>,
    primary: StoreError,
    remove_fn: &mut dyn FnMut(&Path) -> io::Result<()>,
    sync_dir_fn: &mut dyn FnMut(&DirAnchor, &Path) -> Result<(), StoreError>,
) -> StoreError {
    match pair.rollback_created_with(
        dir_anchor,
        spec.dir,
        spec.event_path,
        spec.context_path,
        remove_fn,
        sync_dir_fn,
    ) {
        Ok(()) => primary,
        Err(phase) => StoreError::RollbackFailed { primary: Some(primary.kind()), phase },
    }
}

pub(super) fn rollback_single_event_error(
    dir_anchor: &DirAnchor,
    dir: &Path,
    event_file: &File,
    event_path: &Path,
    primary: StoreError,
    remove_fn: &mut dyn FnMut(&Path) -> io::Result<()>,
    sync_dir_fn: &mut dyn FnMut(&DirAnchor, &Path) -> Result<(), StoreError>,
) -> StoreError {
    let Ok(_dir_lock) = dir_anchor.lock_exclusive(dir) else {
        return StoreError::RollbackFailed {
            primary: Some(primary.kind()),
            phase: StoreRollbackPhase::LockDirectory,
        };
    };
    if dir_anchor.ensure_matches(dir).is_err() {
        return StoreError::RollbackFailed {
            primary: Some(primary.kind()),
            phase: StoreRollbackPhase::DirectoryIdentityCheck,
        };
    }
    match remove_owned_locked_file_with(event_file, event_path, remove_fn) {
        Ok(true) => match sync_dir_fn(dir_anchor, dir) {
            Ok(()) => primary,
            Err(_) => StoreError::RollbackFailed {
                primary: Some(primary.kind()),
                phase: StoreRollbackPhase::DirectorySync,
            },
        },
        Ok(false) => primary,
        Err(_) => StoreError::RollbackFailed {
            primary: Some(primary.kind()),
            phase: StoreRollbackPhase::LogRollback,
        },
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal helper threads held DirLockGuard witness with anchor, path, and callbacks"
)]
pub(super) fn rollback_published_log_error_locked(
    _dir_lock: &DirLockGuard<'_>,
    dir_anchor: &DirAnchor,
    dir: &Path,
    file: &File,
    path: &Path,
    primary: StoreError,
    remove_fn: &mut dyn FnMut(&Path) -> io::Result<()>,
    sync_dir_fn: &mut dyn FnMut(&DirAnchor, &Path) -> Result<(), StoreError>,
) -> StoreError {
    if dir_anchor.ensure_matches(dir).is_err() {
        return StoreError::RollbackFailed {
            primary: Some(primary.kind()),
            phase: StoreRollbackPhase::DirectoryIdentityCheck,
        };
    }
    match remove_owned_locked_file_with(file, path, remove_fn) {
        Ok(true) => match sync_dir_fn(dir_anchor, dir) {
            Ok(()) => primary,
            Err(_) => StoreError::RollbackFailed {
                primary: Some(primary.kind()),
                phase: StoreRollbackPhase::DirectorySync,
            },
        },
        Ok(false) => primary,
        Err(_) => StoreError::RollbackFailed {
            primary: Some(primary.kind()),
            phase: StoreRollbackPhase::LogRollback,
        },
    }
}

#[cfg(all(test, unix))]
pub(super) fn rollback_published_log_error(
    dir_anchor: &DirAnchor,
    dir: &Path,
    file: &File,
    path: &Path,
    primary: StoreError,
    remove_fn: &mut dyn FnMut(&Path) -> io::Result<()>,
    sync_dir_fn: &mut dyn FnMut(&DirAnchor, &Path) -> Result<(), StoreError>,
) -> StoreError {
    let Ok(dir_lock) = dir_anchor.lock_exclusive(dir) else {
        return StoreError::RollbackFailed {
            primary: Some(primary.kind()),
            phase: StoreRollbackPhase::LockDirectory,
        };
    };
    rollback_published_log_error_locked(
        &dir_lock,
        dir_anchor,
        dir,
        file,
        path,
        primary,
        remove_fn,
        sync_dir_fn,
    )
}

pub(super) struct PairMaterializeSpec<'a> {
    pub(super) dir: &'a Path,
    pub(super) event_path: &'a Path,
    pub(super) context_path: &'a Path,
    pub(super) event_truncate_len: Option<u64>,
    pub(super) context_truncate_len: Option<u64>,
}

pub(super) struct PairMaterializeOps<S, T, R> {
    pub(super) sync_dir: S,
    pub(super) truncate: T,
    pub(super) remove: R,
}

pub(super) enum CreateLockedError {
    AlreadyExists(StoreError),
    Fatal(StoreError),
}

impl CreateLockedError {
    pub(super) fn into_store_error(self) -> StoreError {
        match self {
            Self::AlreadyExists(err) | Self::Fatal(err) => err,
        }
    }
}

#[derive(Debug)]
pub(super) struct LockedFile(pub(super) File);

impl LockedFile {
    pub(super) fn lock_ref(file: &File, _path: &Path) -> Result<(), StoreError> {
        file.try_lock().map_err(|err| match err {
            TryLockError::WouldBlock => StoreError::LockHeld,
            TryLockError::Error(io_err) => io_store_error(StoreIoOp::LockFile, &io_err),
        })
    }

    pub(super) fn lock(file: File, path: &Path) -> Result<Self, StoreError> {
        Self::lock_ref(&file, path)?;
        Ok(Self(file))
    }

    pub(super) fn try_open_existing_locked_in_dir_with_hook(
        dir_anchor: &DirAnchor,
        parent_dir: &Path,
        path: &Path,
        before_lock: &mut dyn FnMut(),
    ) -> Result<Option<Self>, StoreError> {
        for _ in 0..MAX_LOCK_IDENTITY_ATTEMPTS {
            dir_anchor.ensure_matches(parent_dir)?;
            let file = match OpenOptions::new().read(true).append(true).open(path) {
                Ok(file) => file,
                Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
                Err(err) => return Err(io_store_error(StoreIoOp::OpenFile, &err)),
            };
            before_lock();
            let locked = Self::lock(file, path)?;
            dir_anchor.ensure_matches(parent_dir)?;
            if locked_file_matches_path(locked.as_file(), path)? {
                // A killed writer may have left bytes that only the page cache holds.
                // Replay treats every line it reads as durable, so make that true first.
                crate::sync_probe::sync_data(locked.as_file())
                    .map_err(|err| io_store_error(StoreIoOp::SyncFile, &err))?;
                return Ok(Some(locked));
            }
            drop(locked);
        }
        Err(StoreError::IdentityLost(StoreIdentityTarget::LogFile))
    }

    #[cfg(test)]
    pub(super) fn try_open_existing_locked_with_hook<F>(
        path: &Path,
        mut before_lock: F,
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
            &mut before_lock,
        )
    }

    pub(super) fn create_new_locked_in_dir_result_with_ops(
        dir_anchor: &DirAnchor,
        parent_dir: &Path,
        path: &Path,
        before_publish: &mut dyn FnMut(&Path),
        lock_fn: &mut dyn FnMut(&File, &Path) -> Result<(), StoreError>,
        link_fn: &mut dyn FnMut(&Path, &Path) -> io::Result<()>,
        remove_fn: &mut dyn FnMut(&Path) -> io::Result<()>,
    ) -> Result<Self, CreateLockedError> {
        dir_anchor.ensure_matches(parent_dir).map_err(CreateLockedError::Fatal)?;
        let file_name = path.file_name().and_then(|name| name.to_str()).unwrap_or("session_log");
        let tmp_path = next_temp_path(parent_dir, file_name);
        let file =
            OpenOptions::new().create_new(true).read(true).append(true).open(&tmp_path).map_err(
                |err| CreateLockedError::Fatal(io_store_error(StoreIoOp::OpenFile, &err)),
            )?;
        if let Err(err) = lock_fn(&file, path) {
            let err = match remove_owned_locked_file_in_dir_with(
                dir_anchor, parent_dir, &file, &tmp_path, remove_fn,
            ) {
                Ok(_) => err,
                Err(cleanup_err) => StoreError::RollbackFailed {
                    primary: Some(err.kind()),
                    phase: match cleanup_err {
                        StoreError::Io { op: StoreIoOp::LockDirectory, .. } => {
                            StoreRollbackPhase::LockDirectory
                        }
                        StoreError::IdentityLost(StoreIdentityTarget::SessionDirectory) => {
                            StoreRollbackPhase::DirectoryIdentityCheck
                        }
                        _ => StoreRollbackPhase::TempFileCleanup,
                    },
                },
            };
            return Err(CreateLockedError::Fatal(err));
        }
        let locked = Self(file);
        before_publish(&tmp_path);
        let dir_lock = dir_anchor.lock_exclusive(parent_dir).map_err(CreateLockedError::Fatal)?;
        verify_temp_locked_file_with_recovery_locked(
            &dir_lock,
            dir_anchor,
            parent_dir,
            locked.as_file(),
            dir_anchor.check_path(parent_dir),
            locked_file_path_identity(locked.as_file(), &tmp_path),
            &tmp_path,
            remove_fn,
        )
        .map_err(CreateLockedError::Fatal)?;
        let link_res = link_fn(&tmp_path, path);
        let unlink_res = remove_temp_after_link_locked(
            &dir_lock,
            dir_anchor,
            parent_dir,
            locked.as_file(),
            dir_anchor.check_path(parent_dir),
            locked_file_path_identity(locked.as_file(), &tmp_path),
            &tmp_path,
            remove_fn,
        );
        Self::finish_created_locked_file_locked(
            &dir_lock, dir_anchor, parent_dir, locked, path, link_res, unlink_res, remove_fn,
        )
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "internal helper threads directory lock guard, anchor, paths, and link/unlink outcomes"
    )]
    fn finish_created_locked_file_locked(
        dir_lock: &DirLockGuard<'_>,
        dir_anchor: &DirAnchor,
        parent_dir: &Path,
        locked: Self,
        path: &Path,
        link_res: io::Result<()>,
        unlink_res: Result<bool, StoreError>,
        remove_fn: &mut dyn FnMut(&Path) -> io::Result<()>,
    ) -> Result<Self, CreateLockedError> {
        match (link_res, unlink_res) {
            (Ok(()), Ok(_)) => {
                let dir_check = dir_anchor.check_path(parent_dir);
                let file_check = locked_file_path_identity(locked.as_file(), path);
                let mut sync_fn = DirAnchor::sync_all;
                finalize_published_locked_file_locked(
                    dir_lock,
                    dir_anchor,
                    parent_dir,
                    locked,
                    dir_check,
                    file_check,
                    path,
                    remove_fn,
                    &mut sync_fn,
                )
                .map_err(CreateLockedError::Fatal)
            }
            (Ok(()), Err(unlink_err)) => {
                let mut sync_fn = DirAnchor::sync_all;
                Err(CreateLockedError::Fatal(rollback_published_log_error_locked(
                    dir_lock,
                    dir_anchor,
                    parent_dir,
                    locked.as_file(),
                    path,
                    unlink_err,
                    remove_fn,
                    &mut sync_fn,
                )))
            }
            (Err(link_err), Ok(removed_tmp)) => {
                let err = io_store_error(StoreIoOp::LinkFile, &link_err);
                if link_err.kind() == io::ErrorKind::AlreadyExists {
                    if !removed_tmp {
                        return Err(CreateLockedError::Fatal(StoreError::IdentityLost(
                            StoreIdentityTarget::TempFile,
                        )));
                    }
                    dir_anchor.ensure_matches(parent_dir).map_err(CreateLockedError::Fatal)?;
                    Err(CreateLockedError::AlreadyExists(err))
                } else {
                    Err(CreateLockedError::Fatal(err))
                }
            }
            (Err(link_err), Err(_unlink_err)) => {
                let err = io_store_error(StoreIoOp::LinkFile, &link_err);
                Err(CreateLockedError::Fatal(StoreError::RollbackFailed {
                    primary: Some(err.kind()),
                    phase: StoreRollbackPhase::TempFileCleanup,
                }))
            }
        }
    }

    #[cfg(test)]
    pub(super) fn create_new_locked_result_with_ops<F, L, H, R>(
        path: &Path,
        mut before_publish: F,
        mut lock_fn: L,
        mut link_fn: H,
        mut remove_fn: R,
    ) -> Result<Self, CreateLockedError>
    where
        F: FnMut(&Path),
        L: FnMut(&File, &Path) -> Result<(), StoreError>,
        H: FnMut(&Path, &Path) -> io::Result<()>,
        R: FnMut(&Path) -> io::Result<()>,
    {
        let parent_dir = parent_dir_or_dot(path);
        let dir_anchor = DirAnchor::open(parent_dir).map_err(CreateLockedError::Fatal)?;
        Self::create_new_locked_in_dir_result_with_ops(
            &dir_anchor,
            parent_dir,
            path,
            &mut before_publish,
            &mut lock_fn,
            &mut link_fn,
            &mut remove_fn,
        )
    }

    #[cfg(test)]
    pub(super) fn create_new_locked_with_ops<F, L, R>(
        path: &Path,
        before_publish: F,
        lock_fn: L,
        remove_fn: R,
    ) -> Result<Self, StoreError>
    where
        F: FnMut(&Path),
        L: FnMut(&File, &Path) -> Result<(), StoreError>,
        R: FnMut(&Path) -> io::Result<()>,
    {
        Self::create_new_locked_result_with_ops(
            path,
            before_publish,
            lock_fn,
            hard_link_path,
            remove_fn,
        )
        .map_err(CreateLockedError::into_store_error)
    }

    #[cfg(test)]
    pub(super) fn create_new_locked_with_hook<F>(
        path: &Path,
        before_publish: F,
    ) -> Result<Self, StoreError>
    where
        F: FnMut(&Path),
    {
        Self::create_new_locked_with_ops(path, before_publish, Self::lock_ref, remove_path)
    }

    pub(super) fn create_new_locked_in_dir(
        dir_anchor: &DirAnchor,
        parent_dir: &Path,
        path: &Path,
    ) -> Result<Self, StoreError> {
        Self::create_new_locked_in_dir_result_with_ops(
            dir_anchor,
            parent_dir,
            path,
            &mut |_| {},
            &mut Self::lock_ref,
            &mut hard_link_path,
            &mut remove_path,
        )
        .map_err(CreateLockedError::into_store_error)
    }

    #[cfg(test)]
    pub(super) fn create_new_locked(path: &Path) -> Result<Self, StoreError> {
        Self::create_new_locked_with_hook(path, |_| {})
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "internal helper threads anchor, paths, and injectable filesystem ops cleanly"
    )]
    fn open_or_create_locked_in_dir_with_ops_dyn(
        dir_anchor: &DirAnchor,
        parent_dir: &Path,
        path: &Path,
        before_lock: &mut dyn FnMut(),
        before_publish: &mut dyn FnMut(&Path),
        lock_fn: &mut dyn FnMut(&File, &Path) -> Result<(), StoreError>,
        link_fn: &mut dyn FnMut(&Path, &Path) -> io::Result<()>,
        remove_fn: &mut dyn FnMut(&Path) -> io::Result<()>,
    ) -> Result<Self, StoreError> {
        if let Some(existing) = Self::try_open_existing_locked_in_dir_with_hook(
            dir_anchor,
            parent_dir,
            path,
            before_lock,
        )? {
            return Ok(existing);
        }
        match Self::create_new_locked_in_dir_result_with_ops(
            dir_anchor,
            parent_dir,
            path,
            before_publish,
            lock_fn,
            link_fn,
            remove_fn,
        ) {
            Ok(created) => Ok(created),
            Err(CreateLockedError::AlreadyExists(create_err)) => {
                Self::try_open_existing_locked_in_dir_with_hook(
                    dir_anchor,
                    parent_dir,
                    path,
                    before_lock,
                )?
                .ok_or(create_err)
            }
            Err(CreateLockedError::Fatal(create_err)) => Err(create_err),
        }
    }

    pub(super) fn open_or_create_locked_in_dir(
        dir_anchor: &DirAnchor,
        parent_dir: &Path,
        path: &Path,
    ) -> Result<Self, StoreError> {
        Self::open_or_create_locked_in_dir_with_ops_dyn(
            dir_anchor,
            parent_dir,
            path,
            &mut || {},
            &mut |_| {},
            &mut Self::lock_ref,
            &mut hard_link_path,
            &mut remove_path,
        )
    }

    #[cfg(test)]
    fn open_or_create_locked_with_ops_dyn(
        path: &Path,
        before_lock: &mut dyn FnMut(),
        before_publish: &mut dyn FnMut(&Path),
        lock_fn: &mut dyn FnMut(&File, &Path) -> Result<(), StoreError>,
        link_fn: &mut dyn FnMut(&Path, &Path) -> io::Result<()>,
        remove_fn: &mut dyn FnMut(&Path) -> io::Result<()>,
    ) -> Result<Self, StoreError> {
        let parent_dir = parent_dir_or_dot(path);
        let dir_anchor = DirAnchor::open(parent_dir)?;
        Self::open_or_create_locked_in_dir_with_ops_dyn(
            &dir_anchor,
            parent_dir,
            path,
            before_lock,
            before_publish,
            lock_fn,
            link_fn,
            remove_fn,
        )
    }

    #[cfg(test)]
    pub(super) fn open_or_create_locked_with_ops<L, P, K, H, R>(
        path: &Path,
        mut before_lock: L,
        mut before_publish: P,
        mut lock_fn: K,
        mut link_fn: H,
        mut remove_fn: R,
    ) -> Result<Self, StoreError>
    where
        L: FnMut(),
        P: FnMut(&Path),
        K: FnMut(&File, &Path) -> Result<(), StoreError>,
        H: FnMut(&Path, &Path) -> io::Result<()>,
        R: FnMut(&Path) -> io::Result<()>,
    {
        Self::open_or_create_locked_with_ops_dyn(
            path,
            &mut before_lock,
            &mut before_publish,
            &mut lock_fn,
            &mut link_fn,
            &mut remove_fn,
        )
    }

    #[cfg(test)]
    pub(super) fn open_or_create_locked_with_hooks<L, P>(
        path: &Path,
        before_lock: L,
        before_publish: P,
    ) -> Result<Self, StoreError>
    where
        L: FnMut(),
        P: FnMut(&Path),
    {
        Self::open_or_create_locked_with_ops(
            path,
            before_lock,
            before_publish,
            Self::lock_ref,
            hard_link_path,
            remove_path,
        )
    }

    #[cfg(test)]
    pub(super) fn open_or_create_locked_with_hook<F>(
        path: &Path,
        before_publish: F,
    ) -> Result<Self, StoreError>
    where
        F: FnMut(&Path),
    {
        Self::open_or_create_locked_with_hooks(path, || {}, before_publish)
    }

    fn repair_pair_torn_tails_with_ops_dyn(
        pair: &mut MaterializedLogPair,
        spec: &PairMaterializeSpec<'_>,
        dir_anchor: &DirAnchor,
        sync_dir: &mut dyn FnMut(&DirAnchor, &Path) -> Result<(), StoreError>,
        truncate: &mut dyn FnMut(&mut File, u64) -> io::Result<Synced>,
        remove: &mut dyn FnMut(&Path) -> io::Result<()>,
    ) -> Result<(), StoreError> {
        if (spec.event_truncate_len.is_some() || spec.context_truncate_len.is_some())
            && let Err(err) =
                pair.verify_identities(dir_anchor, spec.dir, spec.event_path, spec.context_path)
        {
            return Err(rollback_pair_error(pair, dir_anchor, spec, err, remove, sync_dir));
        }
        if let Some(len) = spec.event_truncate_len {
            match truncate(pair.event_file.as_file_mut(), len) {
                Ok(Synced { .. }) => {}
                Err(err) => {
                    let primary = io_store_error(StoreIoOp::TruncateFile, &err);
                    return Err(rollback_pair_error(
                        pair, dir_anchor, spec, primary, remove, sync_dir,
                    ));
                }
            }
        }
        if let Some(len) = spec.context_truncate_len {
            if spec.event_truncate_len.is_some()
                && let Err(err) =
                    pair.verify_identities(dir_anchor, spec.dir, spec.event_path, spec.context_path)
            {
                return Err(rollback_pair_error(pair, dir_anchor, spec, err, remove, sync_dir));
            }
            match truncate(pair.context_file.as_file_mut(), len) {
                Ok(Synced { .. }) => {}
                Err(err) => {
                    let primary = io_store_error(StoreIoOp::TruncateFile, &err);
                    return Err(rollback_pair_error(
                        pair, dir_anchor, spec, primary, remove, sync_dir,
                    ));
                }
            }
        }
        Ok(())
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "internal helper coordinates pair materialization and injectable durability hooks"
    )]
    pub(super) fn materialize_and_repair_pair_with_ops_dyn(
        spec: &PairMaterializeSpec<'_>,
        dir_anchor: &DirAnchor,
        event_existing: Option<Self>,
        context_existing: Option<Self>,
        before_context_create: &mut dyn FnMut(&Path),
        sync_dir: &mut dyn FnMut(&DirAnchor, &Path) -> Result<(), StoreError>,
        truncate: &mut dyn FnMut(&mut File, u64) -> io::Result<Synced>,
        remove: &mut dyn FnMut(&Path) -> io::Result<()>,
    ) -> Result<MaterializedLogPair, StoreError> {
        let created_event = event_existing.is_none();
        let created_context = context_existing.is_none();
        let event_file = match event_existing {
            Some(file) => file,
            None => Self::create_new_locked_in_dir(dir_anchor, spec.dir, spec.event_path)?,
        };
        before_context_create(spec.dir);
        let context_file = match context_existing {
            Some(file) => file,
            None => match Self::create_new_locked_in_dir(dir_anchor, spec.dir, spec.context_path) {
                Ok(locked) => locked,
                Err(err) => {
                    return Err(if created_event {
                        rollback_single_event_error(
                            dir_anchor,
                            spec.dir,
                            event_file.as_file(),
                            spec.event_path,
                            err,
                            remove,
                            sync_dir,
                        )
                    } else {
                        err
                    });
                }
            },
        };
        let mut pair =
            MaterializedLogPair { event_file, context_file, created_event, created_context };
        if let Err(err) = sync_dir(dir_anchor, spec.dir) {
            return Err(rollback_pair_error(&pair, dir_anchor, spec, err, remove, sync_dir));
        }
        Self::repair_pair_torn_tails_with_ops_dyn(
            &mut pair, spec, dir_anchor, sync_dir, truncate, remove,
        )?;
        if let Err(err) =
            pair.verify_identities(dir_anchor, spec.dir, spec.event_path, spec.context_path)
        {
            return Err(rollback_pair_error(&pair, dir_anchor, spec, err, remove, sync_dir));
        }
        Ok(pair)
    }

    pub(super) const fn as_file(&self) -> &File {
        &self.0
    }

    pub(super) const fn as_file_mut(&mut self) -> &mut File {
        &mut self.0
    }
}

impl Drop for LockedFile {
    fn drop(&mut self) {
        drop(self.0.unlock());
    }
}

pub(super) fn parent_dir_or_dot(path: &Path) -> &Path {
    path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."))
}

pub(super) fn collect_missing_dir_chain(dir: &Path) -> (Vec<PathBuf>, PathBuf) {
    let mut missing = Vec::new();
    let mut current = dir.to_path_buf();
    while !current.exists() {
        missing.push(current.clone());
        match current.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => current = parent.to_path_buf(),
            _ => return (missing, PathBuf::from(".")),
        }
    }
    (missing, current)
}

fn ensure_dir_durable_with_dyn(
    dir: &Path,
    sync_fn: &mut dyn FnMut(&Path) -> Result<(), StoreError>,
) -> Result<(), StoreError> {
    if dir.as_os_str().is_empty() {
        return Err(StoreError::InvalidPath(StorePathError::EmptyPath));
    }
    let (missing_chain, existing_parent) = collect_missing_dir_chain(dir);
    fs::create_dir_all(dir).map_err(|err| io_store_error(StoreIoOp::CreateDirectory, &err))?;
    if !missing_chain.is_empty() {
        for created in &missing_chain {
            sync_fn(created)?;
        }
        sync_fn(&existing_parent)?;
    }
    Ok(())
}

pub(super) fn ensure_dir_durable_with<F>(dir: &Path, mut sync_fn: F) -> Result<(), StoreError>
where
    F: FnMut(&Path) -> Result<(), StoreError>,
{
    ensure_dir_durable_with_dyn(dir, &mut sync_fn)
}

pub(super) fn ensure_session_dir(dir: &Path) -> Result<(), StoreError> {
    ensure_dir_durable_with_dyn(dir, &mut sync_dir)
}

pub(super) fn ensure_existing_session_dir(dir: &Path) -> Result<(), StoreError> {
    if dir.as_os_str().is_empty() {
        return Err(StoreError::InvalidPath(StorePathError::EmptyPath));
    }
    if !dir.is_dir() {
        return Err(StoreError::InvalidPath(StorePathError::DirectoryMissingOrInvalid));
    }
    Ok(())
}

pub(super) enum AppendRollbackError {
    RolledBack(StoreError),
    Poisoned(StoreError),
}

fn append_with_rollback_dyn(
    file: &mut File,
    prev_len: u64,
    store_kind: StoreKind,
    write_op: &mut dyn FnMut(&mut File) -> io::Result<Synced>,
) -> Result<(), AppendRollbackError> {
    match write_op(file) {
        Ok(Synced { .. }) => Ok(()),
        Err(write_err) => {
            let original = io_store_error(StoreIoOp::WriteFile, &write_err);
            match truncate_and_sync_file(file, prev_len) {
                Ok(Synced { .. }) => Err(AppendRollbackError::RolledBack(original)),
                Err(_) => Err(AppendRollbackError::Poisoned(StoreError::Poisoned(store_kind))),
            }
        }
    }
}

pub(super) fn append_with_rollback(
    file: &mut File,
    prev_len: u64,
    store_kind: StoreKind,
    mut write_op: impl FnMut(&mut File) -> io::Result<Synced>,
) -> Result<(), AppendRollbackError> {
    append_with_rollback_dyn(file, prev_len, store_kind, &mut write_op)
}
