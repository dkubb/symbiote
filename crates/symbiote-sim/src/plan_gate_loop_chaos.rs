//! Bounded Petri-net plan gate-loop chaos, crash-recovery, independent oracle,
//! and context-verified causal replay DST scenario.

use core::str::FromStr;
use std::collections::{BTreeMap, BTreeSet};

use symbiote_atlas::InMemoryPatternCatalog;
use symbiote_context::ContextStore;
use symbiote_event_log::Accepted;
use symbiote_kernel::{CapabilityId, Fact, JobId, SessionId};
use symbiote_petri::{GuardTag, TransitionId};
use symbiote_plan::{
    CompiledPlan, GATE_FAIL_GUARD, GATE_PASS_GUARD, MaxTaskTries, PlanFilter, PlanTask, TaskGraph,
    TaskId, TaskStatus, TaskTitle, WORK_DONE_GUARD,
};
use symbiote_runtime::{Coordinator, DeterministicEnv, TickOutcome};
use symbiote_scheduler::{Capacity, CausalFifoRanker, SchedulerPolicy};

use crate::fault::FaultProfile;
use crate::oracle::{OracleError, verify_replay_confluence_with_contexts};
use crate::rng::{SimRng, SimSeed};
use crate::scenario::SimError;
use crate::store::{
    FaultyEventLogStore, finish_oracle, load_snapshot_for_sim, notify_retried_worker, record_check,
    retry_coord_write_with_contexts, start_session_with_retries, step_tick_with_store_parity,
    verify_coord_step_with_contexts_and_parity,
};
use crate::worker::{CapabilityBehavior, SimWorker};

const MAX_GATE_LOOP_TICKS: usize = 2048;
const MAX_GATE_LOOP_CRASHES: usize = 6;
const UNMATCHED_NOT_DONE_GUARD: GuardTag = GuardTag::const_new::<9>();

/// Closed execution mode controlling scripted per-task gate-loop behavior.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PlanGateLoopMode {
    /// Tasks fail `0..max_tries` external gates with structured feedback before passing.
    RetryThenPass,
    /// A chosen task's provider reports unmatched `not_done` so its gate and dependents never fire.
    NotDoneHaltsEarly,
    /// A chosen task fails every external gate up to `max_tries`, halting `Stuck` with dependents blocked.
    RetriesExhaustedHaltsStuck,
    /// Seeded randomized mix across retry-pass, early `not_done`, and retry exhaustion.
    RandomizedMixed,
}

/// Terminal disposition observed after driving a gate-loop compiled plan through `Coordinator`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PlanGateLoopOutcome {
    /// Every compiled task passed its external gate and root `exit` completed.
    Completed,
    /// Execution halted cleanly without unblocking dependents after `not_done` or retry exhaustion.
    HaltedStuck,
}

/// Scripted per-task behavior consumed by both the `SimWorker` harness and the independent oracle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskGateScript {
    /// Provider claims done on tries `1..=fail_count + 1`; gates fail `fail_count` times then pass.
    PassAfterFailures(u8),
    /// Provider emits unmatched `not_done` on `try_index` (`1..=max_tries`), halting immediately.
    NotDoneOnTry(u8),
    /// Provider claims done on every try `1..=max_tries`, and every external gate fails.
    ExhaustAllTries,
}

/// Observed runtime trace extracted from `EventLog` + `ContextStore` for independent oracle verification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GateLoopObservedTrace {
    /// Observed terminal outcome (`Completed` or `HaltedStuck`).
    pub outcome: PlanGateLoopOutcome,
    /// Executed work attempts per `TaskId` in `(try_number, output_context_items)` form.
    pub work_attempts: BTreeMap<TaskId, Vec<(u8, Vec<String>)>>,
    /// Executed external gate checks per `TaskId` in ascending try order.
    pub gate_attempts: BTreeMap<TaskId, Vec<u8>>,
    /// Executed synthetic `GatePass` transitions per `TaskId`.
    pub gate_passes: BTreeMap<TaskId, Vec<u8>>,
}

