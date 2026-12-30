//! Plan compilation, capability routing, durable persistence, and concurrent
//! CLI execution for `symbiote run-plan`.

mod bindings;
mod execution;
mod fresh_state;
mod gate_worker;
mod gates;
mod ndjson;
mod platform;
mod resume;
mod retry;
mod routing;
mod types;

use core::cell::Cell;
use core::sync::atomic::AtomicBool;
use core::time::Duration;
use std::fs;
use std::io::Read as _;
use std::path::{Path, PathBuf};

use symbiote_adapter_cli::{
    CliExecutionMode, ConcurrentCliWorkerPort, ProcessSpawner, UnroutedJobPolicy,
};
use symbiote_context::{Context, ContextStore};
use symbiote_kernel::SessionId;
use symbiote_petri::GuardTag;
use symbiote_plan::{CompileMode, CompiledPlan};
use symbiote_runtime::{
    ClockPort, Coordinator, DeterministicEnv, DrainWaitKind, DrainWaitPort, FileContextLog,
    FileEventLogStore, LogDigestStatus, RuntimeError, SessionPersistence, StoreError, TempIdPort,
};

use crate::cli::{
    CatalogMode, ExecutionMode, MAX_PLAN_CAPACITY, PlanCapacity, ResumeMode, RunPlanOptions,
    StateDirPath, TaskTimeout,
};
use crate::provenance::DurableProvenanceIndex;
use crate::session::{AppError, build_cli_provider_config, checked_event_count, store_err_to_app};
use crate::status::{
    ContextLogTailHealth, EventLogTailHealth, OpenReadOnlyRegularError, open_readonly_regular_file,
};

pub use self::fresh_state::{
    ArtifactsDirFreshState, ContextLogFreshState, EventLogFreshState, FreshStartDecision,
    FreshStateDirObservation, PlanBindingsFreshState, SymbioteTempFileKind, classify_fresh_start,
    classify_symbiote_temp_file_name, is_unstarted_without_event_log,
    is_valid_bindings_temp_prefix,
};
pub use self::gates::{
    GateCliConfig, GateCommandLine, GateCommandSpec, GateSpecFormatVersion, GateSpecPath,
    GateSpecSource, MAX_GATE_COMMANDS, MAX_GATE_EXCERPT_BYTES, MAX_GATE_FEEDBACK_BYTES,
    MAX_GATE_SPEC_BYTES, bounded_excerpt_limit,
};
pub use self::ndjson::{
    WorkerTelemetryEvent, format_fact_progress_ndjson, format_fact_progress_ndjson_with_diagnostic,
    format_interrupted_ndjson, format_process_containment_ndjson, format_steering_applied_ndjson,
    format_worker_telemetry_ndjson,
};
#[cfg(test)]
use self::routing::compiled_binding_for_job;
pub use self::routing::{build_plan_router, validate_concurrent_write_workdirs};
pub(crate) use self::types::BoundedList;
pub use self::types::{
    BlockedPollCount, BoundedListError, CompiledStepList, CompiledStepSummary, InDoubtJobList,
    InDoubtJobSummary, MAX_COMPILED_STEPS, MAX_TOTAL_BLOCKED_POLLS, PlanDryRunSummary,
    PlanExecutionOutput, PlanRunSummary, SyntheticStepPresence, load_and_compile_plan,
    load_and_compile_plan_with_mode,
};

pub(crate) use self::bindings::{
    PersistedStatusPlan, load_persisted_status_plan, load_status_plan,
};
#[cfg(test)]
pub(crate) use self::resume::replay_with_context_fallback;
pub(crate) use self::resume::{
    SessionMutationAction, require_non_empty_event_snapshot, restore_rejected_ids,
    verify_locked_session_integrity,
};

#[cfg(test)]
use self::bindings::build_persisted_plan_bindings;
use self::bindings::{
    MAX_PLAN_BINDINGS_BYTES, PLAN_BINDINGS_FILE_NAME, PersistedPlanBindings,
    PlanBindingsPublishMode, PublishedPlanBindings, SerializedPlanBindings,
    build_persisted_plan_bindings_with_gates, decode_plan_bindings_bytes,
    read_bounded_plan_bindings, remove_owned_plan_file_for_check, remove_plan_path,
    save_plan_bindings_bytes_with_mode_anchor_temp_id_and_dir_sync,
};
#[cfg(test)]
use self::bindings::{
    PersistedRunConfig, PlanBindingsSaveOps, SessionRunConfig,
    remove_plan_file_ignoring_not_found_with, save_plan_bindings,
    save_plan_bindings_bytes_with_ops, save_plan_bindings_with_dir_sync, write_and_sync_plan_file,
};
#[cfg(all(test, unix))]
use self::bindings::{
    remove_temp_plan_after_link_with_checks, rollback_owned_plan_file_with_sync,
    save_plan_bindings_bytes_with_anchor_and_ops, verify_published_plan_target_with_recovery,
    verify_temp_plan_file_with_recovery,
};
#[cfg(test)]
use self::execution::{
    BudgetStopDisposition, check_normal_in_doubt_halt, classify_budget_stop,
    finalize_plan_summary_dyn,
};
use self::execution::{
    PlanLoopParams, WorktreeProvenanceTracker, active_worktree_starts, catalog_for_mode,
    catalog_ids_for_mode, drive_plan_coordinator, execute_fresh_in_memory, initial_plan_context,
};
use self::gate_worker::{GateRouteTable, PlanGateWorkerPort, SharedSpawner};
use self::ndjson::format_session_recovered_ndjson;
#[cfg(test)]
use self::ndjson::{
    format_completed_ndjson, format_halted_ndjson, format_in_doubt_halted_ndjson,
    format_report_dropped_ndjson, format_report_refused_ndjson,
};
use self::platform::{PlanDirAnchor, PlanFileIdentity};
#[cfg(all(test, unix))]
use self::platform::{
    PlanPathIdentityCheck, cleanup_uninspected_temp_plan_file_for_meta,
    create_temp_plan_bindings_file, create_temp_plan_bindings_file_with,
    ensure_plan_dir_identity_matches, plan_path_identity_check,
};
use self::resume::{
    LoadedContextLog, LockedOpenError, ValidatedResumeState, build_validated_resume_state,
    reject_parent_traversal_through_missing_dir, validate_initial_context_for_store,
    validate_resume_snapshot_and_plan, verify_resumed_plan,
};
#[cfg(test)]
use self::resume::{started_session_and_workflow, verify_snapshot_contexts_present};
#[cfg(test)]
use self::routing::build_plan_router_with_base;
use self::routing::{PinnedWorktreeSpawner, PlanRouting, PromptPreflight};

