//! Platform-specific file/directory identity verification and fsync shims.

use std::fs::{self, File};
use std::io;
use std::path::Path;

use crate::domain::{StoreIdentityTarget, StoreIoOp};
use crate::event_store::StoreError;

use super::locking::{LockedFile, io_store_error, rollback_published_log_error_locked};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PathIdentityCheck {
    Matches,
    #[cfg(unix)]
    Missing,
    #[cfg(unix)]
    Mismatch,
}

#[cfg(unix)]
pub(super) fn locked_file_identity_check(
    fd_meta: io::Result<fs::Metadata>,
    path_meta: io::Result<fs::Metadata>,
    _path: &Path,
) -> Result<PathIdentityCheck, StoreError> {
    use std::os::unix::fs::MetadataExt as _;

    let fd_meta = fd_meta.map_err(|err| io_store_error(StoreIoOp::InspectFile, &err))?;
    match path_meta {
        Ok(path_meta) => {
            if (fd_meta.dev(), fd_meta.ino()) == (path_meta.dev(), path_meta.ino()) {
                Ok(PathIdentityCheck::Matches)
            } else {
                Ok(PathIdentityCheck::Mismatch)
            }
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(PathIdentityCheck::Missing),
        Err(err) => Err(io_store_error(StoreIoOp::InspectFile, &err)),
    }
}

#[cfg(unix)]
pub(super) fn locked_file_path_identity(
    file: &File,
    path: &Path,
) -> Result<PathIdentityCheck, StoreError> {
    locked_file_identity_check(file.metadata(), fs::symlink_metadata(path), path)
}

#[cfg(not(unix))]
pub(super) const fn locked_file_path_identity(
    _file: &File,
    _path: &Path,
) -> Result<PathIdentityCheck, StoreError> {
    Ok(PathIdentityCheck::Matches)
}

pub(super) fn locked_file_matches_path(file: &File, path: &Path) -> Result<bool, StoreError> {
    locked_file_path_identity(file, path).map(|identity| identity == PathIdentityCheck::Matches)
}

pub(super) enum FileIdentityOutcome {
    Matches,
    #[cfg(unix)]
    Unowned(StoreError),
    MetadataError(StoreError),
}

#[cfg(unix)]
pub(super) fn classify_dir_and_file_identity(
    dir_check: Result<PathIdentityCheck, StoreError>,
    file_check: Result<PathIdentityCheck, StoreError>,
    target: StoreIdentityTarget,
) -> FileIdentityOutcome {
    match dir_check {
        Ok(PathIdentityCheck::Matches) => {}
        Ok(PathIdentityCheck::Missing | PathIdentityCheck::Mismatch) => {
            return FileIdentityOutcome::Unowned(StoreError::IdentityLost(
                StoreIdentityTarget::SessionDirectory,
            ));
        }
        Err(err) => return FileIdentityOutcome::MetadataError(err),
    }
    match file_check {
        Ok(PathIdentityCheck::Matches) => FileIdentityOutcome::Matches,
        Ok(PathIdentityCheck::Missing | PathIdentityCheck::Mismatch) => {
            FileIdentityOutcome::Unowned(StoreError::IdentityLost(target))
        }
        Err(err) => FileIdentityOutcome::MetadataError(err),
    }
}

#[cfg(not(unix))]
pub(super) fn classify_dir_and_file_identity(
    dir_check: Result<PathIdentityCheck, StoreError>,
    file_check: Result<PathIdentityCheck, StoreError>,
    _target: StoreIdentityTarget,
) -> FileIdentityOutcome {
    match dir_check {
        Ok(PathIdentityCheck::Matches) => {}
        Err(err) => return FileIdentityOutcome::MetadataError(err),
    }
    match file_check {
        Ok(PathIdentityCheck::Matches) => FileIdentityOutcome::Matches,
        Err(err) => FileIdentityOutcome::MetadataError(err),
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal helper coordinates held dir lock, anchor, paths, checks, and rollback callbacks"
)]
pub(super) fn finalize_published_locked_file_locked(
    dir_lock: &DirLockGuard<'_>,
    dir_anchor: &DirAnchor,
    parent_dir: &Path,
    locked: LockedFile,
    dir_check: Result<PathIdentityCheck, StoreError>,
    file_check: Result<PathIdentityCheck, StoreError>,
    path: &Path,
    remove_fn: &mut dyn FnMut(&Path) -> io::Result<()>,
    sync_dir_fn: &mut dyn FnMut(&DirAnchor, &Path) -> Result<(), StoreError>,
) -> Result<LockedFile, StoreError> {
    match classify_dir_and_file_identity(dir_check, file_check, StoreIdentityTarget::LogFile) {
        FileIdentityOutcome::Matches => Ok(locked),
        #[cfg(unix)]
        FileIdentityOutcome::Unowned(err) => Err(err),
        FileIdentityOutcome::MetadataError(err) => Err(rollback_published_log_error_locked(
            dir_lock,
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

#[cfg(all(test, unix))]
#[expect(
    clippy::too_many_arguments,
    reason = "test wrapper acquires DirLockGuard before delegating to locked helper"
)]
pub(super) fn finalize_published_locked_file_with(
    dir_anchor: &DirAnchor,
    parent_dir: &Path,
    locked: LockedFile,
    dir_check: Result<PathIdentityCheck, StoreError>,
    file_check: Result<PathIdentityCheck, StoreError>,
    path: &Path,
    remove_fn: &mut dyn FnMut(&Path) -> io::Result<()>,
    sync_dir_fn: &mut dyn FnMut(&DirAnchor, &Path) -> Result<(), StoreError>,
) -> Result<LockedFile, StoreError> {
    let dir_lock = dir_anchor.lock_exclusive(parent_dir)?;
    finalize_published_locked_file_locked(
        &dir_lock,
        dir_anchor,
        parent_dir,
        locked,
        dir_check,
        file_check,
        path,
        remove_fn,
        sync_dir_fn,
    )
}

#[cfg(unix)]
pub(super) fn ensure_locked_file_still_at_path_for_check(
    check: Result<PathIdentityCheck, StoreError>,
    _path: &Path,
) -> Result<(), StoreError> {
    match check {
        Ok(PathIdentityCheck::Matches) => Ok(()),
        Ok(PathIdentityCheck::Missing | PathIdentityCheck::Mismatch) => {
            Err(StoreError::IdentityLost(StoreIdentityTarget::LogFile))
        }
        Err(err) => Err(err),
    }
}

#[cfg(unix)]
pub(super) fn ensure_locked_file_still_at_path(file: &File, path: &Path) -> Result<(), StoreError> {
    ensure_locked_file_still_at_path_for_check(locked_file_path_identity(file, path), path)
}

#[cfg(not(unix))]
pub(super) const fn ensure_locked_file_still_at_path(
    _file: &File,
    _path: &Path,
) -> Result<(), StoreError> {
    Ok(())
}

#[cfg(unix)]
pub(super) fn ensure_dir_identity_matches(
    check: Result<PathIdentityCheck, StoreError>,
    _dir: &Path,
) -> Result<(), StoreError> {
    match check {
        Ok(PathIdentityCheck::Matches) => Ok(()),
        Ok(PathIdentityCheck::Missing | PathIdentityCheck::Mismatch) => {
            Err(StoreError::IdentityLost(StoreIdentityTarget::SessionDirectory))
        }
        Err(err) => Err(err),
    }
}

#[cfg(unix)]
pub(super) fn dir_identity_check(
    expected: (u64, u64),
    path_meta: io::Result<fs::Metadata>,
    _dir: &Path,
) -> Result<PathIdentityCheck, StoreError> {
    use std::os::unix::fs::MetadataExt as _;

    match path_meta {
        Ok(meta) if (meta.dev(), meta.ino()) == expected => Ok(PathIdentityCheck::Matches),
        Ok(_) => Ok(PathIdentityCheck::Mismatch),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(PathIdentityCheck::Missing),
        Err(err) => Err(io_store_error(StoreIoOp::InspectDirectory, &err)),
    }
}

#[cfg(unix)]
pub(super) struct DirLockGuard<'a> {
    handle: &'a File,
}

#[cfg(unix)]
impl Drop for DirLockGuard<'_> {
    fn drop(&mut self) {
        drop(self.handle.unlock());
    }
}

#[cfg(not(unix))]
pub(super) struct DirLockGuard<'a> {
    _marker: core::marker::PhantomData<&'a ()>,
}

