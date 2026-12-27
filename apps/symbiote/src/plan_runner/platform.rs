//! Platform-specific directory anchors, file identity checks, and temp-file creation shims.

use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::Path;

use crate::session::AppError;

use super::bindings::remove_owned_plan_file_for_check;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PlanPathIdentityCheck {
    Matches,
    #[cfg(unix)]
    Missing,
    #[cfg(unix)]
    Mismatch,
}

#[cfg(unix)]
pub(super) fn plan_path_identity_check(
    expected: (u64, u64),
    path_meta: io::Result<fs::Metadata>,
    path: &Path,
    operation: &'static str,
) -> Result<PlanPathIdentityCheck, AppError> {
    use std::os::unix::fs::MetadataExt as _;

    match path_meta {
        Ok(meta) if (meta.dev(), meta.ino()) == expected => Ok(PlanPathIdentityCheck::Matches),
        Ok(_) => Ok(PlanPathIdentityCheck::Mismatch),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(PlanPathIdentityCheck::Missing),
        Err(err) => Err(AppError::Io { operation, detail: format!("`{}`: {err}", path.display()) }),
    }
}

#[cfg(unix)]
pub(super) struct PlanDirLockGuard<'a> {
    handle: &'a File,
}

#[cfg(unix)]
impl Drop for PlanDirLockGuard<'_> {
    fn drop(&mut self) {
        drop(self.handle.unlock());
    }
}

#[cfg(not(unix))]
pub(super) struct PlanDirLockGuard<'a> {
    _marker: core::marker::PhantomData<&'a ()>,
}

#[cfg(unix)]
#[derive(Debug)]
pub(super) struct PlanDirAnchor {
    handle: File,
    dev: u64,
    ino: u64,
    #[cfg(test)]
    fail_next_lock: std::sync::atomic::AtomicBool,
}

#[cfg(unix)]
impl PlanDirAnchor {
    fn open_with_dyn(
        dir: &Path,
        open_fn: &mut dyn FnMut(&Path) -> io::Result<File>,
        meta_fn: &mut dyn FnMut(&File) -> io::Result<fs::Metadata>,
    ) -> Result<Self, AppError> {
        use std::os::unix::fs::MetadataExt as _;

        let handle = open_fn(dir).map_err(|err| AppError::Io {
            operation: "open plan state directory",
            detail: format!("`{}`: {err}", dir.display()),
        })?;
        let meta = meta_fn(&handle).map_err(|err| AppError::Io {
            operation: "inspect plan state directory",
            detail: format!("`{}`: {err}", dir.display()),
        })?;
        Ok(Self {
            handle,
            dev: meta.dev(),
            ino: meta.ino(),
            #[cfg(test)]
            fail_next_lock: std::sync::atomic::AtomicBool::new(false),
        })
    }

    #[cfg(test)]
    pub(super) fn open_with<O, M>(
        dir: &Path,
        mut open_fn: O,
        mut meta_fn: M,
    ) -> Result<Self, AppError>
    where
        O: FnMut(&Path) -> io::Result<File>,
        M: FnMut(&File) -> io::Result<fs::Metadata>,
    {
        Self::open_with_dyn(dir, &mut open_fn, &mut meta_fn)
    }

    #[cfg(test)]
    pub(super) fn arm_lock_error(&self) {
        self.fail_next_lock.store(true, std::sync::atomic::Ordering::Release);
    }

    pub(super) fn open(dir: &Path) -> Result<Self, AppError> {
        Self::open_with_dyn(dir, &mut |p| File::open(p), &mut File::metadata)
    }

