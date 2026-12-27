//! Generated worlds on durable `FileEventLogStore` + `DurableContextStore`.
//!
//! 1. Drives generated worlds on disk via `Coordinator::with_durable_contexts`,
//!    mid-flight `recover_with_durable_contexts` reopens, and periodic readonly
//!    snapshot/context observability checks, asserting exact parity with an
//!    `InMemoryEventLogStore` twin.
//! 2. Crash-state prefix probes: orphan accepted events refused on fresh stores,
//!    line-boundary `event_log.jsonl` prefixes with full `contexts.jsonl`
//!    recovering cleanly under an amnesiac worker, and truncated `contexts.jsonl`
//!    prefixes failing closed via `try_recover_with_durable_contexts` while
//!    returning the busy worker bit-for-bit intact.
//! 3. Rejected-event caps (`MAX_REJECTED_EVENTS`, `MAX_REJECTED_REASON_TOTAL_BYTES`)
//!    and `save_contexts` rename failures leaving zero temp files behind.

use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use symbiote_context::{Context, ContextStore};
use symbiote_event_log::EventId;
use symbiote_kernel::{ExecutionState, Fact, SessionId};
use symbiote_petri::GuardTag;
use symbiote_runtime::{
    ContextStoreSink, Coordinator, DeterministicEnv, EventLogStore, FileContextLog,
    FileEventLogStore, InMemoryEventLogStore, MAX_REJECTED_EVENTS, MAX_REJECTED_REASON_TOTAL_BYTES,
    RuntimeError, SessionPersistence, StoreError, StoreIoErrorKind, StoreIoOp, TickOutcome,
};
use symbiote_scheduler::{CausalFifoRanker, SchedulerPolicy};
use symbiote_sim::{
    FaultProfile, GeneratedWorld, OracleError, Percent, SimError, SimRng, SimSeed, SimWorker,
    check_step_invariants_with_contexts, check_store_parity, generate_world,
};

static SCRATCH_SEQ: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str, seed: u64) -> Result<Self, SimError> {
        let pid = std::process::id();
        let seq = SCRATCH_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("symbiote-sim-durable-{tag}-{seed}-{pid}-{seq}"));
        fs::create_dir_all(&dir).map_err(|e| io_err(StoreIoOp::CreateDirectory, &e))?;
        Ok(Self(dir))
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        drop(fs::remove_dir_all(&self.0));
    }
}

fn io_err(op: StoreIoOp, err: &std::io::Error) -> SimError {
    SimError::Runtime(RuntimeError::Store(StoreError::Io {
        op,
        kind: StoreIoErrorKind::from_io_error_kind(err.kind()),
    }))
}

const fn mismatch(field: &'static str) -> SimError {
    SimError::Oracle(OracleError::StateMismatch { field })
}

fn rt<T>(r: Result<T, StoreError>) -> Result<T, SimError> {
    r.map_err(|e| SimError::Runtime(RuntimeError::Store(e)))
}

fn build_worker(world: &GeneratedWorld, seed: u64, profile: FaultProfile) -> SimWorker {
    let mut worker = SimWorker::new(SimSeed(seed), profile)
        .with_variable_latency(world.variable_latency)
        .with_hostile_report_pct(world.hostile_report_pct);
    for (&cap, behavior) in &world.behaviors {
        let _prev = worker.register_capability(cap, behavior.clone());
    }
    for (cap, marker, tag) in &world.context_outcomes {
        let _prev = worker.register_context_outcome(*cap, marker.clone(), *tag);
    }
    for (cap, exp) in &world.scope_expansions {
        let _prev = worker.register_scope_expansion(*cap, exp.clone());
    }
    worker
}

