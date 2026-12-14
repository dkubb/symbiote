//! Concurrent `ConcurrentCliWorkerPort` and `ConcurrentOpenResponsesWorkerPort`
//! chaos scenarios exercising true parallel in-flight execution, `CancelPending`
//! retry loops, `CapabilityTaskRouter` synthetic and routed CLI execution,
//! threaded spawners, `FaultyEventLogStore`, mid-flight `Coordinator::recover`,
//! and context-verified replay confluence.

use core::cell::RefCell;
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
    HttpHeaders, HttpRequest, HttpResponse, HttpStatusCode, HttpTransport, HttpTransportSpawner,
    ModelName, OpenResponsesConfig, SpawnedHttpRequest, SystemInstructions,
    ThreadedHttpTransportSpawner, TimeoutSecs, TransportError,
};
use symbiote_atlas::{InMemoryPatternCatalog, PatternId};
use symbiote_context::{Context, ContextStore};
use symbiote_kernel::{CapabilityId, Fact, JobId, SessionId};
use symbiote_petri::{
    GuardTag, InputPort, PetriNet, PlaceId, Transition, TransitionId, WorkflowNet,
};
use symbiote_runtime::{
    Coordinator, DeterministicEnv, DispatchedJob, EventLogStore, InMemoryEventLogStore,
    RuntimeError, TickKind, TickOutcome, WorkerError, WorkerJobOwnership, WorkerPort, WorkerReport,
};
use symbiote_scheduler::{Capacity, CausalFifoRanker, SchedulerPolicy};

