use core::num::{NonZeroU16, NonZeroU64};
use std::collections::{BTreeMap, VecDeque};

use symbiote_adapter_cli::{
    BoxedSpawnedProcess, CapabilityTaskRouter, CliExecutionMode, CliProviderKind, CliTimeoutSecs,
    CommandArgs, CommandSpec, ConcurrentCliWorkerPort, ExitCode, ProcessError, ProcessExit,
    ProcessFailure, ProcessOutput, ProcessSpawner, ProcessStopStatus, ProgramName, SpawnedProcess,
    TaskRouteKey, UnroutedJobPolicy, WorkingDir,
};
use symbiote_context::{Context, EffectiveInput};
use symbiote_event_log::EventId;
use symbiote_kernel::{CapabilityId, FailureKind, JobId, ScopeInstanceId, SessionId};
use symbiote_petri::TransitionId;
use symbiote_plan::{GATE_FAIL_GUARD, MaxTaskTries, TaskAttempt, TaskId, TaskTryNumber};
use symbiote_runtime::{
    CancelSignal, DispatchedJob, JobDeadlineTarget, JobReportCursor, JobReportSeq, ManualClock,
    OsTempIdPort, ProducerProvenance, SessionBinding, SessionOriginDigest, SteeringGuidance,
    SystemClock, WorkerJobOwnership, WorkerPort, WorkerReport, WorkerRetentionState,
    WorkerSessionError,
};

use super::*;
use crate::cli::CliEnvPassthrough;
use crate::plan_runner::routing::PinnedWorktreeSpawner;
use crate::session::build_cli_provider_config;

use super::super::tests::gate_stop;

#[derive(Clone, Copy)]
enum Confirmation {
    OnAttempt(u8),
    AfterExhaustion(u8),
    Never,
}

struct ScriptHandle {
    result: Option<Result<ProcessOutput, ProcessError>>,
    kills: u8,
    confirmation: Confirmation,
}

impl ScriptHandle {
    fn new(result: Option<Result<ProcessOutput, ProcessError>>) -> Self {
        Self { result, kills: 0, confirmation: Confirmation::OnAttempt(1) }
    }
}

impl SpawnedProcess for ScriptHandle {
    fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
        match self.result.take() {
            Some(Ok(out)) => Ok(Some(out)),
            Some(Err(err)) => Err(err),
            None => Ok(None),
        }
    }

    fn kill(&mut self) -> Result<(), ProcessError> {
        self.kills += 1;
        assert!(self.kills <= 16, "stop attempts exceeded the bound");
        match self.confirmation {
            Confirmation::OnAttempt(n) if n == self.kills => Ok(()),
            // A successful kill is insufficient without confirmation.
            Confirmation::AfterExhaustion(_) => Ok(()),
            Confirmation::Never => Err(ProcessError::IoFailed("private kill error".to_owned())),
            Confirmation::OnAttempt(_) => Err(ProcessError::NoScriptedResponse),
        }
    }

    fn poll_stop_status(&mut self) -> ProcessStopStatus {
        match self.confirmation {
            Confirmation::OnAttempt(n) if n == self.kills => {
                let status = gate_stop::confirmed();
                let ProcessStopStatus::ConfirmedWithOutput { termination, .. } = status else {
                    return status;
                };
                match self.result.take() {
                    Some(Ok(output)) => {
                        ProcessStopStatus::ConfirmedWithOutput { termination, output }
                    }
                    _ => ProcessStopStatus::ConfirmedStopped(termination),
                }
            }
            Confirmation::AfterExhaustion(_) => ProcessStopStatus::StillRunning,
            _ => ProcessStopStatus::Inconclusive,
        }
    }

    fn poll_stop_status_after_kill_exhaustion(&mut self) -> ProcessStopStatus {
        assert_eq!(self.kills, 16);
        if let Confirmation::AfterExhaustion(left) = &mut self.confirmation {
            *left -= 1;
            if *left == 0 {
                return gate_stop::confirmed();
            }
        }
        ProcessStopStatus::Inconclusive
    }

    fn adopt_orphan_on_drop(&self) -> bool {
        false
    }
}

enum SpawnOutcome {
    Ready(Result<ProcessOutput, ProcessError>),
    Pending,
    SpawnErr(ProcessError),
    FailedAfter(Rc<ManualClock>, u64, ProcessFailure),
    Unconfirmed(ProcessError, Confirmation),
    UnconfirmedNoHandle(ProcessError),
    Delayed(Option<ProcessError>, Confirmation),
}

struct MockSpawner {
    queue: VecDeque<SpawnOutcome>,
}

impl MockSpawner {
    fn new(items: Vec<SpawnOutcome>) -> Self {
        Self { queue: VecDeque::from(items) }
    }
}

impl ProcessSpawner for MockSpawner {
    type Handle = ScriptHandle;

    fn max_timeout(&self) -> Option<CliTimeoutSecs> {
        Some(CliTimeoutSecs::const_new::<60>())
    }

    fn spawn(&mut self, spec: &CommandSpec) -> Result<Self::Handle, ProcessError> {
        self.spawn_with_env_policy(spec, &ChildEnvPolicy::minimal(), None, None).map_err(
            |failure| match failure {
                ProcessFailure::Terminal(error) | ProcessFailure::Unconfirmed { error, .. } => {
                    error
                }
            },
        )
    }

    fn spawn_with_env_policy(
        &mut self,
        spec: &CommandSpec,
        _env_policy: &ChildEnvPolicy,
        _timeout: Option<CliTimeoutSecs>,
        _budget_ms: Option<u64>,
    ) -> Result<Self::Handle, ProcessFailure> {
        assert_ne!(spec.program.as_str(), "must-not-start");
        match self.queue.pop_front().unwrap_or(SpawnOutcome::Pending) {
            SpawnOutcome::Ready(res) => Ok(ScriptHandle::new(Some(res))),
            SpawnOutcome::Pending => Ok(ScriptHandle::new(None)),
            SpawnOutcome::SpawnErr(error) => Err(ProcessFailure::Terminal(error)),
            SpawnOutcome::FailedAfter(clock, elapsed, failure) => {
                let _ = clock.advance_millis(elapsed);
                Err(failure)
            }
            SpawnOutcome::Unconfirmed(error, confirmation) => {
                let handle = ScriptHandle { result: None, kills: 0, confirmation };
                Err(ProcessFailure::with_unconfirmed_stop(
                    error,
                    BoxedSpawnedProcess::new(Box::new(handle)),
                ))
            }
            SpawnOutcome::UnconfirmedNoHandle(error) => {
                Err(ProcessFailure::Unconfirmed { error, stop_handle: None })
            }
            SpawnOutcome::Delayed(first, confirmation) => {
                Ok(ScriptHandle { result: first.map(Err), kills: 0, confirmation })
            }
        }
    }
}

