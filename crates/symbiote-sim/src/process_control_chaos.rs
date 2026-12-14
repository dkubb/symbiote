//! Deterministic `ProcessControlPort` fault-injection chaos scenarios.
//!
//! Drives real [`StdProcessRunner`] + [`SimProcessControlPort`] +
//! [`ConcurrentCliWorkerPort`] + [`SimClock`] + [`Coordinator`] across all six
//! OS process-control fault classes (transient/permanent kill errors, macOS
//! `PermissionDenied` zombie-only vs live-member branches, inconclusive and
//! restricted-visibility group probes, reap-window errors, synchronous abort
//! retry exhaustion, and stream init-cleanup failures) under `FaultProfile`
//! store faults and replay confluence verification.

use core::cell::RefCell;
use core::time::Duration;
use std::collections::{BTreeSet, VecDeque};
use std::rc::Rc;
use std::sync::Arc;

use serde_json::json;
use symbiote_adapter_cli::{
    CliProviderConfig, CliTimeoutSecs, CommandArgs, CommandSpec, CommandStdin,
    ConcurrentCliWorkerPort, ConfirmedTermination, GroupKillOutcome, GroupProbeStatus,
    LeaderPollStatus, ProcessError, ProcessExit, ProcessFailure, ProcessRunner, ProcessStopStatus,
    ProgramName, SpawnedProcess, StdProcessRunner, TerminationProofBasis,
};
use symbiote_atlas::InMemoryPatternCatalog;
use symbiote_context::{Context, ContextStore};
use symbiote_kernel::{CapabilityId, Fact, JobId, SessionId};
use symbiote_petri::{
    GuardTag, InputPort, PetriNet, PlaceId, Transition, TransitionId, WorkflowNet,
};
use symbiote_runtime::{
    Coordinator, DeterministicEnv, DispatchedJob, EventLogStore, RuntimeError, TickKind,
    TickOutcome, WorkerError, WorkerJobOwnership, WorkerPort, WorkerReport,
};
use symbiote_scheduler::{Capacity, CausalFifoRanker, SchedulerPolicy};

use crate::fault::FaultProfile;
use crate::oracle::{
    check_step_invariants_with_contexts, check_store_parity, verify_replay_confluence_with_contexts,
};
use crate::ports::{SimChildScript, SimClock, SimOutputPlan, SimProcessControlPort, SimStdinPlan};
use crate::rng::{SimRng, SimSeed};
use crate::scenario::SimError;
use crate::store::{
    FaultyEventLogStore, retry_store_write, start_session_with_retries, step_tick_with_store_parity,
};

/// Capability identifier for the process-control chaos fork `Transition`.
pub const CAP_PCTRL_FORK: CapabilityId = CapabilityId::const_new::<601>();
/// Capability identifier for main branch A (delivered stdin).
pub const CAP_PCTRL_MAIN_A: CapabilityId = CapabilityId::const_new::<602>();
/// Capability identifier for main branch B (early-exit `BrokenPipe` stdin).
pub const CAP_PCTRL_MAIN_B: CapabilityId = CapabilityId::const_new::<603>();
/// Capability identifier for the process-control chaos join `Transition`.
pub const CAP_PCTRL_JOIN: CapabilityId = CapabilityId::const_new::<604>();
/// Isolated `Terminal` side-branch injecting kill and `PermissionDenied` faults.
pub const CAP_PCTRL_SIDE_KILL: CapabilityId = CapabilityId::const_new::<611>();
/// Isolated `Terminal` side-branch injecting probe and reap faults.
pub const CAP_PCTRL_SIDE_PROBE: CapabilityId = CapabilityId::const_new::<612>();
/// Isolated `Terminal` side-branch injecting unconfirmed stream init-cleanup faults.
pub const CAP_PCTRL_SIDE_INIT: CapabilityId = CapabilityId::const_new::<613>();
/// Isolated `Terminal` side-branch injecting `SimClock` timeout and reap-window exhaustion.
pub const CAP_PCTRL_SIDE_TIMEOUT: CapabilityId = CapabilityId::const_new::<614>();

