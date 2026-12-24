use super::*;

#[test]
fn executes_atomic_sequence_and_exposes_accessors() {
    assert_eq!(COORDINATOR_PRODUCER.as_u16(), 1);
    assert_eq!(WORKER_PRODUCER.as_u16(), 2);

    let mut coord = make_coordinator(2);
    assert_ne!(format!("{coord:?}"), "");
    assert_eq!(coord.tick(), Ok(TickOutcome::Idle));
    assert_eq!(coord.policy().capacity(), Capacity::const_new::<2>());
    assert!(coord.store().is_empty());
    assert_eq!(coord.worker().dispatched.len(), 0);
    assert!(coord.contexts().is_empty());

    let checked = sequence(vec![CapabilityId::const_new::<1>(), CapabilityId::const_new::<2>()])
        .ok()
        .zip(Context::try_new(vec!["init".to_owned()]).ok())
        .map(|(wf, init_ctx)| {
            let tag = GuardTag::const_new::<1>();
            assert!(
                coord.start_session(SessionId::const_new::<1>(), wf.clone(), init_ctx, tag).is_ok()
            );
            // Duplicate start_session is refused and rejected ID is persisted.
            assert_eq!(
                coord
                    .start_session(SessionId::const_new::<1>(), wf, Context::empty(), tag,)
                    .err()
                    .map(|err| err.to_string().contains("session has already started")),
                Some(true)
            );
            assert_eq!(coord.store().rejected_reasons().len(), 1);

            // Tick 1: CreateJob(1), Tick 2: SubmitJob(1) + dispatch.
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            assert_eq!(coord.worker().dispatched.len(), 1);
            assert_eq!(
                coord.tick().ok(),
                BlockedCounts::try_new(
                    AdmissionCount::const_new::<1>(),
                    CreatedJobCount::const_new::<0>(),
                )
                .ok()
                .map(TickOutcome::Blocked)
            );

            // Worker finishes job 1 with context_delta.
            coord
                .worker_mut()
                .reports
                .push_back(WorkerReport::Started { job: JobId::const_new::<1>() });
            coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                job: JobId::const_new::<1>(),
                outcome: tag,
                context_delta: vec!["step1".to_owned()],
                expansion: None,
            });
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

            // Job 2 created and dispatched with accumulated context ["init", "step1"].
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            assert_eq!(
                coord.worker().dispatched[1].input.context().items(),
                &["init".to_owned(), "step1".to_owned()]
            );

            coord
                .worker_mut()
                .reports
                .push_back(WorkerReport::Started { job: JobId::const_new::<2>() });
            coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                job: JobId::const_new::<2>(),
                outcome: tag,
                context_delta: vec!["step2".to_owned()],
                expansion: None,
            });
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

            let done = coord.tick();
            assert_eq!(done.as_ref().map(TickOutcome::kind), Ok(TickKind::Completed));
            let final_ctx = coord
                .view()
                .root_exit_tokens()
                .first()
                .and_then(|t| coord.contexts().get(*t.data()));
            assert_eq!(
                final_ctx.map(Context::items),
                Some(&["init".to_owned(), "step1".to_owned(), "step2".to_owned()][..])
            );
        });
    assert_eq!(checked, Some(()));
}

#[test]
fn handles_composite_control_only_nested_and_post_splice_entries() {
    // Part A: control-only composite entry yields empty child context.
    let checked_ctrl = control_only_composite_workflow()
        .zip(Context::try_new(vec!["ignored".to_owned()]).ok())
        .map(|(wf, ctx)| {
            let mut coord = make_coordinator(2);
            let tag = GuardTag::const_new::<1>();
            assert!(coord.start_session(SessionId::const_new::<1>(), wf, ctx, tag).is_ok());
            // EnterComposite -> CreateJob -> SubmitJob.
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            assert!(coord.worker().dispatched[0].input.context().is_empty());
        });
    assert_eq!(checked_ctrl, Some(()));

    // Part B: splice introducing a nested composite transition, then enter & exit both scopes.
    let inner = sequence(vec![CapabilityId::const_new::<3>()]).ok();
    let comp = inner.and_then(|c| composite_step(c).ok());
    let outer_comp = comp.and_then(|c| composite_step(c).ok());
    let root = sequence(vec![CapabilityId::const_new::<1>()]).ok();

    let checked_nested = root.zip(outer_comp).map(|(root_wf, splice_wf)| {
        let mut coord = make_coordinator(2);
        let tag = GuardTag::const_new::<1>();
        assert!(
            coord
                .start_session(SessionId::const_new::<1>(), root_wf, Context::empty(), tag,)
                .is_ok()
        );
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        coord
            .worker_mut()
            .reports
            .push_back(WorkerReport::Started { job: JobId::const_new::<1>() });
        coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
            job: JobId::const_new::<1>(),
            outcome: tag,
            context_delta: vec!["spliced".to_owned()],
            expansion: Some(ExpansionProposal::Inline(splice_wf)),
        });
        // Started, Succeeded, AdmitSplice, EnterComposite(outer), EnterComposite(inner), CreateJob, SubmitJob.
        for _ in 0..7 {
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        }
        assert_eq!(coord.view().scope_rollup().len(), 3);
        coord
            .worker_mut()
            .reports
            .push_back(WorkerReport::Started { job: JobId::const_new::<2>() });
        coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
            job: JobId::const_new::<2>(),
            outcome: tag,
            context_delta: vec!["leaf".to_owned()],
            expansion: None,
        });
        // Started, Succeeded, ExitComposite(inner), ExitComposite(outer).
        for _ in 0..4 {
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        }
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Completed));
    });
    assert_eq!(checked_nested, Some(()));
}