fn open_session_persistence_and_anchor_with_dyn<'a>(
    state_dir: &StateDirPath,
    temp_id: &'a dyn TempIdPort,
    anchor_fn: &mut dyn FnMut(&Path) -> Result<PlanDirAnchor, AppError>,
) -> Result<(SessionPersistence<&'a dyn TempIdPort>, PlanDirAnchor), AppError> {
    SessionPersistence::open_with_temp_id(state_dir.as_str(), temp_id)
        .map_err(store_err_to_app)
        .and_then(|persistence| {
            anchor_fn(Path::new(state_dir.as_str())).map(|dir_anchor| (persistence, dir_anchor))
        })
}

fn open_session_persistence_and_anchor<'a>(
    state_dir: &StateDirPath,
    temp_id: &'a dyn TempIdPort,
) -> Result<(SessionPersistence<&'a dyn TempIdPort>, PlanDirAnchor), AppError> {
    open_session_persistence_and_anchor_with_dyn(state_dir, temp_id, &mut PlanDirAnchor::open)
}

struct LeftoverTempFile {
    path: PathBuf,
    identity: PlanFileIdentity,
}

struct GuardedFreshStartPlan {
    publish_mode: PlanBindingsPublishMode,
    leftover_log_temp_files: Vec<LeftoverTempFile>,
    leftover_bindings_temp_files: Vec<LeftoverTempFile>,
}

impl Default for GuardedFreshStartPlan {
    fn default() -> Self {
        Self {
            publish_mode: PlanBindingsPublishMode::CreateExclusive,
            leftover_log_temp_files: Vec::new(),
            leftover_bindings_temp_files: Vec::new(),
        }
    }
}

struct ScannedFreshStateDir {
    observation: FreshStateDirObservation,
    existing_bindings: Option<PlanFileIdentity>,
    leftover_log_temp_files: Vec<LeftoverTempFile>,
    leftover_bindings_temp_files: Vec<LeftoverTempFile>,
}

fn inspect_existing_plan_bindings(path: &Path) -> Option<PlanFileIdentity> {
    fs::symlink_metadata(path).ok().filter(fs::Metadata::is_file).and_then(|_| {
        open_readonly_regular_file(path).ok().and_then(|mut file| {
            file.metadata().ok().map(|meta| PlanFileIdentity::from_metadata(&meta)).and_then(
                |identity| {
                    read_bounded_plan_bindings(&mut file, path)
                        .and_then(|bytes| decode_plan_bindings_bytes(&bytes, path))
                        .ok()
                        .map(|_| identity)
                },
            )
        })
    })
}

fn inspect_artifacts_dir(path: &Path) -> ArtifactsDirFreshState {
    let is_empty_real_dir = fs::symlink_metadata(path)
        .ok()
        .filter(fs::Metadata::is_dir)
        .and_then(|_| fs::read_dir(path).ok())
        .and_then(|mut entries| entries.next().transpose().ok())
        .is_some_and(|first| first.is_none());
    if is_empty_real_dir {
        ArtifactsDirFreshState::EmptyDir
    } else {
        ArtifactsDirFreshState::NonEmptyOrInvalid
    }
}

fn inspect_symbiote_temp_file(kind: SymbioteTempFileKind, path: &Path) -> Option<PlanFileIdentity> {
    fs::symlink_metadata(path).ok().filter(fs::Metadata::is_file).and_then(|lmeta| match kind {
        SymbioteTempFileKind::EventLog | SymbioteTempFileKind::ContextLog => {
            (lmeta.len() == 0).then(|| PlanFileIdentity::from_metadata(&lmeta))
        }
        SymbioteTempFileKind::PlanBindings => {
            let max_bytes = u64::try_from(MAX_PLAN_BINDINGS_BYTES).unwrap_or(u64::MAX);
            open_readonly_regular_file(path).ok().and_then(|mut file| {
                file.metadata().ok().filter(|fmeta| fmeta.len() <= max_bytes).and_then(|fmeta| {
                    let mut prefix = Vec::new();
                    std::io::Read::by_ref(&mut file)
                        .take(32)
                        .read_to_end(&mut prefix)
                        .ok()
                        .filter(|_| is_valid_bindings_temp_prefix(&prefix))
                        .map(|_| PlanFileIdentity::from_metadata(&fmeta))
                })
            })
        }
    })
}

fn scan_fresh_state_dir(
    dir: &Path,
    event_log_override: Option<EventLogFreshState>,
) -> Result<ScannedFreshStateDir, AppError> {
    let entries = fs::read_dir(dir)
        .and_then(Iterator::collect::<std::io::Result<Vec<_>>>)
        .map_err(|err| AppError::Io {
            operation: "read state directory",
            detail: format!("`{}`: {err}", dir.display()),
        })?;
    let mut observation = FreshStateDirObservation {
        event_log: event_log_override.unwrap_or(EventLogFreshState::Absent),
        context_log: ContextLogFreshState::Absent,
        plan_bindings: PlanBindingsFreshState::Absent,
        artifacts_dir: ArtifactsDirFreshState::Absent,
        has_log_temp_files: false,
        has_bindings_temp_files: false,
        has_other_entries: false,
    };
    let mut existing_bindings = None;
    let mut leftover_log_temp_files = Vec::new();
    let mut leftover_bindings_temp_files = Vec::new();
    for entry in entries {
        let path = entry.path();
        let name = entry.file_name();
        match name.to_string_lossy().as_ref() {
            symbiote_runtime::EVENT_LOG_FILE_NAME => {
                if event_log_override.is_none() {
                    let is_empty = fs::symlink_metadata(&path).is_ok_and(|meta| meta.len() == 0);
                    observation.event_log = if is_empty {
                        EventLogFreshState::Empty
                    } else {
                        EventLogFreshState::TornFirstLine
                    };
                }
            }
            symbiote_runtime::CONTEXT_LOG_FILE_NAME => {
                let is_empty =
                    fs::symlink_metadata(&path).is_ok_and(|meta| meta.is_file() && meta.len() == 0);
                observation.context_log = if is_empty {
                    ContextLogFreshState::Empty
                } else {
                    ContextLogFreshState::NonEmpty
                };
            }
            PLAN_BINDINGS_FILE_NAME => {
                if let Some(identity) = inspect_existing_plan_bindings(&path) {
                    observation.plan_bindings = PlanBindingsFreshState::Valid;
                    existing_bindings = Some(identity);
                } else {
                    observation.plan_bindings = PlanBindingsFreshState::Invalid;
                }
            }
            symbiote_runtime::ARTIFACTS_DIR_NAME => {
                observation.artifacts_dir = inspect_artifacts_dir(&path);
            }
            other => {
                if let Some(kind) = classify_symbiote_temp_file_name(other)
                    && let Some(identity) = inspect_symbiote_temp_file(kind, &path)
                {
                    let leftover = LeftoverTempFile { path, identity };
                    match kind {
                        SymbioteTempFileKind::EventLog | SymbioteTempFileKind::ContextLog => {
                            observation.has_log_temp_files = true;
                            leftover_log_temp_files.push(leftover);
                        }
                        SymbioteTempFileKind::PlanBindings => {
                            observation.has_bindings_temp_files = true;
                            leftover_bindings_temp_files.push(leftover);
                        }
                    }
                } else {
                    observation.has_other_entries = true;
                }
            }
        }
    }
    Ok(ScannedFreshStateDir {
        observation,
        existing_bindings,
        leftover_log_temp_files,
        leftover_bindings_temp_files,
    })
}

