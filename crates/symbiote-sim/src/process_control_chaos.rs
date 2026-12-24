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
use core::num::NonZeroU32;
use core::time::Duration;
use std::collections::{BTreeSet, VecDeque};
use std::rc::Rc;
use std::sync::Arc;

use serde_json::json;
use symbiote_adapter_cli::{
    CapabilityTaskRouter, CgroupLeafName, CgroupProcsState, CgroupV2Leaf, CgroupV2Root,
    CliProviderConfig, CliTaskRoute, CliTimeoutSecs, CommandArgs, CommandSpec, CommandStdin,
    ConcurrentCliWorkerPort, ConfirmedTermination, ContainmentTier, GroupKillOutcome,
    GroupProbeStatus, LeaderPollStatus, ProcessError, ProcessExit, ProcessFailure, ProcessRunner,
    ProcessSpawner, ProgramName, PromptText, SessionEscapeStatus, SpawnedProcess, StdProcessRunner,
    SyntheticOutcome, TaskRoute, TaskRouteKey, TerminationProofBasis, WorkingDir,
};
use symbiote_atlas::InMemoryPatternCatalog;
use symbiote_context::ContextStore;
use symbiote_kernel::{CapabilityId, Fact, FailureKind, JobId, SessionId};
use symbiote_petri::{GuardTag, InputPort, PlaceId, Transition, TransitionId, WorkflowNet};
use symbiote_runtime::{
    Coordinator, DeterministicEnv, DispatchedJob, InMemoryEventLogStore, SteeringGuidance,
    TickKind, TickOutcome, WorkerError, WorkerJobOwnership, WorkerPort, WorkerReport,
};
use symbiote_scheduler::{Capacity, CausalFifoRanker, SchedulerPolicy};

