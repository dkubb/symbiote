//! Atomic JSON snapshot persistence for `contexts.json`.

use core::hash::Hash;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use symbiote_context::{Context, ContextId, ContextItemBytes, ContextStore};

use crate::domain::{FormatVersion, PersistedArtifactKind};
use crate::event_store::StoreError;
use crate::temp_id::{OsTempIdPort, TempIdPort};

use super::locking::{
    attach_cleanup_error, ensure_dir_durable_with, io_backend_error, parent_dir_or_dot,
    remove_file_ignoring_not_found_with, remove_path,
};
use super::platform::{OpenReadOnlyRegularError, open_readonly_regular_file, sync_dir};
use super::wire::{check_json_nesting_depth, probe_store_format_version};
use super::{MAX_CONTEXTS_FILE_BYTES, MAX_JSON_NESTING_DEPTH};

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(
    deny_unknown_fields,
    bound(deserialize = "Item: serde::Deserialize<'de> + ContextItemBytes")
)]
pub(super) struct ContextEntryWire<Item> {
    id: ContextId,
    context: Context<Item>,
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(
    deny_unknown_fields,
    bound(deserialize = "Item: serde::Deserialize<'de> + ContextItemBytes")
)]
pub(super) struct ContextStoreSnapshotWire<Item> {
    #[serde(default = "FormatVersion::legacy_v0")]
    pub(super) format_version: FormatVersion,
    pub(super) next_id: Option<ContextId>,
    pub(super) entries: Vec<ContextEntryWire<Item>>,
}

/// Atomically persist `store` as JSON to `path` via temp-file, [`File::sync_all`],
/// and [`fs::rename`].
///
/// Creates the parent directory when absent and preserves exact [`ContextId`]
/// assignments in ascending order.
///
/// # Errors
///
/// Returns [`StoreError::RecordTooLarge`] when serialization exceeds
/// [`MAX_CONTEXTS_FILE_BYTES`], or [`StoreError::Backend`] when `path` is
/// invalid or disk write, sync, or atomic rename fails.
pub fn save_context_store<Item: Clone + Eq + serde::Serialize>(
    path: impl AsRef<Path>,
    store: &ContextStore<Item>,
) -> Result<(), StoreError> {
    save_context_store_with_temp_id(path, store, &OsTempIdPort::new())
}

/// Atomically persist `store` as JSON to `path` using an injected [`TempIdPort`]
/// for deterministic temporary file naming.
///
/// # Errors
///
/// Returns [`StoreError::RecordTooLarge`] when serialization exceeds
/// [`MAX_CONTEXTS_FILE_BYTES`], or [`StoreError::Backend`] when `path` is
/// invalid or disk write, sync, or atomic rename fails.
pub fn save_context_store_with_temp_id<Item: Clone + Eq + serde::Serialize, T: TempIdPort>(
    path: impl AsRef<Path>,
    store: &ContextStore<Item>,
    temp_id: &T,
) -> Result<(), StoreError> {
    save_context_store_with_limit_and_temp_id(
        path.as_ref(),
        store,
        MAX_CONTEXTS_FILE_BYTES,
        temp_id,
    )
}

#[cfg(test)]
pub(super) fn save_context_store_with_limit<Item: Clone + Eq + serde::Serialize>(
    path: &Path,
    store: &ContextStore<Item>,
    max_bytes: usize,
) -> Result<(), StoreError> {
    save_context_store_with_limit_and_temp_id(path, store, max_bytes, &OsTempIdPort::new())
}

pub(super) fn save_context_store_with_limit_and_temp_id<
    Item: Clone + Eq + serde::Serialize,
    T: TempIdPort,
