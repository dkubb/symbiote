//! The artifact store while files get damaged, syncs fail, and the store is opened again.
//!
//! One directory gets a seeded row of steps. A record beside it says for each blob if it must be
//! whole, absent, damaged, or unreadable, and how much of the limits the store has used.
//!
//! Oracles:
//! - a blob is given back whole or not at all, and the reason is the one that the damage has;
//! - a put is accepted only when the blob is then on disk and the directory was synced;
//! - a damaged blob is never replaced without a word, and an absent one can be put again;
//! - a refused or failed put leaves no temporary file;
//! - the store counts every file, so it never goes past its limits, except after a failed sync
//!   of the directory (see [`World::put`]);
//! - an open removes the temporary files of dead processes and nothing else;
//! - a store that is opened to read writes nothing.

use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, Permissions};
use std::io;
use std::os::unix::fs::{PermissionsExt as _, symlink};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};

use symbiote_kernel::{ArtifactDigest, DigestAlgorithm};
use symbiote_runtime::sync_probe::with_sync;
use symbiote_runtime::{
    ArtifactLookup, ArtifactStatus, ArtifactStore as _, ArtifactStoreError, FileArtifactStore,
};

use symbiote_sim::{OracleError, SimError, SimRng};

const STEPS: usize = 60;
const PAYLOADS: usize = 8;
/// No system gives this process ID, but it is a valid one.
const DEAD_PID: u32 = 2_147_483_646;

/// Counters returned by [`run_artifact_damage_chaos`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct ArtifactDamageReport {
    accepted: usize,
    damaged: usize,
    refused_damaged: usize,
    refused_at_limit: usize,
    failed_file_syncs: usize,
    failed_directory_syncs: usize,
    swept: usize,
}

const fn fail(field: &'static str) -> SimError {
    SimError::Oracle(OracleError::StateMismatch { field })
}

fn check(holds: bool, field: &'static str) -> Result<(), SimError> {
    if holds { Ok(()) } else { Err(fail(field)) }
}

fn disk<E>(_: E) -> SimError {
    fail("artifact_damage_fixture")
}

static SCRATCH_SEQ: AtomicU64 = AtomicU64::new(0);

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Result<Self, SimError> {
        let pid = std::process::id();
        let seq = SCRATCH_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("symbiote-sim-artifact-damage-{pid}-{seq}"));
        drop(fs::remove_dir_all(&dir));
        fs::create_dir(&dir).map_err(disk)?;
        Ok(Self(dir))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        drop(fs::remove_dir_all(&self.0));
    }
}

fn pick<T: Copy>(rng: &mut SimRng, items: &[T]) -> T {
    items[rng.next_usize_below(items.len())]
}

/// The name that a digest gives a blob: without a label, or with the label of its algorithm.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Form {
    Plain,
    Fnv,
    Sha,
}

const FORMS: [Form; 3] = [Form::Plain, Form::Fnv, Form::Sha];

/// One payload under one form of digest.
type Key = (Form, usize);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Whole,
    Lost(ArtifactStatus),
}

const ABSENT: State = State::Lost(ArtifactStatus::DurablyMissing);
const BROKEN: State = State::Lost(ArtifactStatus::Invalid);
const LOCKED: State = State::Lost(ArtifactStatus::TransientlyUnavailable);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Damage {
    Delete,
    Truncate,
    Append,
    Flip,
    TooLarge,
    Directory,
    LinkToOther,
    LinkToSame,
    LinkToNothing,
    Unreadable,
}

const DAMAGES: [Damage; 10] = [
    Damage::Delete,
    Damage::Truncate,
    Damage::Append,
    Damage::Flip,
    Damage::TooLarge,
    Damage::Directory,
    Damage::LinkToOther,
    Damage::LinkToSame,
    Damage::LinkToNothing,
    Damage::Unreadable,
];

/// Which sync of a put fails.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Trouble {
    None,
    FileSync,
    DirectorySync,
}