#[test]
fn handles_missing_pattern_ref_context_overflow_unknown_job_and_dispatch_error() {
    let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok();
    let missing_id = PatternId::try_new("core/absent".to_owned()).ok();
    let checked = wf.zip(missing_id).map(|(wf, missing_id)| {
        let tag = GuardTag::const_new::<1>();

        // 1. Unknown job report is refused cleanly.
        let mut c1 = make_coordinator(2);
        assert!(
            c1.start_session(SessionId::const_new::<1>(), wf.clone(), Context::empty(), tag,)
                .is_ok()
        );
        c1.worker_mut().reports.push_back(WorkerReport::Succeeded {
            job: JobId::const_new::<99>(),
            outcome: tag,
            context_delta: Vec::new(),
            expansion: None,
        });
        assert_eq!(c1.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));

        // 2. Missing PatternRef fails job with ValidationRejected.
        assert_eq!(c1.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(c1.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        c1.worker_mut().reports.push_back(WorkerReport::Started { job: JobId::const_new::<1>() });
        c1.worker_mut().reports.push_back(WorkerReport::Succeeded {
            job: JobId::const_new::<1>(),
            outcome: tag,
            context_delta: Vec::new(),
            expansion: Some(ExpansionProposal::PatternRef { id: missing_id, version: None }),
        });
        assert_eq!(c1.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(c1.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(
            c1.view().job(JobId::const_new::<1>()).map(JobRecord::phase),
            Some(JobPhase::Failed)
        );
        assert_eq!(
            c1.view()
                .event_log()
                .accepted()
                .last()
                .map(|ev| { format!("{:?}", ev.payload()).contains("ValidationRejected") }),
            Some(true)
        );

        // 3. Context overflow on context_delta fails job with ValidationRejected.
        let mut c2 = make_coordinator(2);
        assert!(
            c2.start_session(SessionId::const_new::<2>(), wf.clone(), Context::empty(), tag,)
                .is_ok()
        );
        assert_eq!(c2.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(c2.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        c2.worker_mut().reports.push_back(WorkerReport::Started { job: JobId::const_new::<1>() });
        c2.worker_mut().reports.push_back(WorkerReport::Succeeded {
            job: JobId::const_new::<1>(),
            outcome: tag,
            context_delta: vec!["x".to_owned(); MAX_CONTEXT_ITEMS + 1],
            expansion: None,
        });
        assert_eq!(c2.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(c2.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(
            c2.view().job(JobId::const_new::<1>()).map(JobRecord::phase),
            Some(JobPhase::Failed)
        );

        // 4. Worker dispatch rejection propagates RuntimeError::Worker.
        let mut c3 = make_coordinator(2);
        c3.worker_mut().reject_dispatch = Some("offline".to_owned());
        assert!(c3.start_session(SessionId::const_new::<3>(), wf, Context::empty(), tag).is_ok());
        assert_eq!(c3.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(
            c3.tick(),
            Err(RuntimeError::Worker(WorkerError::DispatchRejected("offline".to_owned())))
        );
    });
    assert_eq!(checked, Some(()));
}

#[test]
fn handles_cancel_indoubt_retry_late_notification_and_stuck() {
    let p1 = PlaceId::const_new::<1>();
    let p2 = PlaceId::const_new::<2>();
    let stuck_wf = Transition::try_atomic(
        TransitionId::const_new::<1>(),
        vec![InputPort::dependency(p1, Some(GuardTag::const_new::<9>()))],
        vec![p2],
        CapabilityId::const_new::<1>(),
    )
    .ok()
    .and_then(|tr| PetriNet::try_new(vec![p1, p2], vec![tr]).ok())
    .and_then(|net| WorkflowNet::try_new(net, p1, p2, Vec::new()).ok());

    let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok();
    let checked = wf.zip(stuck_wf).map(|(wf, stuck_wf)| {
        let tag = GuardTag::const_new::<1>();

        // Stuck check.
        let mut stuck_coord = make_coordinator(2);
        assert!(
            stuck_coord
                .start_session(SessionId::const_new::<1>(), stuck_wf, Context::empty(), tag)
                .is_ok()
        );
        assert_eq!(stuck_coord.tick().map(|o| o.kind()), Ok(TickKind::Stuck));

        // Cancel race + InDoubt + Reconciled + Retry + LateNotification.
        let mut coord = make_coordinator(2);
        assert!(
            coord.start_session(SessionId::const_new::<2>(), wf, Context::empty(), tag).is_ok()
        );
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        let j1 = JobId::const_new::<1>();
        coord.worker_mut().reports.push_back(WorkerReport::InDoubt { job: j1 });
        coord.worker_mut().reports.push_back(WorkerReport::RetryEvidence {
            job: j1,
            evidence: RetrySafetyEvidence::explicit_policy(RetryWitnessId::const_new::<5>()),
        });
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        let ev_id =
            coord.view().event_log().accepted().last().map(symbiote_event_log::Accepted::id);
        assert_eq!(ev_id.map(|id| coord.retry_job(j1, id).is_ok()), Some(true));
        coord.worker_mut().reports.push_back(WorkerReport::LateNotification {
            job: j1,
            detail: "predecessor resurfaced".to_owned(),
        });
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.view().late_notifications(j1).len(), 1);

        // Replacement job 2 submits, goes InDoubt, reconciles, receives cancel, refuses success, cancels.
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        let j2 = JobId::const_new::<2>();
        coord.worker_mut().reports.push_back(WorkerReport::InDoubt { job: j2 });
        coord.worker_mut().reports.push_back(WorkerReport::Reconciled { job: j2 });
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        let cancel_ev = coord.request_cancel(j2).ok().map(|a| a.id());
        assert!(cancel_ev.is_some());
        // Prior worker_mut() syncs fenced superseded retried j1 before j2 cancellation.
        assert_eq!(coord.worker().cancelled, vec![j1, j1, j2]);
        if let Some(cancel_event) = cancel_ev {
            coord
                .worker_mut()
                .reports
                .push_back(WorkerReport::CancelAcknowledged { job: j2, cancel_event });
        }
        coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
            job: j2,
            outcome: tag,
            context_delta: Vec::new(),
            expansion: None,
        });
        coord
            .worker_mut()
            .reports
            .push_back(WorkerReport::Failed { job: j2, reason: FailureKind::Cancelled });
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.view().job(j2).map(JobRecord::phase), Some(JobPhase::Cancelled));
    });
    assert_eq!(checked, Some(()));
}

#[test]
fn recover_detects_snapshot_conflict_and_restores_rejected_ids() {
    struct ConflictStore {
        snapshot: EventLogSnapshot,
    }
    impl EventLogStore for ConflictStore {
        fn load_snapshot(&self) -> Result<EventLogSnapshot, StoreError> {
            Ok(self.snapshot.clone())
        }
        fn persist_accepted(
            &mut self,
            _event: &symbiote_event_log::Accepted<Fact>,
        ) -> Result<(), StoreError> {
            Ok(())
        }
        fn persist_rejected(&mut self, _id: EventId, _reason: &str) -> Result<(), StoreError> {
            Ok(())
        }
    }

    let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok();
    let checked = wf.map(|wf| {
        let mut coord = make_coordinator(2);
        let tag = GuardTag::const_new::<1>();
        let started = coord.start_session(SessionId::const_new::<1>(), wf, Context::empty(), tag);
        let checked_conflict = started.ok().map(|acc| {
            let mut conflict = ConflictStore {
                snapshot: EventLogSnapshot {
                    accepted: vec![acc.clone()],
                    rejected: vec![acc.id()],
                },
            };
            assert_eq!(conflict.persist_accepted(&acc), Ok(()));
            assert_eq!(conflict.persist_rejected(acc.id(), "noop"), Ok(()));
            let res = Coordinator::recover(
                conflict,
                InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                MockWorker::default(),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                ContextStore::<String>::new(),
            );
            assert_eq!(res.err(), Some(RuntimeError::SnapshotConflict(acc.id())));
        });
        assert_eq!(checked_conflict, Some(()));
    });
    assert_eq!(checked, Some(()));
}

#[test]
fn resolves_pattern_ref_expansion_and_recovers_mid_flight() {
    let mut catalog = InMemoryPatternCatalog::new();
    let pid = PatternId::try_new("core/follow_up".to_owned()).ok();
    let root_wf = sequence(vec![CapabilityId::const_new::<1>()]).ok();
    let pat_wf = sequence(vec![CapabilityId::const_new::<2>()]).ok();

    let checked = pid.zip(root_wf).zip(pat_wf).map(|((pid, root_wf), pat_wf)| {
        assert_eq!(
            catalog.register(Pattern::new(pid.clone(), PatternVersion::const_new::<1>(), pat_wf,)),
            Ok(())
        );
        let tag = GuardTag::const_new::<1>();
        let mut coord = Coordinator::new(
            InMemoryEventLogStore::new(),
            catalog.clone(),
            MockWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
            ContextStore::<String>::new(),
        );
        assert!(
            coord
                .start_session(SessionId::const_new::<1>(), root_wf, Context::empty(), tag,)
                .is_ok()
        );
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        coord
            .worker_mut()
            .reports
            .push_back(WorkerReport::Started { job: JobId::const_new::<1>() });
        coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
            job: JobId::const_new::<1>(),
            outcome: tag,
            context_delta: vec!["a".to_owned()],
            expansion: Some(ExpansionProposal::PatternRef {
                id: pid,
                version: Some(PatternVersion::const_new::<1>()),
            }),
        });
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        // Also record one refused worker report before crash.
        coord
            .worker_mut()
            .reports
            .push_back(WorkerReport::Started { job: JobId::const_new::<1>() });
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));

        // Crash and recover from persisted EventLogStore + ContextStore!
        let persisted_store = coord.store().clone();
        let persisted_contexts = coord.contexts().clone();
        let recovered = Coordinator::recover(
            persisted_store,
            catalog,
            MockWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
            persisted_contexts,
        );
        let recovered_done = recovered.ok().map(|mut coord2| {
            assert_eq!(coord2.view().event_log().rejected().len(), 1);
            // AdmitSplice -> CreateJob(2) -> SubmitJob(2).
            assert_eq!(coord2.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            assert_eq!(coord2.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            assert_eq!(coord2.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            assert_eq!(coord2.worker().dispatched[0].job_id, JobId::const_new::<2>());
            coord2
                .worker_mut()
                .reports
                .push_back(WorkerReport::Started { job: JobId::const_new::<2>() });
            coord2.worker_mut().reports.push_back(WorkerReport::Succeeded {
                job: JobId::const_new::<2>(),
                outcome: tag,
                context_delta: vec!["b".to_owned()],
                expansion: None,
            });
            assert_eq!(coord2.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            assert_eq!(coord2.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            assert_eq!(coord2.tick().map(|o| o.kind()), Ok(TickKind::Completed));
        });
        assert_eq!(recovered_done, Some(()));
    });
    assert_eq!(checked, Some(()));
}

struct FailingStore {
    fail_load: bool,
    fail_accept: bool,
    fail_reject: bool,
    snapshot_override: Option<EventLogSnapshot>,
    inner: InMemoryEventLogStore,
}

impl FailingStore {
    fn new(fail_load: bool, fail_accept: bool, fail_reject: bool) -> Self {
        Self {
            fail_load,
            fail_accept,
            fail_reject,
            snapshot_override: None,
            inner: InMemoryEventLogStore::new(),
        }
    }
}

impl EventLogStore for FailingStore {
    fn load_snapshot(&self) -> Result<EventLogSnapshot, StoreError> {
        if self.fail_load {
            return Err(StoreError::Io {
                op: crate::StoreIoOp::ReadFile,
                kind: crate::StoreIoErrorKind::Interrupted,
            });
        }
        if let Some(snap) = &self.snapshot_override {
            return Ok(snap.clone());
        }
        self.inner.load_snapshot()
    }

    fn persist_accepted(
        &mut self,
        event: &symbiote_event_log::Accepted<Fact>,
    ) -> Result<(), StoreError> {
        self.persist_accepted_with_metadata(event, &crate::AcceptedReportMetadata::default())
    }

    fn persist_accepted_with_metadata(
        &mut self,
        event: &symbiote_event_log::Accepted<Fact>,
        metadata: &crate::AcceptedReportMetadata,
    ) -> Result<(), StoreError> {
        if self.fail_accept {
            return Err(StoreError::Io {
                op: crate::StoreIoOp::WriteFile,
                kind: crate::StoreIoErrorKind::Interrupted,
            });
        }
        self.inner.persist_accepted_with_metadata(event, metadata)
    }

    fn accepted_report_metadata(&self, event_id: EventId) -> Option<crate::AcceptedReportMetadata> {
        self.inner.accepted_report_metadata(event_id)
    }

    fn persist_rejected(&mut self, id: EventId, reason: &str) -> Result<(), StoreError> {
        self.persist_rejected_with_cursor(id, reason, None)
    }

    fn persist_rejected_with_cursor(
        &mut self,
        id: EventId,
        reason: &str,
        cursor: Option<(JobId, crate::JobReportCursor)>,
    ) -> Result<(), StoreError> {
        if self.fail_reject {
            return Err(StoreError::Io {
                op: crate::StoreIoOp::WriteFile,
                kind: crate::StoreIoErrorKind::TimedOut,
            });
        }
        self.inner.persist_rejected_with_cursor(id, reason, cursor)
    }

    fn persist_job_report_cursor(
        &mut self,
        job: JobId,
        cursor: crate::JobReportCursor,
    ) -> Result<(), StoreError> {
        self.inner.persist_job_report_cursor(job, cursor)
    }

    fn job_report_cursors(&self) -> std::collections::BTreeMap<JobId, crate::JobReportCursor> {
        self.inner.job_report_cursors()
    }
}

#[test]
fn propagates_store_and_context_errors() {
    let load_err = Coordinator::recover(
        FailingStore::new(true, false, false),
        InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
        MockWorker::default(),
        DeterministicEnv::new(),
        SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
        ContextStore::<String>::new(),
    );
    assert_eq!(
        load_err.err(),
        Some(RuntimeError::Store(StoreError::Io {
            op: crate::StoreIoOp::ReadFile,
            kind: crate::StoreIoErrorKind::Interrupted,
        }))
    );

    let max_ctx_id = symbiote_context::ContextId::const_new::<9_223_372_036_854_775_807>();
    let mut full_contexts = ContextStore::<String>::with_start_id(max_ctx_id);
    let _ = full_contexts.intern(Context::empty());
    let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok();
    let checked =
        wf.zip(Context::try_new(vec!["overflow".to_owned()]).ok()).map(|(wf, non_empty)| {
            let mut ctx_coord = Coordinator::new(
                InMemoryEventLogStore::new(),
                InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                MockWorker::default(),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                full_contexts,
            );
            assert_eq!(
                ctx_coord.start_session(
                    SessionId::const_new::<1>(),
                    wf.clone(),
                    non_empty,
                    GuardTag::const_new::<1>(),
                ),
                Err(RuntimeError::Context(ContextError::LimitExceeded))
            );

            let mut fail_acc = Coordinator::new(
                FailingStore::new(false, true, false),
                InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                MockWorker::default(),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                ContextStore::<String>::new(),
            );
            assert_eq!(
                fail_acc.start_session(
                    SessionId::const_new::<1>(),
                    wf,
                    Context::empty(),
                    GuardTag::const_new::<1>(),
                ),
                Err(RuntimeError::Store(StoreError::Io {
                    op: crate::StoreIoOp::WriteFile,
                    kind: crate::StoreIoErrorKind::Interrupted,
                }))
            );
            assert_eq!(fail_acc.view().session_id(), None);
            assert!(fail_acc.view().event_log().is_empty());
            assert_eq!(fail_acc.tick(), Ok(TickOutcome::Idle));
            assert_eq!(
                fail_acc
                    .request_cancel(JobId::const_new::<99>())
                    .err()
                    .map(|e| { e.to_string().contains("refused by kernel") }),
                Some(true)
            );
            assert_eq!(fail_acc.view().event_log().rejected().len(), 1);
            fail_acc.store_mut().fail_reject = true;
            assert_eq!(
                fail_acc.request_cancel(JobId::const_new::<99>()),
                Err(RuntimeError::Store(StoreError::Io {
                    op: crate::StoreIoOp::WriteFile,
                    kind: crate::StoreIoErrorKind::TimedOut,
                }))
            );
            assert_eq!(fail_acc.view().event_log().rejected().len(), 1);
        });
    assert_eq!(checked, Some(()));
}

#[test]
fn propagates_worker_report_store_errors() {
    let checked = sequence(vec![CapabilityId::const_new::<1>()]).ok().map(|wf| {
        let mut w_coord = Coordinator::new(
            FailingStore::new(false, false, false),
            InMemoryPatternCatalog::new(),
            MockWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
            ContextStore::<String>::new(),
        );
        assert!(
            w_coord
                .start_session(
                    SessionId::const_new::<1>(),
                    wf,
                    Context::empty(),
                    GuardTag::const_new::<1>(),
                )
                .is_ok()
        );
        assert!(w_coord.store().load_snapshot().is_ok());
        assert_eq!(w_coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(w_coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        w_coord.store_mut().fail_accept = true;
        w_coord
            .worker_mut()
            .reports
            .push_back(WorkerReport::Started { job: JobId::const_new::<1>() });
        assert_eq!(
            w_coord.tick(),
            Err(RuntimeError::Store(StoreError::Io {
                op: crate::StoreIoOp::WriteFile,
                kind: crate::StoreIoErrorKind::Interrupted,
            }))
        );
        assert_eq!(
            w_coord.view().job(JobId::const_new::<1>()).map(JobRecord::phase),
            Some(JobPhase::Submitted)
        );
        // Clearing the transient store fault replays the retained Started report.
        w_coord.store_mut().fail_accept = false;
        assert_eq!(w_coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(
            w_coord.view().job(JobId::const_new::<1>()).map(JobRecord::phase),
            Some(JobPhase::Running)
        );

        w_coord.store_mut().fail_reject = true;
        w_coord
            .worker_mut()
            .reports
            .push_back(WorkerReport::Started { job: JobId::const_new::<99>() });
        assert_eq!(
            w_coord.tick(),
            Err(RuntimeError::Store(StoreError::Io {
                op: crate::StoreIoOp::WriteFile,
                kind: crate::StoreIoErrorKind::TimedOut,
            }))
        );
        assert!(w_coord.view().event_log().rejected().is_empty());
        // Clearing the transient store fault replays the retained refused report.
        w_coord.store_mut().fail_reject = false;
        assert_eq!(w_coord.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));
        assert_eq!(w_coord.view().event_log().rejected().len(), 1);
    });
    assert_eq!(checked, Some(()));
}

#[test]
fn mid_session_persist_failures_leave_state_consistent_with_store() {
    let checked = sequence(vec![CapabilityId::const_new::<1>()]).ok().map(|wf| {
        let tag = GuardTag::const_new::<1>();
        let mut coord = Coordinator::new(
            FailingStore::new(false, false, false),
            InMemoryPatternCatalog::new(),
            MockWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
            ContextStore::<String>::new(),
        );
        assert!(
            coord.start_session(SessionId::const_new::<1>(), wf, Context::empty(), tag).is_ok()
        );

        // Fail CreateJob persistence -> no job created, store replay matches live state.
        coord.store_mut().fail_accept = true;
        assert!(matches!(coord.tick(), Err(RuntimeError::Store(_))));
        assert_eq!(coord.view().event_log().accepted().len(), 1);
        assert_eq!(coord.store().inner.accepted().len(), 1);

        // Recover CreateJob, then fail SubmitJob persistence -> no dispatch, phase stays Created.
        coord.store_mut().fail_accept = false;
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        let job = JobId::const_new::<2>();
        assert_eq!(coord.view().job(job).map(JobRecord::phase), Some(JobPhase::Created));

        coord.store_mut().fail_accept = true;
        assert!(matches!(coord.tick(), Err(RuntimeError::Store(_))));
        assert_eq!(coord.view().job(job).map(JobRecord::phase), Some(JobPhase::Created));
        assert_eq!(coord.worker().dispatched.len(), 0);

        // Recover SubmitJob -> dispatches job; fail request_cancel -> no send_cancel.
        coord.store_mut().fail_accept = false;
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.worker().dispatched.len(), 1);

        coord.store_mut().fail_accept = true;
        assert!(matches!(coord.request_cancel(job), Err(RuntimeError::Store(_))));
        assert_eq!(coord.worker().cancelled.len(), 0);
        assert_eq!(coord.view().job(job).map(JobRecord::is_cancel_requested), Some(false));

        // Move InDoubt + RetryEvidence, fail retry_job -> phase stays InDoubt.
        coord.store_mut().fail_accept = false;
        coord.worker_mut().reports.push_back(WorkerReport::InDoubt { job });
        coord.worker_mut().reports.push_back(WorkerReport::RetryEvidence {
            job,
            evidence: RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<7>()),
        });
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        let retry_checked = coord
            .view()
            .event_log()
            .accepted()
            .last()
            .map(symbiote_event_log::Accepted::id)
            .map(|evidence_event| {
                coord.store_mut().fail_accept = true;
                assert!(matches!(
                    coord.retry_job(job, evidence_event),
                    Err(RuntimeError::Store(_))
                ));
                assert_eq!(coord.view().job(job).map(JobRecord::phase), Some(JobPhase::InDoubt));

                coord.store_mut().fail_accept = false;
                assert!(coord.retry_job(job, evidence_event).is_ok());
            });
        assert_eq!(retry_checked, Some(()));

        // Store history replays cleanly to exact live accepted count.
        let replayed = symbiote_kernel::ExecutionState::replay(coord.store().inner.accepted());
        assert_eq!(
            replayed.map(|st| st.view().event_log().accepted().len()),
            Ok(coord.view().event_log().accepted().len())
        );
    });
    assert_eq!(checked, Some(()));
}

#[test]
fn propagates_env_and_replay_errors() {
    let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok();
    let checked = wf.map(|wf| {
        let mut max_env = DeterministicEnv::with_initial_ids(
            JobId::const_new::<9_223_372_036_854_775_807>(),
            ScopeInstanceId::const_new::<9_223_372_036_854_775_807>(),
            symbiote_kernel::RevisionId::const_new::<9_223_372_036_854_775_807>(),
        );
        max_env.set_producer_next_seq(
            COORDINATOR_PRODUCER,
            symbiote_event_log::LocalSeq::const_new::<9_223_372_036_854_775_807>(),
        );
        max_env.set_producer_next_seq(
            WORKER_PRODUCER,
            symbiote_event_log::LocalSeq::const_new::<9_223_372_036_854_775_807>(),
        );
        let _ = crate::env::RuntimeEnv::next_event_id(&mut max_env, COORDINATOR_PRODUCER);
        let _ = crate::env::RuntimeEnv::next_event_id(&mut max_env, WORKER_PRODUCER);
        let _ = crate::env::RuntimeEnv::next_job_id(&mut max_env);

        let mut env_coord = Coordinator::new(
            InMemoryEventLogStore::new(),
            InMemoryPatternCatalog::new(),
            MockWorker::default(),
            max_env,
            SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
            ContextStore::<String>::new(),
        );
        assert_eq!(
            env_coord.start_session(
                SessionId::const_new::<1>(),
                wf.clone(),
                Context::empty(),
                GuardTag::const_new::<1>(),
            ),
            Err(RuntimeError::Env(EnvError::EventSeqExhausted(COORDINATOR_PRODUCER)))
        );
        let retry_err = EventId::try_new(2, 1)
            .ok()
            .map(|eid| env_coord.retry_job(JobId::const_new::<1>(), eid));
        assert_eq!(retry_err, Some(Err(RuntimeError::Env(EnvError::JobIdExhausted))));
        env_coord
            .worker_mut()
            .reports
            .push_back(WorkerReport::Started { job: JobId::const_new::<1>() });
        assert_eq!(
            env_coord.tick(),
            Err(RuntimeError::Env(EnvError::EventSeqExhausted(WORKER_PRODUCER)))
        );

        let mut replay_coord = make_coordinator(1);
        let start_acc = replay_coord.start_session(
            SessionId::const_new::<1>(),
            wf,
            Context::empty(),
            GuardTag::const_new::<1>(),
        );
        let checked_replay = start_acc.ok().map(|acc| {
            let mut bad_store = FailingStore::new(false, false, false);
            bad_store.snapshot_override =
                Some(EventLogSnapshot { accepted: vec![acc.clone(), acc], rejected: Vec::new() });
            let rec_err = Coordinator::recover(
                bad_store,
                InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                MockWorker::default(),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                ContextStore::<String>::new(),
            );
            assert_eq!(
                rec_err.err(),
                Some(RuntimeError::Kernel(KernelError::SessionAlreadyStarted))
            );
        });
        assert_eq!(checked_replay, Some(()));
    });
    assert_eq!(checked, Some(()));
}

#[test]
fn colliding_runtime_env_skips_persist_rejected_on_repeat_event_ids() {
    struct CollidingEnv {
        inner: DeterministicEnv,
        scripted: VecDeque<EventId>,
    }

    impl crate::env::RuntimeEnv for CollidingEnv {
        fn next_event_id(
            &mut self,
            producer: symbiote_event_log::ProducerId,
        ) -> Result<EventId, EnvError> {
            if let Some(id) = self.scripted.pop_front() {
                return Ok(id);
            }
            self.inner.next_event_id(producer)
        }

        fn next_job_id(&mut self) -> Result<JobId, EnvError> {
            self.inner.next_job_id()
        }

        fn next_scope_id(&mut self) -> Result<ScopeInstanceId, EnvError> {
            self.inner.next_scope_id()
        }

        fn next_revision_id(&mut self) -> Result<symbiote_kernel::RevisionId, EnvError> {
            self.inner.next_revision_id()
        }

        fn diagnostic_timestamp(&self) -> symbiote_event_log::DiagnosticTimestamp {
            self.inner.diagnostic_timestamp()
        }

        fn advance_past_state(&mut self, view: &symbiote_kernel::ExecutionView<'_>) {
            self.inner.advance_past_state(view);
        }
    }

    let checked = sequence(vec![CapabilityId::const_new::<1>()])
        .ok()
        .zip(EventId::try_new(1, 1).ok().zip(EventId::try_new(2, 1).ok()))
        .map(|(wf, (e_acc, e_rej))| {
            let mut inner = DeterministicEnv::new();
            inner.set_producer_next_seq(
                COORDINATOR_PRODUCER,
                symbiote_event_log::LocalSeq::const_new::<2>(),
            );
            let mut env = CollidingEnv {
                inner,
                // 1:1 accepted by start_session, then reused for coordinator command,
                // then 2:1 rejected once, then 2:1 reused and 1:1 reused for worker reports.
                scripted: VecDeque::from([e_acc, e_acc, e_rej, e_rej, e_acc]),
            };
            // Exercise forwarding methods on the test wrapper for full coverage.
            assert!(crate::env::RuntimeEnv::next_job_id(&mut env).is_ok());
            assert!(crate::env::RuntimeEnv::next_scope_id(&mut env).is_ok());
            assert!(crate::env::RuntimeEnv::next_revision_id(&mut env).is_ok());
            let mut coord = Coordinator::new(
                InMemoryEventLogStore::new(),
                InMemoryPatternCatalog::new(),
                MockWorker::default(),
                env,
                SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                ContextStore::<String>::new(),
            );
            let tag = GuardTag::const_new::<1>();
            assert!(
                coord.start_session(SessionId::const_new::<1>(), wf, Context::empty(), tag).is_ok()
            );

            // Reusing accepted EventId 1:1 returns RuntimeError::Refused (not StoreError::DuplicateEvent).
            assert_eq!(
                coord.request_cancel(JobId::const_new::<99>()),
                Err(RuntimeError::Refused {
                    id: e_acc,
                    refusal: Refusal::RepeatedAcceptedId(e_acc),
                })
            );
            assert_eq!(coord.store().rejected_reasons().len(), 0);

            // Fresh worker refusal persists 2:1 once; repeating 2:1 and 1:1 returns ReportRefused without persisting.
            coord
                .worker_mut()
                .reports
                .push_back(WorkerReport::Started { job: JobId::const_new::<99>() });
            coord
                .worker_mut()
                .reports
                .push_back(WorkerReport::Started { job: JobId::const_new::<99>() });
            coord
                .worker_mut()
                .reports
                .push_back(WorkerReport::Started { job: JobId::const_new::<99>() });
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));
            assert_eq!(coord.store().rejected_reasons().len(), 1);
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));
            assert_eq!(coord.store().rejected_reasons().len(), 1);
            assert!(coord.view().event_log().contains_accepted(e_acc));
            assert!(!coord.view().event_log().contains_rejected(e_acc));
            assert!(coord.view().event_log().contains_rejected(e_rej));

            // Next tick falls through to DeterministicEnv once scripted IDs drain.
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

            // Exercise CollidingEnv::advance_past_state via Coordinator::recover.
            let recovered = Coordinator::recover(
                coord.store().clone(),
                InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                MockWorker::default(),
                CollidingEnv { inner: DeterministicEnv::new(), scripted: VecDeque::new() },
                SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                coord.contexts().clone(),
            );
            assert!(recovered.is_ok());
        });
    assert_eq!(checked, Some(()));
}

#[test]
fn retires_created_job_on_join_context_overflow() {
    let join_wf = symbiote_atlas::fan_out_join(
        CapabilityId::const_new::<1>(),
        vec![CapabilityId::const_new::<2>(), CapabilityId::const_new::<3>()],
        CapabilityId::const_new::<4>(),
    )
    .ok();
    let checked_overflow = join_wf.map(|wf| {
        let mut coord = make_coordinator(2);
        let tag = GuardTag::const_new::<1>();
        assert!(
            coord.start_session(SessionId::const_new::<1>(), wf, Context::empty(), tag).is_ok()
        );

        // Fork job 1 completes.
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        let j1 = JobId::const_new::<1>();
        coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
        coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
            job: j1,
            outcome: tag,
            context_delta: Vec::new(),
            expansion: None,
        });
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

        // Create and submit branch jobs 2 and 3.
        for _ in 0..4 {
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        }
        let j2 = JobId::const_new::<2>();
        let j3 = JobId::const_new::<3>();
        let left_items: Vec<String> = (0..180).map(|i| format!("l-{i}")).collect();
        let right_items: Vec<String> = (0..120).map(|i| format!("r-{i}")).collect();
        coord.worker_mut().reports.push_back(WorkerReport::Started { job: j2 });
        coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
            job: j2,
            outcome: tag,
            context_delta: left_items,
            expansion: None,
        });
        coord.worker_mut().reports.push_back(WorkerReport::Started { job: j3 });
        coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
            job: j3,
            outcome: tag,
            context_delta: right_items,
            expansion: None,
        });
        for _ in 0..4 {
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        }

        // Create join job 4 (Created), then tick retires it as Failed(ValidationRejected)
        // without submitting, dispatching, leaking capacity, or looping.
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        let j4 = JobId::const_new::<4>();
        assert_eq!(coord.view().job(j4).map(JobRecord::phase), Some(JobPhase::Created));
        let dispatched_before = coord.worker().dispatched.len();

        let fail_tick = coord.tick();
        assert!(matches!(
            fail_tick,
            Ok(TickOutcome::Progressed(ref accepted))
                if matches!(
                    accepted.payload(),
                    Fact::JobFailed {
                        job,
                        reason: FailureKind::ValidationRejected,
                        ..
                    } if *job == j4
                )
        ));
        assert_eq!(coord.view().job(j4).map(JobRecord::phase), Some(JobPhase::Failed));
        assert_eq!(coord.view().admission_count(), 0);
        assert_eq!(coord.worker().dispatched.len(), dispatched_before);
        assert_eq!(coord.tick(), Ok(TickOutcome::Idle));
        assert_eq!(coord.tick(), Ok(TickOutcome::Idle));
    });
    assert_eq!(checked_overflow, Some(()));
}