use crate::fault::FaultProfile;
use crate::oracle::{
    check_no_secret_echo, check_no_stranded_jobs, check_worker_clean_on_completion,
    check_working_dir_contract,
};
use crate::ports::{
    SimCgroupV2Fs, SimChildScript, SimClock, SimOutputPlan, SimProcessControlPort, SimStdinPlan,
};
use crate::rng::{SimRng, SimSeed};
use crate::scenario::{SimError, build_workflow_net};
use crate::store::{
    FaultyEventLogStore, SimTickStep, all_true, drive_ticks_until_done_dyn, finish_oracle,
    load_and_verify_confluence_with_contexts, record_check, retry_coord_write_with_contexts,
    start_session_with_retries, step_sim_tick_with_store_parity,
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

/// Verification summary returned by [`run_setsid_containment_chaos`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SetsidContainmentReport {
    /// Seed controlling poll counts, store faults, and replay linearizations.
    pub seed: SimSeed,
    /// Enforced [`ContainmentTier`] evaluated in this simulation run.
    pub containment_tier: ContainmentTier,
    /// Total `Coordinator::tick` calls executed.
    pub ticks: usize,
    /// Total `ProcessControlPort::spawn_child` invocations recorded.
    pub spawn_count: usize,
    /// Count of `setsid()`-escaping descendants terminated by full containment.
    pub full_containment_kills: usize,
    /// Count of `setsid()`-escaping descendants still surviving after termination.
    pub surviving_escaped_descendants: usize,
    /// Count of `Fact::JobCancelled` admissions.
    pub cancelled_jobs: usize,
    /// Count of `Fact::JobFailed` admissions.
    pub failed_jobs: usize,
    /// Mechanical proof basis minted for a killed `setsid()`-escaping child.
    pub escapee_witness_basis: TerminationProofBasis,
    /// Containment tier carried by the `setsid()`-escaping child's witness.
    pub escapee_witness_tier: ContainmentTier,
    /// Escape status carried by the `setsid()`-escaping child's witness.
    pub escapee_witness_status: SessionEscapeStatus,
    /// Escape status carried by a same-group child's witness under `containment_tier`.
    pub same_group_witness_status: SessionEscapeStatus,
    /// Containment tier surfaced on completed [`symbiote_adapter_cli::ProcessOutput`].
    pub completed_output_tier: ContainmentTier,
    /// Atomic `cgroup.kill` writes exercised on the simulated Linux cgroup v2 leaf.
    pub cgroup_kill_writes: usize,
    /// Observed `cgroup.procs` state after atomic `cgroup.kill` under full containment.
    pub cgroup_procs_after_kill: Option<CgroupProcsState>,
    /// Live PIDs remaining in the simulated cgroup v2 leaf after `cgroup.kill`.
    pub cgroup_live_pids_after_kill: usize,
    /// Active leaf directories remaining after delegated cgroup v2 cleanup.
    pub cgroup_leaf_count_after_cleanup: usize,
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

    build_workflow_net(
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
        vec![
            Transition::try_atomic(
                TransitionId::const_new::<1>(),
                vec![InputPort::dependency(entry_place, None)],
                vec![alpha_in, beta_in, kill_in, probe_in, init_in, timeout_in],
                CAP_PCTRL_FORK,
            )
            .ok(),
            Transition::try_atomic(
                TransitionId::const_new::<2>(),
                vec![InputPort::dependency(alpha_in, None)],
                vec![alpha_out],
                CAP_PCTRL_MAIN_A,
            )
            .ok(),
            Transition::try_atomic(
                TransitionId::const_new::<3>(),
                vec![InputPort::dependency(beta_in, None)],
                vec![beta_out],
                CAP_PCTRL_MAIN_B,
            )
            .ok(),
            Transition::try_atomic(
                TransitionId::const_new::<4>(),
                vec![InputPort::dependency(alpha_out, None), InputPort::dependency(beta_out, None)],
                vec![exit_place],
                CAP_PCTRL_JOIN,
            )
            .ok(),
            Transition::try_atomic(
                TransitionId::const_new::<5>(),
                vec![InputPort::dependency(kill_in, None)],
                vec![kill_term],
                CAP_PCTRL_SIDE_KILL,
            )
            .ok(),
            Transition::try_atomic(
                TransitionId::const_new::<6>(),
                vec![InputPort::dependency(probe_in, None)],
                vec![probe_term],
                CAP_PCTRL_SIDE_PROBE,
            )
            .ok(),
            Transition::try_atomic(
                TransitionId::const_new::<7>(),
                vec![InputPort::dependency(init_in, None)],
                vec![init_term],
                CAP_PCTRL_SIDE_INIT,
            )
            .ok(),
            Transition::try_atomic(
                TransitionId::const_new::<8>(),
                vec![InputPort::dependency(timeout_in, None)],
                vec![timeout_term],
                CAP_PCTRL_SIDE_TIMEOUT,
            )
            .ok(),
        ],
        entry_place,
        exit_place,
        vec![kill_term, probe_term, init_term, timeout_term],
    )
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StagingMode {
    StandardFaults,
    SetsidContainment(ContainmentTier),
}

struct ProcessControlStagingState {
    worker: SimStdWorker,
    rng: SimRng,
    cancel_on_running: BTreeSet<JobId>,
    mode: StagingMode,
}

struct ProcessControlStagingPort(Rc<RefCell<ProcessControlStagingState>>);

impl ProcessControlStagingPort {
    fn new(worker: SimStdWorker, rng: SimRng, mode: StagingMode) -> Self {
        Self(Rc::new(RefCell::new(ProcessControlStagingState {
            worker,
            rng,
            cancel_on_running: BTreeSet::new(),
            mode,
        })))
    }
}

impl WorkerPort<String> for ProcessControlStagingPort {
    fn dispatch(&mut self, job: DispatchedJob<String>) -> Result<(), WorkerError> {
        self.dispatch_with_guidance(job, &[])
    }

    fn dispatch_with_guidance(
        &mut self,
        job: DispatchedJob<String>,
        guidance: &[SteeringGuidance],
    ) -> Result<(), WorkerError> {
        let mut guard = self.0.borrow_mut();
        let polls = 1 + guard.rng.next_usize_below(2);
        let script = match guard.mode {
            StagingMode::StandardFaults => {
                if job.transition == TransitionId::const_new::<1>() {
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
                }
            }
            StagingMode::SetsidContainment(tier) => {
                if job.transition == TransitionId::const_new::<1>() {
                    script_main_branch("fork", 1, SimStdinPlan::FromSpec)
                        .with_containment_tier(tier)
                } else if job.transition == TransitionId::const_new::<2>() {
                    script_main_branch("main-a", polls, SimStdinPlan::FromSpec)
                        .with_containment_tier(tier)
                } else if job.transition == TransitionId::const_new::<3>() {
                    script_main_branch("main-b", polls, SimStdinPlan::BrokenPipe)
                        .with_containment_tier(tier)
                } else if job.transition == TransitionId::const_new::<4>() {
                    script_main_branch("join", 1, SimStdinPlan::FromSpec)
                        .with_containment_tier(tier)
                } else if job.transition == TransitionId::const_new::<5>()
                    || job.transition == TransitionId::const_new::<6>()
                {
                    let _ = guard.cancel_on_running.insert(job.job_id);
                    SimChildScript::running().with_containment_tier(tier).with_setsid_escapee()
                } else {
                    SimChildScript::running().with_containment_tier(tier).with_setsid_escapee()
                }
            }
        };
        guard.worker.spawner_mut().control_mut().push_child(script);
        guard.worker.dispatch_with_guidance(job, guidance)
    }

    fn send_cancel(&mut self, job: JobId, signal: symbiote_runtime::CancelSignal) {
        self.0.borrow_mut().worker.send_cancel(job, signal);
    }

    fn poll_report(&mut self) -> Option<WorkerReport<String>> {
        self.0.borrow_mut().worker.poll_report()
    }

    fn poll_durable_report(&mut self) -> Option<WorkerReport<String>> {
        self.0.borrow_mut().worker.poll_durable_report()
    }

    fn poll_sequenced_report(&mut self) -> Option<symbiote_runtime::SequencedWorkerReport<String>> {
        self.0.borrow_mut().worker.poll_sequenced_report()
    }

    fn acknowledge_report(&mut self, job: JobId) {
        self.0.borrow_mut().worker.acknowledge_report(job);
    }

    fn unacknowledged_report(&self) -> Option<WorkerReport<String>> {
        self.0.borrow().worker.unacknowledged_report()
    }

    fn unacknowledged_report_seq(&self) -> Option<symbiote_runtime::JobReportSeq> {
        self.0.borrow().worker.unacknowledged_report_seq()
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

    fn verify_session_binding(
        &self,
        expected: symbiote_runtime::SessionBinding,
    ) -> Result<(), symbiote_runtime::WorkerSessionError> {
        self.0.borrow().worker.verify_session_binding(expected)
    }

    fn bind_session(
        &mut self,
        binding: symbiote_runtime::SessionBinding,
    ) -> Result<(), symbiote_runtime::WorkerSessionError> {
        self.0.borrow_mut().worker.bind_session(binding)
    }

    fn session_initial_context(&self) -> Option<&symbiote_context::Context<String>> {
        None
    }

    fn verify_session_binding_with_context(
        &self,
        expected: symbiote_runtime::SessionBinding,
        initial_context: &symbiote_context::Context<String>,
    ) -> Result<(), symbiote_runtime::WorkerSessionError> {
        self.0.borrow().worker.verify_session_binding_with_context(expected, initial_context)
    }

    fn bind_session_with_context(
        &mut self,
        binding: symbiote_runtime::SessionBinding,
        initial_context: &symbiote_context::Context<String>,
    ) -> Result<(), symbiote_runtime::WorkerSessionError> {
        self.0.borrow_mut().worker.bind_session_with_context(binding, initial_context)
    }

    fn restore_job_report_cursor(&mut self, job: JobId, cursor: symbiote_runtime::JobReportCursor) {
        self.0.borrow_mut().worker.restore_job_report_cursor(job, cursor);
    }

    fn deliver_steering_guidance(
        &mut self,
        job: JobId,
        guidance: &[symbiote_runtime::SteeringGuidance],
    ) {
        self.0.borrow_mut().worker.deliver_steering_guidance(job, guidance);
    }

    fn producer_provenance(
        &self,
        job: &DispatchedJob<String>,
    ) -> symbiote_runtime::ProducerProvenance {
        self.0.borrow().worker.producer_provenance(job)
    }

    fn steered_producer_provenance(
        &self,
        job: &DispatchedJob<String>,
        guidance: &[SteeringGuidance],
    ) -> symbiote_runtime::ProducerProvenance {
        self.0.borrow().worker.steered_producer_provenance(job, guidance)
    }
}

fn verify_sync_abort_exhaustion_and_confirmed_init_cleanup() -> (bool, bool) {
    let spec = CommandSpec {
        program: ProgramName::CODEX,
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
    let abort_ok = extract_unconfirmed_stop_handle(runner.run_with_stop_handle(
        &spec,
        Some(CliTimeoutSecs::const_new::<1>()),
        Some(5),
        None,
    ))
    .is_some_and(|mut handle| {
        let mut confirmed_witness: Option<ConfirmedTermination> = None;
        for _ in 0..32 {
            if let Some(witness) = handle.poll_stop_status().termination() {
                confirmed_witness = Some(witness);
                break;
            }
        }
        confirmed_witness.is_some_and(|w| {
            all_true(&[
                w.basis() == TerminationProofBasis::LeaderAndGroupReaped,
                w.is_os_group_confirmed(),
            ])
        })
    });

    let init_ok = is_stdin_writer_failure(&runner.run_with_stop_handle(
        &spec,
        Some(CliTimeoutSecs::const_new::<1>()),
        None,
        None,
    ));
    (abort_ok, init_ok)
}

fn extract_unconfirmed_stop_handle(
    result: Result<Option<symbiote_adapter_cli::ProcessOutput>, ProcessFailure>,
) -> Option<symbiote_adapter_cli::BoxedSpawnedProcess> {
    match result {
        Err(ProcessFailure::Unconfirmed {
            error: ProcessError::UnconfirmedTermination(_),
            stop_handle: Some(handle),
        }) => Some(handle),
        Ok(_) | Err(ProcessFailure::Terminal(_) | ProcessFailure::Unconfirmed { .. }) => None,
    }
}

fn is_stdin_writer_failure(
    result: &Result<Option<symbiote_adapter_cli::ProcessOutput>, ProcessFailure>,
) -> bool {
    matches!(
        result,
        Err(ProcessFailure::Terminal(ProcessError::IoFailed(detail)))
            if detail.contains("stdin writer thread failed")
    )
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
    load_and_verify_confluence_with_contexts(
        coord.store(),
        coord.contexts(),
        seed.as_u64() ^ 0x5043_5452_4C03,
        8,
    )
    .map(|(snapshot, confluence)| {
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

        ProcessControlChaosReport {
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
        }
    })
}

fn drive_process_control_session(
    coord: &mut ProcessControlCoordinator,
    clock: &Arc<SimClock>,
    state_ref: &Rc<RefCell<ProcessControlStagingState>>,
    capacity: Capacity,
    max_ticks: usize,
    store_faults_recovered: &mut usize,
) -> Result<(usize, Vec<symbiote_kernel::KernelToken>), SimError> {
    let mut ticks = 0usize;
    let mut completed_tokens = Vec::new();
    drive_ticks_until_done_dyn(&mut ticks, max_ticks, &mut |tick_count| {
        step_sim_tick_with_store_parity(
            coord,
            capacity,
            tick_count,
            store_faults_recovered,
            false,
            None,
        )
        .and_then(|step| match step {
            SimTickStep::Continue => Ok(false),
            SimTickStep::Completed(exit_tokens) => {
                completed_tokens = exit_tokens;
                Ok(true)
            }
            SimTickStep::Progressed(accepted) => {
                if let Fact::JobRunning { job, .. } = accepted.payload().clone()
                    && state_ref.borrow_mut().cancel_on_running.remove(&job)
                {
                    retry_coord_write_with_contexts(
                        coord,
                        capacity,
                        |c| c.request_cancel(job),
                        store_faults_recovered,
                    )
                    .map(|_| false)
                } else {
                    Ok(false)
                }
            }
            SimTickStep::Blocked(_, _) => {
                let _ = clock.advance(Duration::from_millis(250));
                Ok(false)
            }
        })
    })
    .map(|()| (ticks, completed_tokens))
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
    build_process_control_workflow()
        .ok_or(SimError::SessionDidNotComplete(TickKind::Idle))
        .and_then(|wf| {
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
            let staging = ProcessControlStagingPort::new(
                worker,
                SimRng::from_u64(seed ^ 0x5043_5452_4C01),
                StagingMode::StandardFaults,
            );
            let state_ref = Rc::clone(&staging.0);

            let store =
                FaultyEventLogStore::new(SimSeed(seed ^ 0x5043_5452_4C02), profile.store_fault_pct);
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
            let init = sim_context!("goal");
            start_session_with_retries(
                &mut coord,
                SessionId::const_new::<600>(),
                wf,
                init,
                GuardTag::const_new::<1>(),
                capacity,
                &mut store_faults_recovered,
            )
            .and_then(|()| {
                drive_process_control_session(
                    &mut coord,
                    &clock,
                    &state_ref,
                    capacity,
                    MAX_PCTRL_TICKS,
                    &mut store_faults_recovered,
                )
            })
            .and_then(|(ticks, exit_tokens)| {
                finalize_process_control_run(SimSeed(seed), ticks, &coord, &exit_tokens, &state_ref)
            })
        })
}

#[derive(Default)]
struct SimCgroupLeafStats {
    kill_writes: usize,
    procs_after_kill: Option<CgroupProcsState>,
    live_pids_after_kill: usize,
    leaf_count_after_cleanup: usize,
}

struct SetsidWitnessProbe {
    escapee_basis: TerminationProofBasis,
    escapee_tier: ContainmentTier,
    escapee_status: SessionEscapeStatus,
    same_group_status: SessionEscapeStatus,
    completed_output_tier: ContainmentTier,
    cgroup_stats: SimCgroupLeafStats,
}

fn verify_sim_cgroup_v2_leaf(seed: SimSeed) -> Option<SimCgroupLeafStats> {
    let leader_pid = NonZeroU32::MIN.saturating_add(9_999);
    let escapee_pid = NonZeroU32::MIN.saturating_add(10_000);
    let leaf_name = CgroupLeafName::for_spawn(leader_pid, seed.as_u64());
    let fs = SimCgroupV2Fs::new();
    CgroupV2Root::try_new("/sys/fs/cgroup/symbiote")
        .ok()
        .and_then(|root| CgroupV2Leaf::prepare(&root, &leaf_name, fs.clone()).ok())
        .and_then(|mut leaf| {
            leaf.attach_pid(leader_pid)
                .ok()
                .and_then(|()| {
                    let _added = fs.add_descendant_pid(leaf.leaf_dir(), escapee_pid);
                    leaf.kill_cgroup().ok()
                })
                .and_then(|()| leaf.probe_empty().ok())
                .and_then(|procs| {
                    let live_pids_after_kill = fs.total_live_pids();
                    let kill_writes = fs.kill_writes();
                    leaf.cleanup_leaf().ok().map(|()| SimCgroupLeafStats {
                        kill_writes,
                        procs_after_kill: Some(procs),
                        live_pids_after_kill,
                        leaf_count_after_cleanup: fs.leaf_count(),
                    })
                })
        })
}

fn probe_setsid_witnesses(seed: SimSeed, tier: ContainmentTier) -> Option<SetsidWitnessProbe> {
    let cgroup_stats = match tier {
        ContainmentTier::FullContainment => verify_sim_cgroup_v2_leaf(seed),
        ContainmentTier::ProcessGroupOnly => Some(SimCgroupLeafStats::default()),
    };
    cgroup_stats.and_then(|cgroup_stats| {
        let spec = CommandSpec {
            program: ProgramName::CODEX,
            args: CommandArgs::empty(),
            stdin: CommandStdin::empty(),
            working_dir: None,
        };
        let mut control = SimProcessControlPort::new().with_containment_tier(tier);
        control.push_child(
            SimChildScript::running().with_containment_tier(tier).with_setsid_escapee(),
        );
        control.push_child(SimChildScript::running().with_containment_tier(tier));
        control.push_child(
            SimChildScript::completed(ProcessExit::SUCCESS, b"ok".to_vec(), Vec::new())
                .with_containment_tier(tier),
        );
        let mut runner = StdProcessRunner::with_clock_control_and_timeout(
            Arc::new(SimClock::new()),
            control,
            CliTimeoutSecs::const_new::<1>(),
        );

        let spawn_and_kill = |r: &mut StdProcessRunner<Arc<SimClock>, SimProcessControlPort>| {
            r.spawn(&spec).ok().and_then(|mut handle| {
                handle.kill().ok().and_then(|()| handle.poll_stop_status().termination())
            })
        };
        spawn_and_kill(&mut runner)
            .zip(spawn_and_kill(&mut runner))
            .zip(runner.run(&spec).ok())
            .map(|((w_esc, w_same), completed)| SetsidWitnessProbe {
                escapee_basis: w_esc.basis(),
                escapee_tier: w_esc.containment_tier(),
                escapee_status: w_esc.escape_status(),
                same_group_status: w_same.escape_status(),
                completed_output_tier: completed.containment_tier(),
                cgroup_stats,
            })
    })
}

fn finalize_setsid_containment_run(
    seed: SimSeed,
    tier: ContainmentTier,
    ticks: usize,
    coord: &ProcessControlCoordinator,
    exit_tokens: &[symbiote_kernel::KernelToken],
    state_ref: &Rc<RefCell<ProcessControlStagingState>>,
) -> Result<SetsidContainmentReport, SimError> {
    load_and_verify_confluence_with_contexts(
        coord.store(),
        coord.contexts(),
        seed.as_u64() ^ 0x5345_5453_4944,
        8,
    )
    .and_then(|(snapshot, confluence)| {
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
        let (spawn_count, full_containment_kills, surviving_escaped_descendants) = {
            let guard = state_ref.borrow();
            let ctrl = guard.worker.spawner().control();
            (
                ctrl.spawn_count(),
                ctrl.full_containment_kills(),
                ctrl.surviving_escaped_descendants(),
            )
        };
        probe_setsid_witnesses(seed, tier)
            .ok_or(SimError::SessionDidNotComplete(TickKind::Idle))
            .map(|probe| SetsidContainmentReport {
                seed,
                containment_tier: tier,
                ticks,
                spawn_count,
                full_containment_kills,
                surviving_escaped_descendants,
                cancelled_jobs,
                failed_jobs,
                escapee_witness_basis: probe.escapee_basis,
                escapee_witness_tier: probe.escapee_tier,
                escapee_witness_status: probe.escapee_status,
                same_group_witness_status: probe.same_group_status,
                completed_output_tier: probe.completed_output_tier,
                cgroup_kill_writes: probe.cgroup_stats.kill_writes,
                cgroup_procs_after_kill: probe.cgroup_stats.procs_after_kill,
                cgroup_live_pids_after_kill: probe.cgroup_stats.live_pids_after_kill,
                cgroup_leaf_count_after_cleanup: probe.cgroup_stats.leaf_count_after_cleanup,
                confluence_trials_passed: confluence.trials_passed,
                final_context_items,
            })
    })
}

/// Run the deterministic `setsid()` containment boundary scenario across
/// [`StdProcessRunner`], [`SimProcessControlPort`], [`ConcurrentCliWorkerPort`],
/// [`SimClock`], and [`Coordinator`] for the given [`ContainmentTier`].
///
/// # Errors
///
/// Returns [`SimError`] if any coordinator step, invariant check, store parity
/// check, or context-verified replay confluence trial fails.
pub fn run_setsid_containment_chaos(
    seed: u64,
    tier: ContainmentTier,
    profile: FaultProfile,
) -> Result<SetsidContainmentReport, SimError> {
    build_process_control_workflow()
        .ok_or(SimError::SessionDidNotComplete(TickKind::Idle))
        .and_then(|wf| {
            let clock = Arc::new(SimClock::new());
            let runner = StdProcessRunner::with_clock_control_and_timeout(
                Arc::clone(&clock),
                SimProcessControlPort::new().with_containment_tier(tier),
                CliTimeoutSecs::const_new::<1>(),
            );
            let worker = ConcurrentCliWorkerPort::with_clock(
                CliProviderConfig::codex(),
                runner,
                Arc::clone(&clock),
                Vec::new(),
            );
            let staging = ProcessControlStagingPort::new(
                worker,
                SimRng::from_u64(seed ^ 0x5345_5453_0001),
                StagingMode::SetsidContainment(tier),
            );
            let state_ref = Rc::clone(&staging.0);

            let store =
                FaultyEventLogStore::new(SimSeed(seed ^ 0x5345_5453_0002), profile.store_fault_pct);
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
            let init = sim_context!("goal");
            start_session_with_retries(
                &mut coord,
                SessionId::const_new::<601>(),
                wf,
                init,
                GuardTag::const_new::<1>(),
                capacity,
                &mut store_faults_recovered,
            )
            .and_then(|()| {
                drive_process_control_session(
                    &mut coord,
                    &clock,
                    &state_ref,
                    capacity,
                    MAX_PCTRL_TICKS,
                    &mut store_faults_recovered,
                )
            })
            .and_then(|(ticks, exit_tokens)| {
                finalize_setsid_containment_run(
                    SimSeed(seed),
                    tier,
                    ticks,
                    &coord,
                    &exit_tokens,
                    &state_ref,
                )
            })
        })
}

const CAP_DEADLINE_FORK: CapabilityId = CapabilityId::const_new::<621>();
const CAP_DEADLINE_MAIN: CapabilityId = CapabilityId::const_new::<622>();
const CAP_DEADLINE_HANG: CapabilityId = CapabilityId::const_new::<623>();

/// Verification summary returned by [`run_clock_deadline_and_stop_contract_track`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClockDeadlineContractReport {
    /// Seed controlling retry count and stop-confirmation timing.
    pub seed: SimSeed,
    /// Total `Coordinator::tick` calls executed.
    pub ticks: usize,
    /// Verified that the hanging job did not time out 1ms before its deadline.
    pub no_early_timeout_verified: bool,
    /// Verified that worker ownership stayed `Owned` while stop confirmation remained pending.
    pub ownership_held_until_stop_verified: bool,
    /// Verified that the hanging job terminated strictly as `FailureKind::TimedOut`.
    pub timed_out_count: usize,
    /// Verified that routed `CommandSpec::working_dir` satisfied `check_working_dir_contract`.
    pub working_dir_contracts_verified: usize,
}

fn build_clock_deadline_workflow() -> Option<WorkflowNet<CapabilityId, GuardTag>> {
    let p_entry = PlaceId::const_new::<1>();
    let p_main_in = PlaceId::const_new::<2>();
    let p_hang_in = PlaceId::const_new::<3>();
    let p_exit = PlaceId::const_new::<4>();
    let p_hang_term = PlaceId::const_new::<5>();
    build_workflow_net(
        vec![p_entry, p_main_in, p_hang_in, p_exit, p_hang_term],
        vec![
            Transition::try_atomic(
                TransitionId::const_new::<1>(),
                vec![InputPort::dependency(p_entry, None)],
                vec![p_main_in, p_hang_in],
                CAP_DEADLINE_FORK,
            )
            .ok(),
            Transition::try_atomic(
                TransitionId::const_new::<2>(),
                vec![InputPort::dependency(p_main_in, None)],
                vec![p_exit],
                CAP_DEADLINE_MAIN,
            )
            .ok(),
            Transition::try_atomic(
                TransitionId::const_new::<3>(),
                vec![InputPort::dependency(p_hang_in, None)],
                vec![p_hang_term],
                CAP_DEADLINE_HANG,
            )
            .ok(),
        ],
        p_entry,
        p_exit,
        vec![p_hang_term],
    )
}

fn build_clock_deadline_router(routed_wd: &WorkingDir) -> Option<CapabilityTaskRouter> {
    let mut router = CapabilityTaskRouter::new();
    drop(router.insert(
        TaskRouteKey::root(TransitionId::const_new::<1>(), CAP_DEADLINE_FORK),
        TaskRoute::Synthetic(SyntheticOutcome::new(
            GuardTag::const_new::<1>(),
            sim_context!("fork"),
        )),
    ));
    PromptText::try_new("Execute main branch inside routed working dir.".to_owned()).ok().map(
        |instr| {
            drop(router.insert(
                TaskRouteKey::root(TransitionId::const_new::<2>(), CAP_DEADLINE_MAIN),
                TaskRoute::Cli(CliTaskRoute::new(Some(instr), Some(routed_wd.clone()))),
            ));
            router
        },
    )
}

type DeadlineCoordinator = Coordinator<
    String,
    InMemoryEventLogStore,
    InMemoryPatternCatalog<CapabilityId, GuardTag>,
    ConcurrentCliWorkerPort<StdProcessRunner<Arc<SimClock>, SimProcessControlPort>, Arc<SimClock>>,
    DeterministicEnv,
    CausalFifoRanker,
>;

struct DeadlineRunObs {
    seed: u64,
    ticks: usize,
    hang_job: Option<JobId>,
    pre_deadline_checked: bool,
    ownership_held_during_stop: bool,
    timed_out_count: usize,
    hang_unexpected_count: usize,
}

fn finalize_clock_deadline_run(
    coord: &DeadlineCoordinator,
    exit_tokens: &[symbiote_kernel::KernelToken],
    routed_wd: &WorkingDir,
    secret_sentinel: &str,
    obs: &DeadlineRunObs,
    failure: &mut Option<&'static str>,
) -> ClockDeadlineContractReport {
    let specs = coord.worker().spawner().control().recorded_specs();
    let observed_wd = specs.first().and_then(|s| s.working_dir.as_ref()).map(WorkingDir::as_str);
    let items = exit_tokens
        .first()
        .and_then(|t| coord.contexts().get(*t.data()))
        .map_or_default(|c| c.items().to_vec());
    let joined = items.join(" ");
    let diag_summary = obs
        .hang_job
        .and_then(|hj| coord.worker().failure_diagnostic(hj))
        .map_or("", |d| d.summary());
    record_check(
        failure,
        all_true(&[
            check_no_stranded_jobs(coord.view()).is_ok(),
            check_worker_clean_on_completion(coord.worker(), coord.view()).is_ok(),
            check_working_dir_contract(observed_wd, Some(routed_wd.as_str())).is_ok(),
            check_no_secret_echo(&[joined.as_str(), diag_summary], &[secret_sentinel]).is_ok(),
            !specs.is_empty(),
            obs.pre_deadline_checked,
            obs.ownership_held_during_stop,
            obs.timed_out_count == 1,
            obs.hang_unexpected_count == 0,
            items == vec!["goal".to_owned(), "fork".to_owned(), "main-ok".to_owned()],
        ]),
        "clock_deadline_contract_summary",
    );
    ClockDeadlineContractReport {
        seed: SimSeed(obs.seed),
        ticks: obs.ticks,
        no_early_timeout_verified: obs.pre_deadline_checked,
        ownership_held_until_stop_verified: obs.ownership_held_during_stop,
        timed_out_count: obs.timed_out_count,
        working_dir_contracts_verified: 1,
    }
}

fn build_clock_deadline_coordinator(
    seed: u64,
    routed_wd: &WorkingDir,
    failure: &mut Option<&'static str>,
) -> Option<(DeadlineCoordinator, Arc<SimClock>)> {
    let mut rng = SimRng::from_u64(seed ^ 0x434c_4b5f_4445_4144);
    build_clock_deadline_workflow().zip(build_clock_deadline_router(routed_wd)).map(
        |(wf, router)| {
            let clock = Arc::new(SimClock::new());
            let mut control = SimProcessControlPort::new();
            let main_json = json!({ "outcome": 1, "context_delta": ["main-ok"] }).to_string();
            let main_script =
                SimChildScript::completed(ProcessExit::SUCCESS, main_json.into_bytes(), vec![]);
            let kill_retries = 1 + rng.next_usize_below(2);
            let mut hang_script = SimChildScript::running();
            hang_script.group_kill_outcomes =
                (0..kill_retries).map(|_| Err("transient kill retry".to_owned())).collect();
            hang_script.group_kill_outcomes.push_back(Ok(GroupKillOutcome::Signaled));
            hang_script.group_probe_outcomes =
                VecDeque::from([Ok(GroupProbeStatus::NoLiveMembers)]);
            hang_script.try_wait_outcomes =
                VecDeque::from([Ok(None), Ok(None), Ok(None), Ok(Some(ProcessExit::Signaled))]);
            control.push_child(main_script);
            control.push_child(hang_script);

            let timeout = CliTimeoutSecs::const_new::<2>();
            let runner = StdProcessRunner::with_clock_control_and_timeout(
                Arc::clone(&clock),
                control,
                timeout,
            );
            let worker = ConcurrentCliWorkerPort::with_clock(
                CliProviderConfig::codex().with_timeout_secs(timeout),
                runner,
                Arc::clone(&clock),
                Vec::new(),
            )
            .with_task_router(router);

            let mut coord = Coordinator::new(
                InMemoryEventLogStore::new(),
                InMemoryPatternCatalog::new(),
                worker,
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<4>(), CausalFifoRanker),
                ContextStore::new(),
            );
            record_check(
                failure,
                coord
                    .start_session(
                        SessionId::const_new::<621>(),
                        wf,
                        sim_context!("goal"),
                        GuardTag::const_new::<1>(),
                    )
                    .is_ok(),
                "deadline_start_session",
            );
            (coord, clock)
        },
    )
}

/// Exercise `SimClock` deadline enforcement, stop-confirmation ownership
/// retention, `WorkingDir` routing contract, and secret-echo scanning against
/// real [`ConcurrentCliWorkerPort`] + [`StdProcessRunner`] + [`SimProcessControlPort`].
///
/// # Errors
///
/// Returns [`SimError`] if premature timeout, post-timeout success, premature
/// ownership release, working-dir mismatch, or secret-echo violation occurs.
pub fn run_clock_deadline_and_stop_contract_track(
    seed: u64,
) -> Result<ClockDeadlineContractReport, SimError> {
    let mut failure = None;
    let secret_sentinel = format!("sk-symbiote-secret-{seed:016x}");
    let setup =
        WorkingDir::try_new("worktrees/deadline-main".to_owned()).ok().and_then(|routed_wd| {
            build_clock_deadline_coordinator(seed, &routed_wd, &mut failure)
                .map(|(coord, clock)| (routed_wd, coord, clock))
        });
    record_check(&mut failure, setup.is_some(), "deadline_setup");
    let report = setup.map(|(routed_wd, mut coord, clock)| {
        let mut obs = DeadlineRunObs {
            seed,
            ticks: 0,
            hang_job: None,
            pre_deadline_checked: false,
            ownership_held_during_stop: false,
            timed_out_count: 0,
            hang_unexpected_count: 0,
        };
        let mut clock_phase = 0u8;
        let mut exit_tokens = Vec::new();

        for _ in 0..256 {
            let outcome_opt = coord.tick().ok();
            record_check(&mut failure, outcome_opt.is_some(), "deadline_tick_ok");
            obs.ticks += 1;
            match outcome_opt {
                Some(TickOutcome::Completed(tokens)) => {
                    exit_tokens = tokens;
                    break;
                }
                Some(TickOutcome::Progressed(accepted)) => {
                    if let Fact::JobSubmitted { job, .. } = accepted.payload()
                        && coord
                            .view()
                            .job(*job)
                            .is_some_and(|r| r.transition == TransitionId::const_new::<3>())
                    {
                        obs.hang_job = Some(*job);
                    }
                    if let Fact::JobFailed { job, reason, .. } = accepted.payload() {
                        let is_hang_timeout = all_true(&[
                            Some(*job) == obs.hang_job,
                            *reason == FailureKind::TimedOut,
                        ]);
                        obs.timed_out_count += usize::from(is_hang_timeout);
                        obs.hang_unexpected_count += usize::from(!is_hang_timeout);
                    }
                    if let Fact::JobSucceeded { job, .. } = accepted.payload() {
                        obs.hang_unexpected_count += usize::from(Some(*job) == obs.hang_job);
                    }
                }
                Some(
                    TickOutcome::Blocked { .. }
                    | TickOutcome::ReportRefused { .. }
                    | TickOutcome::ReportDropped { .. }
                    | TickOutcome::Stuck(_)
                    | TickOutcome::Idle,
                )
                | None => {
                    let _ = obs.hang_job.map(|hj| {
                        if clock_phase == 0 {
                            let _ = clock.advance(Duration::from_millis(1999));
                            clock_phase = 1;
                        } else if clock_phase == 1 {
                            obs.pre_deadline_checked = all_true(&[
                                coord.worker().job_ownership(hj) == WorkerJobOwnership::Owned,
                                obs.timed_out_count == 0,
                            ]);
                            let _ = clock.advance(Duration::from_millis(2));
                            clock_phase = 2;
                        } else {
                            obs.ownership_held_during_stop |=
                                coord.worker().job_ownership(hj) == WorkerJobOwnership::Owned;
                            let _ = clock.advance(Duration::from_millis(50));
                        }
                    });
                }
            }
        }

        finalize_clock_deadline_run(
            &coord,
            &exit_tokens,
            &routed_wd,
            &secret_sentinel,
            &obs,
            &mut failure,
        )
    });

    finish_oracle(failure).map(|()| {
        report.unwrap_or(ClockDeadlineContractReport {
            seed: SimSeed(seed),
            ticks: 0,
            no_early_timeout_verified: false,
            ownership_held_until_stop_verified: false,
            timed_out_count: 0,
            working_dir_contracts_verified: 0,
        })
    })
}

/// Verification summary returned by [`run_port_lifecycle_and_orphan_drain_track`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PortLifecycleChaosReport {
    /// Seed controlling orphan retry counts, stop confirmation counts, and redaction secret.
    pub seed: SimSeed,
    /// Number of `DrainWaitKind::OrphanCleanup` virtual waits executed via `SimDrainWaitPort`.
    pub orphan_drain_waits: u64,
    /// Total virtual milliseconds elapsed while draining unconfirmed orphans inline.
    pub orphan_drain_virtual_ms: u64,
    /// Whether `FailedTries::Many` escalation was observed and confirmed stopped inline.
    pub exhausted_backoff_orphan_drained: bool,
    /// Whether `CommandStdin` and `BearerToken` passed exact redaction and partial-secret checks.
    pub redaction_contracts_verified: bool,
    /// Whether crash recovery past a durable deadline ended `InDoubt` and reconciled cleanly.
    pub durable_deadline_crash_verified: bool,
}