#[derive(Debug, Clone, Copy)]
struct Limits {
    blob: usize,
    files: usize,
    bytes: u64,
}

struct World {
    dir: PathBuf,
    /// Beside the directory: targets of links.
    outside: PathBuf,
    limits: Limits,
    payloads: Vec<Vec<u8>>,
    store: FileArtifactStore,
    states: BTreeMap<Key, State>,
    /// Files and bytes that the store must have counted.
    used: (usize, u64),
    /// Blobs that this handle has made durable.
    synced: BTreeSet<Key>,
    report: ArtifactDamageReport,
}

fn open(dir: &Path, limits: Limits) -> Result<FileArtifactStore, SimError> {
    FileArtifactStore::open_with_limits(dir, limits.blob, limits.files, limits.bytes)
        .map_err(|_| fail("artifact_damage_open_failed"))
}

/// Each name in the directory, with the content of a file that can be read.
fn image(dir: &Path) -> Result<BTreeMap<String, Option<Vec<u8>>>, SimError> {
    let named = |name: String| {
        let content = fs::read(dir.join(&name)).ok();
        (name, content)
    };
    Ok(names(dir)?.into_iter().map(named).collect())
}

/// Files in the directory, and the bytes of the regular ones.
fn usage(dir: &Path) -> Result<(usize, u64), SimError> {
    fs::read_dir(dir).map_err(disk)?.try_fold((0, 0), |(files, bytes), entry| {
        let meta = fs::symlink_metadata(entry.map_err(disk)?.path()).map_err(disk)?;
        Ok((files + 1, bytes + if meta.is_file() { meta.len() } else { 0 }))
    })
}

fn names(dir: &Path) -> Result<BTreeSet<String>, SimError> {
    let name = |entry: io::Result<fs::DirEntry>| {
        entry.map(|entry| entry.file_name().to_string_lossy().into_owned())
    };
    fs::read_dir(dir).and_then(|entries| entries.map(name).collect()).map_err(disk)
}

fn bytes(rng: &mut SimRng, len: usize) -> Vec<u8> {
    (0..len).map(|_| rng.next_u64().to_le_bytes()[0]).collect()
}

fn digest(form: Form, payload: &[u8]) -> Result<ArtifactDigest, SimError> {
    match form {
        Form::Plain => ArtifactDigest::from_bytes(payload),
        Form::Fnv => ArtifactDigest::from_bytes_with_algorithm(DigestAlgorithm::Fnv1a128, payload),
        Form::Sha => ArtifactDigest::from_bytes_with_algorithm(DigestAlgorithm::Sha256, payload),
    }
    .map_err(disk)
}

fn put_as(
    store: &mut FileArtifactStore,
    form: Form,
    payload: &[u8],
) -> Result<ArtifactDigest, ArtifactStoreError> {
    match form {
        Form::Plain => store.put(payload),
        Form::Fnv => store.put_with_algorithm(DigestAlgorithm::Fnv1a128, payload),
        Form::Sha => store.put_with_algorithm(DigestAlgorithm::Sha256, payload),
    }
}

impl World {
    fn new(root: &Path, rng: &mut SimRng) -> Result<Self, SimError> {
        let blob = 1 + rng.next_usize_below(48);
        let limits = Limits {
            blob,
            files: 2 + rng.next_usize_below(10),
            bytes: u64::try_from(blob * (1 + rng.next_usize_below(10))).unwrap_or(u64::MAX),
        };
        let mut payloads = vec![Vec::new(), bytes(rng, blob), bytes(rng, blob + 1)];
        while payloads.len() < PAYLOADS {
            let len = 1 + rng.next_usize_below(blob);
            payloads.push(bytes(rng, len));
        }
        payloads.sort();
        payloads.dedup();
        let (dir, outside) = (root.join("artifacts"), root.join("outside"));
        fs::create_dir(&outside).map_err(disk)?;
        Ok(Self {
            store: open(&dir, limits)?,
            dir,
            outside,
            limits,
            payloads,
            states: BTreeMap::new(),
            used: (0, 0),
            synced: BTreeSet::new(),
            report: ArtifactDamageReport::default(),
        })
    }