/// Canonical root `exit` `Context` produced by [`run_process_control_chaos`].
pub const EXPECTED_PROCESS_CONTROL_CONTEXT: [&str; 5] =
    ["goal", "fork", "main-a", "main-b", "join"];

const MAX_PCTRL_TICKS: usize = 512;
const REAP_WINDOW_EXHAUSTION_PROBES: usize = 50;
const SYNC_ABORT_RETRY_EXHAUSTION: usize = 17;

/// Verification summary returned by [`run_process_control_chaos`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessControlChaosReport {
    /// Seed controlling poll counts, store faults, and replay linearizations.
    pub seed: SimSeed,
    /// Total `Coordinator::tick` calls executed.
    pub ticks: usize,
    /// Total `ProcessControlPort::spawn_child` invocations recorded.
    pub spawn_count: usize,
    /// Total `ManagedChildPort::kill_process_group` calls observed.
    pub group_kill_calls: usize,
    /// Total `ManagedChildPort::kill_direct_child` calls observed.
    pub direct_kill_calls: usize,
    /// Total `ManagedChildPort::probe_group_has_only_zombies` calls observed.
    pub zombie_probe_calls: usize,
    /// Total `ManagedChildPort::probe_group_stopped` calls observed.
    pub group_probe_calls: usize,
    /// Total `ManagedChildPort::probe_reaped_group_absent` calls observed.
    pub reaped_absent_probe_calls: usize,
    /// Count of `Fact::JobCancelled` admissions.
    pub cancelled_jobs: usize,
    /// Count of `Fact::JobFailed` admissions.
    pub failed_jobs: usize,
    /// Whether synchronous `confirm_managed_abort` exhaustion + delayed stop confirmation passed.
    pub abort_exhaustion_verified: bool,
    /// Whether confirmed stream init-cleanup (`IoFailed`) verification passed.
    pub init_cleanup_verified: bool,
    /// Randomized causal linearizations verified via `verify_replay_confluence_with_contexts`.
    pub confluence_trials_passed: usize,
    /// Final `Context` items carried by the root `exit` `Token`.
    pub final_context_items: Vec<String>,
}