fn make_port(
    outcomes: Vec<SpawnOutcome>,
    routes: GateRouteTable,
) -> PlanGateWorkerPort<MockSpawner, SystemClock, OsTempIdPort> {
    make_port_with_clock(outcomes, routes, SystemClock::new())
}

fn make_port_with_clock<C: ClockPort + Copy>(
    outcomes: Vec<SpawnOutcome>,
    routes: GateRouteTable,
    clock: C,
) -> PlanGateWorkerPort<MockSpawner, C, OsTempIdPort> {
    let shared = SharedSpawner::new(MockSpawner::new(outcomes));
    let cli_spawner = PinnedWorktreeSpawner::new(shared.clone(), clock);
    let gate_spawner = PinnedWorktreeSpawner::new(shared, clock);
    let provider_cfg = build_cli_provider_config(
        CliProviderKind::Agy,
        None,
        CliExecutionMode::ReadOnly,
        &CliEnvPassthrough::default(),
    );
    let task_router =
        CapabilityTaskRouter::new().with_unrouted_policy(UnroutedJobPolicy::FailClosed);
    let ordered = ConcurrentCliWorkerPort::with_clock_and_temp_id(
        provider_cfg,
        cli_spawner,
        clock,
        OsTempIdPort::new(),
        Vec::new(),
    )
    .with_task_router(task_router)
    .into_ordered();
    PlanGateWorkerPort::new(ordered, gate_spawner, clock, routes)
}

fn gate_route(commands: Vec<GateCommandSpec>) -> (TaskRouteKey, GateTaskRoute) {
    let key = TaskRouteKey::new(
        ScopeInstanceId::const_new::<1>(),
        TransitionId::const_new::<2>(),
        CapabilityId::const_new::<2025>(),
    );
    let route = GateTaskRoute {
        task_id: TaskId::try_new("T-A".to_owned()).expect("id"),
        attempt: Some(
            TaskAttempt::try_new(TaskTryNumber::const_new::<1>(), MaxTaskTries::const_new::<2>())
                .expect("attempt"),
        ),
        working_dir: WorkingDir::try_new(
            std::fs::canonicalize(std::env::temp_dir())
                .expect("canon temp dir")
                .to_str()
                .expect("utf8")
                .to_owned(),
        )
        .expect("wd"),
        commands,
    };
    (key, route)
}

fn gate_cmd(prog: &str, timeout_secs: Option<CliTimeoutSecs>) -> GateCommandSpec {
    GateCommandSpec {
        fails_before_work: false,
        program: ProgramName::try_new(prog.to_owned()).expect("prog"),
        args: CommandArgs::default(),
        timeout_secs,
    }
}

fn make_job(job_id: u64, transition: u16, capability: u16) -> DispatchedJob<String> {
    let cap = CapabilityId::try_new(NonZeroU16::new(capability).expect("nz")).expect("cap");
    DispatchedJob {
        job_id: JobId::try_new(NonZeroU64::new(job_id).expect("nz")).expect("job"),
        scope: ScopeInstanceId::const_new::<1>(),
        transition: TransitionId::try_new(NonZeroU16::new(transition).expect("nz")).expect("trans"),
        input: EffectiveInput::new(cap, Context::empty()),
        deadline_epoch_ms: None,
    }
}

enum Work {
    Gated,
    Ungated,
    Child,
}

pub(super) fn check_work_limits(job_number: u64) {
    use symbiote_adapter_cli::{CliTaskRoute, LivenessTimeoutSecs};

    use Work::{Child, Gated, Ungated};

    let job = JobId::try_new(NonZeroU64::new(job_number).expect("nonzero")).expect("job");
    let limit = CliTimeoutSecs::const_new::<60>();
    let timeout = ProcessError::TimedOut { timeout: limit };
    let failed = WorkerReport::Failed { job, reason: FailureKind::TimedOut };
    let verified = WorkerReport::Succeeded {
        job,
        outcome: WORK_DONE_GUARD,
        context_delta: vec![format!(
            "Worker {job_number} timed out at the hard limit (--task-timeout PT1M) without reporting done. Work may be unfinished."
        )],
        expansion: None,
    };
    // The durable deadline can precede the process's monotonic deadline.
    // Either one can expire while the other clock still has time left.
    for (kind, spawn, seconds, deadline, elapsed, expected) in [
        (Gated, SpawnOutcome::Pending, limit, Some(60_001), 60_000, &verified),
        (Gated, SpawnOutcome::Pending, limit, Some(60_000), 60_000, &verified),
        (Gated, SpawnOutcome::Pending, limit, Some(59_999), 59_999, &verified),
        (Gated, SpawnOutcome::Pending, limit, Some(60_000), 1_000, &failed),
        (
            Gated,
            SpawnOutcome::Pending,
            CliTimeoutSecs::const_new::<61>(),
            Some(60_000),
            60_000,
            &failed,
        ),
        (Gated, SpawnOutcome::Pending, limit, None, 60_000, &failed),
        (Gated, SpawnOutcome::SpawnErr(timeout.clone()), limit, Some(60_000), 60_000, &failed),
        (Gated, SpawnOutcome::Ready(Err(timeout)), limit, Some(60_000), 999, &failed),
        (Ungated, SpawnOutcome::Pending, limit, Some(60_000), 60_000, &failed),
        (Child, SpawnOutcome::Pending, limit, Some(60_000), 60_000, &failed),
    ] {
        let clock = ManualClock::new();
        let shared = SharedSpawner::new(MockSpawner::new(vec![
            spawn,
            SpawnOutcome::Delayed(None, Confirmation::Never),
        ]));
        let config = build_cli_provider_config(
            CliProviderKind::Agy,
            None,
            CliExecutionMode::ReadOnly,
            &CliEnvPassthrough::default(),
        )
        .with_timeout_secs(seconds)
        .with_liveness_timeout_secs(Some(LivenessTimeoutSecs::const_new::<1>()));
        let mut work = make_job(job_number, 1, 1001);
        work.deadline_epoch_ms = deadline.map(EpochMillis::from_millis);
        let route = gate_route(vec![gate_cmd("check", None)]);
        let key = TaskRouteKey::for_job(&work);
        let cli = CliTaskRoute::with_working_dir(route.1.working_dir.clone());
        let gates = match kind {
            Gated => BTreeMap::from([route]),
            Ungated => BTreeMap::new(),
            Child => {
                work.scope = ScopeInstanceId::const_new::<2>();
                BTreeMap::from([route])
            }
        };
        let worker = ConcurrentCliWorkerPort::with_clock_and_temp_id(
            config,
            PinnedWorktreeSpawner::new(shared.clone(), &clock),
            &clock,
            OsTempIdPort::new(),
            Vec::new(),
        )
        .into_ordered();
        let mut port = PlanGateWorkerPort::new(
            worker,
            PinnedWorktreeSpawner::new(shared, &clock),
            &clock,
            gates,
        );
        assert_eq!(port.task_router_mut().insert(key, TaskRoute::Cli(cli)), Ok(None));
        port.dispatch(work.clone()).expect("work");
        if port.cli_inner().in_flight_count() == 1 {
            assert!(matches!(port.dispatch(work), Err(WorkerError::DispatchRejected(_))));
            assert_eq!(port.poll_report(), Some(WorkerReport::Started { job }));
        }
        let _ = port.clock().advance_millis(elapsed);
        if expected == &verified && deadline == Some(elapsed) {
            port.send_cancel(job, CancelSignal::Interrupted);
        }

        let report = port.poll_durable_report();

        assert_eq!(report.as_ref(), Some(expected), "{seconds:?} {deadline:?} {elapsed}");
        assert_eq!(port.unacknowledged_report(), report);
        port.acknowledge_report(JobId::const_new::<999>());
        let _ = clock.advance_millis(60_000);
        assert_eq!(port.poll_durable_report(), report);
        assert_eq!(port.poll_sequenced_report().map(|entry| entry.report), report);
        assert_eq!(port.unacknowledged_report(), None);
        assert_eq!(port.job_ownership(job), WorkerJobOwnership::Unknown);
        if expected == &verified {
            check_gate_after_timeout(&mut port);
        }
    }
}