fn decision_to_fresh_start_plan(
    state_dir: &StateDirPath,
    scanned: ScannedFreshStateDir,
) -> Result<GuardedFreshStartPlan, AppError> {
    match classify_fresh_start(scanned.observation) {
        FreshStartDecision::StartFresh | FreshStartDecision::StartReplacingBindings => {
            let publish_mode = scanned.existing_bindings.map_or(
                PlanBindingsPublishMode::CreateExclusive,
                PlanBindingsPublishMode::ReplaceVerified,
            );
            Ok(GuardedFreshStartPlan {
                publish_mode,
                leftover_log_temp_files: scanned.leftover_log_temp_files,
                leftover_bindings_temp_files: scanned.leftover_bindings_temp_files,
            })
        }
        FreshStartDecision::RefuseAlreadyStarted => Err(AppError::InvalidConfig {
            field: "state_dir",
            detail: format!(
                "state directory `{}` already contains an event log; pass --resume to recover",
                state_dir.as_str()
            ),
        }),
        FreshStartDecision::RefuseMissingEventLogDamage => Err(AppError::InvalidConfig {
            field: "state_dir",
            detail: format!(
                "state directory `{}` is not empty and is missing `event_log.jsonl` beside existing state; inspect or recover it before starting a new session",
                state_dir.as_str()
            ),
        }),
        FreshStartDecision::RefuseNonEmpty => Err(AppError::InvalidConfig {
            field: "state_dir",
            detail: format!(
                "state directory `{}` is not empty; use a new or empty directory or pass --resume to recover",
                state_dir.as_str()
            ),
        }),
    }
}

fn cleanup_leftover_temp_files(
    dir_anchor: &PlanDirAnchor,
    state_dir: &Path,
    leftover_temp_files: &[LeftoverTempFile],
    remove_fn: &mut dyn FnMut(&Path) -> std::io::Result<()>,
    sync_dir_fn: &mut dyn FnMut(&PlanDirAnchor, &Path) -> Result<(), AppError>,
) -> Result<(), AppError> {
    if leftover_temp_files.is_empty() {
        return Ok(());
    }
    dir_anchor.lock_exclusive(state_dir).and_then(|_dir_lock| {
        let mut removed_any = false;
        for temp in leftover_temp_files {
            let removed = remove_owned_plan_file_for_check(
                dir_anchor.check_path(state_dir),
                temp.identity.check_path(&temp.path),
                &temp.path,
                remove_fn,
            )
            .map_err(|detail| AppError::Io {
                operation: "remove leftover temporary file",
                detail,
            })?;
            removed_any |= removed;
        }
        if removed_any {
            sync_dir_fn(dir_anchor, state_dir)?;
        }
        Ok(())
    })
}

fn validate_fresh_dir_readonly(state_dir: &StateDirPath, dir: &Path) -> Result<(), AppError> {
    if !dir.is_dir() {
        return Err(AppError::InvalidConfig {
            field: "state_dir",
            detail: format!("state directory `{}` is not a directory", state_dir.as_str()),
        });
    }
    scan_fresh_state_dir(dir, Some(EventLogFreshState::Absent)).and_then(|mut scanned| {
        SessionPersistence::open_readonly(dir).map_err(store_err_to_app).and_then(|readonly| {
            let event_log_state = if let Err(OpenReadOnlyRegularError::NotFound) =
                open_readonly_regular_file(&readonly.event_log_path())
            {
                EventLogFreshState::Absent
            } else {
                let (snapshot, tail_health) = readonly
                    .load_readonly_event_log_snapshot_with_health()
                    .map_err(RuntimeError::Store)?;
                if !snapshot.is_empty() {
                    EventLogFreshState::HasPersistedEvents
                } else if tail_health == symbiote_runtime::LogTailHealth::TornTrailingLine {
                    EventLogFreshState::TornFirstLine
                } else {
                    EventLogFreshState::Empty
                }
            };
            if matches!(
                event_log_state,
                EventLogFreshState::Empty | EventLogFreshState::TornFirstLine
            ) {
                match open_readonly_regular_file(&readonly.context_log_path()) {
                    Err(OpenReadOnlyRegularError::NotFound) => {}
                    _ => {
                        drop(
                            FileContextLog::<String>::load_readonly_with_health(dir)
                                .map_err(RuntimeError::Store)?,
                        );
                    }
                }
            }
            scanned.observation.event_log = event_log_state;
            decision_to_fresh_start_plan(state_dir, scanned).map(|_| ())
        })
    })
}

fn validate_fresh_state_readonly(state_dir: &StateDirPath) -> Result<(), AppError> {
    let dir = Path::new(state_dir.as_str());
    reject_parent_traversal_through_missing_dir(state_dir, dir)?;
    if !dir.exists() {
        return Ok(());
    }
    validate_fresh_dir_readonly(state_dir, dir)
}

fn validate_fresh_state_under_guard(
    state_dir: &StateDirPath,
    canonical_dir: &Path,
    snapshot: &symbiote_runtime::EventLogSnapshot,
    contexts: &ContextStore<String>,
    initial_context: &Context<String>,
) -> Result<GuardedFreshStartPlan, AppError> {
    let event_log_override =
        (!snapshot.is_empty()).then_some(EventLogFreshState::HasPersistedEvents);
    scan_fresh_state_dir(canonical_dir, event_log_override)
        .and_then(|scanned| decision_to_fresh_start_plan(state_dir, scanned))
        .and_then(|plan| {
            validate_initial_context_for_store(contexts, initial_context).map(|()| plan)
        })
}

