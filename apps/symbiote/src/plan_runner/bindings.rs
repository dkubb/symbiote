//! Durable `plan_bindings.json` encoding, atomic link publication, rollback, and decoding.

use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::{self, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::Deserialize as _;
use symbiote_adapter_cli::{CliExecutionMode, WorkingDir};
use symbiote_kernel::{CapabilityId, ROOT_SCOPE_ID, ScopeInstanceId};
use symbiote_petri::TransitionId;
use symbiote_plan::{CompiledPlan, PlanStepKind, TaskBinding};
use symbiote_runtime::{
    FormatVersion, FormatVersionProbeError, PersistedArtifactKind, probe_json_format_version,
};
use symbiote_scheduler::Capacity;

use crate::cli::{CatalogMode, MAX_PLAN_CAPACITY, RunPlanOptions};
use crate::session::AppError;
use crate::status::{OpenReadOnlyRegularError, open_readonly_regular_file};

use super::platform::{
    PlanDirAnchor, PlanFileIdentity, PlanIdentityOutcome, PlanPathIdentityCheck,
    classify_plan_dir_and_file_identity, create_temp_plan_bindings_file,
};
use super::types::CompiledStepList;

pub(super) const PLAN_BINDINGS_FILE_NAME: &str = "plan_bindings.json";
pub(super) const MAX_PLAN_BINDINGS_BYTES: usize = 4 * 1024 * 1024;
static PLAN_BINDINGS_TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct PersistedPlanBinding {
    pub(super) capability_id: CapabilityId,
    pub(super) transition_id: TransitionId,
    pub(super) kind: PlanStepKind,
    pub(super) task_id: Option<String>,
    pub(super) title: Option<String>,
    pub(super) description: Option<String>,
    pub(super) git_branch: Option<String>,
    pub(super) working_dir: Option<String>,
}

pub(super) const fn default_legacy_plan_capacity() -> Capacity {
    Capacity::const_new::<1>()
}

verin::verus! {
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) enum PersistedCapacityError {
        MissingInVersionedBindings,
        ExceedsPlanMax,
    }

    pub(super) const fn resolve_persisted_capacity(
        format_version: FormatVersion,
        raw_capacity: Option<Capacity>,
    ) -> (out: Result<Capacity, PersistedCapacityError>)
        ensures
            match raw_capacity {
                Some(cap) => {
                    (cap@ <= MAX_PLAN_CAPACITY ==> out == Ok(cap))
                        && (cap@ > MAX_PLAN_CAPACITY
                            ==> out == Err(PersistedCapacityError::ExceedsPlanMax))
                }
                None => {
                    (format_version@ == 0
                        ==> match out {
                            Ok(c) => c@ == 1,
                            Err(_) => false,
                        })
                        && (format_version@ > 0
                            ==> out == Err(PersistedCapacityError::MissingInVersionedBindings))
                }
            },
    {
        match raw_capacity {
            Some(cap) => {
                if *cap.as_inner() > MAX_PLAN_CAPACITY {
                    Err(PersistedCapacityError::ExceedsPlanMax)
                } else {
                    Ok(cap)
                }
            }
            None => {
                if *format_version.as_inner() == 0 {
                    Ok(Capacity::const_new::<1>())
                } else {
                    Err(PersistedCapacityError::MissingInVersionedBindings)
                }
            }
        }
    }
}

fn deserialize_present_capacity<'de, D>(deserializer: D) -> Result<Option<Capacity>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Capacity::deserialize(deserializer).map(Some)
}

