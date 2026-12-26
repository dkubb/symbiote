//! Concurrent `ConcurrentCliWorkerPort` and `ConcurrentOpenResponsesWorkerPort`
//! chaos scenarios exercising true parallel in-flight execution, `CancelPending`
//! retry loops, `CapabilityTaskRouter` synthetic and routed CLI execution,
//! threaded spawners, `FaultyEventLogStore`, mid-flight `Coordinator::recover`,
//! and context-verified replay confluence.

use core::cell::RefCell;
use core::fmt;
use core::num::NonZeroU16;
use core::str::FromStr;
use core::sync::atomic::AtomicBool;
use std::collections::{BTreeSet, VecDeque};
use std::rc::Rc;

use serde_json::json;
use symbiote_adapter_cli::{
    CapabilityTaskRouter, CliExecutionMode, CliProviderConfig, CliProviderKind, CliTaskRoute,
    CommandArgs, CommandSpec, CommandStdin, ConcurrentCliWorkerPort, ExitCode, FakeProcessRunner,
    ProcessError, ProcessExit, ProcessOutput, ProcessRunner, ProcessSpawner, ProgramName,
    PromptText, SpawnedProcess, StdProcessRunner, SyntheticOutcome, TaskRoute, TaskRouteKey,
    ThreadedProcessSpawner, WorkingDir,
};
use symbiote_adapter_llm::{
    BearerToken, ConcurrentOpenResponsesWorkerPort, CurlHttpTransport, EndpointUrl,
    FakeHttpTransport, HttpBody, HttpHeader, HttpHeaderName, HttpHeaderPlainValue, HttpHeaderValue,
    HttpHeaders, HttpRequest, HttpResponse, HttpResponseBody, HttpStatusCode, HttpTransport,
    HttpTransportSpawner, ModelName, OpenResponsesConfig, SpawnedHttpRequest, SystemInstructions,
    ThreadedHttpTransportSpawner, TimeoutSecs, TransportError,
};
use symbiote_atlas::{InMemoryPatternCatalog, PatternId};
use symbiote_context::{Context, ContextStore};
use symbiote_kernel::{CapabilityId, ExecutionView, Fact, JobId, SessionId};
use symbiote_petri::{GuardTag, InputPort, PlaceId, Transition, TransitionId, WorkflowNet};
use symbiote_runtime::{
    ArtifactStore, ClockPort as _, Coordinator, DeterministicEnv, DispatchedJob, EventLogStore,
    InMemoryEventLogStore, SteeringGuidance, SystemClock, TickKind, TickOutcome, WorkerError,
    WorkerJobOwnership, WorkerPort, WorkerReport,
};
use symbiote_scheduler::{Capacity, CausalFifoRanker, SchedulerPolicy};

use crate::fault::FaultProfile;
use crate::oracle::{
    OracleError, verify_producer_provenance, verify_replay_confluence_with_contexts,
};
use crate::rng::{SimRng, SimSeed};
use crate::scenario::{SimError, build_workflow_net};
use crate::store::{
    FaultyEventLogStore, SimTickStep, all_true, drive_ticks_until_done_dyn, ensure_oracle,
    load_snapshot_for_sim, retry_coord_write_with_contexts, start_session_with_retries,
    step_sim_tick_with_store_parity, verify_coord_step_with_contexts_and_parity,
};

/// Capability identifier for the concurrent adapter fork `Transition`.
pub const CAP_CONC_FORK: CapabilityId = CapabilityId::const_new::<501>();
/// Capability identifier for parallel main branch A (routed with custom instructions + working dir).
pub const CAP_CONC_WORK_A: CapabilityId = CapabilityId::const_new::<502>();
/// Capability identifier for parallel main branch B (routed with working dir override).
pub const CAP_CONC_WORK_B: CapabilityId = CapabilityId::const_new::<503>();
/// Capability identifier for parallel main branch C (unrouted default CLI/HTTP prompt).
pub const CAP_CONC_WORK_C: CapabilityId = CapabilityId::const_new::<504>();
/// Capability identifier for the concurrent adapter join `Transition`.
pub const CAP_CONC_JOIN: CapabilityId = CapabilityId::const_new::<505>();
/// Capability identifier for isolated `Terminal` side-branch 1 (`CancelPending` retry target).
pub const CAP_CONC_SIDE_1: CapabilityId = CapabilityId::const_new::<511>();
/// Capability identifier for isolated `Terminal` side-branch 2 (spawn / transport error target).
pub const CAP_CONC_SIDE_2: CapabilityId = CapabilityId::const_new::<512>();
/// Capability identifier for isolated `Terminal` side-branch 3 (natural finish during `CancelPending`).
pub const CAP_CONC_SIDE_3: CapabilityId = CapabilityId::const_new::<513>();

/// Canonical root `exit` `Context` produced by concurrent CLI and `OpenResponses` chaos runs.
pub const EXPECTED_CONCURRENT_CONTEXT: [&str; 6] =
    ["goal", "fork", "work-a", "work-b", "work-c", "join"];

const MAX_CONC_TICKS: usize = 1024;
const MAX_CONC_CRASHES: usize = 8;

/// Verification summary returned by [`run_concurrent_cli_adapter_chaos`] and
/// [`run_concurrent_llm_adapter_chaos`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConcurrentAdapterChaosReport {
    /// Seed controlling latency, cancel-retry counts, fault arms, and crash timing.
    pub seed: SimSeed,
    /// Total `Coordinator::tick` calls executed.
    pub ticks: usize,
    /// Peak simultaneously in-flight jobs observed inside the concurrent worker port.
    pub peak_in_flight: usize,
    /// Count of `TickOutcome::Blocked` polling ticks observed while background jobs executed.
    pub blocked_ticks: usize,
    /// Count of transient `kill()` / `cancel()` errors injected to force `CancelPending` retries.
    pub cancel_retry_faults_injected: usize,
    /// Mid-flight `Coordinator::recover` crashes survived.
    pub crashes_recovered: usize,
    /// Transient `EventLogStore` persistence faults survived.
    pub store_faults_recovered: usize,
    /// Count of `Fact::JobCancelled` admissions.
    pub cancelled_jobs: usize,
    /// Count of `Fact::JobFailed` admissions (any `FailureKind`).
    pub failed_jobs: usize,
    /// Whether the threaded spawner smoke check (`ThreadedProcessSpawner` / `ThreadedHttpTransportSpawner`) passed.
    pub threaded_spawner_verified: bool,
    /// Randomized causal linearizations verified via `verify_replay_confluence_with_contexts`.
    pub confluence_trials_passed: usize,
    /// Persisted `Fact::JobSubmitted.deadline_epoch_ms` values in admission order.
    pub submitted_deadlines: Vec<Option<symbiote_kernel::EpochMillis>>,
    /// Final `Context` items carried by the root `exit` `Token`.
    pub final_context_items: Vec<String>,
}