fn load_readonly_context_log(
    state_dir: &StateDirPath,
    persistence: &SessionPersistence,
) -> LoadedContextLog {
    let path = persistence.context_log_path();
    match open_readonly_regular_file(&path) {
        Err(OpenReadOnlyRegularError::NotFound) => LoadedContextLog::Missing,
        Err(OpenReadOnlyRegularError::NonRegular) => LoadedContextLog::Unreadable(
            StoreError::InvalidPath(symbiote_runtime::StorePathError::NotARegularFile),
        ),
        Err(OpenReadOnlyRegularError::DanglingSymlink(err) | OpenReadOnlyRegularError::Io(err)) => {
            LoadedContextLog::Unreadable(StoreError::Io {
                op: symbiote_runtime::StoreIoOp::OpenFile,
                kind: symbiote_runtime::StoreIoErrorKind::from_io_error_kind(err.kind()),
            })
        }
        Ok(_file) => {
            match FileContextLog::<String>::load_readonly_with_integrity(state_dir.as_str()) {
                Ok((loaded_contexts, integrity)) => LoadedContextLog::Present(
                    loaded_contexts,
                    ContextLogTailHealth::from(integrity.tail_health),
                    integrity.digest_status,
                ),
                Err(store_err) => LoadedContextLog::Unreadable(store_err),
            }
        }
    }
}

fn is_unstarted_dir_without_event_log(persistence: &SessionPersistence) -> bool {
    scan_fresh_state_dir(persistence.dir(), Some(EventLogFreshState::Absent))
        .is_ok_and(|scanned| is_unstarted_without_event_log(scanned.observation))
}

fn load_readonly_event_log(
    persistence: &SessionPersistence,
) -> Result<(symbiote_runtime::EventLogSnapshot, EventLogTailHealth, LogDigestStatus), AppError> {
    match open_readonly_regular_file(&persistence.event_log_path()) {
        Err(OpenReadOnlyRegularError::NotFound) => {
            if is_unstarted_dir_without_event_log(persistence) {
                Ok((
                    symbiote_runtime::EventLogSnapshot::new(),
                    EventLogTailHealth::Missing,
                    LogDigestStatus::Verified,
                ))
            } else {
                Err(AppError::Runtime(RuntimeError::Store(StoreError::Io {
                    op: symbiote_runtime::StoreIoOp::OpenFile,
                    kind: symbiote_runtime::StoreIoErrorKind::NotFound,
                })))
            }
        }
        _ => persistence
            .load_readonly_event_log_snapshot_with_integrity()
            .map(|(snapshot, integrity)| {
                (snapshot, EventLogTailHealth::from(integrity.tail_health), integrity.digest_status)
            })
            .map_err(|err| AppError::Runtime(RuntimeError::Store(err))),
    }
}

/// Perform the single shared read-only pre-validation pass over an already
/// opened read-only [`SessionPersistence`] without acquiring writer locks or
/// opening writable files.
///
/// Consumed by `run-plan --resume`, `sym status`, and `sym reconcile` so
/// unstarted-directory classification when `event_log.jsonl` is absent,
/// event-log replay, rejected-ID restoration, and missing/truncated/corrupt
/// `contexts.jsonl` detection share one code path.
pub(crate) fn validate_session_state_readonly(
    state_dir: &StateDirPath,
    persistence: SessionPersistence,
) -> Result<ValidatedResumeState, AppError> {
    let (snapshot, event_log_tail_health, event_log_digest_status) =
        load_readonly_event_log(&persistence)?;
    let loaded_contexts = load_readonly_context_log(state_dir, &persistence);
    build_validated_resume_state(
        persistence,
        snapshot,
        event_log_tail_health,
        event_log_digest_status,
        loaded_contexts,
    )
}

#[cfg(test)]
pub(crate) fn load_validated_resume_state_readonly(
    state_dir: &StateDirPath,
) -> Result<ValidatedResumeState, AppError> {
    SessionPersistence::open_readonly(state_dir.as_str())
        .map_err(store_err_to_app)
        .and_then(|persistence| validate_session_state_readonly(state_dir, persistence))
}

fn validate_resume_state_readonly(
    state_dir: &StateDirPath,
    compiled: &CompiledPlan,
    steps: &[CompiledStepSummary],
    expected_bindings: &PersistedPlanBindings,
    requested_capacity: PlanCapacity,
    requested_timeout: Option<TaskTimeout>,
) -> Result<TaskTimeout, AppError> {
    let dir = Path::new(state_dir.as_str());
    if !dir.is_dir() {
        return Err(AppError::InvalidConfig {
            field: "state_dir",
            detail: format!("cannot resume missing state directory `{}`", state_dir.as_str()),
        });
    }
    SessionPersistence::open_readonly(dir).map_err(store_err_to_app).and_then(|persistence| {
        validate_session_state_readonly(state_dir, persistence).and_then(|validated| {
            require_non_empty_event_snapshot(
                SessionMutationAction::Resume,
                state_dir,
                validated.snapshot(),
            )?;
            let (_, config) = verify_resumed_plan(
                dir,
                validated.state().view(),
                compiled,
                steps,
                expected_bindings,
                requested_capacity,
                requested_timeout,
            )?;
            validated.require_intact_session(SessionMutationAction::Resume)?;
            Ok(config.task_timeout)
        })
    })
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal helper threads TempIdPort and durability race hooks without monomorphization"
)]
fn open_fresh_persistent_logs_and_bindings_dyn(
    state_dir: &StateDirPath,
    encoded_bindings: &SerializedPlanBindings,
    initial_context: &Context<String>,
    temp_id: &dyn TempIdPort,
    before_open: &mut dyn FnMut(),
    after_guard: &mut dyn FnMut(&Path) -> Result<(), AppError>,
    before_commit: &mut dyn FnMut(&Path) -> Result<(), AppError>,
    sync_bindings_dir: &mut dyn FnMut(&PlanDirAnchor, &Path) -> Result<(), AppError>,
) -> Result<(FileEventLogStore, FileContextLog<String>, ContextStore<String>), AppError> {
    validate_fresh_state_readonly(state_dir)?;
    before_open();
    open_session_persistence_and_anchor(state_dir, temp_id).and_then(|(persistence, dir_anchor)| {
        let fresh_plan = Cell::new(GuardedFreshStartPlan::default());
        persistence
            .open_session_logs_with_commit::<String, LockedOpenError, _, _, _, (
                PublishedPlanBindings,
                &mut dyn FnMut(&PlanDirAnchor, &Path) -> Result<(), AppError>,
            )>(
                |canonical_dir, snapshot, contexts| {
                    validate_fresh_state_under_guard(
                        state_dir,
                        canonical_dir,
                        snapshot,
                        contexts,
                        initial_context,
                    )
                    .map_err(LockedOpenError)
                    .and_then(|plan| {
                        after_guard(canonical_dir).map_err(LockedOpenError).and_then(|()| {
                            cleanup_leftover_temp_files(
                                &dir_anchor,
                                canonical_dir,
                                &plan.leftover_log_temp_files,
                                &mut remove_plan_path,
                                &mut PlanDirAnchor::sync_all,
                            )
                            .map_err(LockedOpenError)
                            .map(|()| {
                                fresh_plan.set(plan);
                            })
                        })
                    })
                },
                |canonical_dir, verify_logs| {
                    before_commit(canonical_dir)?;
                    verify_logs().map_err(LockedOpenError::from)?;
                    let plan = fresh_plan.take();
                    cleanup_leftover_temp_files(
                        &dir_anchor,
                        canonical_dir,
                        &plan.leftover_bindings_temp_files,
                        &mut remove_plan_path,
                        &mut *sync_bindings_dir,
                    )?;
                    let published = save_plan_bindings_bytes_with_mode_anchor_temp_id_and_dir_sync(
                        canonical_dir,
                        &dir_anchor,
                        encoded_bindings,
                        plan.publish_mode,
                        temp_id,
                        &mut *sync_bindings_dir,
                    )?;
                    Ok((published, sync_bindings_dir))
                },
                |(published, sync_bindings_dir)| {
                    published
                        .rollback_with(&dir_anchor, &mut remove_plan_path, sync_bindings_dir)
                        .map_err(LockedOpenError::from)
                },
            )
            .map_err(|err| err.0)
    })
}

