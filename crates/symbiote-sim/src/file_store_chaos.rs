//! Durable on-disk `SessionPersistence` (`FileEventLogStore`, `FileContextLog`,
//! and `contexts.json` snapshot) chaos scenario: mid-flight drop/reopen cycles,
//! exact parity against `InMemoryEventLogStore`, `replay_with_contexts`
//! confluence, and fail-closed corruption probing.

use std::fs::{self, OpenOptions};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use symbiote_atlas::InMemoryPatternCatalog;
use symbiote_context::{Context, ContextId, ContextStore};
use symbiote_kernel::{CapabilityId, ExecutionState, Fact, SessionId};
use symbiote_petri::GuardTag;
use symbiote_runtime::{
    ArtifactDigest, ArtifactLookup, ArtifactStatus, ArtifactStore as _, ArtifactStoreError,
    ContextStoreSink, Coordinator, DeterministicEnv, EventLogSnapshot, EventLogStore,
    FileArtifactStore, FileContextLog, FileEventLogStore, InMemoryArtifactStore,
    InMemoryEventLogStore, LogTailHealth, ProducerDescriptor, RuntimeError, SessionPersistence,
    TickKind, TickOutcome, load_context_store,
};
use symbiote_scheduler::{Capacity, CausalFifoRanker, SchedulerPolicy};

use crate::fault::{FaultProfile, Percent};
use crate::oracle::{
    OracleError, check_last_submission_ranked_prefix, check_no_stranded_jobs,
    check_worker_ownership_on_completion, verify_producer_provenance,
    verify_replay_confluence_with_contexts,
};
use crate::rng::{SimRng, SimSeed};
use crate::scenario::{DemoScenario, EXPECTED_DEMO_CONTEXT, SimError};
use crate::store::{
    all_true, ensure_oracle, ensure_snapshot_parity, finish_oracle, load_snapshot_for_sim,
    notify_retried_worker, record_check, store_err_to_sim,
    verify_coord_step_with_contexts_and_parity,
};
use crate::worker::SimWorker;

static TEMP_DIR_SEQ: AtomicU64 = AtomicU64::new(0);

const MAX_FS_TICKS: usize = 1024;
const MAX_FS_REOPENS: usize = 6;
const MAX_TEMP_DIR_ATTEMPTS: usize = 64;

struct TempSessionDir {
    path: PathBuf,
}

