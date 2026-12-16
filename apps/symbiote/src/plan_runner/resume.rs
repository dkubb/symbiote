//! Plan resume validation, context presence checks, and state-directory path guards.

use core::fmt;
use std::path::{Path, PathBuf};

use symbiote_context::{Context, ContextStore};
use symbiote_event_log::Accepted;
use symbiote_kernel::{ExecutionState, Fact, SessionId};
use symbiote_plan::{CompiledPlan, PlanStepKind};
use symbiote_runtime::RuntimeError;
use symbiote_scheduler::Capacity;

use crate::cli::{PlanCapacity, StateDirPath};
use crate::session::AppError;

use super::bindings::{PersistedPlanBindings, load_plan_bindings};
use super::routing::validate_concurrent_write_workdirs;
use super::types::CompiledStepSummary;

pub(super) fn verify_resumed_plan(
    state_dir: &Path,
    view: symbiote_kernel::ExecutionView<'_>,
    compiled: &CompiledPlan,
    steps: &[CompiledStepSummary],
    expected_bindings: &PersistedPlanBindings,
    requested_capacity: PlanCapacity,
) -> Result<(SessionId, Capacity), AppError> {
    let Some((session_id, started_workflow)) = view.event_log().accepted().iter().find_map(|ev| {
        if let Fact::SessionStarted { session, workflow, .. } = ev.payload() {
            Some((*session, workflow))
        } else {
            None
        }
    }) else {
        return Err(AppError::InvalidConfig {
            field: "state_dir",
            detail: "resumed event log contains no SessionStarted fact".to_owned(),
        });
    };
    if started_workflow != compiled.workflow() {
        return Err(AppError::InvalidConfig {
            field: "plan_path",
            detail: "compiled workflow does not match persisted SessionStarted workflow; cannot resume drifted plan".to_owned(),
        });
    }
    let persisted_bindings = load_plan_bindings(state_dir)?;
    let effective_capacity = requested_capacity
        .resolve_resumed(persisted_bindings.capacity)
        .map_err(|requested| AppError::InvalidConfig {
            field: "capacity",
            detail: format!(
                "resumed capacity {} does not match persisted capacity {} in plan_bindings.json",
                requested.into_inner(),
                persisted_bindings.capacity.into_inner(),
            ),
        })?;
    if persisted_bindings.worker_mode != expected_bindings.worker_mode {
        return Err(AppError::InvalidConfig {
            field: "worker_mode",
            detail: format!(
                "resumed worker_mode `{}` does not match persisted worker_mode `{}` in plan_bindings.json",
                expected_bindings.worker_mode.as_str(),
                persisted_bindings.worker_mode.as_str(),
            ),
        });
    }
    validate_concurrent_write_workdirs(steps, expected_bindings.worker_mode, effective_capacity)?;
    if persisted_bindings.catalog != expected_bindings.catalog {
        return Err(AppError::InvalidConfig {
            field: "catalog",
            detail: format!(
                "resumed catalog `{}` does not match persisted catalog `{}` in plan_bindings.json",
                expected_bindings.catalog.as_str(),
                persisted_bindings.catalog.as_str(),
            ),
        });
    }
    if let Some(persisted_provider) = persisted_bindings.provider.as_deref()
        && expected_bindings.provider.as_deref() != Some(persisted_provider)
    {
        return Err(AppError::InvalidConfig {
            field: "provider",
            detail: format!(
                "resumed provider `{}` does not match persisted provider `{persisted_provider}` in plan_bindings.json",
                expected_bindings.provider.as_deref().unwrap_or("<none>"),
            ),
        });
    }
    if (persisted_bindings.provider.is_some() || persisted_bindings.model.is_some())
        && persisted_bindings.model != expected_bindings.model
    {
        return Err(AppError::InvalidConfig {
            field: "model",
            detail: format!(
                "resumed model `{}` does not match persisted model `{}` in plan_bindings.json",
                expected_bindings.model.as_deref().unwrap_or("<default>"),
                persisted_bindings.model.as_deref().unwrap_or("<default>"),
            ),
        });
    }
    let base_dir_matches = match persisted_bindings.base_dir.as_deref() {
        Some(persisted_base) => expected_bindings.base_dir.as_deref() == Some(persisted_base),
        None => {
            // Backward-compatible legacy `plan_bindings.json` without `base_dir`:
            // permit resume only when every bound task carries an explicit absolute path.
            persisted_bindings.bindings.iter().all(|binding| {
                if binding.kind == PlanStepKind::Task {
                    binding.working_dir.as_deref().is_some_and(|dir| Path::new(dir).is_absolute())
                } else {
                    binding.working_dir.as_deref().is_none_or(|dir| Path::new(dir).is_absolute())
                }
            })
        }
    };
    if !base_dir_matches
        || persisted_bindings.filter != expected_bindings.filter
        || persisted_bindings.bindings != expected_bindings.bindings
    {
        return Err(AppError::InvalidConfig {
            field: "plan_path",
            detail: "compiled plan bindings do not match persisted plan_bindings.json; cannot resume drifted plan".to_owned(),
        });
    }
    Ok((session_id, effective_capacity))
}

/// Proof witness produced only by read-only pre-validation of a durable state
/// directory before any writable log, context log, or lock file is opened.
pub(super) struct ValidatedResumeState {
    pub(super) _private: (),
}