#[cfg(test)]
fn open_fresh_persistent_logs_and_bindings_with_sync_hook<O, G, C, S>(
    state_dir: &StateDirPath,
    encoded_bindings: &SerializedPlanBindings,
    initial_context: &Context<String>,
    mut before_open: O,
    mut after_guard: G,
    mut before_commit: C,
    mut sync_bindings_dir: S,
) -> Result<(FileEventLogStore, FileContextLog<String>, ContextStore<String>), AppError>
where
    O: FnMut(),
    G: FnMut(&Path) -> Result<(), AppError>,
    C: FnMut(&Path) -> Result<(), AppError>,
    S: FnMut(&PlanDirAnchor, &Path) -> Result<(), AppError>,
{
    let temp_id = symbiote_runtime::OsTempIdPort::new();
    open_fresh_persistent_logs_and_bindings_dyn(
        state_dir,
        encoded_bindings,
        initial_context,
        &temp_id,
        &mut before_open,
        &mut after_guard,
        &mut before_commit,
        &mut sync_bindings_dir,
    )
}

#[cfg(test)]
fn open_fresh_persistent_logs_and_bindings_with_race_hooks<O, G, C>(
    state_dir: &StateDirPath,
    encoded_bindings: &SerializedPlanBindings,
    initial_context: &Context<String>,
    before_open: O,
    after_guard: G,
    before_commit: C,
) -> Result<(FileEventLogStore, FileContextLog<String>, ContextStore<String>), AppError>
where
    O: FnMut(),
    G: FnMut(&Path) -> Result<(), AppError>,
    C: FnMut(&Path) -> Result<(), AppError>,
{
    open_fresh_persistent_logs_and_bindings_with_sync_hook(
        state_dir,
        encoded_bindings,
        initial_context,
        before_open,
        after_guard,
        before_commit,
        PlanDirAnchor::sync_all,
    )
}

#[cfg(test)]
fn open_fresh_persistent_logs_and_bindings_with_hooks<G, C>(
    state_dir: &StateDirPath,
    encoded_bindings: &SerializedPlanBindings,
    initial_context: &Context<String>,
    after_guard: G,
    before_commit: C,
) -> Result<(FileEventLogStore, FileContextLog<String>, ContextStore<String>), AppError>
where
    G: FnMut(&Path) -> Result<(), AppError>,
    C: FnMut(&Path) -> Result<(), AppError>,
{
    open_fresh_persistent_logs_and_bindings_with_race_hooks(
        state_dir,
        encoded_bindings,
        initial_context,
        || {},
        after_guard,
        before_commit,
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal helper forwards fresh durable state, TempIdPort, interrupt flag, and wait callback"
)]
fn execute_fresh_persistent<S: ProcessSpawner, Clk: ClockPort + Clone, T: TempIdPort>(
    state_dir: &StateDirPath,
    bindings: &PersistedPlanBindings,
    params: &PlanLoopParams<'_>,
    worker: PlanGateWorkerPort<S, Clk, T>,
    temp_id: &dyn TempIdPort,
    interrupt: &AtomicBool,
    wait: &mut dyn FnMut(DrainWaitKind, Duration),
    progress: &mut dyn FnMut(&str),
    warning_sink: &mut dyn std::io::Write,
) -> Result<PlanRunSummary, AppError> {
    SerializedPlanBindings::try_encode(bindings).and_then(|encoded_bindings| {
        initial_plan_context(params.options).and_then(|initial_context| {
            let (store, context_log, contexts) = open_fresh_persistent_logs_and_bindings_dyn(
                state_dir,
                &encoded_bindings,
                &initial_context,
                temp_id,
                &mut || {},
                &mut |_| Ok(()),
                &mut |_| Ok(()),
                &mut PlanDirAnchor::sync_all,
            )?;
            let canonical_dir = store.dir().to_path_buf();
            SessionPersistence::open_with_temp_id(&canonical_dir, temp_id)
                .and_then(|persistence| persistence.open_artifact_store())
                .map_err(store_err_to_app)
                .and_then(|artifact_store| {
                    let mut provenance_artifacts = artifact_store.clone();
                    let mut coord = Coordinator::with_context_sink(
                        store,
                        catalog_for_mode(bindings.run_config.catalog),
                        worker,
                        DeterministicEnv::new(),
                        bindings.run_config.scheduler_policy(),
                        contexts,
                        context_log,
                    )
                    .with_artifact_store(artifact_store);
                    let session_id = SessionId::const_new::<1>();
                    coord
                        .start_session(
                            session_id,
                            params.compiled.workflow().clone(),
                            initial_context,
                            GuardTag::const_new::<1>(),
                        )
                        .map_err(AppError::from)
                        .and_then(|started| {
                            progress(&format_fact_progress_ndjson(&started, params.compiled));
                            let mut tracker = WorktreeProvenanceTracker::new(
                                &canonical_dir,
                                &mut provenance_artifacts,
                                params.steps,
                                std::collections::BTreeMap::new(),
                            );
                            drive_plan_coordinator(
                                &mut coord,
                                session_id,
                                params,
                                Some(&mut tracker),
                                interrupt,
                                wait,
                                progress,
                                warning_sink,
                            )
                        })
                })
        })
    })
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal helper forwards resumed state, TempIdPort, interrupt flag, and wait callback"
)]
fn execute_resumed_persistent<S: ProcessSpawner, Clk: ClockPort + Clone, T: TempIdPort>(
    state_dir: &StateDirPath,
    steps: &[CompiledStepSummary],
    expected_bindings: &PersistedPlanBindings,
    params: &PlanLoopParams<'_>,
    worker: PlanGateWorkerPort<S, Clk, T>,
    temp_id: &dyn TempIdPort,
    interrupt: &AtomicBool,
    wait: &mut dyn FnMut(DrainWaitKind, Duration),
    progress: &mut dyn FnMut(&str),
    warning_sink: &mut dyn std::io::Write,
) -> Result<PlanRunSummary, AppError> {
    SessionPersistence::open_with_temp_id(state_dir.as_str(), temp_id)
        .map_err(store_err_to_app)
        .and_then(|persistence| {
            let mut resolved_config = expected_bindings.run_config.clone();
            let dir_for_guard = persistence.dir().to_path_buf();
            let (store, context_log, contexts) = persistence
                .open_session_logs_with_guard::<String, LockedOpenError, _>(|snapshot, contexts| {
                    validate_resume_snapshot_and_plan(
                        state_dir,
                        &dir_for_guard,
                        snapshot,
                        contexts,
                        params.compiled,
                        steps,
                        expected_bindings,
                        params.options.capacity,
                    )
                    .map(|(_session_id, cfg)| {
                        resolved_config = cfg;
                    })
                    .map_err(LockedOpenError)
                })
                .map_err(|err| err.0)?;
            let canonical_dir = store.dir().to_path_buf();
            persistence.open_artifact_store().map_err(store_err_to_app).and_then(|artifact_store| {
                let mut provenance_artifacts = artifact_store.clone();
                let active_starts = active_worktree_starts(
                    &DurableProvenanceIndex::load(&canonical_dir)?,
                    &provenance_artifacts,
                );
                Coordinator::recover_with_context_sink(
                    store,
                    catalog_for_mode(resolved_config.catalog),
                    worker,
                    DeterministicEnv::new(),
                    resolved_config.scheduler_policy(),
                    contexts,
                    context_log,
                )
                .map_err(AppError::from)
                .and_then(|coord| {
                    let mut coord = coord.with_artifact_store(artifact_store);
                    verify_resumed_plan(
                        &canonical_dir,
                        coord.view(),
                        params.compiled,
                        steps,
                        expected_bindings,
                        params.options.capacity,
                        Some(expected_bindings.run_config.task_timeout),
                    )
                    .and_then(|(recovered_session, effective_config)| {
                        let resumed_params = PlanLoopParams {
                            effective_capacity: effective_config.capacity,
                            ..*params
                        };
                        let recovered_count = coord.view().event_log().accepted().len();
                        progress(&format_session_recovered_ndjson(
                            recovered_session,
                            recovered_count,
                        ));
                        retry::retry_failed_steps(
                            &mut coord,
                            recovered_session,
                            &resumed_params,
                            progress,
                        )
                        .and_then(|()| {
                            let mut tracker = WorktreeProvenanceTracker::new(
                                &canonical_dir,
                                &mut provenance_artifacts,
                                steps,
                                active_starts,
                            );
                            drive_plan_coordinator(
                                &mut coord,
                                recovered_session,
                                &resumed_params,
                                Some(&mut tracker),
                                interrupt,
                                wait,
                                progress,
                                warning_sink,
                            )
                        })
                    })
                })
            })
        })
}