    fn lock_exclusive_with_dyn(
        &self,
        dir: &Path,
        lock_fn: &mut dyn FnMut(&File) -> io::Result<()>,
    ) -> Result<PlanDirLockGuard<'_>, AppError> {
        lock_fn(&self.handle).map_err(|err| AppError::Io {
            operation: "lock plan state directory",
            detail: format!("`{}`: {err}", dir.display()),
        })?;
        Ok(PlanDirLockGuard { handle: &self.handle })
    }

    pub(super) fn lock_exclusive(&self, dir: &Path) -> Result<PlanDirLockGuard<'_>, AppError> {
        #[cfg(test)]
        if self.fail_next_lock.swap(false, std::sync::atomic::Ordering::AcqRel) {
            return self.lock_exclusive_with_dyn(dir, &mut |_| {
                Err(io::Error::other("injected plan directory lock failure"))
            });
        }
        self.lock_exclusive_with_dyn(dir, &mut File::lock)
    }

    pub(super) fn check_path(&self, dir: &Path) -> Result<PlanPathIdentityCheck, AppError> {
        plan_path_identity_check(
            (self.dev, self.ino),
            fs::symlink_metadata(dir),
            dir,
            "verify plan state directory",
        )
    }

    pub(super) fn ensure_matches(&self, dir: &Path) -> Result<(), AppError> {
        ensure_plan_dir_identity_matches(self.check_path(dir), dir)
    }

    fn sync_all_with_dyn(
        &self,
        dir: &Path,
        sync_fn: &mut dyn FnMut(&File) -> io::Result<()>,
    ) -> Result<(), AppError> {
        sync_fn(&self.handle).map_err(|err| AppError::Io {
            operation: "sync plan bindings directory",
            detail: format!("`{}`: {err}", dir.display()),
        })
    }

    #[cfg(test)]
    pub(super) fn sync_all_with<F>(&self, dir: &Path, mut sync_fn: F) -> Result<(), AppError>
    where
        F: FnMut(&File) -> io::Result<()>,
    {
        self.sync_all_with_dyn(dir, &mut sync_fn)
    }

    pub(super) fn sync_all(&self, dir: &Path) -> Result<(), AppError> {
        self.sync_all_with_dyn(dir, &mut symbiote_runtime::sync_probe::sync_all)
    }
}

#[cfg(not(unix))]
#[derive(Debug)]
pub(super) struct PlanDirAnchor;

#[cfg(not(unix))]
impl PlanDirAnchor {
    pub(super) const fn open(_dir: &Path) -> Result<Self, AppError> {
        Ok(Self)
    }

    pub(super) const fn lock_exclusive(
        &self,
        _dir: &Path,
    ) -> Result<PlanDirLockGuard<'_>, AppError> {
        Ok(PlanDirLockGuard { _marker: core::marker::PhantomData })
    }

    pub(super) const fn check_path(&self, _dir: &Path) -> Result<PlanPathIdentityCheck, AppError> {
        Ok(PlanPathIdentityCheck::Matches)
    }

    pub(super) const fn ensure_matches(&self, _dir: &Path) -> Result<(), AppError> {
        Ok(())
    }

    pub(super) const fn sync_all(&self, _dir: &Path) -> Result<(), AppError> {
        Ok(())
    }
}

#[cfg(unix)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct PlanFileIdentity {
    dev: u64,
    ino: u64,
}

#[cfg(unix)]
impl PlanFileIdentity {
    fn from_file_with_dyn(
        file: &File,
        path: &Path,
        meta_fn: &mut dyn FnMut(&File) -> io::Result<fs::Metadata>,
    ) -> Result<Self, AppError> {
        use std::os::unix::fs::MetadataExt as _;

        let meta = meta_fn(file).map_err(|err| AppError::Io {
            operation: "inspect temporary plan bindings file",
            detail: format!("`{}`: {err}", path.display()),
        })?;
        Ok(Self { dev: meta.dev(), ino: meta.ino() })
    }

    #[cfg(test)]
    pub(super) fn from_file_with<M>(
        file: &File,
        path: &Path,
        mut meta_fn: M,
    ) -> Result<Self, AppError>
    where
        M: FnMut(&File) -> io::Result<fs::Metadata>,
    {
        Self::from_file_with_dyn(file, path, &mut meta_fn)
    }

    pub(super) fn from_metadata(meta: &fs::Metadata) -> Self {
        use std::os::unix::fs::MetadataExt as _;

        Self { dev: meta.dev(), ino: meta.ino() }
    }

    pub(super) fn check_path(self, path: &Path) -> Result<PlanPathIdentityCheck, AppError> {
        plan_path_identity_check(
            (self.dev, self.ino),
            fs::symlink_metadata(path),
            path,
            "verify plan bindings file",
        )
    }
}

