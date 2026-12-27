//! Plan compilation, capability routing, durable persistence, and concurrent
//! CLI execution for `symbiote run-plan`.

mod bindings;
mod execution;
mod gate_worker;
mod gates;
mod ndjson;
mod platform;
mod resume;
mod routing;
mod types;

use core::sync::atomic::AtomicBool;
use core::time::Duration;
use std::fs;
use std::path::Path;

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
    StateDirPath,
};
use crate::provenance::DurableProvenanceIndex;
use crate::session::{AppError, build_cli_provider_config, checked_event_count, store_err_to_app};
use crate::status::{
    ContextLogTailHealth, EventLogTailHealth, OpenReadOnlyRegularError, open_readonly_regular_file,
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
    EmptyStateAction, require_non_empty_event_snapshot, restore_rejected_ids,
};

#[cfg(test)]
use self::bindings::build_persisted_plan_bindings;
#[cfg(test)]
use self::bindings::{
    MAX_PLAN_BINDINGS_BYTES, PersistedRunConfig, PlanBindingsSaveOps, SessionRunConfig,
    decode_plan_bindings_bytes, remove_plan_file_ignoring_not_found_with, save_plan_bindings,
    save_plan_bindings_bytes_with_ops, save_plan_bindings_with_dir_sync, write_and_sync_plan_file,
};
use self::bindings::{
    PersistedPlanBindings, PublishedPlanBindings, SerializedPlanBindings,
    build_persisted_plan_bindings_with_gates, remove_plan_path,
    save_plan_bindings_bytes_with_anchor_temp_id_and_dir_sync,
};
#[cfg(all(test, unix))]
use self::bindings::{
    remove_owned_plan_file_for_check, remove_temp_plan_after_link_with_checks,
    rollback_owned_plan_file_with_sync, save_plan_bindings_bytes_with_anchor_and_ops,
    verify_published_plan_target_with_recovery, verify_temp_plan_file_with_recovery,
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
use self::platform::PlanDirAnchor;
#[cfg(all(test, unix))]
use self::platform::{
    PlanFileIdentity, PlanPathIdentityCheck, cleanup_uninspected_temp_plan_file_for_meta,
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
use self::routing::{PinnedWorktreeSpawner, build_plan_router_with_gates};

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

fn validate_fresh_dir_empty(state_dir: &StateDirPath, dir: &Path) -> Result<(), AppError> {
    if !dir.is_dir() {
        return Err(AppError::InvalidConfig {
            field: "state_dir",
            detail: format!("state directory `{}` is not a directory", state_dir.as_str()),
        });
    }
    let first_entry = fs::read_dir(dir)
        .and_then(|mut entries| entries.next().transpose())
        .map_err(|err| AppError::Io {
            operation: "read state directory",
            detail: format!("`{}`: {err}", dir.display()),
        })?;
    if first_entry.is_none() {
        return Ok(());
    }
    SessionPersistence::open_readonly(dir)
        .map_err(store_err_to_app)
        .and_then(|readonly| {
            if readonly.event_log_path().exists() {
                let snapshot =
                    readonly.load_readonly_event_log_snapshot().map_err(RuntimeError::Store)?;
                if !snapshot.is_empty() {
                    return Err(AppError::InvalidConfig {
                        field: "state_dir",
                        detail: format!(
                            "state directory `{}` already contains an event log; pass --resume to recover",
                            state_dir.as_str()
                        ),
                    });
                }
            }
            Err(AppError::InvalidConfig {
                field: "state_dir",
                detail: format!(
                    "state directory `{}` is not empty; use a new or empty directory or pass --resume to recover",
                    state_dir.as_str()
                ),
            })
        })
}

fn validate_fresh_state_readonly(state_dir: &StateDirPath) -> Result<(), AppError> {
    let dir = Path::new(state_dir.as_str());
    reject_parent_traversal_through_missing_dir(state_dir, dir)?;
    if !dir.exists() {
        return Ok(());
    }
    validate_fresh_dir_empty(state_dir, dir)
}

fn validate_fresh_state_under_guard(
    state_dir: &StateDirPath,
    canonical_dir: &Path,
    snapshot: &symbiote_runtime::EventLogSnapshot,
    contexts: &ContextStore<String>,
    initial_context: &Context<String>,
) -> Result<(), AppError> {
    if !snapshot.is_empty() {
        return Err(AppError::InvalidConfig {
            field: "state_dir",
            detail: format!(
                "state directory `{}` already contains an event log; pass --resume to recover",
                state_dir.as_str()
            ),
        });
    }
    validate_fresh_dir_empty(state_dir, canonical_dir)?;
    validate_initial_context_for_store(contexts, initial_context)?;
    Ok(())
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
    let Ok(entries) = fs::read_dir(persistence.dir()).and_then(|iter| {
        iter.map(|entry| entry.map(|item| item.file_name())).collect::<std::io::Result<Vec<_>>>()
    }) else {
        return false;
    };
    let mut saw_context_log = false;
    for name in entries {
        if name == symbiote_runtime::CONTEXT_LOG_FILE_NAME {
            saw_context_log = true;
        } else {
            return false;
        }
    }
    if !saw_context_log {
        return true;
    }
    open_readonly_regular_file(&persistence.context_log_path())
        .and_then(|file| file.metadata().map_err(OpenReadOnlyRegularError::Io))
        .is_ok_and(|meta| meta.len() == 0)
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
) -> Result<ValidatedResumeState, AppError> {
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
                EmptyStateAction::Resume,
                state_dir,
                validated.snapshot(),
            )?;
            drop(verify_resumed_plan(
                dir,
                validated.state().view(),
                compiled,
                steps,
                expected_bindings,
                requested_capacity,
            )?);
            validated.require_verified_contexts()?;
            crate::status::require_intact_job_artifacts(dir, validated.state().view())?;
            Ok(validated)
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
                    )?;
                    after_guard(canonical_dir).map_err(LockedOpenError)
                },
                |canonical_dir, verify_logs| {
                    before_commit(canonical_dir)?;
                    verify_logs().map_err(LockedOpenError::from)?;
                    let published = save_plan_bindings_bytes_with_anchor_temp_id_and_dir_sync(
                        canonical_dir,
                        &dir_anchor,
                        encoded_bindings,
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
) -> Result<PlanRunSummary, AppError> {
    let validated = validate_resume_state_readonly(
        state_dir,
        params.compiled,
        steps,
        expected_bindings,
        params.options.capacity,
    )?;
    drop(validated);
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
                        )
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
    let compile_mode = options
        .gate_config
        .as_ref()
        .map_or(CompileMode::Direct, |cfg| CompileMode::GateLoop(cfg.max_tries));
    let compiled =
        load_and_compile_plan_with_mode(&options.plan_path, options.filter, compile_mode)?;

    let (mut router, gate_routes, steps, base_dir, gate_policy) = build_plan_router_with_gates(
        &options.plan_path,
        &compiled,
        options.execution_mode,
        options.gate_config.as_ref(),
    )?;
    if options.resume == ResumeMode::Fresh {
        validate_concurrent_write_workdirs(steps.as_slice(), options.worker_mode, fresh_capacity)?;
    }

    if options.execution_mode == ExecutionMode::DryRun {
        return build_plan_dry_run_summary(options, fresh_capacity, &compiled, steps).map(Err);
    }

    let persisted_bindings = build_persisted_plan_bindings_with_gates(
        &compiled,
        &steps,
        options,
        fresh_capacity,
        &base_dir,
        gate_policy.map(|policy| policy.persisted().clone()),
    );
    let mut provider_config = build_cli_provider_config(
        options.provider.to_cli_provider_kind(),
        options.model.clone(),
        options.worker_mode,
        &options.env_passthrough,
    );
    provider_config.working_dir = Some(base_dir);
    provider_config = provider_config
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

fn execute_plan_with_wait_dyn<S: ProcessSpawner>(
    options: &RunPlanOptions,
    spawner: S,
    clock: &dyn ClockPort,
    temp_id: &dyn TempIdPort,
    interrupt: &AtomicBool,
    wait: &mut dyn FnMut(DrainWaitKind, Duration),
    progress: &mut dyn FnMut(&str),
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
            execute_fresh_in_memory(&params, worker, interrupt, wait, progress)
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
    mut progress: O,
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