/// Build the 3-way parallel + 3-side-branch `WorkflowNet` for concurrent adapter chaos.
#[must_use]
pub fn build_concurrent_adapter_workflow() -> Option<WorkflowNet<CapabilityId, GuardTag>> {
    let p_entry = PlaceId::const_new::<1>();
    let alpha_in = PlaceId::const_new::<2>();
    let beta_in = PlaceId::const_new::<3>();
    let gamma_in = PlaceId::const_new::<4>();
    let alpha_out = PlaceId::const_new::<5>();
    let beta_out = PlaceId::const_new::<6>();
    let gamma_out = PlaceId::const_new::<7>();
    let p_exit = PlaceId::const_new::<8>();
    let p_s1_in = PlaceId::const_new::<9>();
    let p_s1_term = PlaceId::const_new::<10>();
    let p_s2_in = PlaceId::const_new::<11>();
    let p_s2_term = PlaceId::const_new::<12>();
    let p_s3_in = PlaceId::const_new::<13>();
    let p_s3_term = PlaceId::const_new::<14>();

    build_workflow_net(
        vec![
            p_entry, alpha_in, beta_in, gamma_in, alpha_out, beta_out, gamma_out, p_exit, p_s1_in,
            p_s1_term, p_s2_in, p_s2_term, p_s3_in, p_s3_term,
        ],
        vec![
            Transition::try_atomic(
                TransitionId::const_new::<1>(),
                vec![InputPort::dependency(p_entry, None)],
                vec![alpha_in, beta_in, gamma_in, p_s1_in, p_s2_in, p_s3_in],
                CAP_CONC_FORK,
            )
            .ok(),
            Transition::try_atomic(
                TransitionId::const_new::<2>(),
                vec![InputPort::dependency(alpha_in, None)],
                vec![alpha_out],
                CAP_CONC_WORK_A,
            )
            .ok(),
            Transition::try_atomic(
                TransitionId::const_new::<3>(),
                vec![InputPort::dependency(beta_in, None)],
                vec![beta_out],
                CAP_CONC_WORK_B,
            )
            .ok(),
            Transition::try_atomic(
                TransitionId::const_new::<4>(),
                vec![InputPort::dependency(gamma_in, None)],
                vec![gamma_out],
                CAP_CONC_WORK_C,
            )
            .ok(),
            Transition::try_atomic(
                TransitionId::const_new::<5>(),
                vec![
                    InputPort::dependency(alpha_out, None),
                    InputPort::dependency(beta_out, None),
                    InputPort::dependency(gamma_out, None),
                ],
                vec![p_exit],
                CAP_CONC_JOIN,
            )
            .ok(),
            Transition::try_atomic(
                TransitionId::const_new::<6>(),
                vec![InputPort::dependency(p_s1_in, None)],
                vec![p_s1_term],
                CAP_CONC_SIDE_1,
            )
            .ok(),
            Transition::try_atomic(
                TransitionId::const_new::<7>(),
                vec![InputPort::dependency(p_s2_in, None)],
                vec![p_s2_term],
                CAP_CONC_SIDE_2,
            )
            .ok(),
            Transition::try_atomic(
                TransitionId::const_new::<8>(),
                vec![InputPort::dependency(p_s3_in, None)],
                vec![p_s3_term],
                CAP_CONC_SIDE_3,
            )
            .ok(),
        ],
        p_entry,
        p_exit,
        vec![p_s1_term, p_s2_term, p_s3_term],
    )
}

struct SharedPort<W>(Rc<RefCell<W>>);

impl<W> Clone for SharedPort<W> {
    fn clone(&self) -> Self {
        Self(Rc::clone(&self.0))
    }
}

impl<W> SharedPort<W> {
    fn new(inner: W) -> Self {
        Self(Rc::new(RefCell::new(inner)))
    }
}

impl<W: WorkerPort<String>> WorkerPort<String> for SharedPort<W> {
    fn dispatch(&mut self, job: DispatchedJob<String>) -> Result<(), WorkerError> {
        self.0.borrow_mut().dispatch(job)
    }

    fn dispatch_with_guidance(
        &mut self,
        job: DispatchedJob<String>,
        guidance: &[SteeringGuidance],
    ) -> Result<(), WorkerError> {
        self.0.borrow_mut().dispatch_with_guidance(job, guidance)
    }

    fn send_cancel(&mut self, job: JobId, signal: symbiote_runtime::CancelSignal) {
        self.0.borrow_mut().send_cancel(job, signal);
    }

    fn poll_report(&mut self) -> Option<WorkerReport<String>> {
        self.0.borrow_mut().poll_report()
    }

    fn poll_durable_report(&mut self) -> Option<WorkerReport<String>> {
        self.0.borrow_mut().poll_durable_report()
    }

    fn poll_sequenced_report(&mut self) -> Option<symbiote_runtime::SequencedWorkerReport<String>> {
        self.0.borrow_mut().poll_sequenced_report()
    }

    fn acknowledge_report(&mut self, job: JobId) {
        self.0.borrow_mut().acknowledge_report(job);
    }

    fn unacknowledged_report(&self) -> Option<WorkerReport<String>> {
        self.0.borrow().unacknowledged_report()
    }

    fn unacknowledged_report_seq(&self) -> Option<symbiote_runtime::JobReportSeq> {
        self.0.borrow().unacknowledged_report_seq()
    }

    fn job_ownership(&self, job: JobId) -> WorkerJobOwnership {
        self.0.borrow().job_ownership(job)
    }

    fn next_job_deadline(
        &self,
        target: symbiote_runtime::JobDeadlineTarget,
    ) -> Option<symbiote_kernel::EpochMillis> {
        self.0.borrow().next_job_deadline(target)
    }

    fn current_epoch_millis(&self) -> Option<symbiote_kernel::EpochMillis> {
        self.0.borrow().current_epoch_millis()
    }

    fn session_binding(&self) -> Option<symbiote_runtime::SessionBinding> {
        self.0.borrow().session_binding()
    }

    fn retention_state(&self) -> symbiote_runtime::WorkerRetentionState {
        self.0.borrow().retention_state()
    }

    fn verify_session_binding(
        &self,
        expected: symbiote_runtime::SessionBinding,
    ) -> Result<(), symbiote_runtime::WorkerSessionError> {
        self.0.borrow().verify_session_binding(expected)
    }

    fn bind_session(
        &mut self,
        binding: symbiote_runtime::SessionBinding,
    ) -> Result<(), symbiote_runtime::WorkerSessionError> {
        self.0.borrow_mut().bind_session(binding)
    }

    fn session_initial_context(&self) -> Option<&symbiote_context::Context<String>> {
        None
    }

    fn verify_session_binding_with_context(
        &self,
        expected: symbiote_runtime::SessionBinding,
        initial_context: &symbiote_context::Context<String>,
    ) -> Result<(), symbiote_runtime::WorkerSessionError> {
        self.0.borrow().verify_session_binding_with_context(expected, initial_context)
    }

    fn bind_session_with_context(
        &mut self,
        binding: symbiote_runtime::SessionBinding,
        initial_context: &symbiote_context::Context<String>,
    ) -> Result<(), symbiote_runtime::WorkerSessionError> {
        self.0.borrow_mut().bind_session_with_context(binding, initial_context)
    }

    fn restore_job_report_cursor(&mut self, job: JobId, cursor: symbiote_runtime::JobReportCursor) {
        self.0.borrow_mut().restore_job_report_cursor(job, cursor);
    }

    fn deliver_steering_guidance(
        &mut self,
        job: JobId,
        guidance: &[symbiote_runtime::SteeringGuidance],
    ) {
        self.0.borrow_mut().deliver_steering_guidance(job, guidance);
    }

    fn producer_provenance(
        &self,
        job: &DispatchedJob<String>,
    ) -> symbiote_runtime::ProducerProvenance {
        self.0.borrow().producer_provenance(job)
    }

    fn steered_producer_provenance(
        &self,
        job: &DispatchedJob<String>,
        guidance: &[SteeringGuidance],
    ) -> symbiote_runtime::ProducerProvenance {
        self.0.borrow().steered_producer_provenance(job, guidance)
    }
}

