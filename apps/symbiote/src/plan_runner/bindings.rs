//! Durable `plan_bindings.json` encoding, atomic link publication, rollback, and decoding.

use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::{self, Read as _, Write as _};
use std::path::{Path, PathBuf};

use serde::Deserialize as _;
use symbiote_adapter_cli::{
    ChildEnvPolicyError, CliExecutionMode, OperationalEnvVarName, SecretEnvVarName, WorkingDir,
};
use symbiote_adapter_llm::ModelName;
use symbiote_kernel::{CapabilityId, ExecutionView, ROOT_SCOPE_ID, ScopeInstanceId};
use symbiote_petri::TransitionId;
use symbiote_plan::{CompiledPlan, PlanStepKind, TaskBinding};
#[cfg(test)]
use symbiote_runtime::OsTempIdPort;
use symbiote_runtime::{
    FormatVersion, FormatVersionProbeError, PersistedArtifactKind, TempIdPort,
    probe_json_format_version,
};
use symbiote_scheduler::{Capacity, CausalFifoRanker, SchedulerPolicy};

use crate::cli::{
    CatalogMode, CliEnvPassthrough, CliProviderChoice, MAX_PLAN_CAPACITY, PlanCapacity,
    PlanFilterMode, RunPlanOptions, TaskTimeout,
};
use crate::session::AppError;
use crate::status::{OpenReadOnlyRegularError, open_readonly_regular_file};

use super::gates::{PersistedGateLoopConfig, validate_persisted_gate_loop_config};
use super::platform::{
    PlanDirAnchor, PlanDirLockGuard, PlanFileIdentity, PlanIdentityOutcome, PlanPathIdentityCheck,
    classify_plan_dir_and_file_identity, create_temp_plan_bindings_file,
};
use super::types::CompiledStepList;

pub(super) const PLAN_BINDINGS_FILE_NAME: &str = "plan_bindings.json";
pub(super) const MAX_PLAN_BINDINGS_BYTES: usize = 4 * 1024 * 1024;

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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) try_number: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) max_tries: Option<u8>,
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
                if cap.as_u16() > MAX_PLAN_CAPACITY {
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

/// Typed durable run configuration persisted in `plan_bindings.json` and shared
/// across `run-plan --resume`, `sym status`, and `sym reconcile`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub(crate) struct SessionRunConfig {
    pub(crate) worker_mode: CliExecutionMode,
    pub(crate) catalog: CatalogMode,
    pub(crate) provider: CliProviderChoice,
    pub(crate) model: Option<ModelName>,
    pub(crate) base_dir: WorkingDir,
    pub(crate) capacity: Capacity,
    #[serde(rename = "task_timeout_secs")]
    pub(crate) task_timeout: TaskTimeout,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) pass_env: Vec<OperationalEnvVarName>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) pass_secret_env: Vec<SecretEnvVarName>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) gate_loop: Option<PersistedGateLoopConfig>,
}

impl SessionRunConfig {
    /// Construct a typed [`SessionRunConfig`] from validated `run-plan` options,
    /// canonicalized base directory, and optional persisted gate-loop policy.
    #[must_use]
    pub(crate) fn from_plan_options(
        options: &RunPlanOptions,
        capacity: Capacity,
        base_dir: WorkingDir,
        gate_loop: Option<PersistedGateLoopConfig>,
    ) -> Self {
        Self {
            worker_mode: options.worker_mode,
            catalog: options.catalog,
            provider: options.provider,
            model: options.model.clone(),
            base_dir,
            capacity,
            task_timeout: options.task_timeout.unwrap_or_default(),
            pass_env: options.env_passthrough.operational_vars().to_vec(),
            pass_secret_env: options.env_passthrough.secret_vars().to_vec(),
            gate_loop,
        }
    }

    /// Construct the canonical [`SchedulerPolicy`] derived from this run configuration.
    #[must_use]
    pub(crate) const fn scheduler_policy(&self) -> SchedulerPolicy<CausalFifoRanker> {
        SchedulerPolicy::new(self.capacity, CausalFifoRanker)
    }

