use core::num::{NonZeroU16, NonZeroU64};
use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;

use proptest::prelude::*;
use symbiote_adapter_cli::{
    BoxedSpawnedProcess, CapabilityTaskRouter, ChildEnvPolicy, CliExecutionMode, CliProviderKind,
    CliTimeoutSecs, CommandArgs, CommandSpec, CommandStdin, ConcurrentCliWorkerPort, ExitCode,
    ProcessError, ProcessExit, ProcessFailure, ProcessOutput, ProcessSpawner, ProgramName,
    SpawnedProcess, TaskRouteKey, UnroutedJobPolicy, WorkingDir,
};
use symbiote_context::{Context, EffectiveInput};
use symbiote_event_log::EventId;
use symbiote_kernel::{CapabilityId, FailureKind, JobId, ScopeInstanceId, SessionId};
use symbiote_petri::TransitionId;
use symbiote_plan::{
    GATE_FAIL_GUARD, GATE_PASS_GUARD, MaxTaskTries, TaskAttempt, TaskId, TaskTryNumber,
};
use symbiote_runtime::{
    CancelSignal, DispatchedJob, JobDeadlineTarget, JobReportCursor, JobReportSeq, ManualClock,
    OsTempIdPort, ProducerProvenance, SessionBinding, SessionOriginDigest, SteeringGuidance,
    WorkerJobOwnership, WorkerPort, WorkerReport, WorkerRetentionState, WorkerSessionError,
};

use super::*;
use crate::cli::CliEnvPassthrough;
use crate::plan_runner::routing::PinnedWorktreeSpawner;
use crate::session::build_cli_provider_config;

struct PropGateHandle {
    result: Option<Result<ProcessOutput, ProcessError>>,
    killed: bool,
}

impl SpawnedProcess for PropGateHandle {
    fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
        match self.result.take() {
            Some(Ok(out)) => Ok(Some(out)),
            Some(Err(err)) => Err(err),
            None => Ok(None),
        }
    }

    fn kill(&mut self) -> Result<(), ProcessError> {
        self.killed = true;
        Ok(())
    }

    fn poll_stop_status(&mut self) -> symbiote_adapter_cli::ProcessStopStatus {
        if self.killed {
            super::super::tests::gate_stop::confirmed()
        } else {
            symbiote_adapter_cli::ProcessStopStatus::StillRunning
        }
    }
}

enum PropSpawnOutcome {
    Ready(Result<ProcessOutput, ProcessError>),
    Pending,
    SpawnErr(ProcessError),
    UnconfirmedWithHandle(ProcessError),
    UnconfirmedNoHandle(ProcessError),
}

struct PropGateSpawner {
    queue: VecDeque<PropSpawnOutcome>,
}

impl PropGateSpawner {
    fn new(items: Vec<PropSpawnOutcome>) -> Self {
        Self { queue: VecDeque::from(items) }
    }
}

impl ProcessSpawner for PropGateSpawner {
    type Handle = PropGateHandle;

    fn max_timeout(&self) -> Option<CliTimeoutSecs> {
        Some(CliTimeoutSecs::const_new::<60>())
    }

    fn spawn(&mut self, _spec: &CommandSpec) -> Result<Self::Handle, ProcessError> {
        match self.queue.pop_front().unwrap_or(PropSpawnOutcome::Pending) {
            PropSpawnOutcome::Ready(res) => Ok(PropGateHandle { result: Some(res), killed: false }),
            PropSpawnOutcome::Pending => Ok(PropGateHandle { result: None, killed: false }),
            PropSpawnOutcome::SpawnErr(err)
            | PropSpawnOutcome::UnconfirmedWithHandle(err)
            | PropSpawnOutcome::UnconfirmedNoHandle(err) => Err(err),
        }
    }

    fn spawn_with_budget(
        &mut self,
        spec: &CommandSpec,
        _timeout: CliTimeoutSecs,
        _budget_ms: u64,
    ) -> Result<Self::Handle, ProcessError> {
        self.spawn(spec)
    }