#[derive(Debug)]
struct ScriptedProcessHandle {
    polls_remaining: usize,
    cancel_errors_remaining: usize,
    outcome: Option<Result<ProcessOutput, ProcessError>>,
    killed: bool,
}

impl SpawnedProcess for ScriptedProcessHandle {
    fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
        if self.killed {
            return Ok(Some(ProcessOutput::new(
                ProcessExit::Signaled,
                String::new(),
                "killed".to_owned(),
            )));
        }
        if self.polls_remaining > 0 {
            self.polls_remaining -= 1;
            return Ok(None);
        }
        match self.outcome.take() {
            Some(Ok(output)) => Ok(Some(output)),
            Some(Err(err)) => Err(err),
            None => Ok(None),
        }
    }

    fn kill(&mut self) -> Result<(), ProcessError> {
        if self.cancel_errors_remaining > 0 {
            self.cancel_errors_remaining -= 1;
            return Err(ProcessError::IoFailed("transient kill EAGAIN".to_owned()));
        }
        self.killed = true;
        Ok(())
    }
}

#[derive(Debug, Default)]
struct ChaosProcessSpawner {
    queue: VecDeque<Result<ScriptedProcessHandle, ProcessError>>,
    spawned_count: usize,
}

impl ChaosProcessSpawner {
    fn push_handle(&mut self, handle: ScriptedProcessHandle) {
        self.queue.push_back(Ok(handle));
    }

    fn push_spawn_error(&mut self, err: ProcessError) {
        self.queue.push_back(Err(err));
    }
}

impl ProcessSpawner for ChaosProcessSpawner {
    type Handle = ScriptedProcessHandle;

    fn spawn(&mut self, _spec: &CommandSpec) -> Result<Self::Handle, ProcessError> {
        self.spawned_count += 1;
        self.queue.pop_front().unwrap_or(Err(ProcessError::NoScriptedResponse))
    }
}

#[derive(Debug)]
struct ScriptedHttpHandle {
    polls_remaining: usize,
    cancel_errors_remaining: usize,
    outcome: Option<Result<HttpResponse, TransportError>>,
    cancelled: bool,
}

impl SpawnedHttpRequest for ScriptedHttpHandle {
    fn try_poll(&mut self) -> Result<Option<HttpResponse>, TransportError> {
        if self.cancelled {
            return Err(TransportError::IoFailed("already cancelled".to_owned()));
        }
        if self.polls_remaining > 0 {
            self.polls_remaining -= 1;
            return Ok(None);
        }
        match self.outcome.take() {
            Some(Ok(resp)) => Ok(Some(resp)),
            Some(Err(err)) => Err(err),
            None => Ok(None),
        }
    }

    fn cancel(&mut self) -> Result<(), TransportError> {
        if self.cancel_errors_remaining > 0 {
            self.cancel_errors_remaining -= 1;
            return Err(TransportError::IoFailed("transient cancel socket busy".to_owned()));
        }
        self.cancelled = true;
        Ok(())
    }
}

#[derive(Debug, Default)]
struct ChaosHttpSpawner {
    queue: VecDeque<Result<ScriptedHttpHandle, TransportError>>,
    spawned_count: usize,
}

impl ChaosHttpSpawner {
    fn push_handle(&mut self, handle: ScriptedHttpHandle) {
        self.queue.push_back(Ok(handle));
    }

    fn push_spawn_error(&mut self, err: TransportError) {
        self.queue.push_back(Err(err));
    }
}

impl HttpTransportSpawner for ChaosHttpSpawner {
    type Handle = ScriptedHttpHandle;

    fn spawn_post_json(&mut self, _request: &HttpRequest) -> Result<Self::Handle, TransportError> {
        self.spawned_count += 1;
        self.queue.pop_front().unwrap_or(Err(TransportError::NoScriptedResponse))
    }
}

fn build_cli_task_router() -> CapabilityTaskRouter {
    let mut router = CapabilityTaskRouter::new();
    let fork_ctx = sim_context!("fork");
    let join_ctx = sim_context!("join");
    drop(router.insert(
        TaskRouteKey::root(TransitionId::const_new::<1>(), CAP_CONC_FORK),
        TaskRoute::Synthetic(SyntheticOutcome::new(GuardTag::const_new::<1>(), fork_ctx)),
    ));
    drop(router.insert(
        TaskRouteKey::root(TransitionId::const_new::<5>(), CAP_CONC_JOIN),
        TaskRoute::Synthetic(SyntheticOutcome::new(GuardTag::const_new::<1>(), join_ctx)),
    ));
    let _ = PromptText::try_new("Execute parallel task A in isolated worktree.".to_owned())
        .ok()
        .zip(WorkingDir::try_new("worktrees/task-a".to_owned()).ok())
        .map(|(instr, dir_a)| {
            drop(router.insert(
                TaskRouteKey::root(TransitionId::const_new::<2>(), CAP_CONC_WORK_A),
                TaskRoute::Cli(CliTaskRoute::new(Some(instr), Some(dir_a))),
            ));
        });
    let _ = WorkingDir::try_new("worktrees/task-b".to_owned()).ok().map(|dir_b| {
        drop(router.insert(
            TaskRouteKey::root(TransitionId::const_new::<3>(), CAP_CONC_WORK_B),
            TaskRoute::Cli(CliTaskRoute::with_working_dir(dir_b)),
        ));
    });
    router
}

fn format_cli_ok_stdout(provider: CliProviderKind, delta: &str) -> String {
    let payload = json!({ "outcome": 1, "context_delta": [delta] });
    match provider {
        CliProviderKind::Agy => {
            json!({ "status": "SUCCESS", "structured_output": payload }).to_string()
        }
        CliProviderKind::Codex => {
            json!({ "type": "agent_message", "text": payload.to_string() }).to_string()
        }
    }
}

fn format_llm_ok_body(delta: &str) -> String {
    let payload = json!({ "outcome": 1, "context_delta": [delta] }).to_string();
    json!({
        "id": "resp_conc",
        "status": "completed",
        "output": [{
            "type": "message",
            "content": [{ "type": "output_text", "text": payload }]
        }]
    })
    .to_string()
}