impl TempSessionDir {
    fn create_in(
        base: &Path,
        label: &str,
        seed: u64,
        counter: &AtomicU64,
        max_attempts: usize,
    ) -> Result<Self, SimError> {
        let pid = std::process::id();
        for _ in 0..max_attempts {
            let seq = counter.fetch_add(1, Ordering::Relaxed);
            let path = base.join(format!("symbiote-sim-{label}-{pid}-{seed}-{seq}"));
            match fs::create_dir(&path) {
                Ok(()) => return Ok(Self { path }),
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
                Err(err) => {
                    return Err(SimError::Runtime(RuntimeError::Store(
                        symbiote_runtime::StoreError::Io {
                            op: symbiote_runtime::StoreIoOp::CreateDirectory,
                            kind: symbiote_runtime::StoreIoErrorKind::from_io_error_kind(
                                err.kind(),
                            ),
                        },
                    )));
                }
            }
        }
        Err(SimError::Runtime(RuntimeError::Store(symbiote_runtime::StoreError::Io {
            op: symbiote_runtime::StoreIoOp::CreateDirectory,
            kind: symbiote_runtime::StoreIoErrorKind::AlreadyExists,
        })))
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempSessionDir {
    fn drop(&mut self) {
        drop(fs::remove_dir_all(&self.path));
    }
}

/// Verification summary returned by [`run_file_store_chaos`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileStoreChaosReport {
    /// Seed controlling fault injection, reopen timing, and confluence checks.
    pub seed: SimSeed,
    /// Total `Coordinator::tick` calls executed against durable on-disk stores.
    pub ticks: usize,
    /// Number of mid-flight crash/reopen cycles recovered from disk via `SessionPersistence`.
    pub disk_reopens: usize,
    /// Dynamic `SpliceAdmitted` facts committed to `event_log.jsonl`.
    pub splices_admitted: usize,
    /// Protocol-hostile or stale reports persisted as rejected lines in `event_log.jsonl`.
    pub reports_refused: usize,
    /// Whether the disk-backed run matched an `InMemoryEventLogStore` twin identically.
    pub in_memory_parity_verified: bool,
    /// Whether `SessionPersistence::save_contexts` / `load_contexts` round-tripped identically.
    pub contexts_snapshot_round_trip_verified: bool,
    /// Count of distinct on-disk corruption, lock-contention, and bijection probes rejected fail-closed.
    pub corruption_probes_rejected: usize,
    /// Randomized causal linearizations verified via `verify_replay_confluence_with_contexts`.
    pub confluence_trials_passed: usize,
    /// Final `Context` items carried by the root `exit` `Token`.
    pub final_context_items: Vec<String>,
}

type DiskCoordinator = Coordinator<
    String,
    FileEventLogStore,
    InMemoryPatternCatalog<CapabilityId, GuardTag>,
    SimWorker,
    DeterministicEnv,
    CausalFifoRanker,
    FileContextLog,
    FileArtifactStore,
>;

fn recover_from_disk(
    persistence: &SessionPersistence,
    worker: SimWorker,
    capacity: Capacity,
) -> Result<DiskCoordinator, SimError> {
    let event_store = persistence.open_event_log().map_err(store_err_to_sim)?;
    let (context_log, contexts) =
        persistence.open_context_log::<String>().map_err(store_err_to_sim)?;
    let artifacts = persistence.open_artifact_store().map_err(store_err_to_sim)?;
    let coord = Coordinator::recover_with_context_sink(
        event_store,
        DemoScenario::build_catalog(),
        worker,
        DeterministicEnv::new(),
        SchedulerPolicy::new(capacity, CausalFifoRanker),
        contexts,
        context_log,
    )
    .map_err(SimError::Runtime)?
    .with_artifact_store(artifacts);
    verify_coord_step_with_contexts_and_parity(&coord, capacity)
        .map_err(SimError::Oracle)
        .map(|()| coord)
}

struct DiskRunResult {
    ticks: usize,
    disk_reopens: usize,
    splices_admitted: usize,
    reports_refused: usize,
    snapshot: EventLogSnapshot,
    contexts: ContextStore<String>,
    final_context_items: Vec<String>,
}

fn verify_readonly_live_observability(
    persistence: &SessionPersistence,
    expected_accepted_len: usize,
) -> Result<(), SimError> {
    let ro = SessionPersistence::open_readonly(persistence.dir()).map_err(store_err_to_sim)?;
    let ro_snap = ro.load_readonly_event_log_snapshot().map_err(store_err_to_sim)?;
    let ro_ctx = ro.load_readonly_contexts::<String>().map_err(store_err_to_sim)?;
    ensure_snapshot_parity(
        ro_snap.accepted.len() == expected_accepted_len,
        "readonly_live_observability",
    )?;
    let replayed = ExecutionState::replay_with_contexts(&ro_snap.accepted, &ro_ctx).ok().ok_or(
        SimError::Oracle(OracleError::StoreSnapshotMismatch {
            detail: "readonly_live_observability",
        }),
    )?;
    let ro_artifacts = ro.open_readonly_artifact_store();
    let _resolved =
        verify_producer_provenance(&replayed.view(), &ro_artifacts).map_err(SimError::Oracle)?;
    Ok(())
}

fn finalize_disk_run_result(
    coord: DiskCoordinator,
    exit_tokens: &[symbiote_kernel::KernelToken],
    ticks: usize,
    disk_reopens: usize,
    reports_refused: usize,
) -> Result<DiskRunResult, SimError> {
    check_no_stranded_jobs(coord.view()).map_err(SimError::Oracle)?;
    check_worker_ownership_on_completion(coord.worker(), coord.view()).map_err(SimError::Oracle)?;
    let resolved_provenance =
        verify_producer_provenance(&coord.view(), coord.artifacts()).map_err(SimError::Oracle)?;
    ensure_oracle(resolved_provenance > 0, "disk_producer_provenance_empty")?;
    let snapshot = load_snapshot_for_sim(coord.store())?;
    let splices_admitted = snapshot
        .accepted
        .iter()
        .filter(|ev| matches!(ev.payload(), Fact::SpliceAdmitted { .. }))
        .count();
    let final_context_items = exit_tokens
        .first()
        .and_then(|tok| coord.contexts().get(*tok.data()))
        .map_or_default(|c| c.items().to_vec());
    let final_contexts = coord.contexts().clone();
    drop(coord);
    Ok(DiskRunResult {
        ticks,
        disk_reopens,
        splices_admitted,
        reports_refused,
        snapshot,
        contexts: final_contexts,
        final_context_items,
    })
}

fn run_disk_backed_demo(
    persistence: &SessionPersistence,
    seed: u64,
    profile: FaultProfile,
    max_ticks: usize,
) -> Result<DiskRunResult, SimError> {
    let workflow =
        DemoScenario::build_workflow().ok_or(SimError::SessionDidNotComplete(TickKind::Idle))?;
    let capacity = Capacity::const_new::<4>();
    let event_store = persistence.open_event_log().map_err(store_err_to_sim)?;
    let (context_log, contexts) =
        persistence.open_context_log::<String>().map_err(store_err_to_sim)?;
    let artifacts = persistence.open_artifact_store().map_err(store_err_to_sim)?;
    let worker = DemoScenario::build_worker(SimSeed(seed), profile)
        .with_variable_latency(true)
        .with_hostile_report_pct(Percent::const_new::<25>());

    let mut coord = Coordinator::with_context_sink_and_artifact_store(
        event_store,
        DemoScenario::build_catalog(),
        worker,
        DeterministicEnv::new(),
        SchedulerPolicy::new(capacity, CausalFifoRanker),
        contexts,
        context_log,
        artifacts,
    );
    let init = sim_context!("goal");
    drop(
        coord
            .start_session(SessionId::const_new::<1>(), workflow, init, GuardTag::const_new::<1>())
            .map_err(SimError::Runtime)?,
    );
    verify_coord_step_with_contexts_and_parity(&coord, capacity).map_err(SimError::Oracle)?;

    let mut rng = SimRng::from_u64(seed ^ 0x517c_c1b7_2722_0a95);
    let mut ticks = 0usize;
    let mut disk_reopens = 0usize;
    let mut reports_refused = 0usize;

    while ticks < max_ticks {
        let outcome = coord.tick().map_err(SimError::Runtime)?;
        ticks += 1;
        verify_coord_step_with_contexts_and_parity(&coord, capacity).map_err(SimError::Oracle)?;

        if ticks % 16 == 1 {
            verify_readonly_live_observability(
                persistence,
                coord.view().event_log().accepted().len(),
            )?;
        }

        match outcome {
            TickOutcome::Completed(exit_tokens) => {
                return finalize_disk_run_result(
                    coord,
                    &exit_tokens,
                    ticks,
                    disk_reopens,
                    reports_refused,
                );
            }
            TickOutcome::Progressed(accepted) => {
                if matches!(accepted.payload(), Fact::JobSubmitted { .. }) {
                    check_last_submission_ranked_prefix(&coord.view(), coord.policy())
                        .map_err(SimError::Oracle)?;
                }
                handle_disk_progressed(&mut coord, &accepted, profile, capacity, &mut rng)?;
            }
            TickOutcome::ReportRefused { .. } | TickOutcome::ReportDropped { .. } => {
                reports_refused += 1;
            }
            TickOutcome::Blocked { .. } => {
                let _ = coord.worker_mut().step_delivery();
            }
            TickOutcome::Stuck(_) | TickOutcome::Idle => {
                return Err(SimError::SessionDidNotComplete(outcome.kind()));
            }
        }

        if disk_reopens < MAX_FS_REOPENS && rng.chance_percent(profile.crash_recover_pct.as_u8()) {
            let worker_state = coord.worker().clone();
            // Drop releases OS locks on event_log.jsonl and contexts.jsonl before reopen.
            drop(coord);
            coord = recover_from_disk(persistence, worker_state, capacity)?;
            disk_reopens += 1;
        }
    }

    Err(SimError::TickBudgetExceeded { limit: max_ticks })
}

fn handle_disk_progressed(
    coord: &mut DiskCoordinator,
    accepted: &symbiote_event_log::Accepted<Fact>,
    profile: FaultProfile,
    capacity: Capacity,
    rng: &mut SimRng,
) -> Result<(), SimError> {
    match accepted.payload().clone() {
        Fact::JobRunning { job, .. } if rng.chance_percent(profile.cancel_race_pct.as_u8()) => {
            drop(coord.request_cancel(job).map_err(SimError::Runtime)?);
            verify_coord_step_with_contexts_and_parity(coord, capacity)
                .map_err(SimError::Oracle)?;
        }
        Fact::RetryEvidenceRecorded { job, .. } => {
            let retried = coord.retry_job(job, accepted.id()).map_err(SimError::Runtime)?;
            notify_retried_worker(coord.worker_mut(), retried.payload());
            verify_coord_step_with_contexts_and_parity(coord, capacity)
                .map_err(SimError::Oracle)?;
        }
        Fact::SessionStarted { .. }
        | Fact::JobCreated { .. }
        | Fact::CompositeEntered { .. }
        | Fact::CompositeEntryRejected { .. }
        | Fact::CompositeExited { .. }
        | Fact::JobSubmitted { .. }
        | Fact::JobRunning { .. }
        | Fact::JobInDoubt { .. }
        | Fact::JobRetried { .. }
        | Fact::CancelRequested { .. }
        | Fact::CancelAcknowledged { .. }
        | Fact::JobSucceeded { .. }
        | Fact::JobFailed { .. }
        | Fact::JobCancelled { .. }
        | Fact::LateNotificationRecorded { .. }
        | Fact::SpliceAdmitted { .. }
        | Fact::SpliceRejected { .. }
        | Fact::AdmissionsPaused { .. }
        | Fact::AdmissionsResumed { .. }
        | Fact::SteeringGuidanceQueued { .. } => {}
    }
    Ok(())
}

fn run_in_memory_twin(
    seed: u64,
    profile: FaultProfile,
) -> Result<(EventLogSnapshot, ContextStore<String>), SimError> {
    let workflow =
        DemoScenario::build_workflow().ok_or(SimError::SessionDidNotComplete(TickKind::Idle))?;
    let capacity = Capacity::const_new::<4>();
    let worker = DemoScenario::build_worker(SimSeed(seed), profile)
        .with_variable_latency(true)
        .with_hostile_report_pct(Percent::const_new::<25>());
    let mut coord = Coordinator::new(
        InMemoryEventLogStore::new(),
        DemoScenario::build_catalog(),
        worker,
        DeterministicEnv::new(),
        SchedulerPolicy::new(capacity, CausalFifoRanker),
        ContextStore::new(),
    );
    let init = sim_context!("goal");
    drop(
        coord
            .start_session(SessionId::const_new::<1>(), workflow, init, GuardTag::const_new::<1>())
            .map_err(SimError::Runtime)?,
    );
    let mut rng = SimRng::from_u64(seed ^ 0x517c_c1b7_2722_0a95);
    let mut reopens = 0usize;
    for _ in 0..MAX_FS_TICKS {
        match coord.tick().map_err(SimError::Runtime)? {
            TickOutcome::Completed(_) => {
                let snap = load_snapshot_for_sim(coord.store())?;
                return Ok((snap, coord.contexts().clone()));
            }
            TickOutcome::Progressed(accepted) => match accepted.payload().clone() {
                Fact::JobRunning { job, .. }
                    if rng.chance_percent(profile.cancel_race_pct.as_u8()) =>
                {
                    drop(coord.request_cancel(job).map_err(SimError::Runtime)?);
                }
                Fact::RetryEvidenceRecorded { job, .. } => {
                    let retried = coord.retry_job(job, accepted.id()).map_err(SimError::Runtime)?;
                    notify_retried_worker(coord.worker_mut(), retried.payload());
                }
                Fact::SessionStarted { .. }
                | Fact::JobCreated { .. }
                | Fact::CompositeEntered { .. }
                | Fact::CompositeEntryRejected { .. }
                | Fact::CompositeExited { .. }
                | Fact::JobSubmitted { .. }
                | Fact::JobRunning { .. }
                | Fact::JobInDoubt { .. }
                | Fact::JobRetried { .. }
                | Fact::CancelRequested { .. }
                | Fact::CancelAcknowledged { .. }
                | Fact::JobSucceeded { .. }
                | Fact::JobFailed { .. }
                | Fact::JobCancelled { .. }
                | Fact::LateNotificationRecorded { .. }
                | Fact::SpliceAdmitted { .. }
                | Fact::SpliceRejected { .. }
                | Fact::AdmissionsPaused { .. }
                | Fact::AdmissionsResumed { .. }
                | Fact::SteeringGuidanceQueued { .. } => {}
            },
            TickOutcome::ReportRefused { .. } | TickOutcome::ReportDropped { .. } => {}
            TickOutcome::Blocked { .. } => {
                let _ = coord.worker_mut().step_delivery();
            }
            other @ (TickOutcome::Stuck(_) | TickOutcome::Idle) => {
                return Err(SimError::SessionDidNotComplete(other.kind()));
            }
        }
        if reopens < MAX_FS_REOPENS && rng.chance_percent(profile.crash_recover_pct.as_u8()) {
            let store = coord.store().clone();
            let worker_state = coord.worker().clone();
            let contexts = coord.contexts().clone();
            let artifacts = coord.artifacts().clone();
            drop(coord);
            coord = Coordinator::recover(
                store,
                DemoScenario::build_catalog(),
                worker_state,
                DeterministicEnv::new(),
                SchedulerPolicy::new(capacity, CausalFifoRanker),
                contexts,
            )
            .map_err(SimError::Runtime)?
            .with_artifact_store(artifacts);
            reopens += 1;
        }
    }
    Err(SimError::TickBudgetExceeded { limit: MAX_FS_TICKS })
}

fn append_raw_bytes(path: &Path, bytes: &[u8]) -> bool {
    OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .and_then(|mut f| f.write_all(bytes))
        .is_ok()
}

fn stage_copied_file(dir: &Path, src: &Path, file_name: &str) -> Option<PathBuf> {
    fs::create_dir_all(dir).ok().map(|()| {
        let target = dir.join(file_name);
        drop(fs::copy(src, &target));
        target
    })
}

fn is_corrupt_log(
    err: Option<symbiote_runtime::StoreError>,
    expected_artifact: symbiote_runtime::PersistedArtifactKind,
    expected_reason: symbiote_runtime::CorruptLogReason,
) -> bool {
    let actual = match err {
        Some(symbiote_runtime::StoreError::CorruptLog { artifact, reason, .. }) => {
            Some((artifact, reason))
        }
        _ => None,
    };
    actual == Some((expected_artifact, expected_reason))
}

fn probe_event_log_corruptions(base_dir: &Path, good_event_log: &Path) -> usize {
    use symbiote_runtime::{CorruptLogReason, PersistedArtifactKind};

    // Valid wire control must open cleanly before any single-field mutation is tested.
    let valid_rejected =
        "{\"kind\":\"rejected\",\"id\":{\"producer\":2,\"seq\":99999},\"reason\":\"x\"}\n";
    let control_dir = base_dir.join("ev-control");
    let control_ok =
        stage_copied_file(&control_dir, good_event_log, symbiote_runtime::EVENT_LOG_FILE_NAME)
            .is_some_and(|target| {
                all_true(&[
                    append_raw_bytes(&target, valid_rejected.as_bytes()),
                    FileEventLogStore::open(&control_dir).is_ok(),
                ])
            });

    let event_corruptions: [(&str, String, CorruptLogReason); 4] = [
        (
            "ev-truncated-line",
            "{\"kind\":\"rejected\",\"id\":{\"producer\":2,\"seq\":99999}\n".to_owned(),
            CorruptLogReason::MalformedJson,
        ),
        (
            "ev-unknown",
            valid_rejected.replace("\"reason\":\"x\"", "\"reason\":\"x\",\"extra\":1"),
            CorruptLogReason::MalformedJson,
        ),
        (
            "ev-dup",
            format!(
                "{valid_rejected}{}",
                valid_rejected.replace("\"reason\":\"x\"", "\"reason\":\"b\"")
            ),
            CorruptLogReason::DuplicateRejectedEventId,
        ),
        ("ev-bad-json", "not-json-at-all\n".to_owned(), CorruptLogReason::MalformedJson),
    ];
    let count = event_corruptions
        .iter()
        .filter(|(name, suffix, expected_reason)| {
            let dir = base_dir.join(name);
            stage_copied_file(&dir, good_event_log, symbiote_runtime::EVENT_LOG_FILE_NAME)
                .is_some_and(|target| {
                    all_true(&[
                        append_raw_bytes(&target, suffix.as_bytes()),
                        is_corrupt_log(
                            FileEventLogStore::open(&dir).err(),
                            PersistedArtifactKind::EventLog,
                            *expected_reason,
                        ),
                    ])
                })
        })
        .count();
    usize::from(control_ok) * count
}

fn probe_context_and_snapshot_corruptions(base_dir: &Path, good_ctx_log: &Path) -> usize {
    use symbiote_runtime::{CorruptLogReason, PersistedArtifactKind};

    // Valid context log wire control must open cleanly before single-field mutations.
    let valid_entry = "{\"kind\":\"entry\",\"id\":9050,\"context\":[\"ctrl\"]}\n";
    let valid_wm = "{\"kind\":\"watermark\",\"next_id\":9051}\n";
    let ctrl_dir = base_dir.join("ctx-control");
    let ctx_ctrl_ok =
        stage_copied_file(&ctrl_dir, good_ctx_log, symbiote_runtime::CONTEXT_LOG_FILE_NAME)
            .is_some_and(|target| {
                all_true(&[
                    append_raw_bytes(&target, format!("{valid_entry}{valid_wm}").as_bytes()),
                    FileContextLog::<String>::open(&ctrl_dir).is_ok(),
                ])
            });

    let oversized_items = vec!["\"x\""; 257].join(",");
    let ctx_corruptions: [(&str, String, CorruptLogReason); 5] = [
        (
            "ctx-truncated-line",
            "{\"kind\":\"entry\",\"id\":9000\n".to_owned(),
            CorruptLogReason::MalformedJson,
        ),
        (
            "ctx-unknown",
            valid_wm.replace("9051}", "9051,\"bogus\":true}"),
            CorruptLogReason::MalformedJson,
        ),
        ("ctx-dup-id", valid_entry.replace("9050", "1"), CorruptLogReason::InvalidContextStore),
        (
            "ctx-dup-val",
            format!("{valid_entry}{}", valid_entry.replace("9050", "9051")),
            CorruptLogReason::InvalidContextStore,
        ),
        (
            "ctx-oversized",
            format!("{{\"kind\":\"entry\",\"id\":9200,\"context\":[{oversized_items}]}}\n"),
            CorruptLogReason::MalformedJson,
        ),
    ];
    let ctx_rejected = ctx_corruptions
        .iter()
        .filter(|(name, suffix, expected_reason)| {
            let dir = base_dir.join(name);
            stage_copied_file(&dir, good_ctx_log, symbiote_runtime::CONTEXT_LOG_FILE_NAME)
                .is_some_and(|target| {
                    all_true(&[
                        append_raw_bytes(&target, suffix.as_bytes()),
                        is_corrupt_log(
                            FileContextLog::<String>::open(&dir).err(),
                            PersistedArtifactKind::ContextLog,
                            *expected_reason,
                        ),
                    ])
                })
        })
        .count();

    // Valid contexts.json wire control must load cleanly before single-field mutations.
    let valid_snap = "{\"next_id\":3,\"entries\":[{\"id\":1,\"context\":[\"a\"]},{\"id\":2,\"context\":[\"b\"]}]}";
    let ctrl_snap = base_dir.join("snap-control.json");
    let snap_ctrl_ok = all_true(&[
        fs::write(&ctrl_snap, valid_snap.as_bytes()).is_ok(),
        load_context_store::<String>(&ctrl_snap).is_ok(),
    ]);

    let snap_corruptions: [(&str, String, CorruptLogReason); 3] = [
        (
            "snap-unknown.json",
            valid_snap.replace("\"next_id\":3,", "\"next_id\":3,\"unexpected\":true,"),
            CorruptLogReason::MalformedJson,
        ),
        (
            "snap-dup-val.json",
            valid_snap.replace("[\"b\"]", "[\"a\"]"),
            CorruptLogReason::InvalidContextStore,
        ),
        (
            "snap-bad-next.json",
            valid_snap.replace("\"next_id\":3", "\"next_id\":1"),
            CorruptLogReason::InvalidContextStore,
        ),
    ];
    let snap_rejected = snap_corruptions
        .iter()
        .filter(|(file_name, body, expected_reason)| {
            let path = base_dir.join(file_name);
            all_true(&[
                fs::write(&path, body.as_bytes()).is_ok(),
                is_corrupt_log(
                    load_context_store::<String>(&path).err(),
                    PersistedArtifactKind::ContextSnapshot,
                    *expected_reason,
                ),
            ])
        })
        .count();

    usize::from(ctx_ctrl_ok) * ctx_rejected + usize::from(snap_ctrl_ok) * snap_rejected
}

fn probe_disk_corruptions(base_dir: &Path, good_event_log: &Path, good_ctx_log: &Path) -> usize {
    use symbiote_runtime::StoreError;

    // 1. Exclusive OS lock contention on both FileEventLogStore and FileContextLog.
    let ev_lock = FileEventLogStore::open(base_dir).map_or(0, |held_ev| {
        let blocked = matches!(FileEventLogStore::open(base_dir), Err(StoreError::LockHeld));
        drop(held_ev);
        usize::from(blocked)
    });
    let ctx_lock = FileContextLog::<String>::open(base_dir).map_or(0, |(mut held_ctx, _)| {
        let blocked = matches!(FileContextLog::<String>::open(base_dir), Err(StoreError::LockHeld));
        // Valid watermark persistence round-trip on live FileContextLog.
        let wm_ok = held_ctx.persist_watermark(Some(ContextId::const_new::<9999>())).is_ok();
        drop(held_ctx);
        usize::from(blocked) + usize::from(wm_ok)
    });

    ev_lock
        + ctx_lock
        + probe_event_log_corruptions(base_dir, good_event_log)
        + probe_context_and_snapshot_corruptions(base_dir, good_ctx_log)
        + probe_event_log_tamper_and_duplicates(base_dir, good_event_log)
        + probe_readonly_and_context_bijection(base_dir, good_event_log, good_ctx_log)
}

fn probe_readonly_and_context_bijection(
    base_dir: &Path,
    good_event_log: &Path,
    good_ctx_log: &Path,
) -> usize {
    // 8. Lock-free read-only reports torn trailing lines and writable open safely auto-truncates them.
    let ev_torn_dir = base_dir.join("ev-torn");
    let ev_torn =
        stage_copied_file(&ev_torn_dir, good_event_log, symbiote_runtime::EVENT_LOG_FILE_NAME)
            .is_some_and(|target| {
                let clean_len = fs::metadata(&target).map_or(0, |m| m.len());
                all_true(&[
                    append_raw_bytes(
                        &target,
                        b"{\"kind\":\"rejected\",\"id\":{\"producer\":2,\"seq\":99999}",
                    ),
                    FileEventLogStore::load_snapshot_readonly_with_health(&ev_torn_dir)
                        .is_ok_and(|(_, health)| health.is_torn()),
                    FileEventLogStore::open(&ev_torn_dir).is_ok(),
                    fs::metadata(&target).map(|m| m.len()).ok() == Some(clean_len),
                ])
            });

    let ctx_torn_dir = base_dir.join("ctx-torn");
    let ctx_torn =
        stage_copied_file(&ctx_torn_dir, good_ctx_log, symbiote_runtime::CONTEXT_LOG_FILE_NAME)
            .is_some_and(|target| {
                let clean_len = fs::metadata(&target).map_or(0, |m| m.len());
                all_true(&[
                    append_raw_bytes(&target, b"{\"kind\":\"entry\",\"id\":9000"),
                    FileContextLog::<String>::load_readonly_with_health(&ctx_torn_dir)
                        .is_ok_and(|(_, health)| health.is_torn()),
                    FileContextLog::<String>::open(&ctx_torn_dir).is_ok(),
                    fs::metadata(&target).map(|m| m.len()).ok() == Some(clean_len),
                ])
            });

    let missing_ro =
        SessionPersistence::open_readonly(base_dir.join("missing-dir-does-not-exist")).is_err();

    // 9. Stale watermark clamps upward safely on reopen without failing.
    let wm_dir = base_dir.join("ctx-wm-clamp");
    let wm_clamp =
        stage_copied_file(&wm_dir, good_ctx_log, symbiote_runtime::CONTEXT_LOG_FILE_NAME)
            .is_some_and(|target| {
                let suffix = b"{\"kind\":\"entry\",\"id\":9200,\"context\":[\"wm-x\"]}\n{\"kind\":\"watermark\",\"next_id\":1}\n";
                all_true(&[
                    append_raw_bytes(&target, suffix),
                    FileContextLog::<String>::open(&wm_dir).is_ok_and(|(log, store)| {
                        all_true(&[
                            store.next_id() == Some(ContextId::const_new::<9201>()),
                            log.dir() == wm_dir,
                            log.path() == target,
                            !log.is_empty(),
                            !log.is_poisoned(),
                            log.len() == store.len(),
                        ])
                    }),
                ])
            });

    // 10. Live FileContextLog write-side bijection rejects duplicate IDs and duplicate values.
    let bio_dir = base_dir.join("ctx-write-bijection");
    let bio_count =
        stage_copied_file(&bio_dir, good_ctx_log, symbiote_runtime::CONTEXT_LOG_FILE_NAME)
            .and_then(|_| FileContextLog::<String>::open(&bio_dir).ok())
            .and_then(|(log, store)| {
                store
                    .entries()
                    .first()
                    .cloned()
                    .zip(Context::try_new(vec!["fresh-unique-val".to_owned()]).ok())
                    .map(|(existing, fresh_ctx)| (log, existing, fresh_ctx))
            })
            .map_or(0, |(mut log, (existing_id, existing_ctx), fresh_ctx)| {
                let dup_id = log.persist_context(existing_id, &fresh_ctx)
                    == Err(symbiote_runtime::StoreError::ContextIntegrity(
                        symbiote_runtime::StoreContextIntegrityError::DuplicateContextId(
                            existing_id,
                        ),
                    ));
                let dup_val = log.persist_context(ContextId::const_new::<9500>(), &existing_ctx)
                    == Err(symbiote_runtime::StoreError::ContextIntegrity(
                        symbiote_runtime::StoreContextIntegrityError::DuplicateContextValue {
                            existing: existing_id,
                        },
                    ));
                usize::from(dup_id) + usize::from(dup_val)
            });

    usize::from(ev_torn)
        + usize::from(ctx_torn)
        + usize::from(missing_ro)
        + usize::from(wm_clamp)
        + bio_count
}

fn probe_event_log_tamper_and_duplicates(base_dir: &Path, good_event_log: &Path) -> usize {
    use symbiote_runtime::{CorruptLogReason, PersistedArtifactKind, StoreError, StorePathError};

    // 5. Empty-path rejection probes.
    let empty_path = Path::new("");
    let empty_probes = usize::from(matches!(
        FileEventLogStore::open(empty_path),
        Err(StoreError::InvalidPath(StorePathError::EmptyPath))
    )) + usize::from(matches!(
        FileContextLog::<String>::open(empty_path),
        Err(StoreError::InvalidPath(StorePathError::EmptyPath))
    )) + usize::from(matches!(
        SessionPersistence::open(empty_path),
        Err(StoreError::InvalidPath(StorePathError::EmptyPath))
    ));

    // 6. Accepted-event JSONL tampering: duplicate accepted ID and causal depth mismatch.
    let tamper_probes = fs::read_to_string(good_event_log).ok().map_or(0, |raw_log| {
        raw_log.lines().next().map_or(0, |first_line| {
            let dup_dir = base_dir.join("ev-dup-accepted");
            let dup_ok = fs::create_dir_all(&dup_dir).is_ok_and(|()| {
                let target = dup_dir.join(symbiote_runtime::EVENT_LOG_FILE_NAME);
                let body = format!("{first_line}\n{first_line}\n");
                all_true(&[
                    fs::write(&target, body.as_bytes()).is_ok(),
                    matches!(
                        FileEventLogStore::open(&dup_dir),
                        Err(StoreError::CorruptLog {
                            artifact: PersistedArtifactKind::EventLog,
                            reason: CorruptLogReason::DuplicateEventId,
                            ..
                        })
                    ),
                ])
            });
            let depth_dir = base_dir.join("ev-bad-depth");
            let depth_ok = fs::create_dir_all(&depth_dir).is_ok_and(|()| {
                let target = depth_dir.join(symbiote_runtime::EVENT_LOG_FILE_NAME);
                let tampered = first_line.replacen("\"depth\":0", "\"depth\":9", 1);
                let body = format!("{tampered}\n");
                all_true(&[
                    tampered != first_line,
                    fs::write(&target, body.as_bytes()).is_ok(),
                    matches!(
                        FileEventLogStore::open(&depth_dir),
                        Err(StoreError::CorruptLog {
                            artifact: PersistedArtifactKind::EventLog,
                            reason: CorruptLogReason::CausalDepthMismatch,
                            ..
                        })
                    ),
                ])
            });
            usize::from(dup_ok) + usize::from(depth_ok)
        })
    });

    // 7. Live duplicate-id / idempotent-rejection checks and accessors on a copied store.
    let live_probe_dir = base_dir.join("ev-live-probe");
    let live_probes =
        stage_copied_file(&live_probe_dir, good_event_log, symbiote_runtime::EVENT_LOG_FILE_NAME)
            .and_then(|target| FileEventLogStore::open(&live_probe_dir).ok().map(|s| (target, s)))
            .map_or(0, |(target, mut store)| {
                let accessors_ok = all_true(&[
                    store.dir() == live_probe_dir,
                    store.path() == target,
                    !store.is_empty(),
                    !store.is_poisoned(),
                    !store.accepted().is_empty(),
                ]);
                let _ = store.rejected_reasons().len();
                let ev_checks = store.accepted().first().cloned().map_or(0, |first_ev| {
                    let dup_acc = matches!(
                        store.persist_accepted(&first_ev),
                        Err(symbiote_runtime::StoreError::DuplicateEvent(_))
                    );
                    let dup_rej = matches!(
                        store.persist_rejected(first_ev.id(), "dup-against-accepted"),
                        Err(symbiote_runtime::StoreError::DuplicateEvent(_))
                    );
                    let idem_rej = symbiote_event_log::EventId::try_new(9, 7777).is_ok_and(|id| {
                        all_true(&[
                            store.persist_rejected(id, "first").is_ok(),
                            store.persist_rejected(id, "second-idempotent").is_ok(),
                        ])
                    });
                    usize::from(dup_acc) + usize::from(dup_rej) + usize::from(idem_rej)
                });
                usize::from(accessors_ok) * ev_checks
            });

    empty_probes + tamper_probes + live_probes
}

/// Execute `DemoScenario` backed by real on-disk [`SessionPersistence`]
/// (`FileEventLogStore` + `FileContextLog`) across mid-flight drop/reopen cycles,
/// verify exact parity against an `InMemoryEventLogStore` twin, verify
/// `contexts.json` atomic snapshot round-trips, probe 15 on-disk corruption/lock
/// failure modes fail-closed, and verify `replay_with_contexts` confluence.
///
/// # Errors
///
/// Returns [`SimError`] if disk persistence, recovery, parity, snapshot round-trip,
/// or context-verified replay confluence fail.
pub fn run_file_store_chaos(
    seed: u64,
    profile: FaultProfile,
) -> Result<FileStoreChaosReport, SimError> {
    run_file_store_chaos_in(
        &std::env::temp_dir(),
        seed,
        profile,
        &TEMP_DIR_SEQ,
        MAX_TEMP_DIR_ATTEMPTS,
    )
}

fn run_file_store_chaos_in(
    base: &Path,
    seed: u64,
    profile: FaultProfile,
    counter: &AtomicU64,
    max_attempts: usize,
) -> Result<FileStoreChaosReport, SimError> {
    let temp = TempSessionDir::create_in(base, "fs-chaos", seed, counter, max_attempts)?;
    let live_dir = temp.path().join("live");
    let mut failure = None;
    let expected_ctx: Vec<String> = EXPECTED_DEMO_CONTEXT.iter().map(|s| (*s).to_owned()).collect();
    let outcome = SessionPersistence::open(&live_dir).ok().and_then(|persistence| {
        let empty_ok = persistence.load_contexts::<String>().is_ok_and(|s| s.is_empty());
        record_check(&mut failure, empty_ok, "empty_contexts_json");
        run_disk_backed_demo(&persistence, seed, profile, MAX_FS_TICKS).ok().and_then(|disk| {
            record_check(
                &mut failure,
                all_true(&[disk.final_context_items == expected_ctx, disk.splices_admitted == 2]),
                "disk_demo_context",
            );
            persistence.open_event_log().ok().and_then(|s| load_snapshot_for_sim(&s).ok()).and_then(
                |reopened_snap| {
                    persistence.open_context_log::<String>().ok().and_then(
                        |(_ctx_log, reopened_contexts)| {
                            record_check(
                                &mut failure,
                                all_true(&[
                                    reopened_snap == disk.snapshot,
                                    reopened_contexts.entries() == disk.contexts.entries(),
                                ]),
                                "disk_reopen",
                            );
                            let roundtrip_ok = persistence
                                .save_contexts(&disk.contexts)
                                .and_then(|()| persistence.load_contexts::<String>())
                                .is_ok_and(|loaded| loaded.entries() == disk.contexts.entries());
                            record_check(&mut failure, roundtrip_ok, "contexts_json_round_trip");
                            let parity_ok = run_in_memory_twin(seed, profile).is_ok_and(
                                |(mem_snap, mem_contexts)| {
                                    all_true(&[
                                        mem_snap == disk.snapshot,
                                        mem_contexts.entries() == disk.contexts.entries(),
                                    ])
                                },
                            );
                            record_check(&mut failure, parity_ok, "disk_vs_memory_parity");
                            verify_replay_confluence_with_contexts(
                                &reopened_snap,
                                &reopened_contexts,
                                seed ^ 0x369d_ea0f_31a5_3f85,
                                8,
                            )
                            .ok()
                            .map(|conf| {
                                let corruption_probes_rejected = probe_disk_corruptions(
                                    temp.path(),
                                    &persistence.event_log_path(),
                                    &persistence.context_log_path(),
                                );
                                FileStoreChaosReport {
                                    seed: SimSeed(seed),
                                    ticks: disk.ticks,
                                    disk_reopens: disk.disk_reopens,
                                    splices_admitted: disk.splices_admitted,
                                    reports_refused: disk.reports_refused,
                                    in_memory_parity_verified: true,
                                    contexts_snapshot_round_trip_verified: true,
                                    corruption_probes_rejected,
                                    confluence_trials_passed: conf.trials_passed,
                                    final_context_items: disk.final_context_items,
                                }
                            })
                        },
                    )
                },
            )
        })
    });
    record_check(&mut failure, outcome.is_some(), "file_store_chaos_pipeline");
    finish_oracle(failure).map(|()| {
        outcome.unwrap_or(FileStoreChaosReport {
            seed: SimSeed(seed),
            ticks: 0,
            disk_reopens: 0,
            splices_admitted: 0,
            reports_refused: 0,
            in_memory_parity_verified: false,
            contexts_snapshot_round_trip_verified: false,
            corruption_probes_rejected: 0,
            confluence_trials_passed: 0,
            final_context_items: Vec::new(),
        })
    })
}

/// Verification summary returned by [`run_durable_artifact_and_hostile_fs_track`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DurableArtifactHostileFsReport {
    /// Seed controlling payload generation, multi-crash schedule, and confluence checks.
    pub seed: SimSeed,
    /// Number of mid-flight crash/reopen cycles survived in the multi-crash session.
    pub disk_reopens: usize,
    /// Number of payloads verified identically across `FileArtifactStore`, `InMemoryArtifactStore`,
    /// and a reopened read-only artifact store.
    pub artifact_payloads_verified: usize,
    /// Number of torn-tail JSONL probes rejected fail-closed.
    pub torn_tail_probes_rejected: usize,
    /// Number of hostile artifact-store and format-version probes rejected fail-closed.
    pub hostile_artifact_probes_rejected: usize,
    /// Randomized causal linearizations verified via `verify_replay_confluence_with_contexts`.
    pub confluence_trials_passed: usize,
}