    fn spawn_with_stop_handle(
        &mut self,
        spec: &CommandSpec,
        _timeout: Option<CliTimeoutSecs>,
        _budget_ms: Option<u64>,
    ) -> Result<Self::Handle, ProcessFailure> {
        self.spawn(spec).map_err(ProcessFailure::Terminal)
    }

    fn spawn_with_env_policy(
        &mut self,
        _spec: &CommandSpec,
        _env_policy: &ChildEnvPolicy,
        _timeout: Option<CliTimeoutSecs>,
        _budget_ms: Option<u64>,
    ) -> Result<Self::Handle, ProcessFailure> {
        match self.queue.pop_front().unwrap_or(PropSpawnOutcome::Pending) {
            PropSpawnOutcome::Ready(res) => Ok(PropGateHandle { result: Some(res), killed: false }),
            PropSpawnOutcome::Pending => Ok(PropGateHandle { result: None, killed: false }),
            PropSpawnOutcome::SpawnErr(err) => Err(ProcessFailure::Terminal(err)),
            PropSpawnOutcome::UnconfirmedWithHandle(err) => Err(ProcessFailure::Unconfirmed {
                error: err,
                stop_handle: Some(BoxedSpawnedProcess::new(Box::new(PropGateHandle {
                    result: None,
                    killed: false,
                }))),
            }),
            PropSpawnOutcome::UnconfirmedNoHandle(err) => {
                Err(ProcessFailure::Unconfirmed { error: err, stop_handle: None })
            }
        }
    }
}

fn make_prop_port(
    outcomes: Vec<PropSpawnOutcome>,
    routes: GateRouteTable,
) -> PlanGateWorkerPort<PropGateSpawner, Arc<ManualClock>, OsTempIdPort> {
    let clock = Arc::new(ManualClock::new());
    let shared = SharedSpawner::new(PropGateSpawner::new(outcomes));
    let cli_spawner = PinnedWorktreeSpawner::new(shared.clone(), Arc::clone(&clock));
    let gate_spawner = PinnedWorktreeSpawner::new(shared, Arc::clone(&clock));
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
        Arc::clone(&clock),
        OsTempIdPort::new(),
        Vec::new(),
    )
    .with_task_router(task_router)
    .into_ordered();
    PlanGateWorkerPort::new(ordered, gate_spawner, clock, routes)
}

fn make_prop_gate_route(commands: Vec<GateCommandSpec>) -> Option<(TaskRouteKey, GateTaskRoute)> {
    let key = TaskRouteKey::new(
        ScopeInstanceId::const_new::<1>(),
        TransitionId::const_new::<2>(),
        CapabilityId::const_new::<2025>(),
    );
    let canon_tmp = std::fs::canonicalize(std::env::temp_dir()).ok()?;
    let wd = WorkingDir::try_new(canon_tmp.to_str()?.to_owned()).ok()?;
    let tid = TaskId::try_new("T-PROP".to_owned()).ok()?;
    let attempt =
        TaskAttempt::try_new(TaskTryNumber::const_new::<1>(), MaxTaskTries::const_new::<2>())
            .ok()?;
    Some((key, GateTaskRoute { task_id: tid, attempt: Some(attempt), working_dir: wd, commands }))
}

fn make_prop_gate_cmd(prog: &str, timeout_secs: Option<CliTimeoutSecs>) -> Option<GateCommandSpec> {
    Some(GateCommandSpec {
        fails_before_work: false,
        program: ProgramName::try_new(prog.to_owned()).ok()?,
        args: CommandArgs::default(),
        timeout_secs,
    })
}