fn drive_step<S, C>(
    coord: &mut Coordinator<
        String,
        S,
        symbiote_atlas::InMemoryPatternCatalog<symbiote_kernel::CapabilityId, GuardTag>,
        SimWorker,
        DeterministicEnv,
        CausalFifoRanker,
        C,
    >,
    capacity: symbiote_scheduler::Capacity,
) -> Result<Option<Vec<String>>, SimError>
where
    S: EventLogStore,
    C: ContextStoreSink<String>,
{
    let outcome = coord.tick().map_err(SimError::Runtime)?;
    check_step_invariants_with_contexts(&coord.view(), coord.contexts(), capacity)
        .map_err(SimError::Oracle)?;
    check_store_parity(&coord.view(), coord.store()).map_err(SimError::Oracle)?;
    match outcome {
        TickOutcome::Completed(exit) => Ok(Some(
            exit.first()
                .and_then(|t| coord.contexts().get(*t.data()))
                .map_or_default(|c| c.items().to_vec()),
        )),
        TickOutcome::Progressed(accepted) => {
            if let Fact::RetryEvidenceRecorded { job, .. } = accepted.payload() {
                let retried = coord.retry_job(*job, accepted.id()).map_err(SimError::Runtime)?;
                if let Fact::JobRetried { superseded, .. } = retried.payload() {
                    coord.worker_mut().notify_job_retried(*superseded);
                }
            }
            Ok(None)
        }
        TickOutcome::Blocked(_) => {
            let _delivered = coord.worker_mut().step_delivery();
            Ok(None)
        }
        TickOutcome::ReportRefused { .. } => Ok(None),
        TickOutcome::Stuck(_) | TickOutcome::Idle | TickOutcome::ReportDropped { .. } => {
            Err(SimError::SessionDidNotComplete(outcome.kind()))
        }
    }
}

struct MemoryRun {
    items: Vec<String>,
    busy: Option<SimWorker>,
}

fn run_world_in_memory(world: &GeneratedWorld, worker: SimWorker) -> Result<MemoryRun, SimError> {
    let mut coord = Coordinator::new(
        InMemoryEventLogStore::new(),
        world.catalog.clone(),
        worker,
        DeterministicEnv::new(),
        SchedulerPolicy::new(world.capacity, CausalFifoRanker),
        ContextStore::new(),
    );
    let init = Context::try_new(vec!["gen-root".to_owned()]).unwrap_or_default();
    drop(
        coord
            .start_session(
                SessionId::const_new::<1>(),
                world.workflow.clone(),
                init,
                GuardTag::const_new::<1>(),
            )
            .map_err(SimError::Runtime)?,
    );
    let mut busy = None;
    for _ in 0..4096 {
        if busy.is_none() && coord.view().admission_count() > 0 && coord.worker().has_pending_work()
        {
            busy = Some(coord.worker().clone());
        }
        if let Some(items) = drive_step(&mut coord, world.capacity)? {
            return Ok(MemoryRun { items, busy });
        }
    }
    Err(SimError::TickBudgetExceeded { limit: 4096 })
}

