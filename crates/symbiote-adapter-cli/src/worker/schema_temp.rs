//! Temporary Codex output-schema file allocation and bounded stale-directory sweeping.

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};

use symbiote_runtime::TempIdPort;

use crate::provider::{CliProviderKind, OutputSchemaPath};
#[cfg(unix)]
use crate::runner::{Answer, CommandArg, CommandArgs, ProgramName, Reads, ask};
#[cfg(unix)]
use crate::static_command_arg;

pub(super) const CODEX_SCHEMA_DIR_PREFIX: &str = "symbiote-codex-schema-";
pub(super) const CODEX_SCHEMA_FILE_NAME: &str = "provider-response.schema.json";
pub(super) const MAX_STALE_SCHEMA_SWEEP_ENTRIES: usize = 256;
pub(super) const MAX_SCHEMA_DIR_ALLOC_ATTEMPTS: usize = 256;

pub(super) struct ActiveSchemaSweep {
    base: PathBuf,
    iter: fs::ReadDir,
}

pub(super) struct SchemaSweepCursor {
    pub(super) state: std::sync::Mutex<Option<ActiveSchemaSweep>>,
}

impl SchemaSweepCursor {
    pub(super) const fn new() -> Self {
        Self { state: std::sync::Mutex::new(None) }
    }
}

static STALE_SCHEMA_SWEEP_CURSOR: SchemaSweepCursor = SchemaSweepCursor::new();

pub(super) fn is_ascii_digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

