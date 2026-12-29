//! Plan resume validation, context presence checks, and state-directory path guards.

use core::fmt;
use std::path::{Path, PathBuf};

use symbiote_context::{Context, ContextStore};
use symbiote_event_log::{Accepted, EventId};
use symbiote_kernel::{ExecutionState, Fact, KernelError, SessionId};
use symbiote_plan::CompiledPlan;
use symbiote_runtime::{
    EventLogSnapshot, LogDigestStatus, RuntimeError, SessionPersistence, StoreError,
};

use crate::cli::{PlanCapacity, StateDirPath, TaskTimeout};
use crate::session::{AppError, kernel_err_to_app};
use crate::status::{
    ContextLogTailHealth, ContextRecoveryStatus, EventLogTailHealth, StatusDiagnostic,
    bound_diagnostic,
};

use super::bindings::{PersistedPlanBindings, SessionRunConfig, load_plan_bindings};
use super::routing::validate_concurrent_write_workdirs;
use super::types::CompiledStepSummary;

pub(super) fn started_session_and_workflow(
    fact: &Fact,
) -> Option<(
    SessionId,
    &symbiote_petri::WorkflowNet<symbiote_kernel::CapabilityId, symbiote_petri::GuardTag>,
)> {
    match fact {
        Fact::SessionStarted { session, workflow, .. } => Some((*session, workflow)),
        _ => None,
    }
}

pub(super) fn verify_resumed_plan(
    state_dir: &Path,
    view: symbiote_kernel::ExecutionView<'_>,
    compiled: &CompiledPlan,
    steps: &[CompiledStepSummary],
    expected_bindings: &PersistedPlanBindings,
    requested_capacity: PlanCapacity,
    requested_timeout: Option<TaskTimeout>,
) -> Result<(SessionId, SessionRunConfig), AppError> {
    let Some((session_id, started_workflow)) = view
        .event_log()
        .accepted()
        .first()
        .and_then(|ev| started_session_and_workflow(ev.payload()))
    else {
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
        requested_timeout,
        &persisted_bindings.bindings,
    )?;
    validate_concurrent_write_workdirs(
        steps,
        resolved_config.worker_mode,
        resolved_config.capacity,
    )
    .and_then(|()| {
        if persisted_bindings.filter != expected_bindings.filter
            || persisted_bindings.bindings != expected_bindings.bindings
        {
            return Err(AppError::InvalidConfig {
                field: "plan_path",
                detail: "compiled plan bindings do not match persisted plan_bindings.json; cannot resume drifted plan".to_owned(),
            });
        }
        Ok((session_id, resolved_config))
    })
}

/// Closed action classification for mutating `Session` commands (`run-plan --resume`
/// and `sym reconcile`) used to format shared empty-state and damaged-artifact refusals.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SessionMutationAction {
    Resume,
    Reconcile,
}

impl SessionMutationAction {
    #[inline]
    pub(crate) const fn verb(self) -> &'static str {
        match self {
            Self::Resume => "resume",
            Self::Reconcile => "reconcile",
        }
    }
}

/// Refuse an empty [`EventLogSnapshot`] with the canonical `state_dir` configuration
/// error shared across `run-plan --resume` and `sym reconcile`.
pub(crate) fn require_non_empty_event_snapshot(
    action: SessionMutationAction,
    state_dir: &StateDirPath,
    snapshot: &EventLogSnapshot,
) -> Result<(), AppError> {
    if snapshot.is_empty() {
        return Err(AppError::InvalidConfig {
            field: "state_dir",
            detail: format!(
                "cannot {} empty state directory `{}` with zero persisted events",
                action.verb(),
                state_dir.as_str()
            ),
        });
    }
    Ok(())
}