fn run_on_disk(
    world: &GeneratedWorld,
    seed: u64,
    profile: FaultProfile,
    dir: &Path,
    rng: &mut SimRng,
) -> Result<(Vec<String>, usize), SimError> {
    let persistence = rt(SessionPersistence::open(dir))?;
    let mut coord = Coordinator::with_durable_contexts(
        rt(persistence.open_event_log())?,
        world.catalog.clone(),
        build_worker(world, seed, profile),
        DeterministicEnv::new(),
        SchedulerPolicy::new(world.capacity, CausalFifoRanker),
        rt(persistence.open_durable_context_store::<String>())?,
    );
    let init = Context::try_new(vec!["gen-root".to_owned()]).unwrap_or_default();
    drop(
        coord
            .start_session(
                SessionId::const_new::<1>(),
                world.workflow.clone(),
                init,
                GuardTag::const_new::<1>(),
            )
            .map_err(SimError::Runtime)?,
    );
    let mut reopens = 0usize;
    for tick in 0..4096usize {
        if let Some(items) = drive_step(&mut coord, world.capacity)? {
            drop(coord);
            return Ok((items, reopens));
        }
        if tick % 32 == 7 {
            let ro = rt(FileEventLogStore::load_snapshot_readonly(dir))?;
            let ro_ctx = rt(FileContextLog::<String>::load_readonly(dir))?;
            if ro.accepted.as_slice() != coord.view().event_log().accepted()
                || ExecutionState::replay_with_contexts(&ro.accepted, &ro_ctx).is_err()
            {
                return Err(mismatch("durable_readonly_observability"));
            }
        }
        if reopens < 4 && rng.chance_percent(profile.crash_recover_pct.as_u8().max(10)) {
            let worker = coord.worker().clone();
            drop(coord);
            coord = Coordinator::recover_with_durable_contexts(
                rt(persistence.open_event_log())?,
                world.catalog.clone(),
                worker,
                DeterministicEnv::new(),
                SchedulerPolicy::new(world.capacity, CausalFifoRanker),
                rt(persistence.open_durable_context_store::<String>())?,
            )
            .map_err(SimError::Runtime)?;
            check_step_invariants_with_contexts(&coord.view(), coord.contexts(), world.capacity)
                .map_err(SimError::Oracle)?;
            reopens += 1;
        }
    }
    Err(SimError::TickBudgetExceeded { limit: 4096 })
}

fn copy_dir(src: &Path, dst: &Path) -> Result<(), SimError> {
    fs::create_dir_all(dst).map_err(|e| io_err(StoreIoOp::CreateDirectory, &e))?;
    for entry in fs::read_dir(src).map_err(|e| io_err(StoreIoOp::ReadDirectory, &e))?.flatten() {
        if entry.path().is_file() {
            let _bytes = fs::copy(entry.path(), dst.join(entry.file_name()))
                .map_err(|e| io_err(StoreIoOp::WriteFile, &e))?;
        }
    }
    Ok(())
}