/// Build the 2-main-branch + 4-isolated-`Terminal` `WorkflowNet` for process-control chaos.
#[must_use]
pub fn build_process_control_workflow() -> Option<WorkflowNet<CapabilityId, GuardTag>> {
    let entry_place = PlaceId::const_new::<1>();
    let alpha_in = PlaceId::const_new::<2>();
    let beta_in = PlaceId::const_new::<3>();
    let alpha_out = PlaceId::const_new::<4>();
    let beta_out = PlaceId::const_new::<5>();
    let exit_place = PlaceId::const_new::<6>();
    let kill_in = PlaceId::const_new::<7>();
    let kill_term = PlaceId::const_new::<8>();
    let probe_in = PlaceId::const_new::<9>();
    let probe_term = PlaceId::const_new::<10>();
    let init_in = PlaceId::const_new::<11>();
    let init_term = PlaceId::const_new::<12>();
    let timeout_in = PlaceId::const_new::<13>();
    let timeout_term = PlaceId::const_new::<14>();

    let fork_tr = Transition::try_atomic(
        TransitionId::const_new::<1>(),
        vec![InputPort::dependency(entry_place, None)],
        vec![alpha_in, beta_in, kill_in, probe_in, init_in, timeout_in],
        CAP_PCTRL_FORK,
    )
    .ok()?;
    let alpha_tr = Transition::try_atomic(
        TransitionId::const_new::<2>(),
        vec![InputPort::dependency(alpha_in, None)],
        vec![alpha_out],
        CAP_PCTRL_MAIN_A,
    )
    .ok()?;
    let beta_tr = Transition::try_atomic(
        TransitionId::const_new::<3>(),
        vec![InputPort::dependency(beta_in, None)],
        vec![beta_out],
        CAP_PCTRL_MAIN_B,
    )
    .ok()?;
    let join_tr = Transition::try_atomic(
        TransitionId::const_new::<4>(),
        vec![InputPort::dependency(alpha_out, None), InputPort::dependency(beta_out, None)],
        vec![exit_place],
        CAP_PCTRL_JOIN,
    )
    .ok()?;
    let kill_tr = Transition::try_atomic(
        TransitionId::const_new::<5>(),
        vec![InputPort::dependency(kill_in, None)],
        vec![kill_term],
        CAP_PCTRL_SIDE_KILL,
    )
    .ok()?;
    let probe_tr = Transition::try_atomic(
        TransitionId::const_new::<6>(),
        vec![InputPort::dependency(probe_in, None)],
        vec![probe_term],
        CAP_PCTRL_SIDE_PROBE,
    )
    .ok()?;
    let init_tr = Transition::try_atomic(
        TransitionId::const_new::<7>(),
        vec![InputPort::dependency(init_in, None)],
        vec![init_term],
        CAP_PCTRL_SIDE_INIT,
    )
    .ok()?;
    let timeout_tr = Transition::try_atomic(
        TransitionId::const_new::<8>(),
        vec![InputPort::dependency(timeout_in, None)],
        vec![timeout_term],
        CAP_PCTRL_SIDE_TIMEOUT,
    )
    .ok()?;

    let net = PetriNet::try_new(
        vec![
            entry_place,
            alpha_in,
            beta_in,
            alpha_out,
            beta_out,
            exit_place,
            kill_in,
            kill_term,
            probe_in,
            probe_term,
            init_in,
            init_term,
            timeout_in,
            timeout_term,
        ],
        vec![fork_tr, alpha_tr, beta_tr, join_tr, kill_tr, probe_tr, init_tr, timeout_tr],
    )
    .ok()?;
    WorkflowNet::try_new(
        net,
        entry_place,
        exit_place,
        vec![kill_term, probe_term, init_term, timeout_term],
    )
    .ok()
}

fn format_codex_ok_stdout(delta: &str) -> Vec<u8> {
    let payload = json!({ "outcome": 1, "context_delta": [delta] });
    json!({ "type": "agent_message", "text": payload.to_string() }).to_string().into_bytes()
}

fn script_main_branch(
    delta: &str,
    running_polls: usize,
    stdin_plan: SimStdinPlan,
) -> SimChildScript {
    let mut script =
        SimChildScript::completed(ProcessExit::SUCCESS, format_codex_ok_stdout(delta), Vec::new());
    let mut polls: VecDeque<Result<LeaderPollStatus, String>> =
        (0..running_polls).map(|_| Ok(LeaderPollStatus::Running)).collect();
    polls.push_back(Ok(LeaderPollStatus::ExitedUnreaped));
    script.leader_polls = polls;
    script.stdin_plan = stdin_plan;
    script
}

fn script_kill_and_permission_fault_child() -> SimChildScript {
    let mut script = SimChildScript::running();
    script.leader_polls = (0..32).map(|_| Ok(LeaderPollStatus::Running)).collect();
    script.group_kill_outcomes = VecDeque::from([
        Err("transient group kill error".to_owned()),
        Ok(GroupKillOutcome::NoSuchProcessGroup),
        Ok(GroupKillOutcome::PermissionDenied),
        Ok(GroupKillOutcome::PermissionDenied),
    ]);
    script.direct_kill_outcomes = VecDeque::from([Err("transient direct kill error".to_owned())]);
    script.zombie_probe_outcomes = VecDeque::from([Ok(false), Ok(true)]);
    script.group_probe_outcomes = VecDeque::from([Ok(GroupProbeStatus::NoLiveMembers)]);
    script.try_wait_outcomes = VecDeque::from([Ok(Some(ProcessExit::Signaled))]);
    script
}