    fn state(&self, key: Key) -> State {
        self.states.get(&key).copied().unwrap_or(ABSENT)
    }

    fn path(&self, (form, payload): Key) -> Result<PathBuf, SimError> {
        Ok(self.store.artifact_path(&digest(form, &self.payloads[payload])?))
    }

    fn any_key(&self, rng: &mut SimRng) -> Key {
        (pick(rng, &FORMS), rng.next_usize_below(self.payloads.len()))
    }

    /// Read one blob through this store and through one that is opened to read.
    fn check_blob(&self, key: Key) -> Result<(), SimError> {
        let payload = &self.payloads[key.1];
        let expected = match self.state(key) {
            State::Whole => ArtifactLookup::Available(payload.clone()),
            State::Lost(status) => ArtifactLookup::Unavailable(status),
        };
        let digest = digest(key.0, payload)?;
        let reader = FileArtifactStore::open_readonly_with_max_bytes(&self.dir, self.limits.blob);
        check(self.store.get(&digest) == expected, "artifact_damage_lookup")?;
        check(reader.get(&digest) == expected, "artifact_damage_readonly_lookup")
    }

    fn check_used(&self) -> Result<(), SimError> {
        let counted = (self.store.stored_artifacts(), self.store.stored_total_bytes());
        check(counted == self.used, "artifact_damage_usage")?;
        // Others can delete a file, and the store does not see that. So it can count too many
        // files, but never too few.
        check(usage(&self.dir)?.0 <= counted.0, "artifact_damage_uncounted_file")
    }

    fn put(&mut self, key: Key, trouble: Trouble) -> Result<(), SimError> {
        let payload = self.payloads[key.1].clone();
        let len = u64::try_from(payload.len()).unwrap_or(u64::MAX);
        let before = names(&self.dir)?;
        let synced = Rc::new(Cell::new((false, false)));
        let target = self.path(key)?;
        let hook = {
            let synced = Rc::clone(&synced);
            move |file: &File| {
                let is_dir = file.metadata()?.is_dir();
                let broken = if is_dir { Trouble::DirectorySync } else { Trouble::FileSync };
                if trouble == broken {
                    return Err(io::Error::other("scripted sync failure"));
                }
                // The sync of the directory counts only when the blob is in its place.
                let (files, dirs) = synced.get();
                let is_blob = !is_dir && file.metadata()?.len() == len;
                synced.set((files || is_blob, dirs || is_dir && target.exists()));
                Ok(())
            }
        };
        let store = &mut self.store;
        let result = with_sync(Rc::new(hook), || put_as(store, key.0, &payload));
        let accepted = result.is_ok();
        check(
            result.map_or(true, |id| Some(&id) == digest(key.0, &payload).ok().as_ref()),
            "artifact_damage_digest",
        )?;

        let too_large = payload.len() > self.limits.blob;
        let full = self.used.0 >= self.limits.files || self.used.1 + len > self.limits.bytes;
        let durable = self.synced.contains(&key);
        let expected = match self.state(key) {
            _ if too_large => false,
            State::Whole => durable || trouble != Trouble::DirectorySync,
            ABSENT => !full && trouble == Trouble::None,
            State::Lost(_) => {
                self.report.refused_damaged += 1;
                false
            }
        };
        check(accepted == expected, "artifact_damage_put_result")?;

        let is_new = self.state(key) == ABSENT && !too_large && !full;
        if self.state(key) == ABSENT && !too_large && full {
            self.report.refused_at_limit += 1;
        }
        if is_new && trouble == Trouble::FileSync {
            self.report.failed_file_syncs += 1;
        } else if is_new {
            let _old = self.states.insert(key, State::Whole);
            self.used = (self.used.0 + 1, self.used.1 + len);
        }
        if accepted {
            self.report.accepted += 1;
            check(!is_new || synced.get() == (true, true), "artifact_damage_put_without_sync")?;
            check(durable || synced.get().1, "artifact_damage_put_without_directory_sync")?;
            let _new = self.synced.insert(key);
        }

        let mut expected = before;
        if is_new && trouble != Trouble::FileSync {
            let name = digest(key.0, &payload)?.storage_file_name();
            let _new = expected.insert(name);
        }
        check(names(&self.dir)? == expected, "artifact_damage_files_after_put")?;
        if is_new && trouble == Trouble::DirectorySync {
            self.report.failed_directory_syncs += 1;
            // Known flaw: `T-BUG-ARTIFACT-LIMIT-AFTER-FAILED-SYNC`. The store does not count this
            // blob until it is opened again. Remove the open with the fix.
            self.reopen()?;
        }
        Ok(())
    }