pub(super) fn is_hex_nonce(s: &str) -> bool {
    s.len() == 16 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

pub(super) fn parse_codex_schema_dir_pid(dir_name: &str) -> Option<crate::runner::PosixPid> {
    let rest = dir_name.strip_prefix(CODEX_SCHEMA_DIR_PREFIX)?;
    let (pid_str, tail) = rest.split_once('-')?;
    if !is_ascii_digits(pid_str) {
        return None;
    }
    let valid_suffix = match tail.split_once('-') {
        // Legacy 2-part: `<pid>-<seq>`
        None => is_ascii_digits(tail),
        // Current 3-part: `<pid>-<16hex-nonce>-<seq>` or legacy 3-part: `<pid>-<seq>-<nanos>`
        Some((second, third_str)) => {
            !third_str.contains('-')
                && (is_hex_nonce(second) || is_ascii_digits(second))
                && is_ascii_digits(third_str)
        }
    };
    if !valid_suffix {
        return None;
    }
    pid_str.parse::<u32>().ok().and_then(crate::runner::PosixPid::try_from_u32)
}

#[cfg(unix)]
pub(super) fn says_that_process_is_dead(answer: &Answer) -> bool {
    !answer.succeeded && answer.text.contains("No such process")
}

/// No answer is an error and never counts as a dead process.
pub(super) fn is_process_dead(pid: crate::runner::PosixPid) -> io::Result<bool> {
    #[cfg(unix)]
    {
        let args = CommandArgs::from_validated_array([
            static_command_arg!("-0"),
            static_command_arg!("--"),
            CommandArg::from(pid.as_u32()),
        ]);
        ask(&ProgramName::KILL, &args, Reads::Stderr)
            .map(|answer| says_that_process_is_dead(&answer))
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        Ok(false)
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct SchemaSweepStats {
    pub(super) scanned: usize,
    pub(super) inspected: usize,
    pub(super) removed: usize,
}

pub(super) fn try_remove_stale_schema_dir(dir_path: &Path) -> bool {
    let Ok(meta) = fs::symlink_metadata(dir_path) else {
        return false;
    };
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return false;
    }
    let schema_path = dir_path.join(CODEX_SCHEMA_FILE_NAME);
    if let Ok(file_meta) = fs::symlink_metadata(&schema_path)
        && !file_meta.file_type().is_symlink()
        && file_meta.is_file()
    {
        drop(fs::remove_file(&schema_path));
    }
    fs::remove_dir(dir_path).is_ok()
}

/// Returns `true` when the sweep reaches the end of the directory iterator.
///
/// The first missing helper answer ends the sweep immediately so bounded timeouts
/// cannot compound across entries; the next sweep resumes after that entry.
pub(super) fn sweep_stale_schema_entries(
    entries: &mut dyn Iterator<Item = io::Result<(std::ffi::OsString, PathBuf)>>,
    current_pid: u32,
    scan_budget: usize,
    is_dead: &mut dyn FnMut(crate::runner::PosixPid) -> io::Result<bool>,
    pid_dead_cache: &mut BTreeMap<crate::runner::PosixPid, bool>,
    stats: &mut SchemaSweepStats,
) -> bool {
    while stats.scanned < scan_budget {
        match entries.next() {
            None => return true,
            Some(Err(_)) => {
                stats.scanned += 1;
            }
            Some(Ok((name, path))) => {
                stats.scanned += 1;
                stats.inspected += 1;

                let Some(name_str) = name.to_str() else {
                    continue;
                };
                let Some(entry_pid) = parse_codex_schema_dir_pid(name_str) else {
                    continue;
                };
                if entry_pid.as_u32() == current_pid {
                    continue;
                }
                let dead = match pid_dead_cache.get(&entry_pid) {
                    Some(dead) => *dead,
                    None => match is_dead(entry_pid) {
                        Ok(dead) => *pid_dead_cache.entry(entry_pid).or_insert(dead),
                        Err(_) => return false,
                    },
                };
                if dead && try_remove_stale_schema_dir(&path) {
                    stats.removed += 1;
                }
            }
        }
    }
    false
}

pub(super) fn sweep_stale_schema_dirs_with_cursor(
    base: &Path,
    current_pid: u32,
    cursor: &SchemaSweepCursor,
) -> SchemaSweepStats {
    let mut stats = SchemaSweepStats::default();
    let mut pid_dead_cache = BTreeMap::<crate::runner::PosixPid, bool>::new();
    let Ok(mut guard) = cursor.state.lock() else {
        return stats;
    };

    if guard.as_ref().is_some_and(|active| active.base != base) {
        *guard = None;
    }

    let active = if let Some(active) = guard.as_mut() {
        active
    } else {
        let Ok(iter) = fs::read_dir(base) else {
            return stats;
        };
        guard.insert(ActiveSchemaSweep { base: base.to_path_buf(), iter })
    };

    let mut mapped = (&mut active.iter)
        .map(|entry| entry.map(|dir_entry| (dir_entry.file_name(), dir_entry.path())));
    let hit_eof = sweep_stale_schema_entries(
        &mut mapped,
        current_pid,
        MAX_STALE_SCHEMA_SWEEP_ENTRIES,
        &mut is_process_dead,
        &mut pid_dead_cache,
        &mut stats,
    );

    if hit_eof {
        *guard = None;
    }

    stats
}

pub(super) fn sweep_stale_schema_dirs(base: &Path, current_pid: u32) {
    let _ = sweep_stale_schema_dirs_with_cursor(base, current_pid, &STALE_SCHEMA_SWEEP_CURSOR);
}

/// Exclusively created RAII JSON Schema file passed to `codex exec --output-schema`.
///
/// Allocates a fresh directory via atomic `fs::create_dir` using a monotonic
/// process-scoped counter (zero wall-clock dependency), sweeps stale schema
/// directories left behind by dead PIDs after abnormal exits, and creates the
/// schema file via `OpenOptions::create_new(true)` so pre-existing files are
/// never overwritten or removed. Removes only its own file and directory on drop.
#[derive(Debug)]
pub(super) struct CodexSchemaTempFile {
    pub(super) dir: PathBuf,
    pub(super) file: PathBuf,
    arg: OutputSchemaPath,
}

impl CodexSchemaTempFile {
    pub(super) fn create_with_temp_id<T: TempIdPort>(temp_id: &T) -> io::Result<Self> {
        let schema_json = CliProviderKind::Codex.schema_profile().json_schema().to_string();
        let base = temp_id.temp_dir();
        Self::create_in_with_temp_id(&base, &schema_json, temp_id)
    }

    pub(super) fn create_in_with_temp_id<T: TempIdPort>(
        base: &Path,
        schema_json: &str,
        temp_id: &T,
    ) -> io::Result<Self> {
        let pid = temp_id.owner_id().get();
        sweep_stale_schema_dirs(base, pid);
        Self::create_in_with_hooks(
            base,
            schema_json,
            temp_id,
            MAX_SCHEMA_DIR_ALLOC_ATTEMPTS,
            &mut |path| fs::canonicalize(path),
        )
    }

    pub(super) fn create_in_with_hooks(
        base: &Path,
        schema_json: &str,
        temp_id: &dyn TempIdPort,
        max_attempts: usize,
        canonicalize_dir: &mut dyn FnMut(&Path) -> io::Result<PathBuf>,
    ) -> io::Result<Self> {
        let pid = temp_id.owner_id().get();
        for attempt in 0..max_attempts {
            let seq = temp_id.next_seq();
            let nonce = temp_id.next_nonce(u64::try_from(attempt).unwrap_or(u64::MAX));
            let dir = base.join(format!("{CODEX_SCHEMA_DIR_PREFIX}{pid}-{nonce:016x}-{seq}"));
            match fs::create_dir(&dir) {
                Ok(()) => {
                    let canonical_dir = match canonicalize_dir(&dir) {
                        Ok(path) => path,
                        Err(err) => {
                            drop(fs::remove_dir(&dir));
                            return Err(err);
                        }
                    };
                    let file = canonical_dir.join(CODEX_SCHEMA_FILE_NAME);
                    return Self::write_exclusive(canonical_dir.clone(), file, schema_json)
                        .inspect_err(|_| {
                            drop(fs::remove_dir(&canonical_dir));
                        });
                }
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
                Err(err) => return Err(err),
            }
        }
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "exhausted attempts to allocate exclusive codex output-schema temp directory",
        ))
    }

    pub(super) fn write_exclusive(
        dir: PathBuf,
        file: PathBuf,
        schema_json: &str,
    ) -> io::Result<Self> {
        Self::write_exclusive_with_writer(dir, file, schema_json, &mut |path| {
            OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(path)
                .map(|file_handle| Box::new(file_handle) as Box<dyn io::Write>)
        })
    }

    pub(super) fn write_exclusive_with_writer(
        dir: PathBuf,
        file: PathBuf,
        schema_json: &str,
        open_writer: &mut dyn FnMut(&Path) -> io::Result<Box<dyn io::Write>>,
    ) -> io::Result<Self> {
        let raw_path = file.to_str().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "codex output-schema temp path is not valid UTF-8",
            )
        })?;
        let mut file_created = false;
        let write_result = (|| -> io::Result<OutputSchemaPath> {
            let mut handle = open_writer(&file)?;
            file_created = true;
            handle.write_all(schema_json.as_bytes())?;
            handle.flush()?;
            OutputSchemaPath::try_new(raw_path.to_owned())
                .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err.to_string()))
        })();

        match write_result {
            Ok(arg) => Ok(Self { dir, file, arg }),
            Err(err) => {
                if file_created {
                    drop(fs::remove_file(&file));
                }
                Err(err)
            }
        }
    }

    pub(super) const fn arg(&self) -> &OutputSchemaPath {
        &self.arg
    }
}

impl Drop for CodexSchemaTempFile {
    fn drop(&mut self) {
        drop(fs::remove_file(&self.file));
        drop(fs::remove_dir(&self.dir));
    }
}