/// Closed context verification outcome carried inside [`ValidatedResumeState`].
pub(crate) enum ContextReplayOutcome {
    /// Every referenced `ContextId` was verified against `contexts.jsonl` by
    /// `ExecutionState::replay_with_contexts`.
    Verified {
        contexts: ContextStore<String>,
        tail_health: ContextLogTailHealth,
        digest_status: LogDigestStatus,
    },
    /// `contexts.jsonl` was missing, unreadable, or inconsistent with accepted
    /// `Fact`s; `ExecutionState::replay` succeeded so read-only status callers
    /// can report `StatusDisposition::Corrupt`, while mutating `--resume` and
    /// `reconcile` callers fail closed with `error`.
    Unavailable {
        error: AppError,
        warning: Option<StatusDiagnostic>,
        tail_health: ContextLogTailHealth,
        digest_status: LogDigestStatus,
    },
}

/// Read-only validation witness produced exclusively by
/// [`load_validated_resume_state_readonly`] before any writable event log,
/// context log, or lock file is opened.
///
/// Shared by `run-plan --resume`, `sym status`, and `sym reconcile` so
/// event-log loading, `ExecutionState` replay, rejected-`EventId` restoration,
/// and missing/truncated/corrupt `contexts.jsonl` detection cannot diverge
/// between twin readers.
pub(crate) struct ValidatedResumeState {
    persistence: SessionPersistence,
    snapshot: EventLogSnapshot,
    event_log_tail_health: EventLogTailHealth,
    event_log_digest_status: LogDigestStatus,
    state: ExecutionState,
    context_replay: ContextReplayOutcome,
}

impl ValidatedResumeState {
    #[inline]
    #[must_use]
    pub(crate) const fn persistence(&self) -> &SessionPersistence {
        &self.persistence
    }

    #[inline]
    #[must_use]
    pub(crate) const fn snapshot(&self) -> &EventLogSnapshot {
        &self.snapshot
    }

    #[inline]
    #[must_use]
    pub(crate) const fn event_log_tail_health(&self) -> EventLogTailHealth {
        self.event_log_tail_health
    }

    #[inline]
    #[must_use]
    pub(crate) const fn event_log_digest_status(&self) -> LogDigestStatus {
        self.event_log_digest_status
    }

    #[inline]
    #[must_use]
    pub(crate) const fn state(&self) -> &ExecutionState {
        &self.state
    }

    #[inline]
    #[must_use]
    pub(crate) const fn context_status(&self) -> ContextRecoveryStatus {
        match self.context_replay {
            ContextReplayOutcome::Verified { .. } => ContextRecoveryStatus::Verified,
            ContextReplayOutcome::Unavailable { .. } => ContextRecoveryStatus::Unavailable,
        }
    }

    #[inline]
    #[must_use]
    pub(crate) fn context_warning(&self) -> Option<StatusDiagnostic> {
        match &self.context_replay {
            ContextReplayOutcome::Verified { .. } => None,
            ContextReplayOutcome::Unavailable { warning, .. } => warning.clone(),
        }
    }

    #[inline]
    #[must_use]
    pub(crate) const fn context_log_tail_health(&self) -> ContextLogTailHealth {
        match self.context_replay {
            ContextReplayOutcome::Verified { tail_health, .. }
            | ContextReplayOutcome::Unavailable { tail_health, .. } => tail_health,
        }
    }

    #[inline]
    #[must_use]
    pub(crate) const fn context_log_digest_status(&self) -> LogDigestStatus {
        match self.context_replay {
            ContextReplayOutcome::Verified { digest_status, .. }
            | ContextReplayOutcome::Unavailable { digest_status, .. } => digest_status,
        }
    }

    #[inline]
    #[must_use]
    pub(crate) const fn verified_contexts(&self) -> Option<&ContextStore<String>> {
        match &self.context_replay {
            ContextReplayOutcome::Verified { contexts, .. } => Some(contexts),
            ContextReplayOutcome::Unavailable { .. } => None,
        }
    }