#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct RawPersistedPlanBindings {
    #[serde(default = "FormatVersion::legacy_v0")]
    format_version: FormatVersion,
    filter: String,
    #[serde(default)]
    worker_mode: CliExecutionMode,
    #[serde(default)]
    catalog: CatalogMode,
    #[serde(default)]
    provider: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    base_dir: Option<String>,
    #[serde(default, deserialize_with = "deserialize_present_capacity")]
    capacity: Option<Capacity>,
    bindings: Vec<PersistedPlanBinding>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub(super) struct PersistedPlanBindings {
    pub(super) format_version: FormatVersion,
    pub(super) filter: String,
    pub(super) worker_mode: CliExecutionMode,
    pub(super) catalog: CatalogMode,
    pub(super) provider: Option<String>,
    pub(super) model: Option<String>,
    pub(super) base_dir: Option<String>,
    pub(super) capacity: Capacity,
    pub(super) bindings: Vec<PersistedPlanBinding>,
}

/// Validated read-only status/reconcile view projected from `plan_bindings.json`.
///
/// Carries the persisted scheduler [`Capacity`] alongside the root-scope
/// synthetic `(TransitionId, CapabilityId)` keys for `PlanFork` and `PlanJoin`
/// so `sym status` and `sym reconcile` agree with `run-plan --resume`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PersistedStatusPlan {
    capacity: Capacity,
    synthetic_steps: BTreeSet<(TransitionId, CapabilityId)>,
}

impl PersistedStatusPlan {
    pub(crate) fn legacy_default() -> Self {
        Self { capacity: default_legacy_plan_capacity(), synthetic_steps: BTreeSet::new() }
    }

    #[must_use]
    pub(crate) const fn capacity(&self) -> Capacity {
        self.capacity
    }

    #[must_use]
    pub(crate) fn is_synthetic_step(
        &self,
        scope: ScopeInstanceId,
        transition: TransitionId,
        capability: CapabilityId,
    ) -> bool {
        scope == ROOT_SCOPE_ID && self.synthetic_steps.contains(&(transition, capability))
    }

    fn from_bindings(bindings: &PersistedPlanBindings) -> Self {
        let synthetic_steps = bindings
            .bindings
            .iter()
            .filter(|b| matches!(b.kind, PlanStepKind::PlanFork | PlanStepKind::PlanJoin))
            .map(|b| (b.transition_id, b.capability_id))
            .collect();
        Self { capacity: bindings.capacity, synthetic_steps }
    }
}

pub(super) fn build_persisted_plan_bindings(
    compiled: &CompiledPlan,
    steps: &CompiledStepList,
    options: &RunPlanOptions,
    capacity: Capacity,
    base_dir: &WorkingDir,
) -> PersistedPlanBindings {
    let bindings = steps
        .iter()
        .map(|step| {
            let cap = step.capability_id();
            let description = compiled
                .bindings()
                .get(&cap)
                .and_then(TaskBinding::description)
                .map(|desc| desc.as_str().to_owned());
            PersistedPlanBinding {
                capability_id: cap,
                transition_id: step.transition_id(),
                kind: step.kind(),
                task_id: step.task_id().map(|id| id.as_str().to_owned()),
                title: step.title().map(|t| t.as_str().to_owned()),
                description,
                git_branch: step.git_branch().map(|b| b.as_str().to_owned()),
                working_dir: step.working_dir().map(|d| d.as_str().to_owned()),
            }
        })
        .collect();
    PersistedPlanBindings {
        format_version: FormatVersion::CURRENT,
        filter: options.filter.as_str().to_owned(),
        worker_mode: options.worker_mode,
        catalog: options.catalog,
        provider: Some(options.provider.as_str().to_owned()),
        model: options.model.as_ref().map(|m| m.as_str().to_owned()),
        base_dir: Some(base_dir.as_str().to_owned()),
        capacity,
        bindings,
    }
}

pub(super) struct SerializedPlanBindings {
    bytes: Vec<u8>,
}

impl SerializedPlanBindings {
    pub(super) fn try_encode(bindings: &PersistedPlanBindings) -> Result<Self, AppError> {
        Self::try_encode_with(bindings, serde_json::to_vec)
    }