fn line_offsets(bytes: &[u8]) -> Vec<usize> {
    bytes.iter().enumerate().filter(|(_, b)| **b == b'\n').map(|(i, _)| i + 1).collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct DurableWorldReport {
    reopens: usize,
    prefix_recoveries: usize,
    ctx_cut_refused: usize,
    ctx_cut_recovered: usize,
    cap_refusals: usize,
    orphan_accepted: usize,
}

fn probe_orphan_event(dir: &Path, seed: u64, obs: &mut DurableWorldReport) -> Result<(), SimError> {
    let snap = rt(FileEventLogStore::load_snapshot_readonly(dir))?;
    if let Some(orphan) = snap.accepted.get(1) {
        let fresh = TempDir::new("orphan", seed)?;
        let mut store = rt(FileEventLogStore::open(&fresh.0))?;
        if store.persist_accepted(orphan).is_ok() {
            obs.orphan_accepted += 1;
        } else if store.persist_accepted(&snap.accepted[0]).is_err() {
            return Err(mismatch("store_unusable_after_orphan_refusal"));
        }
    }
    Ok(())
}

fn probe_event_prefix(
    world: &GeneratedWorld,
    seed: u64,
    trial: u64,
    dir: &Path,
    ev: &[u8],
    cut: usize,
    obs: &mut DurableWorldReport,
) -> Result<(), SimError> {
    let probe = TempDir::new("prefix", seed ^ trial)?;
    copy_dir(dir, &probe.0)?;
    fs::write(probe.0.join("event_log.jsonl"), &ev[..cut])
        .map_err(|e| io_err(StoreIoOp::WriteFile, &e))?;
    let persistence = rt(SessionPersistence::open(&probe.0))?;
    let fresh = build_worker(world, seed ^ 0x5eed ^ trial, FaultProfile::clean());
    let mut coord = Coordinator::recover_with_durable_contexts(
        rt(persistence.open_event_log())?,
        world.catalog.clone(),
        fresh,
        DeterministicEnv::new(),
        SchedulerPolicy::new(world.capacity, CausalFifoRanker),
        rt(persistence.open_durable_context_store::<String>())?,
    )
    .map_err(SimError::Runtime)?;
    check_step_invariants_with_contexts(&coord.view(), coord.contexts(), world.capacity)
        .map_err(SimError::Oracle)?;
    for _ in 0..8 {
        match coord.tick().map_err(SimError::Runtime)? {
            TickOutcome::Completed(_) | TickOutcome::Stuck(_) | TickOutcome::Idle => break,
            TickOutcome::Blocked(_) => {
                let _delivered = coord.worker_mut().step_delivery();
            }
            TickOutcome::Progressed(_)
            | TickOutcome::ReportRefused { .. }
            | TickOutcome::ReportDropped { .. } => {}
        }
        check_step_invariants_with_contexts(&coord.view(), coord.contexts(), world.capacity)
            .map_err(SimError::Oracle)?;
    }
    obs.prefix_recoveries += 1;
    Ok(())
}

fn probe_context_cut(
    world: &GeneratedWorld,
    seed: u64,
    trial: u64,
    dir: &Path,
    ctx_prefix: &[u8],
    busy: &SimWorker,
    obs: &mut DurableWorldReport,
) -> Result<(), SimError> {
    let probe = TempDir::new("ctxcut", seed ^ trial)?;
    copy_dir(dir, &probe.0)?;
    fs::write(probe.0.join("contexts.jsonl"), ctx_prefix)
        .map_err(|e| io_err(StoreIoOp::WriteFile, &e))?;
    let persistence = rt(SessionPersistence::open(&probe.0))?;
    let store = rt(persistence.open_event_log())?;
    let durable = rt(persistence.open_durable_context_store::<String>())?;
    let held = rt(store.load_snapshot())?.accepted;
    let worker = busy.clone();
    let before = format!("{worker:?}");
    match Coordinator::try_recover_with_durable_contexts(
        store,
        world.catalog.clone(),
        worker,
        DeterministicEnv::new(),
        SchedulerPolicy::new(world.capacity, CausalFifoRanker),
        durable,
    ) {
        Ok(coord) => {
            let view = coord.view();
            let missing = view.event_log().accepted().iter().any(|event| {
                let (Fact::SessionStarted { initial_context_id: id, .. }
                | Fact::CompositeEntered { entry_context_id: id, .. }
                | Fact::JobSucceeded { output_context_id: id, .. }
                | Fact::ContextUpdated { context_id: id, .. }) = event.payload()
                else {
                    return false;
                };
                coord.contexts().get(*id).is_none()
            });
            if missing {
                return Err(mismatch("durable_recovered_without_a_context"));
            }
            if !view.event_log().accepted().starts_with(&held) {
                return Err(mismatch("durable_recovered_without_a_fact"));
            }
            obs.ctx_cut_recovered += 1;
        }
        Err((returned, err)) => {
            if !matches!(err, RuntimeError::IncompleteContextRecovery(_)) {
                return Err(mismatch("durable_context_cut_refused_for_another_reason"));
            }
            if format!("{returned:?}") != before {
                return Err(mismatch("durable_try_recover_worker_not_returned_intact"));
            }
            obs.ctx_cut_refused += 1;
        }
    }
    Ok(())
}

fn probe_crash_prefixes(
    world: &GeneratedWorld,
    seed: u64,
    dir: &Path,
    busy: &SimWorker,
    rng: &mut SimRng,
    obs: &mut DurableWorldReport,
) -> Result<(), SimError> {
    let ev = fs::read(dir.join("event_log.jsonl")).map_err(|e| io_err(StoreIoOp::ReadFile, &e))?;
    let ctx = fs::read(dir.join("contexts.jsonl")).map_err(|e| io_err(StoreIoOp::ReadFile, &e))?;
    let ev_lines = line_offsets(&ev);
    let ctx_lines = line_offsets(&ctx);
    probe_orphan_event(dir, seed, obs)?;
    for trial in 0..4u64 {
        let k = 1 + rng.next_usize_below(ev_lines.len().max(1));
        let cut = ev_lines.get(k - 1).copied().unwrap_or(ev.len());
        probe_event_prefix(world, seed, trial, dir, &ev, cut, obs)?;
        if ctx_lines.len() > 1 {
            let ctx_cut = ctx_lines[rng.next_usize_below(ctx_lines.len() - 1)];
            probe_context_cut(world, seed, trial, dir, &ctx[..ctx_cut], busy, obs)?;
        }
    }
    Ok(())
}

fn write_log_lines(dir: &Path, lines: impl Iterator<Item = String>) -> Result<(), SimError> {
    fs::create_dir_all(dir).map_err(|e| io_err(StoreIoOp::CreateDirectory, &e))?;
    let mut f = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(dir.join("event_log.jsonl"))
        .map_err(|e| io_err(StoreIoOp::OpenFile, &e))?;
    let mut buf = String::new();
    for line in lines {
        buf.push_str(&line);
    }
    f.write_all(buf.as_bytes()).map_err(|e| io_err(StoreIoOp::WriteFile, &e))
}

fn probe_caps(seed: u64, obs: &mut DurableWorldReport) -> Result<(), SimError> {
    let base = TempDir::new("caps", seed)?;
    let tmpl_dir = base.0.join("tmpl");
    {
        let mut store = rt(FileEventLogStore::open(&tmpl_dir))?;
        rt(store.persist_rejected(EventId::try_new(2, 1).map_err(|_| mismatch("event_id"))?, "r"))?;
    }
    let line = fs::read_to_string(tmpl_dir.join("event_log.jsonl"))
        .map_err(|e| io_err(StoreIoOp::ReadFile, &e))?;
    let digest_idx = line.find(",\"line_digest\":\"").ok_or(mismatch("rejected_line_digest"))?;
    let prefix_tmpl = &line[..digest_idx];
    let make_chained = |count: u64, reason: &str| {
        let mut tip = "0".repeat(64);
        (1..=count)
            .map(move |seq| {
                let prefix = prefix_tmpl
                    .replacen("\"seq\":1", &format!("\"seq\":{seq}"), 1)
                    .replacen("\"reason\":\"r\"", &format!("\"reason\":\"{reason}\""), 1);
                let chained = format!("{tip}\n{prefix}");
                let hex = symbiote_kernel::sha256_hex(chained.as_bytes());
                tip.clone_from(&hex);
                format!("{prefix},\"line_digest\":\"sha256:{hex}\"}}\n")
            })
            .collect::<Vec<_>>()
    };
    if !make_chained(7, "x").last().is_some_and(|l| l.contains("\"seq\":7")) {
        return Err(mismatch("rejected_line_template"));
    }

    let at_cap = base.0.join("at-cap");
    write_log_lines(&at_cap, make_chained(MAX_REJECTED_EVENTS as u64, "r").into_iter())?;
    let mut store = rt(FileEventLogStore::open(&at_cap))?;
    let over_id =
        EventId::try_new(2, MAX_REJECTED_EVENTS as u64 + 1).map_err(|_| mismatch("event_id"))?;
    if store.persist_rejected(over_id, "r").is_ok() {
        return Err(mismatch("rejected_count_cap_not_enforced"));
    }
    obs.cap_refusals += 1;
    if store.is_poisoned() {
        return Err(mismatch("cap_refusal_poisoned_store"));
    }
    drop(store);

    let over_cap = base.0.join("over-cap");
    write_log_lines(&over_cap, make_chained(MAX_REJECTED_EVENTS as u64 + 1, "r").into_iter())?;
    if FileEventLogStore::open(&over_cap).is_ok() {
        return Err(mismatch("rejected_count_cap_open_accepted"));
    }
    obs.cap_refusals += 1;

    let big = "y".repeat(65_536);
    let n = MAX_REJECTED_REASON_TOTAL_BYTES / 65_536 + 1;
    let over_bytes = base.0.join("over-bytes");
    write_log_lines(&over_bytes, make_chained(n as u64, &big).into_iter())?;
    if FileEventLogStore::open(&over_bytes).is_ok() {
        return Err(mismatch("rejected_bytes_cap_open_accepted"));
    }
    obs.cap_refusals += 1;

    let save_dir = base.0.join("save");
    let persistence = rt(SessionPersistence::open(&save_dir))?;
    fs::create_dir_all(save_dir.join("contexts.json").join("occupied"))
        .map_err(|e| io_err(StoreIoOp::CreateDirectory, &e))?;
    let mut ctx_store = ContextStore::new();
    let _id = ctx_store.intern(Context::try_new(vec!["a".to_owned()]).unwrap_or_default());
    if persistence.save_contexts(&ctx_store).is_ok() {
        return Err(mismatch("save_contexts_over_directory_succeeded"));
    }
    let leftovers = fs::read_dir(&save_dir)
        .map_err(|e| io_err(StoreIoOp::ReadDirectory, &e))?
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().contains("tmp"))
        .count();
    if leftovers != 0 {
        return Err(mismatch("save_contexts_left_temp_file"));
    }
    obs.cap_refusals += 1;
    Ok(())
}