/// Verification summary returned by [`run_plan_gate_loop_chaos`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanGateLoopChaosReport {
    /// Seed driving DAG generation, per-task gate script, and fault injection.
    pub seed: SimSeed,
    /// Scenario mode executed.
    pub mode: PlanGateLoopMode,
    /// Bounded static retry ceiling compiled into the `WorkflowNet`.
    pub max_tries: MaxTaskTries,
    /// Number of compiled tasks in the DAG.
    pub compiled_tasks: usize,
    /// Observed terminal disposition.
    pub outcome: PlanGateLoopOutcome,
    /// Total work transitions completed across all tasks and tries.
    pub work_attempts_executed: usize,
    /// Total external gate transitions completed across all tasks and tries.
    pub gate_checks_executed: usize,
    /// Total gate failures that fed structured feedback into a subsequent try.
    pub gate_failures_fed_back: usize,
    /// Total `GatePass` transitions completed across all tasks.
    pub gate_passes_executed: usize,
    /// Mid-flight `Coordinator::recover` crashes survived.
    pub crashes_recovered: usize,
    /// Transient `EventLogStore` persistence faults recovered.
    pub store_faults_recovered: usize,
    /// Context-verified causal linearizations checked via `verify_replay_confluence_with_contexts`.
    pub confluence_trials_passed: usize,
    /// Final root `exit` `Context` items when `outcome == PlanGateLoopOutcome::Completed`.
    pub final_context_items: Option<Vec<String>>,
}

type GateLoopCoordinator = Coordinator<
    String,
    FaultyEventLogStore,
    InMemoryPatternCatalog<CapabilityId, GuardTag>,
    SimWorker,
    DeterministicEnv,
    CausalFifoRanker,
>;

fn gate_feedback_token(task_id: &TaskId, try_num: u8) -> String {
    format!("gate_failed task={} try={try_num}", task_id.as_str())
}

fn build_seeded_gate_dag(rng: &mut SimRng) -> Option<TaskGraph> {
    let count = 2 + rng.next_usize_below(4);
    let ids: Vec<TaskId> =
        (0..count).filter_map(|idx| TaskId::from_str(&format!("T-{idx:02}")).ok()).collect();
    let titles: Vec<TaskTitle> = (0..count)
        .filter_map(|idx| TaskTitle::from_str(&format!("Gate task {idx}")).ok())
        .collect();
    let multi_root = rng.chance_percent(25);
    let mut tasks = Vec::with_capacity(count);
    for (idx, (id, title)) in ids.iter().zip(titles).enumerate() {
        let mut deps = Vec::new();
        if idx > 0 && !(multi_root && idx == 1) {
            let parent_idx = if idx == 1 { 0 } else { rng.next_usize_below(idx) };
            deps.push(ids[parent_idx].clone());
            if idx >= 2 && rng.chance_percent(45) {
                let extra_idx = (parent_idx + 1) % idx;
                deps.push(ids[extra_idx].clone());
            }
        }
        tasks.push(PlanTask::new(id.clone(), title, TaskStatus::Pending).with_depends_on(deps));
    }
    TaskGraph::try_new(tasks).ok()
}

#[derive(Debug, Clone, Copy)]
enum ConcreteGateMode {
    RetryThenPass,
    NotDoneHaltsEarly,
    RetriesExhaustedHaltsStuck,
}

fn build_task_scripts(
    compiled: &CompiledPlan,
    mode: PlanGateLoopMode,
    max_tries: MaxTaskTries,
    rng: &mut SimRng,
) -> BTreeMap<TaskId, TaskGateScript> {
    let max_u8 = max_tries.as_u8();
    let mut scripts = BTreeMap::new();
    let effective_mode = match mode {
        PlanGateLoopMode::RetryThenPass => ConcreteGateMode::RetryThenPass,
        PlanGateLoopMode::NotDoneHaltsEarly => ConcreteGateMode::NotDoneHaltsEarly,
        PlanGateLoopMode::RetriesExhaustedHaltsStuck => {
            ConcreteGateMode::RetriesExhaustedHaltsStuck
        }
        PlanGateLoopMode::RandomizedMixed => match rng.next_usize_below(3) {
            0 => ConcreteGateMode::RetryThenPass,
            1 => ConcreteGateMode::NotDoneHaltsEarly,
            _ => ConcreteGateMode::RetriesExhaustedHaltsStuck,
        },
    };
    let root_task = &compiled.task_order()[0];
    for task_id in compiled.task_order() {
        let script = match effective_mode {
            ConcreteGateMode::RetryThenPass => {
                let fails = u8::try_from(rng.next_usize_below(usize::from(max_u8))).unwrap_or(0);
                TaskGateScript::PassAfterFailures(fails)
            }
            ConcreteGateMode::NotDoneHaltsEarly => {
                if task_id == root_task {
                    let stop_try =
                        1 + u8::try_from(rng.next_usize_below(usize::from(max_u8))).unwrap_or(0);
                    TaskGateScript::NotDoneOnTry(stop_try)
                } else {
                    TaskGateScript::PassAfterFailures(0)
                }
            }
            ConcreteGateMode::RetriesExhaustedHaltsStuck => {
                if task_id == root_task {
                    TaskGateScript::ExhaustAllTries
                } else {
                    TaskGateScript::PassAfterFailures(0)
                }
            }
        };
        let _ = scripts.insert(task_id.clone(), script);
    }
    scripts
}