    /// Compare this persisted [`SessionRunConfig`] against `expected` by exact
    /// structural equality, returning a field-specific [`AppError::InvalidConfig`]
    /// on any mismatch.
    pub(crate) fn verify_structural_match(&self, expected: &Self) -> Result<(), AppError> {
        if self == expected {
            return Ok(());
        }
        let Self {
            worker_mode,
            catalog,
            provider,
            model,
            base_dir: _,
            capacity,
            task_timeout,
            pass_env,
            pass_secret_env,
            gate_loop,
        } = self;
        if *capacity != expected.capacity {
            return Err(AppError::InvalidConfig {
                field: "capacity",
                detail: format!(
                    "resumed capacity {} does not match persisted capacity {} in plan_bindings.json",
                    expected.capacity.into_inner(),
                    capacity.into_inner(),
                ),
            });
        }
        if *task_timeout != expected.task_timeout {
            return Err(AppError::InvalidConfig {
                field: "task_timeout",
                detail: format!(
                    "resumed --task-timeout {} does not match saved --task-timeout {task_timeout} in plan_bindings.json",
                    expected.task_timeout,
                ),
            });
        }
        if *worker_mode != expected.worker_mode {
            return Err(AppError::InvalidConfig {
                field: "worker_mode",
                detail: format!(
                    "resumed worker_mode `{}` does not match persisted worker_mode `{}` in plan_bindings.json",
                    expected.worker_mode.as_str(),
                    worker_mode.as_str(),
                ),
            });
        }
        if *catalog != expected.catalog {
            return Err(AppError::InvalidConfig {
                field: "catalog",
                detail: format!(
                    "resumed catalog `{}` does not match persisted catalog `{}` in plan_bindings.json",
                    expected.catalog.as_str(),
                    catalog.as_str(),
                ),
            });
        }
        if *provider != expected.provider {
            return Err(AppError::InvalidConfig {
                field: "provider",
                detail: format!(
                    "resumed provider `{}` does not match persisted provider `{}` in plan_bindings.json",
                    expected.provider.as_str(),
                    provider.as_str(),
                ),
            });
        }
        if model != &expected.model {
            return Err(AppError::InvalidConfig {
                field: "model",
                detail: format!(
                    "resumed model `{}` does not match persisted model `{}` in plan_bindings.json",
                    expected.model.as_ref().map_or("<default>", ModelName::as_str),
                    model.as_ref().map_or("<default>", ModelName::as_str),
                ),
            });
        }
        if pass_env != &expected.pass_env {
            return Err(AppError::InvalidConfig {
                field: "pass_env",
                detail: "resumed --pass-env variable names do not match persisted pass_env in plan_bindings.json"
                    .to_owned(),
            });
        }
        if pass_secret_env != &expected.pass_secret_env {
            return Err(AppError::InvalidConfig {
                field: "pass_secret_env",
                detail: "resumed --pass-secret-env variable names do not match persisted pass_secret_env in plan_bindings.json"
                    .to_owned(),
            });
        }
        if gate_loop != &expected.gate_loop {
            return Err(AppError::InvalidConfig {
                field: "gate_loop",
                detail: "resumed external gate configuration does not match persisted gate_loop in plan_bindings.json"
                    .to_owned(),
            });
        }
        Err(AppError::InvalidConfig {
            field: "plan_path",
            detail: "compiled plan bindings do not match persisted plan_bindings.json; cannot resume drifted plan".to_owned(),
        })
    }
}

/// Explicit legacy compatibility configuration for historical `plan_bindings.json`
/// files that omitted `provider` and/or `base_dir`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LegacySessionRunConfig {
    pub(crate) worker_mode: CliExecutionMode,
    pub(crate) catalog: CatalogMode,
    pub(crate) provider: Option<CliProviderChoice>,
    pub(crate) model: Option<ModelName>,
    pub(crate) base_dir: Option<WorkingDir>,
    pub(crate) capacity: Capacity,
    pub(crate) task_timeout: TaskTimeout,
    pub(crate) pass_env: Vec<OperationalEnvVarName>,
    pub(crate) pass_secret_env: Vec<SecretEnvVarName>,
}

impl LegacySessionRunConfig {
    const fn legacy_default() -> Self {
        Self {
            worker_mode: CliExecutionMode::ReadOnly,
            catalog: CatalogMode::None,
            provider: None,
            model: None,
            base_dir: None,
            capacity: default_legacy_plan_capacity(),
            task_timeout: TaskTimeout::DEFAULT,
            pass_env: Vec::new(),
            pass_secret_env: Vec::new(),
        }
    }