fn run_durable_generated_world(
    seed: u64,
    profile: FaultProfile,
) -> Result<DurableWorldReport, SimError> {
    let Some(world) = generate_world(seed) else {
        return Ok(DurableWorldReport::default());
    };
    let profile = FaultProfile { cancel_race_pct: Percent::ZERO, ..profile };
    let mut rng = SimRng::from_u64(seed ^ 0xd07a_b1e5);
    let mut report = DurableWorldReport::default();
    let live = TempDir::new("live", seed)?;
    let (disk_items, reopens) = run_on_disk(&world, seed, profile, &live.0, &mut rng)?;
    report.reopens = reopens;
    let memory = run_world_in_memory(&world, build_worker(&world, seed, profile))?;
    if disk_items != memory.items {
        return Err(mismatch("durable_vs_memory_parity"));
    }
    let busy = memory.busy.ok_or(mismatch("durable_no_busy_worker"))?;
    probe_crash_prefixes(&world, seed, &live.0, &busy, &mut rng, &mut report)?;
    if seed == 5 {
        probe_caps(seed, &mut report)?;
    }
    Ok(report)
}

#[test]
fn durable_generated_worlds_preserve_memory_parity_crash_prefixes_and_caps() {
    let mut reopens = 0usize;
    let mut prefix_recoveries = 0usize;
    let mut ctx_cut_refused = 0usize;
    let mut cap_refusals = 0usize;
    for seed in 1u64..=8 {
        let rep = run_durable_generated_world(seed, FaultProfile::chaos());
        assert!(rep.is_ok(), "durable generated world seed {seed} failed: {rep:?}");
        if let Ok(r) = rep {
            assert_eq!(r.orphan_accepted, 0, "seed {seed} accepted orphan event");
            reopens += r.reopens;
            prefix_recoveries += r.prefix_recoveries;
            ctx_cut_refused += r.ctx_cut_refused;
            cap_refusals += r.cap_refusals;
        }
    }
    assert!(reopens > 0, "expected mid-flight disk reopens");
    assert!(prefix_recoveries > 0, "expected prefix crash recoveries");
    assert!(ctx_cut_refused > 0, "expected fail-closed truncated context refusals");
    assert_eq!(cap_refusals, 4, "expected all 4 cap and rename refusal probes");
}

/// Check one durable generated world for the seed-window sweep.
#[cfg(all(feature = "adapters", feature = "file-store", unix))]
pub(crate) fn check_seed(seed: u64) -> Result<(), SimError> {
    let report = run_durable_generated_world(seed, FaultProfile::chaos())?;
    if report.orphan_accepted == 0 {
        Ok(())
    } else {
        Err(SimError::Oracle(OracleError::StateMismatch { field: "durable_world_orphan_accepted" }))
    }
}