    /// Verify that both `contexts.jsonl` and every referenced `Job` artifact are
    /// intact before a mutating `Session` command (`run-plan --resume` or
    /// `sym reconcile`) opens writable logs.
    ///
    /// Single shared read-only gate so mutating commands cannot verify contexts
    /// without also verifying job artifacts.
    pub(crate) fn require_intact_session(
        &self,
        action: SessionMutationAction,
    ) -> Result<(), AppError> {
        match &self.context_replay {
            ContextReplayOutcome::Verified { .. } => crate::status::require_intact_job_artifacts(
                action,
                self.persistence.dir(),
                self.state.view(),
            ),
            ContextReplayOutcome::Unavailable { error, .. } => Err(error.clone()),
        }
    }
}

pub(super) enum LoadedContextLog {
    Present(ContextStore<String>, ContextLogTailHealth, LogDigestStatus),
    Missing,
    Unreadable(StoreError),
}

pub(crate) struct ReplayedSessionContexts {
    state: ExecutionState,
    context_replay: ContextReplayOutcome,
}

#[cfg(test)]
pub(crate) fn replay_with_context_fallback(
    accepted: &[Accepted<Fact>],
    loaded_contexts: ContextStore<String>,
    ctx_tail_health: ContextLogTailHealth,
) -> Result<ReplayedSessionContexts, AppError> {
    replay_with_context_fallback_and_digest(
        accepted,
        loaded_contexts,
        ctx_tail_health,
        LogDigestStatus::Verified,
    )
}

fn replay_with_context_fallback_and_digest(
    accepted: &[Accepted<Fact>],
    loaded_contexts: ContextStore<String>,
    ctx_tail_health: ContextLogTailHealth,
    ctx_digest_status: LogDigestStatus,
) -> Result<ReplayedSessionContexts, AppError> {
    match ExecutionState::replay_with_contexts(accepted, &loaded_contexts) {
        Ok(state) => Ok(ReplayedSessionContexts {
            state,
            context_replay: ContextReplayOutcome::Verified {
                contexts: loaded_contexts,
                tail_health: ctx_tail_health,
                digest_status: ctx_digest_status,
            },
        }),
        Err(
            err @ (KernelError::MissingContext(_)
            | KernelError::Context(_)
            | KernelError::JobOutputNotMonotonic { .. }
            | KernelError::CompositeEntryContextMismatch { .. }
            | KernelError::CompositeEntryStillAdmissible { .. }),
        ) => {
            let state = ExecutionState::replay(accepted).map_err(RuntimeError::Kernel)?;
            let warning = bound_diagnostic(&format!("context replay mismatch: {err}"));
            let error = match err {
                KernelError::MissingContext(ctx_id) => {
                    AppError::Runtime(RuntimeError::IncompleteContextRecovery(ctx_id))
                }
                other => AppError::Runtime(RuntimeError::Kernel(other)),
            };
            Ok(ReplayedSessionContexts {
                state,
                context_replay: ContextReplayOutcome::Unavailable {
                    error,
                    warning,
                    tail_health: ctx_tail_health,
                    digest_status: ctx_digest_status,
                },
            })
        }
        Err(err) => Err(AppError::Runtime(RuntimeError::Kernel(err))),
    }
}

pub(crate) fn restore_rejected_ids(
    state: &mut ExecutionState,
    rejected: &[EventId],
) -> Result<(), AppError> {
    for &rejected_id in rejected {
        if state.restore_rejected(rejected_id).is_err() {
            return Err(AppError::Runtime(RuntimeError::SnapshotConflict(rejected_id)));
        }
    }
    Ok(())
}

