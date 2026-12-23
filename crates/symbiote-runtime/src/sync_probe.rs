//! Single entry point for durable file and directory syncs, replaceable under test.
//!
//! Every durable writer calls [`sync_all`], [`sync_data`], [`write_and_sync_file`],
//! or [`truncate_and_sync_file`] instead of calling [`File::sync_all`] or
//! [`File::sync_data`] directly. With the `sync-probe` feature enabled, tests can
//! observe which bytes a sync covers, inject sync failures, or verify sync order.
//! Without `sync-probe`, each call delegates directly to the corresponding [`File`]
//! method.

use std::fs::File;
use std::io::{self, Write as _};

/// Proof token returned only after a write or truncation sync succeeds.
///
/// Only [`write_and_sync_file`] and [`truncate_and_sync_file`] can construct this
/// token, so log writers that require `Synced` cannot accidentally omit `sync_data`.
#[derive(Debug)]
#[must_use]
pub struct Synced(());

/// Flush the content and metadata of `file`, or the entries of a directory.
///
/// # Errors
///
/// Returns the error of [`File::sync_all`].
#[inline]
pub fn sync_all(file: &File) -> io::Result<()> {
    run(file, File::sync_all)
}

/// Flush the content of `file` and the metadata needed to read it back.
///
/// # Errors
///
/// Returns the error of [`File::sync_data`].
#[inline]
pub fn sync_data(file: &File) -> io::Result<()> {
    run(file, File::sync_data)
}

/// Write all of `bytes` to `file`, then flush them via [`sync_data`] and return [`Synced`].
///
/// # Errors
///
/// Returns the underlying write or sync I/O error without producing [`Synced`].
pub fn write_and_sync_file(file: &mut File, bytes: &[u8]) -> io::Result<Synced> {
    file.write_all(bytes)?;
    sync_data(file).map(Synced)
}

/// Truncate or extend `file` to `len` bytes, then flush via [`sync_data`] and return [`Synced`].
///
/// # Errors
///
/// Returns the underlying truncation or sync I/O error without producing [`Synced`].
pub fn truncate_and_sync_file(file: &mut File, len: u64) -> io::Result<Synced> {
    file.set_len(len)?;
    sync_data(file).map(Synced)
}

#[cfg(not(feature = "sync-probe"))]
#[inline]
fn run(file: &File, sync: fn(&File) -> io::Result<()>) -> io::Result<()> {
    sync(file)
}

#[cfg(feature = "sync-probe")]
pub use self::probe::{SyncFn, with_sync};

#[cfg(feature = "sync-probe")]
use self::probe::run;

#[cfg(feature = "sync-probe")]
mod probe {
    use std::cell::RefCell;
    use std::fs::File;
    use std::io;
    use std::rc::Rc;
    use std::thread::LocalKey;

    /// Stand-in callback invoked for [`super::sync_all`] and [`super::sync_data`]
    /// on the current thread.
    pub type SyncFn = Rc<dyn Fn(&File) -> io::Result<()>>;

    fn slot() -> &'static LocalKey<RefCell<Option<SyncFn>>> {
        thread_local! {
            static SYNC: RefCell<Option<SyncFn>> = const { RefCell::new(None) };
        }
        &SYNC
    }

    struct Restore(Option<SyncFn>);

    impl Drop for Restore {
        fn drop(&mut self) {
            let previous = self.0.take();
            drop(slot().with(|cell| cell.replace(previous)));
        }
    }

    /// Run `body` with `sync` replacing every [`super::sync_all`] and
    /// [`super::sync_data`] call on the current thread, restoring the prior
    /// stand-in on return or unwind.
    pub fn with_sync<R>(sync: SyncFn, body: impl FnOnce() -> R) -> R {
        let _restore = Restore(slot().with(|cell| cell.replace(Some(sync))));
        body()
    }

    pub(super) fn run(file: &File, sync: fn(&File) -> io::Result<()>) -> io::Result<()> {
        let Some(stand_in) = slot().with(RefCell::take) else {
            return sync(file);
        };
        let _restore = Restore(Some(Rc::clone(&stand_in)));
        stand_in(file)
    }
}

#[cfg(test)]
#[path = "../tests/unit/sync_probe.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/sync_probe.rs"]
mod proptests;