    fn project_for_resume(
        &self,
        expected: &SessionRunConfig,
        persisted_bindings: &[PersistedPlanBinding],
    ) -> Result<SessionRunConfig, AppError> {
        let effective_provider = self.provider.unwrap_or(expected.provider);
        let effective_model = if self.provider.is_some() || self.model.is_some() {
            self.model.clone()
        } else {
            expected.model.clone()
        };
        let effective_base_dir = if let Some(persisted_base) = &self.base_dir {
            persisted_base.clone()
        } else {
            // Backward-compatible legacy `plan_bindings.json` without `base_dir`:
            // permit resume only when every bound task carries an explicit absolute path.
            let all_absolute = persisted_bindings.iter().all(|binding| {
                if binding.kind == PlanStepKind::Task {
                    binding.working_dir.as_deref().is_some_and(|dir| Path::new(dir).is_absolute())
                } else {
                    binding.working_dir.as_deref().is_none_or(|dir| Path::new(dir).is_absolute())
                }
            });
            if !all_absolute {
                return Err(AppError::InvalidConfig {
                    field: "plan_path",
                    detail: "compiled plan bindings do not match persisted plan_bindings.json; cannot resume drifted plan".to_owned(),
                });
            }
            expected.base_dir.clone()
        };
        Ok(SessionRunConfig {
            worker_mode: self.worker_mode,
            catalog: self.catalog,
            provider: effective_provider,
            model: effective_model,
            base_dir: effective_base_dir,
            capacity: self.capacity,
            task_timeout: self.task_timeout,
            pass_env: self.pass_env.clone(),
            pass_secret_env: self.pass_secret_env.clone(),
            gate_loop: None,
        })
    }
}

/// Closed persisted run configuration decoded from `plan_bindings.json`.
///
/// Newly persisted files always encode [`Self::Typed`] ([`SessionRunConfig`])
/// and compare by structural equality on `--resume`. Legacy files omitting
/// `provider` or `base_dir` decode into [`Self::Legacy`] with explicit
/// fail-closed validation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PersistedRunConfig {
    Typed(SessionRunConfig),
    Legacy(LegacySessionRunConfig),
}

impl PersistedRunConfig {
    #[must_use]
    pub(crate) const fn capacity(&self) -> Capacity {
        match self {
            Self::Typed(cfg) => cfg.capacity,
            Self::Legacy(cfg) => cfg.capacity,
        }
    }

    pub(crate) fn resolve_for_resume(
        &self,
        expected: &SessionRunConfig,
        requested_capacity: PlanCapacity,
        requested_timeout: Option<TaskTimeout>,
        persisted_bindings: &[PersistedPlanBinding],
    ) -> Result<SessionRunConfig, AppError> {
        let persisted_effective = match self {
            Self::Typed(persisted) => persisted.clone(),
            Self::Legacy(legacy) => legacy.project_for_resume(expected, persisted_bindings)?,
        };
        let candidate_capacity =
            match requested_capacity.resolve_resumed(persisted_effective.capacity) {
                Ok(cap) | Err(cap) => cap,
            };
        let candidate = SessionRunConfig {
            capacity: candidate_capacity,
            task_timeout: requested_timeout.unwrap_or(persisted_effective.task_timeout),
            ..expected.clone()
        };
        persisted_effective.verify_structural_match(&candidate)?;
        Ok(persisted_effective)
    }
}

#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct RawPersistedPlanBindings {
    #[serde(default = "FormatVersion::legacy_v0")]
    format_version: FormatVersion,
    filter: PlanFilterMode,
    #[serde(default)]
    worker_mode: CliExecutionMode,
    #[serde(default)]
    catalog: CatalogMode,
    #[serde(default)]
    provider: Option<CliProviderChoice>,
    #[serde(default)]
    model: Option<ModelName>,
    #[serde(default)]
    base_dir: Option<WorkingDir>,
    #[serde(default, deserialize_with = "deserialize_present_capacity")]
    capacity: Option<Capacity>,
    #[serde(default)]
    task_timeout_secs: TaskTimeout,
    #[serde(default)]
    pass_env: Vec<OperationalEnvVarName>,
    #[serde(default)]
    pass_secret_env: Vec<SecretEnvVarName>,
    #[serde(default)]
    gate_loop: Option<PersistedGateLoopConfig>,
    bindings: Vec<PersistedPlanBinding>,
}

/// Newly encoded `plan_bindings.json` payload carrying a fully-typed
/// [`SessionRunConfig`] flattened into the [`FormatVersion::CURRENT`] wire object.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub(super) struct PersistedPlanBindings {
    pub(super) format_version: FormatVersion,
    pub(super) filter: PlanFilterMode,
    #[serde(flatten)]
    pub(super) run_config: SessionRunConfig,
    pub(super) bindings: Vec<PersistedPlanBinding>,
}

