use super::*;

#[test]
fn rejects_dirty_unbound_ordered_worker_before_persisting_session_started() {
    let checked = (|| -> Option<()> {
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let tag = GuardTag::const_new::<1>();
        let seed = Context::try_new(vec!["seed".to_owned()]).ok()?;
        let mut worker = crate::OrderedWorkerPort::new(DurableMockWorker::default());
        worker.restore_job_seq(JobId::const_new::<1>(), crate::JobReportSeq::INITIAL);

        let mut coord = Coordinator::new(
            InMemoryEventLogStore::new(),
            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
            worker,
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            ContextStore::new(),
        );
        assert_eq!(
            coord.start_session(SessionId::const_new::<77>(), wf, seed, tag),
            Err(RuntimeError::DirtyUnboundWorker { expected: None })
        );
        assert!(coord.store().is_empty());
        assert_eq!(coord.contexts().len(), 0);
        assert_eq!(coord.session_binding(), None);
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

struct FailingEnsureSink;
impl crate::ContextStoreSink<String> for FailingEnsureSink {
    fn persist_context(
        &mut self,
        _id: symbiote_context::ContextId,
        _context: &Context<String>,
    ) -> Result<(), StoreError> {
        Ok(())
    }
    fn ensure_persisted(
        &mut self,
        id: symbiote_context::ContextId,
        _context: &Context<String>,
    ) -> Result<(), StoreError> {
        Err(StoreError::ContextIntegrity(crate::StoreContextIntegrityError::MissingDurableContext(
            id,
        )))
    }
}

struct RejectBindWorker;
impl WorkerPort<String> for RejectBindWorker {
    fn dispatch(&mut self, _job: DispatchedJob<String>) -> Result<(), WorkerError> {
        Ok(())
    }
    fn send_cancel(&mut self, _job: JobId, _signal: crate::CancelSignal) {}
    fn poll_report(&mut self) -> Option<WorkerReport<String>> {
        None
    }
    fn poll_durable_report(&mut self) -> Option<WorkerReport<String>> {
        None
    }
    fn acknowledge_report(&mut self, _job: JobId) {}
    fn unacknowledged_report(&self) -> Option<WorkerReport<String>> {
        None
    }
    fn job_ownership(&self, _job: JobId) -> WorkerJobOwnership {
        WorkerJobOwnership::Unknown
    }
    fn session_binding(&self) -> Option<SessionBinding> {
        None
    }
    fn producer_provenance(&self, _job: &DispatchedJob<String>) -> crate::ProducerProvenance {
        crate::ProducerProvenance::Synthetic
    }
    fn bind_session(&mut self, _binding: SessionBinding) -> Result<(), WorkerSessionError> {
        Err(WorkerSessionError::DirtyUnbound)
    }
    impl_unit_retaining_worker_tail!(String);
}

#[test]
fn propagates_snapshot_load_post_start_bind_and_ensure_persisted_errors() {
    let checked = (|| -> Option<()> {
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let tag = GuardTag::const_new::<1>();

        // 1. Failing load_snapshot during fresh-start check propagates StoreError.
        let mut load_fail = Coordinator::new(
            FailingStore::new(true, false, false),
            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
            MockWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            ContextStore::<String>::new(),
        );
        assert!(matches!(
            load_fail.start_session(
                SessionId::const_new::<110>(),
                wf.clone(),
                Context::empty(),
                tag,
            ),
            Err(RuntimeError::Store(_))
        ));

        // 2. Failing ensure_persisted during intern_and_persist_context propagates StoreError.
        let mut sink_fail = Coordinator::with_context_sink(
            InMemoryEventLogStore::new(),
            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
            MockWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            ContextStore::<String>::new(),
            FailingEnsureSink,
        );
        assert!(matches!(
            sink_fail.start_session(
                SessionId::const_new::<111>(),
                wf.clone(),
                Context::empty(),
                tag,
            ),
            Err(RuntimeError::Store(_))
        ));

        // 3. Failing post-start bind_session returns DirtyUnboundWorker.
        let mut bind_fail = Coordinator::new(
            InMemoryEventLogStore::new(),
            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
            RejectBindWorker,
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            ContextStore::<String>::new(),
        );
        assert!(matches!(
            bind_fail.start_session(SessionId::const_new::<112>(), wf, Context::empty(), tag,),
            Err(RuntimeError::DirtyUnboundWorker { expected: Some(_) })
        ));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn blocks_start_session_while_pre_start_report_refusal_awaits_flush() {
    let checked = (|| -> Option<()> {
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let tag = GuardTag::const_new::<1>();
        let j1 = JobId::const_new::<1>();
        let mut coord = Coordinator::new(
            FailingStore::new(false, false, false),
            InMemoryPatternCatalog::new(),
            MockWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            ContextStore::new(),
        );
        coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
        coord.store_mut().fail_reject = true;
        assert!(matches!(coord.tick(), Err(RuntimeError::Store(_))));
        coord.store_mut().fail_reject = false;

        assert_eq!(
            coord.start_session(SessionId::const_new::<1>(), wf.clone(), Context::empty(), tag,),
            Err(RuntimeError::PendingWorkerReport(j1))
        );
        assert_eq!(coord.view().session_id(), None);
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));
        assert!(
            coord.start_session(SessionId::const_new::<1>(), wf, Context::empty(), tag).is_ok()
        );
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn start_session_rejects_non_empty_store_even_after_unstarted_refusal() {
    let checked = (|| -> Option<()> {
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let tag = GuardTag::const_new::<1>();
        let seed = Context::try_new(vec!["seed".to_owned()]).ok()?;

        let mut first = make_coordinator(1);
        drop(first.start_session(SessionId::const_new::<1>(), wf.clone(), seed.clone(), tag).ok()?);
        let existing_store = first.store().clone();

        let mut fresh = Coordinator::new(
            existing_store,
            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
            MockWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            ContextStore::<String>::new(),
        );
        // Record a rejected worker report on the unstarted coordinator so
        // `log.rejected()` becomes non-empty while `log.is_empty()` stays true.
        fresh
            .worker_mut()
            .reports
            .push_back(WorkerReport::Started { job: JobId::const_new::<99>() });
        assert_eq!(fresh.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));
        assert!(!fresh.view().event_log().rejected().is_empty());

        // Fresh start_session must STILL detect the unseen accepted history in store.
        assert_eq!(
            fresh.start_session(SessionId::const_new::<2>(), wf.clone(), seed.clone(), tag,),
            Err(RuntimeError::StoreNotEmpty)
        );

        // Rejected-only store seeded with 1:1 must NOT bypass StoreNotEmpty even when
        // an unstarted fresh coordinator duplicates rejected 1:1 via request_cancel first.
        let mut rej_only = InMemoryEventLogStore::new();
        rej_only.persist_rejected(EventId::try_new(1, 1).ok()?, "prior").ok()?;
        let mut fresh_rej = Coordinator::new(
            rej_only,
            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
            MockWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            ContextStore::<String>::new(),
        );
        assert!(matches!(
            fresh_rej.request_cancel(JobId::const_new::<99>()),
            Err(RuntimeError::Refused { id, .. }) if id == EventId::try_new(1, 1).ok()?
        ));
        assert_eq!(
            fresh_rej.start_session(SessionId::const_new::<1>(), wf, seed, tag),
            Err(RuntimeError::StoreNotEmpty)
        );
        Some(())
    })();
    assert_eq!(checked, Some(()));
}