#[test]
fn keeps_created_job_on_missing_context_during_submit() {
    let linear_wf = sequence(vec![CapabilityId::const_new::<1>()]).ok();
    let checked_missing = linear_wf.map(|wf| {
        let mut orig = make_coordinator(2);
        let tag = GuardTag::const_new::<1>();
        assert!(orig.start_session(SessionId::const_new::<2>(), wf, Context::empty(), tag).is_ok());
        // CreateJob(1) only.
        assert_eq!(orig.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

        // Recovery with an empty ContextStore fails closed immediately.
        let recovered = Coordinator::recover(
            orig.store().clone(),
            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
            MockWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
            ContextStore::<String>::new(),
        );
        assert_eq!(
            recovered.err(),
            Some(RuntimeError::IncompleteContextRecovery(
                symbiote_context::ContextId::const_new::<1>()
            ))
        );

        // Defense-in-depth: even if ContextStore loses a key on a live Coordinator,
        // submit_and_dispatch returns MissingContext and preserves Created.
        orig.contexts = ContextStore::new();
        let j1 = JobId::const_new::<1>();
        assert_eq!(
            orig.tick(),
            Err(RuntimeError::Kernel(KernelError::MissingContext(
                symbiote_context::ContextId::const_new::<1>()
            )))
        );
        assert_eq!(orig.view().job(j1).map(JobRecord::phase), Some(JobPhase::Created));
        assert_eq!(orig.view().admission_count(), 0);
        assert_eq!(orig.worker().dispatched.len(), 0);
    });
    assert_eq!(checked_missing, Some(()));
}

#[test]
fn refuses_premature_succeeded_without_killing_non_running_job() {
    let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok();
    let missing_id = PatternId::try_new("core/absent".to_owned()).ok();
    let checked = wf.zip(missing_id).map(|(wf, missing_id)| {
        let mut coord = make_coordinator(2);
        let tag = GuardTag::const_new::<1>();
        let j1 = JobId::const_new::<1>();
        assert!(
            coord.start_session(SessionId::const_new::<1>(), wf, Context::empty(), tag).is_ok()
        );

        // Phase Created: premature Succeeded with invalid expansion, overflowing delta,
        // or valid delta must be refused without failing the job or interning context.
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.view().job(j1).map(JobRecord::phase), Some(JobPhase::Created));
        let ctx_count = coord.contexts().len();
        for report in [
            WorkerReport::Succeeded {
                job: j1,
                outcome: tag,
                context_delta: Vec::new(),
                expansion: Some(ExpansionProposal::PatternRef {
                    id: missing_id.clone(),
                    version: None,
                }),
            },
            WorkerReport::Succeeded {
                job: j1,
                outcome: tag,
                context_delta: vec!["x".to_owned(); MAX_CONTEXT_ITEMS + 1],
                expansion: None,
            },
            WorkerReport::Succeeded {
                job: j1,
                outcome: tag,
                context_delta: vec!["premature".to_owned()],
                expansion: None,
            },
        ] {
            coord.worker_mut().reports.push_back(report);
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));
            assert_eq!(coord.view().job(j1).map(JobRecord::phase), Some(JobPhase::Created));
            assert_eq!(coord.contexts().len(), ctx_count);
        }

        // Phase Submitted: premature Succeeded with invalid payload stays Submitted.
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.view().job(j1).map(JobRecord::phase), Some(JobPhase::Submitted));
        coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
            job: j1,
            outcome: tag,
            context_delta: Vec::new(),
            expansion: Some(ExpansionProposal::PatternRef {
                id: missing_id.clone(),
                version: None,
            }),
        });
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));
        assert_eq!(coord.view().job(j1).map(JobRecord::phase), Some(JobPhase::Submitted));

        // Phase InDoubt: premature Succeeded with overflowing delta stays InDoubt.
        coord.worker_mut().reports.push_back(WorkerReport::InDoubt { job: j1 });
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.view().job(j1).map(JobRecord::phase), Some(JobPhase::InDoubt));
        coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
            job: j1,
            outcome: tag,
            context_delta: vec!["x".to_owned(); MAX_CONTEXT_ITEMS + 1],
            expansion: None,
        });
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));
        assert_eq!(coord.view().job(j1).map(JobRecord::phase), Some(JobPhase::InDoubt));

        // Job can still reconcile to Running and complete the Session cleanly.
        coord.worker_mut().reports.push_back(WorkerReport::Reconciled { job: j1 });
        coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
            job: j1,
            outcome: tag,
            context_delta: vec!["ok".to_owned()],
            expansion: None,
        });
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Completed));
    });
    assert_eq!(checked, Some(()));
}

fn overflowing_composite_join_workflow() -> Option<WorkflowNet<CapabilityId, GuardTag>> {
    let p1 = PlaceId::const_new::<1>();
    let p2 = PlaceId::const_new::<2>();
    let p3 = PlaceId::const_new::<3>();
    let p4 = PlaceId::const_new::<4>();
    let p5 = PlaceId::const_new::<5>();
    let p6 = PlaceId::const_new::<6>();
    let child_wf = sequence(vec![CapabilityId::const_new::<50>()]).ok();
    let t1 = Transition::try_atomic(
        TransitionId::const_new::<1>(),
        vec![InputPort::dependency(p1, None)],
        vec![p2, p3],
        CapabilityId::const_new::<1>(),
    )
    .ok();
    let t2 = Transition::try_atomic(
        TransitionId::const_new::<2>(),
        vec![InputPort::dependency(p2, None)],
        vec![p4],
        CapabilityId::const_new::<2>(),
    )
    .ok();
    let t3 = Transition::try_atomic(
        TransitionId::const_new::<3>(),
        vec![InputPort::dependency(p3, None)],
        vec![p5],
        CapabilityId::const_new::<3>(),
    )
    .ok();
    let t4 = child_wf.and_then(|c| {
        Transition::try_composite(
            TransitionId::const_new::<4>(),
            vec![InputPort::dependency(p4, None), InputPort::dependency(p5, None)],
            vec![p6],
            c,
        )
        .ok()
    });
    t1.zip(t2)
        .zip(t3)
        .zip(t4)
        .and_then(|(((t1, t2), t3), t4)| {
            PetriNet::try_new(vec![p1, p2, p3, p4, p5, p6], vec![t1, t2, t3, t4]).ok()
        })
        .and_then(|net| WorkflowNet::try_new(net, p1, p6, Vec::new()).ok())
}