struct ScriptedOrphan {
    remaining_refusals: usize,
    require_many: bool,
    saw_many: Arc<std::sync::atomic::AtomicBool>,
}

impl symbiote_adapter_cli::Orphan for ScriptedOrphan {
    fn try_confirm_stopped(&mut self, failed: symbiote_adapter_cli::FailedTries) -> bool {
        if failed == symbiote_adapter_cli::FailedTries::Many {
            self.saw_many.store(true, std::sync::atomic::Ordering::Release);
            return true;
        }
        if self.require_many {
            return false;
        }
        if self.remaining_refusals == 0 {
            true
        } else {
            self.remaining_refusals -= 1;
            false
        }
    }
}

fn verify_virtual_orphan_pool_drain(
    rng: &mut SimRng,
    failure: &mut Option<&'static str>,
) -> (u64, u64, bool) {
    use std::sync::atomic::{AtomicBool, Ordering};

    use symbiote_adapter_cli::{OrphanDrainStep, OrphanPool};
    use symbiote_runtime::{DrainWaitKind, ManualClock};

    use crate::ports::SimDrainWaitPort;

    let clock = Arc::new(ManualClock::new());
    let wait_port = SimDrainWaitPort::with_clock(Arc::clone(&clock));
    let pool = OrphanPool::with_clock_and_wait(Arc::clone(&clock), wait_port);
    let quick_refusals = 1 + rng.next_usize_below(3);
    let saw_many = Arc::new(AtomicBool::new(false));
    let saw_quick = Arc::new(AtomicBool::new(false));

    record_check(failure, pool.drain_step() == OrphanDrainStep::Empty, "orphan_empty_initial");
    pool.adopt_inline(Box::new(ScriptedOrphan {
        remaining_refusals: quick_refusals,
        require_many: false,
        saw_many: Arc::clone(&saw_quick),
    }));
    pool.adopt_inline(Box::new(ScriptedOrphan {
        remaining_refusals: 0,
        require_many: true,
        saw_many: Arc::clone(&saw_many),
    }));
    record_check(failure, pool.admits_new_run_inline(), "orphan_admits_below_ceiling");
    record_check(failure, pool.orphan_count() == 2, "orphan_two_adopted");

    let first_step = pool.drain_step();
    let drained = pool.drain_until_empty(512);
    let waits = pool.wait().wait_count(DrainWaitKind::OrphanCleanup);
    let waited_ms = pool.wait().total_waited_millis();
    let escalated = saw_many.load(Ordering::Acquire);
    record_check(
        failure,
        all_true(&[
            first_step == OrphanDrainStep::Tried,
            drained,
            pool.orphan_count() == 0,
            pool.drain_step() == OrphanDrainStep::Empty,
            waits > 0,
            waited_ms >= 10_000,
            escalated,
        ]),
        "orphan_virtual_drain_contract",
    );
    (waits, waited_ms, escalated)
}