fn configure_gate_loop_worker(
    compiled: &CompiledPlan,
    scripts: &BTreeMap<TaskId, TaskGateScript>,
    seed: SimSeed,
    profile: FaultProfile,
) -> SimWorker {
    let mut worker = SimWorker::new(seed, profile);
    if !profile.in_doubt_pct.is_zero() {
        worker = worker.with_hostile_report_pct(profile.in_doubt_pct);
    }
    for (&cap, binding) in compiled.bindings() {
        let behavior = match binding.body() {
            symbiote_plan::TaskBindingBody::PlanFork => CapabilityBehavior::ok("plan_fork"),
            symbiote_plan::TaskBindingBody::PlanJoin(_) => CapabilityBehavior::ok("plan_join"),
            symbiote_plan::TaskBindingBody::Task(task) => {
                let try_u8 = task.attempt().map_or(1, |a| a.try_number().as_u8());
                let script = scripts
                    .get(task.task_id())
                    .copied()
                    .unwrap_or(TaskGateScript::PassAfterFailures(0));
                let guard = match script {
                    TaskGateScript::NotDoneOnTry(stop) if try_u8 == stop => {
                        UNMATCHED_NOT_DONE_GUARD
                    }
                    TaskGateScript::NotDoneOnTry(_)
                    | TaskGateScript::PassAfterFailures(_)
                    | TaskGateScript::ExhaustAllTries => WORK_DONE_GUARD,
                };
                CapabilityBehavior::ok(format!("work:{}#try={try_u8}", task.task_id().as_str()))
                    .with_outcome(guard)
            }
            symbiote_plan::TaskBindingBody::GateTrial(task_id) => {
                CapabilityBehavior::ok(format!("gate_trial:{}", task_id.as_str()))
                    .with_outcome(GATE_FAIL_GUARD)
            }
            symbiote_plan::TaskBindingBody::Gate(gate) => {
                let try_u8 = gate.attempt().try_number().as_u8();
                let script = scripts
                    .get(gate.task_id())
                    .copied()
                    .unwrap_or(TaskGateScript::PassAfterFailures(0));
                let (guard, delta) = match script {
                    TaskGateScript::PassAfterFailures(fails) if try_u8 > fails => (
                        GATE_PASS_GUARD,
                        format!("gate_passed task={} try={try_u8}", gate.task_id().as_str()),
                    ),
                    TaskGateScript::PassAfterFailures(_)
                    | TaskGateScript::NotDoneOnTry(_)
                    | TaskGateScript::ExhaustAllTries => {
                        (GATE_FAIL_GUARD, gate_feedback_token(gate.task_id(), try_u8))
                    }
                };
                CapabilityBehavior::ok(delta).with_outcome(guard)
            }
            symbiote_plan::TaskBindingBody::GatePass(gate_pass) => {
                let try_u8 = gate_pass.attempt().try_number().as_u8();
                CapabilityBehavior::ok(format!(
                    "gate_pass:{}#try={try_u8}",
                    gate_pass.task_id().as_str()
                ))
                .with_outcome(WORK_DONE_GUARD)
            }
        };
        let _ = worker.register_capability(cap, behavior);
    }
    worker
}