fn check_gate_after_timeout(
    port: &mut PlanGateWorkerPort<MockSpawner, &symbiote_runtime::ManualClock, OsTempIdPort>,
) {
    let gate = make_job(999, 2, 2025);
    let job = gate.job_id;
    port.dispatch(gate.clone()).expect("verify work");
    assert_eq!(port.next_gate_wait(), Duration::from_secs(60));
    assert_eq!(port.poll_report(), Some(WorkerReport::Started { job }));

    port.send_cancel(job, CancelSignal::FenceRetired);

    assert_eq!(port.next_gate_wait(), Duration::from_millis(50));
    assert!(matches!(port.dispatch(gate), Err(WorkerError::DispatchRejected(_))));
    assert_eq!(port.job_ownership(job), WorkerJobOwnership::Owned);
}

#[test]
fn only_a_confirmed_task_timeout_routes_to_the_gate_until_acknowledged() {
    check_work_limits(7);
}

#[test]
fn gate_worker_covers_timeout_spawn_error_empty_commands_and_poll_paths() {
    let (key, route_empty) = gate_route(Vec::new());
    let mut routes = BTreeMap::new();
    drop(routes.insert(key, route_empty));
    let mut port = make_port(Vec::new(), routes);
    assert!(port.current_epoch_millis().is_some());
    assert_eq!(port.retention_state(), WorkerRetentionState::Clean);
    assert!(port.session_binding().is_none());
    assert!(port.session_initial_context().is_none());

    // Empty commands emit Started then Failed(ValidationRejected).
    let job = make_job(1, 2, 2025);
    assert_eq!(port.producer_provenance(&job), ProducerProvenance::Synthetic);
    assert_eq!(port.steered_producer_provenance(&job, &[]), ProducerProvenance::Synthetic);
    port.dispatch(job).expect("dispatch");
    assert_eq!(port.job_ownership(JobId::const_new::<1>()), WorkerJobOwnership::Owned);
    assert_eq!(port.retention_state(), WorkerRetentionState::RetainingWork);

    // DirtyUnbound session checks while unbound gate work is retained.
    let binding = SessionBinding::new(
        SessionId::const_new::<1>(),
        SessionOriginDigest::from_bytes(b"gate-unit"),
    );
    let empty_ctx = Context::empty();
    assert_eq!(port.verify_session_binding(binding), Err(WorkerSessionError::DirtyUnbound));
    assert_eq!(port.bind_session(binding), Err(WorkerSessionError::DirtyUnbound));
    assert_eq!(
        port.verify_session_binding_with_context(binding, &empty_ctx),
        Err(WorkerSessionError::DirtyUnbound)
    );
    assert_eq!(
        port.bind_session_with_context(binding, &empty_ctx),
        Err(WorkerSessionError::DirtyUnbound)
    );

    // Drain via poll_sequenced_report.
    let r1 = port.poll_sequenced_report().expect("started");
    assert!(matches!(r1.report, WorkerReport::Started { .. }));
    let r2 = port.poll_sequenced_report().expect("failed");
    assert!(matches!(
        r2.report,
        WorkerReport::Failed { reason: FailureKind::ValidationRejected, .. }
    ));
    assert!(port.poll_report().is_none());

    // Bind session on a clean unbound port succeeds (cover unbound clean paths before binding).
    let mut clean_port = make_port(Vec::new(), BTreeMap::new());
    assert!(clean_port.verify_session_binding(binding).is_ok());
    assert!(clean_port.verify_session_binding_with_context(binding, &empty_ctx).is_ok());
    assert!(clean_port.bind_session(binding).is_ok());
    // Re-binding an already-bound port exercises the already-bound branch on bind_session.
    assert!(clean_port.bind_session(binding).is_ok());
    let mut clean_port2 = make_port(Vec::new(), BTreeMap::new());
    assert!(clean_port2.bind_session_with_context(binding, &empty_ctx).is_ok());
    assert!(clean_port2.verify_session_binding_with_context(binding, &empty_ctx).is_ok());
    assert!(clean_port2.verify_session_binding(binding).is_ok());
    assert_eq!(clean_port2.session_binding(), Some(binding));
    assert_eq!(clean_port2.session_initial_context(), Some(&empty_ctx));
}