fn append_torn_bytes(dir: &Path, source: &Path, file_name: &str, torn: &[u8]) -> bool {
    stage_copied_file(dir, source, file_name).is_some_and(|target| {
        OpenOptions::new().append(true).open(&target).is_ok_and(|mut f| f.write_all(torn).is_ok())
    })
}

fn probe_torn_tail_jsonl(
    probe_root: &Path,
    good_event_log: &Path,
    good_context_log: &Path,
    expected_snap: &EventLogSnapshot,
    expected_contexts: &ContextStore<String>,
) -> usize {
    let ev_dir = probe_root.join("torn-event-tail");
    let ev_staged = append_torn_bytes(
        &ev_dir,
        good_event_log,
        symbiote_runtime::EVENT_LOG_FILE_NAME,
        b"{\"id\":{\"stream\":1,\"seq\":9999},\"payload\":",
    );
    let ev_ro = SessionPersistence::open_readonly(&ev_dir)
        .and_then(|ro| ro.load_readonly_event_log_snapshot_with_health())
        .is_ok_and(|(snap, health)| {
            all_true(&[snap == *expected_snap, health == LogTailHealth::TornTrailingLine])
        });
    let ev_heal = FileEventLogStore::open(&ev_dir)
        .and_then(|s| s.load_snapshot())
        .is_ok_and(|snap| snap == *expected_snap);

    let ctx_dir = probe_root.join("torn-context-tail");
    let ctx_staged = append_torn_bytes(
        &ctx_dir,
        good_context_log,
        symbiote_runtime::CONTEXT_LOG_FILE_NAME,
        b"{\"id\":999999,\"items\":[\"torn",
    );
    let ctx_ro = SessionPersistence::open_readonly(&ctx_dir)
        .and_then(|ro| ro.load_readonly_contexts_with_health::<String>())
        .is_ok_and(|(ctxs, health)| {
            all_true(&[
                ctxs.entries() == expected_contexts.entries(),
                health == LogTailHealth::TornTrailingLine,
            ])
        });
    let ctx_heal = SessionPersistence::open(&ctx_dir)
        .and_then(|p| p.open_context_log::<String>())
        .is_ok_and(|(_log, ctxs)| ctxs.entries() == expected_contexts.entries());

    usize::from(all_true(&[ev_staged, ev_ro, ev_heal]))
        + usize::from(all_true(&[ctx_staged, ctx_ro, ctx_heal]))
}

