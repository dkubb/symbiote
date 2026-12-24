//! Legal post-power-loss filesystem model and `sync_probe` recorder.
//!
//! Models POSIX `fsync` and journaled metadata crash states over a real
//! directory tree:
//!
//! - Unsynced file writes since the last completed file sync are kept,
//!   reverted to the last synced bytes, or truncated to a prefix of an
//!   unsynced append.
//! - Unsynced directory entry creations, removals, and renames since the last
//!   directory sync are kept or reverted atomically per linked name group.
//! - Nothing covered by a completed sync is ever dropped.
//! - Random draws traverse directory entries in deterministic counting order
//!   (`t-9` before `t-10`) so independent process-wide temp counters never
//!   perturb seed reproducibility.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::fs::{self, File, Metadata};
use std::io;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use symbiote_runtime::sync_probe::with_sync;
use symbiote_runtime::{ArtifactStoreError, RuntimeError, StoreError};

use crate::rng::SimRng;
use crate::scenario::SimError;

/// Return `true` only when `err` is directly explained by an injected sync or
/// durable store backend I/O failure.
///
/// Unrelated kernel, worker, oracle, causal, duplicate, or tick-budget errors
/// MUST return `false` so a failed sync can never excuse an unrelated defect.
#[inline]
#[must_use]
pub const fn is_sync_explained_error(err: &SimError) -> bool {
    matches!(
        err,
        SimError::Runtime(
            RuntimeError::Store(
                StoreError::Io { .. } | StoreError::Poisoned(_) | StoreError::RollbackFailed { .. }
            ) | RuntimeError::Artifact(ArtifactStoreError::Backend(_))
        )
    )
}

/// Which directory entries a completed sync makes durable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DirOrder {
    /// Only the entries of the explicitly synced directory (POSIX minimum).
    Posix,
    /// Every directory entry created so far across the tree (ordered journal).
    Journaled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Ident {
    dev: u64,
    ino: u64,
}

impl Ident {
    fn of(meta: &Metadata) -> Self {
        Self { dev: meta.dev(), ino: meta.ino() }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Entry {
    id: Ident,
    is_dir: bool,
}

type Listing = BTreeMap<OsString, Entry>;

/// Snapshot of a legal directory tree materialized after a simulated power loss.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PowerNode {
    /// Regular file bytes present after power returns.
    File(Vec<u8>),
    /// Directory entries present after power returns.
    Dir(BTreeMap<OsString, Self>),
}

impl PowerNode {
    /// Materialize this post-crash tree into the new path `to`.
    ///
    /// # Errors
    ///
    /// Returns the first filesystem error encountered.
    pub fn write_to(&self, to: &Path) -> io::Result<()> {
        match self {
            Self::File(bytes) => fs::write(to, bytes),
            Self::Dir(children) => {
                fs::create_dir(to)?;
                children.iter().try_for_each(|(name, node)| node.write_to(&to.join(name)))
            }
        }
    }
}

#[derive(Debug, Default)]
struct LiveTree {
    dirs: BTreeMap<Ident, Listing>,
    files: BTreeMap<Ident, PathBuf>,
}

impl LiveTree {
    fn scan(&mut self, dir: &Path) -> io::Result<Entry> {
        fs::metadata(dir).and_then(|dir_meta| {
            fs::read_dir(dir).and_then(|entries| {
                let mut listing = Listing::new();
                entries
                    .flatten()
                    .try_for_each(|item| {
                        let path = item.path();
                        item.metadata().and_then(|meta| {
                            let entry_res = if meta.is_dir() {
                                self.scan(&path)
                            } else {
                                let id = Ident::of(&meta);
                                drop(self.files.insert(id, path));
                                Ok(Entry { id, is_dir: false })
                            };
                            entry_res.map(|entry| {
                                let _ = listing.insert(item.file_name(), entry);
                            })
                        })
                    })
                    .map(|()| {
                        let id = Ident::of(&dir_meta);
                        drop(self.dirs.insert(id, listing));
                        Entry { id, is_dir: true }
                    })
            })
        })
    }
}

/// Durable-state tracker for files and directories rooted under `root`.
#[derive(Debug)]
pub struct PowerDisk {
    root: PathBuf,
    order: DirOrder,
    files: BTreeMap<Ident, Vec<u8>>,
    dirs: BTreeMap<Ident, Listing>,
    paths: BTreeMap<Ident, PathBuf>,
}

impl PowerDisk {
    /// Mount `root` as freshly booted durable storage where all current bytes
    /// and directory entries are already durable.
    ///
    /// # Errors
    ///
    /// Returns an I/O error if `root` cannot be read.
    pub fn mount(root: &Path, order: DirOrder) -> io::Result<Self> {
        let mut live = LiveTree::default();
        live.scan(root).and_then(|_root_entry| {
            let mut files = BTreeMap::new();
            live.files
                .iter()
                .try_for_each(|(&id, path)| {
                    fs::read(path).map(|bytes| {
                        drop(files.insert(id, bytes));
                    })
                })
                .map(|()| Self {
                    root: root.to_path_buf(),
                    order,
                    files,
                    dirs: live.dirs,
                    paths: live.files,
                })
        })
    }