fn stage_concurrent_cli_job(
    port: &mut ConcurrentCliWorkerPort<ChaosProcessSpawner, symbiote_runtime::ManualClock>,
    job: JobId,
    cap: CapabilityId,
    provider: CliProviderKind,
    rng: &mut SimRng,
    cancel_on_running: &mut BTreeSet<JobId>,
    cancel_retry_faults: &mut usize,
) {
    // Synthetic capabilities never invoke ProcessSpawner.
    if cap == CAP_CONC_FORK || cap == CAP_CONC_JOIN {
        return;
    }
    let work_delta = if cap == CAP_CONC_WORK_A {
        Some("work-a")
    } else if cap == CAP_CONC_WORK_B {
        Some("work-b")
    } else if cap == CAP_CONC_WORK_C {
        Some("work-c")
    } else {
        None
    };
    if let Some(delta) = work_delta {
        let polls = 1 + rng.next_usize_below(4);
        port.spawner_mut().push_handle(ScriptedProcessHandle {
            polls_remaining: polls,
            cancel_errors_remaining: 0,
            outcome: Some(Ok(ProcessOutput::new(
                ProcessExit::SUCCESS,
                format_cli_ok_stdout(provider, delta),
                String::new(),
            ))),
            killed: false,
        });
        return;
    }

    if cap == CAP_CONC_SIDE_1 {
        let _ = cancel_on_running.insert(job);
        let cancel_errs = 1 + rng.next_usize_below(3);
        *cancel_retry_faults += cancel_errs;
        port.spawner_mut().push_handle(ScriptedProcessHandle {
            polls_remaining: 16,
            cancel_errors_remaining: cancel_errs,
            outcome: Some(Ok(ProcessOutput::new(
                ProcessExit::SUCCESS,
                format_cli_ok_stdout(provider, "side-1"),
                String::new(),
            ))),
            killed: false,
        });
    } else if cap == CAP_CONC_SIDE_2 {
        if rng.chance_percent(50) {
            port.spawner_mut().push_spawn_error(ProcessError::SpawnFailed {
                program: provider.default_program().as_str().to_owned(),
                detail: "simulated immediate spawn failure".to_owned(),
            });
        } else {
            port.spawner_mut().push_handle(ScriptedProcessHandle {
                polls_remaining: 1 + rng.next_usize_below(3),
                cancel_errors_remaining: 0,
                outcome: Some(Err(ProcessError::IoFailed("simulated wait I/O error".to_owned()))),
                killed: false,
            });
        }
    } else {
        // Side 3: transient kill failure while process completes naturally on the next poll!
        let _ = cancel_on_running.insert(job);
        *cancel_retry_faults += 2;
        port.spawner_mut().push_handle(ScriptedProcessHandle {
            polls_remaining: 1,
            cancel_errors_remaining: 5,
            outcome: Some(Ok(ProcessOutput::new(
                ProcessExit::Exited(ExitCode::const_new::<7>()),
                String::new(),
                "finished while cancel pending".to_owned(),
            ))),
            killed: false,
        });
    }
}

fn stage_concurrent_llm_job(
    port: &mut ConcurrentOpenResponsesWorkerPort<ChaosHttpSpawner, symbiote_runtime::ManualClock>,
    job: JobId,
    cap: CapabilityId,
    rng: &mut SimRng,
    cancel_on_running: &mut BTreeSet<JobId>,
    cancel_retry_faults: &mut usize,
) {
    let main_delta = if cap == CAP_CONC_FORK {
        Some("fork")
    } else if cap == CAP_CONC_WORK_A {
        Some("work-a")
    } else if cap == CAP_CONC_WORK_B {
        Some("work-b")
    } else if cap == CAP_CONC_WORK_C {
        Some("work-c")
    } else if cap == CAP_CONC_JOIN {
        Some("join")
    } else {
        None
    };
    if let Some(delta) = main_delta {
        let polls = 1 + rng.next_usize_below(4);
        let _ = HttpResponseBody::try_new(format_llm_ok_body(delta)).map(|body| {
            port.spawner_mut().push_handle(ScriptedHttpHandle {
                polls_remaining: polls,
                cancel_errors_remaining: 0,
                outcome: Some(Ok(HttpResponse { status_code: HttpStatusCode::OK, body })),
                cancelled: false,
            });
        });
        return;
    }

    if cap == CAP_CONC_SIDE_1 {
        let _ = cancel_on_running.insert(job);
        let cancel_errs = 1 + rng.next_usize_below(3);
        *cancel_retry_faults += cancel_errs;
        let _ = HttpResponseBody::try_new(format_llm_ok_body("side-1")).map(|body| {
            port.spawner_mut().push_handle(ScriptedHttpHandle {
                polls_remaining: 16,
                cancel_errors_remaining: cancel_errs,
                outcome: Some(Ok(HttpResponse { status_code: HttpStatusCode::OK, body })),
                cancelled: false,
            });
        });
    } else if cap == CAP_CONC_SIDE_2 {
        if rng.chance_percent(50) {
            port.spawner_mut()
                .push_spawn_error(TransportError::TimedOut("immediate connect timeout".to_owned()));
        } else {
            port.spawner_mut().push_handle(ScriptedHttpHandle {
                polls_remaining: 1 + rng.next_usize_below(3),
                cancel_errors_remaining: 0,
                outcome: Some(Err(TransportError::IoFailed("mid-stream reset".to_owned()))),
                cancelled: false,
            });
        }
    } else {
        let _ = cancel_on_running.insert(job);
        *cancel_retry_faults += 2;
        let _ = HttpResponseBody::try_new("service unavailable while cancel pending".to_owned())
            .map(|body| {
                port.spawner_mut().push_handle(ScriptedHttpHandle {
                    polls_remaining: 1,
                    cancel_errors_remaining: 5,
                    outcome: Some(Ok(HttpResponse {
                        status_code: HttpStatusCode::const_new::<503>(),
                        body,
                    })),
                    cancelled: false,
                });
            });
    }
}

trait SimpleCoordOps {
    fn tick(&mut self) -> Result<TickOutcome, symbiote_runtime::RuntimeError>;
    fn first_token_items(&self, tokens: &[symbiote_kernel::KernelToken]) -> Vec<String>;
}

impl<W: WorkerPort<String>> SimpleCoordOps
    for Coordinator<
        String,
        InMemoryEventLogStore,
        InMemoryPatternCatalog<CapabilityId, GuardTag>,
        W,
        DeterministicEnv,
        CausalFifoRanker,
    >
{
    fn tick(&mut self) -> Result<TickOutcome, symbiote_runtime::RuntimeError> {
        Coordinator::tick(self)
    }

    fn first_token_items(&self, tokens: &[symbiote_kernel::KernelToken]) -> Vec<String> {
        tokens
            .first()
            .and_then(|tok| self.contexts().get(*tok.data()))
            .map_or_default(|c| c.items().to_vec())
    }
}

fn drive_simple_coord_loop_dyn(
    coord: &mut dyn SimpleCoordOps,
    max_steps: usize,
    yield_on_block: bool,
) -> Option<Vec<String>> {
    for step in 0..max_steps {
        match coord.tick().ok()? {
            TickOutcome::Completed(tokens) => return Some(coord.first_token_items(&tokens)),
            TickOutcome::Blocked { .. } if yield_on_block => {
                if step < 32 {
                    std::thread::yield_now();
                } else {
                    SystemClock::new().sleep(core::time::Duration::from_millis(1));
                }
            }
            TickOutcome::Blocked { .. }
            | TickOutcome::Progressed(_)
            | TickOutcome::ReportRefused { .. }
            | TickOutcome::ReportDropped { .. } => {}
            TickOutcome::Stuck(_) | TickOutcome::Idle => {
                return None;
            }
        }
    }
    None
}

fn drive_simple_coord_to_context<W: WorkerPort<String>>(
    port: W,
    wf: WorkflowNet<CapabilityId, GuardTag>,
    init: Context<String>,
    max_steps: usize,
    yield_on_block: bool,
) -> Option<Vec<String>> {
    let mut coord = Coordinator::new(
        InMemoryEventLogStore::new(),
        InMemoryPatternCatalog::new(),
        port,
        DeterministicEnv::new(),
        SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
        ContextStore::new(),
    );
    coord
        .start_session(SessionId::const_new::<1>(), wf, init, GuardTag::const_new::<1>())
        .ok()
        .and_then(|_| drive_simple_coord_loop_dyn(&mut coord, max_steps, yield_on_block))
}

fn verify_threaded_cli_spawner(provider: CliProviderKind) -> bool {
    symbiote_atlas::sequence(vec![CAP_CONC_WORK_A]).is_ok_and(|wf| {
        let mut runner = FakeProcessRunner::new();
        runner.push_stdout(format_cli_ok_stdout(provider, "threaded-cli"));
        let port = ConcurrentCliWorkerPort::new(
            CliProviderConfig::new(provider),
            ThreadedProcessSpawner::new(runner),
            Vec::new(),
        );
        let init = sim_context!("t");
        drive_simple_coord_to_context(port, wf, init, 2048, true)
            == Some(vec!["t".to_owned(), "threaded-cli".to_owned()])
    })
}