fn script_probe_and_reap_fault_child() -> SimChildScript {
    let mut script = SimChildScript::running();
    script.leader_polls = (0..32).map(|_| Ok(LeaderPollStatus::Running)).collect();
    script.group_kill_outcomes = VecDeque::from([
        Ok(GroupKillOutcome::Signaled),
        Ok(GroupKillOutcome::Signaled),
        Ok(GroupKillOutcome::Signaled),
    ]);
    script.direct_kill_outcomes = VecDeque::from([Ok(()), Ok(()), Ok(())]);
    script.group_probe_outcomes = VecDeque::from([
        Err("inconclusive group probe".to_owned()),
        Ok(GroupProbeStatus::LiveMembersRemain),
        Ok(GroupProbeStatus::RestrictedVisibility),
        Ok(GroupProbeStatus::RestrictedVisibility),
    ]);
    script.try_wait_outcomes =
        VecDeque::from([Err("simulated reap error".to_owned()), Ok(Some(ProcessExit::Signaled))]);
    script.reaped_absent_outcomes = VecDeque::from([Ok(false), Ok(true)]);
    script
}

fn script_unconfirmed_init_cleanup_child() -> SimChildScript {
    let mut script = SimChildScript::running();
    script.stdout_plan = SimOutputPlan::InitError("simulated stdout thread spawn error".to_owned());
    let mut polls: VecDeque<Result<LeaderPollStatus, String>> =
        (0..=SYNC_ABORT_RETRY_EXHAUSTION).map(|_| Ok(LeaderPollStatus::Running)).collect();
    polls.push_back(Ok(LeaderPollStatus::ExitedUnreaped));
    script.leader_polls = polls;
    script.group_kill_outcomes = (0..SYNC_ABORT_RETRY_EXHAUSTION)
        .map(|_| Err("init cleanup kill blocked".to_owned()))
        .collect();
    script.group_probe_outcomes = VecDeque::from([Ok(GroupProbeStatus::NoLiveMembers)]);
    script.try_wait_outcomes = VecDeque::from([Ok(Some(ProcessExit::Signaled))]);
    script
}

fn script_timeout_reap_window_child() -> SimChildScript {
    let mut script = SimChildScript::running();
    script.leader_polls = (0..32).map(|_| Ok(LeaderPollStatus::Running)).collect();
    script.group_kill_outcomes =
        VecDeque::from([Ok(GroupKillOutcome::Signaled), Ok(GroupKillOutcome::Signaled)]);
    script.direct_kill_outcomes = VecDeque::from([Ok(()), Ok(())]);
    let mut probes: VecDeque<Result<GroupProbeStatus, String>> = (0..REAP_WINDOW_EXHAUSTION_PROBES)
        .map(|_| Ok(GroupProbeStatus::LiveMembersRemain))
        .collect();
    probes.push_back(Ok(GroupProbeStatus::NoLiveMembers));
    script.group_probe_outcomes = probes;
    script.try_wait_outcomes = VecDeque::from([Ok(Some(ProcessExit::Signaled))]);
    script
}

type SimStdWorker =
    ConcurrentCliWorkerPort<StdProcessRunner<Arc<SimClock>, SimProcessControlPort>, Arc<SimClock>>;

struct ProcessControlStagingState {
    worker: SimStdWorker,
    rng: SimRng,
    cancel_on_running: BTreeSet<JobId>,
}

struct ProcessControlStagingPort(Rc<RefCell<ProcessControlStagingState>>);

impl ProcessControlStagingPort {
    fn new(worker: SimStdWorker, rng: SimRng) -> Self {
        Self(Rc::new(RefCell::new(ProcessControlStagingState {
            worker,
            rng,
            cancel_on_running: BTreeSet::new(),
        })))
    }
}