    /// Return the directory durability model configured on this disk.
    #[inline]
    #[must_use]
    pub const fn order(&self) -> DirOrder {
        self.order
    }

    /// Record that a sync completed on the open file or directory `file`.
    ///
    /// # Errors
    ///
    /// Returns an I/O error if metadata or tree scanning fails.
    pub fn completed(&mut self, file: &File) -> io::Result<()> {
        file.metadata().and_then(|meta| {
            let id = Ident::of(&meta);
            let mut live = LiveTree::default();
            live.scan(&self.root).and_then(|_root_entry| {
                let file_sync = live.files.get(&id).map_or(Ok(()), |path| {
                    fs::read(path).map(|bytes| {
                        drop(self.files.insert(id, bytes));
                    })
                });
                file_sync.map(|()| {
                    match self.order {
                        DirOrder::Posix => {
                            if let Some(listing) = live.dirs.remove(&id) {
                                drop(self.dirs.insert(id, listing));
                            }
                        }
                        DirOrder::Journaled => {
                            self.dirs = live.dirs;
                        }
                    }
                    self.paths = live.files;
                })
            })
        })
    }

    /// Sample one legal post-power-loss image of the tree rooted at `self.root`.
    ///
    /// # Errors
    ///
    /// Returns an I/O error if `self.root` cannot be scanned.
    pub fn lose_power(&self, rng: &mut SimRng) -> io::Result<PowerNode> {
        let mut live = LiveTree::default();
        let root = live.scan(&self.root)?;
        let mut sampled_files = BTreeMap::new();
        Ok(self.sample_entry(root, &live, &mut sampled_files, rng))
    }

    fn sample_entry(
        &self,
        entry: Entry,
        live: &LiveTree,
        files: &mut BTreeMap<Ident, Vec<u8>>,
        rng: &mut SimRng,
    ) -> PowerNode {
        if !entry.is_dir {
            let bytes = files
                .entry(entry.id)
                .or_insert_with(|| self.sample_file(entry.id, live, rng))
                .clone();
            return PowerNode::File(bytes);
        }
        let empty = Listing::new();
        let durable = self.dirs.get(&entry.id).unwrap_or(&empty);
        let current = live.dirs.get(&entry.id).unwrap_or(durable);
        let mut children = BTreeMap::new();
        for names in linked_names(durable, current) {
            let source = if rng.chance_percent(50) { current } else { durable };
            for name in names {
                if let Some(&child) = source.get(&name) {
                    drop(children.insert(name, self.sample_entry(child, live, files, rng)));
                }
            }
        }
        PowerNode::Dir(children)
    }

    fn sample_file(&self, id: Ident, live: &LiveTree, rng: &mut SimRng) -> Vec<u8> {
        let durable = self.files.get(&id).cloned().unwrap_or_default();
        let Some(mut current) = live.files.get(&id).and_then(|path| fs::read(path).ok()) else {
            return durable;
        };
        if current == durable {
            return durable;
        }
        match rng.next_usize_below(3) {
            0 => durable,
            1 => current,
            _ if current.starts_with(&durable) => {
                let cut = rng.next_usize_below(current.len() - durable.len() + 1);
                current.truncate(durable.len() + cut);
                current
            }
            _ => durable,
        }
    }
}

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
enum NamePart<'a> {
    Number { digits: usize, value: &'a [u8] },
    Text(&'a [u8]),
}

/// Deterministic counting-order sort key placing `t-9` before `t-10` so
/// monotonically increasing temp-file counters take identical RNG draws
/// regardless of digit-width crossings.
fn counting_order(name: &OsStr) -> (Vec<NamePart<'_>>, &[u8]) {
    let bytes = name.as_encoded_bytes();
    let parts = bytes
        .chunk_by(|a, b| a.is_ascii_digit() == b.is_ascii_digit())
        .map(|run| {
            if run.first().is_some_and(u8::is_ascii_digit) {
                NamePart::Number { digits: run.len(), value: run }
            } else {
                NamePart::Text(run)
            }
        })
        .collect();
    (parts, bytes)
}

fn merged_names(durable: &Listing, current: &Listing) -> Vec<BTreeSet<OsString>> {
    let mut groups: Vec<BTreeSet<OsString>> = Vec::new();
    for name in durable.keys().chain(current.keys()) {
        let mut merged = BTreeSet::from([name.clone()]);
        if let Some(old) = durable.get(name) {
            merged.extend(current.iter().filter(|(_, e)| e.id == old.id).map(|(n, _)| n.clone()));
        }
        groups.retain(|group| {
            let joined = !group.is_disjoint(&merged);
            if joined {
                merged.extend(group.iter().cloned());
            }
            !joined
        });
        groups.push(merged);
    }
    groups
}

/// Group directory names that share a renamed inode so renames are kept or
/// reverted atomically, sorted deterministically in [`counting_order`].
fn linked_names(durable: &Listing, current: &Listing) -> Vec<Vec<OsString>> {
    let mut groups: Vec<Vec<OsString>> = merged_names(durable, current)
        .into_iter()
        .map(|group| {
            let mut names: Vec<OsString> = group.into_iter().collect();
            names.sort_by(|a, b| counting_order(a).cmp(&counting_order(b)));
            names
        })
        .collect();
    groups.sort_by(|a, b| {
        a.first().map(|n| counting_order(n)).cmp(&b.first().map(|n| counting_order(n)))
    });
    groups
}

/// One sampled post-power-loss disk image paired with the writer's
/// acknowledged progress count at the instant power failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PowerCrash {
    acknowledged: usize,
    image: PowerNode,
}

impl PowerCrash {
    /// Last count passed to [`PowerRecorder::acknowledge`] before power failed.
    #[inline]
    #[must_use]
    pub const fn acknowledged(&self) -> usize {
        self.acknowledged
    }