#[cfg(not(unix))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct PlanFileIdentity;

#[cfg(not(unix))]
impl PlanFileIdentity {
    pub(super) const fn from_metadata(_meta: &fs::Metadata) -> Self {
        Self
    }

    pub(super) const fn check_path(self, _path: &Path) -> Result<PlanPathIdentityCheck, AppError> {
        Ok(PlanPathIdentityCheck::Matches)
    }
}

#[cfg(unix)]
pub(super) fn ensure_plan_dir_identity_matches(
    check: Result<PlanPathIdentityCheck, AppError>,
    dir: &Path,
) -> Result<(), AppError> {
    match check {
        Ok(PlanPathIdentityCheck::Matches) => Ok(()),
        Ok(PlanPathIdentityCheck::Missing | PlanPathIdentityCheck::Mismatch) => Err(AppError::Io {
            operation: "verify plan state directory",
            detail: format!("state directory `{}` was removed or replaced", dir.display()),
        }),
        Err(err) => Err(err),
    }
}

pub(super) enum PlanIdentityOutcome {
    Matches,
    #[cfg(unix)]
    Unowned(AppError),
    MetadataError(AppError),
}

#[cfg(unix)]
pub(super) fn classify_plan_dir_and_file_identity(
    dir_check: Result<PlanPathIdentityCheck, AppError>,
    file_check: Result<PlanPathIdentityCheck, AppError>,
    path: &Path,
    operation: &'static str,
) -> PlanIdentityOutcome {
    match dir_check {
        Ok(PlanPathIdentityCheck::Matches) => {}
        Ok(PlanPathIdentityCheck::Missing | PlanPathIdentityCheck::Mismatch) => {
            return PlanIdentityOutcome::Unowned(AppError::Io {
                operation,
                detail: format!("state directory for `{}` was removed or replaced", path.display()),
            });
        }
        Err(err) => return PlanIdentityOutcome::MetadataError(err),
    }
    match file_check {
        Ok(PlanPathIdentityCheck::Matches) => PlanIdentityOutcome::Matches,
        Ok(PlanPathIdentityCheck::Missing | PlanPathIdentityCheck::Mismatch) => {
            PlanIdentityOutcome::Unowned(AppError::Io {
                operation,
                detail: format!("plan bindings file `{}` was unlinked or replaced", path.display()),
            })
        }
        Err(err) => PlanIdentityOutcome::MetadataError(err),
    }
}

#[cfg(not(unix))]
pub(super) fn classify_plan_dir_and_file_identity(
    dir_check: Result<PlanPathIdentityCheck, AppError>,
    file_check: Result<PlanPathIdentityCheck, AppError>,
    _path: &Path,
    _operation: &'static str,
) -> PlanIdentityOutcome {
    match dir_check {
        Ok(PlanPathIdentityCheck::Matches) => {}
        Err(err) => return PlanIdentityOutcome::MetadataError(err),
    }
    match file_check {
        Ok(PlanPathIdentityCheck::Matches) => PlanIdentityOutcome::Matches,
        Err(err) => PlanIdentityOutcome::MetadataError(err),
    }
}

#[cfg(unix)]
pub(super) fn cleanup_uninspected_temp_plan_file_for_meta(
    dir_anchor: &PlanDirAnchor,
    state_dir: &Path,
    tmp_path: &Path,
    retry_identity: Result<PlanFileIdentity, AppError>,
    path_meta: io::Result<fs::Metadata>,
    primary: AppError,
    remove_fn: &mut dyn FnMut(&Path) -> io::Result<()>,
) -> AppError {
    let recovered_identity = match retry_identity {
        Ok(identity) => identity,
        Err(retry_err) => {
            return AppError::Io {
                operation: "inspect temporary plan bindings file",
                detail: format!(
                    "{primary}; refused to remove temporary file `{}` because descriptor identity could not be verified: {retry_err}",
                    tmp_path.display()
                ),
            };
        }
    };
    let _dir_lock = match dir_anchor.lock_exclusive(state_dir) {
        Ok(lock) => lock,
        Err(lock_err) => {
            return AppError::Io {
                operation: "inspect temporary plan bindings file",
                detail: format!(
                    "{primary}; failed to remove temporary file `{}`: {lock_err}",
                    tmp_path.display()
                ),
            };
        }
    };
    let dir_check = dir_anchor.check_path(state_dir);
    let file_check = plan_path_identity_check(
        (recovered_identity.dev, recovered_identity.ino),
        path_meta,
        tmp_path,
        "verify temporary plan bindings file",
    );
    match remove_owned_plan_file_for_check(dir_check, file_check, tmp_path, remove_fn) {
        Ok(_) => primary,
        Err(cleanup_err) => AppError::Io {
            operation: "inspect temporary plan bindings file",
            detail: format!(
                "{primary}; failed to remove temporary file `{}`: {cleanup_err}",
                tmp_path.display()
            ),
        },
    }
}