#[cfg(unix)]
#[derive(Debug)]
pub(super) struct DirAnchor {
    handle: File,
    dev: u64,
    ino: u64,
    #[cfg(test)]
    fail_next_lock: std::sync::atomic::AtomicBool,
}

#[cfg(unix)]
impl DirAnchor {
    fn open_with_dyn<'a>(
        dir: &'a Path,
        open_fn: &mut dyn FnMut(&'a Path) -> io::Result<File>,
        meta_fn: &mut dyn FnMut(&File) -> io::Result<fs::Metadata>,
    ) -> Result<Self, StoreError> {
        use std::os::unix::fs::MetadataExt as _;

        let handle = open_fn(dir).map_err(|err| io_store_error(StoreIoOp::OpenDirectory, &err))?;
        let meta =
            meta_fn(&handle).map_err(|err| io_store_error(StoreIoOp::InspectDirectory, &err))?;
        Ok(Self {
            handle,
            dev: meta.dev(),
            ino: meta.ino(),
            #[cfg(test)]
            fail_next_lock: std::sync::atomic::AtomicBool::new(false),
        })
    }

    #[cfg(test)]
    pub(super) fn arm_lock_error(&self) {
        self.fail_next_lock.store(true, std::sync::atomic::Ordering::Release);
    }