#[test]
fn rejects_overflowing_composite_entry_and_preserves_missing_context() {
    let checked = overflowing_composite_join_workflow().map(|wf| {
        let mut coord = make_coordinator(2);
        let tag = GuardTag::const_new::<1>();
        assert!(
            coord.start_session(SessionId::const_new::<1>(), wf, Context::empty(), tag).is_ok()
        );

        // Run t1 -> emits onto p2 and p3; run t2 (+130) and t3 (+130).
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        let j1 = JobId::const_new::<1>();
        coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
        coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
            job: j1,
            outcome: tag,
            context_delta: vec!["seed".to_owned()],
            expansion: None,
        });
        for _ in 0..6 {
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        }
        let j2 = JobId::const_new::<2>();
        let j3 = JobId::const_new::<3>();
        coord.worker_mut().reports.push_back(WorkerReport::Started { job: j2 });
        coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
            job: j2,
            outcome: tag,
            context_delta: (0..130).map(|i| format!("a-{i}")).collect(),
            expansion: None,
        });
        coord.worker_mut().reports.push_back(WorkerReport::Started { job: j3 });
        coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
            job: j3,
            outcome: tag,
            context_delta: (0..130).map(|i| format!("b-{i}")).collect(),
            expansion: None,
        });
        for _ in 0..4 {
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        }

        // Recovering with an empty ContextStore fails closed immediately.
        let recovered = Coordinator::recover(
            coord.store().clone(),
            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
            MockWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
            ContextStore::<String>::new(),
        );
        assert_eq!(
            recovered.err(),
            Some(RuntimeError::IncompleteContextRecovery(
                symbiote_context::ContextId::const_new::<1>()
            ))
        );

        // Defense-in-depth: missing context during composite entry preserves ready tokens.
        let saved_contexts = coord.contexts().clone();
        coord.contexts = ContextStore::new();
        assert!(matches!(coord.tick(), Err(RuntimeError::Kernel(KernelError::MissingContext(_)))));
        assert_eq!(coord.view().ready_composite_entries().len(), 1);
        coord.contexts = saved_contexts;

        // Live coordinator rejects overflowing composite entry once without creating child scope.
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
                        && *transition == TransitionId::const_new::<4>()
                )
        ));
        assert_eq!(coord.view().ready_composite_entries(), Vec::new());
        assert_eq!(coord.view().scope_rollup().len(), 1);
        assert_eq!(coord.tick(), Ok(TickOutcome::Idle));

        // Recovery after CompositeEntryRejected validates all consumed token contexts.
        let recovered_after_reject = Coordinator::recover(
            coord.store().clone(),
            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
            MockWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
            coord.contexts().clone(),
        );
        assert!(recovered_after_reject.is_ok());
    });
    assert_eq!(checked, Some(()));
}

#[test]
fn recover_rejects_stale_context_store_before_reallocating_context_id() {
    let wf = symbiote_atlas::fan_out_join(
        CapabilityId::const_new::<1>(),
        vec![CapabilityId::const_new::<2>(), CapabilityId::const_new::<3>()],
        CapabilityId::const_new::<4>(),
    )
    .ok();
    let init = Context::try_new(vec!["goal".to_owned()]).ok();
    let checked = wf.zip(init).map(|(wf, init_ctx)| {
        let mut coord = make_coordinator(2);
        let tag = GuardTag::const_new::<1>();
        assert!(coord.start_session(SessionId::const_new::<1>(), wf, init_ctx, tag).is_ok());

        // Fork job 1 completes with empty delta so both branches share ContextId(1).
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        let j1 = JobId::const_new::<1>();
        coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
        coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
            job: j1,
            outcome: tag,
            context_delta: Vec::new(),
            expansion: None,
        });
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

        // Create and submit branch jobs 2 (left) and 3 (right).
        for _ in 0..4 {
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        }

        // Take an earlier ContextStore snapshot containing only ContextId(1).
        let stale_contexts = coord.contexts().clone();
        assert_eq!(stale_contexts.len(), 1);

        // Persist left job 2 success under ContextId(2).
        let j2 = JobId::const_new::<2>();
        coord.worker_mut().reports.push_back(WorkerReport::Started { job: j2 });
        coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
            job: j2,
            outcome: tag,
            context_delta: vec!["left-result".to_owned()],
            expansion: None,
        });
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

        // Recovering with stale_contexts lacking ContextId(2) must fail closed
        // instead of allowing right success to re-allocate ContextId(2).
        let stale_rec = Coordinator::recover(
            coord.store().clone(),
            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
            MockWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
            stale_contexts,
        );
        assert_eq!(
            stale_rec.err(),
            Some(RuntimeError::IncompleteContextRecovery(
                symbiote_context::ContextId::const_new::<2>()
            ))
        );

        // Recovering with the full ContextStore preserves left-result and joins both branches.
        let full_rec = Coordinator::recover(
            coord.store().clone(),
            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
            MockWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
            coord.contexts().clone(),
        );
        let completed = full_rec.ok().map(|mut rec| {
            let j3 = JobId::const_new::<3>();
            rec.worker_mut().reports.push_back(WorkerReport::Started { job: j3 });
            rec.worker_mut().reports.push_back(WorkerReport::Succeeded {
                job: j3,
                outcome: tag,
                context_delta: vec!["right-result".to_owned()],
                expansion: None,
            });
            // Started(j3), Succeeded(j3), CreateJob(j4), SubmitJob(j4).
            for _ in 0..4 {
                assert_eq!(rec.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            }
            assert_eq!(
                rec.worker().dispatched[0].input.context().items(),
                &["goal".to_owned(), "left-result".to_owned(), "right-result".to_owned()]
            );
        });
        assert_eq!(completed, Some(()));
    });
    assert_eq!(checked, Some(()));
}

#[test]
fn recover_validates_composite_entered_and_exited_contexts() {
    let comp_wf = sequence(vec![CapabilityId::const_new::<1>()])
        .ok()
        .and_then(|child| composite_step(child).ok());
    let checked_comp = comp_wf.map(|wf| {
        let mut coord = make_coordinator(2);
        let tag = GuardTag::const_new::<1>();
        assert!(
            coord.start_session(SessionId::const_new::<9>(), wf, Context::empty(), tag).is_ok()
        );
        // EnterComposite -> CreateJob(1) -> SubmitJob(1).
        for _ in 0..3 {
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        }
        let j1 = JobId::const_new::<1>();
        coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
        coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
            job: j1,
            outcome: tag,
            context_delta: vec!["child-done".to_owned()],
            expansion: None,
        });
        // Started -> Succeeded -> ExitComposite.
        for _ in 0..3 {
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        }
        let recovered = Coordinator::recover(
            coord.store().clone(),
            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
            MockWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
            coord.contexts().clone(),
        );
        assert_eq!(
            recovered.ok().map(|mut c| c.tick().map(|o| o.kind())),
            Some(Ok(TickKind::Completed))
        );
    });
    assert_eq!(checked_comp, Some(()));
}

#[test]
fn preserves_running_job_and_pending_report_on_missing_context_or_store_exhaustion() {
    let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok();
    let init = Context::try_new(vec!["goal".to_owned()]).ok();
    let checked = wf.zip(init).map(|(wf, init_ctx)| {
        let mut coord = make_coordinator(2);
        let tag = GuardTag::const_new::<1>();
        let j1 = JobId::const_new::<1>();
        assert!(
            coord.start_session(SessionId::const_new::<1>(), wf.clone(), init_ctx, tag).is_ok()
        );
        // CreateJob(1), SubmitJob(1), Started(1) -> Running.
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.view().job(j1).map(JobRecord::phase), Some(JobPhase::Running));

        // MissingContext during Succeeded must fail closed without killing Running job
        // and retain pending_report until context is restored.
        let saved_contexts = coord.contexts().clone();
        coord.contexts = ContextStore::new();
        coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
            job: j1,
            outcome: tag,
            context_delta: vec!["done".to_owned()],
            expansion: None,
        });
        assert_eq!(
            coord.tick(),
            Err(RuntimeError::Kernel(KernelError::MissingContext(
                symbiote_context::ContextId::const_new::<1>()
            )))
        );
        assert_eq!(coord.view().job(j1).map(JobRecord::phase), Some(JobPhase::Running));
        assert!(coord.pending_reports.front().is_some());

        // Restoring ContextStore replays the retained Succeeded report to completion.
        coord.contexts = saved_contexts;
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.view().job(j1).map(JobRecord::phase), Some(JobPhase::Succeeded));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Completed));

        // ContextStore ID exhaustion during Succeeded also propagates RuntimeError::Context
        // and retains pending_report without turning success into ValidationRejected.
        let max_ctx_id = symbiote_context::ContextId::const_new::<9_223_372_036_854_775_807>();
        let mut exhausted = Coordinator::new(
            InMemoryEventLogStore::new(),
            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
            MockWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
            ContextStore::<String>::with_start_id(max_ctx_id),
        );
        assert!(
            exhausted.start_session(SessionId::const_new::<2>(), wf, Context::empty(), tag).is_ok()
        );
        assert_eq!(exhausted.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(exhausted.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        exhausted.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
        assert_eq!(exhausted.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        exhausted.worker_mut().reports.push_back(WorkerReport::Succeeded {
            job: j1,
            outcome: tag,
            context_delta: vec!["needs-new-id".to_owned()],
            expansion: None,
        });
        assert_eq!(exhausted.tick(), Err(RuntimeError::Context(ContextError::LimitExceeded)));
        assert_eq!(exhausted.view().job(j1).map(JobRecord::phase), Some(JobPhase::Running));
        assert!(exhausted.pending_reports.front().is_some());
    });
    assert_eq!(checked, Some(()));
}

#[test]
fn dispatch_rejection_releases_capacity_so_queued_sibling_runs() {
    let wf = symbiote_atlas::fan_out_join(
        CapabilityId::const_new::<1>(),
        vec![CapabilityId::const_new::<2>(), CapabilityId::const_new::<3>()],
        CapabilityId::const_new::<4>(),
    )
    .ok();
    let checked = wf.map(|wf| {
        let mut coord = make_coordinator(1);
        let tag = GuardTag::const_new::<1>();
        assert!(
            coord.start_session(SessionId::const_new::<1>(), wf, Context::empty(), tag).is_ok()
        );

        // Fork job 1 completes and queues two branch jobs (2 and 3) at capacity 1.
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        let j1 = JobId::const_new::<1>();
        coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
        coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
            job: j1,
            outcome: tag,
            context_delta: Vec::new(),
            expansion: None,
        });
        // Started(j1), Succeeded(j1), CreateJob(j2), CreateJob(j3).
        for _ in 0..4 {
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        }

        // First queued branch job 2 hits DispatchRejected: emits only JobSubmitted on this tick.
        let accepted_before = coord.view().event_log().len();
        coord.worker_mut().reject_dispatch = Some("offline".to_owned());
        assert_eq!(
            coord.tick(),
            Err(RuntimeError::Worker(WorkerError::DispatchRejected("offline".to_owned())))
        );
        let j2 = JobId::const_new::<2>();
        let j3 = JobId::const_new::<3>();
        assert_eq!(coord.view().event_log().len(), accepted_before + 1);
        assert_eq!(coord.pending_dispatch_failure, Some(j2));
        assert_eq!(coord.view().job(j2).map(JobRecord::phase), Some(JobPhase::Submitted));

        // Next tick flushes JobFailed(CapabilityError) and releases admission capacity.
        let flush = coord.tick();
        assert!(matches!(
            flush,
            Ok(TickOutcome::Progressed(ref accepted))
                if matches!(
                    accepted.payload(),
                    Fact::JobFailed {
                        job,
                        reason: FailureKind::CapabilityError,
                        ..
                    } if *job == j2
                )
        ));
        assert_eq!(coord.pending_dispatch_failure, None);
        assert_eq!(coord.view().job(j2).map(JobRecord::phase), Some(JobPhase::Failed));
        assert_eq!(coord.view().admission_count(), 0);

        // Clearing reject_dispatch allows queued sibling job 3 to submit and complete.
        coord.worker_mut().reject_dispatch = None;
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.view().job(j3).map(JobRecord::phase), Some(JobPhase::Submitted));
        coord.worker_mut().reports.push_back(WorkerReport::Started { job: j3 });
        coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
            job: j3,
            outcome: tag,
            context_delta: vec!["sibling-ok".to_owned()],
            expansion: None,
        });
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.view().job(j3).map(JobRecord::phase), Some(JobPhase::Succeeded));
    });
    assert_eq!(checked, Some(()));
}

struct CountdownFailStore {
    inner: InMemoryEventLogStore,
    fail_on_accept: usize,
}

impl EventLogStore for CountdownFailStore {
    fn load_snapshot(&self) -> Result<EventLogSnapshot, StoreError> {
        self.inner.load_snapshot()
    }

    fn persist_accepted(
        &mut self,
        event: &symbiote_event_log::Accepted<Fact>,
    ) -> Result<(), StoreError> {
        self.persist_accepted_with_metadata(event, &crate::AcceptedReportMetadata::default())
    }

    fn persist_accepted_with_metadata(
        &mut self,
        event: &symbiote_event_log::Accepted<Fact>,
        metadata: &crate::AcceptedReportMetadata,
    ) -> Result<(), StoreError> {
        if self.fail_on_accept > 0 {
            self.fail_on_accept -= 1;
            if self.fail_on_accept == 0 {
                return Err(StoreError::Io {
                    op: crate::StoreIoOp::WriteFile,
                    kind: crate::StoreIoErrorKind::Interrupted,
                });
            }
        }
        self.inner.persist_accepted_with_metadata(event, metadata)
    }

    fn accepted_report_metadata(&self, event_id: EventId) -> Option<crate::AcceptedReportMetadata> {
        self.inner.accepted_report_metadata(event_id)
    }

    fn persist_rejected(&mut self, id: EventId, reason: &str) -> Result<(), StoreError> {
        self.inner.persist_rejected(id, reason)
    }

    fn persist_rejected_with_cursor(
        &mut self,
        id: EventId,
        reason: &str,
        cursor: Option<(JobId, crate::JobReportCursor)>,
    ) -> Result<(), StoreError> {
        self.inner.persist_rejected_with_cursor(id, reason, cursor)
    }

    fn persist_job_report_cursor(
        &mut self,
        job: JobId,
        cursor: crate::JobReportCursor,
    ) -> Result<(), StoreError> {
        self.inner.persist_job_report_cursor(job, cursor)
    }

    fn job_report_cursors(&self) -> std::collections::BTreeMap<JobId, crate::JobReportCursor> {
        self.inner.job_report_cursors()
    }
}

