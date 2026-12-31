//! Behavioral scenario tests bound 1:1 to `spec/features/runtime.feature`.

#![forbid(unsafe_code)]
#![expect(
    clippy::disallowed_methods,
    reason = "tests exercise real OS clocks, threads, or subprocess fixtures"
)]

use std::collections::VecDeque;

use symbiote_atlas::{
    InMemoryPatternCatalog, Pattern, PatternCatalog, PatternId, PatternVersion, composite_step,
    fan_out_join, sequence, with_terminal_branch,
};
use symbiote_context::{Context, ContextId, ContextStore, MAX_CONTEXT_ITEMS};
use symbiote_event_log::EventId;
use symbiote_kernel::{
    CapabilityId, CompositeEntryRejectionReason, ExecutionState, Fact, FailureKind,
    INITIAL_REVISION_ID, JobId, JobPhase, JobRecord, ROOT_SCOPE_ID, RetrySafetyEvidence,
    RetryWitnessId, RevisionId, ScopeDrainState, ScopeInstanceId, ScopeOutputState, SessionId,
    SpliceRejectionReason,
};
use symbiote_petri::{
    GuardTag, InputPort, PetriNet, PlaceId, Transition, TransitionId, WorkflowNet,
};
use symbiote_runtime::{
    ArtifactDigest, ArtifactLookup, ArtifactStatus, ArtifactStore, Coordinator, DeterministicEnv,
    DispatchedJob, EventLogSnapshot, EventLogStore, ExpansionProposal, InMemoryArtifactStore,
    InMemoryEventLogStore, RuntimeError, SessionBinding, StoreError, TickKind, TickOutcome,
    WorkerError, WorkerJobOwnership, WorkerPort, WorkerReport, WorkerSessionSlot,
};
use symbiote_scheduler::{
    AdmissionCount, BlockedCounts, Capacity, CausalFifoRanker, CreatedJobCount, SchedulerPolicy,
};

macro_rules! impl_stateless_worker_tail {
    ($item:ty) => {
        fn poll_durable_report(&mut self) -> Option<WorkerReport<$item>> {
            self.poll_report()
        }
        fn poll_sequenced_report(
            &mut self,
        ) -> Option<symbiote_runtime::SequencedWorkerReport<$item>> {
            None
        }
        fn acknowledge_report(&mut self, _job: JobId) {}
        fn unacknowledged_report(&self) -> Option<WorkerReport<$item>> {
            None
        }
        fn unacknowledged_report_seq(&self) -> Option<symbiote_runtime::JobReportSeq> {
            None
        }
        fn job_ownership(&self, _job: JobId) -> WorkerJobOwnership {
            WorkerJobOwnership::Unknown
        }
        fn next_job_deadline(
            &self,
            _target: symbiote_runtime::JobDeadlineTarget,
        ) -> Option<symbiote_runtime::EpochMillis> {
            None
        }
        fn current_epoch_millis(&self) -> Option<symbiote_runtime::EpochMillis> {
            None
        }
        fn session_binding(&self) -> Option<SessionBinding> {
            None
        }
        fn retention_state(&self) -> symbiote_runtime::WorkerRetentionState {
            symbiote_runtime::retention_state_from_unacknowledged(
                self.unacknowledged_report().is_some(),
            )
        }
        fn verify_session_binding(
            &self,
            expected: SessionBinding,
        ) -> Result<(), symbiote_runtime::WorkerSessionError> {
            symbiote_runtime::verify_worker_session_binding(
                self.session_binding(),
                self.retention_state(),
                expected,
            )
        }
        fn bind_session(
            &mut self,
            _binding: SessionBinding,
        ) -> Result<(), symbiote_runtime::WorkerSessionError> {
            Ok(())
        }
        fn session_initial_context(&self) -> Option<&Context<$item>> {
            None
        }
        fn verify_session_binding_with_context(
            &self,
            expected: SessionBinding,
            initial_context: &Context<$item>,
        ) -> Result<(), symbiote_runtime::WorkerSessionError> {
            symbiote_runtime::verify_worker_session_context_match(
                self.verify_session_binding(expected),
                self.session_binding(),
                self.session_initial_context().is_none_or(|ctx| ctx == initial_context),
                expected,
            )
        }
        fn bind_session_with_context(
            &mut self,
            binding: SessionBinding,
            initial_context: &Context<$item>,
        ) -> Result<(), symbiote_runtime::WorkerSessionError> {
            self.verify_session_binding_with_context(binding, initial_context)?;
            self.bind_session(binding)
        }
        fn restore_job_report_cursor(
            &mut self,
            _job: JobId,
            _cursor: symbiote_runtime::JobReportCursor,
        ) {
        }
        fn deliver_steering_guidance(
            &mut self,
            _job: JobId,
            _guidance: &[symbiote_runtime::SteeringGuidance],
        ) {
        }
    };
}

macro_rules! impl_retaining_worker_tail {
    ($item:ty) => {
        fn poll_sequenced_report(
            &mut self,
        ) -> Option<symbiote_runtime::SequencedWorkerReport<$item>> {
            None
        }
        fn unacknowledged_report_seq(&self) -> Option<symbiote_runtime::JobReportSeq> {
            None
        }
        fn next_job_deadline(
            &self,
            _target: symbiote_runtime::JobDeadlineTarget,
        ) -> Option<symbiote_runtime::EpochMillis> {
            None
        }
        fn current_epoch_millis(&self) -> Option<symbiote_runtime::EpochMillis> {
            None
        }
        fn retention_state(&self) -> symbiote_runtime::WorkerRetentionState {
            symbiote_runtime::retention_state_from_unacknowledged(
                self.unacknowledged_report().is_some(),
            )
        }
        fn verify_session_binding(
            &self,
            expected: SessionBinding,
        ) -> Result<(), symbiote_runtime::WorkerSessionError> {
            symbiote_runtime::verify_worker_session_binding(
                self.session_binding(),
                self.retention_state(),
                expected,
            )
        }
        fn session_initial_context(&self) -> Option<&Context<$item>> {
            None
        }
        fn verify_session_binding_with_context(
            &self,
            expected: SessionBinding,
            initial_context: &Context<$item>,
        ) -> Result<(), symbiote_runtime::WorkerSessionError> {
            symbiote_runtime::verify_worker_session_context_match(
                self.verify_session_binding(expected),
                self.session_binding(),
                self.session_initial_context().is_none_or(|ctx| ctx == initial_context),
                expected,
            )
        }
        fn bind_session_with_context(
            &mut self,
            binding: SessionBinding,
            initial_context: &Context<$item>,
        ) -> Result<(), symbiote_runtime::WorkerSessionError> {
            self.verify_session_binding_with_context(binding, initial_context)?;
            self.bind_session(binding)
        }
        fn restore_job_report_cursor(
            &mut self,
            _job: JobId,
            _cursor: symbiote_runtime::JobReportCursor,
        ) {
        }
        fn deliver_steering_guidance(
            &mut self,
            _job: JobId,
            _guidance: &[symbiote_runtime::SteeringGuidance],
        ) {
        }
    };
}

#[derive(Debug, Default)]
struct ScriptedWorker {
    dispatched: Vec<DispatchedJob<String>>,
    cancelled: Vec<JobId>,
    reports: VecDeque<WorkerReport<String>>,
    reject_dispatch: Option<String>,
}

impl WorkerPort<String> for ScriptedWorker {
    fn dispatch(&mut self, job: DispatchedJob<String>) -> Result<(), WorkerError> {
        if let Some(reason) = &self.reject_dispatch {
            return Err(WorkerError::DispatchRejected(reason.clone()));
        }
        self.dispatched.push(job);
        Ok(())
    }

    fn send_cancel(&mut self, job: JobId, _signal: symbiote_runtime::CancelSignal) {
        self.cancelled.push(job);
    }

    fn producer_provenance(
        &self,
        _job: &DispatchedJob<String>,
    ) -> symbiote_runtime::ProducerProvenance {
        symbiote_runtime::ProducerProvenance::Synthetic
    }

    fn poll_report(&mut self) -> Option<WorkerReport<String>> {
        self.reports.pop_front()
    }

    impl_stateless_worker_tail!(String);
}

type ScenarioCoordinator = Coordinator<
    String,
    InMemoryEventLogStore,
    InMemoryPatternCatalog<CapabilityId, GuardTag>,
    ScriptedWorker,
    DeterministicEnv,
    CausalFifoRanker,
>;

fn new_coordinator(
    catalog: InMemoryPatternCatalog<CapabilityId, GuardTag>,
    capacity: usize,
) -> ScenarioCoordinator {
    let cap_res = Capacity::try_from_usize(capacity);
    assert!(cap_res.is_some(), "invalid test Capacity({capacity})");
    let cap = cap_res.unwrap_or(Capacity::const_new::<4>());
    Coordinator::new(
        InMemoryEventLogStore::new(),
        catalog,
        ScriptedWorker::default(),
        DeterministicEnv::new(),
        SchedulerPolicy::new(cap, CausalFifoRanker),
        ContextStore::new(),
    )
}

fn tick_progressed(coord: &mut ScenarioCoordinator, count: usize) {
    for _ in 0..count {
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
    }
}

/// Bound to `spec/features/runtime.feature` (`@RT-01`).
#[test]
fn rt_01_end_to_end_atomic_sequence_completes_with_accumulated_context() {
    let wf = sequence(vec![CapabilityId::const_new::<1>(), CapabilityId::const_new::<2>()]).ok();
    let init = Context::try_new(vec!["goal".to_owned()]).ok();
    let checked = wf.zip(init).map(|(wf, init_ctx)| {
        let mut coord = new_coordinator(InMemoryPatternCatalog::new(), 2);
        let tag = GuardTag::const_new::<1>();
        assert!(coord.start_session(SessionId::const_new::<1>(), wf, init_ctx, tag).is_ok());

        // Step 1: CreateJob(1), SubmitJob(1).
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.worker().dispatched.len(), 1);
        assert_eq!(coord.worker().dispatched[0].input.context().items(), &["goal".to_owned()]);

        coord
            .worker_mut()
            .reports
            .push_back(WorkerReport::Started { job: JobId::const_new::<1>() });
        coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
            job: JobId::const_new::<1>(),
            outcome: tag,
            context_delta: vec!["plan".to_owned()],
            expansion: None,
        });
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

        // Step 2: CreateJob(2), SubmitJob(2).
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(
            coord.worker().dispatched[1].input.context().items(),
            &["goal".to_owned(), "plan".to_owned()]
        );

        coord
            .worker_mut()
            .reports
            .push_back(WorkerReport::Started { job: JobId::const_new::<2>() });
        coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
            job: JobId::const_new::<2>(),
            outcome: tag,
            context_delta: vec!["done".to_owned()],
            expansion: None,
        });
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

        let final_tick = coord.tick();
        assert!(matches!(final_tick, Ok(TickOutcome::Completed(ref toks)) if toks.len() == 1));
        if let Ok(TickOutcome::Completed(toks)) = final_tick {
            assert_eq!(
                coord.contexts().get(*toks[0].data()).map(Context::items),
                Some(&["goal".to_owned(), "plan".to_owned(), "done".to_owned()][..])
            );
        }
        assert_eq!(coord.store().accepted().len(), 9);
    });
    assert_eq!(checked, Some(()));
}

/// Bound to `spec/features/runtime.feature` (`@RT-02`).
#[test]
fn rt_02_hierarchical_composite_joins_dependency_context_and_exits_to_parent() {
    let p_entry = PlaceId::const_new::<1>();
    let p_dep = PlaceId::const_new::<2>();
    let p_ctrl = PlaceId::const_new::<3>();
    let p_exit = PlaceId::const_new::<4>();

    let child_wf = sequence(vec![CapabilityId::const_new::<20>()]).ok();
    let parent_wf = child_wf.and_then(|child| {
        let t_fork = Transition::try_atomic(
            TransitionId::const_new::<1>(),
            vec![InputPort::dependency(p_entry, None)],
            vec![p_dep, p_ctrl],
            CapabilityId::const_new::<10>(),
        )
        .ok()?;
        let t_comp = Transition::try_composite(
            TransitionId::const_new::<2>(),
            vec![InputPort::dependency(p_dep, None), InputPort::control(p_ctrl, None)],
            vec![p_exit],
            child,
        )
        .ok()?;
        let net =
            PetriNet::try_new(vec![p_entry, p_dep, p_ctrl, p_exit], vec![t_fork, t_comp]).ok()?;
        WorkflowNet::try_new(net, p_entry, p_exit, Vec::new()).ok()
    });

    let init = Context::try_new(vec!["root".to_owned()]).ok();
    let checked = parent_wf.zip(init).map(|(wf, init_ctx)| {
        let mut coord = new_coordinator(InMemoryPatternCatalog::new(), 2);
        let tag = GuardTag::const_new::<1>();
        assert!(coord.start_session(SessionId::const_new::<2>(), wf, init_ctx, tag).is_ok());

        // Fork atomic job runs and completes with "dep-data".
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        coord
            .worker_mut()
            .reports
            .push_back(WorkerReport::Started { job: JobId::const_new::<1>() });
        coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
            job: JobId::const_new::<1>(),
            outcome: tag,
            context_delta: vec!["dep-data".to_owned()],
            expansion: None,
        });
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

        // EnterComposite -> CreateJob(child) -> SubmitJob(child).
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.worker().dispatched[1].scope, ScopeInstanceId::const_new::<2>());
        assert_eq!(
            coord.worker().dispatched[1].input.context().items(),
            &["root".to_owned(), "dep-data".to_owned()]
        );

        coord
            .worker_mut()
            .reports
            .push_back(WorkerReport::Started { job: JobId::const_new::<2>() });
        coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
            job: JobId::const_new::<2>(),
            outcome: tag,
            context_delta: vec!["child-out".to_owned()],
            expansion: None,
        });
        // Started, Succeeded, ExitComposite -> Completed.
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        let done = coord.tick();
        assert!(matches!(done, Ok(TickOutcome::Completed(ref toks)) if toks.len() == 1));
        if let Ok(TickOutcome::Completed(toks)) = done {
            assert_eq!(
                coord.contexts().get(*toks[0].data()).map(Context::items),
                Some(&["root".to_owned(), "dep-data".to_owned(), "child-out".to_owned()][..])
            );
        }
    });
    assert_eq!(checked, Some(()));
}

/// Bound to `spec/features/runtime.feature` (`@RT-03`).
#[test]
fn rt_03_dynamic_splice_via_pattern_ref_inline_and_missing_pattern_failure() {
    let mut catalog = InMemoryPatternCatalog::new();
    let pid = PatternId::try_new("atlas/splice_step".to_owned()).ok();
    let absent_pid = PatternId::try_new("atlas/missing".to_owned()).ok();
    let root_wf = sequence(vec![CapabilityId::const_new::<1>()]).ok();
    let pat_v1 = sequence(vec![CapabilityId::const_new::<2>()]).ok();
    let pat_v2 = sequence(vec![CapabilityId::const_new::<3>()]).ok();
    let inline_wf = sequence(vec![CapabilityId::const_new::<4>()]).ok();

    let checked = pid.zip(absent_pid).zip(root_wf).zip(pat_v1.zip(pat_v2).zip(inline_wf)).map(
        |(((pid, absent_pid), root_wf), ((v1, v2), inline_wf))| {
            assert_eq!(
                catalog.register(Pattern::new(pid.clone(), PatternVersion::const_new::<1>(), v1)),
                Ok(())
            );
            assert_eq!(
                catalog.register(Pattern::new(pid.clone(), PatternVersion::const_new::<2>(), v2)),
                Ok(())
            );

            // 1. PatternRef (latest = v2 -> cap 3) followed by Inline (cap 4).
            let mut coord = new_coordinator(catalog.clone(), 2);
            let tag = GuardTag::const_new::<1>();
            assert!(
                coord
                    .start_session(SessionId::const_new::<3>(), root_wf.clone(), Context::empty(), tag)
                    .is_ok()
            );
            tick_progressed(&mut coord, 2);
            coord
                .worker_mut()
                .reports
                .push_back(WorkerReport::Started { job: JobId::const_new::<1>() });
            coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                job: JobId::const_new::<1>(),
                outcome: tag,
                context_delta: vec!["j1".to_owned()],
                expansion: Some(ExpansionProposal::PatternRef { id: pid, version: None }),
            });
            tick_progressed(&mut coord, 5);
            assert_eq!(coord.view().scope_revision(ROOT_SCOPE_ID), Some(RevisionId::const_new::<2>()));
            assert_eq!(*coord.worker().dispatched[1].input.capability(), CapabilityId::const_new::<3>());

            // Job 2 proposes Inline expansion (cap 4).
            coord
                .worker_mut()
                .reports
                .push_back(WorkerReport::Started { job: JobId::const_new::<2>() });
            coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                job: JobId::const_new::<2>(),
                outcome: tag,
                context_delta: vec!["j2".to_owned()],
                expansion: Some(ExpansionProposal::Inline(inline_wf)),
            });
            tick_progressed(&mut coord, 5);
            assert_eq!(coord.view().scope_revision(ROOT_SCOPE_ID), Some(RevisionId::const_new::<3>()));
            assert_eq!(*coord.worker().dispatched[2].input.capability(), CapabilityId::const_new::<4>());

            coord
                .worker_mut()
                .reports
                .push_back(WorkerReport::Started { job: JobId::const_new::<3>() });
            coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                job: JobId::const_new::<3>(),
                outcome: tag,
                context_delta: vec!["j3".to_owned()],
                expansion: None,
            });
            tick_progressed(&mut coord, 2);
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Completed));

            // 2. Missing PatternRef fails job with ValidationRejected cleanly.
            let mut missing_coord = new_coordinator(catalog, 2);
            assert!(
                missing_coord
                    .start_session(SessionId::const_new::<4>(), root_wf, Context::empty(), tag)
                    .is_ok()
            );
            tick_progressed(&mut missing_coord, 2);
            missing_coord
                .worker_mut()
                .reports
                .push_back(WorkerReport::Started { job: JobId::const_new::<1>() });
            missing_coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                job: JobId::const_new::<1>(),
                outcome: tag,
                context_delta: Vec::new(),
                expansion: Some(ExpansionProposal::PatternRef { id: absent_pid, version: None }),
            });
            assert_eq!(missing_coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            let res = missing_coord.tick();
            assert!(matches!(
                res,
                Ok(TickOutcome::Progressed(ref ev))
                    if matches!(ev.payload(), Fact::JobFailed { reason: FailureKind::ValidationRejected, .. })
            ));
            assert_eq!(
                missing_coord.view().job(JobId::const_new::<1>()).map(JobRecord::phase),
                Some(JobPhase::Failed)
            );
        },
    );
    assert_eq!(checked, Some(()));
}

/// Bound to `spec/features/runtime.feature` (`@RT-04`).
#[test]
fn rt_04_cooperative_cancellation_race_refuses_late_success_and_persists_rejection() {
    let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok();
    let checked = wf.map(|wf| {
        let mut coord = new_coordinator(InMemoryPatternCatalog::new(), 2);
        let tag = GuardTag::const_new::<1>();
        let job = JobId::const_new::<1>();
        assert!(
            coord.start_session(SessionId::const_new::<5>(), wf, Context::empty(), tag).is_ok()
        );

        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        coord.worker_mut().reports.push_back(WorkerReport::Started { job });
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

        let cancel_ev = coord.request_cancel(job).ok().map(|a| a.id());
        assert!(cancel_ev.is_some());
        assert_eq!(coord.worker().cancelled, vec![job]);

        if let Some(cancel_event) = cancel_ev {
            coord
                .worker_mut()
                .reports
                .push_back(WorkerReport::CancelAcknowledged { job, cancel_event });
        }
        coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
            job,
            outcome: tag,
            context_delta: vec!["raced".to_owned()],
            expansion: None,
        });
        coord
            .worker_mut()
            .reports
            .push_back(WorkerReport::Failed { job, reason: FailureKind::Cancelled });

        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        let refused = coord.tick();
        assert_eq!(refused.as_ref().map(TickOutcome::kind), Ok(TickKind::ReportRefused));
        if let Ok(TickOutcome::ReportRefused { id, .. }) = refused {
            assert!(coord.view().event_log().contains_rejected(id));
            assert_eq!(coord.store().rejected_reasons().len(), 1);
            assert_eq!(coord.store().rejected_reasons()[0].0, id);
        }

        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.view().job(job).map(JobRecord::phase), Some(JobPhase::Cancelled));
        assert_eq!(coord.tick(), Ok(TickOutcome::Idle));
    });
    assert_eq!(checked, Some(()));
}

/// Bound to `spec/features/runtime.feature` (`@RT-05`).
#[test]
fn rt_05_in_doubt_reconciliation_retry_evidence_and_late_notification_isolation() {
    let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok();
    let checked = wf.map(|wf| {
        let mut coord = new_coordinator(InMemoryPatternCatalog::new(), 1);
        let tag = GuardTag::const_new::<1>();
        let j1 = JobId::const_new::<1>();
        let j2 = JobId::const_new::<2>();
        assert!(
            coord.start_session(SessionId::const_new::<6>(), wf, Context::empty(), tag).is_ok()
        );

        // CreateJob(1), SubmitJob(1).
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

        // Job 1 goes InDoubt -> RetryEvidence -> retry_job -> Job 2 created.
        coord.worker_mut().reports.push_back(WorkerReport::InDoubt { job: j1 });
        coord.worker_mut().reports.push_back(WorkerReport::RetryEvidence {
            job: j1,
            evidence: RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<42>()),
        });
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        let evidence_tick = coord.tick();
        assert!(evidence_tick.is_ok());
        if let Ok(TickOutcome::Progressed(ev_acc)) = evidence_tick {
            assert!(coord.retry_job(j1, ev_acc.id()).is_ok());
        }
        assert_eq!(coord.view().job(j1).map(JobRecord::phase), Some(JobPhase::Retried));
        assert_eq!(coord.view().job(j2).map(JobRecord::phase), Some(JobPhase::Created));

        // Resurfaced LateNotification from superseded j1 does not mutate root marking.
        let marking_before = coord.view().scope_marking(ROOT_SCOPE_ID).cloned();
        coord.worker_mut().reports.push_back(WorkerReport::LateNotification {
            job: j1,
            detail: "delayed ack".to_owned(),
        });
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.view().scope_marking(ROOT_SCOPE_ID), marking_before.as_ref());
        assert_eq!(coord.view().late_notifications(j1).len(), 1);

        // Replacement j2 submits, goes InDoubt, reconciles to Running, and completes Session.
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        coord.worker_mut().reports.push_back(WorkerReport::InDoubt { job: j2 });
        coord.worker_mut().reports.push_back(WorkerReport::Reconciled { job: j2 });
        coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
            job: j2,
            outcome: tag,
            context_delta: vec!["recovered".to_owned()],
            expansion: None,
        });
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Completed));
    });
    assert_eq!(checked, Some(()));
}

/// Bound to `spec/features/runtime.feature` (`@RT-06`).
#[test]
fn rt_06_artifact_store_deduplicates_and_enforces_five_state_taxonomy() {
    let mut store = InMemoryArtifactStore::new();
    let put_pair = store.put(b"artifact-bytes").ok().zip(store.put(b"artifact-bytes").ok());
    let missing_digest = ArtifactDigest::from_bytes(b"never-stored").ok();

    let checked = put_pair.zip(missing_digest).map(|((d1, d2), missing)| {
        assert_eq!(d1, d2);
        assert_eq!(d1.as_str().len(), 32);
        assert_eq!(store.len(), 1);
        assert_eq!(store.get(&d1), ArtifactLookup::Available(b"artifact-bytes".to_vec()));
        assert_eq!(
            store.get(&missing),
            ArtifactLookup::Unavailable(ArtifactStatus::DurablyMissing)
        );

        for status in [
            ArtifactStatus::TransientlyUnavailable,
            ArtifactStatus::DurablyMissing,
            ArtifactStatus::Invalid,
            ArtifactStatus::Redacted,
        ] {
            store.set_status_override(d1.clone(), status);
            let lookup = store.get(&d1);
            assert_eq!(lookup, ArtifactLookup::Unavailable(status));
            assert_eq!(lookup.status(), status);
        }

        store.clear_status_override(&d1);
        assert_eq!(store.get(&d1).status(), ArtifactStatus::Available);
    });
    assert_eq!(checked, Some(()));
}

/// Bound to `spec/features/runtime.feature` (`@RT-07`).
#[test]
fn rt_07_crash_and_coordinator_recover_completes_without_id_collisions() {
    let child = sequence(vec![CapabilityId::const_new::<2>()]).ok();
    let wf = child.and_then(|c| composite_step(c).ok());
    let checked = wf.map(|wf| {
        let mut before = new_coordinator(InMemoryPatternCatalog::new(), 2);
        let tag = GuardTag::const_new::<1>();
        assert!(
            before.start_session(SessionId::const_new::<7>(), wf, Context::empty(), tag).is_ok()
        );

        // EnterComposite(scope 2) -> CreateJob(1) -> SubmitJob(1).
        assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

        // Persist one rejected worker report (Succeeded before Started).
        before.worker_mut().reports.push_back(WorkerReport::Succeeded {
            job: JobId::const_new::<1>(),
            outcome: tag,
            context_delta: Vec::new(),
            expansion: None,
        });
        let refused = before.tick();
        assert_eq!(refused.as_ref().map(TickOutcome::kind), Ok(TickKind::ReportRefused));
        let pre_crash_marking =
            before.view().scope_marking(ScopeInstanceId::const_new::<2>()).cloned();

        // Simulate crash: drop `before`, keep only durable EventLogStore + ContextStore.
        let durable_store = before.store().clone();
        let durable_contexts = before.contexts().clone();
        let recovered = Coordinator::recover(
            durable_store,
            InMemoryPatternCatalog::new(),
            ScriptedWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
            durable_contexts,
        );
        assert!(recovered.is_ok());
        if let Ok(mut after) = recovered {
            assert_eq!(
                after.view().scope_marking(ScopeInstanceId::const_new::<2>()),
                pre_crash_marking.as_ref()
            );
            assert_eq!(after.view().event_log().rejected().len(), 1);

            after
                .worker_mut()
                .reports
                .push_back(WorkerReport::Started { job: JobId::const_new::<1>() });
            after.worker_mut().reports.push_back(WorkerReport::Succeeded {
                job: JobId::const_new::<1>(),
                outcome: tag,
                context_delta: vec!["after-crash".to_owned()],
                expansion: None,
            });
            // Started, Succeeded, ExitComposite -> Completed with zero ID collisions.
            assert_eq!(after.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            assert_eq!(after.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            assert_eq!(after.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            assert_eq!(after.tick().map(|o| o.kind()), Ok(TickKind::Completed));
        }
    });
    assert_eq!(checked, Some(()));
}

/// Bound to `spec/features/runtime.feature` (`@RT-08`).
#[test]
fn rt_08_coordinator_surfaces_idle_blocked_and_stuck_dispositions() {
    let idle_coord = &mut new_coordinator(InMemoryPatternCatalog::new(), 2);
    assert_eq!(idle_coord.tick(), Ok(TickOutcome::Idle));

    let parallel = fan_out_join(
        CapabilityId::const_new::<1>(),
        vec![CapabilityId::const_new::<2>(), CapabilityId::const_new::<3>()],
        CapabilityId::const_new::<4>(),
    )
    .ok();

    let p1 = PlaceId::const_new::<1>();
    let p2 = PlaceId::const_new::<2>();
    let stuck_wf = Transition::try_atomic(
        TransitionId::const_new::<1>(),
        vec![InputPort::dependency(p1, Some(GuardTag::const_new::<77>()))],
        vec![p2],
        CapabilityId::const_new::<1>(),
    )
    .ok()
    .and_then(|tr| PetriNet::try_new(vec![p1, p2], vec![tr]).ok())
    .and_then(|net| WorkflowNet::try_new(net, p1, p2, Vec::new()).ok());

    let checked = parallel.zip(stuck_wf).map(|(par_wf, stuck_wf)| {
        let tag = GuardTag::const_new::<1>();

        // Capacity 1 on two parallel branch jobs => Blocked(BlockedCounts { admitted: 1, queued: 1 }).
        let mut cap1 = new_coordinator(InMemoryPatternCatalog::new(), 1);
        assert!(
            cap1.start_session(SessionId::const_new::<8>(), par_wf, Context::empty(), tag).is_ok()
        );
        // Fork job create + submit + start + succeed.
        assert_eq!(cap1.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(cap1.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        cap1.worker_mut().reports.push_back(WorkerReport::Started { job: JobId::const_new::<1>() });
        cap1.worker_mut().reports.push_back(WorkerReport::Succeeded {
            job: JobId::const_new::<1>(),
            outcome: tag,
            context_delta: Vec::new(),
            expansion: None,
        });
        assert_eq!(cap1.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(cap1.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

        // Create both branch jobs (2 and 3), submit branch job 2 (hits Capacity 1).
        assert_eq!(cap1.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(cap1.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(cap1.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(
            cap1.tick().ok(),
            BlockedCounts::try_new(
                AdmissionCount::const_new::<1>(),
                CreatedJobCount::const_new::<1>(),
            )
            .ok()
            .map(TickOutcome::Blocked)
        );

        // Unmatched guarded token => Stuck.
        let mut stuck = new_coordinator(InMemoryPatternCatalog::new(), 2);
        assert!(
            stuck
                .start_session(SessionId::const_new::<9>(), stuck_wf, Context::empty(), tag)
                .is_ok()
        );
        let stuck_outcome = stuck.tick();
        assert!(matches!(stuck_outcome, Ok(TickOutcome::Stuck(ref toks)) if toks.len() == 1));
    });
    assert_eq!(checked, Some(()));
}

#[derive(Default)]
struct FailOnceEventLogStore {
    inner: InMemoryEventLogStore,
    fail_next_accept: bool,
    fail_next_reject: bool,
}

impl FailOnceEventLogStore {
    fn fail_first_accept_and_reject() -> Self {
        Self { inner: InMemoryEventLogStore::new(), fail_next_accept: true, fail_next_reject: true }
    }
}

impl EventLogStore for FailOnceEventLogStore {
    fn load_snapshot(&self) -> Result<EventLogSnapshot, StoreError> {
        self.inner.load_snapshot()
    }

    fn persist_accepted(
        &mut self,
        event: &symbiote_event_log::Accepted<Fact>,
    ) -> Result<(), StoreError> {
        self.persist_accepted_with_metadata(
            event,
            &symbiote_runtime::AcceptedReportMetadata::default(),
        )
    }

    fn persist_accepted_with_metadata(
        &mut self,
        event: &symbiote_event_log::Accepted<Fact>,
        metadata: &symbiote_runtime::AcceptedReportMetadata,
    ) -> Result<(), StoreError> {
        if self.fail_next_accept {
            self.fail_next_accept = false;
            return Err(StoreError::Io {
                op: symbiote_runtime::StoreIoOp::WriteFile,
                kind: symbiote_runtime::StoreIoErrorKind::Interrupted,
            });
        }
        self.inner.persist_accepted_with_metadata(event, metadata)
    }

    fn accepted_report_metadata(
        &self,
        event_id: EventId,
    ) -> Option<symbiote_runtime::AcceptedReportMetadata> {
        self.inner.accepted_report_metadata(event_id)
    }

    fn persist_rejected(&mut self, id: EventId, reason: &str) -> Result<(), StoreError> {
        self.persist_rejected_with_cursor(id, reason, None)
    }

    fn persist_rejected_with_cursor(
        &mut self,
        id: EventId,
        reason: &str,
        cursor: Option<(JobId, symbiote_runtime::JobReportCursor)>,
    ) -> Result<(), StoreError> {
        if self.fail_next_reject {
            self.fail_next_reject = false;
            return Err(StoreError::Io {
                op: symbiote_runtime::StoreIoOp::WriteFile,
                kind: symbiote_runtime::StoreIoErrorKind::TimedOut,
            });
        }
        self.inner.persist_rejected_with_cursor(id, reason, cursor)
    }

    fn persist_job_report_cursor(
        &mut self,
        job: JobId,
        cursor: symbiote_runtime::JobReportCursor,
    ) -> Result<(), StoreError> {
        self.inner.persist_job_report_cursor(job, cursor)
    }

    fn job_report_cursors(
        &self,
    ) -> std::collections::BTreeMap<JobId, symbiote_runtime::JobReportCursor> {
        self.inner.job_report_cursors()
    }
}

/// Bound to `spec/features/runtime.feature` (`@RT-09`).
#[test]
fn rt_09_failed_event_log_persist_leaves_execution_state_unchanged_and_replayable() {
    let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok();
    let init = Context::try_new(vec!["goal".to_owned()]).ok();
    let checked = wf.zip(init).map(|(wf, init_ctx)| {
        let tag = GuardTag::const_new::<1>();
        let mut coord = Coordinator::new(
            FailOnceEventLogStore::fail_first_accept_and_reject(),
            InMemoryPatternCatalog::new(),
            ScriptedWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
            ContextStore::<String>::new(),
        );

        let start_err =
            coord.start_session(SessionId::const_new::<1>(), wf.clone(), init_ctx.clone(), tag);
        assert_eq!(
            start_err,
            Err(RuntimeError::Store(StoreError::Io {
                op: symbiote_runtime::StoreIoOp::WriteFile,
                kind: symbiote_runtime::StoreIoErrorKind::Interrupted,
            }))
        );
        assert_eq!(coord.view().session_id(), None);
        assert!(coord.view().event_log().is_empty());
        assert_eq!(coord.store().inner.accepted().len(), 0);

        // Failed persist_rejected leaves ExecutionState's rejected set unchanged.
        assert_eq!(
            coord.request_cancel(JobId::const_new::<99>()),
            Err(RuntimeError::Store(StoreError::Io {
                op: symbiote_runtime::StoreIoOp::WriteFile,
                kind: symbiote_runtime::StoreIoErrorKind::TimedOut,
            }))
        );
        assert_eq!(coord.view().event_log().rejected().len(), 0);
        assert_eq!(coord.store().inner.rejected_reasons().len(), 0);

        // Subsequent ticks stay Idle, dispatch zero jobs, and leave persisted history replayable.
        assert_eq!(coord.tick(), Ok(TickOutcome::Idle));
        assert_eq!(coord.tick(), Ok(TickOutcome::Idle));
        assert_eq!(coord.worker().dispatched.len(), 0);
        assert_eq!(coord.store().inner.accepted().len(), 0);
        assert_eq!(
            ExecutionState::replay(coord.store().inner.accepted()).map(|st| st.view().session_id()),
            Ok(None)
        );

        // Retrying start_session after the transient store failure succeeds and completes cleanly.
        assert!(coord.start_session(SessionId::const_new::<1>(), wf, init_ctx, tag).is_ok());
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.worker().dispatched.len(), 1);
        let job = coord.worker().dispatched[0].job_id;
        coord.worker_mut().reports.push_back(WorkerReport::Started { job });
        coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
            job,
            outcome: tag,
            context_delta: vec!["done".to_owned()],
            expansion: None,
        });
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Completed));
        assert_eq!(
            ExecutionState::replay(coord.store().inner.accepted())
                .map(|st| st.view().is_root_exited()),
            Ok(true)
        );
    });
    assert_eq!(checked, Some(()));
}

/// Bound to `spec/features/runtime.feature` (`@RT-09`).
#[derive(Default)]
struct ScriptedFaultStore {
    inner: InMemoryEventLogStore,
    fail_accept_countdown: usize,
    fail_reject_countdown: usize,
}

impl EventLogStore for ScriptedFaultStore {
    fn load_snapshot(&self) -> Result<EventLogSnapshot, StoreError> {
        self.inner.load_snapshot()
    }

    fn persist_accepted(
        &mut self,
        event: &symbiote_event_log::Accepted<Fact>,
    ) -> Result<(), StoreError> {
        self.persist_accepted_with_metadata(
            event,
            &symbiote_runtime::AcceptedReportMetadata::default(),
        )
    }

    fn persist_accepted_with_metadata(
        &mut self,
        event: &symbiote_event_log::Accepted<Fact>,
        metadata: &symbiote_runtime::AcceptedReportMetadata,
    ) -> Result<(), StoreError> {
        if self.fail_accept_countdown > 0 {
            self.fail_accept_countdown -= 1;
            if self.fail_accept_countdown == 0 {
                return Err(StoreError::Io {
                    op: symbiote_runtime::StoreIoOp::WriteFile,
                    kind: symbiote_runtime::StoreIoErrorKind::Interrupted,
                });
            }
        }
        self.inner.persist_accepted_with_metadata(event, metadata)
    }

    fn accepted_report_metadata(
        &self,
        event_id: EventId,
    ) -> Option<symbiote_runtime::AcceptedReportMetadata> {
        self.inner.accepted_report_metadata(event_id)
    }

    fn persist_rejected(&mut self, id: EventId, reason: &str) -> Result<(), StoreError> {
        self.persist_rejected_with_cursor(id, reason, None)
    }

    fn persist_rejected_with_cursor(
        &mut self,
        id: EventId,
        reason: &str,
        cursor: Option<(JobId, symbiote_runtime::JobReportCursor)>,
    ) -> Result<(), StoreError> {
        if self.fail_reject_countdown > 0 {
            self.fail_reject_countdown -= 1;
            if self.fail_reject_countdown == 0 {
                return Err(StoreError::Io {
                    op: symbiote_runtime::StoreIoOp::WriteFile,
                    kind: symbiote_runtime::StoreIoErrorKind::TimedOut,
                });
            }
        }
        self.inner.persist_rejected_with_cursor(id, reason, cursor)
    }

    fn persist_job_report_cursor(
        &mut self,
        job: JobId,
        cursor: symbiote_runtime::JobReportCursor,
    ) -> Result<(), StoreError> {
        self.inner.persist_job_report_cursor(job, cursor)
    }

    fn job_report_cursors(
        &self,
    ) -> std::collections::BTreeMap<JobId, symbiote_runtime::JobReportCursor> {
        self.inner.job_report_cursors()
    }
}

#[test]
fn rt_09_transient_worker_report_persist_failure_retains_report_and_completes_session() {
    let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok();
    let init = Context::try_new(vec!["goal".to_owned()]).ok();
    let checked = wf.zip(init).map(|(wf, init_ctx)| {
        let tag = GuardTag::const_new::<1>();
        // 1=StartSession, 2=CreateJob, 3=SubmitJob, 4=Started(FAIL once), then 5=Succeeded.
        let mut coord = Coordinator::new(
            ScriptedFaultStore {
                inner: InMemoryEventLogStore::new(),
                fail_accept_countdown: 4,
                fail_reject_countdown: 1,
            },
            InMemoryPatternCatalog::new(),
            ScriptedWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
            ContextStore::<String>::new(),
        );
        assert!(coord.start_session(SessionId::const_new::<1>(), wf, init_ctx, tag).is_ok());
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        let job = coord.worker().dispatched[0].job_id;
        coord.worker_mut().reports.push_back(WorkerReport::Started { job });
        coord
            .worker_mut()
            .reports
            .push_back(WorkerReport::Started { job: JobId::const_new::<99>() });
        coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
            job,
            outcome: tag,
            context_delta: vec!["done".to_owned()],
            expansion: None,
        });

        // Started report hits transient persist_accepted failure, then succeeds on retry.
        assert_eq!(
            coord.tick(),
            Err(RuntimeError::Store(StoreError::Io {
                op: symbiote_runtime::StoreIoOp::WriteFile,
                kind: symbiote_runtime::StoreIoErrorKind::Interrupted,
            }))
        );
        assert_eq!(coord.view().job(job).map(JobRecord::phase), Some(JobPhase::Submitted));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.view().job(job).map(JobRecord::phase), Some(JobPhase::Running));

        // Unknown-job report hits transient persist_rejected failure, then refuses cleanly on retry.
        assert_eq!(
            coord.tick(),
            Err(RuntimeError::Store(StoreError::Io {
                op: symbiote_runtime::StoreIoOp::WriteFile,
                kind: symbiote_runtime::StoreIoErrorKind::TimedOut,
            }))
        );
        assert_eq!(coord.store().inner.rejected_reasons().len(), 0);
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));
        assert_eq!(coord.store().inner.rejected_reasons().len(), 1);

        // Succeeded report completes the session with exact accumulated context and replay parity.
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        let done = coord.tick();
        assert!(matches!(done, Ok(TickOutcome::Completed(ref toks)) if toks.len() == 1));
        if let Ok(TickOutcome::Completed(toks)) = done {
            assert_eq!(
                coord.contexts().get(*toks[0].data()).map(Context::items),
                Some(&["goal".to_owned(), "done".to_owned()][..])
            );
        }
        assert_eq!(
            ExecutionState::replay(coord.store().inner.accepted())
                .map(|st| st.view().is_root_exited()),
            Ok(true)
        );
    });
    assert_eq!(checked, Some(()));
}

/// Bound to `spec/features/runtime.feature` (`@RT-10`).
#[test]
fn rt_10_nested_composite_executes_terminal_side_branch_identically_to_root() {
    let tag = GuardTag::const_new::<1>();
    let main_cap = CapabilityId::const_new::<1>();
    let side_cap = CapabilityId::const_new::<2>();
    for depth in 0usize..=2 {
        let wf = with_terminal_branch(main_cap, side_cap)
            .ok()
            .and_then(|w| (0..depth).try_fold(w, |acc, _| composite_step(acc).ok()));
        let init = Context::try_new(vec!["goal".to_owned()]).ok();
        let checked = wf.zip(init).map(|(wf, init_ctx)| {
            let mut coord = new_coordinator(InMemoryPatternCatalog::new(), 2);
            assert!(coord.start_session(SessionId::const_new::<1>(), wf, init_ctx, tag).is_ok());

            let mut seen = 0usize;
            let mut completed = false;
            let mut observed_returned_while_active = false;
            for _ in 0..32 {
                let outcome = coord.tick();
                assert!(outcome.is_ok());
                if coord.worker().dispatched.len() > seen {
                    let job = coord.worker().dispatched[seen].job_id;
                    coord.worker_mut().reports.push_back(WorkerReport::Started { job });
                    coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                        job,
                        outcome: tag,
                        context_delta: vec![format!("step-{seen}")],
                        expansion: None,
                    });
                    seen += 1;
                }
                if depth > 0
                    && coord.view().scope_rollup().iter().any(|s| {
                        s.parent.is_some()
                            && s.output_state == ScopeOutputState::Returned
                            && s.drain_state == ScopeDrainState::Active
                    })
                {
                    observed_returned_while_active = true;
                }
                if outcome.map(|o| o.kind()) == Ok(TickKind::Completed) {
                    completed = true;
                    break;
                }
            }

            assert!(completed, "depth={depth} should complete");
            assert_eq!(seen, 2, "depth={depth} must execute both main and Terminal side-branch");
            if depth > 0 {
                assert!(
                    observed_returned_while_active,
                    "depth={depth} child scope should report Returned + Active while draining Terminal side-branch"
                );
            }
            assert!(coord.view().scope_rollup().iter().all(|s| {
                s.output_state == ScopeOutputState::Returned
                    && s.drain_state == ScopeDrainState::Drained
                    && s.open_jobs == 0
            }));
            assert_eq!(
                ExecutionState::replay(coord.store().accepted())
                    .map(|st| st.view().is_root_exited()),
                Ok(true)
            );
        });
        assert_eq!(checked, Some(()));
    }
}

/// Bound to `spec/features/runtime.feature` (`@RT-11`).
#[test]
fn rt_11_oversized_inline_splice_rejects_once_and_halts_cleanly() {
    let parent = sequence(vec![CapabilityId::const_new::<1>()]).ok();
    let child = sequence(vec![CapabilityId::const_new::<2>(); symbiote_petri::MAX_PLACES - 1]).ok();
    let init = Context::try_new(vec!["goal".to_owned()]).ok();
    let checked = parent.zip(child).zip(init).map(|((parent, child), init_ctx)| {
        let mut coord = new_coordinator(InMemoryPatternCatalog::new(), 2);
        let tag = GuardTag::const_new::<1>();
        let job = JobId::const_new::<1>();
        assert!(coord.start_session(SessionId::const_new::<1>(), parent, init_ctx, tag).is_ok());

        tick_progressed(&mut coord, 2);
        coord.worker_mut().reports.push_back(WorkerReport::Started { job });
        coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
            job,
            outcome: tag,
            context_delta: Vec::new(),
            expansion: Some(ExpansionProposal::Inline(child)),
        });
        tick_progressed(&mut coord, 2);
        assert_eq!(coord.view().pending_expansions().len(), 1);

        // Next tick resolves the oversized pending expansion via Fact::SpliceRejected.
        let rejected_tick = coord.tick();
        assert!(matches!(
            rejected_tick,
            Ok(TickOutcome::Progressed(ref accepted))
                if matches!(
                    accepted.payload(),
                    Fact::SpliceRejected {
                        scope,
                        reason: SpliceRejectionReason::PlaceLimitExceeded,
                        ..
                    } if *scope == ROOT_SCOPE_ID
                )
        ));
        assert_eq!(coord.view().pending_expansions(), Vec::new());
        assert_eq!(coord.view().scope_revision(ROOT_SCOPE_ID), Some(INITIAL_REVISION_ID));
        assert_eq!(coord.store().rejected_reasons().len(), 0);

        // Subsequent ticks halt cleanly in Idle instead of retrying infinitely.
        for _ in 0..3 {
            assert_eq!(coord.tick(), Ok(TickOutcome::Idle));
        }
        assert_eq!(coord.store().rejected_reasons().len(), 0);
        assert_eq!(
            ExecutionState::replay(coord.store().accepted())
                .map(|st| st.view().pending_expansions()),
            Ok(Vec::new())
        );
    });
    assert_eq!(checked, Some(()));
}

/// Bound to `spec/features/runtime.feature` (`@RT-11`).
#[test]
fn rt_11_concurrent_splice_overflow_admits_first_and_rejects_second_cleanly() {
    let wf = fan_out_join(
        CapabilityId::const_new::<1>(),
        vec![CapabilityId::const_new::<2>(), CapabilityId::const_new::<3>()],
        CapabilityId::const_new::<4>(),
    )
    .ok();
    let half_plus = (symbiote_petri::MAX_PLACES / 2) + 2;
    let exp_a = sequence(vec![CapabilityId::const_new::<10>(); half_plus]).ok();
    let exp_b = sequence(vec![CapabilityId::const_new::<11>(); half_plus]).ok();
    let init = Context::try_new(vec!["goal".to_owned()]).ok();
    let checked = wf.zip(exp_a.zip(exp_b)).zip(init).map(|((wf, (exp_a, exp_b)), init_ctx)| {
        let mut coord = new_coordinator(InMemoryPatternCatalog::new(), 4);
        let tag = GuardTag::const_new::<1>();
        assert!(coord.start_session(SessionId::const_new::<2>(), wf, init_ctx, tag).is_ok());

        // Fork job 1 completes and enables parallel branch jobs 2 and 3.
        tick_progressed(&mut coord, 2);
        let j1 = JobId::const_new::<1>();
        coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
        coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
            job: j1,
            outcome: tag,
            context_delta: Vec::new(),
            expansion: None,
        });
        tick_progressed(&mut coord, 2);

        // Create and submit both parallel jobs 2 and 3.
        tick_progressed(&mut coord, 4);
        let j2 = JobId::const_new::<2>();
        let j3 = JobId::const_new::<3>();
        coord.worker_mut().reports.push_back(WorkerReport::Started { job: j2 });
        coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
            job: j2,
            outcome: tag,
            context_delta: Vec::new(),
            expansion: Some(ExpansionProposal::Inline(exp_a)),
        });
        coord.worker_mut().reports.push_back(WorkerReport::Started { job: j3 });
        coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
            job: j3,
            outcome: tag,
            context_delta: Vec::new(),
            expansion: Some(ExpansionProposal::Inline(exp_b)),
        });
        tick_progressed(&mut coord, 4);
        assert_eq!(coord.view().pending_expansions().len(), 2);

        // First pending expansion is admitted at RevisionId 2; second overflows and is rejected.
        let first_resolution = coord.tick();
        assert!(matches!(
            first_resolution,
            Ok(TickOutcome::Progressed(ref accepted))
                if matches!(accepted.payload(), Fact::SpliceAdmitted { .. })
        ));
        let second_resolution = coord.tick();
        assert!(matches!(
            second_resolution,
            Ok(TickOutcome::Progressed(ref accepted))
                if matches!(
                    accepted.payload(),
                    Fact::SpliceRejected {
                        scope,
                        reason: SpliceRejectionReason::PlaceLimitExceeded,
                        ..
                    } if *scope == ROOT_SCOPE_ID
                )
        ));
        assert_eq!(coord.view().pending_expansions(), Vec::new());
        assert_eq!(coord.view().scope_revision(ROOT_SCOPE_ID), Some(RevisionId::const_new::<2>()));
        assert_eq!(coord.store().rejected_reasons().len(), 0);

        // The admitted branch still progresses immediately without being wedged.
        tick_progressed(&mut coord, 2);
        assert_eq!(coord.worker().dispatched.len(), 4);
        assert_eq!(
            ExecutionState::replay(coord.store().accepted())
                .map(|st| st.view().scope_revision(ROOT_SCOPE_ID)),
            Ok(Some(RevisionId::const_new::<2>()))
        );
    });
    assert_eq!(checked, Some(()));
}

/// Bound to `spec/features/runtime.feature` (`@RT-11`).
#[test]
fn rt_11_oversized_terminal_side_branch_splice_rejects_and_completes_session() {
    let wf =
        with_terminal_branch(CapabilityId::const_new::<1>(), CapabilityId::const_new::<2>()).ok();
    let oversized =
        sequence(vec![CapabilityId::const_new::<9>(); symbiote_petri::MAX_PLACES - 1]).ok();
    let init = Context::try_new(vec!["goal".to_owned()]).ok();
    let checked = wf.zip(oversized).zip(init).map(|((wf, oversized), init_ctx)| {
        let mut coord = new_coordinator(InMemoryPatternCatalog::new(), 2);
        let tag = GuardTag::const_new::<1>();
        assert!(coord.start_session(SessionId::const_new::<3>(), wf, init_ctx, tag).is_ok());

        let mut seen = 0usize;
        let mut saw_splice_rejected = false;
        let mut completed = false;
        let mut expansion_slot = Some(oversized);
        for _ in 0..32 {
            let outcome = coord.tick();
            assert!(outcome.is_ok());
            if let Ok(TickOutcome::Progressed(ref accepted)) = outcome
                && matches!(
                    accepted.payload(),
                    Fact::SpliceRejected { reason: SpliceRejectionReason::PlaceLimitExceeded, .. }
                )
            {
                saw_splice_rejected = true;
            }
            if coord.worker().dispatched.len() > seen {
                let dispatched = &coord.worker().dispatched[seen];
                let job = dispatched.job_id;
                let is_side = *dispatched.input.capability() == CapabilityId::const_new::<2>();
                coord.worker_mut().reports.push_back(WorkerReport::Started { job });
                coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                    job,
                    outcome: tag,
                    context_delta: vec![format!("step-{seen}")],
                    expansion: if is_side {
                        expansion_slot.take().map(ExpansionProposal::Inline)
                    } else {
                        None
                    },
                });
                seen += 1;
            }
            if outcome.map(|o| o.kind()) == Ok(TickKind::Completed) {
                completed = true;
                break;
            }
        }
        assert!(saw_splice_rejected);
        assert!(completed);
        assert_eq!(coord.store().rejected_reasons().len(), 0);
        assert!(coord.view().scope_rollup().iter().all(|s| {
            s.output_state == ScopeOutputState::Returned
                && s.drain_state == ScopeDrainState::Drained
        }));
        assert_eq!(
            ExecutionState::replay(coord.store().accepted()).map(|st| st.view().is_root_exited()),
            Ok(true)
        );
    });
    assert_eq!(checked, Some(()));
}

/// Bound to `spec/features/runtime.feature` (`@RT-12`).
#[test]
fn rt_12_fan_in_context_overflow_retires_created_job_and_missing_context_preserves_created() {
    let wf = fan_out_join(
        CapabilityId::const_new::<1>(),
        vec![CapabilityId::const_new::<2>(), CapabilityId::const_new::<3>()],
        CapabilityId::const_new::<4>(),
    )
    .ok();
    let checked = wf.map(|wf| {
        let mut coord = new_coordinator(InMemoryPatternCatalog::new(), 2);
        let tag = GuardTag::const_new::<1>();
        assert!(
            coord.start_session(SessionId::const_new::<12>(), wf, Context::empty(), tag).is_ok()
        );

        // Fork job 1 finishes, then branches 2 and 3 emit contexts totaling 300 > MAX_CONTEXT_ITEMS (256).
        tick_progressed(&mut coord, 2);
        let j1 = JobId::const_new::<1>();
        coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
        coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
            job: j1,
            outcome: tag,
            context_delta: Vec::new(),
            expansion: None,
        });
        tick_progressed(&mut coord, 6);

        let j2 = JobId::const_new::<2>();
        let j3 = JobId::const_new::<3>();
        coord.worker_mut().reports.push_back(WorkerReport::Started { job: j2 });
        coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
            job: j2,
            outcome: tag,
            context_delta: (0..180).map(|i| format!("left-{i}")).collect(),
            expansion: None,
        });
        coord.worker_mut().reports.push_back(WorkerReport::Started { job: j3 });
        coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
            job: j3,
            outcome: tag,
            context_delta: (0..120).map(|i| format!("right-{i}")).collect(),
            expansion: None,
        });
        // Four worker reports + CreateJob(4).
        tick_progressed(&mut coord, 5);

        let j4 = JobId::const_new::<4>();
        assert_eq!(coord.view().job(j4).map(JobRecord::phase), Some(JobPhase::Created));
        let dispatched_before = coord.worker().dispatched.len();

        let outcome = coord.tick();
        assert!(matches!(
            outcome,
            Ok(TickOutcome::Progressed(ref accepted))
                if matches!(
                    accepted.payload(),
                    Fact::JobFailed { job, reason: FailureKind::ValidationRejected, .. }
                        if *job == j4
                )
        ));
        assert_eq!(coord.view().job(j4).map(JobRecord::phase), Some(JobPhase::Failed));
        assert_eq!(coord.view().admission_count(), 0);
        assert_eq!(coord.worker().dispatched.len(), dispatched_before);
        assert_eq!(coord.tick(), Ok(TickOutcome::Idle));
        assert_eq!(
            ExecutionState::replay(coord.store().accepted())
                .map(|st| st.view().job(j4).map(JobRecord::phase)),
            Ok(Some(JobPhase::Failed))
        );
    });
    assert_eq!(checked, Some(()));

    // Missing ContextId in recovered ContextStore fails closed immediately.
    let linear = sequence(vec![CapabilityId::const_new::<1>()]).ok();
    let checked_missing = linear.map(|wf| {
        let mut orig = new_coordinator(InMemoryPatternCatalog::new(), 2);
        let tag = GuardTag::const_new::<1>();
        assert!(
            orig.start_session(SessionId::const_new::<13>(), wf, Context::empty(), tag).is_ok()
        );
        tick_progressed(&mut orig, 1);

        let recovered = Coordinator::recover(
            orig.store().clone(),
            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
            ScriptedWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
            ContextStore::<String>::new(),
        );
        assert_eq!(
            recovered.err(),
            Some(RuntimeError::IncompleteContextRecovery(ContextId::const_new::<1>()))
        );
    });
    assert_eq!(checked_missing, Some(()));
}

/// Bound to `spec/features/runtime.feature` (`@RT-13`).
#[test]
fn rt_13_premature_succeeded_with_invalid_payload_refuses_without_killing_active_job() {
    let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok();
    let missing_id = PatternId::try_new("atlas/missing-premature".to_owned()).ok();
    let checked = wf.zip(missing_id).map(|(wf, missing_id)| {
        let mut coord = new_coordinator(InMemoryPatternCatalog::new(), 2);
        let tag = GuardTag::const_new::<1>();
        let j1 = JobId::const_new::<1>();
        assert!(
            coord.start_session(SessionId::const_new::<14>(), wf, Context::empty(), tag).is_ok()
        );

        // Created -> premature Failed is refused without killing undispatched work.
        tick_progressed(&mut coord, 1);
        assert_eq!(coord.view().job(j1).map(JobRecord::phase), Some(JobPhase::Created));
        coord
            .worker_mut()
            .reports
            .push_back(WorkerReport::Failed { job: j1, reason: FailureKind::CapabilityError });
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));
        assert_eq!(coord.view().job(j1).map(JobRecord::phase), Some(JobPhase::Created));

        // Submitted -> premature Succeeded with missing PatternRef is refused.
        tick_progressed(&mut coord, 1);
        assert_eq!(coord.view().job(j1).map(JobRecord::phase), Some(JobPhase::Submitted));
        let ctx_before = coord.contexts().len();
        coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
            job: j1,
            outcome: tag,
            context_delta: vec!["ignored".to_owned()],
            expansion: Some(ExpansionProposal::PatternRef { id: missing_id, version: None }),
        });
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));
        assert_eq!(coord.view().job(j1).map(JobRecord::phase), Some(JobPhase::Submitted));
        assert_eq!(coord.contexts().len(), ctx_before);

        // InDoubt -> premature Succeeded with overflowing Context delta is refused.
        coord.worker_mut().reports.push_back(WorkerReport::InDoubt { job: j1 });
        tick_progressed(&mut coord, 1);
        assert_eq!(coord.view().job(j1).map(JobRecord::phase), Some(JobPhase::InDoubt));
        coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
            job: j1,
            outcome: tag,
            context_delta: vec!["overflow".to_owned(); MAX_CONTEXT_ITEMS + 1],
            expansion: None,
        });
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));
        assert_eq!(coord.view().job(j1).map(JobRecord::phase), Some(JobPhase::InDoubt));
        assert_eq!(coord.contexts().len(), ctx_before);

        // Reconcile to Running and complete cleanly with replay parity.
        coord.worker_mut().reports.push_back(WorkerReport::Reconciled { job: j1 });
        coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
            job: j1,
            outcome: tag,
            context_delta: vec!["finished".to_owned()],
            expansion: None,
        });
        tick_progressed(&mut coord, 2);
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Completed));
        assert_eq!(
            ExecutionState::replay(coord.store().accepted()).map(|st| st.view().is_root_exited()),
            Ok(true)
        );
    });
    assert_eq!(checked, Some(()));
}

fn terminal_side_branch_composite_join_workflow() -> Option<WorkflowNet<CapabilityId, GuardTag>> {
    let p_entry = PlaceId::const_new::<1>();
    let p_main = PlaceId::const_new::<2>();
    let p_a = PlaceId::const_new::<3>();
    let p_b = PlaceId::const_new::<4>();
    let p_join_a = PlaceId::const_new::<5>();
    let p_join_b = PlaceId::const_new::<6>();
    let p_exit = PlaceId::const_new::<7>();
    let p_term = PlaceId::const_new::<8>();

    let child_wf = sequence(vec![CapabilityId::const_new::<50>()]).ok()?;
    let t_split = Transition::try_atomic(
        TransitionId::const_new::<1>(),
        vec![InputPort::dependency(p_entry, None)],
        vec![p_main, p_a, p_b],
        CapabilityId::const_new::<1>(),
    )
    .ok()?;
    let t_fill_a = Transition::try_atomic(
        TransitionId::const_new::<2>(),
        vec![InputPort::dependency(p_a, None)],
        vec![p_join_a],
        CapabilityId::const_new::<2>(),
    )
    .ok()?;
    let t_fill_b = Transition::try_atomic(
        TransitionId::const_new::<3>(),
        vec![InputPort::dependency(p_b, None)],
        vec![p_join_b],
        CapabilityId::const_new::<3>(),
    )
    .ok()?;
    let t_main = Transition::try_atomic(
        TransitionId::const_new::<4>(),
        vec![InputPort::dependency(p_main, None)],
        vec![p_exit],
        CapabilityId::const_new::<4>(),
    )
    .ok()?;
    let t_side_comp = Transition::try_composite(
        TransitionId::const_new::<5>(),
        vec![InputPort::dependency(p_join_a, None), InputPort::dependency(p_join_b, None)],
        vec![p_term],
        child_wf,
    )
    .ok()?;
    let net = PetriNet::try_new(
        vec![p_entry, p_main, p_a, p_b, p_join_a, p_join_b, p_exit, p_term],
        vec![t_split, t_fill_a, t_fill_b, t_main, t_side_comp],
    )
    .ok()?;
    WorkflowNet::try_new(net, p_entry, p_exit, vec![p_term]).ok()
}

/// Bound to `spec/features/runtime.feature` (`@RT-14`).
#[test]
fn rt_14_overflowing_terminal_composite_join_isolates_failure_and_completes_main_path() {
    let checked = terminal_side_branch_composite_join_workflow().map(|wf| {
        let mut coord = new_coordinator(InMemoryPatternCatalog::new(), 2);
        let tag = GuardTag::const_new::<1>();
        assert!(
            coord.start_session(SessionId::const_new::<15>(), wf, Context::empty(), tag).is_ok()
        );

        // Run t_split -> emits tokens to p_main, p_a, p_b.
        tick_progressed(&mut coord, 2);
        let j_split = JobId::const_new::<1>();
        coord.worker_mut().reports.push_back(WorkerReport::Started { job: j_split });
        coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
            job: j_split,
            outcome: tag,
            context_delta: vec!["seed".to_owned()],
            expansion: None,
        });
        tick_progressed(&mut coord, 2);

        // Create j_a, j_b, j_main and submit j_a, j_b (capacity 2 keeps j_main in Created).
        tick_progressed(&mut coord, 5);
        let j_a = JobId::const_new::<2>();
        let j_b = JobId::const_new::<3>();
        let j_main = JobId::const_new::<4>();
        assert_eq!(coord.view().job(j_main).map(JobRecord::phase), Some(JobPhase::Created));

        // Both side branches emit 130 items each -> joined context is 261 > MAX_CONTEXT_ITEMS (256).
        coord.worker_mut().reports.push_back(WorkerReport::Started { job: j_a });
        coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
            job: j_a,
            outcome: tag,
            context_delta: (0..130).map(|i| format!("a-{i}")).collect(),
            expansion: None,
        });
        coord.worker_mut().reports.push_back(WorkerReport::Started { job: j_b });
        coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
            job: j_b,
            outcome: tag,
            context_delta: (0..130).map(|i| format!("b-{i}")).collect(),
            expansion: None,
        });
        tick_progressed(&mut coord, 4);

        // Recovering with an empty ContextStore fails closed with IncompleteContextRecovery.
        let recovered = Coordinator::recover(
            coord.store().clone(),
            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
            ScriptedWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
            ContextStore::<String>::new(),
        );
        assert_eq!(
            recovered.err(),
            Some(RuntimeError::IncompleteContextRecovery(ContextId::const_new::<1>()))
        );

        // Priority 4 rejects the overflowing composite entry once without creating a child scope.
        let outcome = coord.tick();
        assert!(matches!(
            outcome,
            Ok(TickOutcome::Progressed(ref accepted))
                if matches!(
                    accepted.payload(),
                    Fact::CompositeEntryRejected {
                        parent_scope,
                        transition,
                        reason: CompositeEntryRejectionReason::ContextLimitExceeded,
                        ..
                    } if *parent_scope == ROOT_SCOPE_ID
                        && *transition == TransitionId::const_new::<5>()
                )
        ));
        assert_eq!(coord.view().ready_composite_entries(), Vec::new());
        assert_eq!(coord.view().scope_rollup().len(), 1);
        assert_eq!(coord.store().rejected_reasons().len(), 0);

        // Healthy main path now submits, executes, and completes the Session with replay parity.
        tick_progressed(&mut coord, 1);
        coord.worker_mut().reports.push_back(WorkerReport::Started { job: j_main });
        coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
            job: j_main,
            outcome: tag,
            context_delta: vec!["main-ok".to_owned()],
            expansion: None,
        });
        tick_progressed(&mut coord, 2);
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Completed));
        assert!(coord.view().scope_rollup().iter().all(|s| {
            s.output_state == ScopeOutputState::Returned
                && s.drain_state == ScopeDrainState::Drained
        }));
        assert_eq!(
            ExecutionState::replay(coord.store().accepted()).map(|st| st.view().is_root_exited()),
            Ok(true)
        );
    });
    assert_eq!(checked, Some(()));
}

/// Bound to `spec/features/runtime.feature` (`@RT-14`).
#[test]
fn rt_14_overflowing_nested_terminal_composite_join_drains_after_exit_composite() {
    let nested_wf =
        terminal_side_branch_composite_join_workflow().and_then(|inner| composite_step(inner).ok());
    let checked = nested_wf.map(|wf| {
        let mut coord = new_coordinator(InMemoryPatternCatalog::new(), 4);
        let tag = GuardTag::const_new::<1>();
        assert!(
            coord.start_session(SessionId::const_new::<16>(), wf, Context::empty(), tag).is_ok()
        );

        let mut seen = 0usize;
        let mut saw_rejected = false;
        let mut completed = false;
        for _ in 0..48 {
            let outcome = coord.tick();
            assert!(outcome.is_ok(), "unexpected error: {outcome:?}");
            if let Ok(TickOutcome::Progressed(ref accepted)) = outcome
                && matches!(
                    accepted.payload(),
                    Fact::CompositeEntryRejected {
                        reason: CompositeEntryRejectionReason::ContextLimitExceeded,
                        ..
                    }
                )
            {
                saw_rejected = true;
            }
            while coord.worker().dispatched.len() > seen {
                let dispatched = &coord.worker().dispatched[seen];
                let job = dispatched.job_id;
                let cap = *dispatched.input.capability();
                let delta = if cap == CapabilityId::const_new::<2>() {
                    (0..130).map(|i| format!("a-{i}")).collect()
                } else if cap == CapabilityId::const_new::<3>() {
                    (0..130).map(|i| format!("b-{i}")).collect()
                } else {
                    vec![format!("step-{seen}")]
                };
                coord.worker_mut().reports.push_back(WorkerReport::Started { job });
                coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                    job,
                    outcome: tag,
                    context_delta: delta,
                    expansion: None,
                });
                seen += 1;
            }
            if outcome.map(|o| o.kind()) == Ok(TickKind::Completed) {
                completed = true;
                break;
            }
        }
        assert!(saw_rejected);
        assert!(completed);
        assert_eq!(coord.store().rejected_reasons().len(), 0);
        assert_eq!(coord.view().scope_rollup().len(), 2);
        assert!(coord.view().scope_rollup().iter().all(|s| {
            s.output_state == ScopeOutputState::Returned
                && s.drain_state == ScopeDrainState::Drained
        }));
        assert_eq!(
            ExecutionState::replay(coord.store().accepted()).map(|st| st.view().is_root_exited()),
            Ok(true)
        );
    });
    assert_eq!(checked, Some(()));
}

/// Bound to `spec/features/runtime.feature` (`@RT-15`).
#[test]
fn rt_15_incomplete_context_recovery_fails_closed_before_context_id_reallocation() {
    let wf = fan_out_join(
        CapabilityId::const_new::<1>(),
        vec![CapabilityId::const_new::<2>(), CapabilityId::const_new::<3>()],
        CapabilityId::const_new::<4>(),
    )
    .ok();
    let init = Context::try_new(vec!["goal".to_owned()]).ok();
    let checked = wf.zip(init).map(|(wf, init_ctx)| {
        let mut coord = new_coordinator(InMemoryPatternCatalog::new(), 2);
        let tag = GuardTag::const_new::<1>();
        assert!(coord.start_session(SessionId::const_new::<17>(), wf, init_ctx, tag).is_ok());

        // Fork job 1 finishes with empty delta so both branches share ContextId(1).
        tick_progressed(&mut coord, 2);
        let j1 = JobId::const_new::<1>();
        coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
        coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
            job: j1,
            outcome: tag,
            context_delta: Vec::new(),
            expansion: None,
        });
        tick_progressed(&mut coord, 6);

        // Snapshot ContextStore before left branch interns ContextId(2).
        let stale_contexts = coord.contexts().clone();
        let j2 = JobId::const_new::<2>();
        coord.worker_mut().reports.push_back(WorkerReport::Started { job: j2 });
        coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
            job: j2,
            outcome: tag,
            context_delta: vec!["left-branch".to_owned()],
            expansion: None,
        });
        tick_progressed(&mut coord, 2);

        // Stale ContextStore fails closed immediately before any new ContextId allocation.
        let stale_rec = Coordinator::recover(
            coord.store().clone(),
            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
            ScriptedWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
            stale_contexts,
        );
        assert_eq!(
            stale_rec.err(),
            Some(RuntimeError::IncompleteContextRecovery(ContextId::const_new::<2>()))
        );

        // Complete ContextStore recovers and preserves both branches through join to Completed.
        let full_rec = Coordinator::recover(
            coord.store().clone(),
            InMemoryPatternCatalog::new(),
            ScriptedWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
            coord.contexts().clone(),
        );
        let joined = full_rec.ok().map(|mut rec| {
            let j3 = JobId::const_new::<3>();
            rec.worker_mut().reports.push_back(WorkerReport::Started { job: j3 });
            rec.worker_mut().reports.push_back(WorkerReport::Succeeded {
                job: j3,
                outcome: tag,
                context_delta: vec!["right-branch".to_owned()],
                expansion: None,
            });
            tick_progressed(&mut rec, 4);
            assert_eq!(
                rec.worker().dispatched[0].input.context().items(),
                &["goal".to_owned(), "left-branch".to_owned(), "right-branch".to_owned()]
            );
            let j4 = JobId::const_new::<4>();
            rec.worker_mut().reports.push_back(WorkerReport::Started { job: j4 });
            rec.worker_mut().reports.push_back(WorkerReport::Succeeded {
                job: j4,
                outcome: tag,
                context_delta: vec!["joined".to_owned()],
                expansion: None,
            });
            tick_progressed(&mut rec, 2);
            assert_eq!(rec.tick().map(|o| o.kind()), Ok(TickKind::Completed));
        });
        assert_eq!(joined, Some(()));
    });
    assert_eq!(checked, Some(()));
}

/// Bound to `spec/features/runtime.feature` (`@RT-16`).
#[test]
fn rt_16_dispatch_rejection_releases_admission_capacity_for_queued_siblings() {
    let wf = fan_out_join(
        CapabilityId::const_new::<1>(),
        vec![CapabilityId::const_new::<2>(), CapabilityId::const_new::<3>()],
        CapabilityId::const_new::<4>(),
    )
    .ok();
    let checked = wf.map(|wf| {
        let mut coord = new_coordinator(InMemoryPatternCatalog::new(), 1);
        let tag = GuardTag::const_new::<1>();
        assert!(
            coord.start_session(SessionId::const_new::<18>(), wf, Context::empty(), tag).is_ok()
        );

        // Fork job 1 succeeds and materializes two queued branch jobs (2 and 3) under Capacity 1.
        tick_progressed(&mut coord, 2);
        let j1 = JobId::const_new::<1>();
        coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
        coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
            job: j1,
            outcome: tag,
            context_delta: Vec::new(),
            expansion: None,
        });
        tick_progressed(&mut coord, 4);

        // First queued branch job hits WorkerError::DispatchRejected: strictly 1 Fact on this tick.
        let accepted_before = coord.view().event_log().len();
        coord.worker_mut().reject_dispatch = Some("worker offline".to_owned());
        assert_eq!(
            coord.tick(),
            Err(RuntimeError::Worker(WorkerError::DispatchRejected("worker offline".to_owned())))
        );
        let j2 = JobId::const_new::<2>();
        let j3 = JobId::const_new::<3>();
        assert_eq!(coord.view().event_log().len(), accepted_before + 1);
        assert_eq!(coord.view().job(j2).map(JobRecord::phase), Some(JobPhase::Submitted));
        assert!(matches!(
            coord.view().event_log().accepted().last().map(symbiote_event_log::Accepted::payload),
            Some(Fact::JobSubmitted { job, .. }) if *job == j2
        ));

        // Next tick flushes Fact::JobFailed(CapabilityError) and releases admission capacity.
        tick_progressed(&mut coord, 1);
        assert_eq!(coord.view().job(j2).map(JobRecord::phase), Some(JobPhase::Failed));
        assert_eq!(coord.view().admission_count(), 0);
        assert!(matches!(
            coord.view().event_log().accepted().last().map(symbiote_event_log::Accepted::payload),
            Some(Fact::JobFailed { job, reason: FailureKind::CapabilityError, .. }) if *job == j2
        ));

        // Clearing reject_dispatch lets queued sibling job 3 dispatch and succeed without starvation.
        coord.worker_mut().reject_dispatch = None;
        tick_progressed(&mut coord, 1);
        assert_eq!(coord.view().job(j3).map(JobRecord::phase), Some(JobPhase::Submitted));
        coord.worker_mut().reports.push_back(WorkerReport::Started { job: j3 });
        coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
            job: j3,
            outcome: tag,
            context_delta: vec!["branch-3".to_owned()],
            expansion: None,
        });
        tick_progressed(&mut coord, 2);
        assert_eq!(coord.view().job(j3).map(JobRecord::phase), Some(JobPhase::Succeeded));
        assert_eq!(
            ExecutionState::replay(coord.store().accepted())
                .map(|st| st.view().job(j2).map(JobRecord::phase)),
            Ok(Some(JobPhase::Failed))
        );
    });
    assert_eq!(checked, Some(()));
}

#[derive(Debug, Default, Clone)]
struct DurableAckWorker {
    session: WorkerSessionSlot,
    reports: VecDeque<WorkerReport<String>>,
    unacked: Option<WorkerReport<String>>,
    acked_jobs: Vec<JobId>,
    cancelled: Vec<JobId>,
}

impl WorkerPort<String> for DurableAckWorker {
    fn dispatch(&mut self, _job: DispatchedJob<String>) -> Result<(), WorkerError> {
        Ok(())
    }

    fn send_cancel(&mut self, job: JobId, _signal: symbiote_runtime::CancelSignal) {
        self.cancelled.push(job);
    }

    fn producer_provenance(
        &self,
        _job: &DispatchedJob<String>,
    ) -> symbiote_runtime::ProducerProvenance {
        symbiote_runtime::ProducerProvenance::Synthetic
    }

    fn poll_report(&mut self) -> Option<WorkerReport<String>> {
        if let Some(report) = self.unacked.take() {
            return Some(report);
        }
        self.reports.pop_front()
    }

    fn poll_durable_report(&mut self) -> Option<WorkerReport<String>> {
        if let Some(report) = self.unacked.as_ref() {
            return Some(report.clone());
        }
        let next = self.reports.pop_front()?;
        self.unacked = Some(next.clone());
        Some(next)
    }

    fn acknowledge_report(&mut self, job: JobId) {
        if self.unacked.as_ref().is_some_and(|r| r.job_id() == job) {
            self.unacked = None;
            self.acked_jobs.push(job);
        }
    }

    fn unacknowledged_report(&self) -> Option<WorkerReport<String>> {
        self.unacked.clone()
    }

    fn job_ownership(&self, job: JobId) -> WorkerJobOwnership {
        if self.unacked.as_ref().is_some_and(|r| r.job_id() == job)
            || self.reports.iter().any(|r| r.job_id() == job)
        {
            WorkerJobOwnership::Owned
        } else {
            WorkerJobOwnership::Unknown
        }
    }

    impl_retaining_worker_tail!(String);

    fn session_binding(&self) -> Option<SessionBinding> {
        self.session.binding()
    }

    fn bind_session(
        &mut self,
        binding: SessionBinding,
    ) -> Result<(), symbiote_runtime::WorkerSessionError> {
        self.session
            .bind_or_verify(binding)
            .map_err(symbiote_runtime::WorkerSessionError::AlreadyBound)
    }
}

struct FailOnJobSucceededStore<S> {
    inner: S,
    fail_once: bool,
}

impl<S: EventLogStore> EventLogStore for FailOnJobSucceededStore<S> {
    fn load_snapshot(&self) -> Result<EventLogSnapshot, StoreError> {
        self.inner.load_snapshot()
    }

    fn persist_accepted(
        &mut self,
        event: &symbiote_event_log::Accepted<Fact>,
    ) -> Result<(), StoreError> {
        self.persist_accepted_with_metadata(
            event,
            &symbiote_runtime::AcceptedReportMetadata::default(),
        )
    }

    fn persist_accepted_with_metadata(
        &mut self,
        event: &symbiote_event_log::Accepted<Fact>,
        metadata: &symbiote_runtime::AcceptedReportMetadata,
    ) -> Result<(), StoreError> {
        if self.fail_once && matches!(event.payload(), Fact::JobSucceeded { .. }) {
            self.fail_once = false;
            return Err(StoreError::Io {
                op: symbiote_runtime::StoreIoOp::WriteFile,
                kind: symbiote_runtime::StoreIoErrorKind::Interrupted,
            });
        }
        self.inner.persist_accepted_with_metadata(event, metadata)
    }

    fn accepted_report_metadata(
        &self,
        event_id: EventId,
    ) -> Option<symbiote_runtime::AcceptedReportMetadata> {
        self.inner.accepted_report_metadata(event_id)
    }

    fn persist_rejected(&mut self, id: EventId, reason: &str) -> Result<(), StoreError> {
        self.inner.persist_rejected(id, reason)
    }

    fn persist_rejected_with_cursor(
        &mut self,
        id: EventId,
        reason: &str,
        cursor: Option<(JobId, symbiote_runtime::JobReportCursor)>,
    ) -> Result<(), StoreError> {
        self.inner.persist_rejected_with_cursor(id, reason, cursor)
    }

    fn persist_job_report_cursor(
        &mut self,
        job: JobId,
        cursor: symbiote_runtime::JobReportCursor,
    ) -> Result<(), StoreError> {
        self.inner.persist_job_report_cursor(job, cursor)
    }

    fn job_report_cursors(
        &self,
    ) -> std::collections::BTreeMap<JobId, symbiote_runtime::JobReportCursor> {
        self.inner.job_report_cursors()
    }
}

/// Bound to `spec/features/runtime.feature` (`@RT-18`).
#[test]
fn rt_18_failed_terminal_report_append_recovers_via_durable_ack_or_marks_unowned_in_doubt() {
    let checked = (|| -> Option<()> {
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let tag = GuardTag::const_new::<1>();
        let j1 = JobId::const_new::<1>();

        // Part 1: Durable-ack worker retains unacknowledged JobSucceeded across StoreError + crash.
        let mut before = Coordinator::new(
            FailOnJobSucceededStore { inner: InMemoryEventLogStore::new(), fail_once: true },
            InMemoryPatternCatalog::new(),
            DurableAckWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            ContextStore::new(),
        );
        before
            .start_session(SessionId::const_new::<18>(), wf.clone(), Context::empty(), tag)
            .ok()?;
        assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        before.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
        before.worker_mut().reports.push_back(WorkerReport::Succeeded {
            job: j1,
            outcome: tag,
            context_delta: vec!["durable-result".to_owned()],
            expansion: None,
        });
        assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert!(matches!(before.tick(), Err(RuntimeError::Store(_))));
        assert_eq!(before.view().job(j1).map(JobRecord::phase), Some(JobPhase::Running));
        assert_eq!(before.worker().acked_jobs, vec![j1]);

        let durable_store = before.store().inner.clone();
        let retained_worker = before.worker().clone();
        let durable_contexts = before.contexts().clone();
        drop(before);

        let mut recovered_durable = Coordinator::recover(
            durable_store.clone(),
            InMemoryPatternCatalog::new(),
            retained_worker,
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            durable_contexts.clone(),
        )
        .ok()?;
        assert_eq!(recovered_durable.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(recovered_durable.worker().acked_jobs, vec![j1, j1]);
        assert_eq!(recovered_durable.tick().map(|o| o.kind()), Ok(TickKind::Completed));
        assert!(recovered_durable.view().is_root_exited());

        // Part 2: Non-retaining worker reporting Unknown transitions orphaned Running -> InDoubt.
        let mut recovered_unowned = Coordinator::recover(
            durable_store,
            InMemoryPatternCatalog::new(),
            ScriptedWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            durable_contexts,
        )
        .ok()?;
        let marked = recovered_unowned.tick().ok()?;
        assert!(matches!(
            marked,
            TickOutcome::Progressed(ref acc)
                if matches!(acc.payload(), Fact::JobInDoubt { job, .. } if *job == j1)
        ));
        assert_eq!(recovered_unowned.view().job(j1).map(JobRecord::phase), Some(JobPhase::InDoubt));

        let evidence = RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<18>());
        recovered_unowned
            .worker_mut()
            .reports
            .push_back(WorkerReport::RetryEvidence { job: j1, evidence });
        let evidence_id = match recovered_unowned.tick().ok()? {
            TickOutcome::Progressed(acc) => acc.id(),
            _ => return None,
        };
        assert!(recovered_unowned.retry_job(j1, evidence_id).is_ok());
        assert_eq!(recovered_unowned.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        let j2 = JobId::const_new::<2>();
        recovered_unowned.worker_mut().reports.push_back(WorkerReport::Started { job: j2 });
        recovered_unowned.worker_mut().reports.push_back(WorkerReport::Succeeded {
            job: j2,
            outcome: tag,
            context_delta: vec!["retried-result".to_owned()],
            expansion: None,
        });
        assert_eq!(recovered_unowned.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(recovered_unowned.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(recovered_unowned.tick().map(|o| o.kind()), Ok(TickKind::Completed));
        assert_eq!(
            ExecutionState::replay(recovered_unowned.store().accepted()).map(|st| st
                .view()
                .event_log()
                .accepted()
                .to_vec()),
            Ok(recovered_unowned.view().event_log().accepted().to_vec())
        );
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

/// Bound to `spec/features/runtime.feature` (`@RT-19`).
#[test]
fn rt_19_mark_in_doubt_guards_pending_report_and_worker_owned_jobs() {
    let checked = (|| -> Option<()> {
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let tag = GuardTag::const_new::<1>();
        let j1 = JobId::const_new::<1>();

        // Part 1: Buffered pending_report after StoreError blocks mark_in_doubt and completes.
        let mut buffered = Coordinator::new(
            FailOnJobSucceededStore { inner: InMemoryEventLogStore::new(), fail_once: true },
            InMemoryPatternCatalog::new(),
            ScriptedWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            ContextStore::new(),
        );
        buffered
            .start_session(SessionId::const_new::<30>(), wf.clone(), Context::empty(), tag)
            .ok()?;
        assert_eq!(buffered.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(buffered.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        buffered.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
        assert_eq!(buffered.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        buffered.worker_mut().reports.push_back(WorkerReport::Succeeded {
            job: j1,
            outcome: tag,
            context_delta: vec!["buffered-ok".to_owned()],
            expansion: None,
        });
        assert!(matches!(buffered.tick(), Err(RuntimeError::Store(_))));
        assert_eq!(buffered.mark_in_doubt(j1), Err(RuntimeError::PendingWorkerReport(j1)));
        assert_eq!(buffered.view().job(j1).map(JobRecord::phase), Some(JobPhase::Running));
        assert_eq!(buffered.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(buffered.tick().map(|o| o.kind()), Ok(TickKind::Completed));
        assert_eq!(
            ExecutionState::replay(buffered.store().inner.accepted()).map(|st| st
                .view()
                .event_log()
                .accepted()
                .to_vec()),
            Ok(buffered.view().event_log().accepted().to_vec())
        );

        // Part 2: WorkerJobOwnership::Owned blocks mark_in_doubt and delivers JobSucceeded cleanly.
        let mut owned = Coordinator::new(
            InMemoryEventLogStore::new(),
            InMemoryPatternCatalog::new(),
            DurableAckWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            ContextStore::new(),
        );
        owned.start_session(SessionId::const_new::<31>(), wf, Context::empty(), tag).ok()?;
        assert_eq!(owned.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(owned.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        owned.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
        assert_eq!(owned.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        owned.worker_mut().reports.push_back(WorkerReport::Succeeded {
            job: j1,
            outcome: tag,
            context_delta: vec!["owned-ok".to_owned()],
            expansion: None,
        });
        assert_eq!(owned.mark_in_doubt(j1), Err(RuntimeError::WorkerStillOwnsJob(j1)));
        assert_eq!(owned.view().job(j1).map(JobRecord::phase), Some(JobPhase::Running));
        assert_eq!(owned.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(owned.tick().map(|o| o.kind()), Ok(TickKind::Completed));
        assert_eq!(
            ExecutionState::replay(owned.store().accepted()).map(|st| st
                .view()
                .event_log()
                .accepted()
                .to_vec()),
            Ok(owned.view().event_log().accepted().to_vec())
        );
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

/// Bound to `spec/features/runtime.feature` (`@RT-19`).
#[test]
fn rt_19_owned_in_doubt_job_rejects_retry_evidence_and_retry_job() {
    struct OwnershipTrackingWorker {
        dispatched: Vec<JobId>,
        reports: VecDeque<WorkerReport<String>>,
        owned: Option<JobId>,
    }

    impl WorkerPort<String> for OwnershipTrackingWorker {
        fn dispatch(&mut self, job: DispatchedJob<String>) -> Result<(), WorkerError> {
            self.dispatched.push(job.job_id);
            self.owned = Some(job.job_id);
            Ok(())
        }

        fn send_cancel(&mut self, _job: JobId, _signal: symbiote_runtime::CancelSignal) {}

        fn producer_provenance(
            &self,
            _job: &DispatchedJob<String>,
        ) -> symbiote_runtime::ProducerProvenance {
            symbiote_runtime::ProducerProvenance::Synthetic
        }

        fn poll_report(&mut self) -> Option<WorkerReport<String>> {
            self.reports.pop_front()
        }

        fn poll_durable_report(&mut self) -> Option<WorkerReport<String>> {
            self.poll_report()
        }

        fn acknowledge_report(&mut self, _job: JobId) {}

        fn unacknowledged_report(&self) -> Option<WorkerReport<String>> {
            None
        }

        fn job_ownership(&self, job: JobId) -> WorkerJobOwnership {
            if self.owned == Some(job) {
                WorkerJobOwnership::Owned
            } else {
                WorkerJobOwnership::Unknown
            }
        }

        fn session_binding(&self) -> Option<SessionBinding> {
            None
        }

        fn bind_session(
            &mut self,
            _binding: SessionBinding,
        ) -> Result<(), symbiote_runtime::WorkerSessionError> {
            Ok(())
        }

        impl_retaining_worker_tail!(String);
    }

    let checked = (|| -> Option<()> {
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let tag = GuardTag::const_new::<1>();
        let j1 = JobId::const_new::<1>();
        let evidence = RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<88>());

        let mut coord = Coordinator::new(
            InMemoryEventLogStore::new(),
            InMemoryPatternCatalog::new(),
            OwnershipTrackingWorker {
                dispatched: Vec::new(),
                reports: VecDeque::new(),
                owned: None,
            },
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
            ContextStore::new(),
        );
        coord.start_session(SessionId::const_new::<32>(), wf, Context::empty(), tag).ok()?;
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        coord.worker_mut().reports.push_back(WorkerReport::InDoubt { job: j1 });
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.view().job(j1).map(JobRecord::phase), Some(JobPhase::InDoubt));

        // While worker still owns j1, direct record_retry_evidence fails closed.
        assert_eq!(
            coord.record_retry_evidence(j1, evidence),
            Err(RuntimeError::WorkerStillOwnsJob(j1))
        );

        // Even with persisted RetryEvidence, retry_job fails closed and never dispatches a duplicate.
        coord.worker_mut().reports.push_back(WorkerReport::RetryEvidence { job: j1, evidence });
        let TickOutcome::Progressed(ev_acc) = coord.tick().ok()? else {
            return None;
        };
        assert_eq!(coord.retry_job(j1, ev_acc.id()), Err(RuntimeError::WorkerStillOwnsJob(j1)));
        assert_eq!(coord.worker().dispatched, vec![j1]);

        // Reconciling the still-owned job completes without duplicate execution.
        coord.worker_mut().reports.push_back(WorkerReport::Reconciled { job: j1 });
        coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
            job: j1,
            outcome: tag,
            context_delta: vec!["single-exec".to_owned()],
            expansion: None,
        });
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Completed));
        assert_eq!(coord.worker().dispatched, vec![j1]);

        let snapshot = coord.store().load_snapshot().ok()?;
        let replayed =
            ExecutionState::replay_with_contexts(&snapshot.accepted, coord.contexts()).ok()?;
        assert_eq!(replayed.view().job(j1).map(JobRecord::phase), Some(JobPhase::Succeeded));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

struct FailOnceOnJobRunningStore {
    inner: InMemoryEventLogStore,
    fail_once: bool,
}

impl EventLogStore for FailOnceOnJobRunningStore {
    fn load_snapshot(&self) -> Result<EventLogSnapshot, StoreError> {
        self.inner.load_snapshot()
    }

    fn persist_accepted(
        &mut self,
        event: &symbiote_event_log::Accepted<Fact>,
    ) -> Result<(), StoreError> {
        self.persist_accepted_with_metadata(
            event,
            &symbiote_runtime::AcceptedReportMetadata::default(),
        )
    }

    fn persist_accepted_with_metadata(
        &mut self,
        event: &symbiote_event_log::Accepted<Fact>,
        metadata: &symbiote_runtime::AcceptedReportMetadata,
    ) -> Result<(), StoreError> {
        if self.fail_once && matches!(event.payload(), Fact::JobRunning { .. }) {
            self.fail_once = false;
            return Err(StoreError::Io {
                op: symbiote_runtime::StoreIoOp::WriteFile,
                kind: symbiote_runtime::StoreIoErrorKind::Interrupted,
            });
        }
        self.inner.persist_accepted_with_metadata(event, metadata)
    }

    fn accepted_report_metadata(
        &self,
        event_id: EventId,
    ) -> Option<symbiote_runtime::AcceptedReportMetadata> {
        self.inner.accepted_report_metadata(event_id)
    }

    fn persist_rejected(&mut self, id: EventId, reason: &str) -> Result<(), StoreError> {
        self.inner.persist_rejected(id, reason)
    }

    fn persist_rejected_with_cursor(
        &mut self,
        id: EventId,
        reason: &str,
        cursor: Option<(JobId, symbiote_runtime::JobReportCursor)>,
    ) -> Result<(), StoreError> {
        self.inner.persist_rejected_with_cursor(id, reason, cursor)
    }

    fn persist_job_report_cursor(
        &mut self,
        job: JobId,
        cursor: symbiote_runtime::JobReportCursor,
    ) -> Result<(), StoreError> {
        self.inner.persist_job_report_cursor(job, cursor)
    }

    fn job_report_cursors(
        &self,
    ) -> std::collections::BTreeMap<JobId, symbiote_runtime::JobReportCursor> {
        self.inner.job_report_cursors()
    }
}

struct FailOnceOnRejectStore {
    inner: InMemoryEventLogStore,
    fail_once: bool,
}

impl EventLogStore for FailOnceOnRejectStore {
    fn load_snapshot(&self) -> Result<EventLogSnapshot, StoreError> {
        self.inner.load_snapshot()
    }

    fn persist_accepted(
        &mut self,
        event: &symbiote_event_log::Accepted<Fact>,
    ) -> Result<(), StoreError> {
        self.inner.persist_accepted(event)
    }

    fn persist_accepted_with_metadata(
        &mut self,
        event: &symbiote_event_log::Accepted<Fact>,
        metadata: &symbiote_runtime::AcceptedReportMetadata,
    ) -> Result<(), StoreError> {
        self.inner.persist_accepted_with_metadata(event, metadata)
    }

    fn accepted_report_metadata(
        &self,
        event_id: EventId,
    ) -> Option<symbiote_runtime::AcceptedReportMetadata> {
        self.inner.accepted_report_metadata(event_id)
    }

    fn persist_rejected(&mut self, id: EventId, reason: &str) -> Result<(), StoreError> {
        self.persist_rejected_with_cursor(id, reason, None)
    }

    fn persist_rejected_with_cursor(
        &mut self,
        id: EventId,
        reason: &str,
        cursor: Option<(JobId, symbiote_runtime::JobReportCursor)>,
    ) -> Result<(), StoreError> {
        if self.fail_once {
            self.fail_once = false;
            return Err(StoreError::Io {
                op: symbiote_runtime::StoreIoOp::WriteFile,
                kind: symbiote_runtime::StoreIoErrorKind::Interrupted,
            });
        }
        self.inner.persist_rejected_with_cursor(id, reason, cursor)
    }

    fn persist_job_report_cursor(
        &mut self,
        job: JobId,
        cursor: symbiote_runtime::JobReportCursor,
    ) -> Result<(), StoreError> {
        self.inner.persist_job_report_cursor(job, cursor)
    }

    fn job_report_cursors(
        &self,
    ) -> std::collections::BTreeMap<JobId, symbiote_runtime::JobReportCursor> {
        self.inner.job_report_cursors()
    }
}

/// Bound to `spec/features/runtime.feature` (`@RT-19`).
#[test]
fn rt_19_direct_commands_guard_buffered_pending_report() {
    let checked = (|| -> Option<()> {
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let tag = GuardTag::const_new::<1>();
        let j1 = JobId::const_new::<1>();

        // 1. record_retry_evidence and retry_job both block while WorkerReport::Reconciled awaits flush.
        let mut retrying = Coordinator::new(
            FailOnceOnJobRunningStore { inner: InMemoryEventLogStore::new(), fail_once: true },
            InMemoryPatternCatalog::new(),
            ScriptedWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            ContextStore::new(),
        );
        retrying
            .start_session(SessionId::const_new::<35>(), wf.clone(), Context::empty(), tag)
            .ok()?;
        assert_eq!(retrying.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(retrying.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        retrying.mark_in_doubt(j1).ok()?;
        let evidence = RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<19>());
        let ev_acc = retrying.record_retry_evidence(j1, evidence).ok()?;
        retrying.worker_mut().reports.push_back(WorkerReport::Reconciled { job: j1 });
        retrying.worker_mut().reports.push_back(WorkerReport::Succeeded {
            job: j1,
            outcome: tag,
            context_delta: vec!["reconciled-ok".to_owned()],
            expansion: None,
        });
        assert!(matches!(retrying.tick(), Err(RuntimeError::Store(_))));
        assert_eq!(
            retrying.record_retry_evidence(j1, evidence),
            Err(RuntimeError::PendingWorkerReport(j1))
        );
        assert_eq!(retrying.retry_job(j1, ev_acc.id()), Err(RuntimeError::PendingWorkerReport(j1)));
        assert_eq!(retrying.view().job(j1).map(JobRecord::phase), Some(JobPhase::InDoubt));
        assert_eq!(retrying.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(retrying.view().job(j1).map(JobRecord::phase), Some(JobPhase::Running));
        assert_eq!(retrying.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(retrying.tick().map(|o| o.kind()), Ok(TickKind::Completed));

        // 2. request_cancel blocks while premature CancelAcknowledged refusal awaits flush.
        let mut cancelling = Coordinator::new(
            FailOnceOnRejectStore { inner: InMemoryEventLogStore::new(), fail_once: true },
            InMemoryPatternCatalog::new(),
            ScriptedWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            ContextStore::new(),
        );
        cancelling.start_session(SessionId::const_new::<36>(), wf, Context::empty(), tag).ok()?;
        assert_eq!(cancelling.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(cancelling.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        cancelling.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
        assert_eq!(cancelling.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        let bogus_ev = symbiote_event_log::EventId::try_new(9, 1).ok()?;
        cancelling
            .worker_mut()
            .reports
            .push_back(WorkerReport::CancelAcknowledged { job: j1, cancel_event: bogus_ev });
        assert!(matches!(cancelling.tick(), Err(RuntimeError::Store(_))));
        assert_eq!(cancelling.request_cancel(j1), Err(RuntimeError::PendingWorkerReport(j1)));
        assert_eq!(cancelling.worker().cancelled, Vec::new());
        assert_eq!(cancelling.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));
        assert!(cancelling.request_cancel(j1).is_ok());
        assert_eq!(cancelling.worker().cancelled, vec![j1]);
        cancelling.worker_mut().reports.push_back(WorkerReport::Succeeded {
            job: j1,
            outcome: tag,
            context_delta: vec!["race-won".to_owned()],
            expansion: None,
        });
        assert_eq!(cancelling.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(cancelling.tick().map(|o| o.kind()), Ok(TickKind::Completed));
        assert_eq!(cancelling.view().job(j1).map(JobRecord::phase), Some(JobPhase::Succeeded));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

/// Bound to `spec/features/runtime.feature` (`@RT-19`).
#[test]
fn rt_19_recovered_cancel_ack_refusal_blocks_direct_commands_before_first_tick() {
    let checked = (|| -> Option<()> {
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let tag = GuardTag::const_new::<1>();
        let j1 = JobId::const_new::<1>();
        let evidence = RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<19>());

        // Crash after premature CancelAcknowledged refusal fails to persist, then recover
        // with retained DurableAckWorker: direct commands before first recovered tick must
        // fail closed with PendingWorkerReport so request_cancel cannot overtake the refusal.
        let mut before_cancel = Coordinator::new(
            FailOnceOnRejectStore { inner: InMemoryEventLogStore::new(), fail_once: true },
            InMemoryPatternCatalog::new(),
            DurableAckWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            ContextStore::new(),
        );
        before_cancel
            .start_session(SessionId::const_new::<38>(), wf, Context::empty(), tag)
            .ok()?;
        assert_eq!(before_cancel.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(before_cancel.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        before_cancel.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
        assert_eq!(before_cancel.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        let bogus_ev = symbiote_event_log::EventId::try_new(9, 1).ok()?;
        before_cancel
            .worker_mut()
            .reports
            .push_back(WorkerReport::CancelAcknowledged { job: j1, cancel_event: bogus_ev });
        assert!(matches!(before_cancel.tick(), Err(RuntimeError::Store(_))));

        let store_c = before_cancel.store().inner.clone();
        let worker_c = before_cancel.worker().clone();
        let ctx_c = before_cancel.contexts().clone();
        drop(before_cancel);

        let mut rec_cancel = Coordinator::recover(
            store_c,
            InMemoryPatternCatalog::new(),
            worker_c,
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            ctx_c,
        )
        .ok()?;
        assert_eq!(rec_cancel.request_cancel(j1), Err(RuntimeError::PendingWorkerReport(j1)));
        assert_eq!(rec_cancel.mark_in_doubt(j1), Err(RuntimeError::PendingWorkerReport(j1)));
        assert_eq!(
            rec_cancel.record_retry_evidence(j1, evidence),
            Err(RuntimeError::PendingWorkerReport(j1))
        );
        assert_eq!(
            rec_cancel.retry_job(j1, EventId::try_new(1, 1).ok()?),
            Err(RuntimeError::PendingWorkerReport(j1))
        );
        assert_eq!(rec_cancel.worker().cancelled, Vec::new());

        assert_eq!(rec_cancel.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));
        assert!(rec_cancel.request_cancel(j1).is_ok());
        rec_cancel.worker_mut().reports.push_back(WorkerReport::Succeeded {
            job: j1,
            outcome: tag,
            context_delta: vec!["recovered-race-won".to_owned()],
            expansion: None,
        });
        assert_eq!(rec_cancel.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(rec_cancel.tick().map(|o| o.kind()), Ok(TickKind::Completed));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

/// Bound to `spec/features/runtime.feature` (`@RT-19`).
#[test]
fn rt_19_recovered_reconciled_report_blocks_retry_commands_before_first_tick() {
    let checked = (|| -> Option<()> {
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let tag = GuardTag::const_new::<1>();
        let j1 = JobId::const_new::<1>();
        let evidence = RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<19>());

        // Crash after Reconciled fails to persist on InDoubt job, then recover with retained
        // DurableAckWorker: retry_job and record_retry_evidence before first recovered tick
        // must fail closed with PendingWorkerReport so reconciliation completes.
        let mut before_retry = Coordinator::new(
            FailOnceOnJobRunningStore { inner: InMemoryEventLogStore::new(), fail_once: true },
            InMemoryPatternCatalog::new(),
            DurableAckWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            ContextStore::new(),
        );
        before_retry.start_session(SessionId::const_new::<39>(), wf, Context::empty(), tag).ok()?;
        assert_eq!(before_retry.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(before_retry.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        before_retry.mark_in_doubt(j1).ok()?;
        let ev_acc = before_retry.record_retry_evidence(j1, evidence).ok()?;
        before_retry.worker_mut().reports.push_back(WorkerReport::Reconciled { job: j1 });
        before_retry.worker_mut().reports.push_back(WorkerReport::Succeeded {
            job: j1,
            outcome: tag,
            context_delta: vec!["recovered-reconciled-ok".to_owned()],
            expansion: None,
        });
        assert!(matches!(before_retry.tick(), Err(RuntimeError::Store(_))));

        let store_r = before_retry.store().inner.clone();
        let worker_r = before_retry.worker().clone();
        let ctx_r = before_retry.contexts().clone();
        drop(before_retry);

        let mut rec_retry = Coordinator::recover(
            store_r,
            InMemoryPatternCatalog::new(),
            worker_r,
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            ctx_r,
        )
        .ok()?;
        assert_eq!(
            rec_retry.record_retry_evidence(j1, evidence),
            Err(RuntimeError::PendingWorkerReport(j1))
        );
        assert_eq!(
            rec_retry.retry_job(j1, ev_acc.id()),
            Err(RuntimeError::PendingWorkerReport(j1))
        );
        assert_eq!(rec_retry.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(rec_retry.view().job(j1).map(JobRecord::phase), Some(JobPhase::Running));
        assert_eq!(rec_retry.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(rec_retry.tick().map(|o| o.kind()), Ok(TickKind::Completed));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

/// Bound to `spec/features/runtime.feature` (`@RT-20`).
#[test]
fn rt_20_recovered_unowned_cancel_observed_finalizes_to_cancelled_without_in_doubt() {
    let checked = (|| -> Option<()> {
        let wf = fan_out_join(
            CapabilityId::const_new::<1>(),
            vec![CapabilityId::const_new::<2>(), CapabilityId::const_new::<3>()],
            CapabilityId::const_new::<4>(),
        )
        .ok()?;
        let tag = GuardTag::const_new::<1>();
        let j1 = JobId::const_new::<1>();
        let j2 = JobId::const_new::<2>();
        let j3 = JobId::const_new::<3>();

        // 1. Run fork j1 to Succeeded so parallel branches j2 and j3 are created at capacity 1.
        //    Move j2 into CancelObserved and crash before JobCancelled persists.
        let mut before = new_coordinator(InMemoryPatternCatalog::new(), 1);
        before.start_session(SessionId::const_new::<32>(), wf, Context::empty(), tag).ok()?;
        tick_progressed(&mut before, 2);
        before.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
        before.worker_mut().reports.push_back(WorkerReport::Succeeded {
            job: j1,
            outcome: tag,
            context_delta: Vec::new(),
            expansion: None,
        });
        tick_progressed(&mut before, 5);
        assert_eq!(before.view().job(j2).map(JobRecord::phase), Some(JobPhase::Submitted));
        assert_eq!(before.view().job(j3).map(JobRecord::phase), Some(JobPhase::Created));
        before.worker_mut().reports.push_back(WorkerReport::Started { job: j2 });
        tick_progressed(&mut before, 1);
        let cancel_event = before.request_cancel(j2).ok()?.id();
        before
            .worker_mut()
            .reports
            .push_back(WorkerReport::CancelAcknowledged { job: j2, cancel_event });
        tick_progressed(&mut before, 1);
        assert_eq!(before.view().job(j2).map(JobRecord::phase), Some(JobPhase::CancelObserved));

        // 2. Recover with WorkerJobOwnership::Owned -> delivers worker's TimedOut failure.
        let mut owned_worker = DurableAckWorker::default();
        owned_worker
            .reports
            .push_back(WorkerReport::Failed { job: j2, reason: FailureKind::TimedOut });
        let mut owned_after = Coordinator::recover(
            before.store().clone(),
            InMemoryPatternCatalog::new(),
            owned_worker,
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            before.contexts().clone(),
        )
        .ok()?;
        let timed_out = owned_after.tick().ok()?;
        assert!(matches!(
            timed_out,
            TickOutcome::Progressed(ref acc)
                if matches!(
                    acc.payload(),
                    Fact::JobFailed { job, reason: FailureKind::TimedOut, .. } if *job == j2
                )
        ));

        // 3. Recover with WorkerJobOwnership::Unknown -> emits Fact::JobCancelled directly
        //    without entering InDoubt, releases capacity 1, and lets queued sibling j3 submit.
        let mut orphan_after = Coordinator::recover(
            before.store().clone(),
            InMemoryPatternCatalog::new(),
            ScriptedWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            before.contexts().clone(),
        )
        .ok()?;
        let cancelled = orphan_after.tick().ok()?;
        assert!(matches!(
            cancelled,
            TickOutcome::Progressed(ref acc)
                if matches!(acc.payload(), Fact::JobCancelled { job, .. } if *job == j2)
        ));
        assert_eq!(orphan_after.view().job(j2).map(JobRecord::phase), Some(JobPhase::Cancelled));
        assert_eq!(orphan_after.view().admission_count(), 0);
        assert!(
            !orphan_after
                .view()
                .event_log()
                .accepted()
                .iter()
                .any(|acc| matches!(acc.payload(), Fact::JobInDoubt { .. }))
        );
        tick_progressed(&mut orphan_after, 1);
        assert_eq!(orphan_after.view().job(j3).map(JobRecord::phase), Some(JobPhase::Submitted));
        assert_eq!(
            ExecutionState::replay(orphan_after.store().accepted()).map(|st| st
                .view()
                .event_log()
                .accepted()
                .to_vec()),
            Ok(orphan_after.view().event_log().accepted().to_vec())
        );
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

/// Bound to `spec/features/runtime.feature` (`@RT-20`).
#[test]
fn rt_20_direct_record_retry_evidence_and_retry_job_completes_recovered_in_doubt_session() {
    let checked = (|| -> Option<()> {
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let init_ctx = Context::try_new(vec!["goal".to_owned()]).ok()?;
        let tag = GuardTag::const_new::<1>();
        let j1 = JobId::const_new::<1>();
        let j2 = JobId::const_new::<2>();

        let mut before = new_coordinator(InMemoryPatternCatalog::new(), 1);
        before.start_session(SessionId::const_new::<33>(), wf, init_ctx, tag).ok()?;
        tick_progressed(&mut before, 2);
        before.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
        tick_progressed(&mut before, 1);
        assert_eq!(before.view().job(j1).map(JobRecord::phase), Some(JobPhase::Running));

        // Crash and recover with an empty unowned worker.
        let mut after = Coordinator::recover(
            before.store().clone(),
            InMemoryPatternCatalog::new(),
            ScriptedWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            before.contexts().clone(),
        )
        .ok()?;
        let marked = after.tick().ok()?;
        assert!(matches!(
            marked,
            TickOutcome::Progressed(ref acc)
                if matches!(acc.payload(), Fact::JobInDoubt { job, .. } if *job == j1)
        ));

        // Production callers supply RetrySafetyEvidence directly via Coordinator::record_retry_evidence.
        let evidence = RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<20>());
        let recorded = after.record_retry_evidence(j1, evidence).ok()?;
        assert!(matches!(
            recorded.payload(),
            Fact::RetryEvidenceRecorded { job, evidence: ev, .. }
                if *job == j1 && *ev == evidence
        ));
        after.retry_job(j1, recorded.id()).ok()?;
        tick_progressed(&mut after, 1);
        after.worker_mut().reports.push_back(WorkerReport::Started { job: j2 });
        after.worker_mut().reports.push_back(WorkerReport::Succeeded {
            job: j2,
            outcome: tag,
            context_delta: vec!["direct-evidence-ok".to_owned()],
            expansion: None,
        });
        tick_progressed(&mut after, 2);
        let items = match after.tick().ok()? {
            TickOutcome::Completed(toks) => {
                after.contexts().get(*toks.first()?.data())?.items().to_vec()
            }
            _ => return None,
        };
        assert_eq!(items, vec!["goal".to_owned(), "direct-evidence-ok".to_owned()]);
        assert_eq!(
            ExecutionState::replay(after.store().accepted()).map(|st| st
                .view()
                .event_log()
                .accepted()
                .to_vec()),
            Ok(after.view().event_log().accepted().to_vec())
        );
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[derive(Debug, Default, Clone)]
struct QueuedCancelRetainingWorker {
    session: WorkerSessionSlot,
    pending_jobs: VecDeque<JobId>,
    reports: VecDeque<WorkerReport<String>>,
    unacked: Option<WorkerReport<String>>,
    cancelled: std::collections::BTreeMap<JobId, symbiote_runtime::CancelSignal>,
    executed: Vec<JobId>,
}

impl WorkerPort<String> for QueuedCancelRetainingWorker {
    fn dispatch(&mut self, job: DispatchedJob<String>) -> Result<(), WorkerError> {
        self.reports.push_back(WorkerReport::Started { job: job.job_id });
        self.pending_jobs.push_back(job.job_id);
        Ok(())
    }

    fn send_cancel(&mut self, job: JobId, signal: symbiote_runtime::CancelSignal) {
        let _ = self.cancelled.insert(job, signal);
    }

    fn producer_provenance(
        &self,
        _job: &DispatchedJob<String>,
    ) -> symbiote_runtime::ProducerProvenance {
        symbiote_runtime::ProducerProvenance::Synthetic
    }

    fn poll_report(&mut self) -> Option<WorkerReport<String>> {
        if let Some(report) = self.unacked.take() {
            return Some(report);
        }
        if let Some(report) = self.reports.pop_front() {
            return Some(report);
        }
        let job = self.pending_jobs.pop_front()?;
        if let Some(signal) = self.cancelled.remove(&job) {
            return match signal {
                symbiote_runtime::CancelSignal::Requested(cancel_event) => {
                    self.reports
                        .push_back(WorkerReport::Failed { job, reason: FailureKind::Cancelled });
                    Some(WorkerReport::CancelAcknowledged { job, cancel_event })
                }
                symbiote_runtime::CancelSignal::Interrupted => Some(WorkerReport::InDoubt { job }),
                symbiote_runtime::CancelSignal::FenceRetired => {
                    Some(WorkerReport::Failed { job, reason: FailureKind::Cancelled })
                }
            };
        }
        self.executed.push(job);
        Some(WorkerReport::Succeeded {
            job,
            outcome: GuardTag::const_new::<1>(),
            context_delta: vec!["ran".to_owned()],
            expansion: None,
        })
    }

    fn poll_durable_report(&mut self) -> Option<WorkerReport<String>> {
        if let Some(report) = self.unacked.as_ref() {
            return Some(report.clone());
        }
        let next = self.poll_report()?;
        self.unacked = Some(next.clone());
        Some(next)
    }

    fn acknowledge_report(&mut self, job: JobId) {
        if self.unacked.as_ref().is_some_and(|r| r.job_id() == job) {
            self.unacked = None;
        }
    }

    fn unacknowledged_report(&self) -> Option<WorkerReport<String>> {
        self.unacked.clone()
    }

    fn job_ownership(&self, job: JobId) -> WorkerJobOwnership {
        if self.unacked.as_ref().is_some_and(|r| r.job_id() == job)
            || self.reports.iter().any(|r| r.job_id() == job)
            || self.pending_jobs.contains(&job)
        {
            WorkerJobOwnership::Owned
        } else {
            WorkerJobOwnership::Unknown
        }
    }

    impl_retaining_worker_tail!(String);

    fn session_binding(&self) -> Option<SessionBinding> {
        self.session.binding()
    }

    fn bind_session(
        &mut self,
        binding: SessionBinding,
    ) -> Result<(), symbiote_runtime::WorkerSessionError> {
        self.session
            .bind_or_verify(binding)
            .map_err(symbiote_runtime::WorkerSessionError::AlreadyBound)
    }
}

/// Bound to `spec/features/runtime.feature` (`@RT-21`).
#[test]
fn rt_21_recover_redelivers_outstanding_cancel_and_preserves_buffered_success() {
    let checked = (|| -> Option<()> {
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let tag = GuardTag::const_new::<1>();
        let j1 = JobId::const_new::<1>();

        let mut before = Coordinator::new(
            InMemoryEventLogStore::new(),
            InMemoryPatternCatalog::new(),
            QueuedCancelRetainingWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            ContextStore::new(),
        );
        before.start_session(SessionId::const_new::<37>(), wf, Context::empty(), tag).ok()?;
        assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(before.view().job(j1).map(JobRecord::phase), Some(JobPhase::Running));

        let worker_before_cancel = before.worker().clone();
        let worker_before_cancel_for_swap = worker_before_cancel.clone();
        let mut worker_with_buffered_success = before.worker().clone();
        assert!(matches!(
            worker_with_buffered_success.poll_durable_report(),
            Some(WorkerReport::Succeeded { job, .. }) if job == j1
        ));

        before.request_cancel(j1).ok()?;
        let worker_after_cancel = before.worker().clone();

        // 1. Undelivered cut point: recover redelivers send_cancel before first poll -> Cancelled, 0 executions.
        let mut recovered_cut = Coordinator::recover(
            before.store().clone(),
            InMemoryPatternCatalog::new(),
            worker_before_cancel,
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            before.contexts().clone(),
        )
        .ok()?;
        assert_eq!(recovered_cut.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(recovered_cut.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(recovered_cut.view().job(j1).map(JobRecord::phase), Some(JobPhase::Cancelled));
        assert_eq!(recovered_cut.worker().executed, Vec::new());
        assert_eq!(recovered_cut.store().rejected_reasons(), &[]);

        // 2. Delivered cut point + repeated restarts remain idempotent -> Cancelled, 0 executions.
        let recovered_first = Coordinator::recover(
            before.store().clone(),
            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
            worker_after_cancel,
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            before.contexts().clone(),
        )
        .ok()?;
        let mut recovered_second = Coordinator::recover(
            before.store().clone(),
            InMemoryPatternCatalog::new(),
            recovered_first.worker().clone(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            before.contexts().clone(),
        )
        .ok()?;
        assert_eq!(recovered_second.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(recovered_second.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(
            recovered_second.view().job(j1).map(JobRecord::phase),
            Some(JobPhase::Cancelled)
        );
        assert_eq!(recovered_second.worker().executed, Vec::new());
        assert_eq!(recovered_second.store().rejected_reasons(), &[]);

        // 3. Buffered terminal Succeeded report is preserved across recovery cancel redelivery.
        let mut recovered_done = Coordinator::recover(
            before.store().clone(),
            InMemoryPatternCatalog::new(),
            worker_with_buffered_success,
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            before.contexts().clone(),
        )
        .ok()?;
        assert_eq!(recovered_done.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(recovered_done.tick().map(|o| o.kind()), Ok(TickKind::Completed));
        assert_eq!(recovered_done.view().job(j1).map(JobRecord::phase), Some(JobPhase::Succeeded));

        // 4. Swapping in a retained pre-cancel worker via worker_mut redelivers send_cancel
        //    at the start of tick before poll_durable_report can execute queued work.
        let mut swapped = before;
        let pre_cancel_clone = worker_before_cancel_for_swap.clone();
        *swapped.worker_mut() = pre_cancel_clone;
        assert_eq!(swapped.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(swapped.view().job(j1).map(JobRecord::phase), Some(JobPhase::CancelObserved));

        // 5. Swapping a pre-cancel worker back AFTER CancelObserved is persisted must still
        //    redeliver send_cancel before polling so queued work never executes.
        *swapped.worker_mut() = worker_before_cancel_for_swap;
        assert_eq!(swapped.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));
        assert_eq!(swapped.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(swapped.view().job(j1).map(JobRecord::phase), Some(JobPhase::Cancelled));
        assert_eq!(swapped.worker().executed, Vec::new());
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn resolve_in_doubt_cancelled_fences_pre_cancel_worker_and_fresh_session_cancel_observed_swap() {
    let checked = (|| -> Option<()> {
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let tag = GuardTag::const_new::<1>();
        let j1 = JobId::const_new::<1>();

        // 1. Exact Pass 36 #2 repro: retain pre-cancel worker -> request_cancel -> recover empty
        //    -> InDoubt -> resolve_in_doubt_cancelled -> swap retained worker back -> tick.
        let mut before = Coordinator::new(
            InMemoryEventLogStore::new(),
            InMemoryPatternCatalog::new(),
            QueuedCancelRetainingWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            ContextStore::new(),
        );
        before
            .start_session(SessionId::const_new::<38>(), wf.clone(), Context::empty(), tag)
            .ok()?;
        assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        let pre_cancel_worker = before.worker().clone();
        before.request_cancel(j1).ok()?;

        let mut recovered = Coordinator::recover(
            before.store().clone(),
            InMemoryPatternCatalog::new(),
            QueuedCancelRetainingWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            before.contexts().clone(),
        )
        .ok()?;
        assert_eq!(recovered.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(recovered.view().job(j1).map(JobRecord::phase), Some(JobPhase::InDoubt));
        recovered.resolve_in_doubt_cancelled(j1).ok()?;
        assert_eq!(recovered.view().job(j1).map(JobRecord::phase), Some(JobPhase::Cancelled));

        *recovered.worker_mut() = pre_cancel_worker;
        assert_eq!(recovered.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));
        assert_eq!(recovered.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));
        assert_eq!(recovered.worker().executed, Vec::new());

        // 2. Fresh session: swapping to an empty worker immediately after CancelObserved
        //    reconciles the unowned job to Cancelled instead of remaining Blocked indefinitely.
        let mut fresh = Coordinator::new(
            InMemoryEventLogStore::new(),
            InMemoryPatternCatalog::new(),
            QueuedCancelRetainingWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            ContextStore::new(),
        );
        fresh.start_session(SessionId::const_new::<39>(), wf, Context::empty(), tag).ok()?;
        assert_eq!(fresh.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(fresh.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(fresh.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        fresh.request_cancel(j1).ok()?;
        assert_eq!(fresh.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(fresh.view().job(j1).map(JobRecord::phase), Some(JobPhase::CancelObserved));

        let empty_worker = QueuedCancelRetainingWorker {
            session: fresh.worker().session,
            ..QueuedCancelRetainingWorker::default()
        };
        *fresh.worker_mut() = empty_worker;
        assert_eq!(fresh.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(fresh.view().job(j1).map(JobRecord::phase), Some(JobPhase::Cancelled));
        assert_eq!(fresh.view().admission_count(), 0);
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn superseded_retried_job_fences_reattached_queued_worker() {
    let checked = (|| -> Option<()> {
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let tag = GuardTag::const_new::<1>();
        let j1 = JobId::const_new::<1>();
        let evidence = RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<88>());

        let mut before = Coordinator::new(
            InMemoryEventLogStore::new(),
            InMemoryPatternCatalog::new(),
            QueuedCancelRetainingWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            ContextStore::new(),
        );
        before.start_session(SessionId::const_new::<42>(), wf, Context::empty(), tag).ok()?;
        assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        let original_queued_worker = before.worker().clone();

        // Recover with an empty worker, mark j1 InDoubt, authorize retry, and create replacement.
        let mut recovered = Coordinator::recover(
            before.store().clone(),
            InMemoryPatternCatalog::new(),
            QueuedCancelRetainingWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            before.contexts().clone(),
        )
        .ok()?;
        assert_eq!(recovered.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(recovered.view().job(j1).map(JobRecord::phase), Some(JobPhase::InDoubt));
        let ev = recovered.record_retry_evidence(j1, evidence).ok()?;
        recovered.retry_job(j1, ev.id()).ok()?;
        assert_eq!(recovered.view().job(j1).map(JobRecord::phase), Some(JobPhase::Retried));

        // Reattaching the original queued worker MUST fence superseded j1 with FenceRetired
        // (suppressing any spurious CancelAcknowledged) before polling!
        *recovered.worker_mut() = original_queued_worker;
        assert_eq!(recovered.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));
        assert_eq!(recovered.worker().executed, Vec::new());
        // With j1 cleanly fenced, the next tick immediately dispatches replacement job j2.
        assert_eq!(recovered.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(recovered.worker().executed, Vec::new());
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn failed_after_cancel_observed_fences_reattached_queued_worker() {
    let checked = (|| -> Option<()> {
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let tag = GuardTag::const_new::<1>();
        let j1 = JobId::const_new::<1>();

        let mut coord = Coordinator::new(
            InMemoryEventLogStore::new(),
            InMemoryPatternCatalog::new(),
            QueuedCancelRetainingWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            ContextStore::new(),
        );
        coord.start_session(SessionId::const_new::<41>(), wf, Context::empty(), tag).ok()?;
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        let pre_cancel_worker = coord.worker().clone();

        coord.request_cancel(j1).ok()?;
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.view().job(j1).map(JobRecord::phase), Some(JobPhase::CancelObserved));
        // Replace queued FailureKind::Cancelled with FailureKind::TimedOut (legal from CancelObserved).
        coord.worker_mut().reports.clear();
        coord
            .worker_mut()
            .reports
            .push_back(WorkerReport::Failed { job: j1, reason: FailureKind::TimedOut });
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.view().job(j1).map(JobRecord::phase), Some(JobPhase::Failed));

        // Reattaching the pre-cancel queued worker MUST fence j1 before polling so it never executes.
        *coord.worker_mut() = pre_cancel_worker;
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));
        assert_eq!(coord.worker().executed, Vec::new());
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn buffered_cancel_ack_committed_after_worker_swap_reconciles_orphan() {
    struct FailOnceOnCancelAckStore {
        inner: InMemoryEventLogStore,
        failed_once: bool,
    }

    impl EventLogStore for FailOnceOnCancelAckStore {
        fn load_snapshot(&self) -> Result<EventLogSnapshot, StoreError> {
            self.inner.load_snapshot()
        }

        fn persist_accepted(
            &mut self,
            event: &symbiote_event_log::Accepted<Fact>,
        ) -> Result<(), StoreError> {
            self.persist_accepted_with_metadata(
                event,
                &symbiote_runtime::AcceptedReportMetadata::default(),
            )
        }

        fn persist_accepted_with_metadata(
            &mut self,
            event: &symbiote_event_log::Accepted<Fact>,
            metadata: &symbiote_runtime::AcceptedReportMetadata,
        ) -> Result<(), StoreError> {
            if !self.failed_once && matches!(event.payload(), Fact::CancelAcknowledged { .. }) {
                self.failed_once = true;
                return Err(StoreError::Io {
                    op: symbiote_runtime::StoreIoOp::WriteFile,
                    kind: symbiote_runtime::StoreIoErrorKind::Interrupted,
                });
            }
            self.inner.persist_accepted_with_metadata(event, metadata)
        }

        fn accepted_report_metadata(
            &self,
            event_id: EventId,
        ) -> Option<symbiote_runtime::AcceptedReportMetadata> {
            self.inner.accepted_report_metadata(event_id)
        }

        fn persist_rejected(&mut self, id: EventId, reason: &str) -> Result<(), StoreError> {
            self.inner.persist_rejected(id, reason)
        }

        fn persist_rejected_with_cursor(
            &mut self,
            id: EventId,
            reason: &str,
            cursor: Option<(JobId, symbiote_runtime::JobReportCursor)>,
        ) -> Result<(), StoreError> {
            self.inner.persist_rejected_with_cursor(id, reason, cursor)
        }

        fn persist_job_report_cursor(
            &mut self,
            job: JobId,
            cursor: symbiote_runtime::JobReportCursor,
        ) -> Result<(), StoreError> {
            self.inner.persist_job_report_cursor(job, cursor)
        }

        fn job_report_cursors(
            &self,
        ) -> std::collections::BTreeMap<JobId, symbiote_runtime::JobReportCursor> {
            self.inner.job_report_cursors()
        }
    }

    let checked = (|| -> Option<()> {
        let tag = GuardTag::const_new::<1>();
        let j1 = JobId::const_new::<1>();
        let mut buffered = Coordinator::new(
            FailOnceOnCancelAckStore { inner: InMemoryEventLogStore::new(), failed_once: false },
            InMemoryPatternCatalog::new(),
            QueuedCancelRetainingWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            ContextStore::new(),
        );
        buffered
            .start_session(
                SessionId::const_new::<40>(),
                sequence(vec![CapabilityId::const_new::<1>()]).ok()?,
                Context::empty(),
                tag,
            )
            .ok()?;
        assert_eq!(buffered.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(buffered.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(buffered.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        buffered.request_cancel(j1).ok()?;
        assert!(matches!(buffered.tick(), Err(RuntimeError::Store(_))));
        assert_eq!(buffered.view().job(j1).map(JobRecord::phase), Some(JobPhase::Running));

        let empty_after_fail = QueuedCancelRetainingWorker {
            session: buffered.worker().session,
            ..QueuedCancelRetainingWorker::default()
        };
        *buffered.worker_mut() = empty_after_fail;
        assert_eq!(buffered.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(buffered.view().job(j1).map(JobRecord::phase), Some(JobPhase::CancelObserved));
        assert_eq!(buffered.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(buffered.view().job(j1).map(JobRecord::phase), Some(JobPhase::Cancelled));
        assert_eq!(buffered.view().admission_count(), 0);
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

/// Bound to `spec/features/runtime.feature` (`@RT-21`).
#[test]
fn rt_21_recover_acknowledges_already_persisted_cancel_ack_without_refusal() {
    let checked = (|| -> Option<()> {
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let tag = GuardTag::const_new::<1>();
        let j1 = JobId::const_new::<1>();

        // Crash between persisting CancelAcknowledged and calling worker.acknowledge_report:
        // recovery acknowledges the already-persisted CancelAcknowledged cleanly instead of
        // resubmitting it as a refusal against CancelObserved.
        let mut crash_window = Coordinator::new(
            InMemoryEventLogStore::new(),
            InMemoryPatternCatalog::new(),
            DurableAckWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            ContextStore::new(),
        );
        crash_window
            .start_session(SessionId::const_new::<370>(), wf, Context::empty(), tag)
            .ok()?;
        assert_eq!(crash_window.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(crash_window.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        crash_window.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
        assert_eq!(crash_window.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        let cancel_event = crash_window.request_cancel(j1).ok()?.id();
        crash_window
            .worker_mut()
            .reports
            .push_back(WorkerReport::CancelAcknowledged { job: j1, cancel_event });
        crash_window
            .worker_mut()
            .reports
            .push_back(WorkerReport::Failed { job: j1, reason: FailureKind::Cancelled });
        let mut pre_ack_worker = crash_window.worker().clone();
        assert_eq!(
            pre_ack_worker.poll_durable_report(),
            Some(WorkerReport::CancelAcknowledged { job: j1, cancel_event })
        );
        assert_eq!(crash_window.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(
            crash_window.view().job(j1).map(JobRecord::phase),
            Some(JobPhase::CancelObserved)
        );

        let mut recovered = Coordinator::recover(
            crash_window.store().clone(),
            InMemoryPatternCatalog::new(),
            pre_ack_worker,
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            crash_window.contexts().clone(),
        )
        .ok()?;
        assert_eq!(recovered.worker().unacknowledged_report(), None);
        assert_eq!(recovered.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(recovered.view().job(j1).map(JobRecord::phase), Some(JobPhase::Cancelled));
        assert_eq!(recovered.store().rejected_reasons(), &[]);
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

type DurableAckCoordinator = Coordinator<
    String,
    InMemoryEventLogStore,
    InMemoryPatternCatalog<CapabilityId, GuardTag>,
    DurableAckWorker,
    DeterministicEnv,
>;

fn make_running_durable_ack_session(
    session: SessionId,
    goal: &str,
) -> Option<DurableAckCoordinator> {
    let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
    let tag = GuardTag::const_new::<1>();
    let j1 = JobId::const_new::<1>();
    let mut coord = Coordinator::new(
        InMemoryEventLogStore::new(),
        InMemoryPatternCatalog::new(),
        DurableAckWorker::default(),
        DeterministicEnv::new(),
        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
        ContextStore::new(),
    );
    coord.start_session(session, wf, Context::try_new(vec![goal.to_owned()]).ok()?, tag).ok()?;
    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
    coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
    Some(coord)
}

/// Bound to `spec/features/runtime.feature` (`@RT-22`).
#[test]
fn rt_22_session_binding_rejects_cross_session_worker_reuse_and_preserves_foreign_reports() {
    let checked = (|| -> Option<()> {
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let tag = GuardTag::const_new::<1>();
        let j1 = JobId::const_new::<1>();

        for session_a in [SessionId::const_new::<41>(), SessionId::const_new::<42>()] {
            let mut a = make_running_durable_ack_session(session_a, "goal-A")?;
            a.worker_mut().reports.push_back(WorkerReport::Succeeded {
                job: j1,
                outcome: tag,
                context_delta: vec!["result-A".to_owned()],
                expansion: None,
            });
            assert!(matches!(
                a.worker_mut().poll_durable_report(),
                Some(WorkerReport::Succeeded { job, .. }) if job == j1
            ));
            let binding_a = a.session_binding()?;

            let b = make_running_durable_ack_session(SessionId::const_new::<42>(), "goal-B")?;
            let binding_b = b.session_binding()?;
            assert_ne!(binding_a, binding_b);

            let foreign = a.worker().clone();
            let expected_mismatch = RuntimeError::WorkerSessionMismatch {
                expected: Some(binding_b),
                actual: binding_a,
            };
            let rec_err = Coordinator::recover(
                b.store().clone(),
                InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                foreign.clone(),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                b.contexts().clone(),
            );
            assert_eq!(rec_err.err(), Some(expected_mismatch.clone()));

            let mut b_rec = Coordinator::recover(
                b.store().clone(),
                InMemoryPatternCatalog::new(),
                DurableAckWorker::default(),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                b.contexts().clone(),
            )
            .ok()?;
            *b_rec.worker_mut() = foreign.clone();
            assert_eq!(b_rec.tick(), Err(expected_mismatch.clone()));
            assert_eq!(b_rec.request_cancel(j1), Err(expected_mismatch.clone()));
            assert_eq!(b_rec.mark_in_doubt(j1), Err(expected_mismatch));
            assert!(b_rec.worker().unacked.is_some());
            assert_eq!(b_rec.worker().acked_jobs, vec![j1]);
            assert_eq!(b_rec.worker().cancelled, Vec::new());

            let mut unstarted = Coordinator::new(
                InMemoryEventLogStore::new(),
                InMemoryPatternCatalog::new(),
                foreign.clone(),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                ContextStore::new(),
            );
            let expected_unstarted =
                RuntimeError::WorkerSessionMismatch { expected: None, actual: binding_a };
            assert_eq!(unstarted.tick(), Err(expected_unstarted.clone()));
            assert_eq!(
                unstarted.start_session(
                    SessionId::const_new::<99>(),
                    wf.clone(),
                    Context::empty(),
                    tag,
                ),
                Err(expected_unstarted)
            );

            let mut a_rec = Coordinator::recover(
                a.store().clone(),
                InMemoryPatternCatalog::new(),
                foreign,
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                a.contexts().clone(),
            )
            .ok()?;
            assert_eq!(a_rec.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            let TickOutcome::Completed(tokens) = a_rec.tick().ok()? else {
                return None;
            };
            assert_eq!(
                a_rec.contexts().get(*tokens.first()?.data())?.items(),
                &["goal-A".to_owned(), "result-A".to_owned()]
            );
            assert_eq!(
                ExecutionState::replay_with_contexts(a_rec.store().accepted(), a_rec.contexts())
                    .map(|st| st.view().root_exit_tokens()),
                Ok(tokens)
            );
        }
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

/// Bound to `spec/features/runtime.feature` (`@RT-22`).
#[test]
fn rt_22_run_salt_disambiguates_identical_restarts_and_try_recover_preserves_foreign_worker() {
    let checked = (|| -> Option<()> {
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let tag = GuardTag::const_new::<1>();
        let sid = SessionId::const_new::<1>();
        let salt_a = symbiote_runtime::SessionRunSalt::const_new::<101>();
        let salt_b = symbiote_runtime::SessionRunSalt::const_new::<202>();

        let mut run_a = Coordinator::new(
            InMemoryEventLogStore::new(),
            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
            DurableAckWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            ContextStore::new(),
        )
        .with_run_salt(salt_a)
        .ok()?;
        run_a.start_session(sid, wf.clone(), Context::empty(), tag).ok()?;

        let mut run_b = Coordinator::new(
            InMemoryEventLogStore::new(),
            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
            DurableAckWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            ContextStore::new(),
        )
        .with_run_salt(salt_b)
        .ok()?;
        run_b.start_session(sid, wf, Context::empty(), tag).ok()?;

        let binding_a = run_a.session_binding()?;
        let binding_b = run_b.session_binding()?;
        assert_ne!(binding_a, binding_b);

        // Non-consuming pre-check rejects Run A's worker against Run B using persisted salt.
        assert_eq!(
            DurableAckCoordinator::verify_worker_binding(
                run_b.store(),
                run_b.contexts(),
                run_a.worker(),
            ),
            Err(RuntimeError::WorkerSessionMismatch {
                expected: Some(binding_b),
                actual: binding_a,
            })
        );

        // Non-destructive try_recover_with_context_sink returns Run A's worker intact on mismatch.
        let mismatch = Coordinator::try_recover_with_context_sink(
            run_b.store().clone(),
            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
            run_a.worker().clone(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            run_b.contexts().clone(),
            symbiote_runtime::NoopContextSink,
        );
        let Err((returned_worker, err)) = mismatch else {
            return None;
        };
        assert_eq!(
            err,
            RuntimeError::WorkerSessionMismatch { expected: Some(binding_b), actual: binding_a }
        );
        assert_eq!(returned_worker.session_binding(), Some(binding_a));

        // Pre-check followed by ordinary recover aligns on Run A's persisted salt.
        assert_eq!(
            DurableAckCoordinator::verify_worker_binding(
                run_a.store(),
                run_a.contexts(),
                &returned_worker,
            ),
            Ok(Some(binding_a))
        );
        let recovered_a = Coordinator::recover(
            run_a.store().clone(),
            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
            returned_worker,
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            run_a.contexts().clone(),
        )
        .ok()?;
        assert_eq!(recovered_a.run_salt(), Some(salt_a));
        assert_eq!(recovered_a.session_binding(), Some(binding_a));
        assert!(recovered_a.with_run_salt(salt_b).is_err());
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CollidingScenarioItem(u32);

impl core::hash::Hash for CollidingScenarioItem {
    fn hash<H: core::hash::Hasher>(&self, state: &mut H) {
        state.write_u8(0);
    }
}

impl symbiote_context::ContextItemBytes for CollidingScenarioItem {
    fn context_item_bytes(&self) -> usize {
        4
    }

    fn feed_canonical_bytes(&self, sink: &mut dyn FnMut(&[u8])) {
        sink(&[0u8]);
    }
}

#[derive(Default, Clone)]
struct CollidingScenarioInnerWorker;

impl WorkerPort<CollidingScenarioItem> for CollidingScenarioInnerWorker {
    fn dispatch(&mut self, _job: DispatchedJob<CollidingScenarioItem>) -> Result<(), WorkerError> {
        Ok(())
    }

    fn send_cancel(&mut self, _job: JobId, _signal: symbiote_runtime::CancelSignal) {}

    fn poll_report(&mut self) -> Option<WorkerReport<CollidingScenarioItem>> {
        None
    }

    fn producer_provenance(
        &self,
        _job: &DispatchedJob<CollidingScenarioItem>,
    ) -> symbiote_runtime::ProducerProvenance {
        symbiote_runtime::ProducerProvenance::Synthetic
    }

    impl_stateless_worker_tail!(CollidingScenarioItem);
}

/// Bound to `spec/features/runtime.feature` (`@RT-22`).
#[test]
fn rt_22_hash_colliding_initial_contexts_cannot_transfer_ordered_worker_reports() {
    use symbiote_runtime::{JobReportSeq, OrderedWorkerPort, SequencedWorkerReport};

    let checked = (|| -> Option<()> {
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let tag = GuardTag::const_new::<1>();
        let sid = SessionId::const_new::<1>();
        let j1 = JobId::const_new::<1>();

        let make_session = |seed: u32| -> Option<_> {
            let mut coord = Coordinator::new(
                InMemoryEventLogStore::new(),
                InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                OrderedWorkerPort::new(CollidingScenarioInnerWorker),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                ContextStore::<CollidingScenarioItem>::new(),
            );
            drop(
                coord
                    .start_session(
                        sid,
                        wf.clone(),
                        Context::try_new(vec![CollidingScenarioItem(seed)]).ok()?,
                        tag,
                    )
                    .ok()?,
            );
            for _ in 0..2 {
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            }
            Some(coord)
        };

        let mut session_a = make_session(1)?;
        let session_b = make_session(2)?;
        let binding = session_a.session_binding()?;
        assert_eq!(session_b.session_binding(), Some(binding));

        assert_eq!(
            session_a.worker_mut().enqueue_sequenced_report(SequencedWorkerReport {
                seq: JobReportSeq::INITIAL,
                report: WorkerReport::Started { job: j1 },
            }),
            Ok(())
        );
        assert_eq!(session_a.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(
            session_a.worker_mut().enqueue_sequenced_report(SequencedWorkerReport {
                seq: JobReportSeq::const_new::<2>(),
                report: WorkerReport::Succeeded {
                    job: j1,
                    outcome: tag,
                    context_delta: vec![CollidingScenarioItem(100)],
                    expansion: None,
                },
            }),
            Ok(())
        );
        let mut retained_a = session_a.worker().clone();
        assert!(retained_a.poll_durable_report().is_some());

        let err = Coordinator::try_recover(
            session_b.store().clone(),
            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
            retained_a,
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            session_b.contexts().clone(),
        )
        .err()?;
        assert_eq!(
            err.1,
            RuntimeError::WorkerSessionMismatch { expected: Some(binding), actual: binding }
        );
        assert!(err.0.unacknowledged_report().is_some());

        let mut recovered_a = Coordinator::recover(
            session_a.store().clone(),
            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
            err.0,
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            session_a.contexts().clone(),
        )
        .ok()?;
        assert_eq!(recovered_a.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        let TickOutcome::Completed(tokens) = recovered_a.tick().ok()? else {
            return None;
        };
        assert_eq!(
            recovered_a.contexts().get(*tokens.first()?.data())?.items(),
            &[CollidingScenarioItem(1), CollidingScenarioItem(100)]
        );
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

fn fan_out_terminal_branch_workflow(
    cap_split: CapabilityId,
    cap_main: CapabilityId,
    cap_side: CapabilityId,
) -> Option<WorkflowNet<CapabilityId, GuardTag>> {
    let p_entry = PlaceId::const_new::<1>();
    let p_main = PlaceId::const_new::<2>();
    let p_side = PlaceId::const_new::<3>();
    let p_exit = PlaceId::const_new::<4>();
    let p_dead = PlaceId::const_new::<5>();
    let t_split = Transition::try_atomic(
        TransitionId::const_new::<1>(),
        vec![InputPort::dependency(p_entry, None)],
        vec![p_main, p_side],
        cap_split,
    )
    .ok()?;
    let t_main = Transition::try_atomic(
        TransitionId::const_new::<2>(),
        vec![InputPort::dependency(p_main, None)],
        vec![p_exit],
        cap_main,
    )
    .ok()?;
    let t_side = Transition::try_atomic(
        TransitionId::const_new::<3>(),
        vec![InputPort::dependency(p_side, None)],
        vec![p_dead],
        cap_side,
    )
    .ok()?;
    let net = PetriNet::try_new(
        vec![p_entry, p_main, p_side, p_exit, p_dead],
        vec![t_split, t_main, t_side],
    )
    .ok()?;
    WorkflowNet::try_new(net, p_entry, p_exit, vec![p_dead]).ok()
}

/// Bound to `spec/features/runtime.feature` (`@RT-24`).
#[test]
fn rt_24_late_notification_flood_drops_excess_after_cap_and_completes_healthy_branch() {
    use symbiote_kernel::{LateNotificationCount, MAX_LATE_NOTIFICATIONS_PER_JOB};

    let checked = (|| -> Option<()> {
        let tag = GuardTag::const_new::<1>();
        let cap_split = CapabilityId::const_new::<1>();
        let cap_main = CapabilityId::const_new::<2>();
        let cap_side = CapabilityId::const_new::<3>();
        let wf = fan_out_terminal_branch_workflow(cap_split, cap_main, cap_side)?;

        let mut coord = new_coordinator(InMemoryPatternCatalog::new(), 4);
        drop(
            coord
                .start_session(
                    SessionId::const_new::<1>(),
                    wf,
                    Context::try_new(vec!["seed".to_owned()]).ok()?,
                    tag,
                )
                .ok()?,
        );

        let mut flood_injected = false;
        let mut side_job: Option<JobId> = None;
        let mut main_job: Option<JobId> = None;
        let mut completed_tokens = None;

        for _ in 0..512 {
            while let Some(job) = coord.worker_mut().dispatched.pop() {
                let cap = *job.input.capability();
                coord.worker_mut().reports.push_back(WorkerReport::Started { job: job.job_id });
                if cap == cap_side {
                    side_job = Some(job.job_id);
                    coord.worker_mut().reports.push_back(WorkerReport::Failed {
                        job: job.job_id,
                        reason: FailureKind::CapabilityError,
                    });
                } else if cap == cap_main {
                    main_job = Some(job.job_id);
                } else {
                    coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                        job: job.job_id,
                        outcome: tag,
                        context_delta: vec!["split-ok".to_owned()],
                        expansion: None,
                    });
                }
            }

            if !flood_injected
                && let (Some(sj), Some(mj)) = (side_job, main_job)
                && coord.view().job(sj).is_some_and(|r| r.phase() == JobPhase::Failed)
                && coord.view().job(mj).is_some_and(|r| r.phase() == JobPhase::Running)
            {
                flood_injected = true;
                for idx in 0..70_000_usize {
                    coord.worker_mut().reports.push_back(WorkerReport::LateNotification {
                        job: sj,
                        detail: format!("flood-{idx}"),
                    });
                }
                coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                    job: mj,
                    outcome: tag,
                    context_delta: vec!["main-ok".to_owned()],
                    expansion: None,
                });
            }

            match coord.tick().ok()? {
                TickOutcome::Completed(tokens) => {
                    completed_tokens = Some(tokens);
                    break;
                }
                TickOutcome::Progressed(_) | TickOutcome::Blocked(_) => {}
                _ => return None,
            }
        }

        assert!(flood_injected);
        let sj = side_job?;
        let tokens = completed_tokens?;
        assert_eq!(tokens.len(), 1);
        assert_eq!(
            coord.contexts().get(*tokens[0].data())?.items(),
            &["seed".to_owned(), "split-ok".to_owned(), "main-ok".to_owned()]
        );
        assert_eq!(coord.view().late_notification_count(sj), Some(LateNotificationCount::MAX));
        assert_eq!(coord.view().late_notifications(sj).len(), MAX_LATE_NOTIFICATIONS_PER_JOB);
        assert!(coord.view().event_log().accepted().len() <= 100);
        assert_eq!(coord.view().event_log().rejected().len(), 0);
        assert!(coord.worker().reports.is_empty());

        let snapshot = coord.store().load_snapshot().ok()?;
        let replayed =
            ExecutionState::replay_with_contexts(&snapshot.accepted, coord.contexts()).ok()?;
        assert_eq!(replayed.view().late_notification_count(sj), Some(LateNotificationCount::MAX));
        assert_eq!(replayed.view().root_exit_tokens(), tokens);
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[cfg(feature = "serde")]
mod durable_persistence_scenarios {
    use std::fs;
    use std::io;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    use symbiote_atlas::{InMemoryPatternCatalog, sequence};
    use symbiote_context::{Context, ContextId, ContextStore};
    use symbiote_kernel::{
        CapabilityId, ExecutionState, Fact, JobId, JobPhase, JobRecord, RetrySafetyEvidence,
        RetryWitnessId, SessionId,
    };
    use symbiote_petri::GuardTag;
    use symbiote_runtime::{
        Coordinator, DeterministicEnv, EventLogStore, RuntimeError, SessionPersistence, StoreError,
        TickKind, TickOutcome, WorkerReport,
    };
    use symbiote_scheduler::{Capacity, CausalFifoRanker, SchedulerPolicy};

    use super::{FailOnJobSucceededStore, ScriptedWorker, new_coordinator, tick_progressed};

    static SCENARIO_TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);
    const MAX_SCENARIO_TEMP_ATTEMPTS: usize = 64;

    struct TempSessionDir {
        owned_parent: PathBuf,
        session_path: PathBuf,
    }

    impl TempSessionDir {
        fn new(label: &str) -> io::Result<Self> {
            Self::create_in(
                &std::env::temp_dir(),
                label,
                &SCENARIO_TEMP_COUNTER,
                MAX_SCENARIO_TEMP_ATTEMPTS,
            )
        }

        fn create_in(
            base: &Path,
            label: &str,
            counter: &AtomicU64,
            max_attempts: usize,
        ) -> io::Result<Self> {
            let pid = std::process::id();
            for _ in 0..max_attempts {
                let seq = counter.fetch_add(1, Ordering::Relaxed);
                let owned_parent = base.join(format!("symbiote-rt17-{label}-{pid}-{seq}"));
                match fs::create_dir(&owned_parent) {
                    Ok(()) => {
                        let session_path = owned_parent.join("session");
                        return Ok(Self { owned_parent, session_path });
                    }
                    Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(err) => return Err(err),
                }
            }
            Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!(
                    "failed to create exclusive scenario temp dir under `{}` after {max_attempts} attempts",
                    base.display()
                ),
            ))
        }

        fn path(&self) -> &Path {
            &self.session_path
        }

        fn parent_path(&self) -> &Path {
            &self.owned_parent
        }
    }

    impl Drop for TempSessionDir {
        fn drop(&mut self) {
            drop(fs::remove_dir_all(&self.owned_parent));
        }
    }

    fn run_baseline_three_step_context(
        wf: symbiote_petri::WorkflowNet<CapabilityId, GuardTag>,
        init_ctx: Context<String>,
        tag: GuardTag,
    ) -> Option<Vec<String>> {
        let mut baseline = new_coordinator(InMemoryPatternCatalog::new(), 2);
        baseline.start_session(SessionId::const_new::<19>(), wf, init_ctx, tag).ok()?;
        for (raw_job, delta) in [(1_u64, "phase-1"), (2_u64, "phase-2"), (3_u64, "phase-3")] {
            let job = JobId::try_from_u64(raw_job)?;
            tick_progressed(&mut baseline, 2);
            baseline.worker_mut().reports.push_back(WorkerReport::Started { job });
            baseline.worker_mut().reports.push_back(WorkerReport::Succeeded {
                job,
                outcome: tag,
                context_delta: vec![delta.to_owned()],
                expansion: None,
            });
            tick_progressed(&mut baseline, 2);
        }
        match baseline.tick().ok()? {
            TickOutcome::Completed(toks) => {
                Some(baseline.contexts().get(*toks.first()?.data())?.items().to_vec())
            }
            _ => None,
        }
    }

    /// Bound to `spec/features/runtime.feature` (`@RT-17`).
    #[test]
    fn rt_17_session_persistence_recovers_mid_flight_session_with_exact_context_and_replay_parity()
    {
        let checked = (|| -> Option<()> {
            let dir = TempSessionDir::new("midflight").ok()?;
            let wf = sequence(vec![
                CapabilityId::const_new::<1>(),
                CapabilityId::const_new::<2>(),
                CapabilityId::const_new::<3>(),
            ])
            .ok()?;
            let init_ctx = Context::try_new(vec!["goal".to_owned()]).ok()?;
            let tag = GuardTag::const_new::<1>();

            // 1. Uninterrupted baseline Session for canonical Context comparison.
            let baseline_items =
                run_baseline_three_step_context(wf.clone(), init_ctx.clone(), tag)?;
            assert_eq!(
                baseline_items,
                vec![
                    "goal".to_owned(),
                    "phase-1".to_owned(),
                    "phase-2".to_owned(),
                    "phase-3".to_owned(),
                ]
            );

            // 2. Durable Session runs Transition 1 + one refused WorkerReport, persists contexts, and crashes.
            let persistence = SessionPersistence::open(dir.path()).ok()?;
            let mut before = Coordinator::new(
                persistence.open_event_log().ok()?,
                InMemoryPatternCatalog::new(),
                ScriptedWorker::default(),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                persistence.load_contexts().ok()?,
            );
            before.start_session(SessionId::const_new::<19>(), wf, init_ctx, tag).ok()?;
            assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

            let j1 = JobId::const_new::<1>();
            before.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
            before.worker_mut().reports.push_back(WorkerReport::Succeeded {
                job: j1,
                outcome: tag,
                context_delta: vec!["phase-1".to_owned()],
                expansion: None,
            });
            before.worker_mut().reports.push_back(WorkerReport::Succeeded {
                job: j1,
                outcome: tag,
                context_delta: vec!["stale".to_owned()],
                expansion: None,
            });
            assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));
            persistence.save_contexts(before.contexts()).ok()?;
            drop(before);
            drop(persistence);

            // 3. Fresh process opens SessionPersistence, recovers Coordinator, and ticks to Completed.
            let reopened_bundle = SessionPersistence::open(dir.path()).ok()?;
            let mut after = Coordinator::recover(
                reopened_bundle.open_event_log().ok()?,
                InMemoryPatternCatalog::new(),
                ScriptedWorker::default(),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                reopened_bundle.load_contexts().ok()?,
            )
            .ok()?;
            assert_eq!(after.view().event_log().rejected().len(), 1);

            for (raw_job, delta) in [(2_u64, "phase-2"), (3_u64, "phase-3")] {
                let job = JobId::try_from_u64(raw_job)?;
                assert_eq!(after.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(after.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                after.worker_mut().reports.push_back(WorkerReport::Started { job });
                after.worker_mut().reports.push_back(WorkerReport::Succeeded {
                    job,
                    outcome: tag,
                    context_delta: vec![delta.to_owned()],
                    expansion: None,
                });
                assert_eq!(after.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(after.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                reopened_bundle.save_contexts(after.contexts()).ok()?;
            }

            let recovered_items = match after.tick().ok()? {
                TickOutcome::Completed(toks) => {
                    after.contexts().get(*toks.first()?.data())?.items().to_vec()
                }
                _ => return None,
            };
            assert_eq!(recovered_items, baseline_items);

            // 4. Exclusive lock blocks concurrent opens while `after` is live; dropping `after`
            //    lets a fresh FileEventLogStore reopen and replay identically.
            assert_eq!(reopened_bundle.open_event_log().err(), Some(StoreError::LockHeld));
            let live_accepted = after.view().event_log().accepted().to_vec();
            drop(after);
            let final_snapshot = reopened_bundle.open_event_log().ok()?.load_snapshot().ok()?;
            let replayed = ExecutionState::replay(&final_snapshot.accepted).ok()?;
            assert_eq!(replayed.view().event_log().accepted(), live_accepted.as_slice());
            assert_eq!(final_snapshot.rejected.len(), 1);
            assert!(replayed.view().is_root_exited());
            assert!(replayed.view().is_all_scopes_drained());
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    /// Bound to `spec/features/runtime.feature` (`@RT-17`).
    #[test]
    fn rt_17_deleted_truncated_or_stale_contexts_json_fails_closed_on_recovery() {
        let checked = (|| -> Option<()> {
            let dir = TempSessionDir::new("corrupt-contexts").ok()?;
            let wf = sequence(vec![CapabilityId::const_new::<1>(), CapabilityId::const_new::<2>()])
                .ok()?;
            let init_ctx = Context::try_new(vec!["goal".to_owned()]).ok()?;
            let tag = GuardTag::const_new::<1>();

            let bundle = SessionPersistence::open(dir.path()).ok()?;
            let mut coord = Coordinator::new(
                bundle.open_event_log().ok()?,
                InMemoryPatternCatalog::new(),
                ScriptedWorker::default(),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                bundle.load_contexts().ok()?,
            );
            coord.start_session(SessionId::const_new::<20>(), wf, init_ctx, tag).ok()?;
            let stale_contexts = coord.contexts().clone();

            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            let j1 = JobId::const_new::<1>();
            coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
            coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                job: j1,
                outcome: tag,
                context_delta: vec!["phase-1".to_owned()],
                expansion: None,
            });
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            bundle.save_contexts(coord.contexts()).ok()?;
            drop(coord);

            // 1. Deleting contexts.json fails Coordinator::recover closed with IncompleteContextRecovery(1).
            fs::remove_file(bundle.contexts_path()).ok()?;
            let missing_contexts: ContextStore<String> = bundle.load_contexts().ok()?;
            let rec_missing = Coordinator::recover(
                bundle.open_event_log().ok()?,
                InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                ScriptedWorker::default(),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                missing_contexts,
            );
            assert_eq!(
                rec_missing.err(),
                Some(RuntimeError::IncompleteContextRecovery(ContextId::const_new::<1>()))
            );

            // 2. Stale contexts.json missing ContextId(2) fails closed with IncompleteContextRecovery(2).
            bundle.save_contexts(&stale_contexts).ok()?;
            let loaded_stale: ContextStore<String> = bundle.load_contexts().ok()?;
            let rec_stale = Coordinator::recover(
                bundle.open_event_log().ok()?,
                InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                ScriptedWorker::default(),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                loaded_stale,
            );
            assert_eq!(
                rec_stale.err(),
                Some(RuntimeError::IncompleteContextRecovery(ContextId::const_new::<2>()))
            );

            // 3. Truncating contexts.json fails load_contexts closed with StoreError::CorruptLog.
            fs::write(bundle.contexts_path(), b"").ok()?;
            assert!(matches!(
                bundle.load_contexts::<String>(),
                Err(StoreError::CorruptLog {
                    artifact: symbiote_runtime::PersistedArtifactKind::ContextSnapshot,
                    reason: symbiote_runtime::CorruptLogReason::MalformedJson,
                    line: None,
                })
            ));

            fs::write(bundle.contexts_path(), br#"{"entries":["#).ok()?;
            assert!(matches!(
                bundle.load_contexts::<String>(),
                Err(StoreError::CorruptLog {
                    artifact: symbiote_runtime::PersistedArtifactKind::ContextSnapshot,
                    reason: symbiote_runtime::CorruptLogReason::MalformedJson,
                    line: None,
                })
            ));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    /// Bound to `spec/features/runtime.feature` (`@RT-17`).
    #[test]
    fn rt_17_append_only_context_log_recovers_mid_flight_without_snapshot_save() {
        let checked = (|| -> Option<()> {
            let dir = TempSessionDir::new("context-log-midflight").ok()?;
            let wf = sequence(vec![CapabilityId::const_new::<1>(), CapabilityId::const_new::<2>()])
                .ok()?;
            let init_ctx = Context::try_new(vec!["goal".to_owned()]).ok()?;
            let tag = GuardTag::const_new::<1>();

            let persistence = SessionPersistence::open(dir.path()).ok()?;
            let (ctx_log, contexts) = persistence.open_context_log::<String>().ok()?;
            let mut before = Coordinator::with_context_sink(
                persistence.open_event_log().ok()?,
                InMemoryPatternCatalog::new(),
                ScriptedWorker::default(),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                contexts,
                ctx_log,
            );
            before.start_session(SessionId::const_new::<21>(), wf, init_ctx, tag).ok()?;
            assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            let j1 = JobId::const_new::<1>();
            before.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
            before.worker_mut().reports.push_back(WorkerReport::Succeeded {
                job: j1,
                outcome: tag,
                context_delta: vec!["phase-1".to_owned()],
                expansion: None,
            });
            assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            // Crash immediately WITHOUT ever calling save_contexts: contexts.jsonl already has ContextId 1 & 2!
            drop(before);

            let (reopened_ctx_log, reopened_contexts) =
                persistence.open_context_log::<String>().ok()?;
            let mut after = Coordinator::recover_with_context_sink(
                persistence.open_event_log().ok()?,
                InMemoryPatternCatalog::new(),
                ScriptedWorker::default(),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                reopened_contexts,
                reopened_ctx_log,
            )
            .ok()?;
            assert_eq!(after.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            assert_eq!(after.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            let j2 = JobId::const_new::<2>();
            after.worker_mut().reports.push_back(WorkerReport::Started { job: j2 });
            after.worker_mut().reports.push_back(WorkerReport::Succeeded {
                job: j2,
                outcome: tag,
                context_delta: vec!["phase-2".to_owned()],
                expansion: None,
            });
            assert_eq!(after.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            assert_eq!(after.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            let items = match after.tick().ok()? {
                TickOutcome::Completed(toks) => {
                    after.contexts().get(*toks.first()?.data())?.items().to_vec()
                }
                _ => return None,
            };
            assert_eq!(items, vec!["goal".to_owned(), "phase-1".to_owned(), "phase-2".to_owned()]);
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    /// Bound to `spec/features/runtime.feature` (`@RT-18`).
    #[test]
    fn rt_18_disk_session_persistence_recovers_orphaned_running_job_to_in_doubt() {
        let checked = (|| -> Option<()> {
            let dir = TempSessionDir::new("rt18-disk-orphan").ok()?;
            let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
            let init_ctx = Context::try_new(vec!["goal".to_owned()]).ok()?;
            let tag = GuardTag::const_new::<1>();
            let j1 = JobId::const_new::<1>();

            let persistence = SessionPersistence::open(dir.path()).ok()?;
            let (ctx_log, contexts) = persistence.open_context_log::<String>().ok()?;
            let store = FailOnJobSucceededStore {
                inner: persistence.open_event_log().ok()?,
                fail_once: true,
            };
            let mut before = Coordinator::with_context_sink(
                store,
                InMemoryPatternCatalog::new(),
                ScriptedWorker::default(),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                contexts,
                ctx_log,
            );
            before.start_session(SessionId::const_new::<22>(), wf, init_ctx, tag).ok()?;
            // CreateJob(1), SubmitJob(1), Started(1).
            assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            before.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
            assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            assert_eq!(before.view().job(j1).map(JobRecord::phase), Some(JobPhase::Running));

            // Fail persist_accepted on JobSucceeded, then simulate full OS crash (drop everything).
            before.worker_mut().reports.push_back(WorkerReport::Succeeded {
                job: j1,
                outcome: tag,
                context_delta: vec!["lost".to_owned()],
                expansion: None,
            });
            assert!(matches!(before.tick(), Err(RuntimeError::Store(_))));
            assert_eq!(before.view().job(j1).map(JobRecord::phase), Some(JobPhase::Running));
            drop(before);

            // Reopen from disk with a fresh empty worker (WorkerJobOwnership::Unknown).
            let (reopened_ctx_log, reopened_contexts) =
                persistence.open_context_log::<String>().ok()?;
            let mut after = Coordinator::recover_with_context_sink(
                persistence.open_event_log().ok()?,
                InMemoryPatternCatalog::new(),
                ScriptedWorker::default(),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                reopened_contexts,
                reopened_ctx_log,
            )
            .ok()?;

            // First recovered tick transitions orphaned Running Job to InDoubt instead of Blocked.
            let marked = after.tick().ok()?;
            assert!(matches!(
                marked,
                TickOutcome::Progressed(ref acc)
                    if matches!(acc.payload(), Fact::JobInDoubt { job, .. } if *job == j1)
            ));
            assert_eq!(after.view().job(j1).map(JobRecord::phase), Some(JobPhase::InDoubt));

            let evidence = RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<22>());
            after.worker_mut().reports.push_back(WorkerReport::RetryEvidence { job: j1, evidence });
            let evidence_id = match after.tick().ok()? {
                TickOutcome::Progressed(acc) => acc.id(),
                _ => return None,
            };
            assert!(after.retry_job(j1, evidence_id).is_ok());
            assert_eq!(after.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            let j2 = JobId::const_new::<2>();
            after.worker_mut().reports.push_back(WorkerReport::Started { job: j2 });
            after.worker_mut().reports.push_back(WorkerReport::Succeeded {
                job: j2,
                outcome: tag,
                context_delta: vec!["disk-retried".to_owned()],
                expansion: None,
            });
            assert_eq!(after.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            assert_eq!(after.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            let items = match after.tick().ok()? {
                TickOutcome::Completed(toks) => {
                    after.contexts().get(*toks.first()?.data())?.items().to_vec()
                }
                _ => return None,
            };
            assert_eq!(items, vec!["goal".to_owned(), "disk-retried".to_owned()]);
            let live_accepted = after.view().event_log().accepted().to_vec();
            drop(after);
            let final_snap = persistence.open_event_log().ok()?.load_snapshot().ok()?;
            assert_eq!(
                ExecutionState::replay(&final_snap.accepted).map(|st| st
                    .view()
                    .event_log()
                    .accepted()
                    .to_vec()),
                Ok(live_accepted)
            );
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    /// Bound to `spec/features/runtime.feature` (`@RT-20`).
    #[test]
    fn rt_20_disk_session_persistence_recovers_orphaned_cancel_observed_to_cancelled() {
        let checked = (|| -> Option<()> {
            let dir = TempSessionDir::new("rt20-disk-cancel-observed").ok()?;
            let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
            let init_ctx = Context::try_new(vec!["goal".to_owned()]).ok()?;
            let tag = GuardTag::const_new::<1>();
            let j1 = JobId::const_new::<1>();

            let persistence = SessionPersistence::open(dir.path()).ok()?;
            let (ctx_log, contexts) = persistence.open_context_log::<String>().ok()?;
            let mut before = Coordinator::with_context_sink(
                persistence.open_event_log().ok()?,
                InMemoryPatternCatalog::new(),
                ScriptedWorker::default(),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                contexts,
                ctx_log,
            );
            before.start_session(SessionId::const_new::<34>(), wf, init_ctx, tag).ok()?;
            assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            before.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
            assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            let cancel_event = before.request_cancel(j1).ok()?.id();
            before
                .worker_mut()
                .reports
                .push_back(WorkerReport::CancelAcknowledged { job: j1, cancel_event });
            assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            assert_eq!(before.view().job(j1).map(JobRecord::phase), Some(JobPhase::CancelObserved));
            drop(before);

            let (reopened_ctx_log, reopened_contexts) =
                persistence.open_context_log::<String>().ok()?;
            let mut after = Coordinator::recover_with_context_sink(
                persistence.open_event_log().ok()?,
                InMemoryPatternCatalog::new(),
                ScriptedWorker::default(),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                reopened_contexts,
                reopened_ctx_log,
            )
            .ok()?;
            let cancelled = after.tick().ok()?;
            assert!(matches!(
                cancelled,
                TickOutcome::Progressed(ref acc)
                    if matches!(acc.payload(), Fact::JobCancelled { job, .. } if *job == j1)
            ));
            assert_eq!(after.view().job(j1).map(JobRecord::phase), Some(JobPhase::Cancelled));
            assert_eq!(after.view().admission_count(), 0);
            assert_eq!(after.tick().map(|o| o.kind()), Ok(TickKind::Idle));
            let live_accepted = after.view().event_log().accepted().to_vec();
            drop(after);
            let final_snap = persistence.open_event_log().ok()?.load_snapshot().ok()?;
            assert_eq!(
                ExecutionState::replay(&final_snap.accepted).map(|st| st
                    .view()
                    .event_log()
                    .accepted()
                    .to_vec()),
                Ok(live_accepted)
            );
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn oversized_pattern_ref_expansion_fails_cleanly_on_file_store_without_wedging() {
        use symbiote_atlas::{Pattern, PatternCatalog, PatternId, PatternVersion};
        use symbiote_kernel::FailureKind;
        use symbiote_petri::{InputPort, PetriNet, PlaceId, Transition, TransitionId, WorkflowNet};
        use symbiote_runtime::ExpansionProposal;

        let checked = (|| -> Option<()> {
            let dir = TempSessionDir::new("oversized-pattern-ref").ok()?;
            let persistence = SessionPersistence::open(dir.path()).ok()?;
            let event_store = persistence.open_event_log().ok()?;
            let (ctx_log, contexts) = persistence.open_context_log::<String>().ok()?;

            // Build Astra's High #4 witness: 208 sequential composites x 220 steps (> 4 MiB event line).
            let child = sequence(vec![CapabilityId::const_new::<2>(); 220]).ok()?;
            let n = 208u16;
            let ps: Vec<PlaceId> = (1..=n + 1).filter_map(PlaceId::try_from_u16).collect();
            let steps: Vec<Transition<CapabilityId, GuardTag>> = (1..=n)
                .filter_map(|i| {
                    Transition::try_composite(
                        TransitionId::try_from_u16(i)?,
                        vec![InputPort::dependency(ps[usize::from(i - 1)], None)],
                        vec![ps[usize::from(i)]],
                        child.clone(),
                    )
                    .ok()
                })
                .collect();
            let huge_wf = WorkflowNet::try_new(
                PetriNet::try_new(ps.clone(), steps).ok()?,
                ps[0],
                ps[usize::from(n)],
                Vec::new(),
            )
            .ok()?;

            let pid = PatternId::try_new("huge/composite".to_owned()).ok()?;
            let ver = PatternVersion::const_new::<1>();
            let mut catalog = InMemoryPatternCatalog::new();
            catalog.register(Pattern::new(pid.clone(), ver, huge_wf)).ok()?;

            let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
            let tag = GuardTag::const_new::<1>();
            let j1 = JobId::const_new::<1>();
            let mut coord = Coordinator::with_context_sink(
                event_store,
                catalog,
                ScriptedWorker::default(),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                contexts,
                ctx_log,
            );
            drop(
                coord
                    .start_session(
                        SessionId::const_new::<1>(),
                        wf,
                        Context::try_new(vec!["seed".to_owned()]).ok()?,
                        tag,
                    )
                    .ok()?,
            );
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                job: j1,
                outcome: tag,
                context_delta: vec!["small-output".to_owned()],
                expansion: Some(ExpansionProposal::PatternRef { id: pid, version: Some(ver) }),
            });

            // Oversized serialized Fact::JobSucceeded fails cleanly to JobFailed(ValidationRejected)
            // instead of wedging subsequent ticks in an infinite retry loop.
            let outcome = coord.tick().ok()?;
            assert!(matches!(
                outcome,
                TickOutcome::Progressed(ref acc)
                    if matches!(
                        acc.payload(),
                        Fact::JobFailed { job, reason: FailureKind::ValidationRejected, .. }
                            if *job == j1
                    )
            ));
            assert_eq!(coord.view().admission_count(), 0);
            assert_eq!(coord.tick(), Ok(TickOutcome::Idle));
            let live_accepted = coord.view().event_log().accepted().to_vec();
            drop(coord);

            // Reopening from disk recovers identically with zero corruption.
            let (re_ctx_log, re_contexts) = persistence.open_context_log::<String>().ok()?;
            let re_coord = Coordinator::recover_with_context_sink(
                persistence.open_event_log().ok()?,
                InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                ScriptedWorker::default(),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                re_contexts,
                re_ctx_log,
            )
            .ok()?;
            assert_eq!(re_coord.view().event_log().accepted(), live_accepted.as_slice());
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn detached_pre_interned_context_store_fails_closed_before_event_log_write() {
        let checked = (|| -> Option<()> {
            let dir = TempSessionDir::new("pre-interned-context").ok()?;
            let persistence = SessionPersistence::open(dir.path()).ok()?;
            let event_store = persistence.open_event_log().ok()?;
            let (ctx_log, mut contexts) = persistence.open_context_log::<String>().ok()?;
            let seed = Context::try_new(vec!["seed".to_owned()]).ok()?;
            let _ = contexts.intern(seed.clone()).ok()?;

            let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
            let mut coord = Coordinator::with_context_sink(
                event_store,
                InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                ScriptedWorker::default(),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                contexts,
                ctx_log,
            );
            let res = coord.start_session(
                SessionId::const_new::<1>(),
                wf,
                seed,
                GuardTag::const_new::<1>(),
            );
            assert!(matches!(
                res,
                Err(RuntimeError::Store(StoreError::ContextIntegrity(
                    symbiote_runtime::StoreContextIntegrityError::MissingDurableContext(_)
                )))
            ));
            assert!(coord.store().is_empty());
            assert!(coord.context_sink().is_empty());
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn durable_context_store_runs_and_recovers_coordinator_end_to_end() {
        let checked = (|| -> Option<()> {
            let dir = TempSessionDir::new("durable-ctx-coordinator").ok()?;
            let persistence = SessionPersistence::open(dir.path()).ok()?;
            let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
            let seed = Context::try_new(vec!["seed".to_owned()]).ok()?;
            let tag = GuardTag::const_new::<1>();
            let j1 = JobId::const_new::<1>();

            let mut before = Coordinator::with_durable_contexts(
                persistence.open_event_log().ok()?,
                InMemoryPatternCatalog::new(),
                ScriptedWorker::default(),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                persistence.open_durable_context_store::<String>().ok()?,
            );
            drop(before.start_session(SessionId::const_new::<1>(), wf, seed, tag).ok()?);
            assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            before.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
            assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            before.worker_mut().reports.push_back(WorkerReport::Succeeded {
                job: j1,
                outcome: tag,
                context_delta: vec!["done".to_owned()],
                expansion: None,
            });
            assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Completed));
            let live_accepted = before.view().event_log().accepted().to_vec();
            drop(before);

            let mut after = Coordinator::recover_with_durable_contexts(
                persistence.open_event_log().ok()?,
                InMemoryPatternCatalog::new(),
                ScriptedWorker::default(),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                persistence.open_durable_context_store::<String>().ok()?,
            )
            .ok()?;
            assert_eq!(after.view().event_log().accepted(), live_accepted.as_slice());
            assert_eq!(after.tick().map(|o| o.kind()), Ok(TickKind::Completed));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn scenario_temp_session_dir_preserves_preexisting_marker_on_collision_and_early_error() {
        let checked = (|| -> Option<()> {
            let sandbox = TempSessionDir::new("collision-sandbox").ok()?;
            let base = sandbox.parent_path();
            let pid = std::process::id();
            let colliding = base.join(format!("symbiote-rt17-audit-{pid}-0"));
            let marker = colliding.join("owner");
            fs::create_dir(&colliding).ok()?;
            fs::write(&marker, b"previous owner").ok()?;

            // 1. Early-error startup (exhausted retry budget): Drop is never armed and marker survives.
            assert!(TempSessionDir::create_in(base, "audit", &AtomicU64::new(0), 1).is_err());
            assert_eq!(fs::read_to_string(&marker).ok().as_deref(), Some("previous owner"));

            // 2. Normal completion: retries past colliding candidate, keeps session child absent,
            //    removes only owned parent on drop, and preserves marker.
            let owned = TempSessionDir::create_in(base, "audit", &AtomicU64::new(0), 4).ok()?;
            assert!(!owned.path().exists());
            let owned_parent = owned.parent_path().to_path_buf();
            drop(SessionPersistence::open(owned.path()).ok()?);
            drop(owned);
            assert!(!owned_parent.exists());
            assert_eq!(fs::read_to_string(&marker).ok().as_deref(), Some("previous owner"));

            // 3. Early-error exit after exclusive creation: blocking file at session child fails open,
            //    cleans up owned parent only, and preserves colliding marker.
            let owned_err = TempSessionDir::create_in(base, "audit", &AtomicU64::new(0), 4).ok()?;
            let err_parent = owned_err.parent_path().to_path_buf();
            fs::write(owned_err.path(), b"blocker").ok()?;
            assert!(SessionPersistence::open(owned_err.path()).is_err());
            drop(owned_err);
            assert!(!err_parent.exists());
            assert_eq!(fs::read_to_string(&marker).ok().as_deref(), Some("previous owner"));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    fn build_composite_join_net() -> Option<symbiote_petri::WorkflowNet<CapabilityId, GuardTag>> {
        use symbiote_petri::{InputPort, PetriNet, PlaceId, Transition, TransitionId, WorkflowNet};

        let child_wf = sequence(vec![CapabilityId::const_new::<99>()]).ok()?;
        let p1 = PlaceId::const_new::<1>();
        let p_left = PlaceId::const_new::<2>();
        let p_right = PlaceId::const_new::<3>();
        let p_join_left = PlaceId::const_new::<4>();
        let p_join_right = PlaceId::const_new::<5>();
        let p_term = PlaceId::const_new::<6>();
        let p_main = PlaceId::const_new::<7>();
        let p_exit = PlaceId::const_new::<8>();

        let t1 = Transition::try_atomic(
            TransitionId::const_new::<1>(),
            vec![InputPort::dependency(p1, None)],
            vec![p_left, p_right, p_main],
            CapabilityId::const_new::<1>(),
        )
        .ok()?;
        let t2 = Transition::try_atomic(
            TransitionId::const_new::<2>(),
            vec![InputPort::dependency(p_left, None)],
            vec![p_join_left],
            CapabilityId::const_new::<2>(),
        )
        .ok()?;
        let t3 = Transition::try_atomic(
            TransitionId::const_new::<3>(),
            vec![InputPort::dependency(p_right, None)],
            vec![p_join_right],
            CapabilityId::const_new::<3>(),
        )
        .ok()?;
        let t4 = Transition::try_composite(
            TransitionId::const_new::<4>(),
            vec![
                InputPort::dependency(p_join_left, None),
                InputPort::dependency(p_join_right, None),
            ],
            vec![p_term],
            child_wf,
        )
        .ok()?;
        let t5 = Transition::try_atomic(
            TransitionId::const_new::<5>(),
            vec![InputPort::dependency(p_main, None)],
            vec![p_exit],
            CapabilityId::const_new::<4>(),
        )
        .ok()?;
        WorkflowNet::try_new(
            PetriNet::try_new(
                vec![p1, p_left, p_right, p_join_left, p_join_right, p_term, p_main, p_exit],
                vec![t1, t2, t3, t4, t5],
            )
            .ok()?,
            p1,
            p_exit,
            vec![p_term],
        )
        .ok()
    }

    /// Bound to `spec/features/runtime.feature` (`@RT-14`, BUG-002).
    #[test]
    fn oversized_composite_entry_join_retires_cleanly_on_file_store_without_wedging() {
        use symbiote_kernel::CompositeEntryRejectionReason;

        let checked = (|| -> Option<()> {
            let dir = TempSessionDir::new("bug002-composite-too-large").ok()?;
            let persistence = SessionPersistence::open(dir.path()).ok()?;
            let event_store = persistence.open_event_log().ok()?;
            let (context_log, contexts) = persistence.open_context_log::<String>().ok()?;
            let root_wf = build_composite_join_net()?;

            let mut coord = Coordinator::with_context_sink(
                event_store,
                InMemoryPatternCatalog::new(),
                ScriptedWorker::default(),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<4>(), CausalFifoRanker),
                contexts,
                context_log,
            );
            let tag = GuardTag::const_new::<1>();
            let init = Context::try_new(vec!["root-goal".to_owned()]).ok()?;
            drop(coord.start_session(SessionId::const_new::<1>(), root_wf, init, tag).ok()?);

            let mut record_too_large_rejections = 0usize;
            let mut completed = false;
            for _ in 0..64 {
                match coord.tick().ok()? {
                    TickOutcome::Progressed(acc) => match acc.payload() {
                        Fact::JobSubmitted { job, .. } => {
                            let cap = coord.view().job(*job)?.capability.as_u16();
                            let delta = match cap {
                                // Each branch stays under MAX_CONTEXT_TOTAL_BYTES (2 MiB);
                                // joining both exceeds MAX_CONTEXT_TOTAL_BYTES on disk and in memory.
                                2 => vec![
                                    "A".repeat(symbiote_context::MAX_CONTEXT_TOTAL_BYTES / 2 + 1),
                                ],
                                3 => vec![
                                    "B".repeat(symbiote_context::MAX_CONTEXT_TOTAL_BYTES / 2 + 1),
                                ],
                                _ => vec![format!("cap-{cap}")],
                            };
                            coord
                                .worker_mut()
                                .reports
                                .push_back(WorkerReport::Started { job: *job });
                            coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                                job: *job,
                                outcome: tag,
                                context_delta: delta,
                                expansion: None,
                            });
                        }
                        Fact::CompositeEntryRejected {
                            reason: CompositeEntryRejectionReason::RecordTooLarge,
                            ..
                        } => {
                            record_too_large_rejections += 1;
                        }
                        _ => {}
                    },
                    TickOutcome::Completed(_) => {
                        completed = true;
                        break;
                    }
                    _ => {}
                }
            }
            assert_eq!(record_too_large_rejections, 1);
            assert!(completed);
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn escaped_nul_payload_under_max_context_total_bytes_completes_identically_in_memory_and_on_disk()
     {
        let checked = (|| -> Option<()> {
            let tag = GuardTag::const_new::<1>();
            let wf = sequence(vec![CapabilityId::const_new::<1>(), CapabilityId::const_new::<2>()])
                .ok()?;
            let init = Context::try_new(vec!["seed".to_owned()]).ok()?;
            let delta_a = vec!["a".repeat(1_024)];
            let delta_b = vec!["\u{0000}".repeat(699_000)];

            let dir = TempSessionDir::new("escaped-nul-parity").ok()?;
            let mut mem = make_rt25_mem_coord(Capacity::const_new::<2>());
            let mut file = make_rt25_file_coord(&dir, Capacity::const_new::<2>())?;
            drop(
                mem.start_session(SessionId::const_new::<90>(), wf.clone(), init.clone(), tag)
                    .ok()?,
            );
            drop(file.start_session(SessionId::const_new::<90>(), wf, init, tag).ok()?);

            let mut mem_done = None;
            let mut file_done = None;
            for _ in 0..32 {
                if mem_done.is_none() {
                    match mem.tick().ok()? {
                        TickOutcome::Progressed(acc) => {
                            if let Fact::JobSubmitted { job, .. } = acc.payload() {
                                let delta = if mem.view().job(*job)?.capability.as_u16() == 1 {
                                    delta_a.clone()
                                } else {
                                    delta_b.clone()
                                };
                                mem.worker_mut()
                                    .reports
                                    .push_back(WorkerReport::Started { job: *job });
                                mem.worker_mut().reports.push_back(WorkerReport::Succeeded {
                                    job: *job,
                                    outcome: tag,
                                    context_delta: delta,
                                    expansion: None,
                                });
                            }
                        }
                        TickOutcome::Completed(tokens) => mem_done = Some(tokens),
                        _ => {}
                    }
                }
                if file_done.is_none() {
                    match file.tick().ok()? {
                        TickOutcome::Progressed(acc) => {
                            if let Fact::JobSubmitted { job, .. } = acc.payload() {
                                let delta = if file.view().job(*job)?.capability.as_u16() == 1 {
                                    delta_a.clone()
                                } else {
                                    delta_b.clone()
                                };
                                file.worker_mut()
                                    .reports
                                    .push_back(WorkerReport::Started { job: *job });
                                file.worker_mut().reports.push_back(WorkerReport::Succeeded {
                                    job: *job,
                                    outcome: tag,
                                    context_delta: delta,
                                    expansion: None,
                                });
                            }
                        }
                        TickOutcome::Completed(tokens) => file_done = Some(tokens),
                        _ => {}
                    }
                }
                if mem_done.is_some() && file_done.is_some() {
                    break;
                }
            }

            let mem_ctx_id = *mem_done?.first()?.data();
            let file_ctx_id = *file_done?.first()?.data();
            assert_eq!(mem_ctx_id, file_ctx_id);
            assert_eq!(mem.contexts().get(mem_ctx_id), file.contexts().get(file_ctx_id));
            assert_eq!(mem.contexts().get(mem_ctx_id)?.len(), 3);
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn recover_with_context_sink_verifies_referenced_contexts_against_sink() {
        let checked = (|| -> Option<()> {
            let dir_a = TempSessionDir::new("recover-sink-source").ok()?;
            let bundle_a = SessionPersistence::open(dir_a.path()).ok()?;
            let event_store_a = bundle_a.open_event_log().ok()?;
            let (context_log_a, contexts_a) = bundle_a.open_context_log::<String>().ok()?;
            let mut coord = Coordinator::with_context_sink(
                event_store_a,
                InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                ScriptedWorker::default(),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                contexts_a,
                context_log_a,
            );
            let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
            let tag = GuardTag::const_new::<1>();
            let init = Context::try_new(vec!["goal".to_owned()]).ok()?;
            drop(coord.start_session(SessionId::const_new::<1>(), wf, init, tag).ok()?);
            let in_memory_contexts = coord.contexts().clone();
            drop(coord);

            // Pair dir_a's event_log + in_memory_contexts with an EMPTY FileContextLog from dir_b.
            let dir_b = TempSessionDir::new("recover-sink-empty").ok()?;
            let bundle_b = SessionPersistence::open(dir_b.path()).ok()?;
            let (empty_sink, _) = bundle_b.open_context_log::<String>().ok()?;

            let worker = ScriptedWorker::default();
            let err = Coordinator::try_recover_with_context_sink(
                bundle_a.open_event_log().ok()?,
                InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                worker,
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                in_memory_contexts,
                empty_sink,
            );
            assert!(matches!(err, Err((_, RuntimeError::Store(_)))));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    /// Bound to `spec/features/runtime.feature` (`@RT-23`).
    #[test]
    fn rt_23_in_memory_and_file_stores_enforce_identical_rejected_caps() {
        use symbiote_event_log::EventId;
        use symbiote_runtime::{
            FileEventLogStore, InMemoryEventLogStore, MAX_REJECTED_EVENTS,
            MAX_REJECTED_REASON_TOTAL_BYTES,
        };

        let checked = (|| -> Option<()> {
            let dir = TempSessionDir::new("rt23-rejected-caps").ok()?;
            let mut file_store = FileEventLogStore::open(dir.path()).ok()?;
            let mut mem_store = InMemoryEventLogStore::new();

            // 1. Reason-byte cap (16 MiB): 16 × 1 MiB succeeds in both; 17th fails identically.
            let reason = "r".repeat(1024 * 1024);
            let max_chunk_entries = MAX_REJECTED_REASON_TOTAL_BYTES / reason.len();
            assert!(max_chunk_entries <= MAX_REJECTED_EVENTS);
            for seq in 1..=u64::try_from(max_chunk_entries).ok()? {
                let id = EventId::try_new(7, seq).ok()?;
                assert_eq!(mem_store.persist_rejected(id, &reason), Ok(()));
                assert_eq!(file_store.persist_rejected(id, &reason), Ok(()));
            }
            // Repeated rejected ID stays idempotent at the exact cap.
            let first_id = EventId::try_new(7, 1).ok()?;
            assert_eq!(mem_store.persist_rejected(first_id, &reason), Ok(()));
            assert_eq!(file_store.persist_rejected(first_id, &reason), Ok(()));

            let overflow_id =
                EventId::try_new(7, u64::try_from(max_chunk_entries + 1).ok()?).ok()?;
            let expected_byte_err = StoreError::CapacityExceeded {
                resource: symbiote_runtime::StoreCapacityResource::RejectedReasonBytes,
                limit: MAX_REJECTED_REASON_TOTAL_BYTES,
            };
            assert_eq!(mem_store.persist_rejected(overflow_id, "x"), Err(expected_byte_err));
            assert_eq!(file_store.persist_rejected(overflow_id, "x"), Err(expected_byte_err));
            assert_eq!(mem_store.rejected_reasons().len(), max_chunk_entries);

            // 2. Event-count cap (65,536): 65,536 empty-reason rejections succeed; 65,537th fails.
            let mut count_store = InMemoryEventLogStore::new();
            for seq in 1..=u64::try_from(MAX_REJECTED_EVENTS).ok()? {
                let id = EventId::try_new(8, seq).ok()?;
                assert_eq!(count_store.persist_rejected(id, ""), Ok(()));
            }
            let count_overflow =
                EventId::try_new(8, u64::try_from(MAX_REJECTED_EVENTS + 1).ok()?).ok()?;
            assert_eq!(
                count_store.persist_rejected(count_overflow, ""),
                Err(StoreError::CapacityExceeded {
                    resource: symbiote_runtime::StoreCapacityResource::RejectedEvents,
                    limit: MAX_REJECTED_EVENTS,
                })
            );
            assert_eq!(count_store.rejected_reasons().len(), MAX_REJECTED_EVENTS);

            // 3. Oversized single reasons (ASCII and control-escaped) truncate identically
            //    in InMemoryEventLogStore and FileEventLogStore before 16 MiB accounting.
            let dir_big = TempSessionDir::new("rt23-oversized-reason-parity").ok()?;
            let mut file_big = FileEventLogStore::open(dir_big.path()).ok()?;
            let mut mem_big = InMemoryEventLogStore::new();
            let oversized_ascii = "z".repeat(20 * 1024 * 1024);
            let oversized_ctrl = "\u{0001}".repeat(1024 * 1024);
            let oversized_escaped = "\"\\\n\t".repeat(300 * 1024);
            let id_ascii = EventId::try_new(9, 1).ok()?;
            let id_ctrl = EventId::try_new(9, 2).ok()?;
            let id_escaped = EventId::try_new(9, 3).ok()?;
            assert_eq!(mem_big.persist_rejected(id_ascii, &oversized_ascii), Ok(()));
            assert_eq!(file_big.persist_rejected(id_ascii, &oversized_ascii), Ok(()));
            assert_eq!(mem_big.persist_rejected(id_ctrl, &oversized_ctrl), Ok(()));
            assert_eq!(file_big.persist_rejected(id_ctrl, &oversized_ctrl), Ok(()));
            assert_eq!(mem_big.persist_rejected(id_escaped, &oversized_escaped), Ok(()));
            assert_eq!(file_big.persist_rejected(id_escaped, &oversized_escaped), Ok(()));
            assert_eq!(mem_big.rejected_reasons(), file_big.rejected_reasons());
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    struct ClockedWorker {
        clock: std::sync::Arc<symbiote_runtime::ManualClock>,
        timeout_ms: u64,
        owned: Option<JobId>,
        dispatched_deadline: Option<symbiote_runtime::EpochMillis>,
    }

    impl ClockedWorker {
        fn new(
            clock: std::sync::Arc<symbiote_runtime::ManualClock>,
            timeout_ms: u64,
            owned: Option<JobId>,
        ) -> Self {
            Self { clock, timeout_ms, owned, dispatched_deadline: None }
        }
    }

    impl symbiote_runtime::WorkerPort<String> for ClockedWorker {
        fn dispatch(
            &mut self,
            job: symbiote_runtime::DispatchedJob<String>,
        ) -> Result<(), symbiote_runtime::WorkerError> {
            self.owned = Some(job.job_id);
            self.dispatched_deadline = job.deadline_epoch_ms;
            Ok(())
        }

        fn send_cancel(&mut self, _: JobId, _: symbiote_runtime::CancelSignal) {}

        fn producer_provenance(
            &self,
            _job: &symbiote_runtime::DispatchedJob<String>,
        ) -> symbiote_runtime::ProducerProvenance {
            symbiote_runtime::ProducerProvenance::Synthetic
        }

        fn poll_report(&mut self) -> Option<WorkerReport<String>> {
            None
        }

        fn poll_durable_report(&mut self) -> Option<WorkerReport<String>> {
            None
        }

        fn poll_sequenced_report(
            &mut self,
        ) -> Option<symbiote_runtime::SequencedWorkerReport<String>> {
            None
        }

        fn acknowledge_report(&mut self, _job: JobId) {}

        fn unacknowledged_report(&self) -> Option<WorkerReport<String>> {
            None
        }

        fn unacknowledged_report_seq(&self) -> Option<symbiote_runtime::JobReportSeq> {
            None
        }

        fn job_ownership(&self, job: JobId) -> symbiote_runtime::WorkerJobOwnership {
            if self.owned == Some(job) {
                symbiote_runtime::WorkerJobOwnership::Owned
            } else {
                symbiote_runtime::WorkerJobOwnership::Unknown
            }
        }

        fn next_job_deadline(
            &self,
            _target: symbiote_runtime::JobDeadlineTarget,
        ) -> Option<symbiote_runtime::EpochMillis> {
            use symbiote_runtime::ClockPort;

            Some(self.clock.now_epoch_millis().saturating_add_millis(self.timeout_ms))
        }

        fn current_epoch_millis(&self) -> Option<symbiote_runtime::EpochMillis> {
            use symbiote_runtime::ClockPort;

            Some(self.clock.now_epoch_millis())
        }

        fn session_binding(&self) -> Option<symbiote_runtime::SessionBinding> {
            None
        }

        fn retention_state(&self) -> symbiote_runtime::WorkerRetentionState {
            symbiote_runtime::WorkerRetentionState::Clean
        }

        fn verify_session_binding(
            &self,
            expected: symbiote_runtime::SessionBinding,
        ) -> Result<(), symbiote_runtime::WorkerSessionError> {
            symbiote_runtime::verify_worker_session_binding(
                self.session_binding(),
                self.retention_state(),
                expected,
            )
        }

        fn bind_session(
            &mut self,
            _binding: symbiote_runtime::SessionBinding,
        ) -> Result<(), symbiote_runtime::WorkerSessionError> {
            Ok(())
        }

        fn session_initial_context(&self) -> Option<&Context<String>> {
            None
        }

        fn verify_session_binding_with_context(
            &self,
            expected: symbiote_runtime::SessionBinding,
            initial_context: &Context<String>,
        ) -> Result<(), symbiote_runtime::WorkerSessionError> {
            symbiote_runtime::verify_worker_session_context_match(
                self.verify_session_binding(expected),
                self.session_binding(),
                self.session_initial_context().is_none_or(|ctx| ctx == initial_context),
                expected,
            )
        }

        fn bind_session_with_context(
            &mut self,
            binding: symbiote_runtime::SessionBinding,
            initial_context: &Context<String>,
        ) -> Result<(), symbiote_runtime::WorkerSessionError> {
            self.verify_session_binding_with_context(binding, initial_context)?;
            self.bind_session(binding)
        }

        fn restore_job_report_cursor(
            &mut self,
            _job: JobId,
            _cursor: symbiote_runtime::JobReportCursor,
        ) {
        }

        fn deliver_steering_guidance(
            &mut self,
            _job: JobId,
            _guidance: &[symbiote_runtime::SteeringGuidance],
        ) {
        }
    }

    #[test]
    fn crash_recovery_keeps_unowned_expired_job_in_doubt_preserving_deadline_and_capacity() {
        use std::sync::Arc;

        use symbiote_runtime::{EpochMillis, InMemoryEventLogStore, ManualClock, MonotonicInstant};

        let checked = (|| -> Option<()> {
            let origin = EpochMillis::from_millis(1_700_000_000_000);
            let clock = Arc::new(ManualClock::at_epoch(MonotonicInstant::ZERO, origin));
            let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
            let tag = GuardTag::const_new::<1>();
            let init = Context::try_new(vec!["goal".to_owned()]).ok()?;

            let mut coord = Coordinator::new(
                InMemoryEventLogStore::new(),
                InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                ClockedWorker::new(Arc::clone(&clock), 5_000, None),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                ContextStore::new(),
            );
            drop(coord.start_session(SessionId::const_new::<1>(), wf, init, tag).ok()?);
            // Tick 1: CreateJob, Tick 2: SubmitJob with durable deadline_epoch_ms = origin + 5_000.
            drop(coord.tick().ok()?);
            drop(coord.tick().ok()?);

            let job = JobId::const_new::<1>();
            let expected_deadline = origin.saturating_add_millis(5_000);
            assert_eq!(
                coord.view().job(job).and_then(|rec| rec.deadline_epoch_ms),
                Some(expected_deadline)
            );
            assert_eq!(coord.worker().dispatched_deadline, Some(expected_deadline));
            let persisted_store = coord.store().clone();
            let persisted_contexts = coord.contexts().clone();

            // Case 1: Crash and recover with a fresh unowned worker BEFORE deadline -> InDoubt.
            let before_clock = Arc::new(ManualClock::at_epoch(
                MonotonicInstant::ZERO,
                origin.saturating_add_millis(4_999),
            ));
            let mut rec_before = Coordinator::recover(
                persisted_store.clone(),
                InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                ClockedWorker::new(before_clock, 5_000, None),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                persisted_contexts.clone(),
            )
            .ok()?;
            drop(rec_before.tick().ok()?);
            assert_eq!(rec_before.view().job(job).map(JobRecord::phase), Some(JobPhase::InDoubt));
            assert_eq!(
                rec_before.view().job(job).and_then(|rec| rec.deadline_epoch_ms),
                Some(expected_deadline)
            );
            assert_eq!(rec_before.view().admission_count(), 1);

            // Case 2: Crash and recover AT/AFTER deadline -> STILL InDoubt (wall-clock expiry
            // does NOT prove physical stop, so capacity stays occupied and deadline is preserved).
            let after_clock = Arc::new(ManualClock::at_epoch(
                MonotonicInstant::ZERO,
                origin.saturating_add_millis(5_000),
            ));
            let mut rec_after = Coordinator::recover(
                persisted_store.clone(),
                InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                ClockedWorker::new(after_clock, 5_000, None),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                persisted_contexts.clone(),
            )
            .ok()?;
            let after_outcome = rec_after.tick().ok()?;
            assert_eq!(rec_after.view().job(job).map(JobRecord::phase), Some(JobPhase::InDoubt));
            assert_eq!(
                rec_after.view().job(job).and_then(|rec| rec.deadline_epoch_ms),
                Some(expected_deadline)
            );
            assert_eq!(rec_after.view().admission_count(), 1);
            assert!(matches!(
                after_outcome,
                TickOutcome::Progressed(acc)
                    if matches!(acc.payload(), Fact::JobInDoubt { job: doubted, .. } if *doubted == job)
            ));

            // Case 3: Surviving worker that still OWNS the job keeps ownership past deadline.
            let owned_clock = Arc::new(ManualClock::at_epoch(
                MonotonicInstant::ZERO,
                origin.saturating_add_millis(10_000),
            ));
            let mut rec_owned = Coordinator::recover(
                persisted_store,
                InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                ClockedWorker::new(owned_clock, 5_000, Some(job)),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                persisted_contexts,
            )
            .ok()?;
            assert!(matches!(rec_owned.tick(), Ok(TickOutcome::Blocked(_))));
            assert_eq!(rec_owned.view().job(job).map(JobRecord::phase), Some(JobPhase::Submitted));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn ordered_worker_port_preserves_durable_deadlines_through_coordinator() {
        use std::sync::Arc;

        use symbiote_runtime::{
            EpochMillis, InMemoryEventLogStore, ManualClock, MonotonicInstant, OrderedWorkerPort,
            WorkerPort,
        };

        let checked = (|| -> Option<()> {
            let origin = EpochMillis::from_millis(1_700_000_000_000);
            let clock = Arc::new(ManualClock::at_epoch(MonotonicInstant::ZERO, origin));
            let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
            let tag = GuardTag::const_new::<1>();
            let init = Context::try_new(vec!["goal".to_owned()]).ok()?;

            let mut coord = Coordinator::new(
                InMemoryEventLogStore::new(),
                InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                OrderedWorkerPort::new(ClockedWorker::new(Arc::clone(&clock), 5_000, None)),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                ContextStore::new(),
            );
            assert_eq!(coord.worker().current_epoch_millis(), Some(origin));
            drop(coord.start_session(SessionId::const_new::<1>(), wf, init, tag).ok()?);
            drop(coord.tick().ok()?);
            drop(coord.tick().ok()?);

            let job = JobId::const_new::<1>();
            let expected_deadline = origin.saturating_add_millis(5_000);
            assert_eq!(
                coord.view().job(job).and_then(|rec| rec.deadline_epoch_ms),
                Some(expected_deadline)
            );
            assert_eq!(coord.worker().inner().dispatched_deadline, Some(expected_deadline));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn crash_recovery_cancelled_in_doubt_job_stays_consistent_across_deadline_until_resolved() {
        use std::sync::Arc;

        use symbiote_runtime::{EpochMillis, InMemoryEventLogStore, ManualClock, MonotonicInstant};

        let checked = (|| -> Option<()> {
            let origin = EpochMillis::from_millis(1_700_000_000_000);
            let clock = Arc::new(ManualClock::at_epoch(MonotonicInstant::ZERO, origin));
            let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
            let tag = GuardTag::const_new::<1>();
            let init = Context::try_new(vec!["goal".to_owned()]).ok()?;

            let mut coord = Coordinator::new(
                InMemoryEventLogStore::new(),
                InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                ClockedWorker::new(clock, 5_000, None),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                ContextStore::new(),
            );
            drop(coord.start_session(SessionId::const_new::<1>(), wf, init, tag).ok()?);
            drop(coord.tick().ok()?);
            drop(coord.tick().ok()?);
            let job = JobId::const_new::<1>();
            drop(coord.request_cancel(job).ok()?);
            let cancel_store = coord.store().clone();
            let cancel_contexts = coord.contexts().clone();

            let mut rec_before = Coordinator::recover(
                cancel_store,
                InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                ClockedWorker::new(
                    Arc::new(ManualClock::at_epoch(
                        MonotonicInstant::ZERO,
                        origin.saturating_add_millis(4_999),
                    )),
                    5_000,
                    None,
                ),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                cancel_contexts.clone(),
            )
            .ok()?;
            drop(rec_before.tick().ok()?);
            assert_eq!(
                rec_before.view().job(job).map(|rec| (rec.phase(), rec.is_cancel_requested())),
                Some((JobPhase::InDoubt, true))
            );

            // Second recovery at expiry from rec_before's store stays InDoubt with capacity held
            // until the caller explicitly resolves cancellation via resolve_in_doubt_cancelled;
            // the coordinator checks job state and cancellation intent rather than observing
            // physical process termination directly.
            let mut rec_after = Coordinator::recover(
                rec_before.store().clone(),
                InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                ClockedWorker::new(
                    Arc::new(ManualClock::at_epoch(
                        MonotonicInstant::ZERO,
                        origin.saturating_add_millis(5_000),
                    )),
                    5_000,
                    None,
                ),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                cancel_contexts,
            )
            .ok()?;
            assert!(matches!(rec_after.tick(), Ok(TickOutcome::Blocked(_))));
            assert_eq!(rec_after.view().admission_count(), 1);
            drop(rec_after.resolve_in_doubt_cancelled(job).ok()?);
            assert_eq!(rec_after.view().job(job).map(JobRecord::phase), Some(JobPhase::Cancelled));
            assert_eq!(rec_after.view().admission_count(), 0);
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn ordered_worker_port_forwards_durable_job_deadlines_and_current_epoch_millis() {
        use std::sync::Arc;

        use symbiote_runtime::{
            EpochMillis, InMemoryEventLogStore, ManualClock, MonotonicInstant, OrderedWorkerPort,
            WorkerPort,
        };

        let checked = (|| -> Option<()> {
            let origin = EpochMillis::from_millis(1_700_000_000_000);
            let clock = Arc::new(ManualClock::at_epoch(MonotonicInstant::ZERO, origin));
            let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
            let tag = GuardTag::const_new::<1>();
            let init = Context::try_new(vec!["goal".to_owned()]).ok()?;

            let mut coord = Coordinator::new(
                InMemoryEventLogStore::new(),
                InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                OrderedWorkerPort::new(ClockedWorker::new(Arc::clone(&clock), 5_000, None)),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                ContextStore::new(),
            );
            drop(coord.start_session(SessionId::const_new::<425>(), wf, init, tag).ok()?);
            drop(coord.tick().ok()?);
            drop(coord.tick().ok()?);

            let job = JobId::const_new::<1>();
            let expected_deadline = origin.saturating_add_millis(5_000);
            assert_eq!(
                coord.view().job(job).and_then(|rec| rec.deadline_epoch_ms),
                Some(expected_deadline)
            );
            assert_eq!(coord.worker().inner().dispatched_deadline, Some(expected_deadline));
            assert_eq!(coord.worker().current_epoch_millis(), Some(origin));

            let after_clock = Arc::new(ManualClock::at_epoch(
                MonotonicInstant::ZERO,
                origin.saturating_add_millis(5_000),
            ));
            let mut recovered = Coordinator::recover(
                coord.store().clone(),
                InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                OrderedWorkerPort::new(ClockedWorker::new(after_clock, 5_000, None)),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                coord.contexts().clone(),
            )
            .ok()?;
            assert_eq!(
                recovered.worker().current_epoch_millis(),
                Some(origin.saturating_add_millis(5_000))
            );
            drop(recovered.tick().ok()?);
            assert_eq!(recovered.view().job(job).map(JobRecord::phase), Some(JobPhase::InDoubt));
            assert_eq!(
                recovered.view().job(job).and_then(|rec| rec.deadline_epoch_ms),
                Some(expected_deadline)
            );
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    fn make_rt25_mem_coord(
        cap: Capacity,
    ) -> Coordinator<
        String,
        symbiote_runtime::InMemoryEventLogStore,
        InMemoryPatternCatalog<CapabilityId, GuardTag>,
        ScriptedWorker,
        DeterministicEnv,
    > {
        Coordinator::new(
            symbiote_runtime::InMemoryEventLogStore::new(),
            InMemoryPatternCatalog::new(),
            ScriptedWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(cap, CausalFifoRanker),
            ContextStore::<String>::new(),
        )
    }

    type Rt25FileCoord = Coordinator<
        String,
        symbiote_runtime::FileEventLogStore,
        InMemoryPatternCatalog<CapabilityId, GuardTag>,
        ScriptedWorker,
        DeterministicEnv,
        CausalFifoRanker,
        symbiote_runtime::FileContextLog<String>,
    >;

    fn make_rt25_file_coord(dir: &TempSessionDir, cap: Capacity) -> Option<Rt25FileCoord> {
        let bundle = SessionPersistence::open(dir.path()).ok()?;
        let (ctx_log, ctx_store) = bundle.open_context_log::<String>().ok()?;
        Some(Coordinator::with_context_sink(
            bundle.open_event_log().ok()?,
            InMemoryPatternCatalog::new(),
            ScriptedWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(cap, CausalFifoRanker),
            ctx_store,
            ctx_log,
        ))
    }

    fn drive_rt25_fanin_to_validation_rejection<
        S: EventLogStore,
        C: symbiote_runtime::ContextStoreSink<String>,
    >(
        coord: &mut Coordinator<
            String,
            S,
            InMemoryPatternCatalog<CapabilityId, GuardTag>,
            ScriptedWorker,
            DeterministicEnv,
            CausalFifoRanker,
            C,
        >,
        wf: symbiote_petri::WorkflowNet<CapabilityId, GuardTag>,
        tag: GuardTag,
    ) -> Option<JobId> {
        use symbiote_context::MAX_CONTEXT_TOTAL_BYTES;
        use symbiote_kernel::FailureKind;

        drop(coord.start_session(SessionId::const_new::<3>(), wf, Context::empty(), tag).ok()?);
        let mut rejected_job = None;
        for _ in 0..32 {
            match coord.tick().ok()? {
                TickOutcome::Progressed(acc) => match acc.payload() {
                    Fact::JobSubmitted { job, .. } => {
                        let cap = coord.view().job(*job)?.capability.as_u16();
                        let delta = match cap {
                            2 => vec!["A".repeat(MAX_CONTEXT_TOTAL_BYTES / 2 + 1)],
                            3 => vec!["B".repeat(MAX_CONTEXT_TOTAL_BYTES / 2 + 1)],
                            _ => vec!["root".to_owned()],
                        };
                        coord.worker_mut().reports.push_back(WorkerReport::Started { job: *job });
                        coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                            job: *job,
                            outcome: tag,
                            context_delta: delta,
                            expansion: None,
                        });
                    }
                    Fact::JobFailed { job, reason: FailureKind::ValidationRejected, .. } => {
                        rejected_job = Some(*job);
                    }
                    _ => {}
                },
                TickOutcome::Idle | TickOutcome::Blocked(_) => return rejected_job,
                _ => return None,
            }
        }
        None
    }

    fn drive_rt25_comp_to_done<S: EventLogStore, C: symbiote_runtime::ContextStoreSink<String>>(
        coord: &mut Coordinator<
            String,
            S,
            InMemoryPatternCatalog<CapabilityId, GuardTag>,
            ScriptedWorker,
            DeterministicEnv,
            CausalFifoRanker,
            C,
        >,
        wf: symbiote_petri::WorkflowNet<CapabilityId, GuardTag>,
        tag: GuardTag,
    ) -> Option<usize> {
        use symbiote_context::MAX_CONTEXT_TOTAL_BYTES;
        use symbiote_kernel::CompositeEntryRejectionReason;

        drop(coord.start_session(SessionId::const_new::<4>(), wf, Context::empty(), tag).ok()?);
        let mut rejections = 0usize;
        for _ in 0..64 {
            match coord.tick().ok()? {
                TickOutcome::Progressed(acc) => match acc.payload() {
                    Fact::JobSubmitted { job, .. } => {
                        let cap = coord.view().job(*job)?.capability.as_u16();
                        let delta = match cap {
                            2 => vec!["A".repeat(MAX_CONTEXT_TOTAL_BYTES / 2 + 1)],
                            3 => vec!["B".repeat(MAX_CONTEXT_TOTAL_BYTES / 2 + 1)],
                            _ => vec![format!("cap-{cap}")],
                        };
                        coord.worker_mut().reports.push_back(WorkerReport::Started { job: *job });
                        coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                            job: *job,
                            outcome: tag,
                            context_delta: delta,
                            expansion: None,
                        });
                    }
                    Fact::CompositeEntryRejected {
                        reason: CompositeEntryRejectionReason::RecordTooLarge,
                        ..
                    } => {
                        rejections += 1;
                    }
                    _ => {}
                },
                TickOutcome::Completed(_) => return Some(rejections),
                _ => {}
            }
        }
        None
    }

    fn assert_rt25_worker_report_retires_cleanly<
        S: EventLogStore,
        C: symbiote_runtime::ContextStoreSink<String>,
    >(
        coord: &mut Coordinator<
            String,
            S,
            InMemoryPatternCatalog<CapabilityId, GuardTag>,
            ScriptedWorker,
            DeterministicEnv,
            CausalFifoRanker,
            C,
        >,
        wf: symbiote_petri::WorkflowNet<CapabilityId, GuardTag>,
        half: &str,
        tag: GuardTag,
    ) -> Option<()> {
        use symbiote_kernel::FailureKind;

        let init_half = Context::try_new(vec![half.to_owned()]).ok()?;
        let s2 = SessionId::const_new::<2>();
        drop(coord.start_session(s2, wf, init_half, tag).ok()?);
        let j1 = JobId::const_new::<1>();
        for _ in 0..2 {
            assert!(matches!(coord.tick(), Ok(TickOutcome::Progressed(_))));
        }
        coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
        coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
            job: j1,
            outcome: tag,
            context_delta: vec![half.to_owned()],
            expansion: None,
        });
        assert!(matches!(coord.tick(), Ok(TickOutcome::Progressed(_))));
        let ctx_count_before = coord.contexts().len();
        let retired = coord.tick().ok()?;
        assert!(matches!(
            retired,
            TickOutcome::Progressed(ref acc)
                if matches!(
                    acc.payload(),
                    Fact::JobFailed { job, reason: FailureKind::ValidationRejected, .. }
                        if *job == j1
                )
        ));
        assert_eq!(coord.view().job(j1).map(JobRecord::phase), Some(JobPhase::Failed));
        assert_eq!(coord.contexts().len(), ctx_count_before);
        // pending_report is cleared: subsequent tick does not wedge and cancel does not hit PendingWorkerReport.
        assert_eq!(coord.tick(), Ok(TickOutcome::Idle));
        assert!(!matches!(coord.request_cancel(j1), Err(RuntimeError::PendingWorkerReport(_))));
        Some(())
    }

    fn seed_rt25_recovered_running_stores(
        dir: &TempSessionDir,
        tag: GuardTag,
    ) -> Option<(symbiote_runtime::InMemoryEventLogStore, ContextStore<String>)> {
        use symbiote_atlas::fan_out_join;
        use symbiote_context::MAX_CONTEXT_TOTAL_BYTES;
        use symbiote_event_log::{EventId, Proposal};
        use symbiote_kernel::{Command, ExecutionState, ROOT_SCOPE_ID};
        use symbiote_petri::TransitionId;
        use symbiote_runtime::{ContextStoreSink, InMemoryEventLogStore};

        let recovered_wf = fan_out_join(
            CapabilityId::const_new::<1>(),
            vec![CapabilityId::const_new::<2>(), CapabilityId::const_new::<3>()],
            CapabilityId::const_new::<4>(),
        )
        .ok()?;
        let mut contexts = ContextStore::<String>::new();
        let c1 = contexts.intern(Context::empty()).ok()?;
        let c2 = contexts
            .intern(Context::try_new(vec!["x".repeat(MAX_CONTEXT_TOTAL_BYTES / 2 + 1)]).ok()?)
            .ok()?;
        let (j1, j2, j3, j4) = (
            JobId::const_new::<1>(),
            JobId::const_new::<2>(),
            JobId::const_new::<3>(),
            JobId::const_new::<4>(),
        );
        let mut state = ExecutionState::new();
        let mut mem_store = InMemoryEventLogStore::new();
        let bundle = SessionPersistence::open(dir.path()).ok()?;
        let mut file_store = bundle.open_event_log().ok()?;
        let (mut file_ctx_log, _) = bundle.open_context_log::<String>().ok()?;
        file_ctx_log.persist_context(c1, contexts.get(c1)?).ok()?;
        file_ctx_log.persist_context(c2, contexts.get(c2)?).ok()?;

        let mut seq = 1u64;
        let mut apply_both = |cmd: Command| -> Option<()> {
            let eid = EventId::try_new(1, seq).ok()?;
            seq += 1;
            let acc = state.apply_with_contexts(Proposal::new(eid, cmd), &contexts).ok()?;
            mem_store.persist_accepted(&acc).ok()?;
            file_store.persist_accepted(&acc).ok()?;
            Some(())
        };
        apply_both(Command::StartSession {
            session: SessionId::const_new::<250>(),
            workflow: recovered_wf,
            initial_context_id: c1,
            entry_outcome: tag,
            run_salt: None,
        })?;
        for (job, tr, out) in [
            (j1, TransitionId::const_new::<1>(), c1),
            (j2, TransitionId::const_new::<2>(), c2),
            (j3, TransitionId::const_new::<3>(), c2),
        ] {
            apply_both(Command::CreateJob {
                scope: ROOT_SCOPE_ID,
                job,
                transition: tr,
                selected_indices: vec![0],
            })?;
            apply_both(Command::SubmitJob {
                job,
                deadline_epoch_ms: None,
                producer_descriptor_id: None,
            })?;
            apply_both(Command::MarkRunning { job })?;
            apply_both(Command::ReportSuccess {
                job,
                outcome: tag,
                output_context_id: out,
                proposed_expansion: None,
            })?;
        }
        apply_both(Command::CreateJob {
            scope: ROOT_SCOPE_ID,
            job: j4,
            transition: TransitionId::const_new::<4>(),
            selected_indices: vec![0, 0],
        })?;
        apply_both(Command::SubmitJob {
            job: j4,
            deadline_epoch_ms: None,
            producer_descriptor_id: None,
        })?;
        apply_both(Command::MarkRunning { job: j4 })?;
        Some((mem_store, contexts))
    }

    fn assert_rt25_recovered_running_retires_cleanly(tag: GuardTag) -> Option<()> {
        use super::DurableAckWorker;
        use symbiote_kernel::FailureKind;
        use symbiote_runtime::WorkerPort;

        let dir_rec = TempSessionDir::new("rt25-recovered-running").ok()?;
        let (mem_rec_store, rec_contexts) = seed_rt25_recovered_running_stores(&dir_rec, tag)?;
        let j4 = JobId::const_new::<4>();
        let report = WorkerReport::Succeeded {
            job: j4,
            outcome: tag,
            context_delta: Vec::new(),
            expansion: None,
        };
        let mut mem_worker = DurableAckWorker::default();
        mem_worker.reports.push_back(report.clone());
        let mut mem_rec = Coordinator::recover(
            mem_rec_store,
            InMemoryPatternCatalog::new(),
            mem_worker,
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<4>(), CausalFifoRanker),
            rec_contexts,
        )
        .ok()?;
        let mem_outcome = mem_rec.tick().ok()?;
        assert!(matches!(
            mem_outcome,
            TickOutcome::Progressed(ref acc)
                if matches!(
                    acc.payload(),
                    Fact::JobFailed { job, reason: FailureKind::ValidationRejected, .. }
                        if *job == j4
                )
        ));
        assert_eq!(mem_rec.worker().unacknowledged_report(), None);

        let bundle_reopen = SessionPersistence::open(dir_rec.path()).ok()?;
        let file_store_reopen = bundle_reopen.open_event_log().ok()?;
        let (file_ctx_log_reopen, file_ctx_store_reopen) =
            bundle_reopen.open_context_log::<String>().ok()?;
        let mut file_worker = DurableAckWorker::default();
        file_worker.reports.push_back(report);
        let mut file_rec = Coordinator::recover_with_context_sink(
            file_store_reopen,
            InMemoryPatternCatalog::new(),
            file_worker,
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<4>(), CausalFifoRanker),
            file_ctx_store_reopen,
            file_ctx_log_reopen,
        )
        .ok()?;
        let file_outcome = file_rec.tick().ok()?;
        assert!(matches!(
            file_outcome,
            TickOutcome::Progressed(ref acc)
                if matches!(
                    acc.payload(),
                    Fact::JobFailed { job, reason: FailureKind::ValidationRejected, .. }
                        if *job == j4
                )
        ));
        assert_eq!(file_rec.worker().unacknowledged_report(), None);
        Some(())
    }

    /// Bound to `spec/features/runtime.feature` (`@RT-25`).
    #[test]
    fn rt_25_unified_context_byte_cap_parity_across_in_memory_and_durable_stores() {
        use symbiote_atlas::fan_out_join;
        use symbiote_context::{ContextError, MAX_CONTEXT_TOTAL_BYTES};

        let checked = (|| -> Option<()> {
            let tag = GuardTag::const_new::<1>();
            let wf_one = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;

            // 1. Oversized Context (> MAX_CONTEXT_TOTAL_BYTES) is rejected by construction
            //    before either in-memory or file-backed start_session can accept it.
            assert_eq!(
                Context::try_new(vec!["z".repeat(MAX_CONTEXT_TOTAL_BYTES), "!".to_owned()]),
                Err(ContextError::ByteLimitExceeded)
            );

            // 2. WorkerReport::Succeeded exceeding MAX_CONTEXT_TOTAL_BYTES retires cleanly with ValidationRejected.
            let dir_succ = TempSessionDir::new("rt25-succeeded-oversized").ok()?;
            let mut mem_succ = make_rt25_mem_coord(Capacity::const_new::<2>());
            let mut file_succ = make_rt25_file_coord(&dir_succ, Capacity::const_new::<2>())?;
            let half = "h".repeat(MAX_CONTEXT_TOTAL_BYTES / 2 + 1);
            assert_rt25_worker_report_retires_cleanly(&mut mem_succ, wf_one.clone(), &half, tag)?;
            assert_rt25_worker_report_retires_cleanly(&mut file_succ, wf_one, &half, tag)?;
            let file_succ_ctx_len = file_succ.contexts().len();
            drop(file_succ);
            let bundle_succ = SessionPersistence::open(dir_succ.path()).ok()?;
            let (_, recovered_succ_ctx) = bundle_succ.open_context_log::<String>().ok()?;
            assert_eq!(recovered_succ_ctx.len(), file_succ_ctx_len);

            // 3. Fan-in atomic join exceeding MAX_CONTEXT_TOTAL_BYTES retires cleanly before dispatch.
            let fan_wf = fan_out_join(
                CapabilityId::const_new::<1>(),
                vec![CapabilityId::const_new::<2>(), CapabilityId::const_new::<3>()],
                CapabilityId::const_new::<4>(),
            )
            .ok()?;
            let dir_fan = TempSessionDir::new("rt25-fanin-oversized").ok()?;
            let mut mem_fan = make_rt25_mem_coord(Capacity::const_new::<4>());
            let mut file_fan = make_rt25_file_coord(&dir_fan, Capacity::const_new::<4>())?;
            let mem_rejected =
                drive_rt25_fanin_to_validation_rejection(&mut mem_fan, fan_wf.clone(), tag)?;
            let file_rejected =
                drive_rt25_fanin_to_validation_rejection(&mut file_fan, fan_wf, tag)?;
            assert_eq!(mem_rejected, file_rejected);
            assert_eq!(mem_fan.view().job(mem_rejected)?.phase(), JobPhase::Failed);
            assert_eq!(file_fan.view().job(file_rejected)?.phase(), JobPhase::Failed);
            assert_eq!(mem_fan.worker().dispatched.len(), 3);
            assert_eq!(file_fan.worker().dispatched.len(), 3);

            // 4. Composite side-branch join exceeding MAX_CONTEXT_TOTAL_BYTES emits RecordTooLarge once.
            let comp_wf = build_composite_join_net()?;
            let dir_comp = TempSessionDir::new("rt25-composite-byte-cap").ok()?;
            let mut mem_comp = make_rt25_mem_coord(Capacity::const_new::<4>());
            let mut file_comp = make_rt25_file_coord(&dir_comp, Capacity::const_new::<4>())?;
            assert_eq!(drive_rt25_comp_to_done(&mut mem_comp, comp_wf.clone(), tag), Some(1));
            assert_eq!(drive_rt25_comp_to_done(&mut file_comp, comp_wf, tag), Some(1));

            // 5. Already-Running recovered two-branch join exceeding MAX_CONTEXT_TOTAL_BYTES
            //    retires cleanly with ValidationRejected without stranding pending_report.
            assert_rt25_recovered_running_retires_cleanly(tag)?;
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    /// Bound to `spec/features/runtime.feature` (`@RT-21`).
    #[test]
    fn rt_21_file_backed_recover_acknowledges_persisted_byte_overflow_rejection_without_refusal() {
        use super::DurableAckWorker;
        use symbiote_context::MAX_CONTEXT_TOTAL_BYTES;
        use symbiote_kernel::FailureKind;
        use symbiote_runtime::{
            JobReportSeq, OrderedWorkerPort, SequencedWorkerReport, TickKind, WorkerPort,
        };

        let checked = (|| -> Option<()> {
            let dir = TempSessionDir::new("rt21-byte-overflow-crash-ack").ok()?;
            let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
            let tag = GuardTag::const_new::<1>();
            let j1 = JobId::const_new::<1>();
            let (s1, s2) = (JobReportSeq::const_new::<1>(), JobReportSeq::const_new::<2>());

            let bundle = SessionPersistence::open(dir.path()).ok()?;
            let store = bundle.open_event_log().ok()?;
            let (ctx_log, ctx_store) = bundle.open_context_log::<String>().ok()?;
            let mut live = Coordinator::with_context_sink(
                store,
                InMemoryPatternCatalog::new(),
                OrderedWorkerPort::new(DurableAckWorker::default()),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                ctx_store,
                ctx_log,
            );
            drop(
                live.start_session(
                    SessionId::const_new::<371>(),
                    wf,
                    Context::try_new(vec!["a".to_owned()]).ok()?,
                    tag,
                )
                .ok()?,
            );
            assert_eq!(live.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            assert_eq!(live.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            assert_eq!(
                live.worker_mut().enqueue_sequenced_report(SequencedWorkerReport {
                    seq: s1,
                    report: WorkerReport::Started { job: j1 },
                }),
                Ok(())
            );
            assert_eq!(live.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

            let oversized_report = WorkerReport::Succeeded {
                job: j1,
                outcome: tag,
                context_delta: vec!["x".repeat(MAX_CONTEXT_TOTAL_BYTES)],
                expansion: None,
            };
            assert_eq!(
                live.worker_mut().enqueue_sequenced_report(SequencedWorkerReport {
                    seq: s2,
                    report: oversized_report.clone(),
                }),
                Ok(())
            );
            let mut pre_ack_worker = live.worker().clone();
            assert_eq!(pre_ack_worker.poll_durable_report(), Some(oversized_report));

            // Persist JobFailed(ValidationRejected) with durable cursor, then drop before acking.
            let outcome = live.tick().ok()?;
            assert!(matches!(
                outcome,
                TickOutcome::Progressed(ref acc)
                    if matches!(
                        acc.payload(),
                        Fact::JobFailed { job, reason: FailureKind::ValidationRejected, .. }
                            if *job == j1
                    )
            ));
            let rejected_before = live.store().load_snapshot().ok()?.rejected.len();
            drop(live);

            // Sequenced FileEventLogStore recovery auto-acknowledges via durable cursor authority.
            let reopened = SessionPersistence::open(dir.path()).ok()?;
            let reopened_store = reopened.open_event_log().ok()?;
            let (reopened_ctx_log, reopened_ctx_store) =
                reopened.open_context_log::<String>().ok()?;
            let mut recovered = Coordinator::recover_with_context_sink(
                reopened_store,
                InMemoryPatternCatalog::new(),
                pre_ack_worker,
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                reopened_ctx_store,
                reopened_ctx_log,
            )
            .ok()?;
            assert_eq!(recovered.worker().unacknowledged_report(), None);
            assert_eq!(recovered.tick(), Ok(TickOutcome::Idle));
            assert_eq!(recovered.store().load_snapshot().ok()?.rejected.len(), rejected_before);
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn file_backed_unsequenced_validation_rejected_fails_closed_on_recovery() {
        use super::DurableAckWorker;
        use symbiote_context::MAX_CONTEXT_TOTAL_BYTES;
        use symbiote_runtime::{TickKind, WorkerPort};

        let checked = (|| -> Option<()> {
            let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
            let tag = GuardTag::const_new::<1>();
            let j1 = JobId::const_new::<1>();
            let dir1 = TempSessionDir::new("rt21-unseq-val-fail-closed").ok()?;
            let b1 = SessionPersistence::open(dir1.path()).ok()?;
            let (cl1, cs1) = b1.open_context_log::<String>().ok()?;
            let mut live1 = Coordinator::with_context_sink(
                b1.open_event_log().ok()?,
                InMemoryPatternCatalog::new(),
                DurableAckWorker::default(),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                cs1,
                cl1,
            );
            drop(
                live1
                    .start_session(
                        SessionId::const_new::<372>(),
                        wf,
                        Context::try_new(vec!["a".to_owned()]).ok()?,
                        tag,
                    )
                    .ok()?,
            );
            for _ in 0..2 {
                assert_eq!(live1.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            }
            live1.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
            assert_eq!(live1.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            let oversized = WorkerReport::Succeeded {
                job: j1,
                outcome: tag,
                context_delta: vec!["x".repeat(MAX_CONTEXT_TOTAL_BYTES)],
                expansion: None,
            };
            live1.worker_mut().reports.push_back(oversized.clone());
            let mut unseq_before_ack = live1.worker().clone();
            assert_eq!(unseq_before_ack.poll_durable_report(), Some(oversized));
            assert_eq!(live1.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            drop(live1);

            let reopened = SessionPersistence::open(dir1.path()).ok()?;
            let (reopened_ctx_log, reopened_ctx_store) =
                reopened.open_context_log::<String>().ok()?;
            let mut recovered = Coordinator::recover_with_context_sink(
                reopened.open_event_log().ok()?,
                InMemoryPatternCatalog::new(),
                unseq_before_ack,
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                reopened_ctx_store,
                reopened_ctx_log,
            )
            .ok()?;
            assert!(recovered.worker().unacknowledged_report().is_some());
            assert_eq!(recovered.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    struct DigestlessStore<S> {
        inner: S,
    }

    impl<S: symbiote_runtime::EventLogStore> symbiote_runtime::EventLogStore for DigestlessStore<S> {
        fn load_snapshot(
            &self,
        ) -> Result<symbiote_runtime::EventLogSnapshot, symbiote_runtime::StoreError> {
            self.inner.load_snapshot()
        }

        fn persist_accepted(
            &mut self,
            event: &symbiote_event_log::Accepted<Fact>,
        ) -> Result<(), symbiote_runtime::StoreError> {
            self.inner.persist_accepted(event)
        }

        fn persist_accepted_with_metadata(
            &mut self,
            event: &symbiote_event_log::Accepted<Fact>,
            _metadata: &symbiote_runtime::AcceptedReportMetadata,
        ) -> Result<(), symbiote_runtime::StoreError> {
            self.inner.persist_accepted(event)
        }

        fn accepted_report_metadata(
            &self,
            _event_id: symbiote_event_log::EventId,
        ) -> Option<symbiote_runtime::AcceptedReportMetadata> {
            None
        }

        fn persist_rejected(
            &mut self,
            id: symbiote_event_log::EventId,
            reason: &str,
        ) -> Result<(), symbiote_runtime::StoreError> {
            self.inner.persist_rejected(id, reason)
        }

        fn persist_rejected_with_cursor(
            &mut self,
            id: symbiote_event_log::EventId,
            reason: &str,
            _cursor: Option<(JobId, symbiote_runtime::JobReportCursor)>,
        ) -> Result<(), symbiote_runtime::StoreError> {
            self.inner.persist_rejected(id, reason)
        }

        fn persist_job_report_cursor(
            &mut self,
            _job: JobId,
            _next_expected: symbiote_runtime::JobReportCursor,
        ) -> Result<(), symbiote_runtime::StoreError> {
            Ok(())
        }

        fn job_report_cursors(
            &self,
        ) -> std::collections::BTreeMap<JobId, symbiote_runtime::JobReportCursor> {
            std::collections::BTreeMap::new()
        }
    }

    #[test]
    fn digestless_validation_rejected_recovery_requires_durable_original_evidence() {
        use super::DurableAckWorker;
        use symbiote_context::MAX_CONTEXT_TOTAL_BYTES;
        use symbiote_runtime::{TickKind, WorkerPort};

        let checked = (|| -> Option<()> {
            let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
            let tag = GuardTag::const_new::<1>();
            let j1 = JobId::const_new::<1>();

            let dir = TempSessionDir::new("rt21-digestless-val-rej").ok()?;
            let persistence = SessionPersistence::open(dir.path()).ok()?;
            let (ctx_log, ctx_store) = persistence.open_context_log::<String>().ok()?;
            let mut live = Coordinator::with_context_sink(
                persistence.open_event_log().ok()?,
                InMemoryPatternCatalog::new(),
                DurableAckWorker::default(),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                ctx_store,
                ctx_log,
            );
            drop(
                live.start_session(
                    SessionId::const_new::<374>(),
                    wf,
                    Context::try_new(vec!["a".to_owned()]).ok()?,
                    tag,
                )
                .ok()?,
            );
            for _ in 0..2 {
                assert_eq!(live.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            }
            live.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
            assert_eq!(live.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            let oversized = WorkerReport::Succeeded {
                job: j1,
                outcome: tag,
                context_delta: vec!["x".repeat(MAX_CONTEXT_TOTAL_BYTES)],
                expansion: None,
            };
            live.worker_mut().reports.push_back(oversized.clone());
            let mut unseq_before_ack = live.worker().clone();
            assert_eq!(unseq_before_ack.poll_durable_report(), Some(oversized));
            assert_eq!(live.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

            // Even on the live Coordinator, replacing the worker with a DIFFERENT
            // byte-overflowing Succeeded report MUST NOT auto-ack via ValidationRejected.
            let mut forged_worker = live.worker().clone();
            let forged_oversized = WorkerReport::Succeeded {
                job: j1,
                outcome: tag,
                context_delta: vec!["y".repeat(MAX_CONTEXT_TOTAL_BYTES)],
                expansion: None,
            };
            forged_worker.reports.push_back(forged_oversized.clone());
            assert_eq!(forged_worker.poll_durable_report(), Some(forged_oversized));
            *live.worker_mut() = forged_worker;
            assert!(live.worker().unacknowledged_report().is_some());
            assert_eq!(live.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));
            drop(live);

            // Fresh digestless reopen (accepted_report_metadata == None) fails closed.
            let reopened = SessionPersistence::open(dir.path()).ok()?;
            let (reopened_log, reopened_store) = reopened.open_context_log::<String>().ok()?;
            let digestless = DigestlessStore { inner: reopened.open_event_log().ok()? };
            let mut recovered = Coordinator::recover_with_context_sink(
                digestless,
                InMemoryPatternCatalog::new(),
                unseq_before_ack,
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                reopened_store,
                reopened_log,
            )
            .ok()?;
            assert!(recovered.worker().unacknowledged_report().is_some());
            assert_eq!(recovered.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn digestless_succeeded_recovery_exercises_extend_checked_bytes_on_overflow() {
        use super::DurableAckWorker;
        use symbiote_context::MAX_CONTEXT_TOTAL_BYTES;
        use symbiote_runtime::{TickKind, WorkerPort};

        let checked = (|| -> Option<()> {
            let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
            let tag = GuardTag::const_new::<1>();
            let j1 = JobId::const_new::<1>();
            let oversized = WorkerReport::Succeeded {
                job: j1,
                outcome: tag,
                context_delta: vec!["x".repeat(MAX_CONTEXT_TOTAL_BYTES)],
                expansion: None,
            };

            let dir = TempSessionDir::new("rt21-digestless-succeeded-overflow").ok()?;
            let persistence = SessionPersistence::open(dir.path()).ok()?;
            let (ctx_log, ctx_store) = persistence.open_context_log::<String>().ok()?;
            let mut live = Coordinator::with_context_sink(
                persistence.open_event_log().ok()?,
                InMemoryPatternCatalog::new(),
                DurableAckWorker::default(),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                ctx_store,
                ctx_log,
            );
            drop(
                live.start_session(
                    SessionId::const_new::<375>(),
                    wf,
                    Context::try_new(vec!["a".to_owned()]).ok()?,
                    tag,
                )
                .ok()?,
            );
            for _ in 0..2 {
                assert_eq!(live.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            }
            live.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
            assert_eq!(live.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            live.worker_mut().reports.push_back(WorkerReport::Succeeded {
                job: j1,
                outcome: tag,
                context_delta: vec!["small".to_owned()],
                expansion: None,
            });
            assert_eq!(live.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            let mut overflow_worker = live.worker().clone();
            drop(live);
            overflow_worker.reports.push_back(oversized.clone());
            assert_eq!(overflow_worker.poll_durable_report(), Some(oversized));

            let reopened = SessionPersistence::open(dir.path()).ok()?;
            let (reopened_log, reopened_store) = reopened.open_context_log::<String>().ok()?;
            let digestless = DigestlessStore { inner: reopened.open_event_log().ok()? };
            let mut recovered = Coordinator::recover_with_context_sink(
                digestless,
                InMemoryPatternCatalog::new(),
                overflow_worker,
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                reopened_store,
                reopened_log,
            )
            .ok()?;
            assert!(recovered.worker().unacknowledged_report().is_some());
            assert_eq!(recovered.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn file_backed_job_report_seq_max_persists_exhausted_cursor_across_reopen() {
        use super::DurableAckWorker;
        use symbiote_runtime::{
            JobReportCursor, JobReportSeq, OrderedWorkerPort, ReportOrderError,
            SequencedWorkerReport, TickKind, WorkerPort,
        };

        let checked = (|| -> Option<()> {
            let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
            let tag = GuardTag::const_new::<1>();
            let j1 = JobId::const_new::<1>();
            let dir2 = TempSessionDir::new("rt-seq-max-exhausted-disk").ok()?;
            let b2 = SessionPersistence::open(dir2.path()).ok()?;
            let (cl2, cs2) = b2.open_context_log::<String>().ok()?;
            let mut live2 = Coordinator::with_context_sink(
                b2.open_event_log().ok()?,
                InMemoryPatternCatalog::new(),
                OrderedWorkerPort::new(DurableAckWorker::default()),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                cs2,
                cl2,
            );
            drop(
                live2
                    .start_session(SessionId::const_new::<373>(), wf, Context::empty(), tag)
                    .ok()?,
            );
            for _ in 0..2 {
                assert_eq!(live2.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            }
            live2.worker_mut().restore_job_cursor(j1, JobReportCursor::Next(JobReportSeq::MAX));
            assert_eq!(
                live2.worker_mut().enqueue_sequenced_report(SequencedWorkerReport {
                    seq: JobReportSeq::MAX,
                    report: WorkerReport::Started { job: j1 },
                }),
                Ok(())
            );
            let mut seq_before_ack = live2.worker().clone();
            assert_eq!(
                seq_before_ack.poll_durable_report(),
                Some(WorkerReport::Started { job: j1 })
            );
            assert_eq!(live2.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            assert_eq!(
                live2.store().job_report_cursors().get(&j1),
                Some(&JobReportCursor::Exhausted)
            );
            drop(live2);

            let reopened = SessionPersistence::open(dir2.path()).ok()?;
            let (reopened_ctx_log, reopened_ctx_store) =
                reopened.open_context_log::<String>().ok()?;
            let mut recovered = Coordinator::recover_with_context_sink(
                reopened.open_event_log().ok()?,
                InMemoryPatternCatalog::new(),
                seq_before_ack,
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                reopened_ctx_store,
                reopened_ctx_log,
            )
            .ok()?;
            assert_eq!(recovered.worker().unacknowledged_report(), None);
            assert_eq!(
                recovered.worker_mut().enqueue_sequenced_report(SequencedWorkerReport {
                    seq: JobReportSeq::MAX,
                    report: WorkerReport::Started { job: j1 },
                }),
                Err(ReportOrderError::SequenceExhausted { job: j1 })
            );
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }
}

fn build_cancel_split_workflow() -> Option<WorkflowNet<CapabilityId, GuardTag>> {
    let (p_entry, p_a, p_b, p_side, p_exit) = (
        PlaceId::const_new::<1>(),
        PlaceId::const_new::<2>(),
        PlaceId::const_new::<3>(),
        PlaceId::const_new::<4>(),
        PlaceId::const_new::<5>(),
    );
    let t_split = Transition::try_atomic(
        TransitionId::const_new::<1>(),
        vec![InputPort::dependency(p_entry, None)],
        vec![p_a, p_b],
        CapabilityId::const_new::<1>(),
    )
    .ok()?;
    let t_side = Transition::try_atomic(
        TransitionId::const_new::<2>(),
        vec![InputPort::dependency(p_a, None)],
        vec![p_side],
        CapabilityId::const_new::<2>(),
    )
    .ok()?;
    let t_main = Transition::try_atomic(
        TransitionId::const_new::<3>(),
        vec![InputPort::dependency(p_b, None)],
        vec![p_exit],
        CapabilityId::const_new::<3>(),
    )
    .ok()?;
    WorkflowNet::try_new(
        PetriNet::try_new(vec![p_entry, p_a, p_b, p_side, p_exit], vec![t_split, t_side, t_main])
            .ok()?,
        p_entry,
        p_exit,
        vec![p_side],
    )
    .ok()
}

#[test]
fn resolve_in_doubt_cancelled_unblocks_session_after_crash_between_cancel_request_and_ack() {
    let checked = (|| -> Option<()> {
        let wf = build_cancel_split_workflow()?;
        let tag = GuardTag::const_new::<1>();
        let (j1, j2, j3) =
            (JobId::const_new::<1>(), JobId::const_new::<2>(), JobId::const_new::<3>());
        let mut before = new_coordinator(InMemoryPatternCatalog::new(), 1);
        before
            .start_session(
                SessionId::const_new::<420>(),
                wf,
                Context::try_new(vec!["goal".to_owned()]).ok()?,
                tag,
            )
            .ok()?;
        tick_progressed(&mut before, 2);
        before.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
        before.worker_mut().reports.push_back(WorkerReport::Succeeded {
            job: j1,
            outcome: tag,
            context_delta: vec!["split".to_owned()],
            expansion: None,
        });
        tick_progressed(&mut before, 2);
        tick_progressed(&mut before, 3); // create j2, create j3, submit j2
        before.worker_mut().reports.push_back(WorkerReport::Started { job: j2 });
        tick_progressed(&mut before, 1);
        assert_eq!(before.view().job(j2).map(JobRecord::phase), Some(JobPhase::Running));
        before.request_cancel(j2).ok()?;

        // Crash before CancelAcknowledged and restart with a fresh unowning worker:
        // j2 moves to (InDoubt, cancel_requested = true), holding capacity 1.
        let mut after = Coordinator::recover(
            before.store().clone(),
            InMemoryPatternCatalog::new(),
            ScriptedWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            before.contexts().clone(),
        )
        .ok()?;
        tick_progressed(&mut after, 1);
        assert_eq!(
            after.view().job(j2).map(|r| (r.phase(), r.is_cancel_requested())),
            Some((JobPhase::InDoubt, true))
        );
        assert_eq!(after.tick().map(|o| o.kind()), Ok(TickKind::Blocked));

        after.resolve_in_doubt_cancelled(j2).ok()?;
        assert_eq!(after.view().job(j2).map(JobRecord::phase), Some(JobPhase::Cancelled));
        assert_eq!(after.view().admission_count(), 0);

        tick_progressed(&mut after, 1); // submits j3
        after.worker_mut().reports.push_back(WorkerReport::Started { job: j3 });
        after.worker_mut().reports.push_back(WorkerReport::Succeeded {
            job: j3,
            outcome: tag,
            context_delta: vec!["main-done".to_owned()],
            expansion: None,
        });
        tick_progressed(&mut after, 2);
        assert!(matches!(after.tick().ok()?, TickOutcome::Completed(_)));
        assert_eq!(
            ExecutionState::replay(after.store().accepted()).map(|st| st
                .view()
                .event_log()
                .accepted()
                .to_vec()),
            Ok(after.view().event_log().accepted().to_vec())
        );
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn ordered_worker_port_holds_out_of_order_succeeded_across_recovery_until_started_arrives() {
    use symbiote_runtime::{JobReportSeq, OrderedWorkerPort, SequencedWorkerReport};

    let checked = (|| -> Option<()> {
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let tag = GuardTag::const_new::<1>();
        let j1 = JobId::const_new::<1>();
        let mut before = Coordinator::new(
            InMemoryEventLogStore::new(),
            InMemoryPatternCatalog::new(),
            OrderedWorkerPort::new(DurableAckWorker::default()),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            ContextStore::<String>::new(),
        );
        before
            .start_session(
                SessionId::const_new::<421>(),
                wf,
                Context::try_new(vec!["goal".to_owned()]).ok()?,
                tag,
            )
            .ok()?;
        assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

        // Succeeded(seq=2) arrives BEFORE Started(seq=1): held durably without refusal.
        before
            .worker_mut()
            .enqueue_sequenced_report(SequencedWorkerReport {
                seq: JobReportSeq::const_new::<2>(),
                report: WorkerReport::Succeeded {
                    job: j1,
                    outcome: tag,
                    context_delta: vec!["ordered-ok".to_owned()],
                    expansion: None,
                },
            })
            .ok()?;
        assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Blocked));
        assert_eq!(before.view().event_log().rejected().len(), 0);
        assert_eq!(before.view().job(j1).map(JobRecord::phase), Some(JobPhase::Submitted));

        // Crash and recover while Succeeded(seq=2) is still held: job stays Owned, not InDoubt.
        let mut after = Coordinator::recover(
            before.store().clone(),
            InMemoryPatternCatalog::new(),
            before.worker().clone(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            before.contexts().clone(),
        )
        .ok()?;
        assert_eq!(after.tick().map(|o| o.kind()), Ok(TickKind::Blocked));
        assert_eq!(after.view().job(j1).map(JobRecord::phase), Some(JobPhase::Submitted));

        // Started(seq=1) arrives: Coordinator delivers Started then Succeeded and completes.
        after
            .worker_mut()
            .enqueue_sequenced_report(SequencedWorkerReport {
                seq: JobReportSeq::const_new::<1>(),
                report: WorkerReport::Started { job: j1 },
            })
            .ok()?;
        assert_eq!(after.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(after.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        let items = match after.tick().ok()? {
            TickOutcome::Completed(toks) => {
                after.contexts().get(*toks.first()?.data())?.items().to_vec()
            }
            _ => return None,
        };
        assert_eq!(items, vec!["goal".to_owned(), "ordered-ok".to_owned()]);
        assert_eq!(after.view().event_log().rejected().len(), 0);
        assert_eq!(
            ExecutionState::replay(after.store().accepted()).map(|st| st
                .view()
                .event_log()
                .accepted()
                .to_vec()),
            Ok(after.view().event_log().accepted().to_vec())
        );
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn ordered_worker_port_rejects_cross_session_inner_worker_swap_despite_distinct_salts() {
    use symbiote_runtime::{
        JobReportSeq, OrderedWorkerPort, SequencedWorkerReport, SessionRunSalt,
    };

    let checked = (|| -> Option<()> {
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let tag = GuardTag::const_new::<1>();
        let j1 = JobId::const_new::<1>();
        let sid = SessionId::const_new::<422>();

        let mut a = Coordinator::new(
            InMemoryEventLogStore::new(),
            InMemoryPatternCatalog::new(),
            OrderedWorkerPort::new(DurableAckWorker::default()),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            ContextStore::<String>::new(),
        )
        .with_run_salt(SessionRunSalt::const_new::<11>())
        .ok()?;
        a.start_session(sid, wf.clone(), Context::empty(), tag).ok()?;
        assert_eq!(a.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(a.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

        let mut b = Coordinator::new(
            InMemoryEventLogStore::new(),
            InMemoryPatternCatalog::new(),
            OrderedWorkerPort::new(DurableAckWorker::default()),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            ContextStore::<String>::new(),
        )
        .with_run_salt(SessionRunSalt::const_new::<22>())
        .ok()?;
        b.start_session(sid, wf, Context::empty(), tag).ok()?;
        assert_eq!(b.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(b.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

        a.worker_mut()
            .enqueue_sequenced_report(SequencedWorkerReport {
                seq: JobReportSeq::const_new::<1>(),
                report: WorkerReport::Started { job: j1 },
            })
            .ok()?;
        a.worker_mut()
            .enqueue_sequenced_report(SequencedWorkerReport {
                seq: JobReportSeq::const_new::<2>(),
                report: WorkerReport::Succeeded {
                    job: j1,
                    outcome: tag,
                    context_delta: vec!["from-session-A".to_owned()],
                    expansion: None,
                },
            })
            .ok()?;

        // Exchange inner workers via inner_mut(): wrapper A holds A's reports + B's inner.
        let mut wrapper_a_with_b_inner = a.worker().clone();
        *wrapper_a_with_b_inner.inner_mut() = b.worker().inner().clone();

        let binding_a = a.session_binding()?;
        let binding_b = b.session_binding()?;
        assert_ne!(binding_a, binding_b);

        // Recovering B with wrapper_a_with_b_inner MUST fail closed with WorkerSessionMismatch.
        let rec_b = Coordinator::recover(
            b.store().clone(),
            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
            wrapper_a_with_b_inner.clone(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            b.contexts().clone(),
        );
        assert_eq!(
            rec_b.err(),
            Some(RuntimeError::WorkerSessionMismatch {
                expected: Some(binding_b),
                actual: binding_a,
            })
        );

        // Recovering A with wrapper_a_with_b_inner ALSO fails closed due to B's inner worker.
        let rec_a = Coordinator::recover(
            a.store().clone(),
            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
            wrapper_a_with_b_inner,
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            a.contexts().clone(),
        );
        assert_eq!(
            rec_a.err(),
            Some(RuntimeError::WorkerSessionMismatch {
                expected: Some(binding_a),
                actual: binding_b,
            })
        );
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn ordered_worker_port_rejects_premature_report_for_undispatched_created_job() {
    use symbiote_runtime::{
        JobReportSeq, OrderedWorkerPort, ReportOrderError, SequencedWorkerReport,
    };

    let checked = (|| -> Option<()> {
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let tag = GuardTag::const_new::<1>();
        let j1 = JobId::const_new::<1>();
        let mut coord = Coordinator::new(
            InMemoryEventLogStore::new(),
            InMemoryPatternCatalog::new(),
            OrderedWorkerPort::new(DurableAckWorker::default()),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            ContextStore::<String>::new(),
        );
        coord.start_session(SessionId::const_new::<423>(), wf, Context::empty(), tag).ok()?;
        // Tick 1: CreateJob(1) only; j1 is Created and NOT yet dispatched.
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.view().job(j1).map(JobRecord::phase), Some(JobPhase::Created));

        // Premature Failed(seq=2) for undispatched j1 is rejected instead of poisoning the buffer.
        assert_eq!(
            coord.worker_mut().enqueue_sequenced_report(SequencedWorkerReport {
                seq: JobReportSeq::const_new::<2>(),
                report: WorkerReport::Failed { job: j1, reason: FailureKind::CapabilityError },
            }),
            Err(ReportOrderError::UndispatchedJob { job: j1 })
        );

        // Tick 2 submits and dispatches j1; legitimate Started(1) + Succeeded(2) complete cleanly.
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.view().job(j1).map(JobRecord::phase), Some(JobPhase::Submitted));
        coord
            .worker_mut()
            .enqueue_sequenced_report(SequencedWorkerReport {
                seq: JobReportSeq::const_new::<1>(),
                report: WorkerReport::Started { job: j1 },
            })
            .ok()?;
        coord
            .worker_mut()
            .enqueue_sequenced_report(SequencedWorkerReport {
                seq: JobReportSeq::const_new::<2>(),
                report: WorkerReport::Succeeded {
                    job: j1,
                    outcome: tag,
                    context_delta: vec!["clean-ok".to_owned()],
                    expansion: None,
                },
            })
            .ok()?;
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.view().job(j1).map(JobRecord::phase), Some(JobPhase::Succeeded));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Completed));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn ordered_worker_port_restores_sequence_cursor_on_fresh_recovery_and_blocks_inner_bypass() {
    use symbiote_runtime::{JobReportSeq, OrderedWorkerPort, SequencedWorkerReport};

    let checked = (|| -> Option<()> {
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let tag = GuardTag::const_new::<1>();
        let j1 = JobId::const_new::<1>();
        let mut before = Coordinator::new(
            InMemoryEventLogStore::new(),
            InMemoryPatternCatalog::new(),
            OrderedWorkerPort::new(DurableAckWorker::default()),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            ContextStore::<String>::new(),
        );
        before.start_session(SessionId::const_new::<424>(), wf, Context::empty(), tag).ok()?;
        assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

        // Unsequenced inner report MUST NOT bypass OrderedWorkerPort's authoritative orderer.
        before.worker_mut().inner_mut().reports.push_back(WorkerReport::Started { job: j1 });
        assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Blocked));
        assert_eq!(before.view().job(j1).map(JobRecord::phase), Some(JobPhase::Submitted));

        // Persist and acknowledge legitimate Started(seq=1).
        before
            .worker_mut()
            .enqueue_sequenced_report(SequencedWorkerReport {
                seq: JobReportSeq::const_new::<1>(),
                report: WorkerReport::Started { job: j1 },
            })
            .ok()?;
        assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(before.view().job(j1).map(JobRecord::phase), Some(JobPhase::Running));
        assert_eq!(
            before.worker().orderer().last_acknowledged_seq(j1),
            Some(JobReportSeq::const_new::<1>())
        );

        // Recover with a FRESH OrderedWorkerPort::new(...) and deliver outstanding Succeeded(seq=2).
        let mut after = Coordinator::recover(
            before.store().clone(),
            InMemoryPatternCatalog::new(),
            OrderedWorkerPort::new(DurableAckWorker::default()),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            before.contexts().clone(),
        )
        .ok()?;
        assert_eq!(
            after.worker().orderer().next_expected_seq(j1),
            Some(JobReportSeq::const_new::<2>())
        );
        after
            .worker_mut()
            .enqueue_sequenced_report(SequencedWorkerReport {
                seq: JobReportSeq::const_new::<2>(),
                report: WorkerReport::Succeeded {
                    job: j1,
                    outcome: tag,
                    context_delta: vec!["recovered-seq-2".to_owned()],
                    expansion: None,
                },
            })
            .ok()?;
        assert_eq!(after.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(after.view().job(j1).map(JobRecord::phase), Some(JobPhase::Succeeded));
        assert_eq!(after.tick().map(|o| o.kind()), Ok(TickKind::Completed));
        assert_eq!(after.view().event_log().rejected().len(), 0);
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[cfg(feature = "serde")]
#[test]
fn ordered_worker_port_recovers_past_refused_report_across_reopened_file_store() {
    use symbiote_runtime::{
        FileEventLogStore, JobReportSeq, OrderedWorkerPort, SequencedWorkerReport,
    };

    struct ScopedDir(std::path::PathBuf);
    impl Drop for ScopedDir {
        fn drop(&mut self) {
            drop(std::fs::remove_dir_all(&self.0));
        }
    }

    let checked = (|| -> Option<()> {
        let dir_path = std::env::temp_dir().join(format!(
            "symbiote-pass46-cursor-{}-{}",
            std::process::id(),
            425u64
        ));
        drop(std::fs::remove_dir_all(&dir_path));
        std::fs::create_dir_all(&dir_path).ok()?;
        let dir = ScopedDir(dir_path);

        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let tag = GuardTag::const_new::<1>();
        let j1 = JobId::const_new::<1>();

        let contexts_snapshot = {
            let store = FileEventLogStore::open(&dir.0).ok()?;
            let mut before = Coordinator::new(
                store,
                InMemoryPatternCatalog::new(),
                OrderedWorkerPort::new(DurableAckWorker::default()),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                ContextStore::<String>::new(),
            );
            before.start_session(SessionId::const_new::<425>(), wf, Context::empty(), tag).ok()?;
            assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            before
                .worker_mut()
                .enqueue_sequenced_report(SequencedWorkerReport {
                    seq: JobReportSeq::const_new::<1>(),
                    report: WorkerReport::Started { job: j1 },
                })
                .ok()?;
            assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            before
                .worker_mut()
                .enqueue_sequenced_report(SequencedWorkerReport {
                    seq: JobReportSeq::const_new::<2>(),
                    report: WorkerReport::Started { job: j1 },
                })
                .ok()?;
            assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));
            before.contexts().clone()
        };

        let reopened_store = FileEventLogStore::open(&dir.0).ok()?;
        let mut after = Coordinator::recover(
            reopened_store,
            InMemoryPatternCatalog::new(),
            OrderedWorkerPort::new(DurableAckWorker::default()),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            contexts_snapshot,
        )
        .ok()?;
        assert_eq!(
            after.worker().orderer().next_expected_seq(j1),
            Some(JobReportSeq::const_new::<3>())
        );
        after
            .worker_mut()
            .enqueue_sequenced_report(SequencedWorkerReport {
                seq: JobReportSeq::const_new::<3>(),
                report: WorkerReport::Succeeded {
                    job: j1,
                    outcome: tag,
                    context_delta: vec!["recovered-seq-3".to_owned()],
                    expansion: None,
                },
            })
            .ok()?;
        assert_eq!(after.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(after.view().job(j1).map(JobRecord::phase), Some(JobPhase::Succeeded));
        assert_eq!(after.tick().map(|o| o.kind()), Ok(TickKind::Completed));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[derive(Clone, Default)]
struct OwningInnerWorker {
    inner: DurableAckWorker,
    owned_jobs: std::collections::BTreeSet<JobId>,
}

impl WorkerPort<String> for OwningInnerWorker {
    fn dispatch(&mut self, job: DispatchedJob<String>) -> Result<(), WorkerError> {
        let _ = self.owned_jobs.insert(job.job_id);
        self.inner.dispatch(job)
    }
    fn send_cancel(&mut self, job: JobId, signal: symbiote_runtime::CancelSignal) {
        self.inner.send_cancel(job, signal);
    }
    fn producer_provenance(
        &self,
        job: &DispatchedJob<String>,
    ) -> symbiote_runtime::ProducerProvenance {
        self.inner.producer_provenance(job)
    }
    fn poll_report(&mut self) -> Option<WorkerReport<String>> {
        self.inner.poll_report()
    }
    fn poll_durable_report(&mut self) -> Option<WorkerReport<String>> {
        self.inner.poll_durable_report()
    }
    fn acknowledge_report(&mut self, job: JobId) {
        self.inner.acknowledge_report(job);
    }
    fn unacknowledged_report(&self) -> Option<WorkerReport<String>> {
        self.inner.unacknowledged_report()
    }
    fn job_ownership(&self, job: JobId) -> WorkerJobOwnership {
        if self.owned_jobs.contains(&job) {
            WorkerJobOwnership::Owned
        } else {
            self.inner.job_ownership(job)
        }
    }
    fn session_binding(&self) -> Option<SessionBinding> {
        self.inner.session_binding()
    }
    fn bind_session(
        &mut self,
        binding: SessionBinding,
    ) -> Result<(), symbiote_runtime::WorkerSessionError> {
        self.inner.bind_session(binding)
    }
    impl_retaining_worker_tail!(String);
}

#[test]
fn ordered_worker_port_recovery_retires_stale_ready_and_unacked_in_doubt_reports() {
    use symbiote_runtime::{JobReportSeq, OrderedWorkerPort, SequencedWorkerReport};

    let checked = (|| -> Option<()> {
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let tag = GuardTag::const_new::<1>();
        let j1 = JobId::const_new::<1>();
        let mut before = Coordinator::new(
            InMemoryEventLogStore::new(),
            InMemoryPatternCatalog::new(),
            OrderedWorkerPort::new(OwningInnerWorker::default()),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            ContextStore::<String>::new(),
        );
        before.start_session(SessionId::const_new::<426>(), wf, Context::empty(), tag).ok()?;
        assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        before
            .worker_mut()
            .enqueue_sequenced_report(SequencedWorkerReport {
                seq: JobReportSeq::const_new::<1>(),
                report: WorkerReport::Started { job: j1 },
            })
            .ok()?;
        assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

        // Enqueue InDoubt(seq=2), then clone the bound wrapper in BOTH ready and unacked states.
        before
            .worker_mut()
            .enqueue_sequenced_report(SequencedWorkerReport {
                seq: JobReportSeq::const_new::<2>(),
                report: WorkerReport::InDoubt { job: j1 },
            })
            .ok()?;
        let stale_ready_worker = before.worker().clone();
        let mut stale_unacked_worker = before.worker().clone();
        assert_eq!(
            stale_unacked_worker.poll_durable_report(),
            Some(WorkerReport::InDoubt { job: j1 })
        );

        // Active worker commits InDoubt(2) then Reconciled(3) -> Running.
        assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(before.view().job(j1).map(JobRecord::phase), Some(JobPhase::InDoubt));
        before
            .worker_mut()
            .enqueue_sequenced_report(SequencedWorkerReport {
                seq: JobReportSeq::const_new::<3>(),
                report: WorkerReport::Reconciled { job: j1 },
            })
            .ok()?;
        assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(before.view().job(j1).map(JobRecord::phase), Some(JobPhase::Running));

        // Recovering with EITHER stale snapshot must retire stale InDoubt(2) and preserve Running!
        for stale in [stale_ready_worker, stale_unacked_worker] {
            let mut after = Coordinator::recover(
                before.store().clone(),
                InMemoryPatternCatalog::new(),
                stale,
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                before.contexts().clone(),
            )
            .ok()?;
            assert_eq!(after.worker().unacknowledged_report(), None);
            assert_eq!(after.tick().map(|o| o.kind()), Ok(TickKind::Blocked));
            assert_eq!(after.view().job(j1).map(JobRecord::phase), Some(JobPhase::Running));
            after
                .worker_mut()
                .enqueue_sequenced_report(SequencedWorkerReport {
                    seq: JobReportSeq::const_new::<4>(),
                    report: WorkerReport::Succeeded {
                        job: j1,
                        outcome: tag,
                        context_delta: vec!["completed-4".to_owned()],
                        expansion: None,
                    },
                })
                .ok()?;
            assert_eq!(after.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            assert_eq!(after.tick().map(|o| o.kind()), Ok(TickKind::Completed));
        }
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

fn assert_single_step_completes_under_drain_only(tag: GuardTag) -> Option<()> {
    let j1 = JobId::const_new::<1>();
    let one_wf = sequence(vec![CapabilityId::const_new::<9>()]).ok()?;
    let mut single = Coordinator::new(
        InMemoryEventLogStore::new(),
        InMemoryPatternCatalog::new(),
        DurableAckWorker::default(),
        DeterministicEnv::new(),
        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
        ContextStore::<String>::new(),
    );
    single
        .start_session(
            SessionId::const_new::<261>(),
            one_wf,
            Context::try_new(vec!["solo".to_owned()]).ok()?,
            tag,
        )
        .ok()?;
    assert_eq!(single.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
    assert_eq!(single.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
    single.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
    single.worker_mut().reports.push_back(WorkerReport::Succeeded {
        job: j1,
        outcome: tag,
        context_delta: vec!["solo-done".to_owned()],
        expansion: None,
    });
    assert_eq!(single.tick_drain_only().map(|o| o.kind()), Ok(TickKind::Progressed));
    assert_eq!(single.tick_drain_only().map(|o| o.kind()), Ok(TickKind::Progressed));
    let TickOutcome::Completed(exit_tokens) = single.tick_drain_only().ok()? else {
        return None;
    };
    assert_eq!(exit_tokens.len(), 1);
    Some(())
}

/// Bound to `spec/features/runtime.feature` (`@RT-26`).
#[test]
fn rt_26_drain_only_tick_mode_finishes_in_flight_jobs_without_submitting_new_jobs() {
    use symbiote_atlas::fan_out_join;
    use symbiote_runtime::TickMode;
    use symbiote_scheduler::{AdmissionCount, BlockedCounts, CreatedJobCount};

    let checked = (|| -> Option<()> {
        let tag = GuardTag::const_new::<1>();
        let wf = fan_out_join(
            CapabilityId::const_new::<1>(),
            vec![CapabilityId::const_new::<2>(), CapabilityId::const_new::<3>()],
            CapabilityId::const_new::<4>(),
        )
        .ok()?;
        let mut coord = Coordinator::new(
            InMemoryEventLogStore::new(),
            InMemoryPatternCatalog::new(),
            DurableAckWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
            ContextStore::<String>::new(),
        );
        coord
            .start_session(
                SessionId::const_new::<260>(),
                wf,
                Context::try_new(vec!["root".to_owned()]).ok()?,
                tag,
            )
            .ok()?;

        // Run fork step (Job 1) to completion.
        let j1 = JobId::const_new::<1>();
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
        coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
            job: j1,
            outcome: tag,
            context_delta: vec!["forked".to_owned()],
            expansion: None,
        });
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

        // Materialize both parallel branches (Job 2, Job 3), then submit and start ONLY Job 2.
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        let j2 = JobId::const_new::<2>();
        let j3 = JobId::const_new::<3>();
        coord.worker_mut().reports.push_back(WorkerReport::Started { job: j2 });
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.view().job(j2).map(JobRecord::phase), Some(JobPhase::Running));
        assert_eq!(coord.view().job(j3).map(JobRecord::phase), Some(JobPhase::Created));

        // Drain-only stepping must NOT submit Job 3 even though Capacity 2 has free headroom.
        assert_eq!(
            coord.tick_drain_only(),
            Ok(TickOutcome::Blocked(
                BlockedCounts::try_new(
                    AdmissionCount::const_new::<1>(),
                    CreatedJobCount::const_new::<1>(),
                )
                .ok()?
            ))
        );
        assert_eq!(coord.view().job(j3).map(JobRecord::phase), Some(JobPhase::Created));

        // Job 2 finishes during drain-only; Job 3 stays Created and drain reports Blocked(0, 1).
        coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
            job: j2,
            outcome: tag,
            context_delta: vec!["branch-a".to_owned()],
            expansion: None,
        });
        assert_eq!(
            coord.tick_with_mode(TickMode::DrainOnly).map(|o| o.kind()),
            Ok(TickKind::Progressed)
        );
        assert_eq!(coord.view().job(j2).map(JobRecord::phase), Some(JobPhase::Succeeded));
        assert_eq!(
            coord.tick_drain_only(),
            Ok(TickOutcome::Blocked(
                BlockedCounts::try_new(
                    AdmissionCount::const_new::<0>(),
                    CreatedJobCount::const_new::<1>(),
                )
                .ok()?
            ))
        );
        assert_eq!(coord.view().job(j3).map(JobRecord::phase), Some(JobPhase::Created));
        assert_single_step_completes_under_drain_only(tag)
    })();
    assert_eq!(checked, Some(()));
}

type DurableScenarioCoordinator = Coordinator<
    String,
    InMemoryEventLogStore,
    InMemoryPatternCatalog<CapabilityId, GuardTag>,
    DurableAckWorker,
    DeterministicEnv,
    CausalFifoRanker,
>;

fn build_completed_split_session_for_late_flood(
    session_id: SessionId,
    tag: GuardTag,
) -> Option<DurableScenarioCoordinator> {
    use symbiote_kernel::MAX_LATE_NOTIFICATIONS_PER_JOB;

    let wf = fan_out_terminal_branch_workflow(
        CapabilityId::const_new::<1>(),
        CapabilityId::const_new::<2>(),
        CapabilityId::const_new::<3>(),
    )?;
    let mut coord = Coordinator::new(
        InMemoryEventLogStore::new(),
        InMemoryPatternCatalog::new(),
        DurableAckWorker::default(),
        DeterministicEnv::new(),
        SchedulerPolicy::new(Capacity::const_new::<4>(), CausalFifoRanker),
        ContextStore::<String>::new(),
    );
    coord.start_session(session_id, wf, Context::empty(), tag).ok()?;
    let (j1, j2, j3) = (JobId::const_new::<1>(), JobId::const_new::<2>(), JobId::const_new::<3>());
    for _ in 0..2 {
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
    }
    coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
    coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
        job: j1,
        outcome: tag,
        context_delta: vec!["split".to_owned()],
        expansion: None,
    });
    for _ in 0..6 {
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
    }
    coord.worker_mut().reports.push_back(WorkerReport::Started { job: j3 });
    coord
        .worker_mut()
        .reports
        .push_back(WorkerReport::Failed { job: j3, reason: FailureKind::TimedOut });
    for idx in 0..MAX_LATE_NOTIFICATIONS_PER_JOB {
        coord
            .worker_mut()
            .reports
            .push_back(WorkerReport::LateNotification { job: j3, detail: format!("cap-{idx}") });
    }
    coord.worker_mut().reports.push_back(WorkerReport::Started { job: j2 });
    coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
        job: j2,
        outcome: tag,
        context_delta: vec!["main-ok".to_owned()],
        expansion: None,
    });
    for _ in 0..(4 + MAX_LATE_NOTIFICATIONS_PER_JOB) {
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
    }
    assert!(coord.view().is_root_exited());
    assert!(coord.view().is_all_scopes_drained());
    Some(coord)
}

/// Bound to `spec/features/runtime.feature` (`@RT-27`).
#[test]
fn rt_27_completed_session_drains_late_notification_flood_without_idle() {
    use symbiote_runtime::MAX_CAPPED_LATE_NOTIFICATIONS_DROPPED_PER_TICK;

    let checked = (|| -> Option<()> {
        let tag = GuardTag::const_new::<1>();
        let j3 = JobId::const_new::<3>();
        let flood_count = 2 * MAX_CAPPED_LATE_NOTIFICATIONS_DROPPED_PER_TICK + 152;
        assert!(flood_count > 2_000);

        for use_drain_only in [false, true] {
            let sid = if use_drain_only {
                SessionId::const_new::<272>()
            } else {
                SessionId::const_new::<271>()
            };
            let mut coord = build_completed_split_session_for_late_flood(sid, tag)?;
            let accepted_before = coord.store().accepted().len();
            let rejected_before = coord.store().load_snapshot().ok()?.rejected.len();
            let expected_tokens = coord.view().root_exit_tokens();

            for idx in 0..flood_count {
                coord.worker_mut().reports.push_back(WorkerReport::LateNotification {
                    job: j3,
                    detail: format!("flood-{idx}"),
                });
            }

            let mut ticks = 0usize;
            let mut idle_outcomes = 0usize;
            for _ in 0..8 {
                if coord.worker().reports.is_empty() {
                    break;
                }
                let before_len = coord.worker().reports.len();
                let outcome = if use_drain_only {
                    coord.tick_drain_only().ok()?
                } else {
                    coord.tick().ok()?
                };
                ticks += 1;
                let expected_after =
                    before_len.saturating_sub(MAX_CAPPED_LATE_NOTIFICATIONS_DROPPED_PER_TICK);
                assert_eq!(coord.worker().reports.len(), expected_after);
                if outcome == TickOutcome::Idle {
                    idle_outcomes += 1;
                }
                assert_eq!(outcome, TickOutcome::Completed(expected_tokens.clone()));
            }
            assert!(coord.worker().reports.is_empty());
            assert_eq!(ticks, 3);
            assert_eq!(idle_outcomes, 0);
            assert_eq!(
                if use_drain_only { coord.tick_drain_only() } else { coord.tick() },
                Ok(TickOutcome::Completed(expected_tokens))
            );
            assert_eq!(coord.store().accepted().len(), accepted_before);
            assert_eq!(coord.store().load_snapshot().ok()?.rejected.len(), rejected_before);
            assert_eq!(
                ExecutionState::replay(coord.store().accepted()).map(|st| st
                    .view()
                    .event_log()
                    .accepted()
                    .to_vec()),
                Ok(coord.view().event_log().accepted().to_vec())
            );
        }
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

fn verify_fresh_runtime_files_write_format_version_v1(base: &std::path::Path) -> Option<()> {
    use std::fs;

    use symbiote_runtime::{
        CONTEXT_LOG_FILE_NAME, CONTEXTS_FILE_NAME, EVENT_LOG_FILE_NAME, FileContextLog,
        FileEventLogStore, FormatVersion, PersistedArtifactKind, SessionPersistence,
        probe_json_format_version,
    };

    let fresh_dir = base.join("fresh");
    let persistence = SessionPersistence::open(&fresh_dir).ok()?;
    let (store, ctx_log, ctx_store) = persistence.open_session_logs::<String>().ok()?;
    let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
    let init_ctx = Context::try_new(vec!["golden-goal".to_owned()]).ok()?;
    let mut coord = Coordinator::with_context_sink(
        store,
        InMemoryPatternCatalog::new(),
        ScriptedWorker::default(),
        DeterministicEnv::new(),
        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
        ctx_store,
        ctx_log,
    );
    coord
        .start_session(SessionId::const_new::<42>(), wf, init_ctx, GuardTag::const_new::<1>())
        .ok()?;
    assert!(matches!(coord.tick().ok()?, TickOutcome::Progressed(_)));
    persistence.save_contexts(coord.contexts()).ok()?;
    drop(coord);

    let mut ev_store = FileEventLogStore::open(&fresh_dir).ok()?;
    ev_store.persist_rejected(EventId::try_new(2, 1).ok()?, "stale").ok()?;
    ev_store
        .persist_job_report_cursor(
            JobId::const_new::<1>(),
            symbiote_runtime::JobReportCursor::Next(
                symbiote_runtime::JobReportSeq::const_new::<2>(),
            ),
        )
        .ok()?;
    drop(ev_store);
    let (mut fresh_ctx_log, _) = FileContextLog::<String>::open(&fresh_dir).ok()?;
    fresh_ctx_log.persist_watermark(Some(symbiote_context::ContextId::const_new::<2>())).ok()?;
    drop(fresh_ctx_log);

    let written_ev = fs::read_to_string(fresh_dir.join(EVENT_LOG_FILE_NAME)).ok()?;
    assert_eq!(written_ev.lines().count(), 4);
    for line in written_ev.lines() {
        assert_eq!(
            probe_json_format_version(line.as_bytes(), PersistedArtifactKind::EventLog),
            Ok(FormatVersion::CURRENT)
        );
    }
    let written_ctx_log = fs::read_to_string(fresh_dir.join(CONTEXT_LOG_FILE_NAME)).ok()?;
    assert_eq!(written_ctx_log.lines().count(), 2);
    for line in written_ctx_log.lines() {
        assert_eq!(
            probe_json_format_version(line.as_bytes(), PersistedArtifactKind::ContextLog),
            Ok(FormatVersion::CURRENT)
        );
    }
    let written_snapshot = fs::read(fresh_dir.join(CONTEXTS_FILE_NAME)).ok()?;
    assert_eq!(
        probe_json_format_version(&written_snapshot, PersistedArtifactKind::ContextSnapshot),
        Ok(FormatVersion::CURRENT)
    );
    Some(())
}

fn verify_v3_tamper_and_torn_tail_separation(
    base: &std::path::Path,
    event_log_v3: &str,
    contexts_v3: &str,
) -> Option<()> {
    use std::fs;

    use symbiote_runtime::{
        CONTEXT_LOG_FILE_NAME, CorruptLogReason, EVENT_LOG_FILE_NAME, FileContextLog,
        FileEventLogStore, LogDigestStatus, LogTailHealth, PersistedArtifactKind, StoreError,
    };

    let tamper_dir = base.join("v3-tamper");
    fs::create_dir_all(&tamper_dir).ok()?;
    fs::write(
        tamper_dir.join(CONTEXT_LOG_FILE_NAME),
        contexts_v3.replace("golden-goal", "golden-goak"),
    )
    .ok()?;
    assert_eq!(
        FileContextLog::<String>::load_readonly_with_integrity(&tamper_dir),
        Err(StoreError::CorruptLog {
            artifact: PersistedArtifactKind::ContextLog,
            reason: CorruptLogReason::LineDigestMismatch,
            line: Some(1),
        })
    );
    fs::write(
        tamper_dir.join(EVENT_LOG_FILE_NAME),
        format!("{event_log_v3}{{\"kind\":\"rejected\""),
    )
    .ok()?;
    let (_, torn_int) =
        FileEventLogStore::load_snapshot_readonly_with_integrity(&tamper_dir).ok()?;
    assert_eq!(torn_int.tail_health, LogTailHealth::TornTrailingLine);
    assert_eq!(torn_int.digest_status, LogDigestStatus::Verified);

    // Chained V3 digests reject dropped non-final lines, swapped lines, and duplicated lines
    // in both event_log.jsonl and contexts.jsonl while keeping clean prefixes valid.
    let ev_lines: Vec<&str> = event_log_v3.split_inclusive('\n').collect();
    assert!(ev_lines.len() >= 4);
    // Drop middle line (index 2, rejected line) -> line 3 fails chain check.
    let dropped_mid = [ev_lines[0], ev_lines[1], ev_lines[3]].concat();
    fs::write(tamper_dir.join(EVENT_LOG_FILE_NAME), &dropped_mid).ok()?;
    assert_eq!(
        FileEventLogStore::load_snapshot_readonly_with_integrity(&tamper_dir),
        Err(StoreError::CorruptLog {
            artifact: PersistedArtifactKind::EventLog,
            reason: CorruptLogReason::LineDigestMismatch,
            line: Some(3),
        })
    );
    // Swap lines 2 and 3 (rejected and report_cursor) -> line 3 fails chain check.
    let swapped = [ev_lines[0], ev_lines[1], ev_lines[3], ev_lines[2]].concat();
    fs::write(tamper_dir.join(EVENT_LOG_FILE_NAME), &swapped).ok()?;
    assert_eq!(
        FileEventLogStore::load_snapshot_readonly_with_integrity(&tamper_dir),
        Err(StoreError::CorruptLog {
            artifact: PersistedArtifactKind::EventLog,
            reason: CorruptLogReason::LineDigestMismatch,
            line: Some(3),
        })
    );
    // Duplicate line 3 (report_cursor) -> line 4 fails chain check.
    let dup = [ev_lines[0], ev_lines[1], ev_lines[2], ev_lines[3], ev_lines[3]].concat();
    fs::write(tamper_dir.join(EVENT_LOG_FILE_NAME), &dup).ok()?;
    assert_eq!(
        FileEventLogStore::load_snapshot_readonly_with_integrity(&tamper_dir),
        Err(StoreError::CorruptLog {
            artifact: PersistedArtifactKind::EventLog,
            reason: CorruptLogReason::LineDigestMismatch,
            line: Some(5),
        })
    );
    // Clean prefix (last line dropped as in a crash) remains valid.
    let prefix = [ev_lines[0], ev_lines[1], ev_lines[2]].concat();
    fs::write(tamper_dir.join(EVENT_LOG_FILE_NAME), &prefix).ok()?;
    let (prefix_snap, prefix_int) =
        FileEventLogStore::load_snapshot_readonly_with_integrity(&tamper_dir).ok()?;
    assert_eq!(prefix_snap.accepted.len(), 2);
    assert_eq!(prefix_int.digest_status, LogDigestStatus::Verified);

    let ctx_lines: Vec<&str> = contexts_v3.split_inclusive('\n').collect();
    assert!(ctx_lines.len() >= 2);
    // Drop first line of contexts.jsonl -> remaining line fails chain check.
    fs::write(tamper_dir.join(CONTEXT_LOG_FILE_NAME), ctx_lines[1]).ok()?;
    assert_eq!(
        FileContextLog::<String>::load_readonly_with_integrity(&tamper_dir),
        Err(StoreError::CorruptLog {
            artifact: PersistedArtifactKind::ContextLog,
            reason: CorruptLogReason::LineDigestMismatch,
            line: Some(1),
        })
    );
    // Swap lines 0 and 1 of contexts.jsonl -> line 1 fails chain check.
    let swapped_ctx = [ctx_lines[1], ctx_lines[0]].concat();
    fs::write(tamper_dir.join(CONTEXT_LOG_FILE_NAME), &swapped_ctx).ok()?;
    assert_eq!(
        FileContextLog::<String>::load_readonly_with_integrity(&tamper_dir),
        Err(StoreError::CorruptLog {
            artifact: PersistedArtifactKind::ContextLog,
            reason: CorruptLogReason::LineDigestMismatch,
            line: Some(1),
        })
    );
    Some(())
}

#[derive(Debug, PartialEq, Eq)]
struct GoldenVersionReplay {
    snapshot: symbiote_runtime::EventLogSnapshot,
    entries: Vec<(symbiote_context::ContextId, symbiote_context::Context<String>)>,
    next_id: symbiote_context::ContextId,
}

fn verify_golden_version_dir(
    base: &std::path::Path,
    label: &str,
    expected_ver: symbiote_runtime::FormatVersion,
    expected_digest: symbiote_runtime::LogDigestStatus,
    ev_raw: &str,
    ctx_raw: &str,
    snap_raw: &str,
) -> Option<GoldenVersionReplay> {
    use std::fs;

    use symbiote_runtime::{
        CONTEXT_LOG_FILE_NAME, CONTEXTS_FILE_NAME, EVENT_LOG_FILE_NAME, FileContextLog,
        PersistedArtifactKind, SessionPersistence, load_context_store, probe_json_format_version,
    };

    let dir = base.join(label);
    fs::create_dir_all(&dir).ok()?;
    fs::write(dir.join(EVENT_LOG_FILE_NAME), ev_raw).ok()?;
    fs::write(dir.join(CONTEXT_LOG_FILE_NAME), ctx_raw).ok()?;
    fs::write(dir.join(CONTEXTS_FILE_NAME), snap_raw).ok()?;

    for line in ev_raw.lines() {
        assert_eq!(
            probe_json_format_version(line.as_bytes(), PersistedArtifactKind::EventLog),
            Ok(expected_ver)
        );
    }
    for line in ctx_raw.lines() {
        assert_eq!(
            probe_json_format_version(line.as_bytes(), PersistedArtifactKind::ContextLog),
            Ok(expected_ver)
        );
    }

    let (snap, ev_int) = SessionPersistence::open_readonly(&dir)
        .ok()?
        .load_readonly_event_log_snapshot_with_integrity()
        .ok()?;
    assert_eq!(ev_int.digest_status, expected_digest);
    assert_eq!(snap.accepted.len(), 2);
    assert_eq!(snap.rejected.len(), 1);

    let (ctx_log, ctx_int) = FileContextLog::<String>::load_readonly_with_integrity(&dir).ok()?;
    assert_eq!(ctx_int.digest_status, expected_digest);

    let ctx_snap = load_context_store::<String>(dir.join(CONTEXTS_FILE_NAME)).ok()?;
    assert_eq!(ctx_snap.entries(), ctx_log.entries());

    let replayed = ExecutionState::replay_with_contexts(&snap.accepted, &ctx_log).ok()?;
    assert_eq!(replayed.view().session_id(), Some(SessionId::const_new::<42>()));
    Some(GoldenVersionReplay {
        snapshot: snap,
        entries: ctx_log.entries(),
        next_id: ctx_log.next_id()?,
    })
}

fn verify_runtime_golden_v0_v1_and_v2_parity(base: &std::path::Path) -> Option<()> {
    use symbiote_runtime::{FormatVersion, LogDigestStatus};

    const EVENT_LOG_V0: &str = include_str!("../fixtures/event_log_v0.jsonl");
    const EVENT_LOG_V1: &str = include_str!("../fixtures/event_log_v1.jsonl");
    const EVENT_LOG_V2: &str = include_str!("../fixtures/event_log_v2.jsonl");
    const EVENT_LOG_V3: &str = include_str!("../fixtures/event_log_v3.jsonl");
    const CONTEXTS_V0: &str = include_str!("../fixtures/contexts_v0.jsonl");
    const CONTEXTS_V1: &str = include_str!("../fixtures/contexts_v1.jsonl");
    const CONTEXTS_V2: &str = include_str!("../fixtures/contexts_v2.jsonl");
    const CONTEXTS_V3: &str = include_str!("../fixtures/contexts_v3.jsonl");
    const SNAPSHOT_V0: &str = include_str!("../fixtures/contexts_snapshot_v0.json");
    const SNAPSHOT_V1: &str = include_str!("../fixtures/contexts_snapshot_v1.json");
    const SNAPSHOT_V2: &str = include_str!("../fixtures/contexts_snapshot_v2.json");
    const SNAPSHOT_V3: &str = include_str!("../fixtures/contexts_snapshot_v3.json");

    let fixtures = [
        (
            "v0",
            FormatVersion::LEGACY_V0,
            LogDigestStatus::LegacyUnchecked,
            EVENT_LOG_V0,
            CONTEXTS_V0,
            SNAPSHOT_V0,
        ),
        (
            "v1",
            FormatVersion::V1,
            LogDigestStatus::LegacyUnchecked,
            EVENT_LOG_V1,
            CONTEXTS_V1,
            SNAPSHOT_V1,
        ),
        (
            "v2",
            FormatVersion::V2,
            LogDigestStatus::LegacyUnchecked,
            EVENT_LOG_V2,
            CONTEXTS_V2,
            SNAPSHOT_V2,
        ),
        (
            "v3",
            FormatVersion::CURRENT,
            LogDigestStatus::Verified,
            EVENT_LOG_V3,
            CONTEXTS_V3,
            SNAPSHOT_V3,
        ),
    ];

    let mut baseline = None;
    for (label, ver, digest, ev_raw, ctx_raw, snap_raw) in fixtures {
        let current =
            verify_golden_version_dir(base, label, ver, digest, ev_raw, ctx_raw, snap_raw)?;
        if let Some(ref expected) = baseline {
            assert_eq!(&current, expected);
        } else {
            baseline = Some(current);
        }
    }

    verify_v3_tamper_and_torn_tail_separation(base, EVENT_LOG_V3, CONTEXTS_V3)
}

fn verify_runtime_unsupported_future_fixtures(base: &std::path::Path) -> Option<()> {
    use std::fs;

    use symbiote_runtime::{
        CONTEXT_LOG_FILE_NAME, EVENT_LOG_FILE_NAME, FileContextLog, FileEventLogStore,
        FormatVersion, PersistedArtifactKind, SessionPersistence, StoreError, load_context_store,
    };

    const EVENT_LOG_V4: &str = include_str!("../fixtures/event_log_v4_unsupported.jsonl");
    const EVENT_LOG_V99: &str = include_str!("../fixtures/event_log_v99_unsupported.jsonl");
    const CONTEXTS_V4: &str = include_str!("../fixtures/contexts_v4_unsupported.jsonl");
    const CONTEXTS_V99: &str = include_str!("../fixtures/contexts_v99_unsupported.jsonl");
    const SNAPSHOT_V4: &str = include_str!("../fixtures/contexts_snapshot_v4_unsupported.json");

    for (name, ev_body, expected_found) in
        [("ev-v4", EVENT_LOG_V4, 4u64), ("ev-v99", EVENT_LOG_V99, 99u64)]
    {
        let dir = base.join(name);
        fs::create_dir_all(&dir).ok()?;
        fs::write(dir.join(EVENT_LOG_FILE_NAME), ev_body).ok()?;
        let ro = SessionPersistence::open_readonly(&dir).ok()?;
        assert!(matches!(
            ro.load_readonly_event_log_snapshot(),
            Err(StoreError::UnsupportedFormatVersion(err))
                if err.artifact() == PersistedArtifactKind::EventLog
                    && err.found() == expected_found
                    && err.max_supported() == FormatVersion::CURRENT
        ));
        assert!(matches!(
            FileEventLogStore::open(&dir),
            Err(StoreError::UnsupportedFormatVersion(err))
                if err.artifact() == PersistedArtifactKind::EventLog
                    && err.found() == expected_found
        ));
    }

    for (name, ctx_body, expected_found) in
        [("ctx-v4", CONTEXTS_V4, 4u64), ("ctx-v99", CONTEXTS_V99, 99u64)]
    {
        let dir = base.join(name);
        fs::create_dir_all(&dir).ok()?;
        fs::write(dir.join(CONTEXT_LOG_FILE_NAME), ctx_body).ok()?;
        assert!(matches!(
            FileContextLog::<String>::load_readonly(&dir),
            Err(StoreError::UnsupportedFormatVersion(err))
                if err.artifact() == PersistedArtifactKind::ContextLog
                    && err.found() == expected_found
                    && err.max_supported() == FormatVersion::CURRENT
        ));
        assert!(matches!(
            FileContextLog::<String>::open(&dir),
            Err(StoreError::UnsupportedFormatVersion(err))
                if err.artifact() == PersistedArtifactKind::ContextLog
                    && err.found() == expected_found
        ));
    }

    let bad_snap_path = base.join("snapshot-v4.json");
    fs::write(&bad_snap_path, SNAPSHOT_V4).ok()?;
    assert!(matches!(
        load_context_store::<String>(&bad_snap_path),
        Err(StoreError::UnsupportedFormatVersion(err))
            if err.artifact() == PersistedArtifactKind::ContextSnapshot
                && err.found() == 4
                && err.max_supported() == FormatVersion::CURRENT
    ));
    Some(())
}

/// Bound to `spec/features/runtime.feature` (`@RT-28`).
#[test]
fn rt_28_durable_runtime_files_write_v2_load_v0_v1_v2_fixtures_and_reject_future_versions() {
    let checked = (|| -> Option<()> {
        let base = std::env::temp_dir()
            .join(format!("symbiote-rt28-format-version-{}", std::process::id()));
        drop(std::fs::remove_dir_all(&base));
        std::fs::create_dir_all(&base).ok()?;

        verify_fresh_runtime_files_write_format_version_v1(&base)?;
        verify_runtime_golden_v0_v1_and_v2_parity(&base)?;
        verify_runtime_unsupported_future_fixtures(&base)?;

        drop(std::fs::remove_dir_all(&base));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

struct ProvenanceWorker {
    recorded: symbiote_runtime::RecordedProducer,
    dispatched: Vec<JobId>,
}

impl WorkerPort<String> for ProvenanceWorker {
    fn dispatch(&mut self, job: DispatchedJob<String>) -> Result<(), WorkerError> {
        self.dispatched.push(job.job_id);
        Ok(())
    }

    fn send_cancel(&mut self, _job: JobId, _signal: symbiote_runtime::CancelSignal) {}

    fn poll_report(&mut self) -> Option<WorkerReport<String>> {
        None
    }

    fn producer_provenance(
        &self,
        _job: &DispatchedJob<String>,
    ) -> symbiote_runtime::ProducerProvenance {
        symbiote_runtime::ProducerProvenance::Recorded(self.recorded.clone())
    }

    impl_stateless_worker_tail!(String);
}

fn verify_rt_29_artifact_persistence_failure(
    recorded: symbiote_runtime::RecordedProducer,
) -> Option<()> {
    use symbiote_runtime::{ArtifactStoreError, InMemoryArtifactStore, RuntimeError};

    let mut failing = Coordinator::new(
        InMemoryEventLogStore::new(),
        InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
        ProvenanceWorker { recorded, dispatched: Vec::new() },
        DeterministicEnv::new(),
        SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
        ContextStore::new(),
    )
    .with_artifact_store(InMemoryArtifactStore::with_max_bytes(4));
    failing
        .start_session(
            SessionId::const_new::<2>(),
            symbiote_atlas::sequence(vec![CapabilityId::const_new::<1>()]).ok()?,
            Context::try_new(vec!["goal".to_owned()]).ok()?,
            GuardTag::const_new::<1>(),
        )
        .ok()?;
    drop(failing.tick().ok()?);
    let events_before = failing.view().event_log().accepted().len();
    let err = failing.tick();
    assert!(matches!(
        err,
        Err(RuntimeError::Artifact(ArtifactStoreError::PayloadTooLarge { max_bytes: 4, .. }))
    ));
    assert_eq!(failing.view().event_log().accepted().len(), events_before);
    assert_eq!(failing.worker().dispatched, Vec::new());
    assert_eq!(
        failing.view().job(JobId::const_new::<1>()).map(JobRecord::phase),
        Some(JobPhase::Created)
    );
    Some(())
}

/// Bound to `spec/features/runtime.feature` (`@RT-29`).
#[test]
fn rt_29_coordinator_persists_producer_descriptor_in_artifact_store_before_job_submission() {
    use symbiote_atlas::{ModelName, PatternId, PatternVersion};
    use symbiote_runtime::{
        ArtifactLookup, ArtifactStore, InMemoryArtifactStore, ProducerDescriptor,
        ProducerDescriptorLookup, ProducerPatternRef, ProviderName, RecordedProducer,
    };

    let checked = (|| -> Option<()> {
        let instruction_bytes = b"standing-instruction-policy".to_vec();
        let prompt_bytes = b"rendered-task-prompt".to_vec();
        let recorded = RecordedProducer::new(
            ProviderName::try_new("codex".to_owned()).ok()?,
            Some(ModelName::try_new("gpt-5".to_owned()).ok()?),
            Some(instruction_bytes.clone()),
            prompt_bytes.clone(),
        )
        .with_pattern(ProducerPatternRef::new(
            PatternId::try_new("remediation".to_owned()).ok()?,
            PatternVersion::const_new::<1>(),
        ));
        let descriptor = recorded.to_descriptor().ok()?;
        let expected_digest = descriptor.content_digest().ok()?;

        // Happy path: Coordinator stores instructions, prompt, and descriptor before Fact::JobSubmitted.
        let mut coord = Coordinator::new(
            InMemoryEventLogStore::new(),
            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
            ProvenanceWorker { recorded: recorded.clone(), dispatched: Vec::new() },
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
            ContextStore::new(),
        )
        .with_artifact_store(InMemoryArtifactStore::new());
        coord
            .start_session(
                SessionId::const_new::<1>(),
                symbiote_atlas::sequence(vec![CapabilityId::const_new::<1>()]).ok()?,
                Context::try_new(vec!["goal".to_owned()]).ok()?,
                GuardTag::const_new::<1>(),
            )
            .ok()?;

        // Tick 1 creates Job 1; Tick 2 persists instruction, prompt, and ProducerDescriptor and submits Job 1.
        drop(coord.tick().ok()?);
        let submitted = coord.tick().ok()?;
        assert!(matches!(
            submitted,
            TickOutcome::Progressed(ref accepted)
                if matches!(
                    accepted.payload(),
                    Fact::JobSubmitted {
                        job,
                        producer_descriptor_id: Some(digest),
                        ..
                    } if *job == JobId::const_new::<1>() && digest == &expected_digest
                )
        ));
        assert_eq!(coord.worker().dispatched, vec![JobId::const_new::<1>()]);
        assert_eq!(
            coord
                .view()
                .job(JobId::const_new::<1>())
                .and_then(|j| j.producer_descriptor_id.clone()),
            Some(expected_digest.clone())
        );
        assert_eq!(
            ProducerDescriptor::load_from(coord.artifacts(), &expected_digest),
            ProducerDescriptorLookup::Available(descriptor.clone())
        );
        assert_eq!(
            coord.artifacts().get(descriptor.instruction_digest()?),
            ArtifactLookup::Available(instruction_bytes)
        );
        assert_eq!(
            coord.artifacts().get(descriptor.prompt_digest()?),
            ArtifactLookup::Available(prompt_bytes)
        );

        // Fail-closed path: ArtifactStore rejection blocks SubmitJob and WorkerPort::dispatch.
        verify_rt_29_artifact_persistence_failure(recorded)
    })();
    assert_eq!(checked, Some(()));
}

fn verify_rt_30_v1_and_v2_durable_resolution(
    base: &std::path::Path,
    expected_v1: &symbiote_runtime::ProducerDescriptor,
    expected_v2: &symbiote_runtime::ProducerDescriptor,
) -> Option<()> {
    use std::fs;

    use symbiote_runtime::{
        ArtifactLookup, ArtifactStatus, ArtifactStore, FormatVersion, PersistedArtifactKind,
        ProducerDescriptor, ProducerDescriptorLookup, SessionPersistence,
    };

    const EVENT_LOG_V1_PROV: &str =
        include_str!("../fixtures/event_log_v1_producer_provenance.jsonl");
    const EVENT_LOG_V2_PROV: &str =
        include_str!("../fixtures/event_log_v2_producer_provenance.jsonl");
    const PRODUCER_V1: &str = include_str!("../fixtures/producer_descriptor_v1.json");
    const PRODUCER_V2: &str = include_str!("../fixtures/producer_descriptor_v2.json");
    const PRODUCER_V4: &str = include_str!("../fixtures/producer_descriptor_v4_unsupported.json");

    // v1 EventLog with producer_descriptor_id resolves via durable FileArtifactStore.
    let v1_dir = base.join("v1_provenance");
    let persistence_v1 = SessionPersistence::open(&v1_dir).ok()?;
    fs::write(persistence_v1.event_log_path(), EVENT_LOG_V1_PROV).ok()?;
    let mut artifact_store_v1 = persistence_v1.open_artifact_store().ok()?;
    let stored_v1_instr = artifact_store_v1.put(b"foobar").ok()?;
    let stored_v1_digest = artifact_store_v1.put(PRODUCER_V1.as_bytes()).ok()?;

    let v1_snap = persistence_v1.load_readonly_event_log_snapshot().ok()?;
    let v1_state = ExecutionState::replay(&v1_snap.accepted).ok()?;
    let replayed_v1_digest =
        v1_state.view().job(JobId::const_new::<1>())?.producer_descriptor_id.clone()?;
    assert_eq!(replayed_v1_digest, stored_v1_digest);

    let ro_artifacts_v1 = persistence_v1.open_readonly_artifact_store();
    assert_eq!(
        ProducerDescriptor::load_from(&ro_artifacts_v1, &replayed_v1_digest),
        ProducerDescriptorLookup::Available(expected_v1.clone())
    );
    assert_eq!(expected_v1.instruction_digest(), Some(&stored_v1_instr));
    assert_eq!(expected_v1.prompt_digest(), None);
    assert_eq!(
        ro_artifacts_v1.get(&stored_v1_instr),
        ArtifactLookup::Available(b"foobar".to_vec())
    );

    // v2 EventLog with producer_descriptor_id resolves descriptor + instruction + prompt artifacts.
    let v2_dir = base.join("v2_provenance");
    let persistence = SessionPersistence::open(&v2_dir).ok()?;
    fs::write(persistence.event_log_path(), EVENT_LOG_V2_PROV).ok()?;
    let mut artifact_store = persistence.open_artifact_store().ok()?;
    let stored_instr = artifact_store.put(b"standing-policy-v2").ok()?;
    let stored_prompt = artifact_store.put(b"rendered-prompt-v2").ok()?;
    let stored_digest = artifact_store.put(PRODUCER_V2.as_bytes()).ok()?;

    let v2_snap = persistence.load_readonly_event_log_snapshot().ok()?;
    let v2_state = ExecutionState::replay(&v2_snap.accepted).ok()?;
    let replayed_digest =
        v2_state.view().job(JobId::const_new::<1>())?.producer_descriptor_id.clone()?;
    assert_eq!(replayed_digest, stored_digest);

    let ro_artifacts = persistence.open_readonly_artifact_store();
    assert_eq!(
        ProducerDescriptor::load_from(&ro_artifacts, &replayed_digest),
        ProducerDescriptorLookup::Available(expected_v2.clone())
    );
    assert_eq!(expected_v2.instruction_digest(), Some(&stored_instr));
    assert_eq!(expected_v2.prompt_digest(), Some(&stored_prompt));
    assert_eq!(
        ro_artifacts.get(&stored_instr),
        ArtifactLookup::Available(b"standing-policy-v2".to_vec())
    );
    assert_eq!(
        ro_artifacts.get(&stored_prompt),
        ArtifactLookup::Available(b"rendered-prompt-v2".to_vec())
    );

    // Overwriting persisted artifact bytes with mismatched content classifies as Invalid.
    fs::write(ro_artifacts.artifact_path(&replayed_digest), b"corrupted-bytes").ok()?;
    assert_eq!(
        ProducerDescriptor::load_from(&ro_artifacts, &replayed_digest),
        ProducerDescriptorLookup::Unavailable(ArtifactStatus::Invalid)
    );

    // Unsupported future ProducerDescriptor stored on disk fails closed with UnsupportedFormatVersion.
    let future_digest = artifact_store.put(PRODUCER_V4.as_bytes()).ok()?;
    assert!(matches!(
        ProducerDescriptor::load_from(&ro_artifacts, &future_digest),
        ProducerDescriptorLookup::UnsupportedFormatVersion(err)
            if err.artifact() == PersistedArtifactKind::ProducerDescriptor
                && err.found() == 4
                && err.max_supported() == FormatVersion::CURRENT
    ));
    Some(())
}

/// Bound to `spec/features/runtime.feature` (`@RT-30`).
#[test]
fn rt_30_durable_artifact_store_resolves_golden_producer_fixtures_and_detects_corruption() {
    use std::fs;

    use symbiote_atlas::{ModelName, PatternId, PatternVersion};
    use symbiote_runtime::{
        ArtifactDigest, EVENT_LOG_FILE_NAME, FormatVersion, PersistedArtifactKind,
        ProducerDescriptor, ProducerDescriptorDecodeError, ProducerPatternRef, ProviderName,
        SessionPersistence,
    };

    const EVENT_LOG_V0_SUB: &str = include_str!("../fixtures/event_log_v0_job_submitted.jsonl");
    const PRODUCER_V0: &str = include_str!("../fixtures/producer_descriptor_v0.json");
    const PRODUCER_V1: &str = include_str!("../fixtures/producer_descriptor_v1.json");
    const PRODUCER_V2: &str = include_str!("../fixtures/producer_descriptor_v2.json");
    const PRODUCER_V3: &str = include_str!("../fixtures/producer_descriptor_v3.json");
    const PRODUCER_V4: &str = include_str!("../fixtures/producer_descriptor_v4_unsupported.json");

    let checked = (|| -> Option<()> {
        let base = std::env::temp_dir()
            .join(format!("symbiote-rt30-producer-provenance-{}", std::process::id()));
        drop(fs::remove_dir_all(&base));

        // 1. Legacy v0 JobSubmitted fixture without producer_descriptor_id replays cleanly.
        let v0_dir = base.join("v0_legacy");
        fs::create_dir_all(&v0_dir).ok()?;
        fs::write(v0_dir.join(EVENT_LOG_FILE_NAME), EVENT_LOG_V0_SUB).ok()?;
        let v0_snap = SessionPersistence::open_readonly(&v0_dir)
            .ok()?
            .load_readonly_event_log_snapshot()
            .ok()?;
        let v0_state = ExecutionState::replay(&v0_snap.accepted).ok()?;
        assert_eq!(
            v0_state
                .view()
                .job(JobId::const_new::<1>())
                .and_then(|j| j.producer_descriptor_id.clone()),
            None
        );

        // 2. Golden ProducerDescriptor v0 & v1 decode with instruction_digest, prompt_digest=None,
        //    and preserved format_version; v2 decodes with both digests; v3 fails closed.
        let expected_v0 = ProducerDescriptor::new(
            ProviderName::try_new("codex".to_owned()).ok()?,
            Some(ModelName::try_new("gpt-5".to_owned()).ok()?),
            Some(ArtifactDigest::from_bytes(b"foobar").ok()?),
            None,
        )
        .with_format_version(FormatVersion::LEGACY_V0)
        .with_pattern(ProducerPatternRef::new(
            PatternId::try_new("remediation".to_owned()).ok()?,
            PatternVersion::const_new::<1>(),
        ));
        let expected_v1 = expected_v0.clone().with_format_version(FormatVersion::V1);
        assert_eq!(
            ProducerDescriptor::decode_json(PRODUCER_V0.as_bytes()),
            Ok(expected_v0.clone())
        );
        assert_eq!(PRODUCER_V0.as_bytes(), expected_v0.encode_canonical_json().as_slice());
        assert_eq!(
            ProducerDescriptor::decode_json(PRODUCER_V1.as_bytes()),
            Ok(expected_v1.clone())
        );
        assert_eq!(PRODUCER_V1.as_bytes(), expected_v1.encode_canonical_json().as_slice());

        let expected_v2 = ProducerDescriptor::new(
            ProviderName::try_new("codex".to_owned()).ok()?,
            Some(ModelName::try_new("gpt-5".to_owned()).ok()?),
            Some(ArtifactDigest::from_bytes(b"standing-policy-v2").ok()?),
            Some(ArtifactDigest::from_bytes(b"rendered-prompt-v2").ok()?),
        )
        .with_format_version(FormatVersion::V2)
        .with_pattern(ProducerPatternRef::new(
            PatternId::try_new("remediation".to_owned()).ok()?,
            PatternVersion::const_new::<1>(),
        ));
        assert_eq!(
            ProducerDescriptor::decode_json(PRODUCER_V2.as_bytes()),
            Ok(expected_v2.clone())
        );
        assert_eq!(PRODUCER_V2.as_bytes(), expected_v2.encode_canonical_json().as_slice());

        let expected_v3 = expected_v2.clone().with_format_version(FormatVersion::CURRENT);
        assert_eq!(
            ProducerDescriptor::decode_json(PRODUCER_V3.as_bytes()),
            Ok(expected_v3.clone())
        );
        assert_eq!(PRODUCER_V3.as_bytes(), expected_v3.encode_canonical_json().as_slice());

        assert!(matches!(
            ProducerDescriptor::decode_json(PRODUCER_V4.as_bytes()),
            Err(ProducerDescriptorDecodeError::UnsupportedFormatVersion(err))
                if err.artifact() == PersistedArtifactKind::ProducerDescriptor
                    && err.found() == 4
                    && err.max_supported() == FormatVersion::CURRENT
        ));

        verify_rt_30_v1_and_v2_durable_resolution(&base, &expected_v1, &expected_v2)?;
        drop(fs::remove_dir_all(&base));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

/// Bound to `spec/features/runtime.feature` (`@RT-31`).
#[test]
fn rt_31_durable_artifact_store_syncs_dedup_hits_and_rejects_unhealthy_artifact_dirs() {
    use std::fs;

    use symbiote_runtime::{ArtifactLookup, ArtifactStore, FileArtifactStore, SessionPersistence};

    let checked = (|| -> Option<()> {
        let base = std::env::temp_dir()
            .join(format!("symbiote-rt31-artifact-durability-{}", std::process::id()));
        drop(fs::remove_dir_all(&base));

        // 1. Absent artifacts directory passes read-only health check without creating anything.
        let session_dir = base.join("session");
        fs::create_dir_all(&session_dir).ok()?;
        let ro_persistence = SessionPersistence::open_readonly(&session_dir).ok()?;
        let ro_absent = ro_persistence.open_readonly_artifact_store();
        assert!(ro_absent.check_directory_health().is_ok());
        assert!(!ro_persistence.artifacts_dir().exists());

        // 2. Writable store persists and deduplicates cleanly across reopen.
        let persistence = SessionPersistence::open(&session_dir).ok()?;
        let mut store = persistence.open_artifact_store().ok()?;
        assert!(store.check_directory_health().is_ok());
        let payload = b"durable-standing-instructions";
        let digest = store.put(payload).ok()?;
        assert_eq!(store.put(payload), Ok(digest.clone()));
        let mut reopened = persistence.open_artifact_store().ok()?;
        assert_eq!(reopened.put(payload), Ok(digest.clone()));
        assert_eq!(
            persistence.open_readonly_artifact_store().get(&digest),
            ArtifactLookup::Available(payload.to_vec())
        );

        // 3. Regular file at artifacts/ fails health check and writable open identically.
        let file_session = base.join("file-session");
        fs::create_dir_all(&file_session).ok()?;
        fs::write(file_session.join(symbiote_runtime::ARTIFACTS_DIR_NAME), b"blocker").ok()?;
        let file_ro = SessionPersistence::open_readonly(&file_session).ok()?;
        assert!(file_ro.open_readonly_artifact_store().check_directory_health().is_err());
        assert!(SessionPersistence::open(&file_session).ok()?.open_artifact_store().is_err());

        // 4. Unreadable artifacts/ directory fails health check and writable open on Unix.
        #[cfg(unix)]
        {
            use std::os::unix::fs::{PermissionsExt as _, symlink};

            let dangling_session = base.join("dangling-session");
            fs::create_dir_all(&dangling_session).ok()?;
            symlink(
                dangling_session.join("missing"),
                dangling_session.join(symbiote_runtime::ARTIFACTS_DIR_NAME),
            )
            .ok()?;
            assert!(
                FileArtifactStore::open_readonly(
                    dangling_session.join(symbiote_runtime::ARTIFACTS_DIR_NAME)
                )
                .check_directory_health()
                .is_err()
            );

            let unreadable_session = base.join("unreadable-session");
            let unreadable_dir = unreadable_session.join(symbiote_runtime::ARTIFACTS_DIR_NAME);
            fs::create_dir_all(&unreadable_dir).ok()?;
            fs::set_permissions(&unreadable_dir, fs::Permissions::from_mode(0o000)).ok()?;
            let readonly_health =
                FileArtifactStore::open_readonly(&unreadable_dir).check_directory_health();
            let writable_open = FileArtifactStore::open(&unreadable_dir);
            fs::set_permissions(&unreadable_dir, fs::Permissions::from_mode(0o700)).ok()?;
            assert!(readonly_health.is_err());
            assert!(writable_open.is_err());
        }

        drop(fs::remove_dir_all(&base));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

/// Bound to `spec/features/runtime.feature` (`@RT-32`).
#[test]
fn rt_32_durable_artifact_store_enforces_calibrated_per_artifact_and_aggregate_bounds() {
    use std::fs;

    use symbiote_runtime::{ArtifactStore, ArtifactStoreError, FileArtifactStore};

    let checked = (|| -> Option<()> {
        let base = std::env::temp_dir()
            .join(format!("symbiote-rt32-artifact-bounds-{}", std::process::id()));
        drop(fs::remove_dir_all(&base));

        // 1. Default store uses calibrated 256 KiB per-artifact bound and rejects 256 KiB + 1.
        let default_dir = base.join("default");
        let mut default_store = FileArtifactStore::open(&default_dir).ok()?;
        assert_eq!(default_store.max_bytes(), 256 * 1024);
        assert_eq!(default_store.max_artifacts(), 65_536);
        assert_eq!(default_store.max_total_bytes(), 128 * 1024 * 1024);
        let max_blob = vec![b'a'; FileArtifactStore::DEFAULT_MAX_ARTIFACT_BYTES];
        let max_digest = default_store.put(&max_blob).ok()?;
        assert_eq!(default_store.put(&max_blob), Ok(max_digest));
        let oversize_blob = vec![b'b'; FileArtifactStore::DEFAULT_MAX_ARTIFACT_BYTES + 1];
        assert_eq!(
            default_store.put(&oversize_blob),
            Err(ArtifactStoreError::PayloadTooLarge {
                size: FileArtifactStore::DEFAULT_MAX_ARTIFACT_BYTES + 1,
                max_bytes: FileArtifactStore::DEFAULT_MAX_ARTIFACT_BYTES,
            })
        );

        // 2. Bounded store enforces aggregate file-count and total-byte caps across reopen,
        //    while allowing deduplication hits at exact capacity.
        let bounded_dir = base.join("bounded");
        let mut bounded = FileArtifactStore::open_with_limits(&bounded_dir, 64, 2, 20).ok()?;
        let d1 = bounded.put(b"0123456789").ok()?;
        let d2 = bounded.put(b"abcdefghij").ok()?;
        assert_eq!(bounded.put(b"0123456789"), Ok(d1));
        assert!(matches!(bounded.put(b"z"), Err(ArtifactStoreError::Backend(_))));

        let mut reopened = FileArtifactStore::open_with_limits(&bounded_dir, 64, 3, 20).ok()?;
        assert_eq!(reopened.stored_artifacts(), 2);
        assert_eq!(reopened.stored_total_bytes(), 20);
        assert_eq!(reopened.put(b"abcdefghij"), Ok(d2));
        assert!(matches!(reopened.put(b"1"), Err(ArtifactStoreError::Backend(_))));

        drop(fs::remove_dir_all(&base));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

/// Bound to `spec/features/runtime.feature` (`@RT-33`).
#[test]
fn rt_33_writable_artifact_store_sweeps_dead_pid_temps_and_preserves_active_and_non_temp_files() {
    use std::fs;

    use symbiote_runtime::{ArtifactLookup, ArtifactStore, FileArtifactStore};

    let checked = (|| -> Option<()> {
        let base = std::env::temp_dir()
            .join(format!("symbiote-rt33-artifact-sweep-{}", std::process::id()));
        drop(fs::remove_dir_all(&base));

        let artifacts_dir = base.join("artifacts");
        let mut initial = FileArtifactStore::open(&artifacts_dir).ok()?;
        let live_payload = b"persisted-artifact-payload";
        let digest = initial.put(live_payload).ok()?;
        let hex = digest.as_str();
        drop(initial);

        let own_pid = std::process::id();
        let active_tmp = artifacts_dir.join(format!(".tmp-{hex}-{own_pid}-0"));
        let dir_tmp = artifacts_dir.join(format!(".tmp-{hex}-{own_pid}-1"));
        let unrelated = artifacts_dir.join("README.txt");
        fs::write(&active_tmp, b"active-writer-temp").ok()?;
        fs::create_dir(&dir_tmp).ok()?;
        fs::write(&unrelated, b"do-not-delete").ok()?;

        #[cfg(unix)]
        let (dead_tmp, link_tmp, link_target) = {
            // Spawn and reap a trivial subprocess to obtain a guaranteed-dead OS PID.
            let mut child = std::process::Command::new("/bin/sh").args(["-c", ":"]).spawn().ok()?;
            let dead_pid = child.id();
            let _status = child.wait().ok()?;

            let dead_file = artifacts_dir.join(format!(".tmp-{hex}-{dead_pid}-0"));
            fs::write(&dead_file, b"abandoned-crash-temp").ok()?;

            let target = base.join("external-target");
            fs::write(&target, b"untouched-target").ok()?;
            let link = artifacts_dir.join(format!(".tmp-{hex}-{dead_pid}-1"));
            std::os::unix::fs::symlink(&target, &link).ok()?;
            (dead_file, link, target)
        };

        // 1. Read-only open never deletes or mutates any file.
        let ro = FileArtifactStore::open_readonly(&artifacts_dir);
        assert_eq!(ro.get(&digest), ArtifactLookup::Available(live_payload.to_vec()));
        #[cfg(unix)]
        assert!(dead_tmp.is_file());

        // 2. Writable open sweeps only the dead-PID regular temp file and preserves everything else.
        let reopened = FileArtifactStore::open(&artifacts_dir).ok()?;
        assert_eq!(reopened.get(&digest), ArtifactLookup::Available(live_payload.to_vec()));
        assert!(active_tmp.is_file());
        assert!(dir_tmp.is_dir());
        assert!(unrelated.is_file());
        #[cfg(unix)]
        {
            assert!(!dead_tmp.exists());
            assert!(fs::symlink_metadata(&link_tmp).is_ok());
            assert_eq!(
                fs::read(&link_target).ok().as_deref(),
                Some(b"untouched-target".as_slice())
            );
            // 5 remaining entries: real artifact, active_tmp, dir_tmp, unrelated, link_tmp.
            assert_eq!(reopened.stored_artifacts(), 5);
        }

        drop(fs::remove_dir_all(&base));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

/// Bound to `spec/features/runtime.feature` (`@RT-34`).
#[test]
fn rt_34_readonly_file_openers_fail_closed_immediately_on_fifos_and_non_regular_files() {
    use std::fs;
    use std::time::{Duration, Instant};

    use symbiote_runtime::{
        ArtifactDigest, ArtifactLookup, ArtifactStatus, ArtifactStore as _, FileContextLog,
        FileEventLogStore, SessionPersistence, StoreError, load_context_store,
    };

    let checked = (|| -> Option<()> {
        let base = std::env::temp_dir()
            .join(format!("symbiote-rt34-fifo-readonly-{}", std::process::id()));
        drop(fs::remove_dir_all(&base));

        // 1. Directory planted at each read-only state path fails closed cleanly on all OSes.
        let dir_case = base.join("dir_case");
        fs::create_dir_all(&dir_case).ok()?;
        let persistence = SessionPersistence::open_readonly(&dir_case).ok()?;
        fs::create_dir_all(persistence.event_log_path()).ok()?;
        fs::create_dir_all(persistence.context_log_path()).ok()?;
        fs::create_dir_all(persistence.contexts_path()).ok()?;
        let digest = ArtifactDigest::from_bytes(b"dir-artifact").ok()?;
        let ro_artifacts = persistence.open_readonly_artifact_store();
        fs::create_dir_all(ro_artifacts.artifact_path(&digest)).ok()?;

        let start = Instant::now();
        assert_eq!(
            FileEventLogStore::load_snapshot_readonly(&dir_case),
            Err(StoreError::InvalidPath(symbiote_runtime::StorePathError::NotARegularFile))
        );
        assert_eq!(
            FileContextLog::<String>::load_readonly(&dir_case),
            Err(StoreError::InvalidPath(symbiote_runtime::StorePathError::NotARegularFile))
        );
        assert_eq!(
            load_context_store::<String>(persistence.contexts_path()),
            Err(StoreError::InvalidPath(symbiote_runtime::StorePathError::NotARegularFile))
        );
        assert_eq!(ro_artifacts.get(&digest), ArtifactLookup::Unavailable(ArtifactStatus::Invalid));
        assert!(start.elapsed() < Duration::from_secs(2));

        // 2. Real POSIX FIFOs planted at all read-only runtime state paths return fail-closed immediately.
        #[cfg(unix)]
        {
            use std::process::Command;

            let fifo_case = base.join("fifo_case");
            fs::create_dir_all(&fifo_case).ok()?;
            let fifo_p = SessionPersistence::open_readonly(&fifo_case).ok()?;
            let fifo_ro_artifacts = fifo_p.open_readonly_artifact_store();
            fs::create_dir_all(fifo_p.artifacts_dir()).ok()?;
            let fifo_digest = ArtifactDigest::from_bytes(b"fifo-artifact").ok()?;
            let paths = [
                fifo_p.event_log_path(),
                fifo_p.context_log_path(),
                fifo_p.contexts_path(),
                fifo_ro_artifacts.artifact_path(&fifo_digest),
            ];
            for path in &paths {
                let status = Command::new("mkfifo").arg(path).status().ok()?;
                assert!(status.success());
            }

            let fifo_start = Instant::now();
            assert_eq!(
                FileEventLogStore::load_snapshot_readonly(&fifo_case),
                Err(StoreError::InvalidPath(symbiote_runtime::StorePathError::NotARegularFile))
            );
            assert_eq!(
                FileContextLog::<String>::load_readonly(&fifo_case),
                Err(StoreError::InvalidPath(symbiote_runtime::StorePathError::NotARegularFile))
            );
            assert_eq!(
                load_context_store::<String>(fifo_p.contexts_path()),
                Err(StoreError::InvalidPath(symbiote_runtime::StorePathError::NotARegularFile))
            );
            assert_eq!(
                fifo_ro_artifacts.get(&fifo_digest),
                ArtifactLookup::Unavailable(ArtifactStatus::Invalid)
            );
            assert!(fifo_start.elapsed() < Duration::from_secs(2));
        }

        drop(fs::remove_dir_all(&base));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

fn assert_rt_35_post_recovery_runs_v1_splice<S: EventLogStore>(
    after: &mut Coordinator<
        String,
        S,
        InMemoryPatternCatalog<CapabilityId, GuardTag>,
        DurableAckWorker,
        DeterministicEnv,
        CausalFifoRanker,
    >,
    j1: JobId,
    tag: GuardTag,
) {
    assert_eq!(after.worker().unacked, None);
    assert_eq!(after.worker().acked_jobs, vec![j1]);
    assert_eq!(after.view().event_log().rejected().len(), 0);
    // Splice runs the historically resolved v1 workflow (cap 10), then completes.
    assert_eq!(after.tick().map(|o| o.kind()), Ok(TickKind::Progressed)); // SpliceAdmitted
    assert_eq!(after.tick().map(|o| o.kind()), Ok(TickKind::Progressed)); // Job 2 Created
    assert_eq!(after.tick().map(|o| o.kind()), Ok(TickKind::Progressed)); // Job 2 Submitted
    let j2 = JobId::const_new::<2>();
    assert_eq!(after.view().job(j2).map(|r| r.capability), Some(CapabilityId::const_new::<10>()));
    after.worker_mut().reports.push_back(WorkerReport::Started { job: j2 });
    after.worker_mut().reports.push_back(WorkerReport::Succeeded {
        job: j2,
        outcome: tag,
        context_delta: vec!["spliced-v1".to_owned()],
        expansion: None,
    });
    assert_eq!(after.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
    assert_eq!(after.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
    // Downstream parent step (cap 2) runs after the v1 splice exits, then the session completes.
    assert_eq!(after.tick().map(|o| o.kind()), Ok(TickKind::Progressed)); // Job 3 Created
    assert_eq!(after.tick().map(|o| o.kind()), Ok(TickKind::Progressed)); // Job 3 Submitted
    let j3 = JobId::const_new::<3>();
    assert_eq!(after.view().job(j3).map(|r| r.capability), Some(CapabilityId::const_new::<2>()));
    after.worker_mut().reports.push_back(WorkerReport::Started { job: j3 });
    after.worker_mut().reports.push_back(WorkerReport::Succeeded {
        job: j3,
        outcome: tag,
        context_delta: vec!["parent-final".to_owned()],
        expansion: None,
    });
    assert_eq!(after.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
    assert_eq!(after.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
    assert_eq!(after.tick().map(|o| o.kind()), Ok(TickKind::Completed));
    assert_eq!(after.view().event_log().rejected().len(), 0);
}

/// `@RT-35`: Versionless `PatternRef` recovery acknowledges via historically resolved `(P, v1)`
/// even after pattern `P` advances to `v2` in `PatternCatalog` before crash recovery.
#[test]
fn rt_35_mutable_catalog_versionless_pattern_ref_recovers_via_historical_version() {
    let checked = (|| -> Option<()> {
        let wf =
            sequence(vec![CapabilityId::const_new::<1>(), CapabilityId::const_new::<2>()]).ok()?;
        let wf_v1 = sequence(vec![CapabilityId::const_new::<10>()]).ok()?;
        let wf_v2 = sequence(vec![CapabilityId::const_new::<20>()]).ok()?;
        let pid = PatternId::try_new("remediation/mutable".to_owned()).ok()?;
        let (v1, v2) = (PatternVersion::const_new::<1>(), PatternVersion::const_new::<2>());
        let (tag, j1) = (GuardTag::const_new::<1>(), JobId::const_new::<1>());
        let report_v1_ref = WorkerReport::Succeeded {
            job: j1,
            outcome: tag,
            context_delta: vec!["phase-1".to_owned()],
            expansion: Some(ExpansionProposal::PatternRef { id: pid.clone(), version: None }),
        };

        // 1. In-memory store recovery after P advances v1 -> v2.
        let mut catalog = InMemoryPatternCatalog::<CapabilityId, GuardTag>::new();
        catalog.register(Pattern::new(pid.clone(), v1, wf_v1.clone())).ok()?;
        let mut before = Coordinator::new(
            InMemoryEventLogStore::new(),
            catalog.clone(),
            DurableAckWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
            ContextStore::<String>::new(),
        );
        before
            .start_session(SessionId::const_new::<435>(), wf.clone(), Context::empty(), tag)
            .ok()?;
        for _ in 0..2 {
            assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        }
        before.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
        before.worker_mut().reports.push_back(report_v1_ref.clone());
        for _ in 0..2 {
            assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        }

        catalog.register(Pattern::new(pid.clone(), v2, wf_v2.clone())).ok()?;
        let retained = DurableAckWorker {
            session: before.worker().session,
            unacked: Some(report_v1_ref.clone()),
            ..DurableAckWorker::default()
        };
        let mut after = Coordinator::recover(
            before.store().clone(),
            catalog,
            retained,
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
            before.contexts().clone(),
        )
        .ok()?;
        assert_rt_35_post_recovery_runs_v1_splice(&mut after, j1, tag);

        // 2. Durable FileEventLogStore recovery across disk reopen after P advances v1 -> v2.
        #[cfg(feature = "serde")]
        rt_35_disk_recovery(wf, wf_v1, wf_v2, pid, v1, v2, tag, j1, report_v1_ref)?;

        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[cfg(feature = "serde")]
#[expect(clippy::too_many_arguments, reason = "test helper sharing fixture inputs")]
fn rt_35_disk_recovery(
    wf: WorkflowNet<CapabilityId, GuardTag>,
    wf_v1: WorkflowNet<CapabilityId, GuardTag>,
    wf_v2: WorkflowNet<CapabilityId, GuardTag>,
    pid: PatternId,
    v1: PatternVersion,
    v2: PatternVersion,
    tag: GuardTag,
    j1: JobId,
    report_v1_ref: WorkerReport<String>,
) -> Option<()> {
    use symbiote_runtime::SessionPersistence;

    let dir = std::env::temp_dir().join(format!("symbiote-rt35-{}", std::process::id()));
    drop(std::fs::remove_dir_all(&dir));
    let bundle = SessionPersistence::open(&dir).ok()?;
    let mut disk_cat = InMemoryPatternCatalog::<CapabilityId, GuardTag>::new();
    disk_cat.register(Pattern::new(pid.clone(), v1, wf_v1)).ok()?;
    let mut disk_before = Coordinator::new(
        bundle.open_event_log().ok()?,
        disk_cat.clone(),
        DurableAckWorker::default(),
        DeterministicEnv::new(),
        SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
        bundle.load_contexts().ok()?,
    );
    disk_before.start_session(SessionId::const_new::<436>(), wf, Context::empty(), tag).ok()?;
    for _ in 0..2 {
        assert_eq!(disk_before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
    }
    disk_before.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
    disk_before.worker_mut().reports.push_back(report_v1_ref.clone());
    for _ in 0..2 {
        assert_eq!(disk_before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
    }
    let disk_session = disk_before.worker().session;
    bundle.save_contexts(disk_before.contexts()).ok()?;
    drop(disk_before);

    disk_cat.register(Pattern::new(pid, v2, wf_v2)).ok()?;
    let reopened = SessionPersistence::open(&dir).ok()?;
    let disk_retained = DurableAckWorker {
        session: disk_session,
        unacked: Some(report_v1_ref),
        ..DurableAckWorker::default()
    };
    let mut disk_after = Coordinator::recover(
        reopened.open_event_log().ok()?,
        disk_cat,
        disk_retained,
        DeterministicEnv::new(),
        SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
        reopened.load_contexts().ok()?,
    )
    .ok()?;
    assert_rt_35_post_recovery_runs_v1_splice(&mut disk_after, j1, tag);
    drop(disk_after);
    drop(std::fs::remove_dir_all(&dir));
    Some(())
}

#[derive(Default)]
struct Rt36SteeringCaptureWorker {
    dispatched: Vec<JobId>,
    delivered: Vec<(JobId, Vec<symbiote_runtime::SteeringGuidance>)>,
    reports: VecDeque<WorkerReport<String>>,
}

impl WorkerPort<String> for Rt36SteeringCaptureWorker {
    fn dispatch(&mut self, job: DispatchedJob<String>) -> Result<(), WorkerError> {
        self.dispatched.push(job.job_id);
        Ok(())
    }

    fn send_cancel(&mut self, _job: JobId, _signal: symbiote_runtime::CancelSignal) {}

    fn poll_report(&mut self) -> Option<WorkerReport<String>> {
        self.reports.pop_front()
    }

    fn poll_durable_report(&mut self) -> Option<WorkerReport<String>> {
        self.poll_report()
    }

    fn poll_sequenced_report(&mut self) -> Option<symbiote_runtime::SequencedWorkerReport<String>> {
        None
    }

    fn acknowledge_report(&mut self, _job: JobId) {}

    fn unacknowledged_report(&self) -> Option<WorkerReport<String>> {
        None
    }

    fn unacknowledged_report_seq(&self) -> Option<symbiote_runtime::JobReportSeq> {
        None
    }

    fn job_ownership(&self, _job: JobId) -> WorkerJobOwnership {
        WorkerJobOwnership::Unknown
    }

    fn next_job_deadline(
        &self,
        _target: symbiote_runtime::JobDeadlineTarget,
    ) -> Option<symbiote_runtime::EpochMillis> {
        None
    }

    fn current_epoch_millis(&self) -> Option<symbiote_runtime::EpochMillis> {
        None
    }

    fn session_binding(&self) -> Option<SessionBinding> {
        None
    }

    fn retention_state(&self) -> symbiote_runtime::WorkerRetentionState {
        symbiote_runtime::WorkerRetentionState::Clean
    }

    fn verify_session_binding(
        &self,
        expected: SessionBinding,
    ) -> Result<(), symbiote_runtime::WorkerSessionError> {
        symbiote_runtime::verify_worker_session_binding(
            self.session_binding(),
            self.retention_state(),
            expected,
        )
    }

    fn bind_session(
        &mut self,
        _binding: SessionBinding,
    ) -> Result<(), symbiote_runtime::WorkerSessionError> {
        Ok(())
    }

    fn session_initial_context(&self) -> Option<&Context<String>> {
        None
    }

    fn verify_session_binding_with_context(
        &self,
        expected: SessionBinding,
        initial_context: &Context<String>,
    ) -> Result<(), symbiote_runtime::WorkerSessionError> {
        symbiote_runtime::verify_worker_session_context_match(
            self.verify_session_binding(expected),
            self.session_binding(),
            self.session_initial_context().is_none_or(|ctx| ctx == initial_context),
            expected,
        )
    }

    fn bind_session_with_context(
        &mut self,
        binding: SessionBinding,
        initial_context: &Context<String>,
    ) -> Result<(), symbiote_runtime::WorkerSessionError> {
        self.verify_session_binding_with_context(binding, initial_context)?;
        self.bind_session(binding)
    }

    fn restore_job_report_cursor(
        &mut self,
        _job: JobId,
        _cursor: symbiote_runtime::JobReportCursor,
    ) {
    }

    fn producer_provenance(
        &self,
        _job: &DispatchedJob<String>,
    ) -> symbiote_runtime::ProducerProvenance {
        symbiote_runtime::ProducerProvenance::Synthetic
    }

    fn deliver_steering_guidance(
        &mut self,
        job: JobId,
        guidance: &[symbiote_runtime::SteeringGuidance],
    ) {
        self.delivered.push((job, guidance.to_vec()));
    }
}

fn assert_rt_36_overflow_fails_closed() -> Option<()> {
    use symbiote_runtime::{MAX_PENDING_STEERING_GUIDANCE, SteeringError, SteeringGuidance};

    let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
    let mut overflow_coord = Coordinator::new(
        InMemoryEventLogStore::new(),
        InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
        Rt36SteeringCaptureWorker::default(),
        DeterministicEnv::new(),
        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
        ContextStore::<String>::new(),
    );
    drop(
        overflow_coord
            .start_session(
                SessionId::const_new::<436>(),
                wf,
                Context::empty(),
                GuardTag::const_new::<1>(),
            )
            .ok()?,
    );
    for idx in 0..MAX_PENDING_STEERING_GUIDANCE {
        let entry = SteeringGuidance::try_new(format!("hint-{idx}")).ok()?;
        drop(overflow_coord.inject_guidance(entry).ok()?);
        assert_eq!(overflow_coord.pending_guidance().len(), idx + 1);
    }
    let extra = SteeringGuidance::try_new("overflow".to_owned()).ok()?;
    assert_eq!(
        overflow_coord.inject_guidance(extra),
        Err(RuntimeError::Steering(SteeringError::QueueFull {
            max: MAX_PENDING_STEERING_GUIDANCE,
        }))
    );
    Some(())
}

// @RT-36
#[test]
fn rt_36_coordinator_steering_pause_inject_guidance_and_resume() {
    use symbiote_runtime::{
        CoordinatorSteeringState, OrderedWorkerPort, SequencedWorkerReport, SteeringGuidance,
    };

    let checked = (|| -> Option<()> {
        let tag = GuardTag::const_new::<1>();
        let wf =
            sequence(vec![CapabilityId::const_new::<1>(), CapabilityId::const_new::<2>()]).ok()?;
        let worker = OrderedWorkerPort::new(Rt36SteeringCaptureWorker::default());
        let mut coord = Coordinator::new(
            InMemoryEventLogStore::new(),
            InMemoryPatternCatalog::new(),
            worker,
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
            ContextStore::new(),
        );

        assert_eq!(coord.steering_state(), CoordinatorSteeringState::Running);
        drop(coord.start_session(SessionId::const_new::<437>(), wf, Context::empty(), tag).ok()?);

        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        let j1 = JobId::const_new::<1>();
        assert_eq!(coord.worker().inner().dispatched, vec![j1]);

        coord
            .worker_mut()
            .enqueue_sequenced_report(SequencedWorkerReport {
                seq: symbiote_runtime::JobReportSeq::const_new::<1>(),
                report: WorkerReport::Started { job: j1 },
            })
            .ok()?;
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

        drop(coord.pause_admissions().ok()?);
        assert_eq!(coord.steering_state(), CoordinatorSteeringState::Paused);
        let g1 = SteeringGuidance::try_new("  prioritize determinism  ".to_owned()).ok()?;
        let g2 = SteeringGuidance::try_new("keep diff minimal".to_owned()).ok()?;
        drop(coord.inject_guidance(g1.clone()).ok()?);
        drop(coord.inject_guidance(g2.clone()).ok()?);
        assert_eq!(coord.pending_guidance().len(), 2);

        coord
            .worker_mut()
            .enqueue_sequenced_report(SequencedWorkerReport {
                seq: symbiote_runtime::JobReportSeq::const_new::<2>(),
                report: WorkerReport::Succeeded {
                    job: j1,
                    outcome: tag,
                    context_delta: vec!["step1".to_owned()],
                    expansion: None,
                },
            })
            .ok()?;
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Blocked));
        assert_eq!(coord.worker().inner().dispatched, vec![j1]);
        assert_eq!(coord.worker().inner().delivered.len(), 0);

        assert_rt_36_overflow_fails_closed()?;

        drop(coord.resume_admissions().ok()?);
        assert_eq!(coord.steering_state(), CoordinatorSteeringState::Running);
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        let j2 = JobId::const_new::<2>();
        assert_eq!(coord.worker().inner().dispatched, vec![j1, j2]);
        assert_eq!(coord.worker().inner().delivered, vec![(j2, vec![g1, g2])]);
        assert_eq!(coord.pending_guidance().len(), 0);

        coord
            .worker_mut()
            .enqueue_sequenced_report(SequencedWorkerReport {
                seq: symbiote_runtime::JobReportSeq::const_new::<1>(),
                report: WorkerReport::Started { job: j2 },
            })
            .ok()?;
        coord
            .worker_mut()
            .enqueue_sequenced_report(SequencedWorkerReport {
                seq: symbiote_runtime::JobReportSeq::const_new::<2>(),
                report: WorkerReport::Succeeded {
                    job: j2,
                    outcome: tag,
                    context_delta: vec!["step2".to_owned()],
                    expansion: None,
                },
            })
            .ok()?;
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Completed));
        assert!(coord.view().event_log().rejected().is_empty());
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

/// Bound to `spec/features/runtime.feature` (`@RT-04`).
#[test]
fn rt_04_cancel_ack_queued_before_cancel_request_with_wrong_token_is_refused() {
    let checked = (|| -> Option<()> {
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let mut coord = Coordinator::new(
            InMemoryEventLogStore::new(),
            InMemoryPatternCatalog::new(),
            ScriptedWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            ContextStore::new(),
        );
        let tag = GuardTag::const_new::<1>();
        let job = JobId::const_new::<1>();
        drop(coord.start_session(SessionId::const_new::<401>(), wf, Context::empty(), tag).ok()?);
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        coord.worker_mut().reports.push_back(WorkerReport::Started { job });
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

        let stale_token = EventId::try_new(1, 1).ok()?;
        coord
            .worker_mut()
            .reports
            .push_back(WorkerReport::CancelAcknowledged { job, cancel_event: stale_token });
        let real_token = coord.request_cancel(job).ok()?.id();
        assert_ne!(stale_token, real_token);

        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));
        assert_eq!(coord.view().job(job).map(JobRecord::phase), Some(JobPhase::Running));

        coord
            .worker_mut()
            .reports
            .push_back(WorkerReport::CancelAcknowledged { job, cancel_event: real_token });
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.view().job(job).map(JobRecord::phase), Some(JobPhase::CancelObserved));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

struct ClockedAckOnlyWorker {
    reports: VecDeque<WorkerReport<String>>,
    ownership: WorkerJobOwnership,
    clock: symbiote_runtime::ManualClock,
}

impl WorkerPort<String> for ClockedAckOnlyWorker {
    fn dispatch(&mut self, _job: DispatchedJob<String>) -> Result<(), WorkerError> {
        Ok(())
    }
    fn send_cancel(&mut self, _job: JobId, _signal: symbiote_runtime::CancelSignal) {}
    fn producer_provenance(
        &self,
        _job: &DispatchedJob<String>,
    ) -> symbiote_runtime::ProducerProvenance {
        symbiote_runtime::ProducerProvenance::Synthetic
    }
    fn poll_report(&mut self) -> Option<WorkerReport<String>> {
        self.reports.pop_front()
    }
    fn poll_durable_report(&mut self) -> Option<WorkerReport<String>> {
        self.poll_report()
    }
    fn poll_sequenced_report(&mut self) -> Option<symbiote_runtime::SequencedWorkerReport<String>> {
        None
    }
    fn acknowledge_report(&mut self, _job: JobId) {}
    fn unacknowledged_report(&self) -> Option<WorkerReport<String>> {
        None
    }
    fn unacknowledged_report_seq(&self) -> Option<symbiote_runtime::JobReportSeq> {
        None
    }
    fn job_ownership(&self, _job: JobId) -> WorkerJobOwnership {
        self.ownership
    }
    fn next_job_deadline(
        &self,
        _target: symbiote_runtime::JobDeadlineTarget,
    ) -> Option<symbiote_kernel::EpochMillis> {
        None
    }
    fn current_epoch_millis(&self) -> Option<symbiote_kernel::EpochMillis> {
        Some(symbiote_runtime::ClockPort::now_epoch_millis(&self.clock))
    }
    fn session_binding(&self) -> Option<SessionBinding> {
        None
    }
    fn retention_state(&self) -> symbiote_runtime::WorkerRetentionState {
        symbiote_runtime::WorkerRetentionState::Clean
    }
    fn verify_session_binding(
        &self,
        _expected: SessionBinding,
    ) -> Result<(), symbiote_runtime::WorkerSessionError> {
        Ok(())
    }
    fn bind_session(
        &mut self,
        _binding: SessionBinding,
    ) -> Result<(), symbiote_runtime::WorkerSessionError> {
        Ok(())
    }
    fn session_initial_context(&self) -> Option<&Context<String>> {
        None
    }
    fn verify_session_binding_with_context(
        &self,
        _expected: SessionBinding,
        _initial_context: &Context<String>,
    ) -> Result<(), symbiote_runtime::WorkerSessionError> {
        Ok(())
    }
    fn bind_session_with_context(
        &mut self,
        _binding: SessionBinding,
        _initial_context: &Context<String>,
    ) -> Result<(), symbiote_runtime::WorkerSessionError> {
        Ok(())
    }
    fn restore_job_report_cursor(
        &mut self,
        _job: JobId,
        _cursor: symbiote_runtime::JobReportCursor,
    ) {
    }
    fn deliver_steering_guidance(
        &mut self,
        _job: JobId,
        _guidance: &[symbiote_runtime::SteeringGuidance],
    ) {
    }
}

/// Bound to `spec/features/runtime.feature` (`@RT-20`).
#[test]
fn rt_20_cancel_observed_without_job_deadline_errors_after_30s_without_recording_cancelled() {
    use symbiote_runtime::{MAX_CANCEL_TERMINAL_WAIT_MILLIS, ManualClock};

    for ownership in [WorkerJobOwnership::Unknown, WorkerJobOwnership::Owned] {
        let checked = (|| -> Option<()> {
            let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
            let job = JobId::const_new::<1>();
            let mut coord = Coordinator::new(
                InMemoryEventLogStore::new(),
                InMemoryPatternCatalog::new(),
                ClockedAckOnlyWorker {
                    reports: VecDeque::new(),
                    ownership,
                    clock: ManualClock::new(),
                },
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                ContextStore::new(),
            );
            let tag = GuardTag::const_new::<1>();
            drop(
                coord
                    .start_session(SessionId::const_new::<402>(), wf, Context::empty(), tag)
                    .ok()?,
            );
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            coord.worker_mut().reports.push_back(WorkerReport::Started { job });
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            let cancel_event = coord.request_cancel(job).ok()?.id();
            coord
                .worker_mut()
                .reports
                .push_back(WorkerReport::CancelAcknowledged { job, cancel_event });
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

            let _ = coord.worker().clock.advance_millis(MAX_CANCEL_TERMINAL_WAIT_MILLIS - 1);
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Blocked));
            let _ = coord.worker().clock.advance_millis(1);
            assert_eq!(coord.tick(), Err(RuntimeError::CancelTerminalOverdue(job)));
            assert_eq!(coord.view().job(job).map(JobRecord::phase), Some(JobPhase::CancelObserved));
            assert_eq!(coord.view().admission_count(), 1);

            coord
                .worker_mut()
                .reports
                .push_back(WorkerReport::Failed { job, reason: FailureKind::Cancelled });
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            assert_eq!(coord.view().job(job).map(JobRecord::phase), Some(JobPhase::Cancelled));
            assert_eq!(coord.tick(), Ok(TickOutcome::Idle));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }
}

fn run_rt_37_phase1_pause_and_crash(
    dir: &std::path::Path,
    tag: GuardTag,
    g1: &symbiote_runtime::SteeringGuidance,
    g2: &symbiote_runtime::SteeringGuidance,
) -> Option<()> {
    use symbiote_runtime::{
        FileContextLog, FileEventLogStore, OrderedWorkerPort, SequencedWorkerReport,
    };

    let wf = sequence(vec![CapabilityId::const_new::<1>(), CapabilityId::const_new::<2>()]).ok()?;
    let j1 = JobId::const_new::<1>();
    let store = FileEventLogStore::open(dir).ok()?;
    let (context_log, contexts) = FileContextLog::<String>::open(dir).ok()?;
    let mut coord = Coordinator::with_context_sink(
        store,
        InMemoryPatternCatalog::new(),
        OrderedWorkerPort::new(Rt36SteeringCaptureWorker::default()),
        DeterministicEnv::new(),
        SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
        contexts,
        context_log,
    );
    drop(coord.start_session(SessionId::const_new::<438>(), wf, Context::empty(), tag).ok()?);
    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
    coord
        .worker_mut()
        .enqueue_sequenced_report(SequencedWorkerReport {
            seq: symbiote_runtime::JobReportSeq::const_new::<1>(),
            report: WorkerReport::Started { job: j1 },
        })
        .ok()?;
    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
    drop(coord.pause_admissions().ok()?);
    drop(coord.inject_guidance(g1.clone()).ok()?);
    drop(coord.inject_guidance(g2.clone()).ok()?);
    coord
        .worker_mut()
        .enqueue_sequenced_report(SequencedWorkerReport {
            seq: symbiote_runtime::JobReportSeq::const_new::<2>(),
            report: WorkerReport::Succeeded {
                job: j1,
                outcome: tag,
                context_delta: vec!["step1".to_owned()],
                expansion: None,
            },
        })
        .ok()?;
    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Blocked));
    Some(())
}

// @RT-37
#[test]
fn rt_37_durable_paused_state_and_queued_guidance_survive_file_store_crash_recovery() {
    use symbiote_runtime::{
        CoordinatorSteeringState, FileContextLog, FileEventLogStore, OrderedWorkerPort,
        SequencedWorkerReport, SteeringGuidance,
    };

    let checked = (|| -> Option<()> {
        let dir = std::env::temp_dir()
            .join(format!("symbiote-rt-37-durable-steering-{}", std::process::id()));
        drop(std::fs::remove_dir_all(&dir));
        let tag = GuardTag::const_new::<1>();
        let j2 = JobId::const_new::<2>();
        let g1 = SteeringGuidance::try_new("preserve pause across crash".to_owned()).ok()?;
        let g2 = SteeringGuidance::try_new("deliver FIFO after explicit resume".to_owned()).ok()?;

        run_rt_37_phase1_pause_and_crash(&dir, tag, &g1, &g2)?;

        let store = FileEventLogStore::open(&dir).ok()?;
        let (context_log, contexts) = FileContextLog::<String>::open(&dir).ok()?;
        let mut recovered = Coordinator::recover_with_context_sink(
            store,
            InMemoryPatternCatalog::new(),
            OrderedWorkerPort::new(Rt36SteeringCaptureWorker::default()),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
            contexts,
            context_log,
        )
        .ok()?;
        assert_eq!(recovered.steering_state(), CoordinatorSteeringState::Paused);
        assert_eq!(recovered.pending_guidance(), &[g1.clone(), g2.clone()]);
        assert_eq!(recovered.tick().map(|o| o.kind()), Ok(TickKind::Blocked));
        assert_eq!(recovered.worker().inner().dispatched, Vec::<JobId>::new());
        assert_eq!(recovered.pending_guidance(), &[g1.clone(), g2.clone()]);

        drop(recovered.resume_admissions().ok()?);
        assert_eq!(recovered.steering_state(), CoordinatorSteeringState::Running);
        assert_eq!(recovered.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(recovered.worker().inner().dispatched, vec![j2]);
        assert_eq!(recovered.worker().inner().delivered, vec![(j2, vec![g1.clone(), g2.clone()])]);
        assert_eq!(recovered.pending_guidance(), []);
        assert_eq!(recovered.view().job_consumed_guidance(j2), &[g1, g2]);

        recovered
            .worker_mut()
            .enqueue_sequenced_report(SequencedWorkerReport {
                seq: symbiote_runtime::JobReportSeq::const_new::<1>(),
                report: WorkerReport::Started { job: j2 },
            })
            .ok()?;
        recovered
            .worker_mut()
            .enqueue_sequenced_report(SequencedWorkerReport {
                seq: symbiote_runtime::JobReportSeq::const_new::<2>(),
                report: WorkerReport::Succeeded {
                    job: j2,
                    outcome: tag,
                    context_delta: vec!["step2".to_owned()],
                    expansion: None,
                },
            })
            .ok()?;
        assert_eq!(recovered.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(recovered.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(recovered.tick().map(|o| o.kind()), Ok(TickKind::Completed));

        drop(std::fs::remove_dir_all(&dir));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

fn run_rt_38_phase1_seed_three_sessions_and_crash(
    dir: &std::path::Path,
    tag: GuardTag,
    g_s2: &symbiote_runtime::SteeringGuidance,
) -> Option<()> {
    use symbiote_runtime::{
        FileContextLog, FileEventLogStore, OrderedWorkerPort, SequencedWorkerReport,
    };

    let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
    let s1 = SessionId::const_new::<1>();
    let s2 = SessionId::const_new::<2>();
    let s3 = SessionId::const_new::<3>();
    let store = FileEventLogStore::open(dir).ok()?;
    let (ctx_log, ctxs) = FileContextLog::<String>::open(dir).ok()?;
    let mut coord = Coordinator::with_context_sink(
        store,
        InMemoryPatternCatalog::new(),
        OrderedWorkerPort::new(Rt36SteeringCaptureWorker::default()),
        DeterministicEnv::new(),
        SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
        ctxs,
        ctx_log,
    );
    drop(
        coord
            .start_session(s1, wf.clone(), Context::try_new(vec!["s1".to_owned()]).ok()?, tag)
            .ok()?,
    );
    drop(
        coord
            .start_session(s2, wf.clone(), Context::try_new(vec!["s2".to_owned()]).ok()?, tag)
            .ok()?,
    );
    drop(coord.start_session(s3, wf, Context::try_new(vec!["s3".to_owned()]).ok()?, tag).ok()?);
    drop(coord.pause_session_admissions(s2).ok()?);
    drop(coord.inject_session_guidance(s2, g_s2.clone()).ok()?);
    for _ in 0..3 {
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
    }
    drop(coord.cancel_session(s3).ok()?);
    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
    let j1 = JobId::const_new::<1>();
    coord
        .worker_mut()
        .enqueue_sequenced_report(SequencedWorkerReport {
            seq: symbiote_runtime::JobReportSeq::const_new::<1>(),
            report: WorkerReport::Started { job: j1 },
        })
        .ok()?;
    coord
        .worker_mut()
        .enqueue_sequenced_report(SequencedWorkerReport {
            seq: symbiote_runtime::JobReportSeq::const_new::<2>(),
            report: WorkerReport::Succeeded {
                job: j1,
                outcome: tag,
                context_delta: vec!["s1-step".to_owned()],
                expansion: None,
            },
        })
        .ok()?;
    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
    drop(coord.complete_session(s1).ok()?);
    Some(())
}

// @RT-38
#[test]
fn rt_38_multi_session_coordinator_recovers_and_isolates_pause_guidance_and_cancellation() {
    use symbiote_runtime::{
        CoordinatorSteeringState, FileContextLog, FileEventLogStore, OrderedWorkerPort,
        SequencedWorkerReport, SteeringGuidance,
    };

    let checked = (|| -> Option<()> {
        let dir = std::env::temp_dir()
            .join(format!("symbiote-rt-38-multi-session-{}", std::process::id()));
        drop(std::fs::remove_dir_all(&dir));
        let tag = GuardTag::const_new::<1>();
        let s1 = SessionId::const_new::<1>();
        let s2 = SessionId::const_new::<2>();
        let s3 = SessionId::const_new::<3>();
        let g_s2 = SteeringGuidance::try_new("session-2-only".to_owned()).ok()?;

        run_rt_38_phase1_seed_three_sessions_and_crash(&dir, tag, &g_s2)?;

        let store = FileEventLogStore::open(&dir).ok()?;
        let (ctx_log, ctxs) = FileContextLog::<String>::open(&dir).ok()?;
        let mut recovered = Coordinator::recover_with_context_sink(
            store,
            InMemoryPatternCatalog::new(),
            OrderedWorkerPort::new(Rt36SteeringCaptureWorker::default()),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
            ctxs,
            ctx_log,
        )
        .ok()?;
        assert_eq!(
            recovered.view().session(s1).map(|r| r.status),
            Some(symbiote_kernel::SessionStatus::Completed)
        );
        assert_eq!(recovered.session_steering_state(s2), Some(CoordinatorSteeringState::Paused));
        assert_eq!(recovered.session_pending_guidance(s2), std::slice::from_ref(&g_s2));
        assert_eq!(
            recovered.view().session(s3).map(|r| r.status),
            Some(symbiote_kernel::SessionStatus::Cancelled)
        );

        drop(recovered.resume_session_admissions(s2).ok()?);
        assert_eq!(recovered.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        let j2 = JobId::const_new::<2>();
        assert_eq!(recovered.worker().inner().delivered, vec![(j2, vec![g_s2.clone()])]);
        assert_eq!(recovered.view().job_consumed_guidance(j2), &[g_s2]);
        recovered
            .worker_mut()
            .enqueue_sequenced_report(SequencedWorkerReport {
                seq: symbiote_runtime::JobReportSeq::const_new::<1>(),
                report: WorkerReport::Started { job: j2 },
            })
            .ok()?;
        recovered
            .worker_mut()
            .enqueue_sequenced_report(SequencedWorkerReport {
                seq: symbiote_runtime::JobReportSeq::const_new::<2>(),
                report: WorkerReport::Succeeded {
                    job: j2,
                    outcome: tag,
                    context_delta: vec!["s2-step".to_owned()],
                    expansion: None,
                },
            })
            .ok()?;
        assert_eq!(recovered.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(recovered.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        drop(recovered.complete_session(s2).ok()?);
        assert_eq!(
            recovered.view().session(s2).map(|r| r.status),
            Some(symbiote_kernel::SessionStatus::Completed)
        );

        drop(std::fs::remove_dir_all(&dir));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[cfg(feature = "serde")]
#[test]
fn reopens_file_event_log_store_ignoring_torn_trailing_line() {
    use std::fs;

    use symbiote_runtime::{EVENT_LOG_FILE_NAME, EventLogStore as _, FileEventLogStore};

    let checked = (|| -> Option<()> {
        let dir = std::env::temp_dir()
            .join(format!("symbiote-runtime-torn-tail-scenario-{}", std::process::id()));
        drop(fs::remove_dir_all(&dir));
        fs::create_dir_all(&dir).ok()?;

        let mut store = FileEventLogStore::open(&dir).ok()?;
        let rej_id = EventId::try_new(2, 1).ok()?;
        store.persist_rejected(rej_id, "complete-record").ok()?;
        drop(store);

        let log_path = dir.join(EVENT_LOG_FILE_NAME);
        let mut bytes = fs::read(&log_path).ok()?;
        bytes.extend_from_slice(br#"{"kind":"rejected","partial"#);
        fs::write(&log_path, bytes).ok()?;

        let (ro_snap, health) = FileEventLogStore::load_snapshot_readonly_with_health(&dir).ok()?;
        assert!(health.is_torn());
        assert_eq!(ro_snap.rejected, [rej_id]);

        let reopened = FileEventLogStore::open(&dir).ok()?;
        assert_eq!(reopened.load_snapshot().ok()?.rejected, [rej_id]);
        drop(reopened);
        drop(fs::remove_dir_all(&dir));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

/// Bound to `spec/features/babl.feature` (`@BABL-09`).
#[test]
fn babl_09_event_log_soft_limit_observer_persists_subgraph_bound_observed_signals() {
    let checked = (|| -> Option<()> {
        let oid =
            symbiote_runtime::resolve_commit_oid(Some("0123456789abcdef0123456789abcdef01234567"))?;
        let c1 = symbiote_runtime::SoftLimitCrossing::check(
            symbiote_runtime::BoundedResourceKind::AcceptedEvents,
            32_769,
        )?;
        let c2 = symbiote_runtime::SoftLimitCrossing::check(
            symbiote_runtime::BoundedResourceKind::TransitionOutputs,
            33,
        )?;

        let mut mem_obs = symbiote_runtime::EventLogSoftLimitObserver::in_memory(oid.clone());
        symbiote_runtime::SoftLimitObserver::observe_soft_limit(&mut mem_obs, c1);
        symbiote_runtime::SoftLimitObserver::observe_soft_limit(&mut mem_obs, c2);
        assert_eq!(mem_obs.signal_log().len(), 2);

        #[cfg(feature = "serde")]
        {
            let dir =
                std::env::temp_dir().join(format!("symbiote-rt-babl-09-{}", std::process::id()));
            drop(std::fs::remove_dir_all(&dir));
            let path = dir.join(symbiote_runtime::BABL_SIGNAL_LOG_FILE_NAME);
            let store = symbiote_runtime::FileSignalLogStore::open(&path).ok()?;
            let mut obs = symbiote_runtime::EventLogSoftLimitObserver::from_store(
                Box::new(store),
                oid.clone(),
            );
            symbiote_runtime::SoftLimitObserver::observe_soft_limit(&mut obs, c1);
            symbiote_runtime::SoftLimitObserver::observe_soft_limit(&mut obs, c2);
            assert_eq!(obs.last_persist_error(), None);
            assert_eq!(obs.signal_log().len(), 2);
            drop(obs);

            let replayed = symbiote_runtime::FileSignalLogStore::load_readonly(&path).ok()?;
            assert_eq!(replayed.len(), 2);
            assert_eq!(replayed.accepted()[0].depth().as_u16(), 0);
            assert_eq!(replayed.accepted()[1].depth().as_u16(), 1);
            for acc in replayed.accepted() {
                assert_eq!(acc.payload().format_version(), symbiote_babl::FormatVersion::V1);
                assert_eq!(acc.payload().source(), symbiote_babl::SignalSource::SoftLimit);
                assert_eq!(acc.payload().status(), symbiote_babl::ClaimStatus::Observed);
                assert!(!acc.payload().affected_crates().is_empty());
                assert!(!acc.payload().linked_tags().is_empty());
            }

            let store2 = symbiote_runtime::FileSignalLogStore::open(&path).ok()?;
            let mut obs2 =
                symbiote_runtime::EventLogSoftLimitObserver::from_store(Box::new(store2), oid);
            let c3 = symbiote_runtime::SoftLimitCrossing::check(
                symbiote_runtime::BoundedResourceKind::StoredRefusalsOfJob,
                17,
            )?;
            symbiote_runtime::SoftLimitObserver::observe_soft_limit(&mut obs2, c3);
            assert_eq!(obs2.signal_log().len(), 3);
            assert_eq!(obs2.signal_log().accepted()[2].depth().as_u16(), 2);
            drop(obs2);
            drop(std::fs::remove_dir_all(&dir));
        }
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

/// Bound to `spec/features/babl.feature` (`@BABL-11`).
#[test]
fn babl_11_golden_v1_jsonl_fixtures_replay_cleanly_and_tampered_lines_fail_closed() {
    #[cfg(feature = "serde")]
    {
        let v1 = include_str!("../fixtures/babl_signal_log_v1.jsonl");
        let v2 = include_str!("../fixtures/babl_signal_log_v2_unsupported.jsonl");

        let decoded = symbiote_runtime::decode_babl_signal_log(v1);
        assert!(decoded.is_ok());
        if let Ok(log) = decoded {
            assert_eq!(log.len(), 5);
            for accepted in log.accepted() {
                assert_eq!(accepted.payload().format_version(), symbiote_babl::FormatVersion::V1);
                let line = symbiote_runtime::encode_babl_signal_record(accepted);
                let reparsed = symbiote_runtime::decode_babl_signal_record(&line, 1);
                assert!(reparsed.is_ok());
                if let Ok(rec) = reparsed {
                    assert_eq!(rec.format_version(), symbiote_babl::FormatVersion::V1);
                    assert_eq!(rec.event(), accepted.payload());
                    assert_eq!(rec.depth(), accepted.depth());
                }
            }
        }

        assert!(symbiote_runtime::decode_babl_signal_log(v2).is_err());
        let bad_depth = v1.replacen("\"depth\":0", "\"depth\":4", 1);
        assert!(symbiote_runtime::decode_babl_signal_log(&bad_depth).is_err());
        let extra_field =
            v1.replacen("\"format_version\":1,", "\"format_version\":1,\"unknown_extra\":true,", 1);
        assert!(symbiote_runtime::decode_babl_signal_log(&extra_field).is_err());
        let first_line = v1.lines().next().unwrap_or_default();
        assert!(
            symbiote_runtime::decode_babl_signal_log(&format!("{first_line}\n{first_line}\n"))
                .is_err()
        );
        assert!(
            symbiote_runtime::decode_babl_signal_log_with_limits(
                v1,
                32,
                symbiote_event_log::EventCapacity::MAX,
                symbiote_event_log::EventCapacity::MAX,
            )
            .is_err()
        );
    }
}

mod report_protocol_and_cancel_regressions {
    use std::collections::{BTreeSet, VecDeque};

    use symbiote_atlas::{InMemoryPatternCatalog, sequence};
    use symbiote_context::{Context, ContextStore};
    use symbiote_kernel::{CapabilityId, EpochMillis, JobId, JobPhase, JobRecord, SessionId};
    use symbiote_petri::GuardTag;
    use symbiote_runtime::{
        CancelSignal, Coordinator, DeterministicEnv, DispatchedJob, InMemoryEventLogStore,
        JobDeadlineTarget, JobReportCursor, JobReportSeq, MAX_CANCEL_TERMINAL_WAIT_MILLIS,
        OrderedWorkerPort, ProducerProvenance, RuntimeError, SequencedWorkerReport, SessionBinding,
        SteeringGuidance, TickKind, WorkerError, WorkerJobOwnership, WorkerPort, WorkerReport,
        WorkerRetentionState, WorkerSessionError, verify_worker_session_binding,
        verify_worker_session_context_match,
    };
    use symbiote_scheduler::{Capacity, CausalFifoRanker, SchedulerPolicy};

    #[derive(Debug, Default)]
    struct BoundDurableWorker {
        now: Option<EpochMillis>,
        binding: Option<SessionBinding>,
        initial_context: Option<Context<String>>,
        in_flight: BTreeSet<JobId>,
        reports: VecDeque<WorkerReport<String>>,
        unacked: Option<WorkerReport<String>>,
    }

    impl WorkerPort<String> for BoundDurableWorker {
        fn dispatch(&mut self, job: DispatchedJob<String>) -> Result<(), WorkerError> {
            let _ = self.in_flight.insert(job.job_id);
            Ok(())
        }

        fn send_cancel(&mut self, _job: JobId, _signal: CancelSignal) {}

        fn producer_provenance(&self, _job: &DispatchedJob<String>) -> ProducerProvenance {
            ProducerProvenance::Synthetic
        }

        fn poll_report(&mut self) -> Option<WorkerReport<String>> {
            self.reports.pop_front()
        }

        fn poll_durable_report(&mut self) -> Option<WorkerReport<String>> {
            if let Some(report) = &self.unacked {
                return Some(report.clone());
            }
            let report = self.reports.pop_front()?;
            self.unacked = Some(report.clone());
            Some(report)
        }

        fn poll_sequenced_report(&mut self) -> Option<SequencedWorkerReport<String>> {
            None
        }

        fn acknowledge_report(&mut self, job: JobId) {
            if self.unacked.as_ref().is_some_and(|r| r.job_id() == job) {
                self.unacked = None;
            }
        }

        fn unacknowledged_report(&self) -> Option<WorkerReport<String>> {
            self.unacked.clone()
        }

        fn unacknowledged_report_seq(&self) -> Option<JobReportSeq> {
            None
        }

        fn job_ownership(&self, job: JobId) -> WorkerJobOwnership {
            if self.in_flight.contains(&job) {
                WorkerJobOwnership::Owned
            } else {
                WorkerJobOwnership::Unknown
            }
        }

        fn next_job_deadline(&self, _target: JobDeadlineTarget) -> Option<EpochMillis> {
            None
        }

        fn current_epoch_millis(&self) -> Option<EpochMillis> {
            self.now
        }

        fn session_binding(&self) -> Option<SessionBinding> {
            self.binding
        }

        fn retention_state(&self) -> WorkerRetentionState {
            if self.in_flight.is_empty() && self.reports.is_empty() && self.unacked.is_none() {
                WorkerRetentionState::Clean
            } else {
                WorkerRetentionState::RetainingWork
            }
        }

        fn verify_session_binding(
            &self,
            expected: SessionBinding,
        ) -> Result<(), WorkerSessionError> {
            verify_worker_session_binding(self.session_binding(), self.retention_state(), expected)
        }

        fn bind_session(&mut self, binding: SessionBinding) -> Result<(), WorkerSessionError> {
            self.verify_session_binding(binding)?;
            self.binding = Some(binding);
            Ok(())
        }

        fn session_initial_context(&self) -> Option<&Context<String>> {
            self.initial_context.as_ref()
        }

        fn verify_session_binding_with_context(
            &self,
            expected: SessionBinding,
            initial_context: &Context<String>,
        ) -> Result<(), WorkerSessionError> {
            verify_worker_session_context_match(
                self.verify_session_binding(expected),
                self.session_binding(),
                self.session_initial_context().is_none_or(|ctx| ctx == initial_context),
                expected,
            )
        }

        fn bind_session_with_context(
            &mut self,
            binding: SessionBinding,
            initial_context: &Context<String>,
        ) -> Result<(), WorkerSessionError> {
            self.verify_session_binding_with_context(binding, initial_context)?;
            self.binding = Some(binding);
            self.initial_context = Some(initial_context.clone());
            Ok(())
        }

        fn restore_job_report_cursor(&mut self, _job: JobId, _cursor: JobReportCursor) {}

        fn deliver_steering_guidance(&mut self, _job: JobId, _guidance: &[SteeringGuidance]) {}
    }

    #[test]
    fn clockless_worker_stays_blocked_in_cancel_observed_without_recording_cancelled() {
        let checked = (|| -> Option<()> {
            let j1 = JobId::const_new::<1>();
            let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
            let tag = GuardTag::const_new::<1>();
            let mut coord = Coordinator::new(
                InMemoryEventLogStore::new(),
                InMemoryPatternCatalog::new(),
                BoundDurableWorker { now: None, ..BoundDurableWorker::default() },
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                ContextStore::new(),
            );
            drop(
                coord
                    .start_session(SessionId::const_new::<516>(), wf, Context::empty(), tag)
                    .ok()?,
            );
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            let cancel_ev = coord.request_cancel(j1).ok()?.id();
            coord
                .worker_mut()
                .reports
                .push_back(WorkerReport::CancelAcknowledged { job: j1, cancel_event: cancel_ev });
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            assert_eq!(coord.view().job(j1).map(JobRecord::phase), Some(JobPhase::CancelObserved));
            let events_before = coord.view().event_log().accepted().len();

            for _ in 0..3 {
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Blocked));
                assert_eq!(coord.tick_drain_only().map(|o| o.kind()), Ok(TickKind::Blocked));
            }
            assert_eq!(coord.view().job(j1).map(JobRecord::phase), Some(JobPhase::CancelObserved));
            assert_eq!(coord.view().event_log().accepted().len(), events_before);
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn dropped_sequenced_report_does_not_hide_overdue_cancel() {
        let checked = (|| -> Option<()> {
            let j1 = JobId::const_new::<1>();
            let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
            let tag = GuardTag::const_new::<1>();
            let s1 = JobReportSeq::INITIAL;
            let s2 = JobReportSeq::const_new::<2>();
            let inner = BoundDurableWorker {
                now: Some(EpochMillis::from_millis(1_000)),
                ..BoundDurableWorker::default()
            };
            let mut coord = Coordinator::new(
                InMemoryEventLogStore::new(),
                InMemoryPatternCatalog::new(),
                OrderedWorkerPort::new(inner),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                ContextStore::new(),
            );
            drop(
                coord
                    .start_session(SessionId::const_new::<517>(), wf, Context::empty(), tag)
                    .ok()?,
            );
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            assert_eq!(
                coord.worker_mut().enqueue_sequenced_report(SequencedWorkerReport {
                    seq: s1,
                    report: WorkerReport::Started { job: j1 },
                }),
                Ok(())
            );
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            let cancel_ev = coord.request_cancel(j1).ok()?.id();
            assert_eq!(
                coord.worker_mut().enqueue_sequenced_report(SequencedWorkerReport {
                    seq: s2,
                    report: WorkerReport::CancelAcknowledged { job: j1, cancel_event: cancel_ev },
                }),
                Ok(())
            );
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            assert_eq!(coord.view().job(j1).map(JobRecord::phase), Some(JobPhase::CancelObserved));

            // Swap in a clocked worker past the cancel terminal wait holding a conflicting seq 1.
            let binding = coord.session_binding()?;
            let swapped_inner = BoundDurableWorker {
                now: Some(EpochMillis::from_millis(1_000 + MAX_CANCEL_TERMINAL_WAIT_MILLIS)),
                ..BoundDurableWorker::default()
            };
            let mut swapped = OrderedWorkerPort::new(swapped_inner);
            assert!(swapped.bind_session_with_context(binding, &Context::empty()).is_ok());
            let _ = swapped.inner_mut().in_flight.insert(j1);
            swapped.restore_job_seq(j1, s1);
            assert_eq!(
                swapped.enqueue_sequenced_report(SequencedWorkerReport {
                    seq: s1,
                    report: WorkerReport::InDoubt { job: j1 },
                }),
                Ok(())
            );
            assert_eq!(swapped.poll_durable_report(), Some(WorkerReport::InDoubt { job: j1 }));
            *coord.worker_mut() = swapped;

            // Dropping the conflicting reused-sequence report must not mask CancelTerminalOverdue.
            assert_eq!(coord.tick(), Err(RuntimeError::CancelTerminalOverdue(j1)));
            assert_eq!(coord.view().job(j1).map(JobRecord::phase), Some(JobPhase::CancelObserved));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[cfg(feature = "serde")]
    mod file_store {
        use std::fs;
        use std::path::PathBuf;
        use std::sync::atomic::{AtomicU64, Ordering};

        use symbiote_kernel::{RetrySafetyEvidence, RetryWitnessId};
        use symbiote_runtime::{
            EVENT_LOG_FILE_NAME, EventLogStore as _, FileEventLogStore,
            MAX_STORED_REFUSALS_PER_JOB, RefusalLimit, ReportDropCause, TickOutcome,
        };

        use super::*;

        static DIR_SEQ: AtomicU64 = AtomicU64::new(0);

        struct ScopedDir(PathBuf);

        impl ScopedDir {
            fn new(label: &str) -> Option<Self> {
                let id = DIR_SEQ.fetch_add(1, Ordering::Relaxed);
                let path = std::env::temp_dir()
                    .join(format!("symbiote-int-file-proto-{label}-{}-{id}", std::process::id()));
                drop(fs::remove_dir_all(&path));
                fs::create_dir_all(&path).ok()?;
                Some(Self(path))
            }
        }

        impl Drop for ScopedDir {
            fn drop(&mut self) {
                drop(fs::remove_dir_all(&self.0));
            }
        }

        type FileCoord<W> = Coordinator<
            String,
            FileEventLogStore,
            InMemoryPatternCatalog<CapabilityId, GuardTag>,
            W,
            DeterministicEnv,
            CausalFifoRanker,
        >;

        fn recover_file_coord<W: WorkerPort<String>>(
            dir: &std::path::Path,
            worker: W,
            contexts: ContextStore<String>,
        ) -> Option<FileCoord<W>> {
            Coordinator::recover(
                FileEventLogStore::open(dir).ok()?,
                InMemoryPatternCatalog::new(),
                worker,
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                contexts,
            )
            .ok()
        }

        #[test]
        fn file_store_numbered_takeover_and_live_swap_preserve_sequence_cursors() {
            let checked = (|| -> Option<()> {
                let dir = ScopedDir::new("numbered-takeover")?;
                let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                let tag = GuardTag::const_new::<1>();
                let j1 = JobId::const_new::<1>();
                let (s1, s2, s3) = (
                    JobReportSeq::INITIAL,
                    JobReportSeq::const_new::<2>(),
                    JobReportSeq::const_new::<3>(),
                );

                let mut coord = Coordinator::new(
                    FileEventLogStore::open(&dir.0).ok()?,
                    InMemoryPatternCatalog::new(),
                    BoundDurableWorker::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    ContextStore::<String>::new(),
                );
                drop(
                    coord
                        .start_session(SessionId::const_new::<580>(), wf, Context::empty(), tag)
                        .ok()?,
                );
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

                // Three unnumbered reports must not advance the numbered sequence cursor.
                for report in [
                    WorkerReport::Started { job: j1 },
                    WorkerReport::InDoubt { job: j1 },
                    WorkerReport::Reconciled { job: j1 },
                ] {
                    coord.worker_mut().reports.push_back(report);
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                }
                let binding = coord.session_binding()?;
                let contexts = coord.contexts().clone();
                drop(coord);

                // Reopen with a numbered worker: seq 1 must be preserved, not skipped.
                let mut numbered = OrderedWorkerPort::new(BoundDurableWorker::default());
                assert!(numbered.bind_session_with_context(binding, &Context::empty()).is_ok());
                let mut rec = recover_file_coord(&dir.0, numbered, contexts.clone())?;
                assert_eq!(rec.store().job_report_cursor(j1), None);
                assert_eq!(
                    rec.worker_mut().enqueue_sequenced_report(SequencedWorkerReport {
                        seq: s1,
                        report: WorkerReport::InDoubt { job: j1 },
                    }),
                    Ok(())
                );
                assert_eq!(rec.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(rec.store().job_report_cursor(j1), Some(JobReportCursor::Next(s2)));
                drop(rec);

                // Reopen with an unnumbered worker: unnumbered reports keep cursor Next(2).
                let mut unnumbered = BoundDurableWorker::default();
                assert!(unnumbered.bind_session_with_context(binding, &Context::empty()).is_ok());
                let mut rec_un = recover_file_coord(&dir.0, unnumbered, contexts.clone())?;
                rec_un.worker_mut().reports.push_back(WorkerReport::Reconciled { job: j1 });
                assert_eq!(rec_un.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(rec_un.store().job_report_cursor(j1), Some(JobReportCursor::Next(s2)));
                drop(rec_un);

                // Live-swap a fresh numbered worker via worker_mut(): cursor Next(2) is restored.
                let mut live_a = OrderedWorkerPort::new(BoundDurableWorker::default());
                assert!(live_a.bind_session_with_context(binding, &Context::empty()).is_ok());
                let mut rec_live = recover_file_coord(&dir.0, live_a, contexts)?;
                let mut live_b = OrderedWorkerPort::new(BoundDurableWorker::default());
                assert!(live_b.bind_session_with_context(binding, &Context::empty()).is_ok());
                let _ = live_b.inner_mut().in_flight.insert(j1);
                *rec_live.worker_mut() = live_b;
                assert_eq!(rec_live.tick().map(|o| o.kind()), Ok(TickKind::Blocked));
                assert_eq!(
                    rec_live.worker_mut().enqueue_sequenced_report(SequencedWorkerReport {
                        seq: s2,
                        report: WorkerReport::Succeeded {
                            job: j1,
                            outcome: tag,
                            context_delta: Vec::new(),
                            expansion: None,
                        },
                    }),
                    Ok(())
                );
                assert_eq!(rec_live.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(rec_live.store().job_report_cursor(j1), Some(JobReportCursor::Next(s3)));
                assert_eq!(rec_live.tick().map(|o| o.kind()), Ok(TickKind::Completed));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn file_store_repeated_unsequenced_worker_in_doubt_is_acknowledged_across_reopen_and_live_swap()
         {
            let checked = (|| -> Option<()> {
                let dir = ScopedDir::new("repeat-doubt")?;
                let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                let tag = GuardTag::const_new::<1>();
                let j1 = JobId::const_new::<1>();
                let ev_evidence =
                    RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<1>());

                let mut coord = Coordinator::new(
                    FileEventLogStore::open(&dir.0).ok()?,
                    InMemoryPatternCatalog::new(),
                    BoundDurableWorker::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    ContextStore::<String>::new(),
                );
                drop(
                    coord
                        .start_session(SessionId::const_new::<600>(), wf, Context::empty(), tag)
                        .ok()?,
                );
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                coord.worker_mut().reports.push_back(WorkerReport::InDoubt { job: j1 });
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                let _ = coord.worker_mut().in_flight.remove(&j1);
                drop(coord.record_retry_evidence(j1, ev_evidence).ok()?);

                let binding = coord.session_binding()?;
                let contexts = coord.contexts().clone();
                let accepted_before = coord.view().event_log().accepted().len();
                let rejected_before = coord.store().load_snapshot().ok()?.rejected.len();

                // Live swap holding repeated worker InDoubt acknowledges with zero new events.
                let mut live_worker = BoundDurableWorker::default();
                assert!(live_worker.bind_session_with_context(binding, &Context::empty()).is_ok());
                live_worker.reports.push_back(WorkerReport::InDoubt { job: j1 });
                assert_eq!(
                    live_worker.poll_durable_report(),
                    Some(WorkerReport::InDoubt { job: j1 })
                );
                *coord.worker_mut() = live_worker;
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Blocked));
                assert_eq!(coord.worker().unacknowledged_report(), None);
                assert_eq!(coord.view().event_log().accepted().len(), accepted_before);
                assert_eq!(coord.store().load_snapshot().ok()?.rejected.len(), rejected_before);
                drop(coord);

                // Crash reopen with FileEventLogStore acknowledges repeated worker InDoubt cleanly.
                let mut reopened_worker = BoundDurableWorker::default();
                assert!(
                    reopened_worker.bind_session_with_context(binding, &Context::empty()).is_ok()
                );
                reopened_worker.reports.push_back(WorkerReport::InDoubt { job: j1 });
                assert_eq!(
                    reopened_worker.poll_durable_report(),
                    Some(WorkerReport::InDoubt { job: j1 })
                );
                let rec = Coordinator::recover(
                    FileEventLogStore::open(&dir.0).ok()?,
                    InMemoryPatternCatalog::new(),
                    reopened_worker,
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    contexts,
                )
                .ok()?;
                assert_eq!(rec.worker().unacknowledged_report(), None);
                assert_eq!(rec.view().event_log().accepted().len(), accepted_before);
                assert_eq!(rec.store().load_snapshot().ok()?.rejected.len(), rejected_before);
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn file_store_duplicate_sequenced_report_across_worker_swap_is_dropped_on_reopen() {
            let checked = (|| -> Option<()> {
                let dir = ScopedDir::new("dup-seq")?;
                let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                let tag = GuardTag::const_new::<1>();
                let j1 = JobId::const_new::<1>();
                let s1 = JobReportSeq::INITIAL;

                let mut coord = Coordinator::new(
                    FileEventLogStore::open(&dir.0).ok()?,
                    InMemoryPatternCatalog::new(),
                    OrderedWorkerPort::new(BoundDurableWorker::default()),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    ContextStore::<String>::new(),
                );
                drop(
                    coord
                        .start_session(SessionId::const_new::<660>(), wf, Context::empty(), tag)
                        .ok()?,
                );
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(
                    coord.worker_mut().enqueue_sequenced_report(SequencedWorkerReport {
                        seq: s1,
                        report: WorkerReport::Started { job: j1 },
                    }),
                    Ok(())
                );
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                let binding = coord.session_binding()?;
                let contexts = coord.contexts().clone();
                drop(coord);

                // Reopen with a swapped worker holding a different report under reused seq 1.
                let mut swapped = OrderedWorkerPort::new(BoundDurableWorker::default());
                assert!(swapped.bind_session_with_context(binding, &Context::empty()).is_ok());
                swapped.restore_job_seq(j1, s1);
                assert_eq!(
                    swapped.enqueue_sequenced_report(SequencedWorkerReport {
                        seq: s1,
                        report: WorkerReport::InDoubt { job: j1 },
                    }),
                    Ok(())
                );
                assert_eq!(swapped.poll_durable_report(), Some(WorkerReport::InDoubt { job: j1 }));

                let mut rec = Coordinator::recover(
                    FileEventLogStore::open(&dir.0).ok()?,
                    InMemoryPatternCatalog::new(),
                    swapped,
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    contexts,
                )
                .ok()?;
                assert_eq!(
                    rec.tick().ok()?,
                    TickOutcome::ReportDropped {
                        job: j1,
                        cause: ReportDropCause::NumberUsed { seq: s1, other_recorded: true },
                    }
                );
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn file_store_per_job_refusal_cap_notes_truncation_and_records_valid_report_across_reopen()
        {
            let checked = (|| -> Option<()> {
                let dir = ScopedDir::new("refusal-cap")?;
                let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                let tag = GuardTag::const_new::<1>();
                let j1 = JobId::const_new::<1>();

                let mut coord = Coordinator::new(
                    FileEventLogStore::open(&dir.0).ok()?,
                    InMemoryPatternCatalog::new(),
                    OrderedWorkerPort::new(BoundDurableWorker::default()),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    ContextStore::<String>::new(),
                );
                drop(
                    coord
                        .start_session(SessionId::const_new::<670>(), wf, Context::empty(), tag)
                        .ok()?,
                );
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

                let mut seq = 1u64;
                for _ in 0..MAX_STORED_REFUSALS_PER_JOB {
                    let s = JobReportSeq::try_from_u64(seq)?;
                    seq += 1;
                    assert_eq!(
                        coord.worker_mut().enqueue_sequenced_report(SequencedWorkerReport {
                            seq: s,
                            report: WorkerReport::Reconciled { job: j1 },
                        }),
                        Ok(())
                    );
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));
                }

                // The 32nd stored refusal on disk must record the truncation notice.
                let raw_log = fs::read_to_string(dir.0.join(EVENT_LOG_FILE_NAME)).ok()?;
                assert!(raw_log.contains("later ones are not stored"));

                // The 33rd refused report is dropped with RefusalLimit::Job and persists cursor.
                let s33 = JobReportSeq::try_from_u64(seq)?;
                seq += 1;
                assert_eq!(
                    coord.worker_mut().enqueue_sequenced_report(SequencedWorkerReport {
                        seq: s33,
                        report: WorkerReport::Reconciled { job: j1 },
                    }),
                    Ok(())
                );
                assert!(matches!(
                    coord.tick().ok()?,
                    TickOutcome::ReportDropped {
                        job,
                        cause: ReportDropCause::RefusalNotStored { limit: RefusalLimit::Job, .. },
                    } if job == j1
                ));

                let binding = coord.session_binding()?;
                let contexts = coord.contexts().clone();
                drop(coord);

                // Reopen FileEventLogStore and deliver Started + Succeeded behind capped refusals.
                let mut resumed_worker = OrderedWorkerPort::new(BoundDurableWorker::default());
                assert!(
                    resumed_worker.bind_session_with_context(binding, &Context::empty()).is_ok()
                );
                let mut rec = Coordinator::recover(
                    FileEventLogStore::open(&dir.0).ok()?,
                    InMemoryPatternCatalog::new(),
                    resumed_worker,
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    contexts,
                )
                .ok()?;
                let s34 = JobReportSeq::try_from_u64(seq)?;
                let s35 = JobReportSeq::try_from_u64(seq + 1)?;
                assert_eq!(
                    rec.worker_mut().enqueue_sequenced_report(SequencedWorkerReport {
                        seq: s34,
                        report: WorkerReport::Started { job: j1 },
                    }),
                    Ok(())
                );
                assert_eq!(rec.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(
                    rec.worker_mut().enqueue_sequenced_report(SequencedWorkerReport {
                        seq: s35,
                        report: WorkerReport::Succeeded {
                            job: j1,
                            outcome: tag,
                            context_delta: Vec::new(),
                            expansion: None,
                        },
                    }),
                    Ok(())
                );
                assert_eq!(rec.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(rec.tick().map(|o| o.kind()), Ok(TickKind::Completed));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[cfg(all(unix, feature = "sync-probe"))]
        #[test]
        fn file_context_log_open_syncs_descriptor_before_reading() {
            use std::cell::RefCell;
            use std::io::{self, Seek as _};
            use std::os::unix::fs::MetadataExt as _;
            use std::rc::Rc;

            use symbiote_context::ContextId;
            use symbiote_runtime::sync_probe::{SyncFn, with_sync};
            use symbiote_runtime::{
                CONTEXT_LOG_FILE_NAME, ContextStoreSink as _, FileContextLog, SessionPersistence,
            };

            let checked = (|| -> Option<()> {
                let dir = ScopedDir::new("ctx-sync-order")?;
                let persistence = SessionPersistence::open(&dir.0).ok()?;
                let (ev_log, mut ctx_log, _contexts) =
                    persistence.open_session_logs::<String>().ok()?;
                let ctx_id = ContextId::const_new::<1>();
                let ctx = Context::try_new(vec!["goal".to_owned()]).ok()?;
                ctx_log.persist_context(ctx_id, &ctx).ok()?;
                drop((ev_log, ctx_log));

                let ctx_ino = fs::metadata(dir.0.join(CONTEXT_LOG_FILE_NAME)).ok()?.ino();
                let synced_inos = Rc::new(RefCell::new(Vec::new()));
                let seen = Rc::clone(&synced_inos);
                let seek_ctx_on_sync: SyncFn = Rc::new(move |mut file: &fs::File| {
                    let ino = file.metadata()?.ino();
                    seen.borrow_mut().push(ino);
                    if ino == ctx_ino {
                        let _ = file.seek(io::SeekFrom::End(0))?;
                    }
                    Ok(())
                });
                let reopened =
                    with_sync(seek_ctx_on_sync, || FileContextLog::<String>::open(&dir.0)).ok()?;
                assert!(synced_inos.borrow().contains(&ctx_ino));
                assert_eq!(reopened.1.get(ctx_id), None);
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }
    }
}

#[cfg(feature = "serde")]
mod proptests {
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    use proptest::prelude::*;
    use symbiote_event_log::EventId;
    use symbiote_runtime::{EVENT_LOG_FILE_NAME, EventLogStore as _, FileEventLogStore};

    static TORN_PROP_COUNTER: AtomicU64 = AtomicU64::new(0);

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(8))]

        #[test]
        fn readonly_and_reopen_handle_any_torn_trailing_suffix(
            seq in 1u64..=64,
            suffix in "[a-z0-9{}\":,]{1,24}",
        ) {
            let id_num = TORN_PROP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "symbiote-int-torn-prop-{}-{id_num}",
                std::process::id()
            ));
            let res = (|| -> Option<()> {
                let mut store = FileEventLogStore::open(&dir).ok()?;
                let rej_id = EventId::try_new(2, seq).ok()?;
                store.persist_rejected(rej_id, "complete").ok()?;
                drop(store);

                let log_path = dir.join(EVENT_LOG_FILE_NAME);
                let mut bytes = fs::read(&log_path).ok()?;
                bytes.extend_from_slice(suffix.as_bytes());
                fs::write(&log_path, bytes).ok()?;

                let (ro_snap, health) =
                    FileEventLogStore::load_snapshot_readonly_with_health(&dir).ok()?;
                if !health.is_torn() || ro_snap.rejected != [rej_id] {
                    return None;
                }
                let reopened = FileEventLogStore::open(&dir).ok()?;
                if reopened.load_snapshot().ok()?.rejected != [rej_id] {
                    return None;
                }
                Some(())
            })();
            drop(fs::remove_dir_all(&dir));
            prop_assert_eq!(res, Some(()));
        }
    }
}
