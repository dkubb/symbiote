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
    ContextStoreSink, Coordinator, DeterministicEnv, EventLogSnapshot, EventLogStore,
    FileContextLog, FileEventLogStore, InMemoryEventLogStore, RuntimeError, SessionPersistence,
    TickKind, TickOutcome, load_context_store,
};
use symbiote_scheduler::{Capacity, CausalFifoRanker, SchedulerPolicy};

use crate::fault::{FaultProfile, Percent};
use crate::oracle::{
    OracleError, check_last_submission_ranked_prefix, check_step_invariants_with_contexts,
    check_store_parity, verify_replay_confluence_with_contexts,
};
use crate::rng::{SimRng, SimSeed};
use crate::scenario::{DemoScenario, EXPECTED_DEMO_CONTEXT, SimError};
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
>;

fn recover_from_disk(
    persistence: &SessionPersistence,
    worker: SimWorker,
    capacity: Capacity,
) -> Result<DiskCoordinator, SimError> {
    let event_store =
        persistence.open_event_log().map_err(|err| SimError::Runtime(RuntimeError::Store(err)))?;
    let (context_log, contexts) = persistence
        .open_context_log::<String>()
        .map_err(|err| SimError::Runtime(RuntimeError::Store(err)))?;
    let coord = Coordinator::recover_with_context_sink(
        event_store,
        DemoScenario::build_catalog(),
        worker,
        DeterministicEnv::new(),
        SchedulerPolicy::new(capacity, CausalFifoRanker),
        contexts,
        context_log,
    )
    .map_err(SimError::Runtime)?;
    check_step_invariants_with_contexts(&coord.view(), coord.contexts(), capacity)
        .map_err(SimError::Oracle)?;
    check_store_parity(&coord.view(), coord.store()).map_err(SimError::Oracle)?;
    Ok(coord)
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
    let ro = SessionPersistence::open_readonly(persistence.dir())
        .map_err(|err| SimError::Runtime(RuntimeError::Store(err)))?;
    let ro_snap = ro
        .load_readonly_event_log_snapshot()
        .map_err(|err| SimError::Runtime(RuntimeError::Store(err)))?;
    let ro_ctx = ro
        .load_readonly_contexts::<String>()
        .map_err(|err| SimError::Runtime(RuntimeError::Store(err)))?;
    if ro_snap.accepted.len() != expected_accepted_len
        || ExecutionState::replay_with_contexts(&ro_snap.accepted, &ro_ctx).is_err()
    {
        return Err(SimError::Oracle(OracleError::StoreSnapshotMismatch {
            detail: "readonly_live_observability",
        }));
    }
    Ok(())
}