#[test]
fn dispatch_rejection_retains_pending_failure_across_transient_store_error() {
    let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok();
    let checked = wf.map(|wf| {
        // 1=StartSession, 2=CreateJob, 3=SubmitJob, 4=ReportFailure(FAIL once).
        let mut coord = Coordinator::new(
            CountdownFailStore { inner: InMemoryEventLogStore::new(), fail_on_accept: 4 },
            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
            MockWorker { reject_dispatch: Some("offline".to_owned()), ..MockWorker::default() },
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            ContextStore::<String>::new(),
        );
        let tag = GuardTag::const_new::<1>();
        assert!(
            coord.start_session(SessionId::const_new::<1>(), wf, Context::empty(), tag).is_ok()
        );
        assert!(coord.store().load_snapshot().is_ok());
        if let Ok(eid) = EventId::try_new(9, 1) {
            assert_eq!(coord.store_mut().persist_rejected(eid, "noop"), Ok(()));
        }
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(
            coord.tick(),
            Err(RuntimeError::Worker(WorkerError::DispatchRejected("offline".to_owned())))
        );
        let j1 = JobId::const_new::<1>();
        assert_eq!(coord.pending_dispatch_failure, Some(j1));
        assert_eq!(coord.view().job(j1).map(JobRecord::phase), Some(JobPhase::Submitted));

        // Next tick tries to flush ReportFailure and hits transient store error #4.
        assert_eq!(
            coord.tick(),
            Err(RuntimeError::Store(StoreError::Io {
                op: crate::StoreIoOp::WriteFile,
                kind: crate::StoreIoErrorKind::Interrupted,
            }))
        );
        assert_eq!(coord.pending_dispatch_failure, Some(j1));
        assert_eq!(coord.view().job(j1).map(JobRecord::phase), Some(JobPhase::Submitted));

        // Subsequent tick flushes pending_dispatch_failure and releases admission capacity.
        let flush = coord.tick();
        assert!(matches!(
            flush,
            Ok(TickOutcome::Progressed(ref accepted))
                if matches!(
                    accepted.payload(),
                    Fact::JobFailed {
                        job,
                        reason: FailureKind::CapabilityError,
                        ..
                    } if *job == j1
                )
        ));
        assert_eq!(coord.pending_dispatch_failure, None);
        assert_eq!(coord.view().job(j1).map(JobRecord::phase), Some(JobPhase::Failed));
        assert_eq!(coord.view().admission_count(), 0);
    });
    assert_eq!(checked, Some(()));
}

#[test]
fn mark_in_doubt_recovers_orphaned_submitted_job_after_crash_and_refuses_created_job() {
    let checked = (|| -> Option<()> {
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let mut before = make_coordinator(1);
        let tag = GuardTag::const_new::<1>();
        let j1 = JobId::const_new::<1>();
        before.start_session(SessionId::const_new::<1>(), wf, Context::empty(), tag).ok()?;

        // Created job refuses mark_in_doubt.
        assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert!(matches!(before.mark_in_doubt(j1), Err(RuntimeError::Refused { .. })));

        // SubmitJob commits, dispatch rejects, then process crashes before next tick.
        before.worker_mut().reject_dispatch = Some("offline".to_owned());
        let expected_err =
            RuntimeError::Worker(WorkerError::DispatchRejected("offline".to_owned()));
        assert_eq!(before.tick(), Err(expected_err));
        assert_eq!(before.view().job(j1).map(JobRecord::phase), Some(JobPhase::Submitted));

        let mut recovered = Coordinator::recover(
            before.store().clone(),
            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
            MockWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            before.contexts().clone(),
        )
        .ok()?;

        // Recovered coordinator marks unowned Submitted job InDoubt, retries, and completes.
        let marked = recovered.mark_in_doubt(j1).ok()?;
        assert!(matches!(marked.payload(), Fact::JobInDoubt { job, .. } if *job == j1));
        assert_eq!(recovered.view().job(j1).map(JobRecord::phase), Some(JobPhase::InDoubt));

        let evidence = RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<9>());
        recovered.worker_mut().reports.push_back(WorkerReport::RetryEvidence { job: j1, evidence });
        let evidence_id = match recovered.tick().ok()? {
            TickOutcome::Progressed(acc) => acc.id(),
            _ => return None,
        };
        assert!(recovered.retry_job(j1, evidence_id).is_ok());

        let j2 = JobId::const_new::<2>();
        assert_eq!(recovered.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        recovered.worker_mut().reports.push_back(WorkerReport::Started { job: j2 });
        recovered.worker_mut().reports.push_back(WorkerReport::Succeeded {
            job: j2,
            outcome: tag,
            context_delta: vec!["recovered".to_owned()],
            expansion: None,
        });
        assert_eq!(recovered.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(recovered.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(recovered.tick().map(|o| o.kind()), Ok(TickKind::Completed));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn refuses_premature_worker_failed_on_created_job() {
    let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok();
    let checked = wf.map(|wf| {
        let mut coord = make_coordinator(2);
        let tag = GuardTag::const_new::<1>();
        let j1 = JobId::const_new::<1>();
        assert!(
            coord.start_session(SessionId::const_new::<1>(), wf, Context::empty(), tag).is_ok()
        );

        // CreateJob(1) only; job 1 has never been submitted or dispatched to a worker.
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.view().job(j1).map(JobRecord::phase), Some(JobPhase::Created));

        for reason in [FailureKind::CapabilityError, FailureKind::Cancelled] {
            coord.worker_mut().reports.push_back(WorkerReport::Failed { job: j1, reason });
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));
            assert_eq!(coord.view().job(j1).map(JobRecord::phase), Some(JobPhase::Created));
        }

        // Undispatched job can still submit, execute, and complete cleanly.
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
        coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
            job: j1,
            outcome: tag,
            context_delta: vec!["ok".to_owned()],
            expansion: None,
        });
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Completed));
    });
    assert_eq!(checked, Some(()));
}

#[test]
fn capacity_exceeded_surfaces_terminal_error_and_retains_pending_report() {
    let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok();
    let checked = wf.map(|wf| {
        // Capacity of 4 accepted events: StartSession, CreateJob, SubmitJob, MarkRunning.
        let mut coord = Coordinator {
            persisted: super::super::PersistedState::with_max_events(
                InMemoryEventLogStore::new(),
                symbiote_event_log::EventCapacity::const_new::<4>(),
            ),
            catalog: InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
            worker: MockWorker::default(),
            env: DeterministicEnv::new(),
            policy: SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
            contexts: ContextStore::<String>::new(),
            context_sink: super::super::NoopContextSink,
            artifacts: crate::InMemoryArtifactStore::new(),
            pending_reports: VecDeque::new(),
            pending_dispatch_failure: None,
            job_watches: crate::job_watch::JobWatches::new(),
            cancel_terminal_deadlines: BTreeMap::new(),
            session_binding: None,
            session_initial_context_id: None,
            run_salt: None,
            worker_sync: crate::job_watch::WorkerSync::Done,
            worker_was_bound: false,
            persisted_report_metadata: BTreeMap::new(),
            persisted_reports: BTreeMap::new(),
            stored_refusals: BTreeMap::new(),
            spare_report_event_id: None,
        };
        let tag = GuardTag::const_new::<1>();
        let j1 = JobId::const_new::<1>();
        assert!(
            coord.start_session(SessionId::const_new::<1>(), wf, Context::empty(), tag).is_ok()
        );
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.view().event_log().len(), 4);
        assert_eq!(coord.view().job(j1).map(JobRecord::phase), Some(JobPhase::Running));

        // Event #5 hits EventLog capacity before allocating EventId or persisting a rejection:
        // must surface EventLogCapacityExceeded and retain pending_report cleanly.
        let contexts_before = coord.contexts().len();
        coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
            job: j1,
            outcome: tag,
            context_delta: vec!["done".to_owned()],
            expansion: None,
        });
        assert_eq!(coord.tick(), Err(RuntimeError::EventLogCapacityExceeded));
        assert!(coord.pending_reports.front().is_some());
        assert_eq!(coord.view().job(j1).map(JobRecord::phase), Some(JobPhase::Running));
        assert_eq!(coord.store().rejected_reasons(), []);
        assert!(coord.view().event_log().rejected().is_empty());
        assert_eq!(coord.contexts().len(), contexts_before);

        // Subsequent ticks and direct coordinator commands fail closed without burning EventIds.
        assert_eq!(coord.tick(), Err(RuntimeError::EventLogCapacityExceeded));
        assert_eq!(coord.request_cancel(j1), Err(RuntimeError::EventLogCapacityExceeded));
        assert_eq!(coord.mark_in_doubt(j1), Err(RuntimeError::EventLogCapacityExceeded));
        assert_eq!(
            coord.record_retry_evidence(
                j1,
                RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<1>()),
            ),
            Err(RuntimeError::EventLogCapacityExceeded)
        );
        if let Ok(eid) = EventId::try_new(1, 1) {
            assert_eq!(coord.retry_job(j1, eid), Err(RuntimeError::EventLogCapacityExceeded));
        }
        assert!(coord.pending_reports.front().is_some());
        assert_eq!(coord.store().rejected_reasons(), []);
        assert!(coord.view().event_log().rejected().is_empty());
        assert_eq!(coord.contexts().len(), contexts_before);
    });
    assert_eq!(checked, Some(()));
}

#[derive(Debug)]
struct SharedOrderStore {
    inner: InMemoryEventLogStore,
    events: std::rc::Rc<std::cell::RefCell<Vec<String>>>,
}

impl EventLogStore for SharedOrderStore {
    fn load_snapshot(&self) -> Result<EventLogSnapshot, StoreError> {
        self.inner.load_snapshot()
    }
    fn persist_accepted(
        &mut self,
        event: &symbiote_event_log::Accepted<Fact>,
    ) -> Result<(), StoreError> {
        self.persist_accepted_with_metadata(event, &crate::AcceptedReportMetadata::default())
    }
    fn persist_accepted_with_metadata(
        &mut self,
        event: &symbiote_event_log::Accepted<Fact>,
        metadata: &crate::AcceptedReportMetadata,
    ) -> Result<(), StoreError> {
        let label = match event.payload() {
            Fact::SessionStarted { initial_context_id, .. } => {
                format!("fact:start:{initial_context_id}")
            }
            Fact::JobSucceeded { output_context_id, .. } => {
                format!("fact:succ:{output_context_id}")
            }
            _ => "fact:other".to_owned(),
        };
        self.events.borrow_mut().push(label);
        self.inner.persist_accepted_with_metadata(event, metadata)
    }
    fn accepted_report_metadata(&self, event_id: EventId) -> Option<crate::AcceptedReportMetadata> {
        self.inner.accepted_report_metadata(event_id)
    }
    fn persist_rejected(&mut self, id: EventId, reason: &str) -> Result<(), StoreError> {
        self.inner.persist_rejected(id, reason)
    }
    fn persist_rejected_with_cursor(
        &mut self,
        id: EventId,
        reason: &str,
        cursor: Option<(JobId, crate::JobReportCursor)>,
    ) -> Result<(), StoreError> {
        self.inner.persist_rejected_with_cursor(id, reason, cursor)
    }
    fn persist_job_report_cursor(
        &mut self,
        job: JobId,
        cursor: crate::JobReportCursor,
    ) -> Result<(), StoreError> {
        self.inner.persist_job_report_cursor(job, cursor)
    }
    fn job_report_cursors(&self) -> std::collections::BTreeMap<JobId, crate::JobReportCursor> {
        self.inner.job_report_cursors()
    }
}

#[derive(Debug)]
struct RecordingContextSink {
    events: std::rc::Rc<std::cell::RefCell<Vec<String>>>,
    fail_next: bool,
    persisted: Vec<(symbiote_context::ContextId, Context<String>)>,
}

impl super::super::ContextStoreSink<String> for RecordingContextSink {
    fn persist_context(
        &mut self,
        id: symbiote_context::ContextId,
        context: &Context<String>,
    ) -> Result<(), StoreError> {
        if self.fail_next {
            self.fail_next = false;
            return Err(StoreError::Io {
                op: crate::StoreIoOp::WriteFile,
                kind: crate::StoreIoErrorKind::StorageFull,
            });
        }
        self.events.borrow_mut().push(format!("ctx:{id}"));
        self.persisted.push((id, context.clone()));
        Ok(())
    }
}