fn verify_secret_redaction_contracts(seed: u64, failure: &mut Option<&'static str>) -> bool {
    use crate::oracle::{check_exact_redacted_format, check_no_partial_secret_echo};

    let secret = format!("sk-symbiote-canary-{seed:016x}");
    let stdin_ok = CommandStdin::try_new(secret.clone()).is_ok_and(|stdin| {
        let disp = stdin.to_string();
        let dbg = format!("{stdin:?}");
        let expected_disp = format!("<redacted {} bytes>", secret.len());
        let expected_dbg = format!("CommandStdin({expected_disp})");
        all_true(&[
            check_exact_redacted_format(&disp, &dbg, &expected_disp, &expected_dbg).is_ok(),
            check_no_partial_secret_echo(&[disp.as_str(), dbg.as_str()], &[secret.as_str()], 6)
                .is_ok(),
        ])
    });
    let bearer_ok = symbiote_adapter_llm::BearerToken::try_new(secret.clone()).is_ok_and(|tok| {
        let dbg = format!("{tok:?}");
        all_true(&[
            check_no_partial_secret_echo(&[dbg.as_str()], &[secret.as_str()], 6).is_ok(),
            tok.expose_secret() == secret,
        ])
    });
    let ok = all_true(&[stdin_ok, bearer_ok]);
    record_check(failure, ok, "exact_redaction_contracts");
    ok
}