fn verify_threaded_llm_spawner() -> bool {
    symbiote_atlas::sequence(vec![CAP_CONC_WORK_A])
        .ok()
        .zip(EndpointUrl::from_str("https://api.example.com/v1").ok())
        .zip(ModelName::from_str("gpt-5.4").ok())
        .zip(BearerToken::try_new("sk-sim-threaded").ok())
        .zip(HttpResponseBody::try_new(format_llm_ok_body("threaded-llm")).ok())
        .and_then(|((((wf, url), model), token), body)| {
            OpenResponsesConfig::new(url, model)
                .with_bearer_token(token)
                .ok()
                .map(|cfg| (wf, cfg, body))
        })
        .is_some_and(|(wf, cfg, body)| {
            let mut transport = FakeHttpTransport::new();
            transport.push_json_ok(body);
            let port = ConcurrentOpenResponsesWorkerPort::new(
                cfg,
                ThreadedHttpTransportSpawner::new(transport),
                Vec::new(),
            );
            let init = sim_context!("t");
            drive_simple_coord_to_context(port, wf, init, 2048, true)
                == Some(vec!["t".to_owned(), "threaded-llm".to_owned()])
        })
}

fn wait_spawned_process_with_limit(
    handle: &mut dyn SpawnedProcess,
    max_steps: usize,
) -> Result<ProcessOutput, ProcessError> {
    for step in 0..max_steps {
        if let Some(output) = handle.try_wait()? {
            return Ok(output);
        }
        if step < 32 {
            std::thread::yield_now();
        } else {
            SystemClock::new().sleep(core::time::Duration::from_millis(1));
        }
    }
    Err(ProcessError::IoFailed("timed out waiting for spawned child".to_owned()))
}

fn wait_spawned_process(handle: &mut impl SpawnedProcess) -> Result<ProcessOutput, ProcessError> {
    wait_spawned_process_with_limit(handle, 2048)
}

fn verify_cli_runner_domain_boundaries() -> bool {
    all_true(&[
        ProgramName::try_new("").is_err(),
        ProgramName::try_new("bad\nprog").is_err(),
        ProgramName::from_str("curl").as_ref().is_ok_and(|p| p == &ProgramName::CURL),
        CommandArgs::try_new(vec!["x".to_owned(); 129]).is_err(),
        CommandArgs::empty().is_empty(),
        WorkingDir::try_new("   ".to_owned()).is_err(),
        ProcessExit::SUCCESS.is_success(),
        !ProcessExit::Signaled.is_success(),
        !ProcessExit::Exited(ExitCode::const_new::<7>()).to_string().is_empty(),
        !ProcessExit::Signaled.to_string().is_empty(),
    ])
}

/// Most characters of what a failed process step saw that its error keeps.
const MAX_STEP_DETAIL_CHARS: usize = 512;

/// Fail with the name of `step` and what it saw when `ok` is false.
fn process_step(ok: bool, step: &'static str, seen: &dyn fmt::Debug) -> Result<(), SimError> {
    if ok {
        Ok(())
    } else {
        let detail = format!("{seen:?}").chars().take(MAX_STEP_DETAIL_CHARS).collect();
        Err(SimError::Oracle(OracleError::ProcessStepFailed { step, detail }))
    }
}

fn verify_std_process_runner_lifecycle() -> Result<(), SimError> {
    let boundaries = ensure_oracle(verify_cli_runner_domain_boundaries(), "std_process_boundaries");
    let setup = ProgramName::try_new("/bin/sh")
        .ok()
        .zip(CommandStdin::try_new("hello-stdin".to_owned()).ok())
        .zip(WorkingDir::try_new(std::env::temp_dir().to_string_lossy().into_owned()).ok())
        .zip(
            CommandArgs::try_new(vec![
                "-c".to_owned(),
                "cat; echo err-line >&2; exit 0".to_owned(),
            ])
            .ok(),
        )
        .zip(CommandArgs::try_new(vec!["-c".to_owned(), "sleep 10".to_owned()]).ok())
        .zip(ProgramName::try_new("/nonexistent-symbiote-sim-bin").ok());
    let lifecycle = setup.map_or(
        ensure_oracle(false, "std_process_setup"),
        |(((((sh, stdin_val), tmp_dir), echo_args), sleep_args), missing_prog)| {
            let echo_spec = CommandSpec {
                program: sh.clone(),
                args: echo_args,
                stdin: stdin_val,
                working_dir: Some(tmp_dir.clone()),
            };
            let sleep_spec = CommandSpec {
                program: sh,
                args: sleep_args,
                stdin: CommandStdin::empty(),
                working_dir: Some(tmp_dir),
            };
            let missing_spec = CommandSpec {
                program: missing_prog,
                args: CommandArgs::empty(),
                stdin: CommandStdin::empty(),
                working_dir: None,
            };
            let mut runner = StdProcessRunner::new();
            let ran = runner.run(&echo_spec);
            let spawned = runner.spawn(&echo_spec).map(|mut handle| {
                let shown = format!("{handle:?}");
                let ended = wait_spawned_process(&mut handle);
                (shown, ended, handle.try_wait())
            });
            let slept =
                runner.spawn(&sleep_spec).map(|mut sleeper| (sleeper.try_wait(), sleeper.kill()));
            let run_missing = runner.run(&missing_spec);
            let spawn_missing = runner.spawn(&missing_spec);
            [
                process_step(
                    ran.as_ref().is_ok_and(|out| {
                        all_true(&[
                            out.exit.is_success(),
                            out.stdout == "hello-stdin",
                            out.stderr.trim() == "err-line",
                        ])
                    }),
                    "run",
                    &ran,
                ),
                process_step(
                    spawned.as_ref().is_ok_and(|(shown, ended, again)| {
                        all_true(&[
                            !shown.is_empty(),
                            ended.as_ref().ok() == ran.as_ref().ok(),
                            again.is_err(),
                        ])
                    }),
                    "spawn",
                    &spawned,
                ),
                process_step(matches!(&slept, Ok((Ok(None), Ok(())))), "kill", &slept),
                process_step(
                    run_missing.as_ref().is_err_and(|err| {
                        all_true(&[
                            matches!(err, ProcessError::SpawnFailed { .. }),
                            !err.to_string().is_empty(),
                        ])
                    }),
                    "run_missing_program",
                    &run_missing,
                ),
                process_step(
                    matches!(&spawn_missing, Err(ProcessError::SpawnFailed { .. })),
                    "spawn_missing_program",
                    &spawn_missing,
                ),
            ]
            .into_iter()
            .collect()
        },
    );
    boundaries.and(lifecycle)
}

fn verify_llm_config_and_header_boundaries() -> bool {
    all_true(&[
        EndpointUrl::from_str("ftp://bad.example.com").is_err_and(|e| !e.to_string().is_empty()),
        EndpointUrl::from_str("https:///missing-host").is_err_and(|e| !e.to_string().is_empty()),
        EndpointUrl::from_str("https://bad host.example.com/v1")
            .is_err_and(|e| !e.to_string().is_empty()),
        BearerToken::try_new("sk-top-secret-42").is_ok_and(|tok| {
            let dbg = format!("{tok:?}");
            all_true(&[
                !dbg.contains("sk-top-secret-42"),
                tok.expose_secret() == "sk-top-secret-42",
            ])
        }),
        BearerToken::try_new("").is_err(),
        BearerToken::try_new("bad\nsecret").is_err(),
        HttpHeaderName::try_new("Bad Header").is_err(),
        HttpHeaderPlainValue::try_new("bad\r\nheader").is_err(),
        NonZeroU16::new(99).is_some_and(|nz| HttpStatusCode::try_new(nz).is_err()),
        NonZeroU16::new(600).is_some_and(|nz| HttpStatusCode::try_new(nz).is_err()),
        NonZeroU16::new(601).is_some_and(|nz| TimeoutSecs::try_new(nz).is_err()),
        HttpStatusCode::OK.is_success(),
        HttpStatusCode::REQUEST_TIMEOUT.is_timeout(),
        !HttpStatusCode::REQUEST_TIMEOUT.is_success(),
    ])
}