>(
    path: &Path,
    store: &ContextStore<Item>,
    max_bytes: usize,
    temp_id: &T,
) -> Result<(), StoreError> {
    let (parent, file_name) = resolve_context_target(path)?;

    let snapshot = ContextStoreSnapshotWire {
        format_version: FormatVersion::CURRENT,
        next_id: store.next_id(),
        entries: store
            .entries()
            .into_iter()
            .map(|(id, context)| ContextEntryWire { id, context })
            .collect(),
    };
    let bytes = encode_context_snapshot(&snapshot, max_bytes)?;
    ensure_dir_durable_with(parent, "create context store directory", sync_dir)?;
    let tmp_path = next_temp_path_with(parent, file_name, temp_id);
    write_temp_and_rename(&tmp_path, path, &bytes)
}

pub(super) fn resolve_context_target(path: &Path) -> Result<(&Path, &str), StoreError> {
    let Some(file_name) = path.file_name().and_then(|name| name.to_str()) else {
        return Err(StoreError::Backend(format!(
            "context store path `{}` must end with a valid UTF-8 file name",
            path.display()
        )));
    };
    let parent = parent_dir_or_dot(path);
    Ok((parent, file_name))
}

/// Load a durable [`ContextStore`] JSON snapshot from `path`.
///
/// Returns an empty [`ContextStore`] when `path` does not yet exist. Fails closed
/// on corrupt or truncated JSON, unknown fields, duplicate [`ContextId`]s,
/// [`Context`] payloads exceeding `MAX_CONTEXT_ITEMS`, or files larger than
/// [`MAX_CONTEXTS_FILE_BYTES`].
///
/// # Errors
///
/// Returns [`StoreError::Backend`] when reading or validating `path` fails.
pub fn load_context_store<Item: serde::de::DeserializeOwned + Eq + Hash + ContextItemBytes>(
    path: impl AsRef<Path>,
) -> Result<ContextStore<Item>, StoreError> {
    load_context_store_with_limit(path.as_ref(), MAX_CONTEXTS_FILE_BYTES)
}

fn finalize_context_snapshot_bytes(
    encoded: Result<Vec<u8>, serde_json::Error>,
    max_bytes: usize,
) -> Result<Vec<u8>, StoreError> {
    let bytes = encoded.map_err(|err| {
        StoreError::InvalidRecord(format!("failed to serialize context store: {err}"))
    })?;
    if bytes.len() > max_bytes {
        return Err(StoreError::RecordTooLarge { actual: bytes.len(), limit: max_bytes });
    }
    check_json_nesting_depth(&bytes, MAX_JSON_NESTING_DEPTH)?;
    Ok(bytes)
}

pub(super) fn encode_context_snapshot<T: serde::Serialize>(
    snapshot: &T,
    max_bytes: usize,
) -> Result<Vec<u8>, StoreError> {
    finalize_context_snapshot_bytes(serde_json::to_vec(snapshot), max_bytes)
}

pub(super) fn next_temp_path(parent: &Path, file_name: &str) -> PathBuf {
    next_temp_path_with(parent, file_name, &OsTempIdPort::new())
}

pub(super) fn next_temp_path_with<T: TempIdPort>(
    parent: &Path,
    file_name: &str,
    temp_id: &T,
) -> PathBuf {
    let owner_id = temp_id.owner_id().get();
    let seq = temp_id.next_seq();
    parent.join(format!(".{file_name}.tmp.{owner_id}.{seq}"))
}

pub(super) fn write_temp_and_rename(
    tmp_path: &Path,
    target_path: &Path,
    bytes: &[u8],
) -> Result<(), StoreError> {
    let tmp_file =
        OpenOptions::new().create_new(true).write(true).open(tmp_path).map_err(|err| {
            io_backend_error("create temporary context store file", tmp_path, &err)
        })?;
    write_sync_and_rename(tmp_file, tmp_path, target_path, bytes)
}

pub(super) fn write_sync_and_rename(
    tmp_file: File,
    tmp_path: &Path,
    target_path: &Path,
    bytes: &[u8],
) -> Result<(), StoreError> {
    write_sync_and_rename_with_remove_dyn(tmp_file, tmp_path, target_path, bytes, &mut remove_path)
}