/// Decoded `plan_bindings.json` payload supporting both fully-typed
/// [`SessionRunConfig`] records and fail-closed [`LegacySessionRunConfig`] files.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct DecodedPlanBindings {
    pub(super) format_version: FormatVersion,
    pub(super) filter: PlanFilterMode,
    pub(super) run_config: PersistedRunConfig,
    pub(super) bindings: Vec<PersistedPlanBinding>,
}

/// Validated read-only status/reconcile view projected from `plan_bindings.json`.
///
/// Carries the persisted [`PersistedRunConfig`] (scheduler [`Capacity`] and
/// [`SchedulerPolicy`]) alongside the root-scope synthetic
/// `(TransitionId, CapabilityId)` keys for `PlanFork` and `PlanJoin` so
/// `sym status`, `sym reconcile`, and `run-plan --resume` share one exact
/// effective-config resolution path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PersistedStatusPlan {
    run_config: PersistedRunConfig,
    synthetic_steps: BTreeSet<(TransitionId, CapabilityId)>,
}

impl PersistedStatusPlan {
    /// Construct the legacy default plan view (`Capacity(1)` and zero synthetic steps)
    /// used when no `Session` has started, so `plan_bindings.json` may not be published yet.
    #[must_use]
    fn legacy_default() -> Self {
        Self {
            run_config: PersistedRunConfig::Legacy(LegacySessionRunConfig::legacy_default()),
            synthetic_steps: BTreeSet::new(),
        }
    }

    /// Return the persisted scheduler [`Capacity`].
    #[must_use]
    pub(crate) const fn capacity(&self) -> Capacity {
        self.run_config.capacity()
    }

    /// Construct the canonical [`SchedulerPolicy`] derived from the persisted plan config.
    #[must_use]
    pub(crate) const fn scheduler_policy(&self) -> SchedulerPolicy<CausalFifoRanker> {
        SchedulerPolicy::new(self.capacity(), CausalFifoRanker)
    }

    /// Return `true` when `(scope, transition, capability)` matches a root-scope
    /// synthetic `PlanFork` or `PlanJoin` step.
    #[must_use]
    pub(crate) fn is_synthetic_step(
        &self,
        scope: ScopeInstanceId,
        transition: TransitionId,
        capability: CapabilityId,
    ) -> bool {
        scope == ROOT_SCOPE_ID && self.synthetic_steps.contains(&(transition, capability))
    }

    fn from_bindings(decoded: &DecodedPlanBindings) -> Self {
        let synthetic_steps = decoded
            .bindings
            .iter()
            .filter(|b| {
                matches!(
                    b.kind,
                    PlanStepKind::PlanFork | PlanStepKind::GatePass | PlanStepKind::PlanJoin
                )
            })
            .map(|b| (b.transition_id, b.capability_id))
            .collect();
        Self { run_config: decoded.run_config.clone(), synthetic_steps }
    }
}

#[cfg(test)]
pub(super) fn build_persisted_plan_bindings(
    compiled: &CompiledPlan,
    steps: &CompiledStepList,
    options: &RunPlanOptions,
    capacity: Capacity,
    base_dir: &WorkingDir,
) -> PersistedPlanBindings {
    build_persisted_plan_bindings_with_gates(compiled, steps, options, capacity, base_dir, None)
}