fn collect_observed_trace(
    compiled: &CompiledPlan,
    facts: &[Accepted<Fact>],
    contexts: &ContextStore<String>,
    outcome: PlanGateLoopOutcome,
) -> GateLoopObservedTrace {
    let by_transition: BTreeMap<TransitionId, &symbiote_plan::TaskBinding> =
        compiled.bindings().values().map(|binding| (binding.transition_id(), binding)).collect();
    let mut job_transition: BTreeMap<JobId, TransitionId> = BTreeMap::new();
    let mut work_attempts: BTreeMap<TaskId, Vec<(u8, Vec<String>)>> = BTreeMap::new();
    let mut gate_attempts: BTreeMap<TaskId, Vec<u8>> = BTreeMap::new();
    let mut gate_passes: BTreeMap<TaskId, Vec<u8>> = BTreeMap::new();

    for ev in facts {
        match ev.payload() {
            Fact::JobCreated { job, transition, .. } => {
                let _ = job_transition.insert(*job, *transition);
            }
            Fact::JobRetried { superseded, replacement, .. } => {
                let transition = job_transition[superseded];
                let _ = job_transition.insert(*replacement, transition);
            }
            Fact::JobSucceeded { job, output_context_id, .. } => {
                let transition = job_transition[job];
                let binding = by_transition[&transition];
                let out_items =
                    contexts.get(*output_context_id).map_or_default(|ctx| ctx.items().to_vec());
                match binding.body() {
                    symbiote_plan::TaskBindingBody::Task(task) => {
                        let try_u8 = task.attempt().map_or(1, |a| a.try_number().as_u8());
                        work_attempts
                            .entry(task.task_id().clone())
                            .or_default()
                            .push((try_u8, out_items));
                    }
                    symbiote_plan::TaskBindingBody::Gate(gate) => {
                        gate_attempts
                            .entry(gate.task_id().clone())
                            .or_default()
                            .push(gate.attempt().try_number().as_u8());
                    }
                    symbiote_plan::TaskBindingBody::GatePass(gate_pass) => {
                        gate_passes
                            .entry(gate_pass.task_id().clone())
                            .or_default()
                            .push(gate_pass.attempt().try_number().as_u8());
                    }
                    symbiote_plan::TaskBindingBody::GateTrial(_)
                    | symbiote_plan::TaskBindingBody::PlanFork
                    | symbiote_plan::TaskBindingBody::PlanJoin(_) => {}
                }
            }
            Fact::SessionStarted { .. }
            | Fact::CompositeEntered { .. }
            | Fact::CompositeEntryRejected { .. }
            | Fact::CompositeExited { .. }
            | Fact::JobSubmitted { .. }
            | Fact::JobRunning { .. }
            | Fact::JobInDoubt { .. }
            | Fact::RetryEvidenceRecorded { .. }
            | Fact::CancelRequested { .. }
            | Fact::CancelAcknowledged { .. }
            | Fact::JobFailed { .. }
            | Fact::JobCancelled { .. }
            | Fact::LateNotificationRecorded { .. }
            | Fact::SpliceAdmitted { .. }
            | Fact::SpliceRejected { .. }
            | Fact::AdmissionsPaused { .. }
            | Fact::AdmissionsResumed { .. }
            | Fact::SteeringGuidanceQueued { .. }
            | Fact::SessionCompleted { .. }
            | Fact::SessionCancelled { .. }
            | Fact::ContextUpdated { .. } => {}
        }
    }

    GateLoopObservedTrace { outcome, work_attempts, gate_attempts, gate_passes }
}