#[test]
fn gate_worker_covers_timeouts_spawn_errors_cancel_and_cli_fallthrough() {
    // Spawn timeout -> GATE_FAIL_GUARD with timed_out feedback; spawn error -> CapabilityError.
    let (key, route_two) = gate_route(vec![
        gate_cmd("cmd1", Some(CliTimeoutSecs::const_new::<10>())),
        gate_cmd("cmd2", Some(CliTimeoutSecs::const_new::<15>())),
    ]);
    let mut routes = BTreeMap::new();
    drop(routes.insert(key, route_two));
    let mut port = make_port(
        vec![
            SpawnOutcome::SpawnErr(ProcessError::TimedOut {
                timeout: CliTimeoutSecs::const_new::<10>(),
            }),
            SpawnOutcome::Unconfirmed(ProcessError::NoScriptedResponse, Confirmation::OnAttempt(1)),
            SpawnOutcome::UnconfirmedNoHandle(ProcessError::NoScriptedResponse),
            // 3rd job: cmd1 succeeds, cmd2 times out on spawn.
            SpawnOutcome::Ready(Ok(ProcessOutput::new(
                ProcessExit::SUCCESS,
                String::new(),
                String::new(),
            ))),
            SpawnOutcome::SpawnErr(ProcessError::TimedOut {
                timeout: CliTimeoutSecs::const_new::<15>(),
            }),
            // 4th job: cmd1 succeeds, cmd2 fails to spawn.
            SpawnOutcome::Ready(Ok(ProcessOutput::new(
                ProcessExit::SUCCESS,
                String::new(),
                String::new(),
            ))),
            SpawnOutcome::SpawnErr(ProcessError::NoScriptedResponse),
            // 5th job: cmd1 times out during try_wait.
            SpawnOutcome::Ready(Err(ProcessError::TimedOut {
                timeout: CliTimeoutSecs::const_new::<10>(),
            })),
            // 6th job: cmd1 errors during try_wait.
            SpawnOutcome::Ready(Err(ProcessError::NoScriptedResponse)),
        ],
        routes,
    );

    // Deadline calculation sums per-command timeouts.
    let deadline = port.next_job_deadline(JobDeadlineTarget {
        scope: ScopeInstanceId::const_new::<1>(),
        transition: TransitionId::const_new::<2>(),
        capability: CapabilityId::const_new::<2025>(),
    });
    assert!(deadline.is_some());

    // Job 10: immediate spawn timeout -> GATE_FAIL_GUARD (including re-polling active Gate source).
    port.dispatch_with_guidance(make_job(10, 2, 2025), &[]).expect("dispatch");
    assert!(matches!(port.poll_durable_report(), Some(WorkerReport::Started { .. })));
    assert!(matches!(port.poll_durable_report(), Some(WorkerReport::Started { .. })));
    assert!(port.unacknowledged_report().is_some());
    assert!(port.unacknowledged_report_seq().is_some());
    // Acknowledging a mismatched JobId retains ActivePollSource::Gate.
    port.acknowledge_report(JobId::const_new::<999>());
    assert!(port.unacknowledged_report().is_some());
    port.acknowledge_report(JobId::const_new::<10>());
    let rep = port.poll_durable_report().expect("timeout feedback");
    assert!(matches!(
        rep,
        WorkerReport::Succeeded { outcome, .. } if outcome == GATE_FAIL_GUARD
    ));
    port.acknowledge_report(JobId::const_new::<10>());
    assert!(port.unacknowledged_report().is_none());

    // Job 11 confirms the stop. Job 111 cannot, and keeps its place.
    port.dispatch(make_job(11, 2, 2025)).expect("dispatch");
    assert!(matches!(port.poll_report(), Some(WorkerReport::Started { .. })));
    assert!(matches!(
        port.poll_report(),
        Some(WorkerReport::Failed { reason: FailureKind::CapabilityError, .. })
    ));
    port.dispatch(make_job(111, 2, 2025)).expect("dispatch no handle");
    assert!(matches!(port.poll_report(), Some(WorkerReport::Started { .. })));
    assert_eq!(port.poll_report(), None);
    assert_eq!(port.job_ownership(JobId::const_new::<111>()), WorkerJobOwnership::Owned);

    // Job 12: cmd1 ok -> cmd2 spawn timeout -> GATE_FAIL_GUARD.
    port.dispatch(make_job(12, 2, 2025)).expect("dispatch");
    assert!(matches!(port.poll_report(), Some(WorkerReport::Started { .. })));
    assert!(matches!(
        port.poll_report(),
        Some(WorkerReport::Succeeded { outcome, .. }) if outcome == GATE_FAIL_GUARD
    ));

    // Job 13: cmd1 ok -> cmd2 spawn error -> CapabilityError.
    port.dispatch(make_job(13, 2, 2025)).expect("dispatch");
    assert!(matches!(port.poll_report(), Some(WorkerReport::Started { .. })));
    assert!(matches!(
        port.poll_report(),
        Some(WorkerReport::Failed { reason: FailureKind::CapabilityError, .. })
    ));

    // Job 14: cmd1 try_wait timeout -> GATE_FAIL_GUARD.
    port.dispatch(make_job(14, 2, 2025)).expect("dispatch");
    assert!(matches!(port.poll_report(), Some(WorkerReport::Started { .. })));
    assert!(matches!(
        port.poll_report(),
        Some(WorkerReport::Succeeded { outcome, .. }) if outcome == GATE_FAIL_GUARD
    ));

    // Job 15: cmd1 try_wait error -> CapabilityError.
    port.dispatch(make_job(15, 2, 2025)).expect("dispatch");
    assert!(matches!(port.poll_report(), Some(WorkerReport::Started { .. })));
    assert!(matches!(
        port.poll_report(),
        Some(WorkerReport::Failed { reason: FailureKind::CapabilityError, .. })
    ));
}