impl WorkerPort<String> for ProcessControlStagingPort {
    fn dispatch(&mut self, job: DispatchedJob<String>) -> Result<(), WorkerError> {
        let mut guard = self.0.borrow_mut();
        let polls = 1 + guard.rng.next_usize_below(2);
        let script = if job.transition == TransitionId::const_new::<1>() {
            script_main_branch("fork", 1, SimStdinPlan::FromSpec)
        } else if job.transition == TransitionId::const_new::<2>() {
            script_main_branch("main-a", polls, SimStdinPlan::FromSpec)
        } else if job.transition == TransitionId::const_new::<3>() {
            script_main_branch("main-b", polls, SimStdinPlan::BrokenPipe)
        } else if job.transition == TransitionId::const_new::<4>() {
            script_main_branch("join", 1, SimStdinPlan::FromSpec)
        } else if job.transition == TransitionId::const_new::<5>() {
            let _ = guard.cancel_on_running.insert(job.job_id);
            script_kill_and_permission_fault_child()
        } else if job.transition == TransitionId::const_new::<6>() {
            let _ = guard.cancel_on_running.insert(job.job_id);
            script_probe_and_reap_fault_child()
        } else if job.transition == TransitionId::const_new::<7>() {
            script_unconfirmed_init_cleanup_child()
        } else {
            script_timeout_reap_window_child()
        };
        guard.worker.spawner_mut().control_mut().push_child(script);
        guard.worker.dispatch(job)
    }

    fn send_cancel(&mut self, job: JobId) {
        self.0.borrow_mut().worker.send_cancel(job);
    }

    fn poll_report(&mut self) -> Option<WorkerReport<String>> {
        self.0.borrow_mut().worker.poll_report()
    }

    fn poll_durable_report(&mut self) -> Option<WorkerReport<String>> {
        self.0.borrow_mut().worker.poll_durable_report()
    }

    fn acknowledge_report(&mut self, job: JobId) {
        self.0.borrow_mut().worker.acknowledge_report(job);
    }

    fn unacknowledged_report(&self) -> Option<WorkerReport<String>> {
        self.0.borrow().worker.unacknowledged_report()
    }

    fn job_ownership(&self, job: JobId) -> WorkerJobOwnership {
        self.0.borrow().worker.job_ownership(job)
    }

    fn next_job_deadline(
        &self,
        target: symbiote_runtime::JobDeadlineTarget,
    ) -> Option<symbiote_kernel::EpochMillis> {
        self.0.borrow().worker.next_job_deadline(target)
    }

    fn current_epoch_millis(&self) -> Option<symbiote_kernel::EpochMillis> {
        self.0.borrow().worker.current_epoch_millis()
    }

    fn session_binding(&self) -> Option<symbiote_runtime::SessionBinding> {
        self.0.borrow().worker.session_binding()
    }

    fn retention_state(&self) -> symbiote_runtime::WorkerRetentionState {
        self.0.borrow().worker.retention_state()
    }

    fn bind_session(
        &mut self,
        binding: symbiote_runtime::SessionBinding,
    ) -> Result<(), symbiote_runtime::WorkerSessionError> {
        self.0.borrow_mut().worker.bind_session(binding)
    }
}