    #[cfg(test)]
    pub(super) fn open_with<'a, O, M>(
        dir: &'a Path,
        mut open_fn: O,
        mut meta_fn: M,
    ) -> Result<Self, StoreError>
    where
        O: FnMut(&'a Path) -> io::Result<File>,
        M: FnMut(&File) -> io::Result<fs::Metadata>,
    {
        Self::open_with_dyn(dir, &mut open_fn, &mut meta_fn)
    }

    pub(super) fn open(dir: &Path) -> Result<Self, StoreError> {
        Self::open_with_dyn(dir, &mut |p| File::open(p), &mut File::metadata)
    }

    fn lock_exclusive_with_dyn(
        &self,
        _dir: &Path,
        lock_fn: &mut dyn FnMut(&File) -> io::Result<()>,
    ) -> Result<DirLockGuard<'_>, StoreError> {
        lock_fn(&self.handle).map_err(|err| io_store_error(StoreIoOp::LockDirectory, &err))?;
        Ok(DirLockGuard { handle: &self.handle })
    }

    pub(super) fn lock_exclusive(&self, dir: &Path) -> Result<DirLockGuard<'_>, StoreError> {
        #[cfg(test)]
        if self.fail_next_lock.swap(false, std::sync::atomic::Ordering::AcqRel) {
            return self.lock_exclusive_with_dyn(dir, &mut |_| {
                Err(io::Error::other("injected directory lock failure"))
            });
        }
        self.lock_exclusive_with_dyn(dir, &mut File::lock)
    }

    pub(super) fn check_path(&self, dir: &Path) -> Result<PathIdentityCheck, StoreError> {
        dir_identity_check((self.dev, self.ino), fs::symlink_metadata(dir), dir)
    }

    pub(super) fn ensure_matches(&self, dir: &Path) -> Result<(), StoreError> {
        ensure_dir_identity_matches(self.check_path(dir), dir)
    }

    fn sync_all_with_dyn(
        &self,
        _dir: &Path,
        sync_fn: &mut dyn FnMut(&File) -> io::Result<()>,
    ) -> Result<(), StoreError> {
        sync_fn(&self.handle).map_err(|err| io_store_error(StoreIoOp::SyncDirectory, &err))
    }

    #[cfg(test)]
    pub(super) fn sync_all_with<F>(&self, dir: &Path, mut sync_fn: F) -> Result<(), StoreError>
    where
        F: FnMut(&File) -> io::Result<()>,
    {
        self.sync_all_with_dyn(dir, &mut sync_fn)
    }

    pub(super) fn sync_all(&self, dir: &Path) -> Result<(), StoreError> {
        self.sync_all_with_dyn(dir, &mut crate::sync_probe::sync_all)
    }
}