#[test]
fn gate_worker_covers_cancel_cursor_cli_fallthrough_and_shared_spawner() {
    let (key, route_one) = gate_route(vec![gate_cmd("cmd1", None)]);
    let mut routes = BTreeMap::new();
    drop(routes.insert(key, route_one));
    let mut port = make_port(vec![SpawnOutcome::Pending], routes);

    // Restore cursor (including repeated restore for same job) + cancel + CLI delegation paths.
    let _ = port.cli_inner();
    port.restore_job_report_cursor(
        JobId::const_new::<20>(),
        JobReportCursor::Next(JobReportSeq::const_new::<3>()),
    );
    port.restore_job_report_cursor(
        JobId::const_new::<20>(),
        JobReportCursor::Next(JobReportSeq::const_new::<5>()),
    );
    port.restore_job_report_cursor(JobId::const_new::<20>(), JobReportCursor::Exhausted);
    port.deliver_steering_guidance(
        JobId::const_new::<20>(),
        &[SteeringGuidance::try_new("focus".to_owned()).expect("guidance")],
    );
    // Cancel pending gate job with Requested emits CancelAcknowledged + Failed(Cancelled).
    port.dispatch(make_job(21, 2, 2025)).expect("dispatch pending");
    assert_eq!(port.retention_state(), WorkerRetentionState::RetainingWork);
    assert_eq!(port.job_ownership(JobId::const_new::<21>()), WorkerJobOwnership::Owned);
    let cancel_ev = EventId::try_new(1, 9).expect("cancel event id");
    port.send_cancel(JobId::const_new::<21>(), CancelSignal::Requested(cancel_ev));
    assert!(matches!(port.poll_report(), Some(WorkerReport::Started { .. })));
    assert!(matches!(port.poll_report(), Some(WorkerReport::CancelAcknowledged { .. })));
    assert!(matches!(
        port.poll_report(),
        Some(WorkerReport::Failed { reason: FailureKind::Cancelled, .. })
    ));
    // Cancel non-gate job delegates to cli_worker.
    port.send_cancel(JobId::const_new::<99>(), CancelSignal::FenceRetired);

    // Unrouted CLI job falls through to cli_worker (FailClosed -> Failed(ValidationRejected)).
    let cli_job = make_job(30, 99, 1);
    assert_eq!(port.producer_provenance(&cli_job), ProducerProvenance::Synthetic);
    assert_eq!(port.steered_producer_provenance(&cli_job, &[]), ProducerProvenance::Synthetic);
    assert!(
        port.next_job_deadline(JobDeadlineTarget {
            scope: ScopeInstanceId::const_new::<1>(),
            transition: TransitionId::const_new::<99>(),
            capability: CapabilityId::const_new::<1>(),
        })
        .is_some()
    );
    port.dispatch(cli_job).expect("cli dispatch");
    assert!(matches!(
        port.poll_durable_report(),
        Some(WorkerReport::Failed { reason: FailureKind::ValidationRejected, .. })
    ));
    assert!(matches!(
        port.poll_durable_report(),
        Some(WorkerReport::Failed { reason: FailureKind::ValidationRejected, .. })
    ));
    assert!(port.unacknowledged_report().is_some());
    assert!(port.unacknowledged_report_seq().is_some());
    // Acknowledging a mismatched JobId retains ActivePollSource::Cli.
    port.acknowledge_report(JobId::const_new::<999>());
    assert!(port.unacknowledged_report().is_some());
    port.acknowledge_report(JobId::const_new::<30>());
    // Sequenced poll fallthrough to cli_worker.
    port.dispatch_with_guidance(make_job(31, 99, 1), &[]).expect("cli dispatch 2");
    assert!(matches!(
        port.poll_sequenced_report().map(|r| r.report),
        Some(WorkerReport::Failed { reason: FailureKind::ValidationRejected, .. })
    ));
    // Acknowledge when active_poll_source is None is a safe no-op.
    port.acknowledge_report(JobId::const_new::<30>());
    assert!(port.unacknowledged_report().is_none());
    assert!(port.unacknowledged_report_seq().is_none());

    // Verify SharedSpawner direct trait methods work.
    let mut shared = SharedSpawner::new(MockSpawner::new(vec![
        SpawnOutcome::Ready(Ok(ProcessOutput::new(
            ProcessExit::Exited(ExitCode::const_new::<1>()),
            String::new(),
            String::new(),
        ))),
        SpawnOutcome::Pending,
        SpawnOutcome::Pending,
        SpawnOutcome::Pending,
    ]));
    assert_eq!(shared.max_timeout(), Some(CliTimeoutSecs::const_new::<60>()));
    let dummy_spec = CommandSpec {
        program: ProgramName::try_new("true".to_owned()).expect("prog"),
        args: CommandArgs::default(),
        stdin: CommandStdin::empty(),
        working_dir: None,
    };
    assert!(shared.spawn(&dummy_spec).is_ok());
    assert!(shared.spawn_with_timeout(&dummy_spec, CliTimeoutSecs::const_new::<5>()).is_ok());
    assert!(shared.spawn_with_budget(&dummy_spec, CliTimeoutSecs::const_new::<5>(), 1_000).is_ok());
    assert!(shared.spawn_with_stop_handle(&dummy_spec, None, None).is_ok());
}

