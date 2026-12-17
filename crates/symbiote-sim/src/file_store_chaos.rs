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
    all_true, ensure_oracle, ensure_snapshot_parity, load_snapshot_for_sim, notify_retried_worker,
    store_err_to_sim, verify_coord_step_with_contexts_and_parity,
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
                        symbiote_runtime::StoreError::Backend(err.to_string()),
                    )));
                }
            }
        }
        Err(SimError::Runtime(RuntimeError::Store(symbiote_runtime::StoreError::Backend(format!(
            "failed to create exclusive temp session directory under `{}` after {max_attempts} attempts",
            base.display()
        )))))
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
    let init = Context::singleton("goal".to_owned());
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
            TickOutcome::ReportRefused { .. } => {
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
        | Fact::SpliceRejected { .. } => {}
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
    let init = Context::singleton("goal".to_owned());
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
                | Fact::SpliceRejected { .. } => {}
            },
            TickOutcome::ReportRefused { .. } => {}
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

fn err_contains<T, E: core::fmt::Display>(result: &Result<T, E>, needle: &str) -> bool {
    result.as_ref().is_err_and(|err| err.to_string().contains(needle))
}

fn stage_copied_file(dir: &Path, src: &Path, file_name: &str) -> Option<PathBuf> {
    fs::create_dir_all(dir).ok().map(|()| {
        let target = dir.join(file_name);
        drop(fs::copy(src, &target));
        target
    })
}

fn probe_event_log_corruptions(base_dir: &Path, good_event_log: &Path) -> usize {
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

    let event_corruptions: [(&str, String, &str); 4] = [
        (
            "ev-truncated-line",
            "{\"kind\":\"rejected\",\"id\":{\"producer\":2,\"seq\":99999}\n".to_owned(),
            "corrupt event log",
        ),
        (
            "ev-unknown",
            valid_rejected.replace("\"reason\":\"x\"", "\"reason\":\"x\",\"extra\":1"),
            "unknown field `extra`",
        ),
        (
            "ev-dup",
            format!(
                "{valid_rejected}{}",
                valid_rejected.replace("\"reason\":\"x\"", "\"reason\":\"b\"")
            ),
            "duplicate rejected event id 2:99999",
        ),
        ("ev-bad-json", "not-json-at-all\n".to_owned(), "corrupt event log"),
    ];
    let count = event_corruptions
        .iter()
        .filter(|(name, suffix, expected_err)| {
            let dir = base_dir.join(name);
            stage_copied_file(&dir, good_event_log, symbiote_runtime::EVENT_LOG_FILE_NAME)
                .is_some_and(|target| {
                    all_true(&[
                        append_raw_bytes(&target, suffix.as_bytes()),
                        err_contains(&FileEventLogStore::open(&dir), expected_err),
                    ])
                })
        })
        .count();
    usize::from(control_ok) * count
}