    pub(super) fn try_encode_with(
        bindings: &PersistedPlanBindings,
        encode: fn(&PersistedPlanBindings) -> serde_json::Result<Vec<u8>>,
    ) -> Result<Self, AppError> {
        let bytes = encode(bindings).map_err(|err| AppError::InvalidConfig {
            field: "plan_bindings",
            detail: format!("failed to serialize plan bindings: {err}"),
        })?;
        if bytes.len() > MAX_PLAN_BINDINGS_BYTES {
            return Err(AppError::InvalidConfig {
                field: "plan_bindings",
                detail: format!("plan bindings exceed maximum {MAX_PLAN_BINDINGS_BYTES} bytes"),
            });
        }
        Ok(Self { bytes })
    }

    pub(super) fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }
}

pub(super) fn remove_plan_path(path: &Path) -> io::Result<()> {
    fs::remove_file(path)
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal helper coordinates anchor, paths, checks, and cleanup callback"
)]
pub(super) fn verify_temp_plan_file_with_recovery(
    dir_anchor: &PlanDirAnchor,
    state_dir: &Path,
    file_identity: PlanFileIdentity,
    dir_check: Result<PlanPathIdentityCheck, AppError>,
    file_check: Result<PlanPathIdentityCheck, AppError>,
    tmp_path: &Path,
    operation: &'static str,
    remove_fn: &mut dyn FnMut(&Path) -> io::Result<()>,
) -> Result<(), AppError> {
    match classify_plan_dir_and_file_identity(dir_check, file_check, tmp_path, operation) {
        PlanIdentityOutcome::Matches => Ok(()),
        #[cfg(unix)]
        PlanIdentityOutcome::Unowned(err) => Err(err),
        PlanIdentityOutcome::MetadataError(primary) => {
            match remove_owned_plan_file_with(
                dir_anchor,
                state_dir,
                file_identity,
                tmp_path,
                remove_fn,
            ) {
                Ok(_) => Err(primary),
                Err(cleanup_err) => Err(AppError::Io {
                    operation,
                    detail: format!(
                        "{primary}; failed to remove temporary file `{}`: {cleanup_err}",
                        tmp_path.display()
                    ),
                }),
            }
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal helper coordinates anchor, paths, checks, and rollback callbacks"
)]
pub(super) fn verify_published_plan_target_with_recovery(
    dir_anchor: &PlanDirAnchor,
    state_dir: &Path,
    file_identity: PlanFileIdentity,
    dir_check: Result<PlanPathIdentityCheck, AppError>,
    file_check: Result<PlanPathIdentityCheck, AppError>,
    target_path: &Path,
    operation: &'static str,
    remove_fn: &mut dyn FnMut(&Path) -> io::Result<()>,
    sync_dir_fn: &mut dyn FnMut(&PlanDirAnchor, &Path) -> Result<(), AppError>,
) -> Result<(), AppError> {
    match classify_plan_dir_and_file_identity(dir_check, file_check, target_path, operation) {
        PlanIdentityOutcome::Matches => Ok(()),
        #[cfg(unix)]
        PlanIdentityOutcome::Unowned(err) => Err(err),
        PlanIdentityOutcome::MetadataError(primary) => {
            match rollback_owned_plan_file_with_sync(
                dir_anchor,
                state_dir,
                file_identity,
                target_path,
                remove_fn,
                sync_dir_fn,
            ) {
                Ok(()) => Err(primary),
                Err(rollback_err) => Err(AppError::Io {
                    operation,
                    detail: format!(
                        "{primary}; failed to roll back `{}`: {rollback_err}",
                        target_path.display()
                    ),
                }),
            }
        }
    }
}

pub(super) fn remove_owned_plan_file_for_check(
    dir_check: Result<PlanPathIdentityCheck, AppError>,
    file_check: Result<PlanPathIdentityCheck, AppError>,
    path: &Path,
    remove_fn: &mut dyn FnMut(&Path) -> io::Result<()>,
) -> Result<bool, String> {
    match dir_check {
        Ok(PlanPathIdentityCheck::Matches) => {}
        #[cfg(unix)]
        Ok(PlanPathIdentityCheck::Missing | PlanPathIdentityCheck::Mismatch) => {
            return Err(format!(
                "state directory was removed or replaced; refused to unlink `{}`",
                path.display()
            ));
        }
        Err(err) => return Err(err.to_string()),
    }
    match file_check {
        Ok(PlanPathIdentityCheck::Matches) => {
            remove_plan_file_ignoring_not_found_with(path, remove_fn)
                .map_err(|err| err.to_string())?;
            Ok(true)
        }
        #[cfg(unix)]
        Ok(PlanPathIdentityCheck::Missing) => Ok(false),
        #[cfg(unix)]
        Ok(PlanPathIdentityCheck::Mismatch) => {
            Err(format!("refused to unlink replaced `{}`", path.display()))
        }
        Err(err) => Err(err.to_string()),
    }
}

pub(super) fn remove_owned_plan_file_with(
    dir_anchor: &PlanDirAnchor,
    state_dir: &Path,
    file_identity: PlanFileIdentity,
    path: &Path,
    remove_fn: &mut dyn FnMut(&Path) -> io::Result<()>,
) -> Result<bool, String> {
    remove_owned_plan_file_for_check(
        dir_anchor.check_path(state_dir),
        file_identity.check_path(path),
        path,
        remove_fn,
    )
}

pub(super) fn rollback_owned_plan_file_with_sync(
    dir_anchor: &PlanDirAnchor,
    state_dir: &Path,
    file_identity: PlanFileIdentity,
    path: &Path,
    remove_fn: &mut dyn FnMut(&Path) -> io::Result<()>,
    sync_dir_fn: &mut dyn FnMut(&PlanDirAnchor, &Path) -> Result<(), AppError>,
) -> Result<(), String> {
    let removed =
        remove_owned_plan_file_with(dir_anchor, state_dir, file_identity, path, remove_fn)?;
    if removed {
        sync_dir_fn(dir_anchor, state_dir)
            .map_err(|err| format!("sync directory after rollback: {err}"))?;
    }
    Ok(())
}

pub(super) fn remove_plan_file_ignoring_not_found_dyn(
    path: &Path,
    remove: &mut dyn FnMut(&Path) -> io::Result<()>,
) -> io::Result<()> {
    match remove(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

pub(super) fn remove_plan_file_ignoring_not_found_with<R>(
    path: &Path,
    mut remove: R,
) -> io::Result<()>
where
    R: FnMut(&Path) -> io::Result<()>,
{
    remove_plan_file_ignoring_not_found_dyn(path, &mut remove)
}

pub(super) fn write_and_sync_plan_file(file: &mut File, bytes: &[u8]) -> io::Result<()> {
    file.write_all(bytes).and_then(|()| file.sync_all())
}

pub(super) struct PlanBindingsSaveOps<W, S, R> {
    pub(super) write_and_sync: W,
    pub(super) sync_dir: S,
    pub(super) remove: R,
}

pub(super) fn finish_plan_bindings_write_error(
    dir_anchor: &PlanDirAnchor,
    state_dir: &Path,
    tmp_identity: PlanFileIdentity,
    tmp_path: &Path,
    err: &io::Error,
    remove_fn: &mut dyn FnMut(&Path) -> io::Result<()>,
) -> AppError {
    let detail =
        match remove_owned_plan_file_with(dir_anchor, state_dir, tmp_identity, tmp_path, remove_fn)
        {
            Ok(_) => format!("`{}`: {err}", tmp_path.display()),
            Err(cleanup_err) => format!(
                "`{}`: {err}; failed to remove temporary file: {cleanup_err}",
                tmp_path.display()
            ),
        };
    AppError::Io { operation: "write temporary plan bindings file", detail }
}

pub(super) struct PublishedPlanBindings {
    #[cfg(unix)]
    file: File,
    state_dir: PathBuf,
    target_path: PathBuf,
    identity: PlanFileIdentity,
}

impl PublishedPlanBindings {
    pub(super) fn rollback_with(
        self,
        dir_anchor: &PlanDirAnchor,
        remove_fn: &mut dyn FnMut(&Path) -> io::Result<()>,
        sync_dir_fn: &mut dyn FnMut(&PlanDirAnchor, &Path) -> Result<(), AppError>,
    ) -> Result<(), AppError> {
        let res = rollback_owned_plan_file_with_sync(
            dir_anchor,
            &self.state_dir,
            self.identity,
            &self.target_path,
            remove_fn,
            sync_dir_fn,
        )
        .map_err(|detail| AppError::Io {
            operation: "roll back published plan bindings file",
            detail,
        });
        #[cfg(unix)]
        drop(self.file);
        res
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal helper coordinates anchor, paths, link results, and rollback ops"
)]
pub(super) fn finalize_plan_bindings_link_with_ops(
    state_dir: &Path,
    dir_anchor: &PlanDirAnchor,
    tmp_identity: PlanFileIdentity,
    tmp_path: &Path,
    target_path: &Path,
    link_res: io::Result<()>,
    unlink_res: Result<bool, String>,
    sync_dir: &mut dyn FnMut(&PlanDirAnchor, &Path) -> Result<(), AppError>,
    remove: &mut dyn FnMut(&Path) -> io::Result<()>,
) -> Result<(), AppError> {
    match (link_res, unlink_res) {
        (Ok(()), Ok(_)) => {
            verify_published_plan_target_with_recovery(
                dir_anchor,
                state_dir,
                tmp_identity,
                dir_anchor.check_path(state_dir),
                tmp_identity.check_path(target_path),
                target_path,
                "verify published plan bindings file",
                remove,
                sync_dir,
            )?;
            match sync_dir(dir_anchor, state_dir) {
                Ok(()) => verify_published_plan_target_with_recovery(
                    dir_anchor,
                    state_dir,
                    tmp_identity,
                    dir_anchor.check_path(state_dir),
                    tmp_identity.check_path(target_path),
                    target_path,
                    "verify published plan bindings file",
                    remove,
                    sync_dir,
                ),
                Err(sync_err) => match rollback_owned_plan_file_with_sync(
                    dir_anchor,
                    state_dir,
                    tmp_identity,
                    target_path,
                    remove,
                    sync_dir,
                ) {
                    Ok(()) => Err(sync_err),
                    Err(rollback_err) => Err(AppError::Io {
                        operation: "sync plan bindings directory",
                        detail: format!(
                            "{sync_err}; failed to roll back `{}`: {rollback_err}",
                            target_path.display()
                        ),
                    }),
                },
            }
        }
        (Ok(()), Err(unlink_err)) => {
            let detail = match rollback_owned_plan_file_with_sync(
                dir_anchor,
                state_dir,
                tmp_identity,
                target_path,
                remove,
                sync_dir,
            ) {
                Ok(()) => format!("`{}`: {unlink_err}", tmp_path.display()),
                Err(rollback_err) => format!(
                    "`{}`: {unlink_err}; failed to roll back `{}`: {rollback_err}",
                    tmp_path.display(),
                    target_path.display()
                ),
            };
            Err(AppError::Io { operation: "remove temporary plan bindings file", detail })
        }
        (Err(err), Ok(_)) => Err(AppError::Io {
            operation: "atomically publish plan bindings file",
            detail: format!("`{}`: {err}", target_path.display()),
        }),
        (Err(err), Err(unlink_err)) => Err(AppError::Io {
            operation: "atomically publish plan bindings file",
            detail: format!(
                "`{}`: {err}; failed to remove temporary file `{}`: {unlink_err}",
                target_path.display(),
                tmp_path.display()
            ),
        }),
    }
}

#[expect(
    clippy::type_complexity,
    reason = "internal helper coordinates dynamic save callbacks without introducing extra type aliases"
)]
fn save_plan_bindings_bytes_with_anchor_and_ops_dyn(
    state_dir: &Path,
    dir_anchor: &PlanDirAnchor,
    encoded: &SerializedPlanBindings,
    before_publish: Box<dyn FnOnce(&Path) + '_>,
    write_and_sync: Box<dyn FnOnce(&mut File, &[u8]) -> io::Result<()> + '_>,
    sync_dir: &mut dyn FnMut(&PlanDirAnchor, &Path) -> Result<(), AppError>,
    mut remove: &mut dyn FnMut(&Path) -> io::Result<()>,
) -> Result<PublishedPlanBindings, AppError> {
    dir_anchor.ensure_matches(state_dir)?;
    let seq = PLAN_BINDINGS_TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp_path =
        state_dir.join(format!(".{PLAN_BINDINGS_FILE_NAME}.tmp.{}.{seq}", std::process::id()));
    let target_path = state_dir.join(PLAN_BINDINGS_FILE_NAME);
    let (mut tmp_file, tmp_identity) =
        create_temp_plan_bindings_file(dir_anchor, state_dir, &tmp_path, &mut remove)?;
    let write_res = write_and_sync(&mut tmp_file, encoded.as_bytes());
    #[cfg(not(unix))]
    drop(tmp_file);
    if let Err(err) = write_res {
        let write_err = finish_plan_bindings_write_error(
            dir_anchor,
            state_dir,
            tmp_identity,
            &tmp_path,
            &err,
            remove,
        );
        #[cfg(unix)]
        drop(tmp_file);
        return Err(write_err);
    }
    before_publish(&tmp_path);
    if let Err(err) = verify_temp_plan_file_with_recovery(
        dir_anchor,
        state_dir,
        tmp_identity,
        dir_anchor.check_path(state_dir),
        tmp_identity.check_path(&tmp_path),
        &tmp_path,
        "atomically publish plan bindings file",
        remove,
    ) {
        #[cfg(unix)]
        drop(tmp_file);
        return Err(err);
    }
    let link_res = fs::hard_link(&tmp_path, &target_path);
    let unlink_res =
        remove_owned_plan_file_with(dir_anchor, state_dir, tmp_identity, &tmp_path, remove);
    let res = finalize_plan_bindings_link_with_ops(
        state_dir,
        dir_anchor,
        tmp_identity,
        &tmp_path,
        &target_path,
        link_res,
        unlink_res,
        sync_dir,
        remove,
    );
    match res {
        Ok(()) => Ok(PublishedPlanBindings {
            #[cfg(unix)]
            file: tmp_file,
            state_dir: state_dir.to_path_buf(),
            target_path,
            identity: tmp_identity,
        }),
        Err(err) => {
            #[cfg(unix)]
            drop(tmp_file);
            Err(err)
        }
    }
}

pub(super) fn save_plan_bindings_bytes_with_anchor_and_ops<W, S, R, B>(
    state_dir: &Path,
    dir_anchor: &PlanDirAnchor,
    encoded: &SerializedPlanBindings,
    before_publish: B,
    mut ops: PlanBindingsSaveOps<W, S, R>,
) -> Result<PublishedPlanBindings, AppError>
where
    W: FnOnce(&mut File, &[u8]) -> io::Result<()>,
    S: FnMut(&PlanDirAnchor, &Path) -> Result<(), AppError>,
    R: FnMut(&Path) -> io::Result<()>,
    B: FnOnce(&Path),
{
    save_plan_bindings_bytes_with_anchor_and_ops_dyn(
        state_dir,
        dir_anchor,
        encoded,
        Box::new(before_publish),
        Box::new(ops.write_and_sync),
        &mut ops.sync_dir,
        &mut ops.remove,
    )
}

#[cfg(test)]
pub(super) fn save_plan_bindings_bytes_with_ops<W, S, R>(
    state_dir: &Path,
    encoded: &SerializedPlanBindings,
    ops: PlanBindingsSaveOps<W, S, R>,
) -> Result<(), AppError>
where
    W: FnOnce(&mut File, &[u8]) -> io::Result<()>,
    S: FnMut(&PlanDirAnchor, &Path) -> Result<(), AppError>,
    R: FnMut(&Path) -> io::Result<()>,
{
    let dir_anchor = PlanDirAnchor::open(state_dir)?;
    save_plan_bindings_bytes_with_anchor_and_ops(state_dir, &dir_anchor, encoded, |_| {}, ops)
        .map(|_| ())
}

pub(super) fn save_plan_bindings_bytes_with_anchor_and_dir_sync<F>(
    state_dir: &Path,
    dir_anchor: &PlanDirAnchor,
    encoded: &SerializedPlanBindings,
    sync_dir_fn: F,
) -> Result<PublishedPlanBindings, AppError>
where
    F: FnMut(&PlanDirAnchor, &Path) -> Result<(), AppError>,
{
    save_plan_bindings_bytes_with_anchor_and_ops(
        state_dir,
        dir_anchor,
        encoded,
        |_| {},
        PlanBindingsSaveOps {
            write_and_sync: write_and_sync_plan_file,
            sync_dir: sync_dir_fn,
            remove: remove_plan_path,
        },
    )
}

#[cfg(test)]
pub(super) fn save_plan_bindings_bytes_with_dir_sync<F>(
    state_dir: &Path,
    encoded: &SerializedPlanBindings,
    sync_dir_fn: F,
) -> Result<(), AppError>
where
    F: FnMut(&PlanDirAnchor, &Path) -> Result<(), AppError>,
{
    let dir_anchor = PlanDirAnchor::open(state_dir)?;
    save_plan_bindings_bytes_with_anchor_and_dir_sync(state_dir, &dir_anchor, encoded, sync_dir_fn)
        .map(|_| ())
}

#[cfg(test)]
pub(super) fn save_plan_bindings_with_dir_sync<F>(
    state_dir: &Path,
    bindings: &PersistedPlanBindings,
    sync_dir_fn: F,
) -> Result<(), AppError>
where
    F: FnMut(&PlanDirAnchor, &Path) -> Result<(), AppError>,
{
    let encoded = SerializedPlanBindings::try_encode(bindings)?;
    save_plan_bindings_bytes_with_dir_sync(state_dir, &encoded, sync_dir_fn)
}

#[cfg(test)]
pub(super) fn save_plan_bindings(
    state_dir: &Path,
    bindings: &PersistedPlanBindings,
) -> Result<(), AppError> {
    save_plan_bindings_with_dir_sync(state_dir, bindings, PlanDirAnchor::sync_all)
}

pub(super) fn decode_plan_bindings_bytes(
    bytes: &[u8],
    path: &Path,
) -> Result<PersistedPlanBindings, AppError> {
    let probed_version = probe_json_format_version(bytes, PersistedArtifactKind::PlanBindings)
        .map_err(|err| match err {
            FormatVersionProbeError::Unsupported(unsupported) => {
                AppError::UnsupportedFormatVersion(unsupported)
            }
            FormatVersionProbeError::InvalidField(msg) => AppError::InvalidConfig {
                field: "format_version",
                detail: format!(
                    "corrupt `{PLAN_BINDINGS_FILE_NAME}` at `{}`: {msg}",
                    path.display()
                ),
            },
            FormatVersionProbeError::MalformedJson(msg) => AppError::InvalidConfig {
                field: "state_dir",
                detail: format!(
                    "corrupt `{PLAN_BINDINGS_FILE_NAME}` at `{}`: {msg}",
                    path.display()
                ),
            },
        })?;
    let raw: RawPersistedPlanBindings =
        serde_json::from_slice(bytes).map_err(|err| AppError::InvalidConfig {
            field: "state_dir",
            detail: format!("corrupt `{PLAN_BINDINGS_FILE_NAME}` at `{}`: {err}", path.display()),
        })?;
    let capacity = resolve_persisted_capacity(probed_version, raw.capacity).map_err(|err| {
        let detail = match err {
            PersistedCapacityError::MissingInVersionedBindings => format!(
                "missing required `capacity` field in format_version {} `{PLAN_BINDINGS_FILE_NAME}` at `{}`",
                probed_version.as_u8(),
                path.display()
            ),
            PersistedCapacityError::ExceedsPlanMax => format!(
                "`capacity` in `{PLAN_BINDINGS_FILE_NAME}` at `{}` exceeds maximum {MAX_PLAN_CAPACITY}",
                path.display()
            ),
        };
        AppError::InvalidConfig { field: "capacity", detail }
    })?;
    Ok(PersistedPlanBindings {
        format_version: raw.format_version,
        filter: raw.filter,
        worker_mode: raw.worker_mode,
        catalog: raw.catalog,
        provider: raw.provider,
        model: raw.model,
        base_dir: raw.base_dir,
        capacity,
        bindings: raw.bindings,
    })
}

pub(super) fn read_bounded_plan_bindings(
    reader: &mut dyn io::Read,
    path: &Path,
) -> Result<Vec<u8>, AppError> {
    let limit = u64::try_from(MAX_PLAN_BINDINGS_BYTES).unwrap_or(u64::MAX).saturating_add(1);
    let mut bytes = Vec::new();
    let _ = reader.take(limit).read_to_end(&mut bytes).map_err(|err| AppError::Io {
        operation: "read plan bindings file",
        detail: format!("`{}`: {err}", path.display()),
    })?;
    if bytes.len() > MAX_PLAN_BINDINGS_BYTES {
        return Err(AppError::InvalidConfig {
            field: "state_dir",
            detail: format!(
                "`{PLAN_BINDINGS_FILE_NAME}` exceeds maximum {MAX_PLAN_BINDINGS_BYTES} bytes"
            ),
        });
    }
    Ok(bytes)
}

fn load_plan_bindings_optional(
    state_dir: &Path,
) -> Result<Option<PersistedPlanBindings>, AppError> {
    let path = state_dir.join(PLAN_BINDINGS_FILE_NAME);
    let mut file = match open_readonly_regular_file(&path) {
        Ok(file) => file,
        Err(OpenReadOnlyRegularError::NotFound) => return Ok(None),
        Err(OpenReadOnlyRegularError::NonRegular) => {
            return Err(AppError::Io {
                operation: "open plan bindings file",
                detail: format!("`{}`: path is not a regular file", path.display()),
            });
        }
        Err(OpenReadOnlyRegularError::DanglingSymlink(err) | OpenReadOnlyRegularError::Io(err)) => {
            return Err(AppError::Io {
                operation: "open plan bindings file",
                detail: format!("`{}`: {err}", path.display()),
            });
        }
    };
    let bytes = read_bounded_plan_bindings(&mut file, &path)?;
    decode_plan_bindings_bytes(&bytes, &path).map(Some)
}

pub(super) fn load_plan_bindings(state_dir: &Path) -> Result<PersistedPlanBindings, AppError> {
    let path = state_dir.join(PLAN_BINDINGS_FILE_NAME);
    load_plan_bindings_optional(state_dir)?.ok_or_else(|| AppError::InvalidConfig {
        field: "state_dir",
        detail: format!(
            "cannot resume without persisted `{PLAN_BINDINGS_FILE_NAME}` at `{}`",
            path.display()
        ),
    })
}

pub(crate) fn load_persisted_status_plan(
    state_dir: &Path,
) -> Result<PersistedStatusPlan, AppError> {
    match load_plan_bindings_optional(state_dir)? {
        Some(bindings) => Ok(PersistedStatusPlan::from_bindings(&bindings)),
        None => Ok(PersistedStatusPlan::legacy_default()),
    }
}