fn verify_curl_http_transport_chaos() -> bool {
    let boundaries_ok = verify_llm_config_and_header_boundaries();
    let setup = EndpointUrl::from_str("https://api.example.com/v1/responses")
        .ok()
        .zip(ModelName::from_str("gpt-5.4").ok())
        .zip(BearerToken::try_new("sk-curl-secret-\"\\").ok())
        .zip(SystemInstructions::try_new("You are deterministic.\nReturn JSON.".to_owned()).ok())
        .zip(HttpHeaderName::from_str("X-Symbiote-Trace").ok())
        .zip(HttpHeaderPlainValue::from_str("val\"quote\\slash space").ok())
        .zip(HttpBody::from_str("{\"model\":\"gpt-5.4\"}").ok())
        .and_then(|((((((url, model), token), sys), h_name), h_val), body)| {
            HttpHeaders::try_new(vec![
                HttpHeader {
                    name: HttpHeaderName::AUTHORIZATION,
                    value: HttpHeaderValue::Bearer(token.clone()),
                },
                HttpHeader { name: h_name, value: HttpHeaderValue::Plain(h_val) },
            ])
            .ok()
            .map(|headers| (url, model, token, sys, headers, body))
        });

    let curl_ok = setup.is_some_and(|(url, model, token, sys, headers, body)| {
        let req = HttpRequest {
            url: url.clone(),
            headers,
            body,
            timeout_secs: TimeoutSecs::const_new::<15>(),
        };
        let mut runner = FakeProcessRunner::new();
        runner.push_stdout(format!("{}\n200", format_llm_ok_body("curl-sync")));
        runner.push_output(ProcessOutput::new(
            ProcessExit::Exited(ExitCode::const_new::<28>()),
            String::new(),
            "operation timed out".to_owned(),
        ));
        runner.push_output(ProcessOutput::new(
            ProcessExit::Exited(ExitCode::const_new::<7>()),
            String::new(),
            "failed to connect".to_owned(),
        ));
        runner.push_stdout("missing-status-trailer");
        runner.push_stdout("body\nnot-a-code");
        runner.push_stdout("body\n999");

        let mut transport = CurlHttpTransport::new(runner);
        let ok_resp = transport.post_json(&req);
        let timed_out = transport.post_json(&req);
        let conn_err = transport.post_json(&req);
        let no_trailer = transport.post_json(&req);
        let bad_code = transport.post_json(&req);
        let out_of_range = transport.post_json(&req);

        // Pre-cancelled cancellable call must skip execution entirely.
        let cancelled = AtomicBool::new(true);
        let skipped = transport.post_json_cancellable(&req, &cancelled);

        let sync_ok = all_true(&[
            ok_resp.as_ref().is_ok_and(|r| r.status_code == HttpStatusCode::OK),
            matches!(timed_out, Err(TransportError::TimedOut(_))),
            matches!(conn_err, Err(TransportError::IoFailed(_))),
            matches!(no_trailer, Err(TransportError::InvalidResponse(_))),
            matches!(bad_code, Err(TransportError::InvalidResponse(_))),
            matches!(out_of_range, Err(TransportError::InvalidResponse(_))),
            matches!(skipped, Ok(None)),
        ]);

        // Verify `BearerToken` is passed via stdin config and NEVER in process argv.
        let stdin_and_argv_safe = transport.runner().recorded().first().is_some_and(|spec| {
            all_true(&[
                spec.stdin.as_str().contains("Authorization: Bearer sk-curl-secret-"),
                spec.args.as_slice().iter().all(|a| !a.contains("sk-curl-secret-")),
            ])
        });

        all_true(&[
            sync_ok,
            stdin_and_argv_safe,
            verify_curl_spawner_port(url, model, token, sys, &req),
        ])
    });

    all_true(&[boundaries_ok, curl_ok])
}

fn verify_curl_spawner_port(
    url: EndpointUrl,
    model: ModelName,
    token: BearerToken,
    sys: SystemInstructions,
    req: &HttpRequest,
) -> bool {
    let mut spawner = ChaosProcessSpawner::default();
    spawner.push_handle(ScriptedProcessHandle {
        polls_remaining: 2,
        cancel_errors_remaining: 0,
        outcome: Some(Ok(ProcessOutput::new(
            ProcessExit::SUCCESS,
            format!("{}\n200", format_llm_ok_body("curl-spawned")),
            String::new(),
        ))),
        killed: false,
    });
    let mut curl_spawner = CurlHttpTransport::new(spawner);
    let spawn_cancel_ok = curl_spawner.spawn_post_json(req).is_ok_and(|mut spawned_req| {
        all_true(&[matches!(spawned_req.try_poll(), Ok(None)), spawned_req.cancel().is_ok()])
    });

    let port_ok = OpenResponsesConfig::new(url, model)
        .with_bearer_token(token)
        .ok()
        .zip(symbiote_atlas::sequence(vec![CAP_CONC_WORK_A]).ok())
        .is_some_and(|(cfg, wf)| {
            let cfg = cfg.with_instructions(sys).with_timeout_secs(TimeoutSecs::const_new::<20>());
            let mut spawner2 = ChaosProcessSpawner::default();
            spawner2.push_handle(ScriptedProcessHandle {
                polls_remaining: 1,
                cancel_errors_remaining: 0,
                outcome: Some(Ok(ProcessOutput::new(
                    ProcessExit::SUCCESS,
                    format!("{}\n200", format_llm_ok_body("curl-port")),
                    String::new(),
                ))),
                killed: false,
            });
            let port = ConcurrentOpenResponsesWorkerPort::new(
                cfg,
                CurlHttpTransport::new(spawner2),
                Vec::new(),
            );
            let init = sim_context!("c");
            drive_simple_coord_to_context(port, wf, init, 64, false)
                == Some(vec!["c".to_owned(), "curl-port".to_owned()])
        });

    all_true(&[spawn_cancel_ok, port_ok])
}

#[derive(Default)]
struct ConcLoopCounters {
    ticks: usize,
    peak_in_flight: usize,
    blocked_ticks: usize,
    cancel_retry_faults_injected: usize,
    crashes_recovered: usize,
    store_faults_recovered: usize,
}

type ConcCoordinator<W> = Coordinator<
    String,
    FaultyEventLogStore,
    InMemoryPatternCatalog<CapabilityId, GuardTag>,
    SharedPort<W>,
    DeterministicEnv,
    CausalFifoRanker,
>;