fn probe_context_and_snapshot_corruptions(base_dir: &Path, good_ctx_log: &Path) -> usize {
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
    let ctx_corruptions: [(&str, String, &str); 5] = [
        (
            "ctx-truncated-line",
            "{\"kind\":\"entry\",\"id\":9000\n".to_owned(),
            "corrupt context log",
        ),
        ("ctx-unknown", valid_wm.replace("9051}", "9051,\"bogus\":true}"), "unknown field `bogus`"),
        ("ctx-dup-id", valid_entry.replace("9050", "1"), "duplicate context id 1"),
        (
            "ctx-dup-val",
            format!("{valid_entry}{}", valid_entry.replace("9050", "9051")),
            "duplicate context value across ids 9050 and 9051",
        ),
        (
            "ctx-oversized",
            format!("{{\"kind\":\"entry\",\"id\":9200,\"context\":[{oversized_items}]}}\n"),
            "exceeds MAX_CONTEXT_ITEMS",
        ),
    ];
    let ctx_rejected = ctx_corruptions
        .iter()
        .filter(|(name, suffix, expected_err)| {
            let dir = base_dir.join(name);
            stage_copied_file(&dir, good_ctx_log, symbiote_runtime::CONTEXT_LOG_FILE_NAME)
                .is_some_and(|target| {
                    all_true(&[
                        append_raw_bytes(&target, suffix.as_bytes()),
                        err_contains(&FileContextLog::<String>::open(&dir), expected_err),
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

    let snap_corruptions: [(&str, String, &str); 3] = [
        (
            "snap-unknown.json",
            valid_snap.replace("\"next_id\":3,", "\"next_id\":3,\"unexpected\":true,"),
            "unknown field `unexpected`",
        ),
        (
            "snap-dup-val.json",
            valid_snap.replace("[\"b\"]", "[\"a\"]"),
            "duplicate context value across ids 1 and 2",
        ),
        (
            "snap-bad-next.json",
            valid_snap.replace("\"next_id\":3", "\"next_id\":1"),
            "must exceed maximum stored id",
        ),
    ];
    let snap_rejected = snap_corruptions
        .iter()
        .filter(|(file_name, body, expected_err)| {
            let path = base_dir.join(file_name);
            all_true(&[
                fs::write(&path, body.as_bytes()).is_ok(),
                err_contains(&load_context_store::<String>(&path), expected_err),
            ])
        })
        .count();

    usize::from(ctx_ctrl_ok) * ctx_rejected + usize::from(snap_ctrl_ok) * snap_rejected
}

fn probe_disk_corruptions(base_dir: &Path, good_event_log: &Path, good_ctx_log: &Path) -> usize {
    // 1. Exclusive OS lock contention on both FileEventLogStore and FileContextLog.
    let ev_lock = FileEventLogStore::open(base_dir).map_or(0, |held_ev| {
        let blocked = err_contains(&FileEventLogStore::open(base_dir), "exclusive lock");
        drop(held_ev);
        usize::from(blocked)
    });
    let ctx_lock = FileContextLog::<String>::open(base_dir).map_or(0, |(mut held_ctx, _)| {
        let blocked = err_contains(&FileContextLog::<String>::open(base_dir), "exclusive lock");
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
                let dup_id = err_contains(
                    &log.persist_context(existing_id, &fresh_ctx),
                    "already persisted",
                );
                let dup_val = err_contains(
                    &log.persist_context(ContextId::const_new::<9500>(), &existing_ctx),
                    "duplicate context value",
                );
                usize::from(dup_id) + usize::from(dup_val)
            });

    usize::from(ev_torn)
        + usize::from(ctx_torn)
        + usize::from(missing_ro)
        + usize::from(wm_clamp)
        + bio_count
}

fn probe_event_log_tamper_and_duplicates(base_dir: &Path, good_event_log: &Path) -> usize {
    // 5. Empty-path rejection probes.
    let empty_path = Path::new("");
    let empty_probes =
        usize::from(err_contains(&FileEventLogStore::open(empty_path), "must not be empty"))
            + usize::from(err_contains(
                &FileContextLog::<String>::open(empty_path),
                "must not be empty",
            ))
            + usize::from(err_contains(&SessionPersistence::open(empty_path), "must not be empty"));

    // 6. Accepted-event JSONL tampering: duplicate accepted ID and causal depth mismatch.
    let tamper_probes = fs::read_to_string(good_event_log).ok().map_or(0, |raw_log| {
        raw_log.lines().next().map_or(0, |first_line| {
            let dup_dir = base_dir.join("ev-dup-accepted");
            let dup_ok = fs::create_dir_all(&dup_dir).is_ok_and(|()| {
                let target = dup_dir.join(symbiote_runtime::EVENT_LOG_FILE_NAME);
                let body = format!("{first_line}\n{first_line}\n");
                all_true(&[
                    fs::write(&target, body.as_bytes()).is_ok(),
                    err_contains(&FileEventLogStore::open(&dup_dir), "duplicate event id"),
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
                    err_contains(&FileEventLogStore::open(&depth_dir), "causal depth mismatch"),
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
    let persistence = SessionPersistence::open(&live_dir).map_err(store_err_to_sim)?;
    // Verify clean open on empty contexts.json returns empty store.
    let empty_snap = persistence.load_contexts::<String>().map_err(store_err_to_sim)?;
    ensure_oracle(empty_snap.is_empty(), "empty_contexts_json")?;

    let disk = run_disk_backed_demo(&persistence, seed, profile, MAX_FS_TICKS)?;
    let expected_ctx: Vec<String> = EXPECTED_DEMO_CONTEXT.iter().map(|s| (*s).to_owned()).collect();
    ensure_oracle(
        all_true(&[disk.final_context_items == expected_ctx, disk.splices_admitted == 2]),
        "disk_demo_context",
    )?;

    // Reopen from disk after completion and verify exact snapshot + ContextStore restoration.
    let reopened_store = persistence.open_event_log().map_err(store_err_to_sim)?;
    let reopened_snap = load_snapshot_for_sim(&reopened_store)?;
    let (reopened_ctx_log, reopened_contexts) =
        persistence.open_context_log::<String>().map_err(store_err_to_sim)?;
    ensure_snapshot_parity(
        all_true(&[
            reopened_snap == disk.snapshot,
            reopened_contexts.entries() == disk.contexts.entries(),
        ]),
        "disk_reopen",
    )?;
    drop(reopened_store);
    drop(reopened_ctx_log);

    // Atomic contexts.json snapshot round-trip via SessionPersistence.
    persistence.save_contexts(&disk.contexts).map_err(store_err_to_sim)?;
    let loaded_contexts = persistence.load_contexts::<String>().map_err(store_err_to_sim)?;
    ensure_oracle(
        loaded_contexts.entries() == disk.contexts.entries(),
        "contexts_json_round_trip",
    )?;

    // Exact parity against InMemoryEventLogStore twin.
    let (mem_snap, mem_contexts) = run_in_memory_twin(seed, profile)?;
    ensure_snapshot_parity(
        all_true(&[mem_snap == disk.snapshot, mem_contexts.entries() == disk.contexts.entries()]),
        "disk_vs_memory_parity",
    )?;

    // Context-verified replay confluence on the reopened disk snapshot.
    let conf = verify_replay_confluence_with_contexts(
        &reopened_snap,
        &reopened_contexts,
        seed ^ 0x369d_ea0f_31a5_3f85,
        8,
    )
    .map_err(SimError::Oracle)?;

    let corruption_probes_rejected = probe_disk_corruptions(
        temp.path(),
        &persistence.event_log_path(),
        &persistence.context_log_path(),
    );

    Ok(FileStoreChaosReport {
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

fn probe_torn_tail_jsonl(
    probe_root: &Path,
    good_event_log: &Path,
    good_context_log: &Path,
    expected_snap: &EventLogSnapshot,
    expected_contexts: &ContextStore<String>,
) -> usize {
    let mut verified = 0usize;
    let ev_dir = probe_root.join("torn-event-tail");
    if let Some(target) =
        stage_copied_file(&ev_dir, good_event_log, symbiote_runtime::EVENT_LOG_FILE_NAME)
        && let Ok(mut file) = OpenOptions::new().append(true).open(&target)
        && file.write_all(b"{\"id\":{\"stream\":1,\"seq\":9999},\"payload\":").is_ok()
    {
        drop(file);
        let ro_ok = SessionPersistence::open_readonly(&ev_dir)
            .and_then(|ro| ro.load_readonly_event_log_snapshot_with_health())
            .is_ok_and(|(snap, health)| {
                snap == *expected_snap && health == LogTailHealth::TornTrailingLine
            });
        let heal_ok = FileEventLogStore::open(&ev_dir)
            .and_then(|s| s.load_snapshot())
            .is_ok_and(|snap| snap == *expected_snap);
        if ro_ok && heal_ok {
            verified += 1;
        }
    }

    let ctx_dir = probe_root.join("torn-context-tail");
    if let Some(target) =
        stage_copied_file(&ctx_dir, good_context_log, symbiote_runtime::CONTEXT_LOG_FILE_NAME)
        && let Ok(mut file) = OpenOptions::new().append(true).open(&target)
        && file.write_all(b"{\"id\":999999,\"items\":[\"torn").is_ok()
    {
        drop(file);
        let ro_ok = SessionPersistence::open_readonly(&ctx_dir)
            .and_then(|ro| ro.load_readonly_contexts_with_health::<String>())
            .is_ok_and(|(ctxs, health)| {
                ctxs.entries() == expected_contexts.entries()
                    && health == LogTailHealth::TornTrailingLine
            });
        let heal_ok = SessionPersistence::open(&ctx_dir)
            .and_then(|p| p.open_context_log::<String>())
            .is_ok_and(|(_log, ctxs)| ctxs.entries() == expected_contexts.entries());
        if ro_ok && heal_ok {
            verified += 1;
        }
    }
    verified
}

fn verify_artifact_store_parity(base_dir: &Path, seed: u64) -> Result<usize, SimError> {
    let mut rng = SimRng::from_u64(seed ^ 0x9e37_79b9_7f4a_7c15);
    let art_session_dir = base_dir.join("artifact-parity");
    let persistence = SessionPersistence::open(&art_session_dir).map_err(store_err_to_sim)?;
    let mut file_store = persistence.open_artifact_store().map_err(store_err_to_sim)?;
    let mut mem_store = InMemoryArtifactStore::new();

    let mut stored: Vec<(ArtifactDigest, Vec<u8>)> = Vec::new();
    let base_payloads: Vec<Vec<u8>> = vec![
        Vec::new(),
        b"{\"format_version\":1,\"note\":\"ok\"}".to_vec(),
        vec![0x00, 0xFF, 0x7F, 0x80, 0x01, 0x42],
    ];
    for payload in base_payloads {
        let fd =
            file_store.put(&payload).ok().ok_or(SimError::Oracle(OracleError::StateMismatch {
                field: "file_artifact_put_base",
            }))?;
        let md =
            mem_store.put(&payload).ok().ok_or(SimError::Oracle(OracleError::StateMismatch {
                field: "mem_artifact_put_base",
            }))?;
        ensure_oracle(fd == md, "artifact_digest_parity_base")?;
        stored.push((fd, payload));
    }

    for _ in 0..5usize {
        let len = 8 + rng.next_usize_below(48);
        let mut payload = Vec::with_capacity(len);
        for _ in 0..len {
            payload.push(rng.next_u64().to_le_bytes()[0]);
        }
        let fd1 =
            file_store.put(&payload).ok().ok_or(SimError::Oracle(OracleError::StateMismatch {
                field: "file_artifact_put_rand",
            }))?;
        let fd2 =
            file_store.put(&payload).ok().ok_or(SimError::Oracle(OracleError::StateMismatch {
                field: "file_artifact_put_idempotent",
            }))?;
        let md =
            mem_store.put(&payload).ok().ok_or(SimError::Oracle(OracleError::StateMismatch {
                field: "mem_artifact_put_rand",
            }))?;
        ensure_oracle(all_true(&[fd1 == fd2, fd1 == md]), "artifact_digest_parity_rand")?;
        stored.push((fd1, payload));
    }

    let ro = SessionPersistence::open_readonly(&art_session_dir).map_err(store_err_to_sim)?;
    let ro_store = ro.open_readonly_artifact_store();
    for (digest, expected_bytes) in &stored {
        ensure_oracle(
            all_true(&[
                file_store.get(digest) == ArtifactLookup::Available(expected_bytes.clone()),
                mem_store.get(digest) == ArtifactLookup::Available(expected_bytes.clone()),
                ro_store.get(digest) == ArtifactLookup::Available(expected_bytes.clone()),
            ]),
            "artifact_read_parity",
        )?;
    }
    Ok(stored.len())
}

fn probe_hostile_artifact_store(base_dir: &Path) -> Result<usize, SimError> {
    let hostile_session = base_dir.join("artifact-hostile");
    let persistence = SessionPersistence::open(&hostile_session).map_err(store_err_to_sim)?;
    let mut store = persistence.open_artifact_store().map_err(store_err_to_sim)?;
    let hostile_dir = hostile_session.join(symbiote_runtime::ARTIFACTS_DIR_NAME);
    let mut hostile_rejected = 0usize;

    // 1. Missing digest -> DurablyMissing
    let missing_digest = ArtifactDigest::try_new("00000000000000000000000000000001".to_owned())
        .ok()
        .ok_or(SimError::Oracle(OracleError::StateMismatch { field: "missing_digest" }))?;
    if store.get(&missing_digest) == ArtifactLookup::Unavailable(ArtifactStatus::DurablyMissing) {
        hostile_rejected += 1;
    }

    // 2. Tampered file bytes -> Invalid (digest mismatch)
    let valid_digest = store
        .put(b"authentic-payload")
        .ok()
        .ok_or(SimError::Oracle(OracleError::StateMismatch { field: "tamper_put" }))?;
    let tamper_path = hostile_dir.join(valid_digest.as_str());
    if fs::write(&tamper_path, b"tampered-payload!").is_ok()
        && store.get(&valid_digest) == ArtifactLookup::Unavailable(ArtifactStatus::Invalid)
    {
        hostile_rejected += 1;
    }

    // 3. Directory blocker at digest path -> Unavailable (fail closed)
    let blocker_digest = ArtifactDigest::try_new("00000000000000000000000000000002".to_owned())
        .ok()
        .ok_or(SimError::Oracle(OracleError::StateMismatch { field: "blocker_digest" }))?;
    if fs::create_dir(hostile_dir.join(blocker_digest.as_str())).is_ok()
        && matches!(store.get(&blocker_digest), ArtifactLookup::Unavailable(_))
    {
        hostile_rejected += 1;
    }

    // 4. Oversized payload -> PayloadTooLarge
    let max_bytes = FileArtifactStore::DEFAULT_MAX_ARTIFACT_BYTES;
    let oversized = vec![b'X'; max_bytes + 1];
    if matches!(
        store.put(&oversized),
        Err(ArtifactStoreError::PayloadTooLarge { size, max_bytes: lim })
            if size == max_bytes + 1 && lim == max_bytes
    ) {
        hostile_rejected += 1;
    }

    // 5. Hostile ProducerDescriptor JSON with unsupported future format_version
    let future_desc = br#"{"format_version":999,"provider":"sim","model":"m","pattern":null}"#;
    if ProducerDescriptor::decode_json(future_desc).is_err() {
        hostile_rejected += 1;
    }

    ensure_oracle(hostile_rejected == 5, "hostile_artifact_probes_all_rejected")?;
    Ok(hostile_rejected)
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
    let temp = TempSessionDir::create_in(
        &std::env::temp_dir(),
        "artifact-hostile-fs",
        seed,
        &TEMP_DIR_SEQ,
        MAX_TEMP_DIR_ATTEMPTS,
    )?;
    let live_dir = temp.path().join("live");
    let persistence = SessionPersistence::open(&live_dir).map_err(store_err_to_sim)?;
    let mut profile = FaultProfile::chaos();
    profile.crash_recover_pct = Percent::const_new::<40>();
    profile.store_fault_pct = Percent::ZERO;
    let disk = run_disk_backed_demo(&persistence, seed, profile, MAX_FS_TICKS)?;

    let reopened_store = persistence.open_event_log().map_err(store_err_to_sim)?;
    let reopened_snap = load_snapshot_for_sim(&reopened_store)?;
    let (_ctx_log, reopened_contexts) =
        persistence.open_context_log::<String>().map_err(store_err_to_sim)?;
    let conf = verify_replay_confluence_with_contexts(
        &reopened_snap,
        &reopened_contexts,
        seed ^ 0x1357_9bdf_2468_ace0,
        4,
    )
    .map_err(SimError::Oracle)?;

    let torn_tail_probes_rejected = probe_torn_tail_jsonl(
        temp.path(),
        &persistence.event_log_path(),
        &persistence.context_log_path(),
        &reopened_snap,
        &reopened_contexts,
    );
    ensure_oracle(torn_tail_probes_rejected == 2, "torn_tail_probes_rejected")?;

    let artifact_payloads_verified = verify_artifact_store_parity(temp.path(), seed)?;
    let hostile_artifact_probes_rejected = probe_hostile_artifact_store(temp.path())?;

    Ok(DurableArtifactHostileFsReport {
        seed: SimSeed(seed),
        disk_reopens: disk.disk_reopens,
        artifact_payloads_verified,
        torn_tail_probes_rejected,
        hostile_artifact_probes_rejected,
        confluence_trials_passed: conf.trials_passed,
    })
}

#[cfg(test)]
#[path = "../tests/unit/file_store_chaos.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/file_store_chaos.rs"]
mod proptests;