fn build_deadline_crash_worker(
    clock: &Arc<SimClock>,
    timeout: CliTimeoutSecs,
    script: SimChildScript,
) -> ConcurrentCliWorkerPort<StdProcessRunner<Arc<SimClock>, SimProcessControlPort>, Arc<SimClock>>
{
    let mut control = SimProcessControlPort::new();
    control.push_child(script);
    let runner =
        StdProcessRunner::with_clock_control_and_timeout(Arc::clone(clock), control, timeout);
    ConcurrentCliWorkerPort::with_clock(
        CliProviderConfig::codex().with_timeout_secs(timeout),
        runner,
        Arc::clone(clock),
        Vec::new(),
    )
}

fn verify_durable_deadline_crash_recovery(seed: u64, failure: &mut Option<&'static str>) -> bool {
    let wf_opt = symbiote_atlas::sequence(vec![CapabilityId::const_new::<631>()]).ok();
    let ok = wf_opt.is_some_and(|wf| {
        let clock = Arc::new(SimClock::with_origin(
            symbiote_runtime::MonotonicInstant::ZERO,
            symbiote_kernel::EpochMillis::from_millis(1_000_000 + (seed % 1000)),
        ));
        let timeout = CliTimeoutSecs::const_new::<2>();
        let mut hang = SimChildScript::running();
        hang.group_kill_outcomes = VecDeque::from([Ok(GroupKillOutcome::Signaled)]);
        hang.group_probe_outcomes = VecDeque::from([Ok(GroupProbeStatus::NoLiveMembers)]);
        hang.try_wait_outcomes = VecDeque::from([Ok(Some(ProcessExit::Signaled))]);
        let mut coord = Coordinator::new(
            InMemoryEventLogStore::new(),
            InMemoryPatternCatalog::new(),
            build_deadline_crash_worker(&clock, timeout, hang),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            ContextStore::new(),
        );
        let started = coord
            .start_session(
                SessionId::const_new::<631>(),
                wf,
                sim_context!("deadline-crash"),
                GuardTag::const_new::<1>(),
            )
            .is_ok();
        let mut job_id = None;
        for _ in 0..4 {
            if let Ok(TickOutcome::Progressed(acc)) = coord.tick()
                && let Fact::JobSubmitted { job, deadline_epoch_ms: Some(_), .. } = acc.payload()
            {
                job_id = Some(*job);
            }
        }
        let store = coord.store().clone();
        let contexts = coord.contexts().clone();
        drop(coord);
        let _ = clock.advance(Duration::from_secs(5));

        let ok_json = json!({ "outcome": 1, "context_delta": ["recovered"] }).to_string();
        let fresh_worker = build_deadline_crash_worker(
            &clock,
            timeout,
            SimChildScript::completed(ProcessExit::SUCCESS, ok_json.into_bytes(), vec![]),
        );
        let recovered = Coordinator::recover(
            store,
            InMemoryPatternCatalog::new(),
            fresh_worker,
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            contexts,
        )
        .ok();
        let recovered_done = job_id.zip(recovered).is_some_and(|(jid, mut rec)| {
            let marked = rec.mark_in_doubt(jid).is_ok();
            let ev_opt = rec
                .record_retry_evidence(
                    jid,
                    symbiote_kernel::RetrySafetyEvidence::explicit_policy(
                        symbiote_kernel::RetryWitnessId::from(jid),
                    ),
                )
                .ok();
            let retried = ev_opt.is_some_and(|ev| rec.retry_job(jid, ev.id()).is_ok());
            let mut completed = false;
            for _ in 0..32 {
                if let Ok(TickOutcome::Completed(_)) = rec.tick() {
                    completed = true;
                    break;
                }
            }
            all_true(&[
                marked,
                retried,
                completed,
                check_no_stranded_jobs(rec.view()).is_ok(),
                check_worker_clean_on_completion(rec.worker(), rec.view()).is_ok(),
            ])
        });
        all_true(&[started, recovered_done])
    });
    record_check(failure, ok, "durable_deadline_crash_recovery");
    ok
}