#[cfg(test)]
pub(super) fn write_sync_and_rename_with_remove<R>(
    tmp_file: File,
    tmp_path: &Path,
    target_path: &Path,
    bytes: &[u8],
    mut remove_fn: R,
) -> Result<(), StoreError>
where
    R: FnMut(&Path) -> io::Result<()>,
{
    write_sync_and_rename_with_remove_dyn(tmp_file, tmp_path, target_path, bytes, &mut remove_fn)
}

fn write_sync_and_rename_with_remove_dyn(
    mut tmp_file: File,
    tmp_path: &Path,
    target_path: &Path,
    bytes: &[u8],
    remove_fn: &mut dyn FnMut(&Path) -> io::Result<()>,
) -> Result<(), StoreError> {
    let write_res = tmp_file
        .write_all(bytes)
        .and_then(|()| tmp_file.sync_all())
        .map_err(|err| io_backend_error("write temporary context store file", tmp_path, &err));
    drop(tmp_file);

    if let Err(err) = write_res {
        return Err(match remove_file_ignoring_not_found_with(tmp_path, remove_fn) {
            Ok(()) => err,
            Err(cleanup_err) => attach_cleanup_error(
                &err,
                "remove temporary context store file",
                tmp_path,
                &cleanup_err,
            ),
        });
    }

    if let Err(err) = fs::rename(tmp_path, target_path) {
        let primary = io_backend_error("atomically rename context store", target_path, &err);
        return Err(match remove_file_ignoring_not_found_with(tmp_path, remove_fn) {
            Ok(()) => primary,
            Err(cleanup_err) => attach_cleanup_error(
                &primary,
                "remove temporary context store file",
                tmp_path,
                &cleanup_err,
            ),
        });
    }
    sync_dir(parent_dir_or_dot(target_path))
}

pub(super) fn read_bounded_reader(
    reader: &mut dyn Read,
    max_bytes: usize,
    path: &Path,
) -> Result<Vec<u8>, StoreError> {
    let limit = u64::try_from(max_bytes).unwrap_or(u64::MAX).saturating_add(1);
    let mut bytes = Vec::new();
    let _ = reader
        .take(limit)
        .read_to_end(&mut bytes)
        .map_err(|err| io_backend_error("read context store", path, &err))?;
    if bytes.len() > max_bytes {
        return Err(StoreError::Backend(format!(
            "context store `{}` exceeds {max_bytes} bytes",
            path.display()
        )));
    }
    Ok(bytes)
}

pub(super) fn load_context_store_with_limit<
    Item: serde::de::DeserializeOwned + Eq + Hash + ContextItemBytes,
>(
    path: &Path,
    max_bytes: usize,
) -> Result<ContextStore<Item>, StoreError> {
    let mut file = match open_readonly_regular_file(path) {
        Ok(file) => file,
        Err(OpenReadOnlyRegularError::NotFound) => return Ok(ContextStore::new()),
        Err(OpenReadOnlyRegularError::NonRegular) => {
            return Err(StoreError::Backend(format!(
                "failed to open context store `{}`: path is not a regular file",
                path.display()
            )));
        }
        Err(OpenReadOnlyRegularError::DanglingSymlink(err) | OpenReadOnlyRegularError::Io(err)) => {
            return Err(io_backend_error("open context store", path, &err));
        }
    };

    let bytes = read_bounded_reader(&mut file, max_bytes, path)?;

    let _format_version = probe_store_format_version(
        &bytes,
        PersistedArtifactKind::ContextSnapshot,
        &format!("context store `{}`", path.display()),
    )?;
    let snapshot: ContextStoreSnapshotWire<Item> =
        serde_json::from_slice(&bytes).map_err(|err| {
            StoreError::Backend(format!("corrupt context store `{}`: {err}", path.display()))
        })?;
    let _ = snapshot.format_version;
    ContextStore::from_entries_with_next_id(
        snapshot.entries.into_iter().map(|entry| (entry.id, entry.context)),
        snapshot.next_id,
    )
    .map_err(|err| {
        StoreError::Backend(format!("invalid context store `{}`: {err}", path.display()))
    })
}