use crate::fault::FaultProfile;
use crate::oracle::{
    OracleError, check_step_invariants_with_contexts, check_store_parity,
    verify_replay_confluence_with_contexts,
};
use crate::rng::{SimRng, SimSeed};
use crate::scenario::SimError;
use crate::store::{
    FaultyEventLogStore, retry_store_write, start_session_with_retries, step_tick_with_store_parity,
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

    let t_fork = Transition::try_atomic(
        TransitionId::const_new::<1>(),
        vec![InputPort::dependency(p_entry, None)],
        vec![alpha_in, beta_in, gamma_in, p_s1_in, p_s2_in, p_s3_in],
        CAP_CONC_FORK,
    )
    .ok()?;
    let t_alpha = Transition::try_atomic(
        TransitionId::const_new::<2>(),
        vec![InputPort::dependency(alpha_in, None)],
        vec![alpha_out],
        CAP_CONC_WORK_A,
    )
    .ok()?;
    let t_beta = Transition::try_atomic(
        TransitionId::const_new::<3>(),
        vec![InputPort::dependency(beta_in, None)],
        vec![beta_out],
        CAP_CONC_WORK_B,
    )
    .ok()?;
    let t_gamma = Transition::try_atomic(
        TransitionId::const_new::<4>(),
        vec![InputPort::dependency(gamma_in, None)],
        vec![gamma_out],
        CAP_CONC_WORK_C,
    )
    .ok()?;
    let t_join = Transition::try_atomic(
        TransitionId::const_new::<5>(),
        vec![
            InputPort::dependency(alpha_out, None),
            InputPort::dependency(beta_out, None),
            InputPort::dependency(gamma_out, None),
        ],
        vec![p_exit],
        CAP_CONC_JOIN,
    )
    .ok()?;
    let t_s1 = Transition::try_atomic(
        TransitionId::const_new::<6>(),
        vec![InputPort::dependency(p_s1_in, None)],
        vec![p_s1_term],
        CAP_CONC_SIDE_1,
    )
    .ok()?;
    let t_s2 = Transition::try_atomic(
        TransitionId::const_new::<7>(),
        vec![InputPort::dependency(p_s2_in, None)],
        vec![p_s2_term],
        CAP_CONC_SIDE_2,
    )
    .ok()?;
    let t_s3 = Transition::try_atomic(
        TransitionId::const_new::<8>(),
        vec![InputPort::dependency(p_s3_in, None)],
        vec![p_s3_term],
        CAP_CONC_SIDE_3,
    )
    .ok()?;

    let net = PetriNet::try_new(
        vec![
            p_entry, alpha_in, beta_in, gamma_in, alpha_out, beta_out, gamma_out, p_exit, p_s1_in,
            p_s1_term, p_s2_in, p_s2_term, p_s3_in, p_s3_term,
        ],
        vec![t_fork, t_alpha, t_beta, t_gamma, t_join, t_s1, t_s2, t_s3],
    )
    .ok()?;
    WorkflowNet::try_new(net, p_entry, p_exit, vec![p_s1_term, p_s2_term, p_s3_term]).ok()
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

    fn send_cancel(&mut self, job: JobId) {
        self.0.borrow_mut().send_cancel(job);
    }

    fn poll_report(&mut self) -> Option<WorkerReport<String>> {
        self.0.borrow_mut().poll_report()
    }

    fn poll_durable_report(&mut self) -> Option<WorkerReport<String>> {
        self.0.borrow_mut().poll_durable_report()
    }

    fn acknowledge_report(&mut self, job: JobId) {
        self.0.borrow_mut().acknowledge_report(job);
    }

    fn unacknowledged_report(&self) -> Option<WorkerReport<String>> {
        self.0.borrow().unacknowledged_report()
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

    fn bind_session(
        &mut self,
        binding: symbiote_runtime::SessionBinding,
    ) -> Result<(), symbiote_runtime::WorkerSessionError> {
        self.0.borrow_mut().bind_session(binding)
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
            return Ok(Some(ProcessOutput {
                exit: ProcessExit::Signaled,
                stdout: String::new(),
                stderr: "killed".to_owned(),
            }));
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
    let fork_ctx = Context::try_new(vec!["fork".to_owned()]).unwrap_or_default();
    let join_ctx = Context::try_new(vec!["join".to_owned()]).unwrap_or_default();
    drop(router.insert(
        TaskRouteKey::root(TransitionId::const_new::<1>(), CAP_CONC_FORK),
        TaskRoute::Synthetic(SyntheticOutcome::new(GuardTag::const_new::<1>(), fork_ctx)),
    ));
    drop(router.insert(
        TaskRouteKey::root(TransitionId::const_new::<5>(), CAP_CONC_JOIN),
        TaskRoute::Synthetic(SyntheticOutcome::new(GuardTag::const_new::<1>(), join_ctx)),
    ));
    if let (Ok(instr), Ok(dir_a)) = (
        PromptText::try_new("Execute parallel task A in isolated worktree.".to_owned()),
        WorkingDir::try_new("worktrees/task-a".to_owned()),
    ) {
        drop(router.insert(
            TaskRouteKey::root(TransitionId::const_new::<2>(), CAP_CONC_WORK_A),
            TaskRoute::Cli(CliTaskRoute::new(Some(instr), Some(dir_a))),
        ));
    }
    if let Ok(dir_b) = WorkingDir::try_new("worktrees/task-b".to_owned()) {
        drop(router.insert(
            TaskRouteKey::root(TransitionId::const_new::<3>(), CAP_CONC_WORK_B),
            TaskRoute::Cli(CliTaskRoute::with_working_dir(dir_b)),
        ));
    }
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
            outcome: Some(Ok(ProcessOutput {
                exit: ProcessExit::SUCCESS,
                stdout: format_cli_ok_stdout(provider, delta),
                stderr: String::new(),
            })),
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
            outcome: Some(Ok(ProcessOutput {
                exit: ProcessExit::SUCCESS,
                stdout: format_cli_ok_stdout(provider, "side-1"),
                stderr: String::new(),
            })),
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
            outcome: Some(Ok(ProcessOutput {
                exit: ProcessExit::Exited(ExitCode::const_new::<7>()),
                stdout: String::new(),
                stderr: "finished while cancel pending".to_owned(),
            })),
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
        port.spawner_mut().push_handle(ScriptedHttpHandle {
            polls_remaining: polls,
            cancel_errors_remaining: 0,
            outcome: Some(Ok(HttpResponse {
                status_code: HttpStatusCode::OK,
                body: format_llm_ok_body(delta),
            })),
            cancelled: false,
        });
        return;
    }

    if cap == CAP_CONC_SIDE_1 {
        let _ = cancel_on_running.insert(job);
        let cancel_errs = 1 + rng.next_usize_below(3);
        *cancel_retry_faults += cancel_errs;
        port.spawner_mut().push_handle(ScriptedHttpHandle {
            polls_remaining: 16,
            cancel_errors_remaining: cancel_errs,
            outcome: Some(Ok(HttpResponse {
                status_code: HttpStatusCode::OK,
                body: format_llm_ok_body("side-1"),
            })),
            cancelled: false,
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
        port.spawner_mut().push_handle(ScriptedHttpHandle {
            polls_remaining: 1,
            cancel_errors_remaining: 5,
            outcome: Some(Ok(HttpResponse {
                status_code: HttpStatusCode::const_new::<503>(),
                body: "service unavailable while cancel pending".to_owned(),
            })),
            cancelled: false,
        });
    }
}

fn verify_threaded_cli_spawner(provider: CliProviderKind) -> bool {
    let Ok(wf) = symbiote_atlas::sequence(vec![CAP_CONC_WORK_A]) else {
        return false;
    };
    let mut runner = FakeProcessRunner::new();
    runner.push_stdout(format_cli_ok_stdout(provider, "threaded-cli"));
    let port = ConcurrentCliWorkerPort::new(
        CliProviderConfig::new(provider),
        ThreadedProcessSpawner::new(runner),
        Vec::new(),
    );
    let mut coord = Coordinator::new(
        InMemoryEventLogStore::new(),
        InMemoryPatternCatalog::new(),
        port,
        DeterministicEnv::new(),
        SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
        ContextStore::new(),
    );
    let init = Context::try_new(vec!["t".to_owned()]).unwrap_or_default();
    if coord
        .start_session(SessionId::const_new::<1>(), wf, init, GuardTag::const_new::<1>())
        .is_err()
    {
        return false;
    }
    for step in 0..2048 {
        match coord.tick() {
            Ok(TickOutcome::Completed(tokens)) => {
                let items = tokens
                    .first()
                    .and_then(|tok| coord.contexts().get(*tok.data()))
                    .map_or_default(|c| c.items().to_vec());
                return items == vec!["t".to_owned(), "threaded-cli".to_owned()];
            }
            Ok(TickOutcome::Blocked { .. }) => {
                if step < 32 {
                    std::thread::yield_now();
                } else {
                    std::thread::sleep(core::time::Duration::from_millis(1));
                }
            }
            Ok(TickOutcome::Progressed(_) | TickOutcome::ReportRefused { .. }) => {}
            _ => return false,
        }
    }
    false
}

fn verify_threaded_llm_spawner() -> bool {
    let Ok(wf) = symbiote_atlas::sequence(vec![CAP_CONC_WORK_A]) else {
        return false;
    };
    let (Ok(url), Ok(model), Ok(token)) = (
        EndpointUrl::from_str("https://api.example.com/v1"),
        ModelName::from_str("gpt-5.4"),
        BearerToken::try_new("sk-sim-threaded"),
    ) else {
        return false;
    };
    let mut transport = FakeHttpTransport::new();
    transport.push_json_ok(format_llm_ok_body("threaded-llm"));
    let Ok(cfg) = OpenResponsesConfig::new(url, model).with_bearer_token(token) else {
        return false;
    };
    let port = ConcurrentOpenResponsesWorkerPort::new(
        cfg,
        ThreadedHttpTransportSpawner::new(transport),
        Vec::new(),
    );
    let mut coord = Coordinator::new(
        InMemoryEventLogStore::new(),
        InMemoryPatternCatalog::new(),
        port,
        DeterministicEnv::new(),
        SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
        ContextStore::new(),
    );
    let init = Context::try_new(vec!["t".to_owned()]).unwrap_or_default();
    if coord
        .start_session(SessionId::const_new::<1>(), wf, init, GuardTag::const_new::<1>())
        .is_err()
    {
        return false;
    }
    for step in 0..2048 {
        match coord.tick() {
            Ok(TickOutcome::Completed(tokens)) => {
                let items = tokens
                    .first()
                    .and_then(|tok| coord.contexts().get(*tok.data()))
                    .map_or_default(|c| c.items().to_vec());
                return items == vec!["t".to_owned(), "threaded-llm".to_owned()];
            }
            Ok(TickOutcome::Blocked { .. }) => {
                if step < 32 {
                    std::thread::yield_now();
                } else {
                    std::thread::sleep(core::time::Duration::from_millis(1));
                }
            }
            Ok(TickOutcome::Progressed(_) | TickOutcome::ReportRefused { .. }) => {}
            _ => return false,
        }
    }
    false
}

fn wait_spawned_process(handle: &mut impl SpawnedProcess) -> Result<ProcessOutput, ProcessError> {
    for step in 0..2048 {
        if let Some(output) = handle.try_wait()? {
            return Ok(output);
        }
        if step < 32 {
            std::thread::yield_now();
        } else {
            std::thread::sleep(core::time::Duration::from_millis(1));
        }
    }
    Err(ProcessError::IoFailed("timed out waiting for spawned child".to_owned()))
}

fn verify_cli_runner_domain_boundaries() -> bool {
    let bad_prog = ProgramName::try_new("").is_err()
        && ProgramName::try_new("bad\nprog").is_err()
        && ProgramName::from_str("curl").as_ref().is_ok_and(|p| p == &ProgramName::CURL);
    let bad_args =
        CommandArgs::try_new(vec!["x".to_owned(); 129]).is_err() && CommandArgs::empty().is_empty();
    let bad_dir = WorkingDir::try_new("   ".to_owned()).is_err();
    let exit_checks = ProcessExit::SUCCESS.is_success()
        && !ProcessExit::Signaled.is_success()
        && !ProcessExit::Exited(ExitCode::const_new::<7>()).to_string().is_empty()
        && !ProcessExit::Signaled.to_string().is_empty();
    bad_prog && bad_args && bad_dir && exit_checks
}

fn verify_std_process_runner_lifecycle() -> bool {
    if !verify_cli_runner_domain_boundaries() {
        return false;
    }
    let (Ok(sh), Ok(stdin_val), Ok(tmp_dir)) = (
        ProgramName::try_new("/bin/sh"),
        CommandStdin::try_new("hello-stdin".to_owned()),
        WorkingDir::try_new(std::env::temp_dir().to_string_lossy().into_owned()),
    ) else {
        return false;
    };
    let Ok(echo_args) =
        CommandArgs::try_new(vec!["-c".to_owned(), "cat; echo err-line >&2; exit 0".to_owned()])
    else {
        return false;
    };
    let echo_spec = CommandSpec {
        program: sh.clone(),
        args: echo_args,
        stdin: stdin_val,
        working_dir: Some(tmp_dir.clone()),
    };

    let mut runner = StdProcessRunner::new();
    let Ok(sync_out) = runner.run(&echo_spec) else {
        return false;
    };
    if !sync_out.exit.is_success()
        || sync_out.stdout != "hello-stdin"
        || sync_out.stderr.trim() != "err-line"
    {
        return false;
    }

    let Ok(mut handle) = runner.spawn(&echo_spec) else {
        return false;
    };
    if format!("{handle:?}").is_empty() {
        return false;
    }
    let Ok(spawn_out) = wait_spawned_process(&mut handle) else {
        return false;
    };
    if spawn_out != sync_out || handle.try_wait().is_ok() {
        return false;
    }

    // Spawn a sleeping child and terminate it non-blockingly via `kill()`.
    let Ok(sleep_args) = CommandArgs::try_new(vec!["-c".to_owned(), "sleep 10".to_owned()]) else {
        return false;
    };
    let sleep_spec = CommandSpec {
        program: sh,
        args: sleep_args,
        stdin: CommandStdin::empty(),
        working_dir: Some(tmp_dir),
    };
    let Ok(mut sleeper) = runner.spawn(&sleep_spec) else {
        return false;
    };
    if !matches!(sleeper.try_wait(), Ok(None)) || sleeper.kill().is_err() {
        return false;
    }

    // Non-existent binary must fail closed with `ProcessError::SpawnFailed`.
    let Ok(missing_prog) = ProgramName::try_new("/nonexistent-symbiote-sim-bin") else {
        return false;
    };
    let missing_spec = CommandSpec {
        program: missing_prog,
        args: CommandArgs::empty(),
        stdin: CommandStdin::empty(),
        working_dir: None,
    };
    let sync_missing = runner.run(&missing_spec);
    let spawn_missing = runner.spawn(&missing_spec);
    matches!(&sync_missing, Err(ProcessError::SpawnFailed { .. }))
        && matches!(&spawn_missing, Err(ProcessError::SpawnFailed { .. }))
        && sync_missing.as_ref().is_err_and(|e| !e.to_string().is_empty())
}

fn verify_llm_config_and_header_boundaries() -> bool {
    let url_bad = EndpointUrl::from_str("ftp://bad.example.com")
        .is_err_and(|e| !e.to_string().is_empty())
        && EndpointUrl::from_str("https:///missing-host").is_err_and(|e| !e.to_string().is_empty())
        && EndpointUrl::from_str("https://bad host.example.com/v1")
            .is_err_and(|e| !e.to_string().is_empty());
    let token_ok = BearerToken::try_new("sk-top-secret-42").is_ok_and(|tok| {
        let dbg = format!("{tok:?}");
        !dbg.contains("sk-top-secret-42") && tok.expose_secret() == "sk-top-secret-42"
    });
    let token_bad =
        BearerToken::try_new("").is_err() && BearerToken::try_new("bad\nsecret").is_err();
    let header_bad = HttpHeaderName::try_new("Bad Header").is_err()
        && HttpHeaderPlainValue::try_new("bad\r\nheader").is_err()
        && HttpStatusCode::try_new(99).is_err()
        && HttpStatusCode::try_new(600).is_err()
        && TimeoutSecs::try_new(0).is_err();
    let status_ok = HttpStatusCode::OK.is_success()
        && HttpStatusCode::REQUEST_TIMEOUT.is_timeout()
        && !HttpStatusCode::REQUEST_TIMEOUT.is_success();
    url_bad && token_ok && token_bad && header_bad && status_ok
}

fn verify_curl_http_transport_chaos() -> bool {
    if !verify_llm_config_and_header_boundaries() {
        return false;
    }
    let (Ok(url), Ok(model), Ok(token), Ok(sys), Ok(h_name), Ok(h_val), Ok(body)) = (
        EndpointUrl::from_str("https://api.example.com/v1/responses"),
        ModelName::from_str("gpt-5.4"),
        BearerToken::try_new("sk-curl-secret-\"\\"),
        SystemInstructions::try_new("You are deterministic.\nReturn JSON.".to_owned()),
        HttpHeaderName::from_str("X-Symbiote-Trace"),
        HttpHeaderPlainValue::from_str("val\"quote\\slash space"),
        HttpBody::from_str("{\"model\":\"gpt-5.4\"}"),
    ) else {
        return false;
    };
    let Ok(headers) = HttpHeaders::try_new(vec![
        HttpHeader {
            name: HttpHeaderName::AUTHORIZATION,
            value: HttpHeaderValue::Bearer(token.clone()),
        },
        HttpHeader { name: h_name, value: HttpHeaderValue::Plain(h_val) },
    ]) else {
        return false;
    };
    let req = HttpRequest {
        url: url.clone(),
        headers,
        body,
        timeout_secs: TimeoutSecs::const_new::<15>(),
    };

    let mut runner = FakeProcessRunner::new();
    runner.push_stdout(format!("{}\n200", format_llm_ok_body("curl-sync")));
    runner.push_output(ProcessOutput {
        exit: ProcessExit::Exited(ExitCode::const_new::<28>()),
        stdout: String::new(),
        stderr: "operation timed out".to_owned(),
    });
    runner.push_output(ProcessOutput {
        exit: ProcessExit::Exited(ExitCode::const_new::<7>()),
        stdout: String::new(),
        stderr: "failed to connect".to_owned(),
    });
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

    let sync_ok = ok_resp.as_ref().is_ok_and(|r| r.status_code == HttpStatusCode::OK)
        && matches!(timed_out, Err(TransportError::TimedOut(_)))
        && matches!(conn_err, Err(TransportError::IoFailed(_)))
        && matches!(no_trailer, Err(TransportError::InvalidResponse(_)))
        && matches!(bad_code, Err(TransportError::InvalidResponse(_)))
        && matches!(out_of_range, Err(TransportError::InvalidResponse(_)))
        && matches!(skipped, Ok(None));

    // Verify `BearerToken` is passed via stdin config and NEVER in process argv.
    let stdin_and_argv_safe = transport.runner().recorded().first().is_some_and(|spec| {
        spec.stdin.as_str().contains("Authorization: Bearer sk-curl-secret-")
            && spec.args.as_slice().iter().all(|a| !a.contains("sk-curl-secret-"))
    });

    sync_ok && stdin_and_argv_safe && verify_curl_spawner_port(url, model, token, sys, &req)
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
        outcome: Some(Ok(ProcessOutput {
            exit: ProcessExit::SUCCESS,
            stdout: format!("{}\n200", format_llm_ok_body("curl-spawned")),
            stderr: String::new(),
        })),
        killed: false,
    });
    let mut curl_spawner = CurlHttpTransport::new(spawner);
    let Ok(mut spawned_req) = curl_spawner.spawn_post_json(req) else {
        return false;
    };
    let polled_pending = matches!(spawned_req.try_poll(), Ok(None));
    let cancel_ok = spawned_req.cancel().is_ok();

    let Ok(cfg) = OpenResponsesConfig::new(url, model).with_bearer_token(token) else {
        return false;
    };
    let cfg = cfg.with_instructions(sys).with_timeout_secs(TimeoutSecs::const_new::<20>());
    let mut spawner2 = ChaosProcessSpawner::default();
    spawner2.push_handle(ScriptedProcessHandle {
        polls_remaining: 1,
        cancel_errors_remaining: 0,
        outcome: Some(Ok(ProcessOutput {
            exit: ProcessExit::SUCCESS,
            stdout: format!("{}\n200", format_llm_ok_body("curl-port")),
            stderr: String::new(),
        })),
        killed: false,
    });
    let Ok(wf) = symbiote_atlas::sequence(vec![CAP_CONC_WORK_A]) else {
        return false;
    };
    let port =
        ConcurrentOpenResponsesWorkerPort::new(cfg, CurlHttpTransport::new(spawner2), Vec::new());
    let mut coord = Coordinator::new(
        InMemoryEventLogStore::new(),
        InMemoryPatternCatalog::new(),
        port,
        DeterministicEnv::new(),
        SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
        ContextStore::new(),
    );
    let init = Context::try_new(vec!["c".to_owned()]).unwrap_or_default();
    if coord
        .start_session(SessionId::const_new::<1>(), wf, init, GuardTag::const_new::<1>())
        .is_err()
    {
        return false;
    }
    let mut port_done = false;
    for _ in 0..64 {
        match coord.tick() {
            Ok(TickOutcome::Completed(tokens)) => {
                let items = tokens
                    .first()
                    .and_then(|tok| coord.contexts().get(*tok.data()))
                    .map_or_default(|c| c.items().to_vec());
                port_done = items == vec!["c".to_owned(), "curl-port".to_owned()];
                break;
            }
            Ok(TickOutcome::Progressed(_) | TickOutcome::Blocked { .. }) => {}
            _ => break,
        }
    }

    polled_pending && cancel_ok && port_done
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

fn finalize_concurrent_run<W: WorkerPort<String>>(
    seed: SimSeed,
    coord: &ConcCoordinator<W>,
    exit_tokens: &[symbiote_kernel::KernelToken],
    counters: &ConcLoopCounters,
    threaded_spawner_verified: bool,
) -> Result<ConcurrentAdapterChaosReport, SimError> {
    let snapshot =
        coord.store().load_snapshot().map_err(|err| SimError::Runtime(RuntimeError::Store(err)))?;
    let conf = verify_replay_confluence_with_contexts(
        &snapshot,
        coord.contexts(),
        seed.as_u64() ^ 0x369d_ea0f_31a5_3f85,
        8,
    )
    .map_err(SimError::Oracle)?;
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
            _ => {}
        }
    }
    let final_context_items = exit_tokens
        .first()
        .and_then(|tok| coord.contexts().get(*tok.data()))
        .map_or_default(|c| c.items().to_vec());
    Ok(ConcurrentAdapterChaosReport {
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
    })
}