pub(super) fn build_persisted_plan_bindings_with_gates(
    compiled: &CompiledPlan,
    steps: &CompiledStepList,
    options: &RunPlanOptions,
    capacity: Capacity,
    base_dir: &WorkingDir,
    gate_loop: Option<PersistedGateLoopConfig>,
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
            let attempt = step.attempt();
            PersistedPlanBinding {
                capability_id: cap,
                transition_id: step.transition_id(),
                kind: step.kind(),
                task_id: step.task_id().map(|id| id.as_str().to_owned()),
                title: step.title().map(|t| t.as_str().to_owned()),
                description,
                git_branch: step.git_branch().map(|b| b.as_str().to_owned()),
                working_dir: step.working_dir().map(|d| d.as_str().to_owned()),
                try_number: attempt.map(|a| a.try_number().as_u8()),
                max_tries: attempt.map(|a| a.max_tries().as_u8()),
            }
        })
        .collect();
    PersistedPlanBindings {
        format_version: FormatVersion::CURRENT,
        filter: options.filter,
        run_config: SessionRunConfig::from_plan_options(
            options,
            capacity,
            base_dir.clone(),
            gate_loop,
        ),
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
    reason = "internal helper coordinates held dir lock, anchor, paths, checks, and cleanup callback"
)]
fn verify_temp_plan_file_with_recovery_locked(
    dir_lock: &PlanDirLockGuard<'_>,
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
            match remove_owned_plan_file_locked(
                dir_lock,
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

#[cfg(all(test, unix))]
#[expect(
    clippy::too_many_arguments,
    reason = "test wrapper acquires dir lock before delegating to locked temp recovery helper"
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
    let dir_lock = dir_anchor.lock_exclusive(state_dir)?;
    verify_temp_plan_file_with_recovery_locked(
        &dir_lock,
        dir_anchor,
        state_dir,
        file_identity,
        dir_check,
        file_check,
        tmp_path,
        operation,
        remove_fn,
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal helper coordinates held dir lock, anchor, paths, checks, and rollback callbacks"
)]
fn verify_published_plan_target_with_recovery_locked(
    dir_lock: &PlanDirLockGuard<'_>,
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
            match rollback_owned_plan_file_with_sync_locked(
                dir_lock,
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

#[cfg(all(test, unix))]
#[expect(
    clippy::too_many_arguments,
    reason = "test wrapper acquires dir lock before delegating to locked target recovery helper"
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
    let dir_lock = dir_anchor.lock_exclusive(state_dir)?;
    verify_published_plan_target_with_recovery_locked(
        &dir_lock,
        dir_anchor,
        state_dir,
        file_identity,
        dir_check,
        file_check,
        target_path,
        operation,
        remove_fn,
        sync_dir_fn,
    )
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

fn remove_owned_plan_file_locked(
    _dir_lock: &PlanDirLockGuard<'_>,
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

#[expect(
    clippy::too_many_arguments,
    reason = "internal helper coordinates held dir lock, anchor, paths, checks, and cleanup callback"
)]
fn remove_temp_plan_after_link_locked(
    dir_lock: &PlanDirLockGuard<'_>,
    dir_anchor: &PlanDirAnchor,
    state_dir: &Path,
    file_identity: PlanFileIdentity,
    dir_check: Result<PlanPathIdentityCheck, AppError>,
    file_check: Result<PlanPathIdentityCheck, AppError>,
    tmp_path: &Path,
    remove_fn: &mut dyn FnMut(&Path) -> io::Result<()>,
) -> Result<bool, String> {
    let dir_meta_err = match dir_check {
        Ok(PlanPathIdentityCheck::Matches) => None,
        #[cfg(unix)]
        Ok(PlanPathIdentityCheck::Missing | PlanPathIdentityCheck::Mismatch) => {
            return Err(format!(
                "state directory was removed or replaced; refused to unlink `{}`",
                tmp_path.display()
            ));
        }
        Err(err) => Some(err.to_string()),
    };
    let primary = if let Some(err) = dir_meta_err {
        err
    } else {
        match file_check {
            Ok(check) => {
                return remove_owned_plan_file_for_check(
                    Ok(PlanPathIdentityCheck::Matches),
                    Ok(check),
                    tmp_path,
                    remove_fn,
                );
            }
            Err(err) => err.to_string(),
        }
    };
    match remove_owned_plan_file_locked(
        dir_lock,
        dir_anchor,
        state_dir,
        file_identity,
        tmp_path,
        remove_fn,
    ) {
        Ok(_) => Err(primary),
        Err(cleanup_err) => Err(format!(
            "{primary}; failed to remove temporary file `{}`: {cleanup_err}",
            tmp_path.display()
        )),
    }
}

#[cfg(all(test, unix))]
pub(super) fn remove_temp_plan_after_link_with_checks(
    dir_anchor: &PlanDirAnchor,
    state_dir: &Path,
    file_identity: PlanFileIdentity,
    dir_check: Result<PlanPathIdentityCheck, AppError>,
    file_check: Result<PlanPathIdentityCheck, AppError>,
    tmp_path: &Path,
    remove_fn: &mut dyn FnMut(&Path) -> io::Result<()>,
) -> Result<bool, String> {
    let dir_lock = dir_anchor.lock_exclusive(state_dir).map_err(|err| err.to_string())?;
    remove_temp_plan_after_link_locked(
        &dir_lock,
        dir_anchor,
        state_dir,
        file_identity,
        dir_check,
        file_check,
        tmp_path,
        remove_fn,
    )
}

pub(super) fn remove_owned_plan_file_with(
    dir_anchor: &PlanDirAnchor,
    state_dir: &Path,
    file_identity: PlanFileIdentity,
    path: &Path,
    remove_fn: &mut dyn FnMut(&Path) -> io::Result<()>,
) -> Result<bool, String> {
    let dir_lock = dir_anchor.lock_exclusive(state_dir).map_err(|err| err.to_string())?;
    remove_owned_plan_file_locked(&dir_lock, dir_anchor, state_dir, file_identity, path, remove_fn)
}

fn rollback_owned_plan_file_with_sync_locked(
    dir_lock: &PlanDirLockGuard<'_>,
    dir_anchor: &PlanDirAnchor,
    state_dir: &Path,
    file_identity: PlanFileIdentity,
    path: &Path,
    remove_fn: &mut dyn FnMut(&Path) -> io::Result<()>,
    sync_dir_fn: &mut dyn FnMut(&PlanDirAnchor, &Path) -> Result<(), AppError>,
) -> Result<(), String> {
    let removed = remove_owned_plan_file_locked(
        dir_lock,
        dir_anchor,
        state_dir,
        file_identity,
        path,
        remove_fn,
    )?;
    if removed {
        sync_dir_fn(dir_anchor, state_dir)
            .map_err(|err| format!("sync directory after rollback: {err}"))?;
    }
    Ok(())
}

pub(super) fn rollback_owned_plan_file_with_sync(
    dir_anchor: &PlanDirAnchor,
    state_dir: &Path,
    file_identity: PlanFileIdentity,
    path: &Path,
    remove_fn: &mut dyn FnMut(&Path) -> io::Result<()>,
    sync_dir_fn: &mut dyn FnMut(&PlanDirAnchor, &Path) -> Result<(), AppError>,
) -> Result<(), String> {
    let dir_lock = dir_anchor.lock_exclusive(state_dir).map_err(|err| err.to_string())?;
    rollback_owned_plan_file_with_sync_locked(
        &dir_lock,
        dir_anchor,
        state_dir,
        file_identity,
        path,
        remove_fn,
        sync_dir_fn,
    )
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
    file.write_all(bytes).and_then(|()| symbiote_runtime::sync_probe::sync_all(file))
}

#[cfg(test)]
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PlanBindingsPublishMode {
    /// Fail closed if `plan_bindings.json` already exists (`hard_link` + unlink temp).
    CreateExclusive,
    /// Atomically replace the verified leftover `plan_bindings.json` matching this identity.
    ReplaceVerified(PlanFileIdentity),
}

fn replace_verified_plan_bindings_locked(
    _dir_lock: &PlanDirLockGuard<'_>,
    existing_identity: PlanFileIdentity,
    tmp_path: &Path,
    target_path: &Path,
) -> io::Result<()> {
    if matches!(existing_identity.check_path(target_path), Ok(PlanPathIdentityCheck::Matches)) {
        fs::rename(tmp_path, target_path)
    } else {
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "existing plan_bindings.json changed or could not be verified before replacement",
        ))
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal helper coordinates held dir lock, anchor, identities, paths, and cleanup callback"
)]
fn publish_temp_plan_bindings_locked(
    dir_lock: &PlanDirLockGuard<'_>,
    dir_anchor: &PlanDirAnchor,
    state_dir: &Path,
    tmp_identity: PlanFileIdentity,
    tmp_path: &Path,
    target_path: &Path,
    publish_mode: PlanBindingsPublishMode,
    remove: &mut dyn FnMut(&Path) -> io::Result<()>,
) -> (io::Result<()>, Result<bool, String>) {
    match publish_mode {
        PlanBindingsPublishMode::CreateExclusive => {
            let link_res = fs::hard_link(tmp_path, target_path);
            let unlink_res = remove_temp_plan_after_link_locked(
                dir_lock,
                dir_anchor,
                state_dir,
                tmp_identity,
                dir_anchor.check_path(state_dir),
                tmp_identity.check_path(tmp_path),
                tmp_path,
                remove,
            );
            (link_res, unlink_res)
        }
        PlanBindingsPublishMode::ReplaceVerified(existing_identity) => {
            let rename_res = replace_verified_plan_bindings_locked(
                dir_lock,
                existing_identity,
                tmp_path,
                target_path,
            );
            let unlink_res = if rename_res.is_ok() {
                Ok(true)
            } else {
                remove_temp_plan_after_link_locked(
                    dir_lock,
                    dir_anchor,
                    state_dir,
                    tmp_identity,
                    dir_anchor.check_path(state_dir),
                    tmp_identity.check_path(tmp_path),
                    tmp_path,
                    remove,
                )
            };
            (rename_res, unlink_res)
        }
    }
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
    reason = "internal helper coordinates held dir lock, anchor, paths, link results, and rollback ops"
)]
fn finalize_plan_bindings_link_with_ops_locked(
    dir_lock: &PlanDirLockGuard<'_>,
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
            verify_published_plan_target_with_recovery_locked(
                dir_lock,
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
                Ok(()) => verify_published_plan_target_with_recovery_locked(
                    dir_lock,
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
                Err(sync_err) => match rollback_owned_plan_file_with_sync_locked(
                    dir_lock,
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
            let detail = match rollback_owned_plan_file_with_sync_locked(
                dir_lock,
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
    clippy::too_many_arguments,
    clippy::type_complexity,
    reason = "internal helper coordinates dynamic save callbacks and injected TempIdPort without introducing extra type aliases"
)]
fn save_plan_bindings_bytes_with_anchor_and_ops_dyn(
    state_dir: &Path,
    dir_anchor: &PlanDirAnchor,
    encoded: &SerializedPlanBindings,
    publish_mode: PlanBindingsPublishMode,
    temp_id: &dyn TempIdPort,
    before_publish: Box<dyn FnOnce(&Path) + '_>,
    write_and_sync: Box<dyn FnOnce(&mut File, &[u8]) -> io::Result<()> + '_>,
    sync_dir: &mut dyn FnMut(&PlanDirAnchor, &Path) -> Result<(), AppError>,
    mut remove: &mut dyn FnMut(&Path) -> io::Result<()>,
) -> Result<PublishedPlanBindings, AppError> {
    dir_anchor.ensure_matches(state_dir)?;
    let owner_id = temp_id.owner_id().get();
    let seq = temp_id.next_seq();
    let tmp_path = state_dir.join(format!(".{PLAN_BINDINGS_FILE_NAME}.tmp.{owner_id}.{seq}"));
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
    let dir_lock = match dir_anchor.lock_exclusive(state_dir) {
        Ok(lock) => lock,
        Err(lock_err) => {
            #[cfg(unix)]
            drop(tmp_file);
            return Err(lock_err);
        }
    };
    if let Err(err) = verify_temp_plan_file_with_recovery_locked(
        &dir_lock,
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
    let (link_res, unlink_res) = publish_temp_plan_bindings_locked(
        &dir_lock,
        dir_anchor,
        state_dir,
        tmp_identity,
        &tmp_path,
        &target_path,
        publish_mode,
        remove,
    );
    let res = finalize_plan_bindings_link_with_ops_locked(
        &dir_lock,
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

#[cfg(test)]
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
    let temp_id = OsTempIdPort::new();
    save_plan_bindings_bytes_with_anchor_and_ops_dyn(
        state_dir,
        dir_anchor,
        encoded,
        PlanBindingsPublishMode::CreateExclusive,
        &temp_id,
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

pub(super) fn save_plan_bindings_bytes_with_mode_anchor_temp_id_and_dir_sync<F>(
    state_dir: &Path,
    dir_anchor: &PlanDirAnchor,
    encoded: &SerializedPlanBindings,
    publish_mode: PlanBindingsPublishMode,
    temp_id: &dyn TempIdPort,
    mut sync_dir_fn: F,
) -> Result<PublishedPlanBindings, AppError>
where
    F: FnMut(&PlanDirAnchor, &Path) -> Result<(), AppError>,
{
    let mut remove = remove_plan_path;
    save_plan_bindings_bytes_with_anchor_and_ops_dyn(
        state_dir,
        dir_anchor,
        encoded,
        publish_mode,
        temp_id,
        Box::new(|_| {}),
        Box::new(write_and_sync_plan_file),
        &mut sync_dir_fn,
        &mut remove,
    )
}

#[cfg(test)]
pub(super) fn save_plan_bindings_bytes_with_anchor_temp_id_and_dir_sync<F>(
    state_dir: &Path,
    dir_anchor: &PlanDirAnchor,
    encoded: &SerializedPlanBindings,
    temp_id: &dyn TempIdPort,
    sync_dir_fn: F,
) -> Result<PublishedPlanBindings, AppError>
where
    F: FnMut(&PlanDirAnchor, &Path) -> Result<(), AppError>,
{
    save_plan_bindings_bytes_with_mode_anchor_temp_id_and_dir_sync(
        state_dir,
        dir_anchor,
        encoded,
        PlanBindingsPublishMode::CreateExclusive,
        temp_id,
        sync_dir_fn,
    )
}

#[cfg(test)]
pub(super) fn save_plan_bindings_bytes_with_anchor_and_dir_sync<F>(
    state_dir: &Path,
    dir_anchor: &PlanDirAnchor,
    encoded: &SerializedPlanBindings,
    sync_dir_fn: F,
) -> Result<PublishedPlanBindings, AppError>
where
    F: FnMut(&PlanDirAnchor, &Path) -> Result<(), AppError>,
{
    save_plan_bindings_bytes_with_anchor_temp_id_and_dir_sync(
        state_dir,
        dir_anchor,
        encoded,
        &OsTempIdPort::new(),
        sync_dir_fn,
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
) -> Result<DecodedPlanBindings, AppError> {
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
    let passthrough =
        CliEnvPassthrough::try_new(raw.pass_env, raw.pass_secret_env).map_err(|err| {
            let field = if matches!(err, ChildEnvPolicyError::TooManySecretVars { .. }) {
                "pass_secret_env"
            } else {
                "pass_env"
            };
            AppError::InvalidConfig {
                field,
                detail: format!(
                    "corrupt `{PLAN_BINDINGS_FILE_NAME}` at `{}`: {err}",
                    path.display()
                ),
            }
        })?;
    if let Some(gate_loop) = &raw.gate_loop {
        validate_persisted_gate_loop_config(gate_loop)?;
    }
    let pass_env = passthrough.operational_vars().to_vec();
    let pass_secret_env = passthrough.secret_vars().to_vec();
    let run_config = match (raw.provider, raw.base_dir) {
        (Some(provider), Some(base_dir)) => PersistedRunConfig::Typed(SessionRunConfig {
            worker_mode: raw.worker_mode,
            catalog: raw.catalog,
            provider,
            model: raw.model,
            base_dir,
            capacity,
            task_timeout: raw.task_timeout_secs,
            pass_env,
            pass_secret_env,
            gate_loop: raw.gate_loop,
        }),
        (provider, base_dir) => PersistedRunConfig::Legacy(LegacySessionRunConfig {
            worker_mode: raw.worker_mode,
            catalog: raw.catalog,
            provider,
            model: raw.model,
            base_dir,
            capacity,
            task_timeout: raw.task_timeout_secs,
            pass_env,
            pass_secret_env,
        }),
    };
    Ok(DecodedPlanBindings {
        format_version: raw.format_version,
        filter: raw.filter,
        run_config,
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

fn load_plan_bindings_optional(state_dir: &Path) -> Result<Option<DecodedPlanBindings>, AppError> {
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

pub(super) fn load_plan_bindings(state_dir: &Path) -> Result<DecodedPlanBindings, AppError> {
    let path = state_dir.join(PLAN_BINDINGS_FILE_NAME);
    load_plan_bindings_optional(state_dir)?.ok_or_else(|| AppError::InvalidConfig {
        field: "state_dir",
        detail: format!(
            "cannot resume without persisted `{PLAN_BINDINGS_FILE_NAME}` at `{}`",
            path.display()
        ),
    })
}

/// Load and validate `plan_bindings.json` read-only for a started `Session` in
/// `sym status` and `sym reconcile`.
///
/// Fresh runs publish `plan_bindings.json` before appending `SessionStarted`, so a
/// started `Session` without the file is damaged and fails closed with the same error
/// as `run-plan --resume`.
pub(crate) fn load_persisted_status_plan(
    state_dir: &Path,
) -> Result<PersistedStatusPlan, AppError> {
    load_plan_bindings(state_dir).map(|decoded| PersistedStatusPlan::from_bindings(&decoded))
}

/// Load `plan_bindings.json` read-only for the directory whose log gave `view`.
///
/// A crash between creating the logs and publishing the bindings legitimately leaves the
/// file absent before `SessionStarted`, so absence then yields
/// [`PersistedStatusPlan::legacy_default`]. A present file is still validated. This is the
/// only way to that default, and it is closed once `view` shows a started `Session`.
pub(crate) fn load_status_plan(
    state_dir: &Path,
    view: ExecutionView<'_>,
) -> Result<PersistedStatusPlan, AppError> {
    if view.session_id().is_some() {
        return load_persisted_status_plan(state_dir);
    }
    let decoded = load_plan_bindings_optional(state_dir)?;
    Ok(decoded
        .as_ref()
        .map_or_else(PersistedStatusPlan::legacy_default, PersistedStatusPlan::from_bindings))
}