#[expect(
    clippy::too_many_arguments,
    reason = "non-generic report finalizer avoids per-worker monomorphization splits"
)]
fn finalize_concurrent_run_dyn(
    seed: SimSeed,
    store: &impl EventLogStore,
    view: ExecutionView<'_>,
    artifacts: &impl ArtifactStore,
    contexts: &ContextStore<String>,
    exit_tokens: &[symbiote_kernel::KernelToken],
    counters: &ConcLoopCounters,
    threaded_spawner_verified: bool,
) -> Result<ConcurrentAdapterChaosReport, SimError> {
    load_snapshot_for_sim(store).and_then(|snapshot| {
        verify_producer_provenance(&view, artifacts)
            .map_err(SimError::Oracle)
            .and_then(|resolved_provenance| {
                ensure_oracle(
                    resolved_provenance > 0,
                    "concurrent_adapter_producer_provenance_empty",
                )
            })
            .and_then(|()| {
                verify_replay_confluence_with_contexts(
                    &snapshot,
                    contexts,
                    seed.as_u64() ^ 0x369d_ea0f_31a5_3f85,
                    8,
                )
                .map_err(SimError::Oracle)
            })
            .map(|conf| {
                let mut cancelled_jobs = 0usize;
                let mut failed_jobs = 0usize;
                let mut submitted_deadlines = Vec::new();
                for ev in &snapshot.accepted {
                    match ev.payload() {
                        Fact::JobSubmitted { deadline_epoch_ms, .. } => {
                            submitted_deadlines.push(*deadline_epoch_ms);
                        }
                        Fact::JobCancelled { .. } => cancelled_jobs += 1,
                        Fact::JobFailed { .. } => failed_jobs += 1,
                        Fact::SessionStarted { .. }
                        | Fact::JobCreated { .. }
                        | Fact::CompositeEntered { .. }
                        | Fact::CompositeEntryRejected { .. }
                        | Fact::CompositeExited { .. }
                        | Fact::JobRunning { .. }
                        | Fact::JobInDoubt { .. }
                        | Fact::RetryEvidenceRecorded { .. }
                        | Fact::JobRetried { .. }
                        | Fact::CancelRequested { .. }
                        | Fact::CancelAcknowledged { .. }
                        | Fact::JobSucceeded { .. }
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
                let final_context_items = exit_tokens
                    .first()
                    .and_then(|tok| contexts.get(*tok.data()))
                    .map_or_default(|c| c.items().to_vec());
                ConcurrentAdapterChaosReport {
                    seed,
                    ticks: counters.ticks,
                    peak_in_flight: counters.peak_in_flight,
                    blocked_ticks: counters.blocked_ticks,
                    cancel_retry_faults_injected: counters.cancel_retry_faults_injected,
                    crashes_recovered: counters.crashes_recovered,
                    store_faults_recovered: counters.store_faults_recovered,
                    cancelled_jobs,
                    failed_jobs,
                    threaded_spawner_verified,
                    confluence_trials_passed: conf.trials_passed,
                    submitted_deadlines,
                    final_context_items,
                }
            })
    })
}

fn recover_concurrent_coord<W: WorkerPort<String>>(
    coord: &mut ConcCoordinator<W>,
    shared: &SharedPort<W>,
    capacity: Capacity,
) -> Result<(), SimError> {
    let durable_store = coord.store().clone();
    let durable_contexts = coord.contexts().clone();
    let durable_artifacts = coord.artifacts().clone();
    Coordinator::recover(
        durable_store,
        InMemoryPatternCatalog::new(),
        shared.clone(),
        DeterministicEnv::new(),
        SchedulerPolicy::new(capacity, CausalFifoRanker),
        durable_contexts,
    )
    .map_err(SimError::Runtime)
    .and_then(|recovered| {
        let recovered = recovered.with_artifact_store(durable_artifacts);
        verify_coord_step_with_contexts_and_parity(&recovered, capacity)
            .map_err(SimError::Oracle)
            .map(|()| {
                *coord = recovered;
            })
    })
}

#[derive(Debug, Clone, Copy)]
struct ConcLoopConfig {
    seed: SimSeed,
    profile: FaultProfile,
    max_ticks: usize,
    threaded_spawner_verified: bool,
}

type ConcStageFn<'a> =
    &'a mut dyn FnMut(JobId, CapabilityId, &mut SimRng, &mut BTreeSet<JobId>, &mut usize);

fn handle_concurrent_progressed_fact<W: WorkerPort<String>>(
    coord: &mut ConcCoordinator<W>,
    fact: &Fact,
    capacity: Capacity,
    stage_for_created: ConcStageFn<'_>,
    rng: &mut SimRng,
    cancel_on_running: &mut BTreeSet<JobId>,
    counters: &mut ConcLoopCounters,
) -> Result<(), SimError> {
    match fact {
        Fact::JobCreated { job, .. } => {
            let _ = coord.view().job(*job).map(|r| {
                stage_for_created(
                    *job,
                    r.capability,
                    rng,
                    cancel_on_running,
                    &mut counters.cancel_retry_faults_injected,
                );
            });
            Ok(())
        }
        Fact::JobRunning { job, .. } if cancel_on_running.remove(job) => {
            retry_coord_write_with_contexts(
                coord,
                capacity,
                |c| c.request_cancel(*job),
                &mut counters.store_faults_recovered,
            )
            .map(|_| ())
        }
        Fact::SessionStarted { .. }
        | Fact::CompositeEntered { .. }
        | Fact::CompositeEntryRejected { .. }
        | Fact::CompositeExited { .. }
        | Fact::JobSubmitted { .. }
        | Fact::JobRunning { .. }
        | Fact::JobInDoubt { .. }
        | Fact::RetryEvidenceRecorded { .. }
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
        | Fact::SteeringGuidanceQueued { .. }
        | Fact::SessionCompleted { .. }
        | Fact::SessionCancelled { .. }
        | Fact::ContextUpdated { .. } => Ok(()),
    }
}

fn drive_concurrent_loop<W: WorkerPort<String>>(
    cfg: ConcLoopConfig,
    workflow: WorkflowNet<CapabilityId, GuardTag>,
    shared: &SharedPort<W>,
    stage_for_created: ConcStageFn<'_>,
    in_flight_count: &dyn Fn() -> usize,
) -> Result<ConcurrentAdapterChaosReport, SimError> {
    let ConcLoopConfig { seed, profile, max_ticks, threaded_spawner_verified } = cfg;
    let capacity = Capacity::const_new::<4>();
    let store = FaultyEventLogStore::new(
        SimSeed(seed.as_u64() ^ 0xa54f_f53a_5f1d_36f1),
        profile.store_fault_pct,
    );
    let mut coord = Coordinator::new(
        store,
        InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
        shared.clone(),
        DeterministicEnv::new(),
        SchedulerPolicy::new(capacity, CausalFifoRanker),
        ContextStore::new(),
    );
    let init = sim_context!("goal");
    let mut counters = ConcLoopCounters::default();
    start_session_with_retries(
        &mut coord,
        SessionId::const_new::<1>(),
        workflow,
        init,
        GuardTag::const_new::<1>(),
        capacity,
        &mut counters.store_faults_recovered,
    )
    .and_then(|()| {
        let mut rng = SimRng::from_u64(seed.as_u64() ^ 0x94d0_49bb_1331_11eb);
        let mut cancel_on_running: BTreeSet<JobId> = BTreeSet::new();
        let mut ticks = 0usize;
        let mut completed_tokens = Vec::new();

        drive_ticks_until_done_dyn(&mut ticks, max_ticks, &mut |tick_count| {
            step_sim_tick_with_store_parity(
                &mut coord,
                capacity,
                tick_count,
                &mut counters.store_faults_recovered,
                false,
                None,
            )
            .and_then(|step| {
                counters.peak_in_flight = counters.peak_in_flight.max(in_flight_count());
                let action = match step {
                    SimTickStep::Completed(exit_tokens) => {
                        completed_tokens = exit_tokens;
                        return Ok(true);
                    }
                    SimTickStep::Continue => Ok(()),
                    SimTickStep::Progressed(accepted) => handle_concurrent_progressed_fact(
                        &mut coord,
                        accepted.payload(),
                        capacity,
                        stage_for_created,
                        &mut rng,
                        &mut cancel_on_running,
                        &mut counters,
                    ),
                    SimTickStep::Blocked(_, _) => {
                        counters.blocked_ticks += 1;
                        Ok(())
                    }
                };
                action.and_then(|()| {
                    if counters.crashes_recovered < MAX_CONC_CRASHES
                        && rng.chance_percent(profile.crash_recover_pct.as_u8())
                    {
                        recover_concurrent_coord(&mut coord, shared, capacity).map(|()| {
                            counters.crashes_recovered += 1;
                            false
                        })
                    } else {
                        Ok(false)
                    }
                })
            })
        })
        .and_then(|()| {
            counters.ticks = ticks;
            finalize_concurrent_run_dyn(
                seed,
                coord.store(),
                coord.view(),
                coord.artifacts(),
                coord.contexts(),
                &completed_tokens,
                &counters,
                threaded_spawner_verified,
            )
        })
    })
}

fn seeded_concurrent_sim_clock(seed: u64) -> symbiote_runtime::ManualClock {
    let origin = symbiote_kernel::EpochMillis::from_millis(
        1_700_000_000_000u64.saturating_add(seed % 1_000_000),
    );
    symbiote_runtime::ManualClock::at_epoch(symbiote_runtime::MonotonicInstant::ZERO, origin)
}

/// Fuzz [`ConcurrentCliWorkerPort`] with [`CapabilityTaskRouter`] (both synthetic
/// and per-task routed CLI invocations), multi-job concurrent in-flight polling,
/// transient `kill()` errors (`CancelPending` retries), mid-flight crashes,
/// `FaultyEventLogStore`, and `ThreadedProcessSpawner` verification.
///
/// # Errors
///
/// Returns [`SimError`] if runtime execution, store parity, threaded spawner
/// smoke verification, or context-verified replay confluence fail.
pub fn run_concurrent_cli_adapter_chaos(
    seed: u64,
    provider: CliProviderKind,
    profile: FaultProfile,
) -> Result<ConcurrentAdapterChaosReport, SimError> {
    build_concurrent_adapter_workflow()
        .ok_or(SimError::SessionDidNotComplete(TickKind::Idle))
        .and_then(|workflow| {
            let catalog_ids: Vec<PatternId> =
                PatternId::try_new("adapter/post-plan".to_owned()).into_iter().collect();
            let exec_mode = if seed.is_multiple_of(2) {
                CliExecutionMode::WorkspaceWrite
            } else {
                CliExecutionMode::ReadOnly
            };
            let port = ConcurrentCliWorkerPort::with_clock(
                CliProviderConfig::new(provider).with_execution_mode(exec_mode),
                ChaosProcessSpawner::default(),
                seeded_concurrent_sim_clock(seed),
                catalog_ids,
            )
            .with_task_router(build_cli_task_router());
            let shared = SharedPort::new(port);
            let shared_stage = shared.clone();
            let shared_count = shared.clone();
            let threaded_ok = verify_threaded_cli_spawner(provider);
            ensure_oracle(threaded_ok, "threaded_cli_spawner")
                .and_then(|()| {
                    if seed % 10 == 1 { verify_std_process_runner_lifecycle() } else { Ok(()) }
                })
                .and_then(|()| {
                    drive_concurrent_loop(
                        ConcLoopConfig {
                            seed: SimSeed(seed),
                            profile,
                            max_ticks: MAX_CONC_TICKS,
                            threaded_spawner_verified: threaded_ok,
                        },
                        workflow,
                        &shared,
                        &mut |job, cap, rng, cancel_set, retry_faults| {
                            stage_concurrent_cli_job(
                                &mut shared_stage.0.borrow_mut(),
                                job,
                                cap,
                                provider,
                                rng,
                                cancel_set,
                                retry_faults,
                            );
                        },
                        &|| shared_count.0.borrow().in_flight_count(),
                    )
                })
                .and_then(|report| {
                    let expected: Vec<String> =
                        EXPECTED_CONCURRENT_CONTEXT.iter().map(|s| (*s).to_owned()).collect();
                    ensure_oracle(report.final_context_items == expected, "concurrent_cli_context")
                        .map(|()| report)
                })
        })
}

/// Fuzz [`ConcurrentOpenResponsesWorkerPort`] across multi-job concurrent HTTP
/// exchanges, transient `cancel()` errors (`CancelPending` retries), natural
/// completion during `CancelPending`, immediate spawn errors, mid-flight crashes,
/// `FaultyEventLogStore`, and `ThreadedHttpTransportSpawner` verification.
///
/// # Errors
///
/// Returns [`SimError`] if runtime execution, store parity, threaded spawner
/// smoke verification, or context-verified replay confluence fail.
pub fn run_concurrent_llm_adapter_chaos(
    seed: u64,
    profile: FaultProfile,
) -> Result<ConcurrentAdapterChaosReport, SimError> {
    build_concurrent_adapter_workflow()
        .zip(EndpointUrl::from_str("https://api.example.com/v1").ok())
        .zip(ModelName::from_str("gpt-5.4").ok())
        .zip(BearerToken::try_new("sk-sim-concurrent").ok())
        .and_then(|(((workflow, url), model), token)| {
            OpenResponsesConfig::new(url, model)
                .with_bearer_token(token)
                .ok()
                .map(|cfg| (workflow, cfg))
        })
        .ok_or(SimError::SessionDidNotComplete(TickKind::Idle))
        .and_then(|(workflow, cfg)| {
            let catalog_ids: Vec<PatternId> =
                PatternId::try_new("adapter/post-plan".to_owned()).into_iter().collect();
            let port = ConcurrentOpenResponsesWorkerPort::with_clock(
                cfg,
                ChaosHttpSpawner::default(),
                seeded_concurrent_sim_clock(seed),
                catalog_ids,
            );
            let shared = SharedPort::new(port);
            let shared_stage = shared.clone();
            let shared_count = shared.clone();
            let threaded_ok = verify_threaded_llm_spawner();
            ensure_oracle(threaded_ok, "threaded_llm_spawner")
                .and_then(|()| {
                    ensure_oracle(verify_curl_http_transport_chaos(), "curl_http_transport")
                })
                .and_then(|()| {
                    drive_concurrent_loop(
                        ConcLoopConfig {
                            seed: SimSeed(seed),
                            profile,
                            max_ticks: MAX_CONC_TICKS,
                            threaded_spawner_verified: threaded_ok,
                        },
                        workflow,
                        &shared,
                        &mut |job, cap, rng, cancel_set, retry_faults| {
                            stage_concurrent_llm_job(
                                &mut shared_stage.0.borrow_mut(),
                                job,
                                cap,
                                rng,
                                cancel_set,
                                retry_faults,
                            );
                        },
                        &|| shared_count.0.borrow().in_flight_count(),
                    )
                })
                .and_then(|report| {
                    let expected: Vec<String> =
                        EXPECTED_CONCURRENT_CONTEXT.iter().map(|s| (*s).to_owned()).collect();
                    ensure_oracle(report.final_context_items == expected, "concurrent_llm_context")
                        .map(|()| report)
                })
        })
}

#[cfg(test)]
#[path = "../tests/unit/concurrent_adapter_chaos.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/concurrent_adapter_chaos.rs"]
mod proptests;