#[test]
fn gate_worker_covers_multi_command_pass_non_zero_fail_pending_and_delegation_paths() {
    let mut routes = GateRouteTable::new();
    let attempt =
        TaskAttempt::try_new(TaskTryNumber::const_new::<1>(), MaxTaskTries::const_new::<2>())
            .expect("attempt");
    let workdir = WorkingDir::try_new(
        std::fs::canonicalize(std::env::temp_dir())
            .expect("canon temp")
            .to_str()
            .expect("utf8")
            .to_owned(),
    )
    .expect("workdir");
    let cmd = gate_cmd("true", None);
    drop(routes.insert(
        TaskRouteKey::root(TransitionId::const_new::<40>(), CapabilityId::const_new::<1>()),
        GateTaskRoute {
            task_id: TaskId::try_new("T-PASS".to_owned()).expect("tid"),
            attempt: Some(attempt),
            working_dir: workdir.clone(),
            commands: vec![cmd.clone(), cmd.clone()],
        },
    ));
    drop(routes.insert(
        TaskRouteKey::root(TransitionId::const_new::<41>(), CapabilityId::const_new::<1>()),
        GateTaskRoute {
            task_id: TaskId::try_new("T-FAIL".to_owned()).expect("tid"),
            attempt: Some(attempt),
            working_dir: workdir,
            commands: vec![cmd],
        },
    ));

    let mut port = make_port(
        vec![
            SpawnOutcome::Pending,
            SpawnOutcome::Ready(Ok(ProcessOutput::new(
                ProcessExit::Exited(ExitCode::const_new::<1>()),
                "fail stdout".to_owned(),
                "fail stderr".to_owned(),
            ))),
        ],
        routes.clone(),
    );
    // Empty durable poll + unknown job_ownership + cancel of unknown job.
    assert!(port.poll_durable_report().is_none());
    assert_eq!(port.job_ownership(JobId::const_new::<404>()), WorkerJobOwnership::Unknown);
    port.send_cancel(JobId::const_new::<404>(), CancelSignal::FenceRetired);

    // Pending command stays active across poll_report (covers `Ok(None)` in `advance_gate_jobs`),
    // and FenceRetired cancels it cleanly without emitting CancelAcknowledged.
    port.dispatch(make_job(40, 40, 1)).expect("dispatch pending");
    assert!(matches!(port.poll_report(), Some(WorkerReport::Started { .. })));
    assert!(port.poll_report().is_none());
    assert_eq!(port.retention_state(), WorkerRetentionState::RetainingWork);
    port.send_cancel(JobId::const_new::<40>(), CancelSignal::FenceRetired);
    assert!(port.poll_report().is_none());

    // Non-zero exit emits GATE_FAIL_GUARD with feedback context.
    port.dispatch(make_job(41, 41, 1)).expect("dispatch fail");
    assert!(matches!(port.poll_report(), Some(WorkerReport::Started { .. })));
    let fail_rep = port.poll_report().expect("gate fail report");
    assert!(matches!(
        fail_rep,
        WorkerReport::Succeeded { outcome, ref context_delta, .. }
            if outcome == GATE_FAIL_GUARD && context_delta[0].contains("exit=code_1")
    ));

    // Fresh port where 2-command gate succeeds on both commands -> GATE_PASS_GUARD.
    let ok_out = || {
        SpawnOutcome::Ready(Ok(ProcessOutput::new(
            ProcessExit::Exited(ExitCode::const_new::<0>()),
            String::new(),
            String::new(),
        )))
    };
    let mut pass_port = make_port(vec![ok_out(), ok_out()], routes);
    pass_port.dispatch(make_job(42, 40, 1)).expect("dispatch 2-cmd pass");
    assert!(matches!(pass_port.poll_report(), Some(WorkerReport::Started { .. })));
    let pass_rep = pass_port.poll_report().expect("gate pass report");
    assert!(matches!(
        pass_rep,
        WorkerReport::Succeeded { outcome, ref context_delta, .. }
            if outcome == GATE_PASS_GUARD && context_delta[0].contains("commands=2")
    ));

    // bind_session_with_context rejects mismatched rebind cleanly.
    let ctx = Context::empty();
    pass_port
        .bind_session_with_context(
            SessionBinding::new(SessionId::const_new::<1>(), SessionOriginDigest::from_bytes(b"a")),
            &ctx,
        )
        .expect("bind a");
    assert!(matches!(
        pass_port.bind_session_with_context(
            SessionBinding::new(
                SessionId::const_new::<2>(),
                SessionOriginDigest::from_bytes(b"b"),
            ),
            &ctx,
        ),
        Err(WorkerSessionError::AlreadyBound { .. })
    ));
}

#[test]
fn gate_worker_poll_durable_does_not_wedge_after_cursor_restore_clears_unacked() {
    let (key, route_one) = gate_route(vec![gate_cmd("true", None)]);
    let mut routes = BTreeMap::new();
    drop(routes.insert(key, route_one));
    let mut port = make_port(vec![SpawnOutcome::Pending], routes);

    // Dispatching a pending gate job enqueues Started (seq 1).
    let gate_job = make_job(77, 2, 2025);
    port.dispatch(gate_job).expect("dispatch gate job");

    // Latch Started from gate_orderer as the active durable report.
    assert!(matches!(port.poll_durable_report(), Some(WorkerReport::Started { .. })));
    assert_eq!(port.unacknowledged_report_seq(), Some(JobReportSeq::INITIAL));

    // Restoring the cursor past seq 1 clears gate_orderer's unacknowledged report without
    // calling acknowledge_report.
    let next_seq = JobReportSeq::INITIAL.next().expect("seq 2");
    port.restore_job_report_cursor(JobId::const_new::<77>(), JobReportCursor::Next(next_seq));
    assert!(port.unacknowledged_report().is_none());

    // Now dispatch an unrouted CLI job (which fails closed on cli_worker); durable polling
    // must deliver cli_worker's report instead of wedging on a stale active_poll_source latch.
    let cli_job = make_job(78, 99, 99);
    port.dispatch(cli_job).expect("dispatch cli job");
    assert!(matches!(
        port.poll_durable_report(),
        Some(WorkerReport::Failed { job, .. }) if job == JobId::const_new::<78>()
    ));
    port.acknowledge_report(JobId::const_new::<78>());
    assert!(port.poll_durable_report().is_none());
}

/// Bound to `spec/features/app.feature` (`@APP-54`).
#[test]
fn a_gate_that_may_still_run_is_not_reported_as_ended() {
    check_unconfirmed_gate(32);
}

pub(super) fn check_unconfirmed_gate(polls: u8) {
    use CliFailureClass::{Cancelled, PollFailed, SpawnFailed, TimedOut};

    let job = JobId::const_new::<40>();
    let error = ProcessError::NoScriptedResponse;
    let clock = Rc::new(ManualClock::new());
    for (outcome, reason) in [
        (SpawnOutcome::Unconfirmed(error.clone(), Confirmation::Never), SpawnFailed),
        (SpawnOutcome::UnconfirmedNoHandle(error.clone()), SpawnFailed),
        (SpawnOutcome::SpawnErr(ProcessError::RunnerPanicked), SpawnFailed),
        (
            SpawnOutcome::SpawnErr(ProcessError::UnconfirmedTermination("private".to_owned())),
            SpawnFailed,
        ),
        (
            SpawnOutcome::FailedAfter(
                Rc::clone(&clock),
                60_000,
                ProcessFailure::Terminal(ProcessError::RunnerPanicked),
            ),
            TimedOut,
        ),
        (SpawnOutcome::Delayed(Some(error), Confirmation::Never), PollFailed),
        (SpawnOutcome::Delayed(None, Confirmation::Never), Cancelled),
        (
            SpawnOutcome::Delayed(
                Some(ProcessError::TimedOut { timeout: CliTimeoutSecs::DEFAULT }),
                Confirmation::Never,
            ),
            TimedOut,
        ),
    ] {
        let missing = matches!(
            outcome,
            SpawnOutcome::UnconfirmedNoHandle(_)
                | SpawnOutcome::SpawnErr(_)
                | SpawnOutcome::FailedAfter(..)
        );
        let routes = BTreeMap::from([gate_route(vec![gate_cmd("gate", None)])]);
        let mut port = make_port_with_clock(vec![outcome], routes, clock.as_ref());
        port.dispatch(make_job(40, 2, 2025)).expect("dispatch");
        assert_eq!(port.unconfirmed_gate_stops().len(), usize::from(missing));
        if reason == Cancelled {
            assert_eq!(port.next_gate_wait(), Duration::from_secs(60));
            let asked = EventId::try_new(1, 9).expect("event id");
            port.send_cancel(job, CancelSignal::Requested(asked));
        }
        assert_eq!(port.poll_report(), Some(WorkerReport::Started { job }));
        let wait = if missing { Duration::MAX } else { Duration::from_millis(50) };
        for _ in 0..polls {
            assert_eq!(port.next_gate_wait(), wait);
            assert_eq!(port.poll_report(), None);
            assert_eq!(port.job_ownership(job), WorkerJobOwnership::Owned);
            assert_eq!(port.retention_state(), WorkerRetentionState::RetainingWork);
        }
        let notices = port.unconfirmed_gate_stops();
        assert_eq!(notices.len(), 1);
        assert_eq!(notices[0].job, job);
        assert_eq!(notices[0].reason, reason);
        let (_, line) = crate::plan_runner::ndjson::format_worker_stop_unconfirmed(
            &notices[0],
            None,
            None,
            0,
            7,
        );
        assert_eq!(line.contains("Waiting for confirmation with 7 polls left"), !missing);
        assert_eq!(line.contains("Interrupt the run"), missing);
        assert_eq!(
            notices[0].last_error,
            if missing { "no stop handle" } else { "process stop I/O failed" }
        );
    }
}