    fn damage(&mut self, key: Key, damage: Damage, rng: &mut SimRng) -> Result<(), SimError> {
        if self.state(key) != State::Whole {
            return Ok(());
        }
        let path = self.path(key)?;
        let payload = self.payloads[key.1].clone();
        let mut changed = payload.clone();
        let link = |target: PathBuf, content: Option<&[u8]>| {
            if let Some(content) = content {
                fs::write(&target, content)?;
            }
            fs::remove_file(&path)?;
            symlink(target, &path)
        };
        let outside = self.outside.join(format!("{:?}-{}", key.0, key.1));
        let state = match damage {
            Damage::Delete => fs::remove_file(&path).map(|()| ABSENT),
            Damage::Truncate => {
                let _last = changed.pop();
                let state = if changed == payload { State::Whole } else { BROKEN };
                fs::write(&path, changed).map(|()| state)
            }
            Damage::Append => {
                changed.push(b'\n');
                fs::write(&path, changed).map(|()| BROKEN)
            }
            Damage::Flip => {
                let state = if payload.is_empty() { State::Whole } else { BROKEN };
                if !payload.is_empty() {
                    let at = rng.next_usize_below(payload.len());
                    changed[at] ^= 1 << rng.next_usize_below(8);
                }
                fs::write(&path, changed).map(|()| state)
            }
            Damage::TooLarge => {
                changed.resize(self.limits.blob + 1, 0);
                fs::write(&path, changed).map(|()| BROKEN)
            }
            Damage::Directory => {
                fs::remove_file(&path).and_then(|()| fs::create_dir(&path)).map(|()| BROKEN)
            }
            Damage::LinkToOther => {
                changed.push(0);
                link(outside, Some(&changed)).map(|()| BROKEN)
            }
            Damage::LinkToSame => link(outside, Some(&payload)).map(|()| State::Whole),
            Damage::LinkToNothing => link(outside.with_extension("absent"), None).map(|()| ABSENT),
            Damage::Unreadable => {
                fs::set_permissions(&path, Permissions::from_mode(0o000)).map(|()| {
                    // The superuser can read it all the same.
                    if fs::read(&path).is_ok() { State::Whole } else { LOCKED }
                })
            }
        }
        .map_err(disk)?;
        let _old = self.states.insert(key, state);
        self.report.damaged += 1;
        self.check_blob(key)
    }

    /// Open again, with files of other processes in the directory.
    fn reopen_with_strays(&mut self, rng: &mut SimRng) -> Result<(), SimError> {
        let blob = digest(pick(rng, &FORMS), &bytes(rng, 9))?.storage_file_name();
        let own = std::process::id();
        let seq = rng.next_usize_below(1000);
        let dead = format!(".tmp-{blob}-{DEAD_PID}-{seq}");
        let kept = [
            format!(".tmp-{blob}-{own}-{seq}"),
            format!(".tmp-{blob}-0-{seq}"),
            format!(".tmp-{blob}-{DEAD_PID}-"),
            format!(".tmp-{blob}-{DEAD_PID}"),
            format!(".tmp-x{blob}-{DEAD_PID}-{seq}"),
            format!("{blob}.bak"),
        ];
        let kept = &kept[rng.next_usize_below(kept.len())];
        for name in [&dead, kept] {
            fs::write(self.dir.join(name), b"stray").map_err(disk)?;
        }
        let before = names(&self.dir)?;
        let _reader = FileArtifactStore::open_readonly(&self.dir);
        check(names(&self.dir)? == before, "artifact_damage_readonly_open_wrote")?;
        self.reopen()?;
        let mut expected = before;
        check(expected.remove(&dead), "artifact_damage_fixture")?;
        check(names(&self.dir)? == expected, "artifact_damage_open_swept_wrong_files")?;
        self.report.swept += 1;
        fs::remove_file(self.dir.join(kept)).map_err(disk)?;
        self.reopen()
    }