fn verify_task_oracle(
    tid: &TaskId,
    max_u8: u8,
    script: TaskGateScript,
    works: &[(u8, Vec<String>)],
    gates: &[u8],
    passes: &[u8],
    failure: &mut Option<&'static str>,
) {
    let observed_work_tries: Vec<u8> = works.iter().map(|(t, _)| *t).collect();
    match script {
        TaskGateScript::PassAfterFailures(fails) => {
            let expected_tries = fails + 1;
            let expected_seq: Vec<u8> = (1..=expected_tries).collect();
            record_check(failure, observed_work_tries == expected_seq, "pass_work_tries");
            record_check(failure, gates == expected_seq.as_slice(), "pass_gate_tries");
            record_check(failure, passes == [expected_tries].as_slice(), "pass_gate_pass_try");
        }
        TaskGateScript::NotDoneOnTry(stop_try) => {
            let expected_work: Vec<u8> = (1..=stop_try).collect();
            let expected_gates: Vec<u8> = (1..stop_try).collect();
            record_check(failure, observed_work_tries == expected_work, "not_done_work_tries");
            record_check(failure, gates == expected_gates.as_slice(), "not_done_gate_tries");
            record_check(failure, passes.is_empty(), "not_done_must_not_gate_pass");
        }
        TaskGateScript::ExhaustAllTries => {
            let expected_seq: Vec<u8> = (1..=max_u8).collect();
            record_check(failure, observed_work_tries == expected_seq, "exhaust_work_tries");
            record_check(failure, gates == expected_seq.as_slice(), "exhaust_gate_tries");
            record_check(failure, passes.is_empty(), "exhaust_must_not_gate_pass");
        }
    }

    for (try_num, output_items) in works {
        if *try_num >= 2 {
            let expected_fb = gate_feedback_token(tid, *try_num - 1);
            record_check(
                failure,
                output_items.iter().any(|item| item == &expected_fb),
                "retry_work_missing_prior_gate_feedback",
            );
        }
    }
}