fn verify_sync_abort_exhaustion_and_confirmed_init_cleanup() -> (bool, bool) {
    let Ok(program) = ProgramName::try_new("codex".to_owned()) else {
        return (false, false);
    };
    let spec = CommandSpec {
        program,
        args: CommandArgs::empty(),
        stdin: CommandStdin::empty(),
        working_dir: None,
    };

    let clock = Arc::new(SimClock::new());
    let mut control = SimProcessControlPort::new();
    let mut exhausted_child = SimChildScript::running();
    let mut polls: VecDeque<Result<LeaderPollStatus, String>> =
        (0..32).map(|_| Ok(LeaderPollStatus::Running)).collect();
    polls.push_back(Ok(LeaderPollStatus::ExitedUnreaped));
    exhausted_child.leader_polls = polls;
    exhausted_child.group_kill_outcomes = (0..SYNC_ABORT_RETRY_EXHAUSTION + 2)
        .map(|_| Err("permanent kill failure".to_owned()))
        .collect();
    exhausted_child.group_probe_outcomes = VecDeque::from([Ok(GroupProbeStatus::NoLiveMembers)]);
    exhausted_child.try_wait_outcomes = VecDeque::from([Ok(Some(ProcessExit::Signaled))]);
    control.push_child(exhausted_child);

    let mut confirmed_init = SimChildScript::running();
    confirmed_init.stdin_plan = SimStdinPlan::InitError("stdin writer thread failed".to_owned());
    control.push_child(confirmed_init);

    let mut runner = StdProcessRunner::with_clock_control_and_timeout(
        clock,
        control,
        CliTimeoutSecs::const_new::<1>(),
    );
    let abort_ok = match runner.run_with_stop_handle(
        &spec,
        Some(CliTimeoutSecs::const_new::<1>()),
        Some(5),
        None,
    ) {
        Err(ProcessFailure::Unconfirmed {
            error: ProcessError::UnconfirmedTermination(_),
            stop_handle: Some(mut handle),
        }) => {
            let mut confirmed_witness: Option<ConfirmedTermination> = None;
            for _ in 0..32 {
                match handle.poll_stop_status() {
                    ProcessStopStatus::ConfirmedStopped(witness) => {
                        confirmed_witness = Some(witness);
                        break;
                    }
                    ProcessStopStatus::StillRunning => {}
                    ProcessStopStatus::ConfirmedWithOutput { .. }
                    | ProcessStopStatus::Inconclusive => break,
                }
            }
            confirmed_witness.is_some_and(|w| {
                w.basis() == TerminationProofBasis::LeaderAndGroupReaped
                    && w.is_os_group_confirmed()
            })
        }
        Ok(_) | Err(ProcessFailure::Terminal(_) | ProcessFailure::Unconfirmed { .. }) => false,
    };

    let init_ok = matches!(
        runner.run_with_stop_handle(&spec, Some(CliTimeoutSecs::const_new::<1>()), None, None),
        Err(ProcessFailure::Terminal(ProcessError::IoFailed(ref detail)))
            if detail.contains("stdin writer thread failed")
    );
    (abort_ok, init_ok)
}

type ProcessControlCoordinator = Coordinator<
    String,
    FaultyEventLogStore,
    InMemoryPatternCatalog<CapabilityId, GuardTag>,
    ProcessControlStagingPort,
    DeterministicEnv,
    CausalFifoRanker,
>;

fn finalize_process_control_run(
    seed: SimSeed,
    ticks: usize,
    coord: &ProcessControlCoordinator,
    exit_tokens: &[symbiote_kernel::KernelToken],
    state_ref: &Rc<RefCell<ProcessControlStagingState>>,
) -> Result<ProcessControlChaosReport, SimError> {
    let snapshot =
        coord.store().load_snapshot().map_err(|err| SimError::Runtime(RuntimeError::Store(err)))?;
    let confluence = verify_replay_confluence_with_contexts(
        &snapshot,
        coord.contexts(),
        seed.as_u64() ^ 0x5043_5452_4C03,
        8,
    )
    .map_err(SimError::Oracle)?;

    let mut cancelled_jobs = 0usize;
    let mut failed_jobs = 0usize;
    for ev in &snapshot.accepted {
        if matches!(ev.payload(), Fact::JobCancelled { .. }) {
            cancelled_jobs += 1;
        } else if matches!(ev.payload(), Fact::JobFailed { .. }) {
            failed_jobs += 1;
        }
    }

    let final_context_items = exit_tokens
        .first()
        .and_then(|tok| coord.contexts().get(*tok.data()))
        .map_or_default(|ctx| ctx.items().to_vec());

    let (
        spawn_count,
        group_kill_calls,
        direct_kill_calls,
        zombie_probe_calls,
        group_probe_calls,
        reaped_absent_probe_calls,
    ) = {
        let guard = state_ref.borrow();
        let ctrl = guard.worker.spawner().control();
        (
            ctrl.spawn_count(),
            ctrl.group_kill_calls(),
            ctrl.direct_kill_calls(),
            ctrl.zombie_probe_calls(),
            ctrl.group_probe_calls(),
            ctrl.reaped_absent_probe_calls(),
        )
    };
    let (abort_exhaustion_verified, init_cleanup_verified) =
        verify_sync_abort_exhaustion_and_confirmed_init_cleanup();

    Ok(ProcessControlChaosReport {
        seed,
        ticks,
        spawn_count,
        group_kill_calls,
        direct_kill_calls,
        zombie_probe_calls,
        group_probe_calls,
        reaped_absent_probe_calls,
        cancelled_jobs,
        failed_jobs,
        abort_exhaustion_verified,
        init_cleanup_verified,
        confluence_trials_passed: confluence.trials_passed,
        final_context_items,
    })
}