#[cfg(unix)]
fn create_temp_plan_bindings_file_with_dyn(
    dir_anchor: &PlanDirAnchor,
    state_dir: &Path,
    tmp_path: &Path,
    open_fn: &mut dyn FnMut(&Path) -> io::Result<File>,
    meta_fn: &mut dyn FnMut(&File) -> io::Result<fs::Metadata>,
    remove_fn: &mut dyn FnMut(&Path) -> io::Result<()>,
) -> Result<(File, PlanFileIdentity), AppError> {
    let tmp_file = open_fn(tmp_path).map_err(|err| AppError::Io {
        operation: "create temporary plan bindings file",
        detail: format!("`{}`: {err}", tmp_path.display()),
    })?;
    match PlanFileIdentity::from_file_with_dyn(&tmp_file, tmp_path, meta_fn) {
        Ok(identity) => Ok((tmp_file, identity)),
        Err(primary) => {
            let retry_identity = PlanFileIdentity::from_file_with_dyn(&tmp_file, tmp_path, meta_fn);
            let err = cleanup_uninspected_temp_plan_file_for_meta(
                dir_anchor,
                state_dir,
                tmp_path,
                retry_identity,
                fs::symlink_metadata(tmp_path),
                primary,
                remove_fn,
            );
            drop(tmp_file);
            Err(err)
        }
    }
}

#[cfg(all(test, unix))]
pub(super) fn create_temp_plan_bindings_file_with<O, M, R>(
    dir_anchor: &PlanDirAnchor,
    state_dir: &Path,
    tmp_path: &Path,
    mut open_fn: O,
    mut meta_fn: M,
    remove_fn: &mut R,
) -> Result<(File, PlanFileIdentity), AppError>
where
    O: FnMut(&Path) -> io::Result<File>,
    M: FnMut(&File) -> io::Result<fs::Metadata>,
    R: FnMut(&Path) -> io::Result<()>,
{
    create_temp_plan_bindings_file_with_dyn(
        dir_anchor,
        state_dir,
        tmp_path,
        &mut open_fn,
        &mut meta_fn,
        remove_fn,
    )
}

#[cfg(unix)]
pub(super) fn create_temp_plan_bindings_file(
    dir_anchor: &PlanDirAnchor,
    state_dir: &Path,
    tmp_path: &Path,
    remove_fn: &mut dyn FnMut(&Path) -> io::Result<()>,
) -> Result<(File, PlanFileIdentity), AppError> {
    create_temp_plan_bindings_file_with_dyn(
        dir_anchor,
        state_dir,
        tmp_path,
        &mut |p| OpenOptions::new().create_new(true).write(true).open(p),
        &mut File::metadata,
        remove_fn,
    )
}

#[cfg(not(unix))]
pub(super) fn create_temp_plan_bindings_file(
    _dir_anchor: &PlanDirAnchor,
    _state_dir: &Path,
    tmp_path: &Path,
    _remove_fn: &mut dyn FnMut(&Path) -> io::Result<()>,
) -> Result<(File, PlanFileIdentity), AppError> {
    let tmp_file =
        OpenOptions::new().create_new(true).write(true).open(tmp_path).map_err(|err| {
            AppError::Io {
                operation: "create temporary plan bindings file",
                detail: format!("`{}`: {err}", tmp_path.display()),
            }
        })?;
    Ok((tmp_file, PlanFileIdentity))
}