#[cfg(not(unix))]
#[derive(Debug)]
pub(super) struct DirAnchor;

#[cfg(not(unix))]
impl DirAnchor {
    pub(super) const fn open(_dir: &Path) -> Result<Self, StoreError> {
        Ok(Self)
    }

    pub(super) const fn lock_exclusive(&self, _dir: &Path) -> Result<DirLockGuard<'_>, StoreError> {
        Ok(DirLockGuard { _marker: core::marker::PhantomData })
    }

    pub(super) const fn check_path(&self, _dir: &Path) -> Result<PathIdentityCheck, StoreError> {
        Ok(PathIdentityCheck::Matches)
    }

    pub(super) const fn ensure_matches(&self, _dir: &Path) -> Result<(), StoreError> {
        Ok(())
    }

    pub(super) const fn sync_all(&self, _dir: &Path) -> Result<(), StoreError> {
        Ok(())
    }
}

#[cfg(unix)]
pub(super) fn sync_dir(dir: &Path) -> Result<(), StoreError> {
    File::open(dir)
        .and_then(|dir_file| crate::sync_probe::sync_all(&dir_file))
        .map_err(|err| io_store_error(StoreIoOp::SyncDirectory, &err))
}

#[cfg(not(unix))]
pub(super) const fn sync_dir(_dir: &Path) -> Result<(), StoreError> {
    Ok(())
}

#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly",
))]
const UNIX_O_NONBLOCK: i32 = 0x0004;

#[cfg(all(
    any(target_os = "linux", target_os = "android"),
    any(target_arch = "mips", target_arch = "mips64")
))]
const UNIX_O_NONBLOCK: i32 = 0x0080;

#[cfg(all(
    any(target_os = "linux", target_os = "android"),
    any(target_arch = "sparc", target_arch = "sparc64")
))]
const UNIX_O_NONBLOCK: i32 = 0x4000;

#[cfg(all(
    any(target_os = "linux", target_os = "android"),
    not(any(
        target_arch = "mips",
        target_arch = "mips64",
        target_arch = "sparc",
        target_arch = "sparc64",
    ))
))]
const UNIX_O_NONBLOCK: i32 = 0x0800;

#[cfg(all(
    unix,
    not(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly",
        target_os = "linux",
        target_os = "android",
    ))
))]
const UNIX_O_NONBLOCK: i32 = 0x0800;

#[derive(Debug)]
pub(super) enum OpenReadOnlyRegularError {
    NotFound,
    DanglingSymlink(io::Error),
    NonRegular,
    Io(io::Error),
}

pub(super) fn open_readonly_nonblocking_verified(
    path: &Path,
) -> Result<File, OpenReadOnlyRegularError> {
    let mut opts = fs::OpenOptions::new();
    let _ = opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        let _ = opts.custom_flags(UNIX_O_NONBLOCK);
    }
    let file = match opts.open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return Err(OpenReadOnlyRegularError::NotFound);
        }
        Err(err) => return Err(OpenReadOnlyRegularError::Io(err)),
    };
    file.metadata().map_err(OpenReadOnlyRegularError::Io).and_then(|fmeta| {
        if fmeta.is_file() { Ok(file) } else { Err(OpenReadOnlyRegularError::NonRegular) }
    })
}

pub(super) fn open_readonly_regular_file(path: &Path) -> Result<File, OpenReadOnlyRegularError> {
    let lmeta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return Err(OpenReadOnlyRegularError::NotFound);
        }
        Err(err) => return Err(OpenReadOnlyRegularError::Io(err)),
    };
    if lmeta.file_type().is_symlink() {
        let target_meta = match fs::metadata(path) {
            Ok(meta) => meta,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                return Err(OpenReadOnlyRegularError::DanglingSymlink(err));
            }
            Err(err) => return Err(OpenReadOnlyRegularError::Io(err)),
        };
        if !target_meta.is_file() {
            return Err(OpenReadOnlyRegularError::NonRegular);
        }
    } else if !lmeta.is_file() {
        return Err(OpenReadOnlyRegularError::NonRegular);
    }
    open_readonly_nonblocking_verified(path)
}