fn verify_artifact_store_parity(
    base_dir: &Path,
    seed: u64,
    failure: &mut Option<&'static str>,
) -> usize {
    let mut rng = SimRng::from_u64(seed ^ 0x9e37_79b9_7f4a_7c15);
    let art_session_dir = base_dir.join("artifact-parity");
    let opened =
        SessionPersistence::open(&art_session_dir).and_then(|p| p.open_artifact_store()).ok();
    record_check(failure, opened.is_some(), "artifact_store_open");
    opened.map_or(0, |mut file_store| {
        let mut mem_store = InMemoryArtifactStore::new();
        let mut payloads: Vec<Vec<u8>> = vec![
            Vec::new(),
            b"{\"format_version\":1,\"note\":\"ok\"}".to_vec(),
            vec![0x00, 0xFF, 0x7F, 0x80, 0x01, 0x42],
        ];
        for _ in 0..5usize {
            let len = 8 + rng.next_usize_below(48);
            payloads.push((0..len).map(|_| rng.next_u64().to_le_bytes()[0]).collect());
        }

        let mut stored: Vec<(ArtifactDigest, Vec<u8>)> = Vec::with_capacity(payloads.len());
        for payload in payloads {
            let fd1 = file_store.put(&payload).ok();
            let fd2 = file_store.put(&payload).ok();
            let md = mem_store.put(&payload).ok();
            record_check(
                failure,
                all_true(&[fd1.is_some(), fd1 == fd2, fd1 == md]),
                "artifact_digest_parity",
            );
            stored.extend(fd1.map(|digest| (digest, payload)));
        }

        let ro_opt = SessionPersistence::open_readonly(&art_session_dir).ok();
        record_check(failure, ro_opt.is_some(), "artifact_store_ro_open");
        let _ = ro_opt.map(|ro| {
            let ro_store = ro.open_readonly_artifact_store();
            for (digest, expected_bytes) in &stored {
                record_check(
                    failure,
                    all_true(&[
                        file_store.get(digest) == ArtifactLookup::Available(expected_bytes.clone()),
                        mem_store.get(digest) == ArtifactLookup::Available(expected_bytes.clone()),
                        ro_store.get(digest) == ArtifactLookup::Available(expected_bytes.clone()),
                    ]),
                    "artifact_read_parity",
                );
            }
        });
        stored.len()
    })
}