fn recover_concurrent_coord<W: WorkerPort<String>>(
    coord: ConcCoordinator<W>,
    shared: &SharedPort<W>,
    capacity: Capacity,
) -> Result<ConcCoordinator<W>, SimError> {
    let durable_store = coord.store().clone();
    let durable_contexts = coord.contexts().clone();
    drop(coord);
    let recovered = Coordinator::recover(
        durable_store,
        InMemoryPatternCatalog::new(),
        shared.clone(),
        DeterministicEnv::new(),
        SchedulerPolicy::new(capacity, CausalFifoRanker),
        durable_contexts,
    )
    .map_err(SimError::Runtime)?;
    check_step_invariants_with_contexts(&recovered.view(), recovered.contexts(), capacity)
        .map_err(SimError::Oracle)?;
    check_store_parity(&recovered.view(), recovered.store()).map_err(SimError::Oracle)?;
    Ok(recovered)
}

fn drive_concurrent_loop<W, Stage, InFlight>(
    seed: SimSeed,
    workflow: WorkflowNet<CapabilityId, GuardTag>,
    shared: &SharedPort<W>,
    profile: FaultProfile,
    mut stage_for_created: Stage,
    in_flight_count: InFlight,
    threaded_spawner_verified: bool,
) -> Result<ConcurrentAdapterChaosReport, SimError>
where
    W: WorkerPort<String>,
    Stage: FnMut(JobId, CapabilityId, &mut SimRng, &mut BTreeSet<JobId>, &mut usize),
    InFlight: Fn() -> usize,
{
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
    let init = Context::try_new(vec!["goal".to_owned()]).unwrap_or_default();
    let mut counters = ConcLoopCounters::default();
    start_session_with_retries(
        &mut coord,
        SessionId::const_new::<1>(),
        workflow,
        init,
        GuardTag::const_new::<1>(),
        capacity,
        &mut counters.store_faults_recovered,
    )?;

    let mut rng = SimRng::from_u64(seed.as_u64() ^ 0x94d0_49bb_1331_11eb);
    let mut cancel_on_running: BTreeSet<JobId> = BTreeSet::new();

    while counters.ticks < MAX_CONC_TICKS {
        let Some(outcome) = step_tick_with_store_parity(
            &mut coord,
            capacity,
            &mut counters.ticks,
            &mut counters.store_faults_recovered,
        )?
        else {
            continue;
        };
        counters.peak_in_flight = counters.peak_in_flight.max(in_flight_count());

        match outcome {
            TickOutcome::Completed(exit_tokens) => {
                return finalize_concurrent_run(
                    seed,
                    &coord,
                    &exit_tokens,
                    &counters,
                    threaded_spawner_verified,
                );
            }
            TickOutcome::Progressed(accepted) => match accepted.payload().clone() {
                Fact::JobCreated { job, .. } => {
                    if let Some(capability) = coord.view().job(job).map(|r| r.capability) {
                        stage_for_created(
                            job,
                            capability,
                            &mut rng,
                            &mut cancel_on_running,
                            &mut counters.cancel_retry_faults_injected,
                        );
                    }
                }
                Fact::JobRunning { job, .. } if cancel_on_running.remove(&job) => {
                    drop(retry_store_write(
                        &mut coord,
                        |c| c.request_cancel(job),
                        |c| {
                            check_step_invariants_with_contexts(&c.view(), c.contexts(), capacity)?;
                            check_store_parity(&c.view(), c.store())
                        },
                        &mut counters.store_faults_recovered,
                    )?);
                    check_step_invariants_with_contexts(&coord.view(), coord.contexts(), capacity)
                        .map_err(SimError::Oracle)?;
                    check_store_parity(&coord.view(), coord.store()).map_err(SimError::Oracle)?;
                }
                _ => {}
            },
            TickOutcome::ReportRefused { .. } => {}
            TickOutcome::Blocked { .. } => {
                counters.blocked_ticks += 1;
            }
            TickOutcome::Stuck(_) | TickOutcome::Idle => {
                return Err(SimError::SessionDidNotComplete(outcome.kind()));
            }
        }

        if counters.crashes_recovered < MAX_CONC_CRASHES
            && rng.chance_percent(profile.crash_recover_pct.as_u8())
        {
            coord = recover_concurrent_coord(coord, shared, capacity)?;
            counters.crashes_recovered += 1;
        }
    }

    Err(SimError::TickBudgetExceeded { limit: MAX_CONC_TICKS })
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
    let workflow = build_concurrent_adapter_workflow()
        .ok_or(SimError::SessionDidNotComplete(TickKind::Idle))?;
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
    if !threaded_ok {
        return Err(SimError::Oracle(OracleError::StateMismatch { field: "threaded_cli_spawner" }));
    }
    if seed % 10 == 1 && !verify_std_process_runner_lifecycle() {
        return Err(SimError::Oracle(OracleError::StateMismatch { field: "std_process_runner" }));
    }
    let report = drive_concurrent_loop(
        SimSeed(seed),
        workflow,
        &shared,
        profile,
        move |job, cap, rng, cancel_set, retry_faults| {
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
        move || shared_count.0.borrow().in_flight_count(),
        threaded_ok,
    )?;
    let expected: Vec<String> =
        EXPECTED_CONCURRENT_CONTEXT.iter().map(|s| (*s).to_owned()).collect();
    if report.final_context_items != expected {
        return Err(SimError::Oracle(OracleError::StateMismatch {
            field: "concurrent_cli_context",
        }));
    }
    Ok(report)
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
    let workflow = build_concurrent_adapter_workflow()
        .ok_or(SimError::SessionDidNotComplete(TickKind::Idle))?;
    let (Ok(url), Ok(model), Ok(token)) = (
        EndpointUrl::from_str("https://api.example.com/v1"),
        ModelName::from_str("gpt-5.4"),
        BearerToken::try_new("sk-sim-concurrent"),
    ) else {
        return Err(SimError::SessionDidNotComplete(TickKind::Idle));
    };
    let catalog_ids: Vec<PatternId> =
        PatternId::try_new("adapter/post-plan".to_owned()).into_iter().collect();
    let Ok(cfg) = OpenResponsesConfig::new(url, model).with_bearer_token(token) else {
        return Err(SimError::SessionDidNotComplete(TickKind::Idle));
    };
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
    if !threaded_ok {
        return Err(SimError::Oracle(OracleError::StateMismatch { field: "threaded_llm_spawner" }));
    }
    if !verify_curl_http_transport_chaos() {
        return Err(SimError::Oracle(OracleError::StateMismatch { field: "curl_http_transport" }));
    }
    let report = drive_concurrent_loop(
        SimSeed(seed),
        workflow,
        &shared,
        profile,
        move |job, cap, rng, cancel_set, retry_faults| {
            stage_concurrent_llm_job(
                &mut shared_stage.0.borrow_mut(),
                job,
                cap,
                rng,
                cancel_set,
                retry_faults,
            );
        },
        move || shared_count.0.borrow().in_flight_count(),
        threaded_ok,
    )?;
    let expected: Vec<String> =
        EXPECTED_CONCURRENT_CONTEXT.iter().map(|s| (*s).to_owned()).collect();
    if report.final_context_items != expected {
        return Err(SimError::Oracle(OracleError::StateMismatch {
            field: "concurrent_llm_context",
        }));
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use symbiote_adapter_cli::CliProviderKind;

    use super::{
        EXPECTED_CONCURRENT_CONTEXT, run_concurrent_cli_adapter_chaos,
        run_concurrent_llm_adapter_chaos,
    };
    use crate::fault::FaultProfile;

    mod run_concurrent_cli_adapter_chaos {
        use super::*;

        #[test]
        fn exercises_parallel_cli_routing_cancel_pending_retries_and_recovery() {
            let expected: Vec<String> =
                EXPECTED_CONCURRENT_CONTEXT.iter().map(|s| (*s).to_owned()).collect();
            for provider in [CliProviderKind::Agy, CliProviderKind::Codex] {
                let mut max_in_flight = 0usize;
                let mut total_cancel_retries = 0usize;
                let mut total_cancelled = 0usize;
                let mut total_failed = 0usize;
                let mut total_crashes = 0usize;
                let mut total_blocked = 0usize;

                for seed in 1u64..=16 {
                    let res =
                        run_concurrent_cli_adapter_chaos(seed, provider, FaultProfile::chaos());
                    assert!(res.is_ok(), "concurrent cli seed {seed} failed: {res:?}");
                    if let Ok(rep) = res {
                        assert_eq!(rep.final_context_items, expected);
                        assert!(rep.threaded_spawner_verified);
                        assert_eq!(rep.confluence_trials_passed, 8);
                        max_in_flight = max_in_flight.max(rep.peak_in_flight);
                        total_cancel_retries += rep.cancel_retry_faults_injected;
                        total_cancelled += rep.cancelled_jobs;
                        total_failed += rep.failed_jobs;
                        total_crashes += rep.crashes_recovered;
                        total_blocked += rep.blocked_ticks;
                    }
                }
                assert!(max_in_flight >= 2, "expected concurrent in-flight CLI jobs");
                assert!(total_cancel_retries > 0);
                assert!(total_cancelled > 0);
                assert!(total_failed > 0);
                assert!(total_crashes > 0);
                assert!(total_blocked > 0);
            }
        }

        #[test]
        fn shared_port_wrapper_forwards_session_binding() {
            use symbiote_adapter_cli::{CliProviderConfig, CliWorkerPort, FakeProcessRunner};
            use symbiote_runtime::{SessionBinding, SessionOriginDigest, WorkerPort};

            let b_a = SessionBinding::new(
                symbiote_kernel::SessionId::const_new::<41>(),
                SessionOriginDigest::from_bytes(b"shared-port-a"),
            );
            let b_b = SessionBinding::new(
                symbiote_kernel::SessionId::const_new::<42>(),
                SessionOriginDigest::from_bytes(b"shared-port-b"),
            );
            let inner =
                CliWorkerPort::new(CliProviderConfig::agy(), FakeProcessRunner::new(), Vec::new());
            let mut port = super::super::SharedPort::new(inner);
            assert_eq!(port.session_binding(), None);
            assert_eq!(port.bind_session(b_a), Ok(()));
            assert_eq!(port.session_binding(), Some(b_a));
            assert_eq!(
                port.bind_session(b_b),
                Err(symbiote_runtime::WorkerSessionError::AlreadyBound(b_a))
            );
            assert_eq!(port.session_binding(), Some(b_a));
        }

        #[test]
        fn shared_port_forwards_deadline_and_epoch_clock_queries() {
            use std::sync::Arc;

            use symbiote_adapter_cli::{
                CliProviderConfig, CliTimeoutSecs, ConcurrentCliWorkerPort, FakeProcessRunner,
                ThreadedProcessSpawner,
            };
            use symbiote_kernel::EpochMillis;
            use symbiote_runtime::{ManualClock, MonotonicInstant, WorkerPort};

            let origin = EpochMillis::from_millis(1_700_000_000_000);
            let clock = Arc::new(ManualClock::at_epoch(MonotonicInstant::ZERO, origin));
            let inner = ConcurrentCliWorkerPort::with_clock(
                CliProviderConfig::agy().with_timeout_secs(CliTimeoutSecs::const_new::<9>()),
                ThreadedProcessSpawner::new(FakeProcessRunner::new()),
                Arc::clone(&clock),
                Vec::new(),
            );
            let port = super::super::SharedPort::new(inner);

            let target = symbiote_runtime::JobDeadlineTarget {
                scope: symbiote_kernel::ROOT_SCOPE_ID,
                transition: symbiote_petri::TransitionId::const_new::<1>(),
                capability: symbiote_kernel::CapabilityId::const_new::<1>(),
            };
            assert_eq!(port.current_epoch_millis(), Some(origin));
            assert_eq!(port.next_job_deadline(target), Some(origin.saturating_add_millis(9_000)));
            let _ = clock.advance_millis(2_000);
            let advanced = origin.saturating_add_millis(2_000);
            assert_eq!(port.current_epoch_millis(), Some(advanced));
            assert_eq!(port.next_job_deadline(target), Some(advanced.saturating_add_millis(9_000)));
        }

        #[test]
        fn seeded_concurrent_cli_chaos_persists_identical_deadlines_across_wall_time() {
            let cli_a =
                run_concurrent_cli_adapter_chaos(42, CliProviderKind::Agy, FaultProfile::chaos());
            std::thread::sleep(std::time::Duration::from_millis(15));
            let cli_b =
                run_concurrent_cli_adapter_chaos(42, CliProviderKind::Agy, FaultProfile::chaos());

            assert!(cli_a.is_ok(), "first concurrent CLI chaos run failed: {cli_a:?}");
            assert!(cli_b.is_ok(), "second concurrent CLI chaos run failed: {cli_b:?}");
            if let (Ok(rep_a), Ok(rep_b)) = (cli_a, cli_b) {
                assert_eq!(rep_a, rep_b);
                assert_ne!(rep_a.submitted_deadlines.len(), 0);
                // Concurrent CLI workflow has both synthetic (None) and CLI (Some) jobs.
                assert!(rep_a.submitted_deadlines.iter().any(Option::is_some));
                assert!(rep_a.submitted_deadlines.iter().any(Option::is_none));
            }
        }
    }

    mod run_concurrent_llm_adapter_chaos {
        use super::*;

        #[test]
        fn exercises_parallel_http_exchanges_cancel_pending_retries_and_recovery() {
            let expected: Vec<String> =
                EXPECTED_CONCURRENT_CONTEXT.iter().map(|s| (*s).to_owned()).collect();
            let mut max_in_flight = 0usize;
            let mut total_cancel_retries = 0usize;
            let mut total_cancelled = 0usize;
            let mut total_failed = 0usize;
            let mut total_crashes = 0usize;
            let mut total_blocked = 0usize;

            for seed in 1u64..=16 {
                let res = run_concurrent_llm_adapter_chaos(seed, FaultProfile::chaos());
                assert!(res.is_ok(), "concurrent llm seed {seed} failed: {res:?}");
                if let Ok(rep) = res {
                    assert_eq!(rep.final_context_items, expected);
                    assert!(rep.threaded_spawner_verified);
                    assert_eq!(rep.confluence_trials_passed, 8);
                    max_in_flight = max_in_flight.max(rep.peak_in_flight);
                    total_cancel_retries += rep.cancel_retry_faults_injected;
                    total_cancelled += rep.cancelled_jobs;
                    total_failed += rep.failed_jobs;
                    total_crashes += rep.crashes_recovered;
                    total_blocked += rep.blocked_ticks;
                }
            }
            assert!(max_in_flight >= 2, "expected concurrent in-flight HTTP exchanges");
            assert!(total_cancel_retries > 0);
            assert!(total_cancelled > 0);
            assert!(total_failed > 0);
            assert!(total_crashes > 0);
            assert!(total_blocked > 0);
        }

        #[test]
        fn seeded_concurrent_llm_chaos_persists_identical_deadlines_across_wall_time() {
            let llm_a = run_concurrent_llm_adapter_chaos(42, FaultProfile::chaos());
            std::thread::sleep(std::time::Duration::from_millis(15));
            let llm_b = run_concurrent_llm_adapter_chaos(42, FaultProfile::chaos());

            assert!(llm_a.is_ok(), "first concurrent LLM chaos run failed: {llm_a:?}");
            assert!(llm_b.is_ok(), "second concurrent LLM chaos run failed: {llm_b:?}");
            if let (Ok(rep_a), Ok(rep_b)) = (llm_a, llm_b) {
                assert_eq!(rep_a, rep_b);
                assert_ne!(rep_a.submitted_deadlines.len(), 0);
                assert!(rep_a.submitted_deadlines.iter().all(Option::is_some));
            }
        }
    }
}

#[cfg(test)]
mod proptests {
    use proptest::prelude::*;
    use symbiote_adapter_cli::CliProviderKind;

    use super::{run_concurrent_cli_adapter_chaos, run_concurrent_llm_adapter_chaos};
    use crate::fault::FaultProfile;

    mod run_concurrent_cli_adapter_chaos {
        use super::*;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(8))]

            #[test]
            fn concurrent_cli_is_seed_deterministic(
                seed in any::<u64>(),
                use_codex in any::<bool>(),
            ) {
                let provider = if use_codex {
                    CliProviderKind::Codex
                } else {
                    CliProviderKind::Agy
                };
                let first = run_concurrent_cli_adapter_chaos(seed, provider, FaultProfile::chaos());
                let second = run_concurrent_cli_adapter_chaos(seed, provider, FaultProfile::chaos());
                prop_assert_eq!(&first, &second);
                prop_assert!(first.is_ok());
            }
        }
    }

    mod run_concurrent_llm_adapter_chaos {
        use super::*;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(8))]

            #[test]
            fn concurrent_llm_is_seed_deterministic(seed in any::<u64>()) {
                let first = run_concurrent_llm_adapter_chaos(seed, FaultProfile::chaos());
                let second = run_concurrent_llm_adapter_chaos(seed, FaultProfile::chaos());
                prop_assert_eq!(&first, &second);
                prop_assert!(first.is_ok());
            }
        }
    }
}