    /// Materialize this post-crash disk image into the new directory `root`.
    ///
    /// # Errors
    ///
    /// Returns the first filesystem error encountered.
    pub fn write_to(&self, root: &Path) -> io::Result<()> {
        self.image.write_to(root)
    }
}

#[derive(Debug)]
struct Recording {
    disk: PowerDisk,
    rng: SimRng,
    instants: usize,
    acknowledged: usize,
    crashes: Vec<PowerCrash>,
    wanted: usize,
    broken: Option<io::Error>,
}

impl Recording {
    fn sample_instant(&mut self) {
        self.instants += 1;
        let slot = if self.crashes.len() < self.wanted {
            self.crashes.len()
        } else {
            self.rng.next_usize_below(self.instants)
        };
        if slot >= self.wanted {
            return;
        }
        match self.disk.lose_power(&mut self.rng) {
            Ok(image) => {
                let crash = PowerCrash { acknowledged: self.acknowledged, image };
                if slot < self.crashes.len() {
                    self.crashes[slot] = crash;
                } else {
                    self.crashes.push(crash);
                }
            }
            Err(err) => self.broken = Some(err),
        }
    }

    fn on_sync(&mut self, file: &File) {
        self.sample_instant();
        if let Err(err) = self.disk.completed(file) {
            self.broken = Some(err);
        }
        self.sample_instant();
    }
}

/// Records every durable `sync_probe` sync under `root` and reservoir-samples
/// legal post-power-loss disk states.
#[derive(Debug)]
pub struct PowerRecorder {
    recording: Rc<RefCell<Recording>>,
}

impl PowerRecorder {
    /// Follow syncs under `root`, choosing `DirOrder::Posix` or
    /// `DirOrder::Journaled` deterministically from `seed` and sampling up to
    /// `wanted` post-power-loss disks.
    ///
    /// # Errors
    ///
    /// Returns an I/O error if `root` cannot be read.
    pub fn new(root: &Path, seed: u64, wanted: usize) -> io::Result<Self> {
        let mut rng = SimRng::from_u64(seed ^ 0x0ff5_4ec0_4de4);
        let order = if rng.chance_percent(50) { DirOrder::Posix } else { DirOrder::Journaled };
        Self::with_order(root, order, seed, wanted)
    }

    /// Follow syncs under `root` with an explicit [`DirOrder`] and sample up
    /// to `wanted` post-power-loss disks.
    ///
    /// # Errors
    ///
    /// Returns an I/O error if `root` cannot be read.
    pub fn with_order(root: &Path, order: DirOrder, seed: u64, wanted: usize) -> io::Result<Self> {
        let rng = SimRng::from_u64(seed ^ 0x51a7_4ec0_4de4);
        let recording = Recording {
            disk: PowerDisk::mount(root, order)?,
            rng,
            instants: 0,
            acknowledged: 0,
            crashes: Vec::new(),
            wanted,
            broken: None,
        };
        Ok(Self { recording: Rc::new(RefCell::new(recording)) })
    }

    /// Return the directory durability model selected for this recording.
    #[must_use]
    pub fn order(&self) -> DirOrder {
        self.recording.borrow().disk.order()
    }

    /// Run `body` with every `sync_probe` sync recorded by this recorder.
    pub fn run<R>(&self, body: impl FnOnce() -> R) -> R {
        let recording = Rc::clone(&self.recording);
        with_sync(
            Rc::new(move |file: &File| {
                recording.borrow_mut().on_sync(file);
                Ok(())
            }),
            body,
        )
    }

    /// Record that the writer has acknowledged `count` durable results and
    /// sample a potential post-power-loss disk at this boundary.
    pub fn acknowledge(&self, count: usize) {
        let mut recording = self.recording.borrow_mut();
        recording.acknowledged = count;
        recording.sample_instant();
    }

    /// Finish recording and return all sampled post-power-loss disks.
    ///
    /// # Errors
    ///
    /// Returns the first I/O error encountered while recording.
    pub fn crashes(self) -> io::Result<Vec<PowerCrash>> {
        let mut recording = self.recording.borrow_mut();
        match recording.broken.take() {
            Some(err) => Err(err),
            None => Ok(std::mem::take(&mut recording.crashes)),
        }
    }
}

#[cfg(test)]
#[path = "../tests/unit/power_loss.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/power_loss.rs"]
mod proptests;