fn build_plan_dry_run_summary(
    options: &RunPlanOptions,
    fresh_capacity: symbiote_scheduler::Capacity,
    compiled: &CompiledPlan,
    steps: CompiledStepList,
) -> Result<Box<PlanDryRunSummary>, AppError> {
    checked_event_count("task_count", compiled.task_order().len()).and_then(|task_count| {
        checked_event_count("transition_count", compiled.workflow().net().transitions().len())
            .and_then(|transition_count| {
                checked_event_count("place_count", compiled.workflow().net().places().len()).map(
                    |place_count| {
                        Box::new(PlanDryRunSummary {
                            plan_path: options.plan_path.clone(),
                            filter: options.filter,
                            provider: options.provider,
                            worker_mode: options.worker_mode,
                            capacity: fresh_capacity,
                            task_timeout: options.task_timeout.unwrap_or_default(),
                            task_count,
                            transition_count,
                            place_count,
                            has_plan_fork: SyntheticStepPresence::from_present(
                                compiled.has_plan_fork(),
                            ),
                            has_plan_join: SyntheticStepPresence::from_present(
                                compiled.has_plan_join(),
                            ),
                            steps,
                        })
                    },
                )
            })
    })
}

/// Resolve the limit before dispatch. Keep implicit command limits out of the
/// saved gate policy so that older policies still compare equal on resume.
fn resolve_task_timeout(
    options: &RunPlanOptions,
    compiled: &CompiledPlan,
    steps: &[CompiledStepSummary],
    bindings: &PersistedPlanBindings,
    gate_routes: &mut GateRouteTable,
) -> Result<TaskTimeout, AppError> {
    let timeout = match (&options.state_dir, options.resume) {
        (Some(dir), ResumeMode::Resume) => validate_resume_state_readonly(
            dir,
            compiled,
            steps,
            bindings,
            options.capacity,
            options.task_timeout,
        )?,
        _ => bindings.run_config.task_timeout,
    };
    if let Some(GateSpecSource::Commands(_)) = options.gate_config.as_ref().map(|cfg| &cfg.source) {
        for route in gate_routes.values_mut() {
            for command in &mut route.commands {
                command.timeout_secs = Some(timeout.seconds());
            }
        }
    }
    Ok(timeout)
}

/// Resolve protected directories before reading the manifest. Reuse that policy
/// and the parsed graph if any selected task needs a trial.
fn compile_plan_for_execution(
    options: &RunPlanOptions,
) -> Result<
    (
        CompiledPlan,
        PlanRouting,
        symbiote_adapter_cli::CapabilityTaskRouter,
        GateRouteTable,
        CompiledStepList,
    ),
    AppError,
> {
    let compile_mode = options
        .gate_config
        .as_ref()
        .map_or(CompileMode::Direct, |cfg| CompileMode::GateLoop(cfg.max_tries));
    let graph = types::load_plan_graph(&options.plan_path)?;
    let filter = options.filter.to_plan_filter();
    let mut compiled = graph.compile_with_mode(filter, compile_mode)?;
    let routing = PlanRouting::resolve(
        &options.plan_path,
        &compiled,
        options.execution_mode,
        options.gate_config.as_ref(),
    )?;
    if let Some(policy) = &routing.policy
        && compiled.task_order().iter().any(|id| policy.trials_for_task(id).next().is_some())
    {
        compiled = graph.compile_with_gate_trials(filter, policy.persisted().max_tries, |id| {
            policy.trials_for_task(id).count()
        })?;
    }
    let catalog_ids = catalog_ids_for_mode(options.catalog);
    let profile = options.provider.to_cli_provider_kind().schema_profile();
    initial_plan_context(options).and_then(|initial_context| {
        let preflight = PromptPreflight {
            initial_context: &initial_context,
            catalog_ids: &catalog_ids,
            profile,
        };
        routing
            .bind(&compiled, &preflight)
            .map(|(router, gates, steps)| (compiled, routing, router, gates, steps))
    })
}