/// Independent reference oracle checking bounded gate-loop semantics directly
/// against `graph`, `max_tries`, and `scripts` without calling production routing helpers.
///
/// # Errors
///
/// Returns [`SimError::Oracle`] if terminal status, attempt counts, feedback propagation,
/// or dependent-task blocking violate the gate-loop specification.
pub fn verify_gate_loop_oracle(
    graph: &TaskGraph,
    max_tries: MaxTaskTries,
    scripts: &BTreeMap<TaskId, TaskGateScript>,
    trace: &GateLoopObservedTrace,
) -> Result<(), SimError> {
    let max_u8 = max_tries.as_u8();
    let mut failure: Option<&'static str> = None;
    let mut halting_tasks: BTreeSet<TaskId> = BTreeSet::new();
    for (task_id, script) in scripts {
        match *script {
            TaskGateScript::NotDoneOnTry(_) | TaskGateScript::ExhaustAllTries => {
                let _ = halting_tasks.insert(task_id.clone());
            }
            TaskGateScript::PassAfterFailures(fails) => {
                record_check(&mut failure, fails < max_u8, "oracle_script_fails_within_max_tries");
            }
        }
    }
    let mut blocked_dependents: BTreeSet<TaskId> = BTreeSet::new();
    loop {
        let mut changed = false;
        for task in graph.tasks() {
            if blocked_dependents.contains(task.id()) {
                continue;
            }
            let dep_blocked = task
                .depends_on()
                .iter()
                .any(|dep| halting_tasks.contains(dep) || blocked_dependents.contains(dep));
            if dep_blocked {
                let _ = blocked_dependents.insert(task.id().clone());
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }

    let expected_outcome = if halting_tasks.is_empty() {
        PlanGateLoopOutcome::Completed
    } else {
        PlanGateLoopOutcome::HaltedStuck
    };
    record_check(&mut failure, trace.outcome == expected_outcome, "gate_loop_terminal_outcome");

    for task in graph.tasks() {
        let tid = task.id();
        let works = trace.work_attempts.get(tid).map_or(&[][..], Vec::as_slice);
        let gates = trace.gate_attempts.get(tid).map_or(&[][..], Vec::as_slice);
        let passes = trace.gate_passes.get(tid).map_or(&[][..], Vec::as_slice);

        if blocked_dependents.contains(tid) {
            record_check(&mut failure, works.is_empty(), "blocked_dependent_must_not_run_work");
            record_check(&mut failure, gates.is_empty(), "blocked_dependent_must_not_run_gate");
            record_check(&mut failure, passes.is_empty(), "blocked_dependent_must_not_pass");
            continue;
        }

        let script = scripts.get(tid).copied().unwrap_or(TaskGateScript::PassAfterFailures(0));
        verify_task_oracle(tid, max_u8, script, works, gates, passes, &mut failure);
    }
    finish_oracle(failure)
}

fn recover_gate_loop_coord(
    coord: GateLoopCoordinator,
    capacity: Capacity,
) -> Result<GateLoopCoordinator, SimError> {
    let durable_store = coord.store().clone();
    let durable_worker = coord.worker().clone();
    let durable_contexts = coord.contexts().clone();
    drop(coord);
    Coordinator::recover(
        durable_store,
        InMemoryPatternCatalog::new(),
        durable_worker,
        DeterministicEnv::new(),
        SchedulerPolicy::new(capacity, CausalFifoRanker),
        durable_contexts,
    )
    .map_err(SimError::Runtime)
    .and_then(|recovered| {
        verify_coord_step_with_contexts_and_parity(&recovered, capacity)
            .map_err(SimError::Oracle)
            .map(|()| recovered)
    })
}

fn step_gate_loop_progressed(
    coord: GateLoopCoordinator,
    accepted: &symbiote_event_log::Accepted<Fact>,
    capacity: Capacity,
    profile: FaultProfile,
    rng: &mut SimRng,
    store_faults_recovered: &mut usize,
    crashes_recovered: &mut usize,
) -> Result<GateLoopCoordinator, SimError> {
    let mut coord = coord;
    let mut status: Result<(), SimError> = Ok(());
    if let Fact::RetryEvidenceRecorded { job, .. } = accepted.payload() {
        let job_id = *job;
        let evidence_id = accepted.id();
        status = retry_coord_write_with_contexts(
            &mut coord,
            capacity,
            |c| c.retry_job(job_id, evidence_id),
            store_faults_recovered,
        )
        .and_then(|retried| {
            notify_retried_worker(coord.worker_mut(), retried.payload());
            verify_coord_step_with_contexts_and_parity(&coord, capacity).map_err(SimError::Oracle)
        });
    }
    status.and_then(|()| {
        if *crashes_recovered < MAX_GATE_LOOP_CRASHES
            && rng.chance_percent(profile.crash_recover_pct.as_u8())
        {
            *crashes_recovered += 1;
            recover_gate_loop_coord(coord, capacity)
        } else {
            Ok(coord)
        }
    })
}

enum GateTickStep {
    Continue(GateLoopCoordinator),
    Done(GateLoopCoordinator, PlanGateLoopOutcome, Option<Vec<String>>),
}

fn step_one_gate_loop_tick(
    mut coord: GateLoopCoordinator,
    capacity: Capacity,
    profile: FaultProfile,
    ticks: &mut usize,
    rng: &mut SimRng,
    store_faults_recovered: &mut usize,
    crashes_recovered: &mut usize,
) -> Result<GateTickStep, SimError> {
    step_tick_with_store_parity(&mut coord, capacity, ticks, store_faults_recovered).and_then(
        |maybe_out| match maybe_out {
            None | Some(TickOutcome::ReportRefused { .. } | TickOutcome::ReportDropped { .. }) => {
                Ok(GateTickStep::Continue(coord))
            }
            Some(TickOutcome::Completed(exit_tokens)) => exit_tokens
                .first()
                .and_then(|tok| coord.contexts().get(*tok.data()))
                .map(|c| c.items().to_vec())
                .ok_or(SimError::Oracle(OracleError::StateMismatch { field: "exit_context" }))
                .map(|items| {
                    GateTickStep::Done(coord, PlanGateLoopOutcome::Completed, Some(items))
                }),
            Some(TickOutcome::Stuck(_) | TickOutcome::Idle) => {
                Ok(GateTickStep::Done(coord, PlanGateLoopOutcome::HaltedStuck, None))
            }
            Some(TickOutcome::Blocked(_)) => {
                let _ = coord.worker_mut().step_delivery();
                Ok(GateTickStep::Continue(coord))
            }
            Some(TickOutcome::Progressed(accepted)) => step_gate_loop_progressed(
                coord,
                &accepted,
                capacity,
                profile,
                rng,
                store_faults_recovered,
                crashes_recovered,
            )
            .map(GateTickStep::Continue),
        },
    )
}

fn drive_gate_loop_coordinator(
    coord: GateLoopCoordinator,
    capacity: Capacity,
    profile: FaultProfile,
    max_ticks: usize,
    rng: &mut SimRng,
    store_faults_recovered: &mut usize,
    crashes_recovered: &mut usize,
) -> Result<(GateLoopCoordinator, PlanGateLoopOutcome, Option<Vec<String>>), SimError> {
    let mut ticks = 0usize;
    let mut finished = None;
    (0..max_ticks)
        .try_fold(Some(coord), |maybe_coord, _| match maybe_coord {
            None => Ok(None),
            Some(current) => step_one_gate_loop_tick(
                current,
                capacity,
                profile,
                &mut ticks,
                rng,
                store_faults_recovered,
                crashes_recovered,
            )
            .map(|step| match step {
                GateTickStep::Continue(next) => Some(next),
                GateTickStep::Done(done_coord, outcome, items) => {
                    finished = Some((done_coord, outcome, items));
                    None
                }
            }),
        })
        .and_then(|_| {
            finished
                .ok_or(SimError::Oracle(OracleError::StateMismatch { field: "gate_loop_timeout" }))
        })
}

/// Drive a seeded bounded gate-loop compiled plan through `Coordinator` with fault
/// injection, mid-flight `Coordinator::recover` crashes, independent oracle checks,
/// and context-verified causal replay confluence.
///
/// # Errors
///
/// Returns [`SimError`] on any compilation, coordinator, oracle, or replay-confluence failure.
pub fn run_plan_gate_loop_chaos(
    seed: u64,
    mode: PlanGateLoopMode,
    max_tries: MaxTaskTries,
    profile: FaultProfile,
) -> Result<PlanGateLoopChaosReport, SimError> {
    run_plan_gate_loop_chaos_with_max_ticks(seed, mode, max_tries, profile, MAX_GATE_LOOP_TICKS)
}

fn compile_seeded_gate_plan(
    rng: &mut SimRng,
    max_tries: MaxTaskTries,
) -> Result<(TaskGraph, CompiledPlan), SimError> {
    build_seeded_gate_dag(rng)
        .ok_or(SimError::Oracle(OracleError::StateMismatch { field: "task_graph" }))
        .and_then(|graph| {
            let compiled = graph.compile_with_gate_trials(PlanFilter::All, max_tries, |id| {
                usize::from(id.as_str() == "T-00")
            });
            compiled
                .ok()
                .ok_or(SimError::Oracle(OracleError::StateMismatch { field: "compile_gate_loop" }))
                .map(|c| (graph, c))
        })
}

struct GateLoopRunSpec<'a> {
    seed: u64,
    mode: PlanGateLoopMode,
    max_tries: MaxTaskTries,
    graph: &'a TaskGraph,
    compiled: &'a CompiledPlan,
    scripts: &'a BTreeMap<TaskId, TaskGateScript>,
}

fn finalize_gate_loop_report(
    spec: &GateLoopRunSpec<'_>,
    coord: &GateLoopCoordinator,
    resolved_outcome: PlanGateLoopOutcome,
    final_context_items: Option<Vec<String>>,
    crashes_recovered: usize,
    store_faults_recovered: usize,
) -> Result<PlanGateLoopChaosReport, SimError> {
    load_snapshot_for_sim(coord.store()).and_then(|snapshot| {
        let trace = collect_observed_trace(
            spec.compiled,
            &snapshot.accepted,
            coord.contexts(),
            resolved_outcome,
        );
        verify_gate_loop_oracle(spec.graph, spec.max_tries, spec.scripts, &trace).and_then(|()| {
            let confluence_trials = 6usize;
            verify_replay_confluence_with_contexts(
                &snapshot,
                coord.contexts(),
                spec.seed ^ 0xa076_1d64_78bd_642f,
                confluence_trials,
            )
            .map_err(SimError::Oracle)
            .map(|confluence_passed| {
                let work_attempts_executed: usize =
                    trace.work_attempts.values().map(Vec::len).sum();
                let gate_checks_executed: usize = trace.gate_attempts.values().map(Vec::len).sum();
                let gate_passes_executed: usize = trace.gate_passes.values().map(Vec::len).sum();
                let gate_failures_fed_back: usize = trace
                    .work_attempts
                    .values()
                    .map(|attempts| attempts.iter().filter(|(t, _)| *t >= 2).count())
                    .sum();
                PlanGateLoopChaosReport {
                    seed: SimSeed(spec.seed),
                    mode: spec.mode,
                    max_tries: spec.max_tries,
                    compiled_tasks: spec.compiled.task_order().len(),
                    outcome: resolved_outcome,
                    work_attempts_executed,
                    gate_checks_executed,
                    gate_failures_fed_back,
                    gate_passes_executed,
                    crashes_recovered,
                    store_faults_recovered,
                    confluence_trials_passed: confluence_passed.trials_passed,
                    final_context_items,
                }
            })
        })
    })
}

fn run_plan_gate_loop_chaos_with_max_ticks(
    seed: u64,
    mode: PlanGateLoopMode,
    max_tries: MaxTaskTries,
    profile: FaultProfile,
    max_ticks: usize,
) -> Result<PlanGateLoopChaosReport, SimError> {
    let sim_seed = SimSeed(seed);
    let capacity = Capacity::const_new::<2>();
    let mut rng = SimRng::from_u64(seed ^ 0x517c_c1b7_2722_0a95);
    compile_seeded_gate_plan(&mut rng, max_tries).and_then(|(graph, compiled)| {
        let scripts = build_task_scripts(&compiled, mode, max_tries, &mut rng);
        let worker = configure_gate_loop_worker(&compiled, &scripts, sim_seed, profile);
        let store = FaultyEventLogStore::new(
            SimSeed(seed ^ 0x94d0_49bb_1331_11eb),
            profile.store_fault_pct,
        );
        let policy = SchedulerPolicy::new(capacity, CausalFifoRanker);
        let mut coord = Coordinator::new(
            store,
            InMemoryPatternCatalog::new(),
            worker,
            DeterministicEnv::new(),
            policy,
            ContextStore::new(),
        );
        let mut store_faults_recovered = 0usize;
        let mut crashes_recovered = 0usize;
        let init_ctx = sim_context!("gate_loop_root");
        start_session_with_retries(
            &mut coord,
            SessionId::const_new::<1>(),
            compiled.workflow().clone(),
            init_ctx,
            GuardTag::const_new::<1>(),
            capacity,
            &mut store_faults_recovered,
        )
        .and_then(|()| {
            let (coord, resolved_outcome, final_context_items) = drive_gate_loop_coordinator(
                coord,
                capacity,
                profile,
                max_ticks,
                &mut rng,
                &mut store_faults_recovered,
                &mut crashes_recovered,
            )?;
            let spec = GateLoopRunSpec {
                seed,
                mode,
                max_tries,
                graph: &graph,
                compiled: &compiled,
                scripts: &scripts,
            };
            finalize_gate_loop_report(
                &spec,
                &coord,
                resolved_outcome,
                final_context_items,
                crashes_recovered,
                store_faults_recovered,
            )
        })
    })
}

/// Run a deterministic seed sweep across all four [`PlanGateLoopMode`] variants.
///
/// # Errors
///
/// Returns the first [`SimError`] encountered on any seed in the sweep.
pub fn run_plan_gate_loop_sweep(
    start_seed: u64,
    seed_count: u64,
    profile: FaultProfile,
) -> Result<Vec<PlanGateLoopChaosReport>, SimError> {
    run_plan_gate_loop_sweep_with_max_ticks(start_seed, seed_count, profile, MAX_GATE_LOOP_TICKS)
}

fn run_plan_gate_loop_sweep_with_max_ticks(
    start_seed: u64,
    seed_count: u64,
    profile: FaultProfile,
    max_ticks: usize,
) -> Result<Vec<PlanGateLoopChaosReport>, SimError> {
    let modes = [
        PlanGateLoopMode::RetryThenPass,
        PlanGateLoopMode::NotDoneHaltsEarly,
        PlanGateLoopMode::RetriesExhaustedHaltsStuck,
        PlanGateLoopMode::RandomizedMixed,
    ];
    let tries_pool = [
        MaxTaskTries::const_new::<1>(),
        MaxTaskTries::const_new::<2>(),
        MaxTaskTries::const_new::<3>(),
        MaxTaskTries::const_new::<4>(),
    ];
    let mut reports = Vec::with_capacity(usize::try_from(seed_count).unwrap_or(0));
    for offset in 0..seed_count {
        let seed = start_seed.wrapping_add(offset);
        let idx = usize::try_from(offset % 4).unwrap_or(0);
        let report = run_plan_gate_loop_chaos_with_max_ticks(
            seed,
            modes[idx],
            tries_pool[idx],
            profile,
            max_ticks,
        )?;
        reports.push(report);
    }
    Ok(reports)
}

#[cfg(test)]
#[path = "../tests/unit/plan_gate_loop_chaos.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/plan_gate_loop_chaos.rs"]
mod proptests;