pub(super) fn check_delayed_stop(attempt: u8, look: u8) {
    let job = JobId::const_new::<40>();
    let clock = ManualClock::new();
    let cancel_event = EventId::try_new(1, 9).expect("event id");
    let request = CancelSignal::Requested(cancel_event);
    let timeout = ProcessError::TimedOut { timeout: CliTimeoutSecs::const_new::<10>() };
    for (confirmation, checks) in [
        (Confirmation::OnAttempt(attempt), attempt),
        (Confirmation::AfterExhaustion(look), 16 + look),
    ] {
        let start = SpawnOutcome::Unconfirmed(ProcessError::NoScriptedResponse, confirmation);
        let trial = SpawnOutcome::Delayed(Some(timeout.clone()), confirmation);
        let pending = || SpawnOutcome::Delayed(None, confirmation);
        let failed = || SpawnOutcome::Delayed(Some(ProcessError::NoScriptedResponse), confirmation);
        for (outcome, is_trial, cancel, expected) in [
            (start, false, None, Some(FailureKind::CapabilityError)),
            (trial, true, None, Some(FailureKind::TimedOut)),
            (pending(), false, Some(request), Some(FailureKind::Cancelled)),
            (pending(), false, Some(CancelSignal::Interrupted), None),
            (pending(), false, Some(CancelSignal::FenceRetired), None),
            (failed(), false, Some(request), Some(FailureKind::Cancelled)),
            (failed(), false, Some(CancelSignal::FenceRetired), None),
        ] {
            let (key, mut route) = gate_route(vec![gate_cmd("gate", None)]);
            if is_trial {
                route.attempt = None;
            } else {
                route.commands.push(gate_cmd("must-not-start", None));
            }
            // Failed starts try once during dispatch and again on the first poll.
            let tried = if matches!(outcome, SpawnOutcome::Unconfirmed(..)) { 2 } else { 1 };
            let mut port =
                make_port_with_clock(vec![outcome], BTreeMap::from([(key, route)]), &clock);
            port.dispatch(make_job(40, 2, 2025)).expect("dispatch");
            assert_eq!(port.poll_report(), Some(WorkerReport::Started { job }));
            // A cancel of another job does not touch the gate.
            port.send_cancel(JobId::const_new::<41>(), CancelSignal::FenceRetired);
            if let Some(signal) = cancel {
                port.send_cancel(job, signal);
                if signal == request {
                    port.send_cancel(job, CancelSignal::Interrupted);
                }
                // A fence cannot erase a request or restart the retry budget.
                port.send_cancel(job, CancelSignal::FenceRetired);
            }

            for count in tried..checks - 1 {
                assert_eq!(port.unconfirmed_gate_stops().len(), usize::from(count >= 16));
                assert_eq!(port.poll_report(), None);
                assert_eq!(port.job_ownership(job), WorkerJobOwnership::Owned);
                assert_eq!(port.retention_state(), WorkerRetentionState::RetainingWork);
            }
            if expected == Some(FailureKind::Cancelled) {
                assert_eq!(
                    port.poll_report(),
                    Some(WorkerReport::CancelAcknowledged { job, cancel_event })
                );
            }
            let report = if cancel == Some(CancelSignal::Interrupted) {
                Some(WorkerReport::InDoubt { job })
            } else {
                expected.map(|reason| WorkerReport::Failed { job, reason })
            };
            assert_eq!(port.poll_report(), report);
            assert_eq!(port.poll_report(), None);
            assert_eq!(port.job_ownership(job), WorkerJobOwnership::Unknown);
            assert_eq!(port.retention_state(), WorkerRetentionState::Clean);
        }
    }
}

/// Bound to `spec/features/app.feature` (`@APP-56`).
#[test]
fn releases_the_gate_only_when_a_retry_or_later_status_confirms_the_stop() {
    check_delayed_stop(2, 3);
}