#[test]
fn context_sink_persists_before_referencing_fact_and_rolls_back_on_error() {
    use std::cell::RefCell;
    use std::rc::Rc;

    let checked = (|| -> Option<()> {
        let order = Rc::new(RefCell::new(Vec::new()));
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let tag = GuardTag::const_new::<1>();
        let init_ctx = Context::try_new(vec!["goal".to_owned()]).ok()?;

        let mut coord = Coordinator::with_context_sink(
            SharedOrderStore { inner: InMemoryEventLogStore::new(), events: Rc::clone(&order) },
            InMemoryPatternCatalog::new(),
            MockWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
            ContextStore::<String>::new(),
            RecordingContextSink {
                events: Rc::clone(&order),
                fail_next: true,
                persisted: Vec::new(),
            },
        );

        // Failing context sink aborts start_session before mutating contexts or event log.
        assert_eq!(
            coord.start_session(SessionId::const_new::<1>(), wf.clone(), init_ctx.clone(), tag,),
            Err(RuntimeError::Store(StoreError::Io {
                op: crate::StoreIoOp::WriteFile,
                kind: crate::StoreIoErrorKind::StorageFull,
            }))
        );
        assert!(coord.contexts().is_empty());
        assert!(coord.view().event_log().is_empty());

        // Retrying succeeds and persists ctx:1 strictly before fact:start:1.
        assert!(coord.start_session(SessionId::const_new::<1>(), wf, init_ctx, tag).is_ok());
        assert_eq!(coord.context_sink().persisted.len(), 1);
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        let j1 = JobId::const_new::<1>();
        coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
        coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
            job: j1,
            outcome: tag,
            context_delta: vec!["done".to_owned()],
            expansion: None,
        });
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        coord.context_sink.fail_next = true;
        assert_eq!(
            coord.tick(),
            Err(RuntimeError::Store(StoreError::Io {
                op: crate::StoreIoOp::WriteFile,
                kind: crate::StoreIoErrorKind::StorageFull,
            }))
        );
        assert!(coord.pending_reports.front().is_some());
        assert_eq!(coord.contexts().len(), 1);
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

        let recorded = order.borrow().clone();
        let ctx1 = recorded.iter().position(|s| s == "ctx:1")?;
        let start1 = recorded.iter().position(|s| s == "fact:start:1")?;
        let ctx2 = recorded.iter().position(|s| s == "ctx:2")?;
        let succ2 = recorded.iter().position(|s| s == "fact:succ:2")?;
        assert!(ctx1 < start1);
        assert!(ctx2 < succ2);

        // Recover with an explicit context sink works cleanly.
        let recovered = Coordinator::recover_with_context_sink(
            coord.store().inner.clone(),
            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
            MockWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
            coord.contexts().clone(),
            RecordingContextSink {
                events: Rc::clone(&order),
                fail_next: false,
                persisted: Vec::new(),
            },
        )
        .ok()?;
        assert_eq!(recovered.context_sink().persisted.len(), 0);
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn truncates_oversized_late_notification_detail_on_utf8_boundary_without_wedging() {
    let checked = (|| -> Option<()> {
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let tag = GuardTag::const_new::<1>();
        let j1 = JobId::const_new::<1>();

        let mut coord = Coordinator::new(
            InMemoryEventLogStore::new(),
            InMemoryPatternCatalog::new(),
            MockWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
            ContextStore::<String>::new(),
        );
        coord.start_session(SessionId::const_new::<1>(), wf, Context::empty(), tag).ok()?;
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
        coord
            .worker_mut()
            .reports
            .push_back(WorkerReport::Failed { job: j1, reason: FailureKind::TimedOut });
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

        // 5 MiB multi-byte UTF-8 detail (exceeding MAX_EVENT_LOG_LINE_BYTES) is truncated
        // cleanly on a UTF-8 char boundary and persists without wedging pending_report.
        let mut huge_detail = "a".repeat(super::super::MAX_LATE_NOTIFICATION_DETAIL_BYTES - 1);
        huge_detail.push('\u{1F680}');
        huge_detail.push_str(&"b".repeat(5 * 1024 * 1024));
        coord
            .worker_mut()
            .reports
            .push_back(WorkerReport::LateNotification { job: j1, detail: huge_detail });
        let outcome = coord.tick().ok()?;
        assert!(coord.pending_reports.is_empty());
        match outcome {
            TickOutcome::Progressed(accepted) => match accepted.payload() {
                Fact::LateNotificationRecorded { detail, .. } => {
                    assert_eq!(detail.len(), super::super::MAX_LATE_NOTIFICATION_DETAIL_BYTES - 1);
                }
                _ => return None,
            },
            _ => return None,
        }
        // Next tick proceeds cleanly instead of wedging.
        assert_eq!(coord.tick(), Ok(TickOutcome::Idle));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

fn make_capped_mock_coordinator(
    max_events: symbiote_event_log::EventCapacity,
) -> Coordinator<
    String,
    InMemoryEventLogStore,
    InMemoryPatternCatalog<CapabilityId, GuardTag>,
    MockWorker,
    DeterministicEnv,
> {
    Coordinator {
        persisted: super::super::PersistedState::with_max_events(
            InMemoryEventLogStore::new(),
            max_events,
        ),
        catalog: InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
        worker: MockWorker::default(),
        env: DeterministicEnv::new(),
        policy: SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
        contexts: ContextStore::<String>::new(),
        context_sink: super::super::NoopContextSink,
        artifacts: crate::InMemoryArtifactStore::new(),
        pending_reports: VecDeque::new(),
        pending_dispatch_failure: None,
        job_watches: crate::job_watch::JobWatches::new(),
        cancel_terminal_deadlines: BTreeMap::new(),
        session_binding: None,
        session_initial_context_id: None,
        run_salt: None,
        worker_sync: crate::job_watch::WorkerSync::Done,
        worker_was_bound: false,
        persisted_report_metadata: BTreeMap::new(),
        persisted_reports: BTreeMap::new(),
        stored_refusals: BTreeMap::new(),
        spare_report_event_id: None,
    }
}

#[test]
fn capacity_prechecks_prevent_context_and_id_mutations_across_entry_points() {
    use crate::env::RuntimeEnv as _;

    let checked = (|| -> Option<()> {
        let tag = GuardTag::const_new::<1>();
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let init_ctx = Context::try_new(vec!["goal".to_owned()]).ok()?;
        let cap1 = symbiote_event_log::EventCapacity::const_new::<1>();

        // 1. start_session on an already-full capacity-1 coordinator leaves contexts untouched.
        let mut full_coord = make_capped_mock_coordinator(cap1);
        full_coord
            .start_session(SessionId::const_new::<1>(), wf.clone(), init_ctx.clone(), tag)
            .ok()?;
        assert_eq!(
            full_coord.start_session(
                SessionId::const_new::<1>(),
                wf.clone(),
                init_ctx.clone(),
                tag,
            ),
            Err(RuntimeError::EventLogCapacityExceeded)
        );
        assert_eq!(full_coord.contexts().len(), 1);

        // 2. CreateJob and retry_job at capacity 1 do not advance env.next_job_id().
        let mut atomic_coord = make_capped_mock_coordinator(cap1);
        atomic_coord
            .start_session(SessionId::const_new::<2>(), wf.clone(), init_ctx.clone(), tag)
            .ok()?;
        assert_eq!(atomic_coord.tick(), Err(RuntimeError::EventLogCapacityExceeded));
        assert_eq!(
            atomic_coord.retry_job(JobId::const_new::<1>(), EventId::try_new(1, 1).ok()?),
            Err(RuntimeError::EventLogCapacityExceeded)
        );
        assert_eq!(atomic_coord.env.next_job_id(), Ok(JobId::const_new::<1>()));

        // 3. EnterComposite at capacity 1 does not intern contexts or advance next_scope_id().
        let comp_wf = composite_step(wf).ok()?;
        let mut comp_coord = make_capped_mock_coordinator(cap1);
        comp_coord.start_session(SessionId::const_new::<3>(), comp_wf, init_ctx, tag).ok()?;
        assert_eq!(comp_coord.tick(), Err(RuntimeError::EventLogCapacityExceeded));
        assert_eq!(comp_coord.contexts().len(), 1);
        assert_eq!(comp_coord.env.next_scope_id(), Ok(ScopeInstanceId::const_new::<2>()));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn direct_commands_reject_ahead_of_unflushed_pending_dispatch_failure() {
    let checked = (|| -> Option<()> {
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let tag = GuardTag::const_new::<1>();
        let j1 = JobId::const_new::<1>();

        // Capacity 4: StartSession (1), CreateJob (2), SubmitJob (3), plus 1 final slot
        // reserved for flushing JobFailed(CapabilityError) on the next tick.
        let mut coord = Coordinator {
            persisted: super::super::PersistedState::with_max_events(
                InMemoryEventLogStore::new(),
                symbiote_event_log::EventCapacity::const_new::<4>(),
            ),
            catalog: InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
            worker: MockWorker {
                reject_dispatch: Some("worker offline".to_owned()),
                ..MockWorker::default()
            },
            env: DeterministicEnv::new(),
            policy: SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
            contexts: ContextStore::<String>::new(),
            context_sink: super::super::NoopContextSink,
            artifacts: crate::InMemoryArtifactStore::new(),
            pending_reports: VecDeque::new(),
            pending_dispatch_failure: None,
            job_watches: crate::job_watch::JobWatches::new(),
            cancel_terminal_deadlines: BTreeMap::new(),
            session_binding: None,
            session_initial_context_id: None,
            run_salt: None,
            worker_sync: crate::job_watch::WorkerSync::Done,
            worker_was_bound: false,
            persisted_report_metadata: BTreeMap::new(),
            persisted_reports: BTreeMap::new(),
            stored_refusals: BTreeMap::new(),
            spare_report_event_id: None,
        };
        coord.start_session(SessionId::const_new::<1>(), wf, Context::empty(), tag).ok()?;
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(
            coord.tick(),
            Err(RuntimeError::Worker(WorkerError::DispatchRejected("worker offline".to_owned())))
        );
        assert_eq!(coord.pending_dispatch_failure, Some(j1));
        assert_eq!(coord.view().event_log().len(), 3);

        // Direct commands fail closed without consuming the last slot or sending cancel.
        let wf_again = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        assert_eq!(
            coord.start_session(
                SessionId::const_new::<2>(),
                wf_again,
                Context::try_new(vec!["blocked".to_owned()]).ok()?,
                tag,
            ),
            Err(RuntimeError::PendingDispatchFailure(j1))
        );
        assert_eq!(coord.contexts().len(), 1);
        assert_eq!(coord.request_cancel(j1), Err(RuntimeError::PendingDispatchFailure(j1)));
        assert_eq!(coord.worker().cancelled.len(), 0);
        assert_eq!(coord.mark_in_doubt(j1), Err(RuntimeError::PendingDispatchFailure(j1)));
        assert_eq!(
            coord.retry_job(j1, EventId::try_new(1, 1).ok()?),
            Err(RuntimeError::PendingDispatchFailure(j1))
        );
        assert_eq!(coord.view().event_log().len(), 3);

        // Next tick cleanly flushes CapabilityError into the final event slot.
        let flushed = coord.tick().ok()?;
        assert_eq!(flushed.kind(), TickKind::Progressed);
        assert_eq!(coord.pending_dispatch_failure, None);
        assert_eq!(coord.view().job(j1).map(JobRecord::phase), Some(JobPhase::Failed));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn schedule_or_diagnose_requires_all_scopes_drained_before_completed() {
    let p1 = PlaceId::const_new::<1>();
    let p2 = PlaceId::const_new::<2>();
    let p3 = PlaceId::const_new::<3>();
    let p4 = PlaceId::const_new::<4>();
    let t1 = Transition::try_atomic(
        TransitionId::const_new::<1>(),
        vec![InputPort::dependency(p1, None)],
        vec![p2, p3],
        CapabilityId::const_new::<1>(),
    )
    .ok();
    let t2 = Transition::try_atomic(
        TransitionId::const_new::<2>(),
        vec![InputPort::dependency(p3, None)],
        vec![p4],
        CapabilityId::const_new::<2>(),
    )
    .ok();
    let wf = t1
        .zip(t2)
        .and_then(|(a, b)| PetriNet::try_new(vec![p1, p2, p3, p4], vec![a, b]).ok())
        .and_then(|net| WorkflowNet::try_new(net, p1, p2, vec![p4]).ok());
    let checked = wf.map(|wf| {
        let tag = GuardTag::const_new::<1>();
        let mut coord = make_coordinator(2);
        assert!(
            coord.start_session(SessionId::const_new::<1>(), wf, Context::empty(), tag).is_ok()
        );
        // Run T1 so root exit (p2) has a token while Terminal side-branch T2 (p3 -> p4) is still ready.
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        let j1 = JobId::const_new::<1>();
        coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
        coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
            job: j1,
            outcome: tag,
            context_delta: Vec::new(),
            expansion: None,
        });
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

        assert!(coord.view().is_root_exited());
        assert!(!coord.view().is_all_scopes_drained());
        // Explicit drain gate must return Idle rather than premature Completed.
        assert_eq!(coord.schedule_or_diagnose(), Ok(TickOutcome::Idle));

        // Drain side-branch T2; now schedule_or_diagnose returns Completed.
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        let j2 = JobId::const_new::<2>();
        coord.worker_mut().reports.push_back(WorkerReport::Started { job: j2 });
        coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
            job: j2,
            outcome: tag,
            context_delta: Vec::new(),
            expansion: None,
        });
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert!(coord.view().is_all_scopes_drained());
        assert!(matches!(coord.schedule_or_diagnose(), Ok(TickOutcome::Completed(_))));
    });
    assert_eq!(checked, Some(()));
}

fn seed_state_before_max_revision(
    wf: WorkflowNet<CapabilityId, GuardTag>,
    exp: &WorkflowNet<CapabilityId, GuardTag>,
    ctx_id: symbiote_context::ContextId,
    tag: GuardTag,
) -> Option<symbiote_kernel::ExecutionState> {
    let mut state = symbiote_kernel::ExecutionState::new();
    let mut seq = 0u64;
    let mut step = |st: &mut symbiote_kernel::ExecutionState, cmd: symbiote_kernel::Command| {
        seq += 1;
        let eid = EventId::try_new(1, seq).ok()?;
        st.apply(symbiote_event_log::Proposal::new(eid, cmd)).ok()
    };
    let j1 = JobId::const_new::<1>();
    let rev_before_max = symbiote_kernel::RevisionId::const_new::<9_223_372_036_854_775_806>();
    drop(step(
        &mut state,
        symbiote_kernel::Command::StartSession {
            session: SessionId::const_new::<1>(),
            workflow: wf,
            initial_context_id: ctx_id,
            entry_outcome: tag,
            run_salt: None,
        },
    )?);
    drop(step(
        &mut state,
        symbiote_kernel::Command::CreateJob {
            scope: ROOT_SCOPE_ID,
            job: j1,
            transition: TransitionId::const_new::<1>(),
            selected_indices: vec![0],
        },
    )?);
    drop(step(
        &mut state,
        symbiote_kernel::Command::SubmitJob {
            job: j1,
            deadline_epoch_ms: None,
            producer_descriptor_id: None,
        },
    )?);
    drop(step(&mut state, symbiote_kernel::Command::MarkRunning { job: j1 })?);
    let succ1 = step(
        &mut state,
        symbiote_kernel::Command::ReportSuccess {
            job: j1,
            outcome: tag,
            output_context_id: ctx_id,
            proposed_expansion: Some(exp.clone()),
        },
    )?
    .id();
    drop(step(
        &mut state,
        symbiote_kernel::Command::AdmitSplice {
            scope: ROOT_SCOPE_ID,
            source_result_event: succ1,
            new_revision: rev_before_max,
        },
    )?);
    let next_tid = state.view().ready_atomic_transitions()[0].transition;
    let j2 = JobId::const_new::<2>();
    drop(step(
        &mut state,
        symbiote_kernel::Command::CreateJob {
            scope: ROOT_SCOPE_ID,
            job: j2,
            transition: next_tid,
            selected_indices: vec![0],
        },
    )?);
    drop(step(
        &mut state,
        symbiote_kernel::Command::SubmitJob {
            job: j2,
            deadline_epoch_ms: None,
            producer_descriptor_id: None,
        },
    )?);
    drop(step(&mut state, symbiote_kernel::Command::MarkRunning { job: j2 })?);
    drop(step(
        &mut state,
        symbiote_kernel::Command::ReportSuccess {
            job: j2,
            outcome: tag,
            output_context_id: ctx_id,
            proposed_expansion: Some(exp.clone()),
        },
    )?);
    Some(state)
}

#[test]
fn admit_splice_at_revision_max_retries_after_transient_store_error() {
    let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok();
    let exp = sequence(vec![CapabilityId::const_new::<2>()]).ok();
    let checked = wf.zip(exp).and_then(|(wf, exp)| {
        let tag = GuardTag::const_new::<1>();
        let rev_before_max = symbiote_kernel::RevisionId::const_new::<9_223_372_036_854_775_806>();
        let mut contexts = ContextStore::<String>::new();
        let ctx_id = contexts.intern(Context::empty()).ok()?;
        let seed_state = seed_state_before_max_revision(wf, &exp, ctx_id, tag)?;

        let mut store = FailingStore::new(false, false, false);
        for acc in seed_state.event_log().accepted() {
            store.persist_accepted(acc).ok()?;
        }
        store.fail_accept = true;
        let mut coord = Coordinator::recover(
            store,
            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
            MockWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
            contexts,
        )
        .ok()?;

        // Transient store failure during AdmitSplice at RevisionId::MAX must not burn RevisionId::MAX.
        assert!(matches!(coord.tick(), Err(RuntimeError::Store(_))));
        assert_eq!(coord.view().highest_revision(), rev_before_max);
        assert_eq!(coord.view().pending_expansions().len(), 1);

        // Clearing store failure lets retry admit RevisionId::MAX cleanly.
        coord.store_mut().fail_accept = false;
        let admitted = coord.tick();
        assert!(matches!(
            admitted,
            Ok(TickOutcome::Progressed(ref acc))
                if matches!(
                    acc.payload(),
                    Fact::SpliceAdmitted {
                        new_revision,
                        ..
                    } if *new_revision == symbiote_kernel::RevisionId::MAX
                )
        ));
        assert_eq!(coord.view().highest_revision(), symbiote_kernel::RevisionId::MAX);

        // Next expansion at RevisionId::MAX cleanly emits RevisionSpaceExhausted.
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        let j3 = JobId::const_new::<3>();
        coord.worker_mut().reports.push_back(WorkerReport::Started { job: j3 });
        coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
            job: j3,
            outcome: tag,
            context_delta: Vec::new(),
            expansion: Some(ExpansionProposal::Inline(exp)),
        });
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        let rejected = coord.tick();
        assert!(matches!(
            rejected,
            Ok(TickOutcome::Progressed(ref acc))
                if matches!(
                    acc.payload(),
                    Fact::SpliceRejected {
                        reason: symbiote_kernel::SpliceRejectionReason::RevisionSpaceExhausted,
                        ..
                    }
                )
        ));
        Some(())
    });
    assert_eq!(checked, Some(()));
}

#[test]
fn recover_rejects_forged_zero_port_composite_entry_context() {
    let p1 = PlaceId::const_new::<1>();
    let p2 = PlaceId::const_new::<2>();
    let child = Transition::try_atomic(
        TransitionId::const_new::<1>(),
        vec![InputPort::dependency(p1, None)],
        vec![p2],
        CapabilityId::const_new::<10>(),
    )
    .ok()
    .and_then(|tr| PetriNet::try_new(vec![p1, p2], vec![tr]).ok())
    .and_then(|net| WorkflowNet::try_new(net, p1, p2, Vec::new()).ok());
    let wf = child.and_then(|child_wf| {
        Transition::try_composite(
            TransitionId::const_new::<1>(),
            vec![InputPort::control(p1, None)],
            vec![p2],
            child_wf,
        )
        .ok()
        .and_then(|tr| PetriNet::try_new(vec![p1, p2], vec![tr]).ok())
        .and_then(|net| WorkflowNet::try_new(net, p1, p2, Vec::new()).ok())
    });
    let mut contexts = ContextStore::<String>::new();
    let seed =
        Context::try_new(vec!["unrelated".to_owned()]).ok().and_then(|c| contexts.intern(c).ok());
    let empty = contexts.intern(Context::empty()).ok();
    let checked = wf.zip(seed.zip(empty)).and_then(|(wf, (seed_id, empty_id))| {
        let mut forged = symbiote_kernel::ExecutionState::new();
        for (seq, cmd) in [
            (
                1,
                symbiote_kernel::Command::StartSession {
                    session: SessionId::const_new::<1>(),
                    workflow: wf,
                    initial_context_id: seed_id,
                    entry_outcome: GuardTag::const_new::<1>(),
                    run_salt: None,
                },
            ),
            (
                2,
                symbiote_kernel::Command::EnterComposite {
                    parent_scope: ROOT_SCOPE_ID,
                    child_scope: ScopeInstanceId::const_new::<2>(),
                    transition: TransitionId::const_new::<1>(),
                    selected_indices: vec![0],
                    entry_context_id: seed_id,
                },
            ),
        ] {
            drop(
                forged
                    .apply(symbiote_event_log::Proposal::new(EventId::try_new(1, seq).ok()?, cmd))
                    .ok()?,
            );
        }
        let mut store = InMemoryEventLogStore::new();
        for acc in forged.event_log().accepted() {
            store.persist_accepted(acc).ok()?;
        }
        let recovered = Coordinator::recover(
            store,
            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
            MockWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
            contexts,
        );
        assert_eq!(
            recovered.err(),
            Some(RuntimeError::Kernel(KernelError::CompositeEntryContextMismatch {
                expected: Some(empty_id),
                supplied: seed_id,
            }))
        );
        Some(())
    });
    assert_eq!(checked, Some(()));
}

#[derive(Debug, Default, Clone)]
struct DurableMockWorker {
    claims_nothing: bool,
    session: WorkerSessionSlot,
    in_flight: BTreeSet<JobId>,
    reports: VecDeque<WorkerReport<String>>,
    unacked: Option<WorkerReport<String>>,
    acked: Vec<JobId>,
    cancelled: Vec<JobId>,
}

impl WorkerPort<String> for DurableMockWorker {
    fn dispatch(&mut self, job: DispatchedJob<String>) -> Result<(), WorkerError> {
        let _ = self.in_flight.insert(job.job_id);
        Ok(())
    }

    fn send_cancel(&mut self, job: JobId, _signal: crate::CancelSignal) {
        self.cancelled.push(job);
    }

    fn producer_provenance(&self, _job: &DispatchedJob<String>) -> crate::ProducerProvenance {
        crate::ProducerProvenance::Synthetic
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
        if matches!(next, WorkerReport::Succeeded { .. } | WorkerReport::Failed { .. }) {
            let _ = self.in_flight.remove(&next.job_id());
        }
        self.unacked = Some(next.clone());
        Some(next)
    }

    fn acknowledge_report(&mut self, job: JobId) {
        if self.unacked.as_ref().is_some_and(|r| r.job_id() == job) {
            self.unacked = None;
            self.acked.push(job);
        }
    }

    fn unacknowledged_report(&self) -> Option<WorkerReport<String>> {
        self.unacked.clone()
    }

    fn job_ownership(&self, job: JobId) -> WorkerJobOwnership {
        if self.claims_nothing {
            return WorkerJobOwnership::Unknown;
        }
        if self.unacked.as_ref().is_some_and(|r| r.job_id() == job)
            || self.in_flight.contains(&job)
            || self.reports.iter().any(|r| r.job_id() == job)
        {
            WorkerJobOwnership::Owned
        } else {
            WorkerJobOwnership::Unknown
        }
    }

    impl_unit_retaining_worker_tail!(String);

    fn session_binding(&self) -> Option<SessionBinding> {
        self.session.binding()
    }

    fn bind_session(&mut self, binding: SessionBinding) -> Result<(), WorkerSessionError> {
        self.session.bind_or_verify(binding).map_err(WorkerSessionError::AlreadyBound)
    }
}

#[test]
fn crash_after_failed_terminal_report_persist_redelivers_from_durable_worker() {
    let checked = (|| -> Option<()> {
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let tag = GuardTag::const_new::<1>();
        let j1 = JobId::const_new::<1>();

        let mut before = Coordinator::new(
            FailingStore::new(false, false, false),
            InMemoryPatternCatalog::new(),
            DurableMockWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            ContextStore::new(),
        );
        before.start_session(SessionId::const_new::<1>(), wf, Context::empty(), tag).ok()?;
        // CreateJob(1), SubmitJob(1).
        assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

        // Deliver Started, then a refused premature report, then fail persist on Succeeded.
        before.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
        before.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
        before.worker_mut().reports.push_back(WorkerReport::Succeeded {
            job: j1,
            outcome: tag,
            context_delta: vec!["ok".to_owned()],
            expansion: None,
        });
        assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));
        assert_eq!(before.worker().acked, vec![j1, j1]);

        // Fail persist_accepted on JobSucceeded: worker MUST NOT be acknowledged.
        before.store_mut().fail_accept = true;
        assert!(matches!(before.tick(), Err(RuntimeError::Store(_))));
        assert_eq!(before.view().job(j1).map(JobRecord::phase), Some(JobPhase::Running));
        assert!(before.worker().unacked.is_some());
        assert_eq!(before.worker().acked.len(), 2);

        // Crash and recover with the same worker while store is healthy again.
        let mut durable_store = before.store().inner.clone();
        let _ = &mut durable_store;
        let durable_worker = before.worker().clone();
        let durable_contexts = before.contexts().clone();
        drop(before);

        let mut after = Coordinator::recover(
            durable_store,
            InMemoryPatternCatalog::new(),
            durable_worker,
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            durable_contexts,
        )
        .ok()?;
        assert_eq!(after.worker().job_ownership(j1), WorkerJobOwnership::Owned);
        assert_eq!(after.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(after.worker().unacked, None);
        assert_eq!(after.worker().acked.len(), 3);
        assert_eq!(after.tick().map(|o| o.kind()), Ok(TickKind::Completed));
        assert!(after.view().is_root_exited());
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn recovered_coordinator_preserves_owned_running_job_and_marks_unowned_job_in_doubt() {
    let checked = (|| -> Option<()> {
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let tag = GuardTag::const_new::<1>();
        let j1 = JobId::const_new::<1>();

        let mut before = Coordinator::new(
            FailingStore::new(false, false, false),
            InMemoryPatternCatalog::new(),
            DurableMockWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            ContextStore::new(),
        );
        before.start_session(SessionId::const_new::<1>(), wf, Context::empty(), tag).ok()?;
        assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        before.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
        assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

        // 1. Recover with worker still owning j1 in flight -> stays Blocked, not InDoubt.
        let mut owned_after = Coordinator::recover(
            before.store().inner.clone(),
            InMemoryPatternCatalog::new(),
            before.worker().clone(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            before.contexts().clone(),
        )
        .ok()?;
        assert_eq!(owned_after.tick().map(|o| o.kind()), Ok(TickKind::Blocked));
        assert_eq!(owned_after.view().job(j1).map(JobRecord::phase), Some(JobPhase::Running));

        // 2. Recover with fresh empty worker (WorkerJobOwnership::Unknown) and transient
        //    store fault during MarkInDoubt -> retries and transitions Running -> InDoubt.
        let mut flaky_store = FailingStore::new(false, true, false);
        flaky_store.inner = before.store().inner.clone();
        let mut orphan_after = Coordinator::recover(
            flaky_store,
            InMemoryPatternCatalog::new(),
            MockWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            before.contexts().clone(),
        )
        .ok()?;
        assert!(matches!(orphan_after.tick(), Err(RuntimeError::Store(_))));
        assert_eq!(orphan_after.view().job(j1).map(JobRecord::phase), Some(JobPhase::Running));

        orphan_after.store_mut().fail_accept = false;
        let marked = orphan_after.tick().ok()?;
        assert!(matches!(
            marked,
            TickOutcome::Progressed(ref acc)
                if matches!(acc.payload(), Fact::JobInDoubt { job, .. } if *job == j1)
        ));
        assert_eq!(orphan_after.view().job(j1).map(JobRecord::phase), Some(JobPhase::InDoubt));
        assert_eq!(orphan_after.tick().map(|o| o.kind()), Ok(TickKind::Blocked));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn recovered_coordinator_reconciles_unowned_cancel_observed_to_cancelled_without_in_doubt() {
    let checked = (|| -> Option<()> {
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let tag = GuardTag::const_new::<1>();
        let j1 = JobId::const_new::<1>();

        let mut before = Coordinator::new(
            FailingStore::new(false, false, false),
            InMemoryPatternCatalog::new(),
            DurableMockWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            ContextStore::new(),
        );
        before.start_session(SessionId::const_new::<1>(), wf, Context::empty(), tag).ok()?;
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

        // 1. Recover with worker still owning j1 -> stays Blocked in CancelObserved until
        //    worker delivers its own terminal failure report (e.g. TimedOut).
        let mut owned_after = Coordinator::recover(
            before.store().inner.clone(),
            InMemoryPatternCatalog::new(),
            before.worker().clone(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            before.contexts().clone(),
        )
        .ok()?;
        assert_eq!(owned_after.tick().map(|o| o.kind()), Ok(TickKind::Blocked));
        assert_eq!(
            owned_after.view().job(j1).map(JobRecord::phase),
            Some(JobPhase::CancelObserved)
        );
        owned_after
            .worker_mut()
            .reports
            .push_back(WorkerReport::Failed { job: j1, reason: FailureKind::TimedOut });
        let timed_out = owned_after.tick().ok()?;
        assert!(matches!(
            timed_out,
            TickOutcome::Progressed(ref acc)
                if matches!(
                    acc.payload(),
                    Fact::JobFailed { job, reason: FailureKind::TimedOut, .. } if *job == j1
                )
        ));
        assert_eq!(owned_after.view().admission_count(), 0);

        // 2. Recover with fresh empty worker (WorkerJobOwnership::Unknown) and transient
        //    store fault -> retries cleanly and emits Fact::JobCancelled directly without
        //    ever entering InDoubt or violating ObservedCancellationForbidsSuccess.
        let mut flaky_store = FailingStore::new(false, true, false);
        flaky_store.inner = before.store().inner.clone();
        let mut orphan_after = Coordinator::recover(
            flaky_store,
            InMemoryPatternCatalog::new(),
            MockWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            before.contexts().clone(),
        )
        .ok()?;
        assert!(matches!(orphan_after.tick(), Err(RuntimeError::Store(_))));
        assert_eq!(
            orphan_after.view().job(j1).map(JobRecord::phase),
            Some(JobPhase::CancelObserved)
        );

        orphan_after.store_mut().fail_accept = false;
        let cancelled = orphan_after.tick().ok()?;
        assert!(matches!(
            cancelled,
            TickOutcome::Progressed(ref acc)
                if matches!(acc.payload(), Fact::JobCancelled { job, .. } if *job == j1)
        ));
        assert_eq!(orphan_after.view().job(j1).map(JobRecord::phase), Some(JobPhase::Cancelled));
        assert_eq!(orphan_after.view().admission_count(), 0);
        assert!(
            !orphan_after
                .view()
                .event_log()
                .accepted()
                .iter()
                .any(|acc| matches!(acc.payload(), Fact::JobInDoubt { .. }))
        );
        assert_eq!(orphan_after.tick().map(|o| o.kind()), Ok(TickKind::Idle));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[path = "mark_in_doubt.rs"]
mod mark_in_doubt;

#[path = "retry_job.rs"]
mod retry_job;

#[path = "record_retry_evidence.rs"]
mod record_retry_evidence;

#[path = "request_cancel.rs"]
mod request_cancel;

#[path = "start_session.rs"]
mod start_session;

#[path = "recover.rs"]
pub(in crate::coordinator) mod recover;

type DurableCoord = Coordinator<
    String,
    InMemoryEventLogStore,
    InMemoryPatternCatalog<CapabilityId, GuardTag>,
    DurableMockWorker,
    DeterministicEnv,
>;

fn make_running_durable_session(session: SessionId, goal: &str) -> Option<DurableCoord> {
    let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
    let tag = GuardTag::const_new::<1>();
    let j1 = JobId::const_new::<1>();
    let mut coord = Coordinator::new(
        InMemoryEventLogStore::new(),
        InMemoryPatternCatalog::new(),
        DurableMockWorker::default(),
        DeterministicEnv::new(),
        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
        ContextStore::new(),
    );
    drop(
        coord
            .start_session(session, wf, Context::try_new(vec![goal.to_owned()]).ok()?, tag)
            .ok()?,
    );
    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
    coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
    Some(coord)
}

#[path = "verify_worker_binding.rs"]
mod verify_worker_binding;

#[path = "try_recover.rs"]
mod try_recover;

#[path = "try_recover_with_context_sink.rs"]
mod try_recover_with_context_sink;

#[cfg(feature = "serde")]
#[path = "try_recover_with_durable_contexts.rs"]
mod try_recover_with_durable_contexts;

#[path = "try_with_run_salt.rs"]
mod try_with_run_salt;

#[path = "with_run_salt.rs"]
mod with_run_salt;

#[path = "run_salt.rs"]
mod run_salt;

#[path = "resolve_in_doubt_cancelled.rs"]
mod resolve_in_doubt_cancelled;

#[test]
fn start_session_rejects_fresh_coordinator_on_non_empty_store() {
    let checked = (|| -> Option<()> {
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let tag = GuardTag::const_new::<1>();
        let seed = Context::try_new(vec!["seed".to_owned()]).ok()?;

        let mut first = make_coordinator(1);
        drop(first.start_session(SessionId::const_new::<1>(), wf.clone(), seed.clone(), tag).ok()?);
        let existing_store = first.store().clone();
        let existing_contexts = first.contexts().clone();

        // A fresh coordinator paired with a non-empty store must fail closed repeatedly
        // without interning contexts, advancing EventIds, or writing a second session.
        let mut fresh = Coordinator::new(
            existing_store.clone(),
            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
            MockWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            ContextStore::<String>::new(),
        );
        for _ in 0..3 {
            assert_eq!(
                fresh.start_session(SessionId::const_new::<2>(), wf.clone(), seed.clone(), tag,),
                Err(RuntimeError::StoreNotEmpty)
            );
            assert!(fresh.contexts().is_empty());
            assert_eq!(fresh.store().accepted().len(), 1);
        }

        // Recovering the same store succeeds and preserves Session 1.
        let recovered = Coordinator::recover(
            existing_store,
            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
            MockWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            existing_contexts,
        );
        assert_eq!(
            recovered.ok().and_then(|c| c.view().session_id()),
            Some(SessionId::const_new::<1>())
        );

        // A rejected-only store is also rejected for fresh start_session, while recover allows starting.
        let mut rej_only_store = InMemoryEventLogStore::new();
        rej_only_store.persist_rejected(EventId::try_new(1, 1).ok()?, "prior").ok()?;
        let mut fresh_rej = Coordinator::new(
            rej_only_store.clone(),
            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
            MockWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            ContextStore::<String>::new(),
        );
        assert_eq!(
            fresh_rej.start_session(SessionId::const_new::<1>(), wf.clone(), seed.clone(), tag),
            Err(RuntimeError::StoreNotEmpty)
        );

        let mut recovered_rej = Coordinator::recover(
            rej_only_store,
            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
            MockWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            ContextStore::<String>::new(),
        )
        .ok()?;
        let started =
            recovered_rej.start_session(SessionId::const_new::<1>(), wf, seed, tag).ok()?;
        assert_eq!(started.id(), EventId::try_new(1, 2).ok()?);
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn record_too_large_on_context_sink_retires_succeeded_without_wedging() {
    struct SizeLimitedContextSink {
        max_item_bytes: usize,
    }

    impl crate::event_store::ContextStoreSink<String> for SizeLimitedContextSink {
        fn persist_context(
            &mut self,
            _id: symbiote_context::ContextId,
            context: &Context<String>,
        ) -> Result<(), StoreError> {
            let total: usize = context.items().iter().map(String::len).sum();
            if total > self.max_item_bytes {
                return Err(StoreError::RecordTooLarge {
                    actual: total,
                    limit: self.max_item_bytes,
                });
            }
            Ok(())
        }
    }

    let checked = (|| -> Option<()> {
        let tag = GuardTag::const_new::<1>();
        let j1 = JobId::const_new::<1>();
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;

        let mut ctx_coord = Coordinator::with_context_sink(
            InMemoryEventLogStore::new(),
            InMemoryPatternCatalog::new(),
            MockWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            ContextStore::<String>::new(),
            SizeLimitedContextSink { max_item_bytes: 16 },
        );
        drop(ctx_coord.start_session(SessionId::const_new::<1>(), wf, Context::empty(), tag).ok()?);
        assert_eq!(ctx_coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(ctx_coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        ctx_coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
        assert_eq!(ctx_coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        ctx_coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
            job: j1,
            outcome: tag,
            context_delta: vec!["this-context-exceeds-16-bytes".to_owned()],
            expansion: None,
        });
        let ctx_failed = ctx_coord.tick().ok()?;
        assert!(matches!(
            ctx_failed,
            TickOutcome::Progressed(ref acc)
                if matches!(
                    acc.payload(),
                    Fact::JobFailed { job, reason: FailureKind::ValidationRejected, .. }
                        if *job == j1
                )
        ));
        assert_eq!(ctx_coord.view().admission_count(), 0);
        assert_eq!(ctx_coord.tick(), Ok(TickOutcome::Idle));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

struct SelectiveTooLargeStore {
    inner: InMemoryEventLogStore,
    fail_accepted_success: bool,
    fail_rejected: bool,
}

impl EventLogStore for SelectiveTooLargeStore {
    fn load_snapshot(&self) -> Result<EventLogSnapshot, StoreError> {
        self.inner.load_snapshot()
    }

    fn persist_accepted(
        &mut self,
        event: &symbiote_event_log::Accepted<Fact>,
    ) -> Result<(), StoreError> {
        self.persist_accepted_with_metadata(event, &crate::AcceptedReportMetadata::default())
    }

    fn persist_accepted_with_metadata(
        &mut self,
        event: &symbiote_event_log::Accepted<Fact>,
        metadata: &crate::AcceptedReportMetadata,
    ) -> Result<(), StoreError> {
        if self.fail_accepted_success && matches!(event.payload(), Fact::JobSucceeded { .. }) {
            return Err(StoreError::RecordTooLarge { actual: 5_000_000, limit: 4_194_304 });
        }
        self.inner.persist_accepted_with_metadata(event, metadata)
    }

    fn accepted_report_metadata(&self, event_id: EventId) -> Option<crate::AcceptedReportMetadata> {
        self.inner.accepted_report_metadata(event_id)
    }

    fn persist_rejected(&mut self, id: EventId, reason: &str) -> Result<(), StoreError> {
        self.persist_rejected_with_cursor(id, reason, None)
    }

    fn persist_rejected_with_cursor(
        &mut self,
        id: EventId,
        reason: &str,
        cursor: Option<(JobId, crate::JobReportCursor)>,
    ) -> Result<(), StoreError> {
        if self.fail_rejected {
            return Err(StoreError::RecordTooLarge { actual: 5_000_000, limit: 4_194_304 });
        }
        self.inner.persist_rejected_with_cursor(id, reason, cursor)
    }

    fn persist_job_report_cursor(
        &mut self,
        job: JobId,
        cursor: crate::JobReportCursor,
    ) -> Result<(), StoreError> {
        self.inner.persist_job_report_cursor(job, cursor)
    }

    fn job_report_cursors(&self) -> std::collections::BTreeMap<JobId, crate::JobReportCursor> {
        self.inner.job_report_cursors()
    }
}

#[test]
fn record_too_large_fallback_reuses_event_id_and_restricts_to_accepted_success() {
    let checked = (|| -> Option<()> {
        let tag = GuardTag::const_new::<1>();
        let j1 = JobId::const_new::<1>();
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;

        // 1. Accepted JobSucceeded RecordTooLarge falls back reusing the exact uncommitted EventId (2:2).
        let mut coord = Coordinator::new(
            SelectiveTooLargeStore {
                inner: InMemoryEventLogStore::new(),
                fail_accepted_success: true,
                fail_rejected: false,
            },
            InMemoryPatternCatalog::new(),
            MockWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            ContextStore::<String>::new(),
        );
        drop(
            coord
                .start_session(SessionId::const_new::<1>(), wf.clone(), Context::empty(), tag)
                .ok()?,
        );
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
        let started = coord.tick().ok()?;
        assert!(
            matches!(started, TickOutcome::Progressed(ref acc) if acc.id() == EventId::try_new(2, 1).ok()?)
        );
        coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
            job: j1,
            outcome: tag,
            context_delta: vec!["huge".to_owned()],
            expansion: None,
        });
        let fallback = coord.tick().ok()?;
        assert!(matches!(
            fallback,
            TickOutcome::Progressed(ref acc)
                if acc.id() == EventId::try_new(2, 2).ok()?
                    && matches!(
                        acc.payload(),
                        Fact::JobFailed { job, reason: FailureKind::ValidationRejected, .. }
                            if *job == j1
                    )
        ));

        // 2. Refused ReportSuccess hitting RecordTooLarge on persist_rejected must NOT kill a Submitted job.
        let mut ref_coord = Coordinator::new(
            SelectiveTooLargeStore {
                inner: InMemoryEventLogStore::new(),
                fail_accepted_success: false,
                fail_rejected: true,
            },
            InMemoryPatternCatalog::new(),
            MockWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            ContextStore::<String>::new(),
        );
        drop(ref_coord.start_session(SessionId::const_new::<1>(), wf, Context::empty(), tag).ok()?);
        assert_eq!(ref_coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(ref_coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        ref_coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
            job: j1,
            outcome: tag,
            context_delta: vec!["premature".to_owned()],
            expansion: None,
        });
        assert!(matches!(
            ref_coord.tick(),
            Err(RuntimeError::Store(StoreError::RecordTooLarge { .. }))
        ));
        assert_eq!(ref_coord.view().job(j1).map(JobRecord::phase), Some(JobPhase::Submitted));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

struct InvalidContextSink;

impl crate::event_store::ContextStoreSink<String> for InvalidContextSink {
    fn persist_context(
        &mut self,
        _id: symbiote_context::ContextId,
        context: &Context<String>,
    ) -> Result<(), StoreError> {
        if context.items().len() >= 4 {
            return Err(StoreError::InvalidRecord(crate::InvalidRecordReason::RoundTripMismatch));
        }
        Ok(())
    }
}

#[test]
fn composite_entry_retires_cleanly_on_invalid_record_without_wedging() {
    let checked = (|| -> Option<()> {
        let tag = GuardTag::const_new::<1>();
        let child = sequence(vec![CapabilityId::const_new::<9>()]).ok()?;
        let p1 = PlaceId::const_new::<1>();
        let p2 = PlaceId::const_new::<2>();
        let p3 = PlaceId::const_new::<3>();
        let p4 = PlaceId::const_new::<4>();
        let p5 = PlaceId::const_new::<5>();
        let p6 = PlaceId::const_new::<6>();
        let t1 = Transition::try_atomic(
            TransitionId::const_new::<1>(),
            vec![InputPort::dependency(p1, None)],
            vec![p2, p3],
            CapabilityId::const_new::<1>(),
        )
        .ok()?;
        let t2 = Transition::try_atomic(
            TransitionId::const_new::<2>(),
            vec![InputPort::dependency(p2, None)],
            vec![p4],
            CapabilityId::const_new::<2>(),
        )
        .ok()?;
        let t3 = Transition::try_atomic(
            TransitionId::const_new::<3>(),
            vec![InputPort::dependency(p3, None)],
            vec![p5],
            CapabilityId::const_new::<3>(),
        )
        .ok()?;
        let t4 = Transition::try_composite(
            TransitionId::const_new::<4>(),
            vec![InputPort::dependency(p4, None), InputPort::dependency(p5, None)],
            vec![p6],
            child,
        )
        .ok()?;
        let wf = WorkflowNet::try_new(
            PetriNet::try_new(vec![p1, p2, p3, p4, p5, p6], vec![t1, t2, t3, t4]).ok()?,
            p1,
            p6,
            Vec::new(),
        )
        .ok()?;

        let mut coord = Coordinator::with_context_sink(
            InMemoryEventLogStore::new(),
            InMemoryPatternCatalog::new(),
            MockWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<4>(), CausalFifoRanker),
            ContextStore::<String>::new(),
            InvalidContextSink,
        );
        let init = Context::try_new(vec!["root".to_owned()]).ok()?;
        drop(coord.start_session(SessionId::const_new::<1>(), wf, init, tag).ok()?);
        let mut saw_invalid_rejection = false;
        for _ in 0..32 {
            match coord.tick().ok()? {
                TickOutcome::Progressed(acc) => {
                    if let Fact::JobSubmitted { job, .. } = acc.payload() {
                        let delta = format!("d-{}", job.as_u64());
                        coord.worker_mut().reports.push_back(WorkerReport::Started { job: *job });
                        coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                            job: *job,
                            outcome: tag,
                            context_delta: vec![delta],
                            expansion: None,
                        });
                    } else if matches!(
                        acc.payload(),
                        Fact::CompositeEntryRejected {
                            reason: CompositeEntryRejectionReason::InvalidRecord,
                            ..
                        }
                    ) {
                        saw_invalid_rejection = true;
                    }
                }
                TickOutcome::Idle => break,
                _ => {}
            }
        }
        assert!(saw_invalid_rejection);
        assert_eq!(coord.tick(), Ok(TickOutcome::Idle));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[derive(Clone)]
struct FloodDurableWorker {
    session: WorkerSessionSlot,
    reports: VecDeque<WorkerReport<String>>,
    unacked: Option<WorkerReport<String>>,
    acked: usize,
}

impl FloodDurableWorker {
    fn new() -> Self {
        Self {
            session: WorkerSessionSlot::new(),
            reports: VecDeque::new(),
            unacked: None,
            acked: 0,
        }
    }
}

impl WorkerPort<String> for FloodDurableWorker {
    fn dispatch(&mut self, _job: DispatchedJob<String>) -> Result<(), WorkerError> {
        Ok(())
    }

    fn send_cancel(&mut self, _job: JobId, _signal: crate::CancelSignal) {}

    fn producer_provenance(&self, _job: &DispatchedJob<String>) -> crate::ProducerProvenance {
        crate::ProducerProvenance::Synthetic
    }

    fn poll_report(&mut self) -> Option<WorkerReport<String>> {
        self.unacked.take().or_else(|| self.reports.pop_front())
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
            self.acked += 1;
        }
    }

    fn unacknowledged_report(&self) -> Option<WorkerReport<String>> {
        self.unacked.clone()
    }

    fn job_ownership(&self, _job: JobId) -> WorkerJobOwnership {
        WorkerJobOwnership::Unknown
    }

    fn session_binding(&self) -> Option<SessionBinding> {
        self.session.binding()
    }

    fn bind_session(&mut self, binding: SessionBinding) -> Result<(), WorkerSessionError> {
        self.session.bind_or_verify(binding).map_err(WorkerSessionError::AlreadyBound)
    }

    impl_unit_retaining_worker_tail!(String);
}

#[path = "tick.rs"]
pub(in crate::coordinator) mod tick;

#[path = "tick_drain_only.rs"]
mod tick_drain_only;

#[path = "tick_with_mode.rs"]
mod tick_with_mode;

#[path = "steering_state.rs"]
mod steering_state;

#[path = "pause_admissions.rs"]
mod pause_admissions;

#[path = "resume_admissions.rs"]
mod resume_admissions;

#[path = "inject_guidance.rs"]
mod inject_guidance;

#[path = "pending_guidance.rs"]
mod pending_guidance;

#[path = "refusal_storage_limits.rs"]
mod refusal_storage_limits;

#[path = "lost_jobs.rs"]
mod lost_jobs;
