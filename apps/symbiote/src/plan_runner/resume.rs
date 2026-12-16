//! Plan resume validation, context presence checks, and state-directory path guards.

use core::fmt;
use std::path::{Path, PathBuf};

use symbiote_context::{Context, ContextStore};
use symbiote_event_log::Accepted;
use symbiote_kernel::{ExecutionState, Fact, SessionId};
use symbiote_plan::CompiledPlan;
use symbiote_runtime::RuntimeError;

use crate::cli::{PlanCapacity, StateDirPath};
use crate::session::AppError;

use super::bindings::{PersistedPlanBindings, SessionRunConfig, load_plan_bindings};
use super::routing::validate_concurrent_write_workdirs;
use super::types::CompiledStepSummary;

pub(super) fn verify_resumed_plan(
    state_dir: &Path,
    view: symbiote_kernel::ExecutionView<'_>,
    compiled: &CompiledPlan,
    steps: &[CompiledStepSummary],
    expected_bindings: &PersistedPlanBindings,
    requested_capacity: PlanCapacity,
) -> Result<(SessionId, SessionRunConfig), AppError> {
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
    let resolved_config = persisted_bindings.run_config.resolve_for_resume(
        &expected_bindings.run_config,
        requested_capacity,
        &persisted_bindings.bindings,
    )?;
    validate_concurrent_write_workdirs(
        steps,
        resolved_config.worker_mode,
        resolved_config.capacity,
    )?;
    if persisted_bindings.filter != expected_bindings.filter
        || persisted_bindings.bindings != expected_bindings.bindings
    {
        return Err(AppError::InvalidConfig {
            field: "plan_path",
            detail: "compiled plan bindings do not match persisted plan_bindings.json; cannot resume drifted plan".to_owned(),
        });
    }
    Ok((session_id, resolved_config))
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
) -> Result<(SessionId, SessionRunConfig), AppError> {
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
) -> Result<(SessionId, SessionRunConfig), AppError> {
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