fn run_disk_backed_demo(
    persistence: &SessionPersistence,
    seed: u64,
    profile: FaultProfile,
) -> Result<DiskRunResult, SimError> {
    let workflow =
        DemoScenario::build_workflow().ok_or(SimError::SessionDidNotComplete(TickKind::Idle))?;
    let capacity = Capacity::const_new::<4>();
    let event_store =
        persistence.open_event_log().map_err(|err| SimError::Runtime(RuntimeError::Store(err)))?;
    let (context_log, contexts) = persistence
        .open_context_log::<String>()
        .map_err(|err| SimError::Runtime(RuntimeError::Store(err)))?;
    let worker = DemoScenario::build_worker(SimSeed(seed), profile)
        .with_variable_latency(true)
        .with_hostile_report_pct(Percent::const_new::<25>());

    let mut coord = Coordinator::with_context_sink(
        event_store,
        DemoScenario::build_catalog(),
        worker,
        DeterministicEnv::new(),
        SchedulerPolicy::new(capacity, CausalFifoRanker),
        contexts,
        context_log,
    );
    let init = Context::try_new(vec!["goal".to_owned()]).unwrap_or_default();
    drop(
        coord
            .start_session(SessionId::const_new::<1>(), workflow, init, GuardTag::const_new::<1>())
            .map_err(SimError::Runtime)?,
    );
    check_step_invariants_with_contexts(&coord.view(), coord.contexts(), capacity)
        .map_err(SimError::Oracle)?;
    check_store_parity(&coord.view(), coord.store()).map_err(SimError::Oracle)?;

    let mut rng = SimRng::from_u64(seed ^ 0x517c_c1b7_2722_0a95);
    let mut ticks = 0usize;
    let mut disk_reopens = 0usize;
    let mut reports_refused = 0usize;

    while ticks < MAX_FS_TICKS {
        let outcome = coord.tick().map_err(SimError::Runtime)?;
        ticks += 1;
        check_step_invariants_with_contexts(&coord.view(), coord.contexts(), capacity)
            .map_err(SimError::Oracle)?;
        check_store_parity(&coord.view(), coord.store()).map_err(SimError::Oracle)?;

        if ticks % 16 == 1 {
            verify_readonly_live_observability(
                persistence,
                coord.view().event_log().accepted().len(),
            )?;
        }

        match outcome {
            TickOutcome::Completed(exit_tokens) => {
                let snapshot = coord
                    .store()
                    .load_snapshot()
                    .map_err(|err| SimError::Runtime(RuntimeError::Store(err)))?;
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
                return Ok(DiskRunResult {
                    ticks,
                    disk_reopens,
                    splices_admitted,
                    reports_refused,
                    snapshot,
                    contexts: final_contexts,
                    final_context_items,
                });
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

    Err(SimError::TickBudgetExceeded { limit: MAX_FS_TICKS })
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
            check_step_invariants_with_contexts(&coord.view(), coord.contexts(), capacity)
                .map_err(SimError::Oracle)?;
            check_store_parity(&coord.view(), coord.store()).map_err(SimError::Oracle)?;
        }
        Fact::RetryEvidenceRecorded { job, .. }
            if coord.view().job(job).is_some_and(|rec| !rec.cancel_requested) =>
        {
            let retried = coord.retry_job(job, accepted.id()).map_err(SimError::Runtime)?;
            if let Fact::JobRetried { superseded, .. } = retried.payload() {
                coord.worker_mut().notify_job_retried(*superseded);
            }
            check_step_invariants_with_contexts(&coord.view(), coord.contexts(), capacity)
                .map_err(SimError::Oracle)?;
            check_store_parity(&coord.view(), coord.store()).map_err(SimError::Oracle)?;
        }
        _ => {}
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
    let init = Context::try_new(vec!["goal".to_owned()]).unwrap_or_default();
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
                let snap = coord
                    .store()
                    .load_snapshot()
                    .map_err(|err| SimError::Runtime(RuntimeError::Store(err)))?;
                return Ok((snap, coord.contexts().clone()));
            }
            TickOutcome::Progressed(accepted) => match accepted.payload().clone() {
                Fact::JobRunning { job, .. }
                    if rng.chance_percent(profile.cancel_race_pct.as_u8()) =>
                {
                    drop(coord.request_cancel(job).map_err(SimError::Runtime)?);
                }
                Fact::RetryEvidenceRecorded { job, .. }
                    if coord.view().job(job).is_some_and(|rec| !rec.cancel_requested) =>
                {
                    let retried = coord.retry_job(job, accepted.id()).map_err(SimError::Runtime)?;
                    if let Fact::JobRetried { superseded, .. } = retried.payload() {
                        coord.worker_mut().notify_job_retried(*superseded);
                    }
                }
                _ => {}
            },
            TickOutcome::ReportRefused { .. } => {}
            TickOutcome::Blocked { .. } => {
                let _ = coord.worker_mut().step_delivery();
            }
            other => return Err(SimError::SessionDidNotComplete(other.kind())),
        }
        if reopens < MAX_FS_REOPENS && rng.chance_percent(profile.crash_recover_pct.as_u8()) {
            let store = coord.store().clone();
            let worker_state = coord.worker().clone();
            let contexts = coord.contexts().clone();
            drop(coord);
            coord = Coordinator::recover(
                store,
                DemoScenario::build_catalog(),
                worker_state,
                DeterministicEnv::new(),
                SchedulerPolicy::new(capacity, CausalFifoRanker),
                contexts,
            )
            .map_err(SimError::Runtime)?;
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

fn probe_event_log_corruptions(base_dir: &Path, good_event_log: &Path) -> usize {
    let mut rejected = 0usize;

    // Valid wire control must open cleanly before any single-field mutation is tested.
    let valid_rejected =
        "{\"kind\":\"rejected\",\"id\":{\"producer\":2,\"seq\":99999},\"reason\":\"x\"}\n";
    let control_dir = base_dir.join("ev-control");
    if fs::create_dir_all(&control_dir).is_ok() {
        let target = control_dir.join(symbiote_runtime::EVENT_LOG_FILE_NAME);
        drop(fs::copy(good_event_log, &target));
        if !append_raw_bytes(&target, valid_rejected.as_bytes())
            || FileEventLogStore::open(&control_dir).is_err()
        {
            return 0;
        }
    }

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
    for (name, suffix, expected_err) in &event_corruptions {
        let dir = base_dir.join(name);
        if fs::create_dir_all(&dir).is_ok() {
            let target = dir.join(symbiote_runtime::EVENT_LOG_FILE_NAME);
            drop(fs::copy(good_event_log, &target));
            if append_raw_bytes(&target, suffix.as_bytes())
                && err_contains(&FileEventLogStore::open(&dir), expected_err)
            {
                rejected += 1;
            }
        }
    }
    rejected
}

fn probe_context_and_snapshot_corruptions(base_dir: &Path, good_ctx_log: &Path) -> usize {
    let mut rejected = 0usize;

    // Valid context log wire control must open cleanly before single-field mutations.
    let valid_entry = "{\"kind\":\"entry\",\"id\":9050,\"context\":[\"ctrl\"]}\n";
    let valid_wm = "{\"kind\":\"watermark\",\"next_id\":9051}\n";
    let ctrl_dir = base_dir.join("ctx-control");
    if fs::create_dir_all(&ctrl_dir).is_ok() {
        let target = ctrl_dir.join(symbiote_runtime::CONTEXT_LOG_FILE_NAME);
        drop(fs::copy(good_ctx_log, &target));
        if !append_raw_bytes(&target, format!("{valid_entry}{valid_wm}").as_bytes())
            || FileContextLog::<String>::open(&ctrl_dir).is_err()
        {
            return 0;
        }
    }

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
    for (name, suffix, expected_err) in &ctx_corruptions {
        let dir = base_dir.join(name);
        if fs::create_dir_all(&dir).is_ok() {
            let target = dir.join(symbiote_runtime::CONTEXT_LOG_FILE_NAME);
            drop(fs::copy(good_ctx_log, &target));
            if append_raw_bytes(&target, suffix.as_bytes())
                && err_contains(&FileContextLog::<String>::open(&dir), expected_err)
            {
                rejected += 1;
            }
        }
    }

    // Valid contexts.json wire control must load cleanly before single-field mutations.
    let valid_snap = "{\"next_id\":3,\"entries\":[{\"id\":1,\"context\":[\"a\"]},{\"id\":2,\"context\":[\"b\"]}]}";
    let ctrl_snap = base_dir.join("snap-control.json");
    if fs::write(&ctrl_snap, valid_snap.as_bytes()).is_err()
        || load_context_store::<String>(&ctrl_snap).is_err()
    {
        return 0;
    }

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
    for (file_name, body, expected_err) in &snap_corruptions {
        let path = base_dir.join(file_name);
        if fs::write(&path, body.as_bytes()).is_ok()
            && err_contains(&load_context_store::<String>(&path), expected_err)
        {
            rejected += 1;
        }
    }
    rejected
}

fn probe_disk_corruptions(base_dir: &Path, good_event_log: &Path, good_ctx_log: &Path) -> usize {
    let mut rejected = 0usize;

    // 1. Exclusive OS lock contention on both FileEventLogStore and FileContextLog.
    if let Ok(held_ev) = FileEventLogStore::open(base_dir) {
        if err_contains(&FileEventLogStore::open(base_dir), "exclusive lock") {
            rejected += 1;
        }
        drop(held_ev);
    }
    if let Ok((mut held_ctx, _)) = FileContextLog::<String>::open(base_dir) {
        if err_contains(&FileContextLog::<String>::open(base_dir), "exclusive lock") {
            rejected += 1;
        }
        // Valid watermark persistence round-trip on live FileContextLog.
        if held_ctx.persist_watermark(Some(ContextId::const_new::<9999>())).is_ok() {
            rejected += 1;
        }
        drop(held_ctx);
    }

    rejected += probe_event_log_corruptions(base_dir, good_event_log);
    rejected += probe_context_and_snapshot_corruptions(base_dir, good_ctx_log);
    rejected += probe_event_log_tamper_and_duplicates(base_dir, good_event_log);
    rejected += probe_readonly_and_context_bijection(base_dir, good_event_log, good_ctx_log);
    rejected
}

fn probe_readonly_and_context_bijection(
    base_dir: &Path,
    good_event_log: &Path,
    good_ctx_log: &Path,
) -> usize {
    let mut verified = 0usize;

    // 8. Lock-free read-only reports torn trailing lines and writable open safely auto-truncates them.
    let ev_torn_dir = base_dir.join("ev-torn");
    if fs::create_dir_all(&ev_torn_dir).is_ok() {
        let target = ev_torn_dir.join(symbiote_runtime::EVENT_LOG_FILE_NAME);
        drop(fs::copy(good_event_log, &target));
        let clean_len = fs::metadata(&target).map_or(0, |m| m.len());
        if append_raw_bytes(
            &target,
            b"{\"kind\":\"rejected\",\"id\":{\"producer\":2,\"seq\":99999}",
        ) && FileEventLogStore::load_snapshot_readonly_with_health(&ev_torn_dir)
            .is_ok_and(|(_, health)| health.is_torn())
            && FileEventLogStore::open(&ev_torn_dir).is_ok()
            && fs::metadata(&target).map(|m| m.len()).ok() == Some(clean_len)
        {
            verified += 1;
        }
    }
    let ctx_torn_dir = base_dir.join("ctx-torn");
    if fs::create_dir_all(&ctx_torn_dir).is_ok() {
        let target = ctx_torn_dir.join(symbiote_runtime::CONTEXT_LOG_FILE_NAME);
        drop(fs::copy(good_ctx_log, &target));
        let clean_len = fs::metadata(&target).map_or(0, |m| m.len());
        if append_raw_bytes(&target, b"{\"kind\":\"entry\",\"id\":9000")
            && FileContextLog::<String>::load_readonly_with_health(&ctx_torn_dir)
                .is_ok_and(|(_, health)| health.is_torn())
            && FileContextLog::<String>::open(&ctx_torn_dir).is_ok()
            && fs::metadata(&target).map(|m| m.len()).ok() == Some(clean_len)
        {
            verified += 1;
        }
    }
    if SessionPersistence::open_readonly(base_dir.join("missing-dir-does-not-exist")).is_err() {
        verified += 1;
    }

    // 9. Stale watermark clamps upward safely on reopen without failing.
    let wm_dir = base_dir.join("ctx-wm-clamp");
    if fs::create_dir_all(&wm_dir).is_ok() {
        let target = wm_dir.join(symbiote_runtime::CONTEXT_LOG_FILE_NAME);
        drop(fs::copy(good_ctx_log, &target));
        let suffix = b"{\"kind\":\"entry\",\"id\":9200,\"context\":[\"wm-x\"]}\n{\"kind\":\"watermark\",\"next_id\":1}\n";
        if append_raw_bytes(&target, suffix)
            && let Ok((log, store)) = FileContextLog::<String>::open(&wm_dir)
            && store.next_id() == Some(ContextId::const_new::<9201>())
            && log.dir() == wm_dir
            && log.path() == target
            && !log.is_empty()
            && !log.is_poisoned()
            && log.len() == store.len()
        {
            verified += 1;
        }
    }

    // 10. Live FileContextLog write-side bijection rejects duplicate IDs and duplicate values.
    let bio_dir = base_dir.join("ctx-write-bijection");
    if fs::create_dir_all(&bio_dir).is_ok() {
        let target = bio_dir.join(symbiote_runtime::CONTEXT_LOG_FILE_NAME);
        drop(fs::copy(good_ctx_log, &target));
        if let Ok((mut log, store)) = FileContextLog::<String>::open(&bio_dir)
            && let Some((existing_id, existing_ctx)) = store.entries().first().cloned()
            && let Ok(fresh_ctx) = Context::try_new(vec!["fresh-unique-val".to_owned()])
        {
            if err_contains(&log.persist_context(existing_id, &fresh_ctx), "already persisted") {
                verified += 1;
            }
            if err_contains(
                &log.persist_context(ContextId::const_new::<9500>(), &existing_ctx),
                "duplicate context value",
            ) {
                verified += 1;
            }
        }
    }

    verified
}

fn probe_event_log_tamper_and_duplicates(base_dir: &Path, good_event_log: &Path) -> usize {
    let mut rejected = 0usize;

    // 5. Empty-path rejection probes.
    let empty_path = Path::new("");
    if err_contains(&FileEventLogStore::open(empty_path), "must not be empty") {
        rejected += 1;
    }
    if err_contains(&FileContextLog::<String>::open(empty_path), "must not be empty") {
        rejected += 1;
    }
    if err_contains(&SessionPersistence::open(empty_path), "must not be empty") {
        rejected += 1;
    }

    // 6. Accepted-event JSONL tampering: duplicate accepted ID and causal depth mismatch.
    if let Ok(raw_log) = fs::read_to_string(good_event_log)
        && let Some(first_line) = raw_log.lines().next()
    {
        let dup_dir = base_dir.join("ev-dup-accepted");
        if fs::create_dir_all(&dup_dir).is_ok() {
            let target = dup_dir.join(symbiote_runtime::EVENT_LOG_FILE_NAME);
            let body = format!("{first_line}\n{first_line}\n");
            if fs::write(&target, body.as_bytes()).is_ok()
                && err_contains(&FileEventLogStore::open(&dup_dir), "duplicate event id")
            {
                rejected += 1;
            }
        }
        let depth_dir = base_dir.join("ev-bad-depth");
        if fs::create_dir_all(&depth_dir).is_ok() {
            let target = depth_dir.join(symbiote_runtime::EVENT_LOG_FILE_NAME);
            let tampered = first_line.replacen("\"depth\":0", "\"depth\":9", 1);
            let body = format!("{tampered}\n");
            if tampered != first_line
                && fs::write(&target, body.as_bytes()).is_ok()
                && err_contains(&FileEventLogStore::open(&depth_dir), "causal depth mismatch")
            {
                rejected += 1;
            }
        }
    }

    // 7. Live duplicate-id / idempotent-rejection checks and accessors on a copied store.
    let live_probe_dir = base_dir.join("ev-live-probe");
    if fs::create_dir_all(&live_probe_dir).is_ok() {
        let target = live_probe_dir.join(symbiote_runtime::EVENT_LOG_FILE_NAME);
        drop(fs::copy(good_event_log, &target));
        if let Ok(mut store) = FileEventLogStore::open(&live_probe_dir) {
            let accessors_ok = store.dir() == live_probe_dir
                && store.path() == target
                && !store.is_empty()
                && !store.is_poisoned()
                && !store.accepted().is_empty();
            let _ = store.rejected_reasons().len();
            if accessors_ok && let Some(first_ev) = store.accepted().first().cloned() {
                if matches!(
                    store.persist_accepted(&first_ev),
                    Err(symbiote_runtime::StoreError::DuplicateEvent(_))
                ) {
                    rejected += 1;
                }
                if matches!(
                    store.persist_rejected(first_ev.id(), "dup-against-accepted"),
                    Err(symbiote_runtime::StoreError::DuplicateEvent(_))
                ) {
                    rejected += 1;
                }
                if let Ok(rej_id) = symbiote_event_log::EventId::try_new(9, 7777)
                    && store.persist_rejected(rej_id, "first").is_ok()
                    && store.persist_rejected(rej_id, "second-idempotent").is_ok()
                {
                    rejected += 1;
                }
            }
        }
    }

    rejected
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
    let persistence = SessionPersistence::open(&live_dir)
        .map_err(|err| SimError::Runtime(RuntimeError::Store(err)))?;
    // Verify clean open on empty contexts.json returns empty store.
    let empty_snap = persistence
        .load_contexts::<String>()
        .map_err(|err| SimError::Runtime(RuntimeError::Store(err)))?;
    if !empty_snap.is_empty() {
        return Err(SimError::Oracle(OracleError::StateMismatch { field: "empty_contexts_json" }));
    }

    let disk = run_disk_backed_demo(&persistence, seed, profile)?;
    let expected_ctx: Vec<String> = EXPECTED_DEMO_CONTEXT.iter().map(|s| (*s).to_owned()).collect();
    if disk.final_context_items != expected_ctx || disk.splices_admitted != 2 {
        return Err(SimError::Oracle(OracleError::StateMismatch { field: "disk_demo_context" }));
    }

    // Reopen from disk after completion and verify exact snapshot + ContextStore restoration.
    let reopened_store =
        persistence.open_event_log().map_err(|err| SimError::Runtime(RuntimeError::Store(err)))?;
    let reopened_snap = reopened_store
        .load_snapshot()
        .map_err(|err| SimError::Runtime(RuntimeError::Store(err)))?;
    let (reopened_ctx_log, reopened_contexts) = persistence
        .open_context_log::<String>()
        .map_err(|err| SimError::Runtime(RuntimeError::Store(err)))?;
    if reopened_snap != disk.snapshot || reopened_contexts.entries() != disk.contexts.entries() {
        return Err(SimError::Oracle(OracleError::StoreSnapshotMismatch { detail: "disk_reopen" }));
    }
    drop(reopened_store);
    drop(reopened_ctx_log);

    // Atomic contexts.json snapshot round-trip via SessionPersistence.
    persistence
        .save_contexts(&disk.contexts)
        .map_err(|err| SimError::Runtime(RuntimeError::Store(err)))?;
    let loaded_contexts = persistence
        .load_contexts::<String>()
        .map_err(|err| SimError::Runtime(RuntimeError::Store(err)))?;
    if loaded_contexts.entries() != disk.contexts.entries() {
        return Err(SimError::Oracle(OracleError::StateMismatch {
            field: "contexts_json_round_trip",
        }));
    }

    // Exact parity against InMemoryEventLogStore twin.
    let (mem_snap, mem_contexts) = run_in_memory_twin(seed, profile)?;
    if mem_snap != disk.snapshot || mem_contexts.entries() != disk.contexts.entries() {
        return Err(SimError::Oracle(OracleError::StoreSnapshotMismatch {
            detail: "disk_vs_memory_parity",
        }));
    }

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

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    use symbiote_runtime::SessionPersistence;

    use super::{
        MAX_TEMP_DIR_ATTEMPTS, TEMP_DIR_SEQ, TempSessionDir, run_file_store_chaos,
        run_file_store_chaos_in,
    };
    use crate::fault::FaultProfile;
    use crate::scenario::EXPECTED_DEMO_CONTEXT;

    mod run_file_store_chaos {
        use super::*;

        #[test]
        fn preserves_preexisting_marker_on_collision_for_normal_and_early_error_paths() {
            let sandbox = TempSessionDir::create_in(
                &std::env::temp_dir(),
                "collision-sandbox",
                0,
                &TEMP_DIR_SEQ,
                MAX_TEMP_DIR_ATTEMPTS,
            );
            assert!(sandbox.is_ok(), "failed to create test sandbox: {:?}", sandbox.as_ref().err());
            let Ok(sandbox) = sandbox else {
                return;
            };
            let pid = std::process::id();

            // 1. Normal completion: pre-existing colliding candidate and sentinel survive;
            //    the exclusively created retry sibling is cleaned up on drop.
            let seed_ok = 7_u64;
            let existing_ok =
                sandbox.path().join(format!("symbiote-sim-fs-chaos-{pid}-{seed_ok}-0"));
            let marker_ok = existing_ok.join("preexisting.txt");
            let created_ok =
                sandbox.path().join(format!("symbiote-sim-fs-chaos-{pid}-{seed_ok}-1"));
            assert!(fs::create_dir(&existing_ok).is_ok());
            assert!(fs::write(&marker_ok, b"older work").is_ok());
            let counter_ok = AtomicU64::new(0);
            let res_ok = run_file_store_chaos_in(
                sandbox.path(),
                seed_ok,
                FaultProfile::chaos(),
                &counter_ok,
                MAX_TEMP_DIR_ATTEMPTS,
            );
            assert!(res_ok.is_ok(), "chaos run should retry past collision: {res_ok:?}");
            assert!(existing_ok.exists(), "colliding pre-existing dir must survive normal exit");
            assert_eq!(fs::read_to_string(&marker_ok).ok().as_deref(), Some("older work"));
            assert!(!created_ok.exists(), "exclusively created retry dir must be cleaned up");

            // 2. Early-error startup path (retry exhaustion on collision with blocking `live` file):
            //    Drop is never armed, error is returned, and colliding sentinel survives.
            let seed_err = 9_u64;
            let existing_err =
                sandbox.path().join(format!("symbiote-sim-fs-chaos-{pid}-{seed_err}-0"));
            let marker_err = existing_err.join("preexisting.txt");
            assert!(fs::create_dir(&existing_err).is_ok());
            assert!(fs::write(&marker_err, b"early error owner").is_ok());
            assert!(fs::write(existing_err.join("live"), b"blocking file").is_ok());
            let counter_exhaust = AtomicU64::new(0);
            let res_exhaust = run_file_store_chaos_in(
                sandbox.path(),
                seed_err,
                FaultProfile::chaos(),
                &counter_exhaust,
                1,
            );
            assert!(res_exhaust.is_err(), "exhausted retry budget must fail closed");
            assert!(existing_err.exists(), "colliding dir must survive exhausted retry error");
            assert_eq!(fs::read_to_string(&marker_err).ok().as_deref(), Some("early error owner"));

            // 3. Early-error startup path after skipping collision to an exclusively owned leaf:
            //    only the owned leaf is cleaned up while the colliding sentinel survives.
            let counter_early = AtomicU64::new(0);
            let owned = TempSessionDir::create_in(
                sandbox.path(),
                "fs-chaos",
                seed_err,
                &counter_early,
                MAX_TEMP_DIR_ATTEMPTS,
            );
            assert!(owned.is_ok(), "expected exclusive retry dir: {:?}", owned.as_ref().err());
            if let Ok(temp) = owned {
                let owned_path = temp.path().to_path_buf();
                assert_ne!(owned_path, existing_err);
                let live_blocker = owned_path.join("live");
                assert!(fs::write(&live_blocker, b"ordinary file").is_ok());
                assert!(SessionPersistence::open(&live_blocker).is_err());
                drop(temp);
                assert!(!owned_path.exists(), "owned dir must be cleaned up after early error");
            }
            assert!(existing_err.exists(), "colliding dir must survive sibling early error");
            assert_eq!(fs::read_to_string(&marker_err).ok().as_deref(), Some("early error owner"));

            // 4. Non-AlreadyExists creation error (base path is an ordinary file):
            //    fails closed on attempt 1 without exhausting retries, arming Drop,
            //    or deleting the blocking file.
            let not_a_dir = sandbox.path().join("not-a-dir");
            assert!(fs::write(&not_a_dir, b"file-marker").is_ok());
            let counter_bad_base = AtomicU64::new(0);
            let res_bad_base = run_file_store_chaos_in(
                &not_a_dir,
                11,
                FaultProfile::chaos(),
                &counter_bad_base,
                MAX_TEMP_DIR_ATTEMPTS,
            );
            assert!(res_bad_base.is_err(), "non-directory base must fail closed");
            assert_eq!(
                counter_bad_base.load(Ordering::Relaxed),
                1,
                "non-AlreadyExists base error must fail on attempt 1 rather than exhausting retries"
            );
            assert_eq!(fs::read_to_string(&not_a_dir).ok().as_deref(), Some("file-marker"));
        }

        #[test]
        fn survives_mid_flight_disk_reopens_matches_memory_and_rejects_all_corruptions() {
            let expected: Vec<String> =
                EXPECTED_DEMO_CONTEXT.iter().map(|s| (*s).to_owned()).collect();
            let mut total_reopens = 0usize;
            let mut total_refused = 0usize;

            for seed in 1u64..=12 {
                let res = run_file_store_chaos(seed, FaultProfile::chaos());
                assert!(res.is_ok(), "file store chaos seed {seed} failed: {res:?}");
                if let Ok(rep) = res {
                    assert!(rep.in_memory_parity_verified);
                    assert!(rep.contexts_snapshot_round_trip_verified);
                    assert_eq!(rep.splices_admitted, 2);
                    assert_eq!(rep.corruption_probes_rejected, 29);
                    assert_eq!(rep.confluence_trials_passed, 8);
                    assert_eq!(rep.final_context_items, expected);
                    total_reopens += rep.disk_reopens;
                    total_refused += rep.reports_refused;
                }
            }

            assert!(total_reopens > 0, "expected mid-flight disk reopens");
            assert!(total_refused > 0, "expected hostile reports persisted as rejected lines");
        }
    }
}

#[cfg(test)]
mod proptests {
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    use proptest::prelude::*;

    use super::{
        MAX_TEMP_DIR_ATTEMPTS, TEMP_DIR_SEQ, TempSessionDir, run_file_store_chaos,
        run_file_store_chaos_in,
    };
    use crate::fault::FaultProfile;

    mod run_file_store_chaos {
        use super::*;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(8))]

            #[test]
            fn reproduces_identical_disk_report_and_memory_parity_for_any_seed(seed in any::<u64>()) {
                let first = run_file_store_chaos(seed, FaultProfile::chaos());
                let second = run_file_store_chaos(seed, FaultProfile::chaos());
                prop_assert_eq!(&first, &second);
                prop_assert!(first.is_ok(), "seed {seed} failed: {first:?}");
            }

            #[test]
            fn skips_colliding_preexisting_dir_without_deleting_marker_for_any_seed(seed in any::<u64>()) {
                let sandbox = TempSessionDir::create_in(
                    &std::env::temp_dir(),
                    "prop-collision",
                    seed,
                    &TEMP_DIR_SEQ,
                    MAX_TEMP_DIR_ATTEMPTS,
                );
                prop_assert!(sandbox.is_ok());
                if let Ok(sandbox) = sandbox {
                    let pid = std::process::id();
                    let colliding =
                        sandbox.path().join(format!("symbiote-sim-fs-chaos-{pid}-{seed}-0"));
                    let marker = colliding.join("sentinel.txt");
                    prop_assert!(fs::create_dir(&colliding).is_ok());
                    prop_assert!(fs::write(&marker, b"keep").is_ok());

                    let exhausted = run_file_store_chaos_in(
                        sandbox.path(),
                        seed,
                        FaultProfile::chaos(),
                        &AtomicU64::new(0),
                        1,
                    );
                    prop_assert!(exhausted.is_err());
                    prop_assert!(marker.exists());

                    let ok_run = run_file_store_chaos_in(
                        sandbox.path(),
                        seed,
                        FaultProfile::chaos(),
                        &AtomicU64::new(0),
                        MAX_TEMP_DIR_ATTEMPTS,
                    );
                    prop_assert!(ok_run.is_ok());
                    let marker_text = fs::read_to_string(&marker).ok();
                    prop_assert_eq!(marker_text.as_deref(), Some("keep"));

                    let file_base = sandbox.path().join("blocker");
                    prop_assert!(fs::write(&file_base, b"x").is_ok());
                    let bad_base_counter = AtomicU64::new(0);
                    let bad_base = run_file_store_chaos_in(
                        &file_base,
                        seed,
                        FaultProfile::chaos(),
                        &bad_base_counter,
                        MAX_TEMP_DIR_ATTEMPTS,
                    );
                    prop_assert!(bad_base.is_err());
                    prop_assert_eq!(bad_base_counter.load(Ordering::Relaxed), 1);
                    prop_assert!(file_base.exists());
                }
            }
        }
    }
}