/// Construct a [`ValidatedResumeState`] witness from read-only snapshot and
/// context-log inputs opened by the composition root.
pub(super) fn build_validated_resume_state(
    persistence: SessionPersistence,
    snapshot: EventLogSnapshot,
    event_log_tail_health: EventLogTailHealth,
    event_log_digest_status: LogDigestStatus,
    loaded_contexts: LoadedContextLog,
) -> Result<ValidatedResumeState, AppError> {
    let ReplayedSessionContexts { mut state, context_replay } = match loaded_contexts {
        LoadedContextLog::Present(contexts, ctx_tail_health, ctx_digest_status) => {
            replay_with_context_fallback_and_digest(
                &snapshot.accepted,
                contexts,
                ctx_tail_health,
                ctx_digest_status,
            )?
        }
        LoadedContextLog::Missing => replay_with_context_fallback_and_digest(
            &snapshot.accepted,
            ContextStore::new(),
            ContextLogTailHealth::Missing,
            LogDigestStatus::Verified,
        )?,
        LoadedContextLog::Unreadable(err @ StoreError::UnsupportedFormatVersion(_)) => {
            return Err(AppError::Runtime(RuntimeError::Store(err)));
        }
        LoadedContextLog::Unreadable(store_err) => {
            let state = ExecutionState::replay(&snapshot.accepted).map_err(RuntimeError::Kernel)?;
            let warning = bound_diagnostic(&format!("failed to load contexts: {store_err}"));
            ReplayedSessionContexts {
                state,
                context_replay: ContextReplayOutcome::Unavailable {
                    error: AppError::Runtime(RuntimeError::Store(store_err)),
                    warning,
                    tail_health: ContextLogTailHealth::Unknown,
                    digest_status: LogDigestStatus::Verified,
                },
            }
        }
    };

    restore_rejected_ids(&mut state, &snapshot.rejected).map(|()| ValidatedResumeState {
        persistence,
        snapshot,
        event_log_tail_health,
        event_log_digest_status,
        state,
        context_replay,
    })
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
            Fact::SessionCompleted { head_context_id, .. } => {
                referenced.push(*head_context_id);
            }
            Fact::ContextUpdated { context_id, .. } => {
                referenced.push(*context_id);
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
            Fact::SessionCancelled { .. }
            | Fact::JobSubmitted { .. }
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
            | Fact::SpliceRejected { .. }
            | Fact::AdmissionsPaused { .. }
            | Fact::AdmissionsResumed { .. }
            | Fact::SteeringGuidanceQueued { .. } => {}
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
    require_non_empty_event_snapshot(SessionMutationAction::Resume, state_dir, snapshot)?;
    ExecutionState::replay(&snapshot.accepted).map_err(kernel_err_to_app).and_then(|mut state| {
        restore_rejected_ids(&mut state, &snapshot.rejected)?;
        verify_resumed_plan(
            dir,
            state.view(),
            compiled,
            steps,
            expected_bindings,
            requested_capacity,
            Some(expected_bindings.run_config.task_timeout),
        )
    })
}

/// Re-verify `ContextStore` completeness, causal replay, and referenced `Job`
/// artifact integrity while exclusive writer locks are held.
///
/// Shared by `run-plan --resume` and `sym reconcile` so neither mutating
/// command can proceed if contexts or artifacts changed after its read-only
/// pre-check.
pub(crate) fn verify_locked_session_integrity(
    action: SessionMutationAction,
    canonical_dir: &Path,
    snapshot: &symbiote_runtime::EventLogSnapshot,
    contexts: &ContextStore<String>,
) -> Result<ExecutionState, AppError> {
    verify_snapshot_contexts_present(&snapshot.accepted, contexts).and_then(|()| {
        ExecutionState::replay_with_contexts(&snapshot.accepted, contexts)
            .map_err(kernel_err_to_app)
            .and_then(|state| {
                // Repeated under the writer locks, because artifacts can change after the read-only pass.
                crate::status::require_intact_job_artifacts(action, canonical_dir, state.view())
                    .map(|()| state)
            })
    })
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
    validate_resume_event_snapshot(
        state_dir,
        canonical_dir,
        snapshot,
        compiled,
        steps,
        expected_bindings,
        requested_capacity,
    )
    .and_then(|verified| {
        verify_locked_session_integrity(
            SessionMutationAction::Resume,
            canonical_dir,
            snapshot,
            contexts,
        )
        .map(|_| verified)
    })
}