/// Run the deterministic `ProcessControlPort` fault-injection chaos scenario
/// through real [`StdProcessRunner`], [`SimProcessControlPort`],
/// [`ConcurrentCliWorkerPort`], [`SimClock`], and [`Coordinator`].
///
/// # Errors
///
/// Returns [`SimError`] if any coordinator step, invariant check, store parity
/// check, or context-verified replay confluence trial fails.
pub fn run_process_control_chaos(
    seed: u64,
    profile: FaultProfile,
) -> Result<ProcessControlChaosReport, SimError> {
    let wf =
        build_process_control_workflow().ok_or(SimError::SessionDidNotComplete(TickKind::Idle))?;
    let clock = Arc::new(SimClock::new());
    let runner = StdProcessRunner::with_clock_control_and_timeout(
        Arc::clone(&clock),
        SimProcessControlPort::new(),
        CliTimeoutSecs::const_new::<1>(),
    );
    let worker = ConcurrentCliWorkerPort::with_clock(
        CliProviderConfig::codex(),
        runner,
        Arc::clone(&clock),
        Vec::new(),
    );
    let staging = ProcessControlStagingPort::new(worker, SimRng::from_u64(seed ^ 0x5043_5452_4C01));
    let state_ref = Rc::clone(&staging.0);

    let store = FaultyEventLogStore::new(SimSeed(seed ^ 0x5043_5452_4C02), profile.store_fault_pct);
    let capacity = Capacity::const_new::<8>();
    let mut coord = Coordinator::new(
        store,
        InMemoryPatternCatalog::new(),
        staging,
        DeterministicEnv::new(),
        SchedulerPolicy::new(capacity, CausalFifoRanker),
        ContextStore::new(),
    );

    let mut store_faults_recovered = 0usize;
    let init = Context::try_new(vec!["goal".to_owned()]).unwrap_or_default();
    start_session_with_retries(
        &mut coord,
        SessionId::const_new::<600>(),
        wf,
        init,
        GuardTag::const_new::<1>(),
        capacity,
        &mut store_faults_recovered,
    )?;

    let mut ticks = 0usize;
    while ticks < MAX_PCTRL_TICKS {
        let Some(outcome) = step_tick_with_store_parity(
            &mut coord,
            capacity,
            &mut ticks,
            &mut store_faults_recovered,
        )?
        else {
            continue;
        };

        match outcome {
            TickOutcome::Completed(exit_tokens) => {
                return finalize_process_control_run(
                    SimSeed(seed),
                    ticks,
                    &coord,
                    &exit_tokens,
                    &state_ref,
                );
            }
            TickOutcome::Progressed(accepted) => {
                if let Fact::JobRunning { job, .. } = accepted.payload().clone()
                    && state_ref.borrow_mut().cancel_on_running.remove(&job)
                {
                    drop(retry_store_write(
                        &mut coord,
                        |c| c.request_cancel(job),
                        |c| {
                            check_step_invariants_with_contexts(&c.view(), c.contexts(), capacity)?;
                            check_store_parity(&c.view(), c.store())
                        },
                        &mut store_faults_recovered,
                    )?);
                    check_step_invariants_with_contexts(&coord.view(), coord.contexts(), capacity)
                        .map_err(SimError::Oracle)?;
                    check_store_parity(&coord.view(), coord.store()).map_err(SimError::Oracle)?;
                }
            }
            TickOutcome::ReportRefused { .. } => {}
            TickOutcome::Blocked { .. } => {
                let _ = clock.advance(Duration::from_millis(250));
            }
            TickOutcome::Stuck(_) | TickOutcome::Idle => {
                return Err(SimError::SessionDidNotComplete(outcome.kind()));
            }
        }
    }

    Err(SimError::TickBudgetExceeded { limit: MAX_PCTRL_TICKS })
}