fn make_prop_job(job_id: u64, transition: u16, capability: u16) -> Option<DispatchedJob<String>> {
    let cap = CapabilityId::try_new(NonZeroU16::new(capability)?).ok()?;
    let jid = JobId::try_new(NonZeroU64::new(job_id)?).ok()?;
    let tr = TransitionId::try_new(NonZeroU16::new(transition)?).ok()?;
    Some(DispatchedJob {
        job_id: jid,
        scope: ScopeInstanceId::const_new::<1>(),
        transition: tr,
        input: EffectiveInput::new(cap, Context::empty()),
        deadline_epoch_ms: None,
    })
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(8))]

    #[test]
    fn only_a_confirmed_task_timeout_routes_to_the_gate_until_acknowledged(job in 1u64..=998) {
        super::tests::check_work_limits(job);
    }

    #[test]
    fn keeps_the_gate_until_a_retry_or_later_status_confirms_the_stop(
        attempt in 2u8..=16, look in 2u8..=32,
    ) {
        super::tests::check_delayed_stop(attempt, look);
    }

    #[test]
    fn holds_unconfirmed_gates_and_only_wakes_to_poll_a_handle(polls in 16u8..=64) {
        super::tests::check_unconfirmed_gate(polls);
    }

    #[test]
    fn uses_the_gate_limit_at_the_failed_poll(late_ms in 0u64..=60_000) {
        super::tests::check_gate_deadline(late_ms);
    }

    #[test]
    fn reports_a_trial_result_only_for_an_exit_code(nonzero in 1u8..=255) {
        super::tests::check_trial_exit(nonzero);
    }

    #[test]
    fn interrupted_gate_keeps_output_without_starting_a_following_command(nonzero in 1u8..=255) {
        super::tests::check_interrupted_gate(nonzero);
    }

    #[test]
    fn shared_spawner_and_gate_worker_preserve_all_execution_cancel_and_session_contracts(
        fail_code in 1u8..=255u8,
        job_base in 1u64..=100u64,
    ) {
        // 1. SharedSpawner direct trait methods
        if let Ok(prog) = ProgramName::try_new("true".to_owned()) {
            let mut shared = SharedSpawner::new(PropGateSpawner::new(vec![
                PropSpawnOutcome::Pending,
                PropSpawnOutcome::Pending,
                PropSpawnOutcome::Pending,
                PropSpawnOutcome::Pending,
                PropSpawnOutcome::Pending,
            ]));
            let shared_clone = shared.clone();
            prop_assert_eq!(shared_clone.max_timeout(), Some(CliTimeoutSecs::const_new::<60>()));
            let spec = CommandSpec {
                program: prog,
                args: CommandArgs::default(),
                stdin: CommandStdin::empty(),
                working_dir: None,
            };
            prop_assert!(shared.spawn(&spec).is_ok());
            prop_assert!(shared.spawn_with_timeout(&spec, CliTimeoutSecs::const_new::<5>()).is_ok());
            prop_assert!(shared.spawn_with_budget(&spec, CliTimeoutSecs::const_new::<5>(), 500).is_ok());
            prop_assert!(shared.spawn_with_stop_handle(&spec, None, None).is_ok());
            prop_assert!(shared.spawn_with_env_policy(&spec, &ChildEnvPolicy::minimal(), None, None).is_ok());
        }

        // 2. Empty commands + DirtyUnbound session guards + clean session binding
        if let (Some((key, route_empty)), Some(j1)) = (
            make_prop_gate_route(Vec::new()),
            make_prop_job(job_base, 2, 2025),
        ) {
            let mut routes = BTreeMap::new();
            drop(routes.insert(key, route_empty));
            let mut port = make_prop_port(Vec::new(), routes);
            prop_assert!(port.current_epoch_millis().is_some());
            prop_assert_eq!(port.retention_state(), WorkerRetentionState::Clean);
            prop_assert!(port.session_binding().is_none());
            prop_assert!(port.session_initial_context().is_none());
            prop_assert_eq!(port.producer_provenance(&j1), ProducerProvenance::Synthetic);
            prop_assert_eq!(port.steered_producer_provenance(&j1, &[]), ProducerProvenance::Synthetic);
            prop_assert!(port.dispatch(j1).is_ok());
            prop_assert_eq!(port.job_ownership(JobId::try_from_u64(job_base).unwrap_or(JobId::const_new::<1>())), WorkerJobOwnership::Owned);
            prop_assert_eq!(port.retention_state(), WorkerRetentionState::RetainingWork);

            let binding = SessionBinding::new(
                SessionId::const_new::<1>(),
                SessionOriginDigest::from_bytes(b"prop-gate"),
            );
            let empty_ctx = Context::empty();
            prop_assert_eq!(port.verify_session_binding(binding), Err(WorkerSessionError::DirtyUnbound));
            prop_assert_eq!(port.bind_session(binding), Err(WorkerSessionError::DirtyUnbound));
            prop_assert_eq!(
                port.verify_session_binding_with_context(binding, &empty_ctx),
                Err(WorkerSessionError::DirtyUnbound)
            );
            prop_assert_eq!(
                port.bind_session_with_context(binding, &empty_ctx),
                Err(WorkerSessionError::DirtyUnbound)
            );

            let s1 = port.poll_sequenced_report();
            let s2 = port.poll_sequenced_report();
            let s1_ok = matches!(s1.map(|r| r.report), Some(WorkerReport::Started { .. }));
            let s2_ok = matches!(
                s2.map(|r| r.report),
                Some(WorkerReport::Failed { reason: FailureKind::ValidationRejected, .. })
            );
            prop_assert!(s1_ok);
            prop_assert!(s2_ok);
            prop_assert!(port.poll_report().is_none());

            // Clean unbound port binds & verifies cleanly
            let mut clean = make_prop_port(Vec::new(), BTreeMap::new());
            prop_assert!(clean.verify_session_binding(binding).is_ok());
            prop_assert!(clean.verify_session_binding_with_context(binding, &empty_ctx).is_ok());
            prop_assert!(clean.bind_session(binding).is_ok());
            prop_assert!(clean.bind_session(binding).is_ok());
            let mut clean2 = make_prop_port(Vec::new(), BTreeMap::new());
            prop_assert!(clean2.bind_session_with_context(binding, &empty_ctx).is_ok());
            prop_assert!(clean2.bind_session_with_context(binding, &empty_ctx).is_ok());
            prop_assert!(clean2.verify_session_binding_with_context(binding, &empty_ctx).is_ok());
            prop_assert!(clean2.verify_session_binding(binding).is_ok());
            prop_assert_eq!(clean2.session_binding(), Some(binding));
            prop_assert_eq!(clean2.session_initial_context(), Some(&empty_ctx));
        }

        // 3. Multi-command gate lifecycle: pass, non-zero fail, spawn timeout, unconfirmed w/ & w/o handle,
        //    2nd-cmd spawn timeout & error, try_wait pending/timeout/error, cancel (Requested & FenceRetired),
        //    cursor restoration, steering delivery, and CLI fallthrough!
        if let (Some(c1), Some(c2)) = (
            make_prop_gate_cmd("cmd1", Some(CliTimeoutSecs::const_new::<10>())),
            make_prop_gate_cmd("cmd2", None),
        ) && let Some((key, route_two)) = make_prop_gate_route(vec![c1, c2]) {
            let mut routes = BTreeMap::new();
            drop(routes.insert(key, route_two));
            let ok_out = ProcessOutput::new(ProcessExit::SUCCESS, String::new(), String::new());
            let fail_out = ProcessOutput::new(
                ProcessExit::Exited(ExitCode::new(fail_code)),
                "out".to_owned(),
                "err".to_owned(),
            );
            let mut port = make_prop_port(
                vec![
                    // Job A: cmd1 ok + cmd2 ok -> GATE_PASS_GUARD
                    PropSpawnOutcome::Ready(Ok(ok_out.clone())),
                    PropSpawnOutcome::Ready(Ok(ok_out.clone())),
                    // Job B: cmd1 fails non-zero -> GATE_FAIL_GUARD
                    PropSpawnOutcome::Ready(Ok(fail_out)),
                    // Job C: cmd1 spawn timeout -> GATE_FAIL_GUARD
                    PropSpawnOutcome::SpawnErr(ProcessError::TimedOut {
                        timeout: CliTimeoutSecs::const_new::<10>(),
                    }),
                    // Job D: cmd1 unconfirmed with handle -> CapabilityError
                    PropSpawnOutcome::UnconfirmedWithHandle(ProcessError::NoScriptedResponse),
                    // Job E: without a handle, the stop can never be confirmed.
                    PropSpawnOutcome::UnconfirmedNoHandle(ProcessError::NoScriptedResponse),
                    // Job F: cmd1 ok, cmd2 spawn timeout -> GATE_FAIL_GUARD
                    PropSpawnOutcome::Ready(Ok(ok_out.clone())),
                    PropSpawnOutcome::SpawnErr(ProcessError::TimedOut {
                        timeout: CliTimeoutSecs::const_new::<15>(),
                    }),
                    // Job G: cmd1 ok, cmd2 spawn error -> CapabilityError
                    PropSpawnOutcome::Ready(Ok(ok_out)),
                    PropSpawnOutcome::SpawnErr(ProcessError::NoScriptedResponse),
                    // Job H: cmd1 try_wait timeout -> GATE_FAIL_GUARD
                    PropSpawnOutcome::Ready(Err(ProcessError::TimedOut {
                        timeout: CliTimeoutSecs::const_new::<10>(),
                    })),
                    // Job I: cmd1 try_wait error -> CapabilityError
                    PropSpawnOutcome::Ready(Err(ProcessError::NoScriptedResponse)),
                    // Job J: pending -> cancel with Requested
                    PropSpawnOutcome::Pending,
                    // Job K: pending -> cancel with FenceRetired
                    PropSpawnOutcome::Pending,
                ],
                routes,
            );

            let _ = port.cli_inner();
            let dl_gate = port.next_job_deadline(JobDeadlineTarget {
                scope: ScopeInstanceId::const_new::<1>(),
                transition: TransitionId::const_new::<2>(),
                capability: CapabilityId::const_new::<2025>(),
            });
            prop_assert!(dl_gate.is_some());

            // Job A: pass
            if let Some(ja) = make_prop_job(10, 2, 2025) {
                prop_assert!(port.dispatch_with_guidance(ja, &[]).is_ok());
                // poll_durable_report re-poll & unacknowledged accessors
                let r1 = port.poll_durable_report();
                let r1_again = port.poll_durable_report();
                prop_assert_eq!(r1, r1_again);
                prop_assert!(port.unacknowledged_report().is_some());
                prop_assert!(port.unacknowledged_report_seq().is_some());
                port.acknowledge_report(JobId::const_new::<999>());
                prop_assert!(port.unacknowledged_report().is_some());
                port.acknowledge_report(JobId::const_new::<10>());
                // First advance finishes cmd1 and spawns cmd2 (pending on same poll, next poll gets pass!)
                drop(port.poll_durable_report());
                let pass_rep = port.poll_durable_report();
                let is_pass = matches!(
                    pass_rep,
                    Some(WorkerReport::Succeeded { outcome, .. }) if outcome == GATE_PASS_GUARD
                );
                prop_assert!(is_pass);
                port.acknowledge_report(JobId::const_new::<10>());
            }

            // Jobs B..I via poll_report
            for (jid_raw, expect_fail_guard) in [
                (11u64, true),
                (12u64, true),
                (13u64, false),
                (14u64, false),
                (15u64, true),
                (16u64, false),
                (17u64, true),
                (18u64, false),
            ] {
                if let Some(jb) = make_prop_job(jid_raw, 2, 2025) {
                    prop_assert!(port.dispatch(jb).is_ok());
                    let st = port.poll_report();
                    let is_started = matches!(st, Some(WorkerReport::Started { .. }));
                    prop_assert!(is_started);
                    let fin = port.poll_report();
                    if jid_raw == 14 {
                        prop_assert_eq!(fin, None);
                        prop_assert_eq!(port.job_ownership(JobId::const_new::<14>()), WorkerJobOwnership::Owned);
                    } else if expect_fail_guard {
                        let ok = matches!(
                            fin,
                            Some(WorkerReport::Succeeded { outcome, .. }) if outcome == GATE_FAIL_GUARD
                        );
                        prop_assert!(ok);
                    } else {
                        let ok = matches!(
                            fin,
                            Some(WorkerReport::Failed { reason: FailureKind::CapabilityError, .. })
                        );
                        prop_assert!(ok);
                    }
                }
            }

            // Job J: pending -> stays active during poll_report (Ok(None)), then cancelled with Requested
            if let (Some(jj), Ok(ev_c)) = (make_prop_job(19, 2, 2025), EventId::try_new(1, 9)) {
                prop_assert!(port.dispatch(jj).is_ok());
                let st = port.poll_report();
                let is_st = matches!(st, Some(WorkerReport::Started { .. }));
                prop_assert!(is_st);
                prop_assert!(port.poll_report().is_none()); // hits Ok(None) re-insert in advance_gate_jobs!
                prop_assert_eq!(port.retention_state(), WorkerRetentionState::RetainingWork);
                prop_assert_eq!(port.job_ownership(JobId::const_new::<19>()), WorkerJobOwnership::Owned);
                port.send_cancel(JobId::const_new::<19>(), CancelSignal::Requested(ev_c));
                let ack = port.poll_report();
                let canc = port.poll_report();
                let ack_ok = matches!(ack, Some(WorkerReport::CancelAcknowledged { .. }));
                let canc_ok = matches!(canc, Some(WorkerReport::Failed { reason: FailureKind::Cancelled, .. }));
                prop_assert!(ack_ok);
                prop_assert!(canc_ok);
            }

            // Job K: pending -> cancel with FenceRetired
            if let Some(jk) = make_prop_job(20, 2, 2025) {
                prop_assert!(port.dispatch(jk).is_ok());
                drop(port.poll_report());
                port.send_cancel(JobId::const_new::<20>(), CancelSignal::FenceRetired);
                prop_assert!(port.poll_report().is_none());
            }

            // Cursor restore (insert, modify, Exhausted) & steering delivery & CLI fallthrough
            port.restore_job_report_cursor(
                JobId::const_new::<25>(),
                JobReportCursor::Next(JobReportSeq::const_new::<2>()),
            );
            port.restore_job_report_cursor(
                JobId::const_new::<25>(),
                JobReportCursor::Next(JobReportSeq::const_new::<4>()),
            );
            port.restore_job_report_cursor(JobId::const_new::<25>(), JobReportCursor::Exhausted);
            if let Ok(g) = SteeringGuidance::try_new("focus".to_owned()) {
                port.deliver_steering_guidance(JobId::const_new::<25>(), &[g]);
            }
            port.send_cancel(JobId::const_new::<99>(), CancelSignal::FenceRetired);

            if let Some(cli_j1) = make_prop_job(30, 99, 1) {
                prop_assert_eq!(port.producer_provenance(&cli_j1), ProducerProvenance::Synthetic);
                prop_assert_eq!(port.steered_producer_provenance(&cli_j1, &[]), ProducerProvenance::Synthetic);
                let dl_cli = port.next_job_deadline(JobDeadlineTarget {
                    scope: ScopeInstanceId::const_new::<1>(),
                    transition: TransitionId::const_new::<99>(),
                    capability: CapabilityId::const_new::<1>(),
                });
                prop_assert!(dl_cli.is_some());
                prop_assert!(port.dispatch(cli_j1).is_ok());
                let c1 = port.poll_durable_report();
                let c1_again = port.poll_durable_report();
                prop_assert_eq!(c1, c1_again);
                prop_assert!(port.unacknowledged_report().is_some());
                prop_assert!(port.unacknowledged_report_seq().is_some());
                port.acknowledge_report(JobId::const_new::<999>());
                prop_assert!(port.unacknowledged_report().is_some());
                port.acknowledge_report(JobId::const_new::<30>());
            }
            if let Some(cli_j2) = make_prop_job(31, 99, 1) {
                prop_assert!(port.dispatch_with_guidance(cli_j2, &[]).is_ok());
                let seq_cli = port.poll_sequenced_report();
                let cli_ok = matches!(
                    seq_cli.map(|r| r.report),
                    Some(WorkerReport::Failed { reason: FailureKind::ValidationRejected, .. })
                );
                prop_assert!(cli_ok);
                port.acknowledge_report(JobId::const_new::<30>());
                prop_assert!(port.unacknowledged_report().is_none());
                prop_assert!(port.unacknowledged_report_seq().is_none());
                prop_assert_eq!(port.job_ownership(JobId::const_new::<999>()), WorkerJobOwnership::Unknown);
            }
        }
    }
}