pub(super) fn check_gate_deadline(late_ms: u64) {
    let job = JobId::const_new::<40>();
    for (limit, elapsed, trial, expected) in [
        (60, 59_999, false, WorkerReport::Failed { job, reason: FailureKind::CapabilityError }),
        (10, 10_000 + late_ms, true, WorkerReport::Failed { job, reason: FailureKind::TimedOut }),
        (
            90,
            60_000,
            false,
            WorkerReport::Succeeded {
                job,
                outcome: GATE_FAIL_GUARD,
                context_delta: vec![
                    "gate_failed task=T-A try=1/2 exit=timed_out timeout=PT1M cmd=`gate`"
                        .to_owned(),
                ],
                expansion: None,
            },
        ),
    ] {
        let timeout =
            CliTimeoutSecs::try_new(NonZeroU16::new(limit).expect("positive")).expect("limit");
        let (key, mut route) = gate_route(vec![gate_cmd("gate", Some(timeout))]);
        if trial {
            route.attempt = None;
        }
        let routes = BTreeMap::from([(key, route)]);
        let error = ProcessError::IoFailed("private error".to_owned());
        let spawn = SpawnOutcome::Delayed(Some(error.clone()), Confirmation::OnAttempt(2));
        let clock = ManualClock::new();
        let mut port = make_port_with_clock(vec![spawn], routes.clone(), &clock);
        port.dispatch(make_job(40, 2, 2025)).expect("dispatch");
        assert_eq!(port.next_gate_wait(), Duration::from_secs(u64::from(limit.min(60))));
        let _ = clock.advance_millis(elapsed);

        assert_eq!(port.poll_report(), Some(WorkerReport::Started { job }));
        assert_eq!(port.job_ownership(job), WorkerJobOwnership::Owned);
        port.send_cancel(job, CancelSignal::Interrupted);
        let _ = clock.advance_millis(1);
        assert_eq!(port.poll_report(), Some(expected.clone()));
        assert_eq!(port.retention_state(), WorkerRetentionState::Clean);

        let handle =
            ScriptHandle { result: None, kills: 0, confirmation: Confirmation::OnAttempt(2) };
        let unconfirmed = ProcessFailure::with_unconfirmed_stop(
            error.clone(),
            BoxedSpawnedProcess::new(Box::new(handle)),
        );
        for (failure, report) in [
            (unconfirmed, expected),
            (
                ProcessFailure::Terminal(error),
                WorkerReport::Failed { job, reason: FailureKind::CapabilityError },
            ),
        ] {
            let clock = Rc::new(ManualClock::new());
            let spawn = SpawnOutcome::FailedAfter(Rc::clone(&clock), elapsed, failure);
            let mut port = make_port_with_clock(vec![spawn], routes.clone(), clock.as_ref());
            port.dispatch(make_job(40, 2, 2025)).expect("dispatch");
            port.send_cancel(job, CancelSignal::Interrupted);
            let _ = clock.advance_millis(1);
            assert_eq!(port.poll_report(), Some(WorkerReport::Started { job }));
            assert_eq!(port.poll_report(), Some(report));
            assert_eq!(port.retention_state(), WorkerRetentionState::Clean);
        }
    }
}

#[test]
fn uses_the_gate_limit_at_the_failed_poll_even_if_confirmation_comes_later() {
    check_gate_deadline(1);
}

pub(super) fn check_interrupted_gate(nonzero: u8) {
    let job = JobId::const_new::<40>();
    let failed = ProcessExit::Exited(ExitCode::new(nonzero));
    for (trial, more, exit, expected) in [
        (true, false, ProcessExit::Signaled, None),
        (false, false, ProcessExit::Signaled, None),
        (false, true, ProcessExit::Signaled, None),
        (
            true,
            false,
            failed,
            Some((GATE_FAIL_GUARD, format!("gate_trial task=T-A cmd=`gate` exit=code_{nonzero}"))),
        ),
        (
            false,
            true,
            failed,
            Some((
                GATE_FAIL_GUARD,
                format!("gate_failed task=T-A try=1/2 cmd=`gate` exit=code_{nonzero}"),
            )),
        ),
        (
            false,
            false,
            ProcessExit::SUCCESS,
            Some((GATE_PASS_GUARD, "gate_passed task=T-A try=1/2 commands=1".to_owned())),
        ),
        (false, true, ProcessExit::SUCCESS, None),
    ] {
        let (key, mut route) = gate_route(vec![gate_cmd("gate", None)]);
        if trial {
            route.attempt = None;
        }
        if more {
            route.commands.push(gate_cmd("must-not-start", None));
        }
        let output = ProcessOutput::new(exit, "", "");
        let clock = ManualClock::new();
        let mut port = make_port_with_clock(
            vec![SpawnOutcome::Ready(Ok(output))],
            BTreeMap::from([(key, route)]),
            &clock,
        );
        port.dispatch(make_job(40, 2, 2025)).expect("dispatch");

        port.send_cancel(job, CancelSignal::Interrupted);

        assert_eq!(port.poll_report(), Some(WorkerReport::Started { job }));
        let report = expected.map_or(WorkerReport::InDoubt { job }, |(outcome, feedback)| {
            WorkerReport::Succeeded { job, outcome, context_delta: vec![feedback], expansion: None }
        });
        assert_eq!(port.poll_report(), Some(report));
        assert_eq!(port.poll_report(), None);
        assert_eq!(port.retention_state(), WorkerRetentionState::Clean);
    }
    for (elapsed, report) in [
        (59_999, WorkerReport::InDoubt { job }),
        (60_000, WorkerReport::Failed { job, reason: FailureKind::TimedOut }),
    ] {
        let (key, mut route) = gate_route(vec![gate_cmd("gate", None)]);
        route.attempt = None;
        let clock = ManualClock::new();
        let spawn = SpawnOutcome::Delayed(None, Confirmation::OnAttempt(2));
        let mut port = make_port_with_clock(vec![spawn], BTreeMap::from([(key, route)]), &clock);
        port.dispatch(make_job(40, 2, 2025)).expect("dispatch");
        port.send_cancel(job, CancelSignal::Interrupted);
        let _ = clock.advance_millis(elapsed);
        assert_eq!(port.poll_report(), Some(WorkerReport::Started { job }));
        assert_eq!(port.poll_report(), Some(report));
        assert_eq!(port.retention_state(), WorkerRetentionState::Clean);
    }
}

#[test]
fn interrupted_gate_keeps_output_without_starting_a_following_command() {
    check_interrupted_gate(1);
}

pub(super) fn check_trial_exit(nonzero: u8) {
    let job = JobId::const_new::<40>();
    for (exit, expected) in [
        (ProcessExit::SUCCESS, Some((0, GATE_PASS_GUARD))),
        (ProcessExit::Exited(ExitCode::new(nonzero)), Some((nonzero, GATE_FAIL_GUARD))),
        (ProcessExit::Signaled, None),
    ] {
        let (key, mut route) = gate_route(vec![gate_cmd("check", None)]);
        route.attempt = None;
        let output = ProcessOutput::new(exit, "", "");
        let clock = ManualClock::new();
        let mut port = make_port_with_clock(
            vec![SpawnOutcome::Ready(Ok(output))],
            BTreeMap::from([(key, route)]),
            &clock,
        );
        port.dispatch(make_job(40, 2, 2025)).expect("dispatch");
        assert_eq!(port.poll_report(), Some(WorkerReport::Started { job }));

        let report = port.poll_report();

        let expected = match expected {
            Some((code, outcome)) => WorkerReport::Succeeded {
                job,
                outcome,
                context_delta: vec![format!("gate_trial task=T-A cmd=`check` exit=code_{code}")],
                expansion: None,
            },
            None => WorkerReport::Failed { job, reason: FailureKind::ValidationRejected },
        };
        assert_eq!(report, Some(expected));
        assert_eq!(port.retention_state(), WorkerRetentionState::Clean);
    }
}

#[test]
fn reports_a_trial_result_only_for_an_exit_code() {
    check_trial_exit(1);
}