#[cfg(test)]
mod tests {
    use crate::fault::FaultProfile;

    use super::{
        EXPECTED_PROCESS_CONTROL_CONTEXT, build_process_control_workflow, run_process_control_chaos,
    };

    mod build_process_control_workflow {
        use super::*;

        #[test]
        fn constructs_valid_workflow_with_four_terminal_side_branches() {
            let wf = build_process_control_workflow();
            assert!(wf.is_some());
            if let Some(wf) = wf {
                assert_eq!(wf.terminals().len(), 4);
                assert_eq!(wf.net().transitions().len(), 8);
            }
        }
    }

    mod run_process_control_chaos {
        use super::*;

        const REAP_CHECK_MIN: usize = 50;

        #[test]
        fn exercises_all_six_process_control_fault_classes_deterministically() {
            let expected: Vec<String> =
                EXPECTED_PROCESS_CONTROL_CONTEXT.iter().map(|s| (*s).to_owned()).collect();
            let report = run_process_control_chaos(1, FaultProfile::clean());
            assert!(report.is_ok(), "unexpected error: {report:?}");
            if let Ok(rep) = report {
                assert_eq!(rep.final_context_items, expected);
                assert_eq!(rep.spawn_count, 8);
                assert!(rep.group_kill_calls >= 10);
                assert!(rep.direct_kill_calls >= 5);
                assert!(rep.zombie_probe_calls >= 2);
                assert!(rep.group_probe_calls >= REAP_CHECK_MIN);
                assert!(rep.reaped_absent_probe_calls >= 2);
                assert_eq!(rep.cancelled_jobs, 2);
                assert_eq!(rep.failed_jobs, 2);
                assert!(rep.abort_exhaustion_verified);
                assert!(rep.init_cleanup_verified);
                assert_eq!(rep.confluence_trials_passed, 8);
            }
        }
    }
}

#[cfg(test)]
mod proptests {
    use proptest::prelude::*;

    use crate::fault::FaultProfile;

    use super::{
        EXPECTED_PROCESS_CONTROL_CONTEXT, build_process_control_workflow, run_process_control_chaos,
    };

    mod build_process_control_workflow {
        use super::*;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(4))]

            #[test]
            fn workflow_structure_is_deterministic(_seed in any::<u8>()) {
                let wf = build_process_control_workflow();
                prop_assert!(wf.is_some());
            }
        }
    }

    mod run_process_control_chaos {
        use super::*;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(4))]

            #[test]
            fn converges_to_canonical_context_under_random_seeds(seed in 1u64..1000) {
                let expected: Vec<String> =
                    EXPECTED_PROCESS_CONTROL_CONTEXT.iter().map(|s| (*s).to_owned()).collect();
                let rep = run_process_control_chaos(seed, FaultProfile::chaos());
                prop_assert!(rep.is_ok());
                if let Ok(rep) = rep {
                    prop_assert_eq!(rep.final_context_items, expected);
                    prop_assert!(rep.abort_exhaustion_verified);
                    prop_assert!(rep.init_cleanup_verified);
                    prop_assert_eq!(rep.confluence_trials_passed, 8);
                }
            }
        }
    }
}