enum PlanExecutionTarget {
    FreshInMemory,
    FreshPersistent(StateDirPath),
    ResumedPersistent(StateDirPath),
}

#[expect(
    clippy::type_complexity,
    reason = "internal tuple avoids introducing extra private declarations for dry-run vs execution split"
)]
fn prepare_plan_execution(
    options: &RunPlanOptions,
) -> Result<
    Result<
        Box<(
            CompiledPlan,
            CompiledStepList,
            symbiote_adapter_cli::CapabilityTaskRouter,
            GateRouteTable,
            PersistedPlanBindings,
            symbiote_adapter_cli::CliProviderConfig,
            symbiote_scheduler::Capacity,
            PlanExecutionTarget,
        )>,
        Box<PlanDryRunSummary>,
    >,
    AppError,
> {
    if options.resume == ResumeMode::Resume && options.execution_mode == ExecutionMode::DryRun {
        return Err(AppError::InvalidConfig {
            field: "resume",
            detail: "--resume cannot be combined with --dry-run".to_owned(),
        });
    }
    if options.catalog == CatalogMode::Starter
        && options.worker_mode == CliExecutionMode::WorkspaceWrite
    {
        return Err(AppError::InvalidConfig {
            field: "catalog",
            detail: "starter pattern catalog cannot be combined with workspace-write worker mode"
                .to_owned(),
        });
    }
    if let PlanCapacity::Explicit(cap) = options.capacity
        && cap.as_u16() > MAX_PLAN_CAPACITY
    {
        return Err(AppError::InvalidConfig {
            field: "capacity",
            detail: format!(
                "plan capacity {} exceeds maximum {MAX_PLAN_CAPACITY}",
                cap.into_inner()
            ),
        });
    }
    let fresh_capacity = options.capacity.resolve_fresh();
    let (compiled, routing, mut router, mut gate_routes, steps) =
        compile_plan_for_execution(options)?;
    let base_dir = routing.fallback_dir;
    if options.resume == ResumeMode::Fresh {
        validate_concurrent_write_workdirs(steps.as_slice(), options.worker_mode, fresh_capacity)?;
    }

    if options.execution_mode == ExecutionMode::DryRun {
        return build_plan_dry_run_summary(options, fresh_capacity, &compiled, steps).map(Err);
    }

    let mut persisted_bindings = build_persisted_plan_bindings_with_gates(
        &compiled,
        &steps,
        options,
        fresh_capacity,
        &base_dir,
        routing.policy.map(|policy| policy.persisted().clone()),
    );
    let timeout = resolve_task_timeout(
        options,
        &compiled,
        steps.as_slice(),
        &persisted_bindings,
        &mut gate_routes,
    )?;
    persisted_bindings.run_config.task_timeout = timeout;
    let mut provider_config = build_cli_provider_config(
        options.provider.to_cli_provider_kind(),
        options.model.clone(),
        options.worker_mode,
        &options.env_passthrough,
    );
    provider_config.working_dir = Some(base_dir);
    provider_config = provider_config
        .with_timeout_secs(timeout.seconds())
        .with_liveness_timeout_secs(options.liveness_timeout_secs)
        .with_build_cache(options.build_cache.clone());
    if options.worker_mode == CliExecutionMode::WorkspaceWrite {
        router = router.with_unrouted_policy(UnroutedJobPolicy::FailClosed);
    }
    let target = match (&options.state_dir, options.resume) {
        (None, ResumeMode::Fresh) => PlanExecutionTarget::FreshInMemory,
        (Some(state_dir), ResumeMode::Fresh) => {
            PlanExecutionTarget::FreshPersistent(state_dir.clone())
        }
        (Some(state_dir), ResumeMode::Resume) => {
            PlanExecutionTarget::ResumedPersistent(state_dir.clone())
        }
        (None, ResumeMode::Resume) => {
            return Err(AppError::MissingConfig("--state-dir (required with --resume)"));
        }
    };

    Ok(Ok(Box::new((
        compiled,
        steps,
        router,
        gate_routes,
        persisted_bindings,
        provider_config,
        fresh_capacity,
        target,
    ))))
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal helper forwards execution ports, callbacks, and warning sink"
)]
fn execute_plan_with_wait_dyn<S: ProcessSpawner>(
    options: &RunPlanOptions,
    spawner: S,
    clock: &dyn ClockPort,
    temp_id: &dyn TempIdPort,
    interrupt: &AtomicBool,
    wait: &mut dyn FnMut(DrainWaitKind, Duration),
    progress: &mut dyn FnMut(&str),
    warning_sink: &mut dyn std::io::Write,
) -> Result<PlanExecutionOutput, AppError> {
    let (
        compiled,
        steps,
        router,
        gate_routes,
        persisted_bindings,
        provider_config,
        fresh_capacity,
        target,
    ) = match prepare_plan_execution(options)? {
        Err(dry_run) => return Ok(PlanExecutionOutput::DryRun(*dry_run)),
        Ok(run) => *run,
    };
    let shared_spawner = SharedSpawner::new(spawner);
    let cli_worker = ConcurrentCliWorkerPort::with_clock_and_temp_id(
        provider_config,
        PinnedWorktreeSpawner::new(shared_spawner.clone(), clock),
        clock,
        temp_id,
        catalog_ids_for_mode(options.catalog),
    )
    .with_task_router(router)
    .into_ordered();
    let worker = PlanGateWorkerPort::new(
        cli_worker,
        PinnedWorktreeSpawner::new(shared_spawner, clock),
        clock,
        gate_routes,
    );
    let params = PlanLoopParams {
        options,
        compiled: &compiled,
        steps: steps.as_slice(),
        effective_capacity: fresh_capacity,
        max_ticks: options.max_ticks,
        poll_ms: options.poll_ms,
        max_blocked_polls: options.max_blocked_polls,
    };

    let summary = match target {
        PlanExecutionTarget::FreshInMemory => {
            execute_fresh_in_memory(&params, worker, interrupt, wait, progress, warning_sink)
        }
        PlanExecutionTarget::FreshPersistent(state_dir) => execute_fresh_persistent(
            &state_dir,
            &persisted_bindings,
            &params,
            worker,
            temp_id,
            interrupt,
            wait,
            progress,
            warning_sink,
        ),
        PlanExecutionTarget::ResumedPersistent(state_dir) => execute_resumed_persistent(
            &state_dir,
            steps.as_slice(),
            &persisted_bindings,
            &params,
            worker,
            temp_id,
            interrupt,
            wait,
            progress,
            warning_sink,
        ),
    };

    summary.map(PlanExecutionOutput::Executed)
}