fn probe_hostile_artifact_store(base_dir: &Path, failure: &mut Option<&'static str>) -> usize {
    let hostile_session = base_dir.join("artifact-hostile");
    let opened =
        SessionPersistence::open(&hostile_session).and_then(|p| p.open_artifact_store()).ok();
    record_check(failure, opened.is_some(), "hostile_artifact_open");
    opened.map_or(0, |mut store| {
        let hostile_dir = hostile_session.join(symbiote_runtime::ARTIFACTS_DIR_NAME);

        let missing_ok = ArtifactDigest::try_new("00000000000000000000000000000001".to_owned())
            .is_ok_and(|d| {
                store.get(&d) == ArtifactLookup::Unavailable(ArtifactStatus::DurablyMissing)
            });

        let tamper_ok = store.put(b"authentic-payload").is_ok_and(|d| {
            all_true(&[
                fs::write(hostile_dir.join(d.as_str()), b"tampered-payload!").is_ok(),
                store.get(&d) == ArtifactLookup::Unavailable(ArtifactStatus::Invalid),
            ])
        });

        let blocker_ok = ArtifactDigest::try_new("00000000000000000000000000000002".to_owned())
            .is_ok_and(|d| {
                all_true(&[
                    fs::create_dir(hostile_dir.join(d.as_str())).is_ok(),
                    matches!(store.get(&d), ArtifactLookup::Unavailable(_)),
                ])
            });

        let max_bytes = FileArtifactStore::DEFAULT_MAX_ARTIFACT_BYTES;
        let oversized = vec![b'X'; max_bytes + 1];
        let oversize_ok =
            matches!(store.put(&oversized), Err(ArtifactStoreError::PayloadTooLarge { .. }));

        let future_desc = br#"{"format_version":999,"provider":"sim","model":"m","pattern":null}"#;
        let version_ok = ProducerDescriptor::decode_json(future_desc).is_err();

        let hostile_rejected = usize::from(missing_ok)
            + usize::from(tamper_ok)
            + usize::from(blocker_ok)
            + usize::from(oversize_ok)
            + usize::from(version_ok);
        record_check(failure, hostile_rejected == 5, "hostile_artifact_probes_all_rejected");
        hostile_rejected
    })
}