    fn reopen(&mut self) -> Result<(), SimError> {
        self.store = open(&self.dir, self.limits)?;
        self.used = usage(&self.dir)?;
        self.synced.clear();
        self.check_used()
    }

    /// A store that is opened to read refuses every put.
    fn put_readonly(&self, key: Key) -> Result<(), SimError> {
        let before = image(&self.dir)?;
        let mut reader =
            FileArtifactStore::open_readonly_with_max_bytes(&self.dir, self.limits.blob);
        let refused = put_as(&mut reader, key.0, &self.payloads[key.1]).is_err();
        check(refused, "artifact_damage_readonly_put_accepted")?;
        check(image(&self.dir)? == before, "artifact_damage_readonly_wrote")
    }

    fn step(&mut self, rng: &mut SimRng) -> Result<(), SimError> {
        let key = self.any_key(rng);
        match rng.next_usize_below(20) {
            0..=8 => self.put(key, Trouble::None)?,
            9 => self.put(key, Trouble::FileSync)?,
            10 => self.put(key, Trouble::DirectorySync)?,
            11 => self.put_readonly(key)?,
            12 => self.reopen()?,
            13 => self.reopen_with_strays(rng)?,
            _ => {
                let whole = self.states.iter().filter(|(_, state)| **state == State::Whole);
                let whole: Vec<Key> = whole.map(|(key, _)| *key).collect();
                if !whole.is_empty() {
                    self.damage(pick(rng, &whole), pick(rng, &DAMAGES), rng)?;
                }
            }
        }
        self.check_all()?;
        self.check_used()
    }

    fn check_all(&self) -> Result<(), SimError> {
        FORMS.into_iter().try_for_each(|form| {
            (0..self.payloads.len()).try_for_each(|payload| self.check_blob((form, payload)))
        })
    }
}

/// Run one seeded row of steps on one artifact directory.
pub(crate) fn run_artifact_damage_chaos(seed: u64) -> Result<ArtifactDamageReport, SimError> {
    let mut rng = SimRng::from_u64(seed ^ 0xa27f_ac7d_a3a6_e001);
    let root = Scratch::new()?;
    let mut world = World::new(&root.0, &mut rng)?;
    for _ in 0..STEPS {
        world.step(&mut rng)?;
    }
    Ok(world.report)
}

/// Bound to `spec/features/sim.feature` (`@SIM-34`).
#[test]
fn artifact_damage_is_always_seen_and_never_hidden() {
    let mut total = ArtifactDamageReport::default();
    for seed in 1u64..=12 {
        let report = run_artifact_damage_chaos(seed);
        assert!(report.is_ok(), "artifact damage seed {seed}: {report:?}");
        let report = report.unwrap_or_default();
        total.accepted += report.accepted;
        total.damaged += report.damaged;
        total.refused_damaged += report.refused_damaged;
        total.refused_at_limit += report.refused_at_limit;
        total.failed_file_syncs += report.failed_file_syncs;
        total.failed_directory_syncs += report.failed_directory_syncs;
        total.swept += report.swept;
    }
    let least = [
        total.accepted,
        total.damaged,
        total.refused_damaged,
        total.refused_at_limit,
        total.failed_file_syncs,
        total.failed_directory_syncs,
        total.swept,
    ];
    assert!(least.iter().all(|count| *count > 0), "{total:?}");
}