fn forward_drain_wait(drain_wait: &dyn DrainWaitPort) -> impl FnMut(DrainWaitKind, Duration) + '_ {
    move |kind, duration| drain_wait.wait(kind, duration)
}

fn forward_sleep_wait(sleep: &mut dyn FnMut(Duration)) -> impl FnMut(DrainWaitKind, Duration) + '_ {
    move |_kind, duration| sleep(duration)
}

/// Compile and execute (or dry-run) a `dag-chart` `plan.yaml` through
/// [`ConcurrentCliWorkerPort`] using injectable [`ProcessSpawner`],
/// [`ClockPort`], [`TempIdPort`], [`DrainWaitPort`], cooperative interrupt
/// flag, live NDJSON progress callback, and warning sink.
///
/// Every timeout, durable deadline, Codex schema temp file, durable log
/// creation, `plan_bindings.json` publish, artifact/provenance write,
/// warning emission, and blocked-poll or drain wait flows through the injected
/// ports with zero wall-clock or process-global temp counter dependencies.
///
/// # Errors
///
/// Returns [`AppError`] when loading, parsing, compiling, routing, persistence,
/// recovery, cooperative interruption, or `Coordinator` execution fails.
#[expect(
    clippy::too_many_arguments,
    reason = "public port-injected execution entrypoint pairs progress callback with explicit warning sink"
)]
pub fn execute_plan_with_ports_and_warnings<S, Clk, T, W, O>(
    options: &RunPlanOptions,
    spawner: S,
    clock: &Clk,
    temp_id: &T,
    drain_wait: &W,
    interrupt: &AtomicBool,
    mut progress: O,
    warning_sink: &mut dyn std::io::Write,
) -> Result<PlanExecutionOutput, AppError>
where
    S: ProcessSpawner,
    Clk: ClockPort + ?Sized,
    T: TempIdPort + ?Sized,
    W: DrainWaitPort + ?Sized,
    O: FnMut(&str),
{
    execute_plan_with_wait_dyn(
        options,
        spawner,
        &clock,
        &temp_id,
        interrupt,
        &mut forward_drain_wait(&drain_wait),
        &mut progress,
        warning_sink,
    )
}

/// Compile and execute (or dry-run) a `dag-chart` `plan.yaml` through
/// [`ConcurrentCliWorkerPort`] using injectable [`ProcessSpawner`],
/// [`ClockPort`], [`TempIdPort`], [`DrainWaitPort`], cooperative interrupt
/// flag, and live NDJSON progress callback.
///
/// Every timeout, durable deadline, Codex schema temp file, durable log
/// creation, `plan_bindings.json` publish, artifact/provenance write, and
/// blocked-poll or drain wait flows through the injected ports with zero
/// wall-clock or process-global temp counter dependencies.
///
/// # Errors
///
/// Returns [`AppError`] when loading, parsing, compiling, routing, persistence,
/// recovery, cooperative interruption, or `Coordinator` execution fails.
pub fn execute_plan_with_ports<S, Clk, T, W, O>(
    options: &RunPlanOptions,
    spawner: S,
    clock: &Clk,
    temp_id: &T,
    drain_wait: &W,
    interrupt: &AtomicBool,
    progress: O,
) -> Result<PlanExecutionOutput, AppError>
where
    S: ProcessSpawner,
    Clk: ClockPort + ?Sized,
    T: TempIdPort + ?Sized,
    W: DrainWaitPort + ?Sized,
    O: FnMut(&str),
{
    execute_plan_with_ports_and_warnings(
        options,
        spawner,
        clock,
        temp_id,
        drain_wait,
        interrupt,
        progress,
        &mut std::io::stderr(),
    )
}

/// Compile and execute (or dry-run) a `dag-chart` `plan.yaml` through
/// [`ConcurrentCliWorkerPort`] using an injectable [`ProcessSpawner`],
/// [`ClockPort`], [`TempIdPort`], cooperative interrupt flag, sleep
/// strategy, and live NDJSON progress callback.
///
/// # Errors
///
/// Returns [`AppError`] when loading, parsing, compiling, routing, persistence,
/// recovery, cooperative interruption, or `Coordinator` execution fails.
pub fn execute_plan_with_spawner_clock_temp_id_and_interrupt<S, Clk, T, P, O>(
    options: &RunPlanOptions,
    spawner: S,
    clock: Clk,
    temp_id: T,
    interrupt: &AtomicBool,
    mut sleep: P,
    mut progress: O,
) -> Result<PlanExecutionOutput, AppError>
where
    S: ProcessSpawner,
    Clk: ClockPort,
    T: TempIdPort,
    P: FnMut(Duration),
    O: FnMut(&str),
{
    execute_plan_with_wait_dyn(
        options,
        spawner,
        &clock,
        &temp_id,
        interrupt,
        &mut forward_sleep_wait(&mut sleep),
        &mut progress,
        &mut std::io::stderr(),
    )
}

/// Compile and execute (or dry-run) a `dag-chart` `plan.yaml` through
/// [`ConcurrentCliWorkerPort`] using an injectable [`ProcessSpawner`],
/// [`ClockPort`], [`TempIdPort`], sleep strategy, and live NDJSON progress
/// callback.
///
/// # Errors
///
/// Returns [`AppError`] when loading, parsing, compiling, routing, persistence,
/// recovery, or `Coordinator` execution fails.
pub fn execute_plan_with_spawner_clock_and_temp_id<S, Clk, T, P, O>(
    options: &RunPlanOptions,
    spawner: S,
    clock: Clk,
    temp_id: T,
    sleep: P,
    progress: O,
) -> Result<PlanExecutionOutput, AppError>
where
    S: ProcessSpawner,
    Clk: ClockPort,
    T: TempIdPort,
    P: FnMut(Duration),
    O: FnMut(&str),
{
    let interrupt = AtomicBool::new(false);
    execute_plan_with_spawner_clock_temp_id_and_interrupt(
        options, spawner, clock, temp_id, &interrupt, sleep, progress,
    )
}

#[cfg(test)]
#[path = "../tests/unit/plan_runner.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/plan_runner.rs"]
mod proptests;