/// Run the durable multi-crash, torn-tail JSONL, and `FileArtifactStore` parity
/// + hostile-FS damage track.
///
/// # Errors
///
/// Returns [`SimError`] if durable recovery, replay confluence, torn-tail
/// rejection, artifact-store parity, or hostile damage probes fail.
pub fn run_durable_artifact_and_hostile_fs_track(
    seed: u64,
) -> Result<DurableArtifactHostileFsReport, SimError> {
    let mut failure = None;
    let temp_opt = TempSessionDir::create_in(
        &std::env::temp_dir(),
        "artifact-hostile-fs",
        seed,
        &TEMP_DIR_SEQ,
        MAX_TEMP_DIR_ATTEMPTS,
    )
    .ok();
    record_check(&mut failure, temp_opt.is_some(), "artifact_temp_dir");
    let counts = temp_opt.map_or((0, 0, 0, 0, 0), |temp| {
        let live_dir = temp.path().join("live");
        let mut profile = FaultProfile::chaos();
        profile.crash_recover_pct = Percent::const_new::<40>();
        profile.store_fault_pct = Percent::ZERO;

        let live = SessionPersistence::open(&live_dir).ok().and_then(|persistence| {
            run_disk_backed_demo(&persistence, seed, profile, MAX_FS_TICKS).ok().and_then(|disk| {
                persistence
                    .open_event_log()
                    .ok()
                    .and_then(|s| load_snapshot_for_sim(&s).ok())
                    .and_then(|reopened_snap| {
                        persistence.open_context_log::<String>().ok().and_then(
                            |(_ctx_log, reopened_contexts)| {
                                verify_replay_confluence_with_contexts(
                                    &reopened_snap,
                                    &reopened_contexts,
                                    seed ^ 0x1357_9bdf_2468_ace0,
                                    4,
                                )
                                .ok()
                                .map(|conf| {
                                    (
                                        persistence,
                                        disk.disk_reopens,
                                        reopened_snap,
                                        reopened_contexts,
                                        conf.trials_passed,
                                    )
                                })
                            },
                        )
                    })
            })
        });
        record_check(&mut failure, live.is_some(), "artifact_live_reopen_confluence");
        let (disk_reopens, torn_tail_probes_rejected, confluence_trials_passed) = live.map_or(
            (0, 0, 0),
            |(persistence, reopens, reopened_snap, reopened_contexts, trials)| {
                let torn = probe_torn_tail_jsonl(
                    temp.path(),
                    &persistence.event_log_path(),
                    &persistence.context_log_path(),
                    &reopened_snap,
                    &reopened_contexts,
                );
                record_check(&mut failure, torn == 2, "torn_tail_probes_rejected");
                (reopens, torn, trials)
            },
        );
        let artifact_payloads_verified =
            verify_artifact_store_parity(temp.path(), seed, &mut failure);
        let hostile_artifact_probes_rejected =
            probe_hostile_artifact_store(temp.path(), &mut failure);
        (
            disk_reopens,
            artifact_payloads_verified,
            torn_tail_probes_rejected,
            hostile_artifact_probes_rejected,
            confluence_trials_passed,
        )
    });

    finish_oracle(failure).map(|()| DurableArtifactHostileFsReport {
        seed: SimSeed(seed),
        disk_reopens: counts.0,
        artifact_payloads_verified: counts.1,
        torn_tail_probes_rejected: counts.2,
        hostile_artifact_probes_rejected: counts.3,
        confluence_trials_passed: counts.4,
    })
}

#[cfg(test)]
#[path = "../tests/unit/file_store_chaos.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/file_store_chaos.rs"]
mod proptests;