pub(super) fn verify_snapshot_contexts_present(
    accepted: &[Accepted<Fact>],
    contexts: &ContextStore<String>,
) -> Result<(), AppError> {
    let mut referenced = Vec::new();
    for event in accepted {
        match event.payload() {
            Fact::SessionStarted { initial_context_id, .. } => {
                referenced.push(*initial_context_id);
            }
            Fact::JobCreated { input_tokens, .. } => {
                referenced.extend(input_tokens.iter().map(|(_, token)| *token.data()));
            }
            Fact::CompositeEntered { consumed_tokens, entry_context_id, .. } => {
                referenced.extend(consumed_tokens.iter().map(|token| *token.data()));
                referenced.push(*entry_context_id);
            }
            Fact::CompositeEntryRejected { consumed_tokens, .. } => {
                referenced.extend(consumed_tokens.iter().map(|token| *token.data()));
            }
            Fact::CompositeExited { exit_token, .. } => referenced.push(*exit_token.data()),
            Fact::JobSucceeded { output_context_id, .. } => referenced.push(*output_context_id),
            Fact::JobSubmitted { .. }
            | Fact::JobRunning { .. }
            | Fact::JobInDoubt { .. }
            | Fact::RetryEvidenceRecorded { .. }
            | Fact::JobRetried { .. }
            | Fact::CancelRequested { .. }
            | Fact::CancelAcknowledged { .. }
            | Fact::JobFailed { .. }
            | Fact::JobCancelled { .. }
            | Fact::LateNotificationRecorded { .. }
            | Fact::SpliceAdmitted { .. }
            | Fact::SpliceRejected { .. } => {}
        }
    }
    for ctx_id in referenced {
        if contexts.get(ctx_id).is_none() {
            return Err(AppError::Runtime(RuntimeError::IncompleteContextRecovery(ctx_id)));
        }
    }
    Ok(())
}

pub(super) fn reject_parent_traversal_through_missing_dir(
    state_dir: &StateDirPath,
    dir: &Path,
) -> Result<(), AppError> {
    let mut prefix = PathBuf::new();
    for component in dir.components() {
        if matches!(component, std::path::Component::ParentDir) {
            let parent_check =
                if prefix.as_os_str().is_empty() { Path::new(".") } else { prefix.as_path() };
            if !parent_check.is_dir() {
                return Err(AppError::InvalidConfig {
                    field: "state_dir",
                    detail: format!(
                        "state directory `{}` traverses parent `..` through non-directory path `{}`",
                        state_dir.as_str(),
                        parent_check.display()
                    ),
                });
            }
        }
        prefix.push(component.as_os_str());
    }
    Ok(())
}

pub(super) fn validate_initial_context_for_store(
    contexts: &ContextStore<String>,
    initial_context: &Context<String>,
) -> Result<(), AppError> {
    initial_context
        .check_byte_limit()
        .map_err(|err| AppError::Runtime(RuntimeError::Context(err)))?;
    let mut probe = contexts.clone();
    let _ = probe
        .intern(initial_context.clone())
        .map_err(|err| AppError::Runtime(RuntimeError::Context(err)))?;
    Ok(())
}

pub(super) struct LockedOpenError(pub(super) AppError);

impl fmt::Display for LockedOpenError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl From<symbiote_runtime::StoreError> for LockedOpenError {
    fn from(err: symbiote_runtime::StoreError) -> Self {
        Self(AppError::Runtime(RuntimeError::Store(err)))
    }
}

impl From<AppError> for LockedOpenError {
    fn from(err: AppError) -> Self {
        Self(err)
    }
}

pub(super) fn validate_resume_event_snapshot(
    state_dir: &StateDirPath,
    dir: &Path,
    snapshot: &symbiote_runtime::EventLogSnapshot,
    compiled: &CompiledPlan,
    steps: &[CompiledStepSummary],
    expected_bindings: &PersistedPlanBindings,
    requested_capacity: PlanCapacity,
) -> Result<(SessionId, Capacity), AppError> {
    if snapshot.is_empty() {
        return Err(AppError::InvalidConfig {
            field: "state_dir",
            detail: format!(
                "cannot resume empty state directory `{}` with zero persisted events",
                state_dir.as_str()
            ),
        });
    }
    let mut state = ExecutionState::replay(&snapshot.accepted).map_err(RuntimeError::Kernel)?;
    for &rejected_id in &snapshot.rejected {
        if state.restore_rejected(rejected_id).is_err() {
            return Err(AppError::Runtime(RuntimeError::SnapshotConflict(rejected_id)));
        }
    }
    verify_resumed_plan(dir, state.view(), compiled, steps, expected_bindings, requested_capacity)
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal helper validates snapshot, contexts, compiled steps, bindings, and requested capacity"
)]
pub(super) fn validate_resume_snapshot_and_plan(
    state_dir: &StateDirPath,
    canonical_dir: &Path,
    snapshot: &symbiote_runtime::EventLogSnapshot,
    contexts: &ContextStore<String>,
    compiled: &CompiledPlan,
    steps: &[CompiledStepSummary],
    expected_bindings: &PersistedPlanBindings,
    requested_capacity: PlanCapacity,
) -> Result<(SessionId, Capacity), AppError> {
    let verified = validate_resume_event_snapshot(
        state_dir,
        canonical_dir,
        snapshot,
        compiled,
        steps,
        expected_bindings,
        requested_capacity,
    )?;
    verify_snapshot_contexts_present(&snapshot.accepted, contexts)?;
    drop(
        ExecutionState::replay_with_contexts(&snapshot.accepted, contexts)
            .map_err(RuntimeError::Kernel)?,
    );
    Ok(verified)
}