/// Exercise deterministic virtual-time `OrphanPool` inline draining via
/// [`crate::ports::SimDrainWaitPort`], exact `CommandStdin`/`BearerToken`
/// redaction contracts, and concurrent-worker durable-deadline crash recovery
/// under [`SimClock`] with zero wall-clock sleeps.
///
/// # Errors
///
/// Returns [`SimError`] if any orphan drain, redaction, or deadline recovery
/// oracle fails.
pub fn run_port_lifecycle_and_orphan_drain_track(
    seed: u64,
) -> Result<PortLifecycleChaosReport, SimError> {
    let mut rng = SimRng::from_u64(seed ^ 0x504f_5254_4c49_4645);
    let mut failure = None;
    let (orphan_drain_waits, orphan_drain_virtual_ms, exhausted_backoff_orphan_drained) =
        verify_virtual_orphan_pool_drain(&mut rng, &mut failure);
    let redaction_contracts_verified = verify_secret_redaction_contracts(seed, &mut failure);
    let durable_deadline_crash_verified =
        verify_durable_deadline_crash_recovery(seed, &mut failure);
    finish_oracle(failure).map(|()| PortLifecycleChaosReport {
        seed: SimSeed(seed),
        orphan_drain_waits,
        orphan_drain_virtual_ms,
        exhausted_backoff_orphan_drained,
        redaction_contracts_verified,
        durable_deadline_crash_verified,
    })
}

#[cfg(test)]
#[path = "../tests/unit/process_control_chaos.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/process_control_chaos.rs"]
mod proptests;
