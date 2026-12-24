use super::*;

#[derive(Debug, Clone, PartialEq, Eq)]
struct CollidingItem(u32);

impl core::hash::Hash for CollidingItem {
    fn hash<H: core::hash::Hasher>(&self, state: &mut H) {
        state.write_u8(0);
    }
}

impl symbiote_context::ContextItemBytes for CollidingItem {
    fn context_item_bytes(&self) -> usize {
        4
    }

    fn feed_canonical_bytes(&self, sink: &mut dyn FnMut(&[u8])) {
        sink(&[0u8]);
    }
}

#[derive(Default, Clone)]
struct CollidingDurableWorker {
    reports: VecDeque<WorkerReport<CollidingItem>>,
    unacked: Option<WorkerReport<CollidingItem>>,
    session: crate::WorkerSessionContextSlot<CollidingItem>,
}

impl WorkerPort<CollidingItem> for CollidingDurableWorker {
    fn dispatch(&mut self, _job: DispatchedJob<CollidingItem>) -> Result<(), WorkerError> {
        Ok(())
    }

    fn send_cancel(&mut self, _job: JobId, _signal: crate::CancelSignal) {}

    fn producer_provenance(
        &self,
        _job: &DispatchedJob<CollidingItem>,
    ) -> crate::ProducerProvenance {
        crate::ProducerProvenance::Synthetic
    }

    fn poll_report(&mut self) -> Option<WorkerReport<CollidingItem>> {
        if let Some(rep) = self.unacked.take() {
            return Some(rep);
        }
        self.reports.pop_front()
    }

    fn poll_durable_report(&mut self) -> Option<WorkerReport<CollidingItem>> {
        if let Some(rep) = self.unacked.as_ref() {
            return Some(rep.clone());
        }
        let next = self.reports.pop_front()?;
        self.unacked = Some(next.clone());
        Some(next)
    }

    fn poll_sequenced_report(&mut self) -> Option<crate::SequencedWorkerReport<CollidingItem>> {
        None
    }

    fn acknowledge_report(&mut self, job: JobId) {
        if self.unacked.as_ref().is_some_and(|r| r.job_id() == job) {
            self.unacked = None;
        }
    }

    fn unacknowledged_report(&self) -> Option<WorkerReport<CollidingItem>> {
        self.unacked.clone()
    }

    fn unacknowledged_report_seq(&self) -> Option<crate::JobReportSeq> {
        None
    }

    fn job_ownership(&self, _job: JobId) -> WorkerJobOwnership {
        WorkerJobOwnership::Unknown
    }

    fn next_job_deadline(
        &self,
        _target: crate::JobDeadlineTarget,
    ) -> Option<symbiote_kernel::EpochMillis> {
        None
    }

    fn current_epoch_millis(&self) -> Option<symbiote_kernel::EpochMillis> {
        None
    }

    fn session_binding(&self) -> Option<SessionBinding> {
        self.session.binding()
    }

    fn retention_state(&self) -> crate::WorkerRetentionState {
        crate::retention_state_from_unacknowledged(self.unacknowledged_report().is_some())
    }

    fn verify_session_binding(
        &self,
        expected: SessionBinding,
    ) -> Result<(), crate::domain::WorkerSessionError> {
        crate::verify_worker_session_binding(
            self.session_binding(),
            self.retention_state(),
            expected,
        )
    }

    fn session_initial_context(&self) -> Option<&Context<CollidingItem>> {
        self.session.initial_context()
    }

    fn verify_session_binding_with_context(
        &self,
        expected: SessionBinding,
        initial_context: &Context<CollidingItem>,
    ) -> Result<(), crate::domain::WorkerSessionError> {
        self.session.verify_with_state(expected, initial_context, self.retention_state())
    }

    fn bind_session_with_context(
        &mut self,
        binding: SessionBinding,
        initial_context: &Context<CollidingItem>,
    ) -> Result<(), crate::domain::WorkerSessionError> {
        self.session.bind_or_verify_with_state(binding, initial_context, self.retention_state())
    }

    fn bind_session(
        &mut self,
        binding: SessionBinding,
    ) -> Result<(), crate::domain::WorkerSessionError> {
        self.session.bind_or_verify_binding_with_state(binding, self.retention_state())
    }

    fn restore_job_report_cursor(&mut self, _job: JobId, _cursor: crate::JobReportCursor) {}

    fn deliver_steering_guidance(&mut self, _job: JobId, _guidance: &[crate::SteeringGuidance]) {}
}

type CollidingCoordinator = Coordinator<
    CollidingItem,
    InMemoryEventLogStore,
    InMemoryPatternCatalog<CapabilityId, GuardTag>,
    CollidingDurableWorker,
    DeterministicEnv,
>;

fn start_colliding_running_session(sid: SessionId, seed: u32) -> Option<CollidingCoordinator> {
    let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
    let tag = GuardTag::const_new::<1>();
    let j1 = JobId::const_new::<1>();
    let mut coord = Coordinator::new(
        InMemoryEventLogStore::new(),
        InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
        CollidingDurableWorker::default(),
        DeterministicEnv::new(),
        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
        ContextStore::<CollidingItem>::new(),
    );
    drop(
        coord
            .start_session(sid, wf, Context::try_new(vec![CollidingItem(seed)]).ok()?, tag)
            .ok()?,
    );
    for _ in 0..2 {
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
    }
    coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
    Some(coord)
}

#[test]
fn rejects_hash_colliding_initial_context_worker_transfer_between_sessions() {
    let checked = (|| -> Option<()> {
        let tag = GuardTag::const_new::<1>();
        let sid = SessionId::const_new::<1>();
        let j1 = JobId::const_new::<1>();

        let session_a = start_colliding_running_session(sid, 1)?;
        let mut session_b = start_colliding_running_session(sid, 2)?;
        let binding = session_a.session_binding()?;
        assert_eq!(session_b.session_binding(), Some(binding));

        let mut foreign_worker = session_a.worker().clone();
        foreign_worker.unacked = Some(WorkerReport::Succeeded {
            job: j1,
            outcome: tag,
            context_delta: vec![CollidingItem(99)],
            expansion: None,
        });
        let expected_err =
            RuntimeError::WorkerSessionMismatch { expected: Some(binding), actual: binding };

        assert_eq!(
                Coordinator::<
                    _,
                    _,
                    InMemoryPatternCatalog<CapabilityId, GuardTag>,
                    _,
                    DeterministicEnv,
                >::verify_worker_binding(
                    session_b.store(), session_b.contexts(), &foreign_worker,
                ),
                Err(expected_err.clone())
            );

        let err = Coordinator::try_recover_with_context_sink(
            session_b.store().clone(),
            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
            foreign_worker.clone(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            session_b.contexts().clone(),
            crate::event_store::NoopContextSink,
        )
        .err()?;
        assert_eq!(err.1, expected_err);
        assert!(err.0.unacknowledged_report().is_some());

        *session_b.worker_mut() = foreign_worker.clone();
        assert_eq!(session_b.tick(), Err(expected_err));
        assert!(session_b.worker().unacknowledged_report().is_some());

        let mut rec_a = Coordinator::try_recover_with_context_sink(
            session_a.store().clone(),
            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
            foreign_worker,
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            session_a.contexts().clone(),
            crate::event_store::NoopContextSink,
        )
        .ok()?;
        assert_eq!(rec_a.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(rec_a.tick().map(|o| o.kind()), Ok(TickKind::Completed));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[cfg(feature = "serde")]
#[test]
fn reopened_file_store_distinguishes_identical_workflow_pattern_refs_and_inline() {
    use symbiote_atlas::{Pattern, PatternId, PatternVersion};

    let checked = (|| -> Option<()> {
        let (j1, tag) = (JobId::const_new::<1>(), GuardTag::const_new::<1>());
        let mut catalog = InMemoryPatternCatalog::new();
        let pid_a = PatternId::try_new("pat/a".to_owned()).ok()?;
        let pid_b = PatternId::try_new("pat/b".to_owned()).ok()?;
        let shared = sequence(vec![CapabilityId::const_new::<2>()]).ok()?;
        let v1 = PatternVersion::const_new::<1>();
        catalog.register(Pattern::new(pid_a.clone(), v1, shared.clone())).ok()?;
        catalog.register(Pattern::new(pid_b.clone(), v1, shared.clone())).ok()?;

        let dir = std::env::temp_dir()
            .join(format!("symbiote-pass46-file-expansion-id-{}", std::process::id()));
        drop(std::fs::remove_dir_all(&dir));
        let persistence = crate::SessionPersistence::open(&dir).ok()?;
        let policy = || SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker);
        let (ev_store, ctx_log, ctx_store) = persistence.open_session_logs().ok()?;
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let mut coord = Coordinator::with_context_sink(
            ev_store,
            catalog.clone(),
            DurableMockWorker::default(),
            DeterministicEnv::new(),
            policy(),
            ctx_store,
            ctx_log,
        );
        drop(coord.start_session(SessionId::const_new::<168>(), wf, Context::empty(), tag).ok()?);
        for _ in 0..2 {
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        }
        let succ = |exp| WorkerReport::Succeeded {
            job: j1,
            outcome: tag,
            context_delta: vec!["ok".to_owned()],
            expansion: Some(exp),
        };
        let succ_a = succ(ExpansionProposal::PatternRef { id: pid_a, version: None });
        coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
        coord.worker_mut().reports.push_back(succ_a.clone());
        for _ in 0..2 {
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        }
        let base_worker = coord.worker().clone();
        drop(coord);

        for mismatch in [
            succ(ExpansionProposal::PatternRef { id: pid_b, version: None }),
            succ(ExpansionProposal::Inline(shared)),
        ] {
            let (s, cl, cs) = persistence.open_session_logs().ok()?;
            let mut w = base_worker.clone();
            w.unacked = Some(mismatch);
            let mut rec = Coordinator::try_recover_with_context_sink(
                s,
                catalog.clone(),
                w,
                DeterministicEnv::new(),
                policy(),
                cs,
                cl,
            )
            .ok()?;
            assert!(rec.worker().unacknowledged_report().is_some());
            assert_eq!(rec.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));
        }

        let (s, cl, cs) = persistence.open_session_logs().ok()?;
        let mut w_same = base_worker;
        w_same.unacked = Some(succ_a);
        let rec_same = Coordinator::try_recover_with_context_sink(
            s,
            catalog,
            w_same,
            DeterministicEnv::new(),
            policy(),
            cs,
            cl,
        )
        .ok()?;
        assert_eq!(rec_same.worker().unacknowledged_report(), None);
        drop(rec_same);
        drop(std::fs::remove_dir_all(&dir));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn rejects_hash_colliding_context_delta_even_when_report_digest_matches() {
    let checked = (|| -> Option<()> {
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let tag = GuardTag::const_new::<1>();
        let j1 = JobId::const_new::<1>();
        let rep_one = WorkerReport::Succeeded {
            job: j1,
            outcome: tag,
            context_delta: vec![CollidingItem(1)],
            expansion: None,
        };
        let rep_two = WorkerReport::Succeeded {
            job: j1,
            outcome: tag,
            context_delta: vec![CollidingItem(2)],
            expansion: None,
        };
        // Confirm exact hash collision on the 128-bit digest.
        assert_eq!(
            super::super::super::compute_worker_report_digest(&rep_one),
            super::super::super::compute_worker_report_digest(&rep_two)
        );

        let mut coord = Coordinator::new(
            InMemoryEventLogStore::new(),
            InMemoryPatternCatalog::new(),
            CollidingDurableWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            ContextStore::<CollidingItem>::new(),
        );
        drop(coord.start_session(SessionId::const_new::<145>(), wf, Context::empty(), tag).ok()?);
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        coord.worker_mut().reports.push_back(rep_one.clone());
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

        // Distinct hash-colliding payload [CollidingItem(2)] MUST NOT be auto-acknowledged.
        let mut w_colliding = coord.worker().clone();
        w_colliding.unacked = Some(rep_two);
        let mut rec_colliding = Coordinator::try_recover_with_context_sink(
            coord.store().clone(),
            InMemoryPatternCatalog::new(),
            w_colliding,
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            coord.contexts().clone(),
            crate::NoopContextSink,
        )
        .ok()?;
        assert!(rec_colliding.worker().unacknowledged_report().is_some());
        assert_eq!(rec_colliding.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));

        // Exact equal payload [CollidingItem(1)] IS acknowledged cleanly on recovery.
        let mut w_exact = coord.worker().clone();
        w_exact.unacked = Some(rep_one);
        let rec_exact = Coordinator::try_recover_with_context_sink(
            coord.store().clone(),
            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
            w_exact,
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            coord.contexts().clone(),
            crate::NoopContextSink,
        )
        .ok()?;
        assert_eq!(rec_exact.worker().unacknowledged_report(), None);
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn fences_superseded_retried_job_on_recovery() {
    let checked = (|| -> Option<()> {
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let tag = GuardTag::const_new::<1>();
        let j1 = JobId::const_new::<1>();
        let evidence = RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<55>());
        let mut coord = make_coordinator(1);
        drop(coord.start_session(SessionId::const_new::<144>(), wf, Context::empty(), tag).ok()?);
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        drop(coord.mark_in_doubt(j1).ok()?);
        let ev = coord.record_retry_evidence(j1, evidence).ok()?;
        drop(coord.retry_job(j1, ev.id()).ok()?);
        assert_eq!(coord.view().job(j1).map(JobRecord::phase), Some(JobPhase::Retried));

        let recovered = Coordinator::try_recover_with_context_sink(
            coord.store().clone(),
            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
            MockWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            coord.contexts().clone(),
            crate::NoopContextSink,
        )
        .ok()?;
        assert_eq!(recovered.worker().cancelled, vec![j1]);
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn fences_failed_after_cancel_observed_on_recovery_and_worker_swap() {
    let checked = (|| -> Option<()> {
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let tag = GuardTag::const_new::<1>();
        let j1 = JobId::const_new::<1>();
        let mut coord = make_coordinator(1);
        drop(coord.start_session(SessionId::const_new::<143>(), wf, Context::empty(), tag).ok()?);
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        let cancel_event = coord.request_cancel(j1).ok()?.id();
        coord
            .worker_mut()
            .reports
            .push_back(WorkerReport::CancelAcknowledged { job: j1, cancel_event });
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        coord
            .worker_mut()
            .reports
            .push_back(WorkerReport::Failed { job: j1, reason: FailureKind::TimedOut });
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.view().job(j1).map(JobRecord::phase), Some(JobPhase::Failed));

        let recovered = Coordinator::try_recover_with_context_sink(
            coord.store().clone(),
            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
            MockWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            coord.contexts().clone(),
            crate::NoopContextSink,
        )
        .ok()?;
        assert_eq!(recovered.worker().cancelled, vec![j1]);
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn captures_unresolved_unacknowledged_success_across_pre_tick_worker_replacement() {
    let checked = (|| -> Option<()> {
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let tag = GuardTag::const_new::<1>();
        let j1 = JobId::const_new::<1>();
        let mut coord = Coordinator::new(
            FailingStore::new(false, false, false),
            InMemoryPatternCatalog::new(),
            DurableMockWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            ContextStore::new(),
        );
        drop(coord.start_session(SessionId::const_new::<141>(), wf, Context::empty(), tag).ok()?);
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
            job: j1,
            outcome: tag,
            context_delta: vec!["survived".to_owned()],
            expansion: None,
        });
        // Fail persistence of Succeeded so worker retains unacknowledged report.
        coord.store_mut().fail_accept = true;
        assert!(matches!(coord.tick(), Err(RuntimeError::Store(_))));
        assert!(coord.worker().unacknowledged_report().is_some());

        let binding = coord.session_binding()?;
        let mut recovered = Coordinator::try_recover_with_context_sink(
            coord.store().inner.clone(),
            InMemoryPatternCatalog::new(),
            coord.worker().clone(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            coord.contexts().clone(),
            crate::NoopContextSink,
        )
        .ok()?;

        // Replace recovered worker with an empty same-session worker BEFORE first tick.
        let mut empty_worker = DurableMockWorker::default();
        assert_eq!(empty_worker.bind_session(binding), Ok(()));
        *recovered.worker_mut() = empty_worker;

        // Direct command MUST still fail closed with PendingWorkerReport(j1).
        assert_eq!(recovered.mark_in_doubt(j1), Err(RuntimeError::PendingWorkerReport(j1)));
        // First tick MUST persist the captured Succeeded report instead of marking InDoubt.
        assert_eq!(recovered.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(recovered.view().job(j1).map(JobRecord::phase), Some(JobPhase::Succeeded));
        assert_eq!(recovered.tick().map(|o| o.kind()), Ok(TickKind::Completed));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

struct DropSpyWorker {
    inner: DurableMockWorker,
    drops: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

impl Drop for DropSpyWorker {
    fn drop(&mut self) {
        let _ = self.drops.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }
}

impl WorkerPort<String> for DropSpyWorker {
    fn dispatch(&mut self, job: DispatchedJob<String>) -> Result<(), WorkerError> {
        self.inner.dispatch(job)
    }

    fn send_cancel(&mut self, job: JobId, signal: crate::CancelSignal) {
        self.inner.send_cancel(job, signal);
    }

    fn producer_provenance(&self, job: &DispatchedJob<String>) -> crate::ProducerProvenance {
        self.inner.producer_provenance(job)
    }

    fn poll_report(&mut self) -> Option<WorkerReport<String>> {
        self.inner.poll_report()
    }

    fn poll_durable_report(&mut self) -> Option<WorkerReport<String>> {
        self.inner.poll_durable_report()
    }

    fn poll_sequenced_report(&mut self) -> Option<crate::SequencedWorkerReport<String>> {
        self.inner.poll_sequenced_report()
    }

    fn acknowledge_report(&mut self, job: JobId) {
        self.inner.acknowledge_report(job);
    }

    fn unacknowledged_report(&self) -> Option<WorkerReport<String>> {
        self.inner.unacknowledged_report()
    }

    fn unacknowledged_report_seq(&self) -> Option<crate::JobReportSeq> {
        self.inner.unacknowledged_report_seq()
    }

    fn job_ownership(&self, job: JobId) -> WorkerJobOwnership {
        self.inner.job_ownership(job)
    }

    fn next_job_deadline(
        &self,
        target: crate::JobDeadlineTarget,
    ) -> Option<symbiote_kernel::EpochMillis> {
        self.inner.next_job_deadline(target)
    }

    fn current_epoch_millis(&self) -> Option<symbiote_kernel::EpochMillis> {
        self.inner.current_epoch_millis()
    }

    fn session_binding(&self) -> Option<SessionBinding> {
        self.inner.session_binding()
    }

    fn retention_state(&self) -> crate::domain::WorkerRetentionState {
        self.inner.retention_state()
    }

    fn verify_session_binding(&self, expected: SessionBinding) -> Result<(), WorkerSessionError> {
        self.inner.verify_session_binding(expected)
    }

    fn bind_session(&mut self, binding: SessionBinding) -> Result<(), WorkerSessionError> {
        self.inner.bind_session(binding)
    }

    fn session_initial_context(&self) -> Option<&Context<String>> {
        self.inner.session_initial_context()
    }

    fn verify_session_binding_with_context(
        &self,
        expected: SessionBinding,
        initial_context: &Context<String>,
    ) -> Result<(), WorkerSessionError> {
        self.inner.verify_session_binding_with_context(expected, initial_context)
    }

    fn bind_session_with_context(
        &mut self,
        binding: SessionBinding,
        initial_context: &Context<String>,
    ) -> Result<(), WorkerSessionError> {
        self.inner.bind_session_with_context(binding, initial_context)
    }

    fn restore_job_report_cursor(&mut self, job: JobId, cursor: crate::JobReportCursor) {
        self.inner.restore_job_report_cursor(job, cursor);
    }

    fn deliver_steering_guidance(&mut self, job: JobId, guidance: &[crate::SteeringGuidance]) {
        self.inner.deliver_steering_guidance(job, guidance);
    }
}

#[test]
fn returns_foreign_worker_without_dropping() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let checked = (|| -> Option<()> {
        let a = make_running_durable_session(SessionId::const_new::<82>(), "goal-A")?;
        let b = make_running_durable_session(SessionId::const_new::<83>(), "goal-B")?;
        let binding_a = a.session_binding()?;
        let binding_b = b.session_binding()?;

        let drops = Arc::new(AtomicUsize::new(0));
        let foreign = DropSpyWorker { inner: a.worker().clone(), drops: Arc::clone(&drops) };
        let mismatch = Coordinator::try_recover_with_context_sink(
            b.store().clone(),
            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
            foreign,
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            b.contexts().clone(),
            crate::event_store::NoopContextSink,
        );
        let Err((returned_worker, err)) = mismatch else {
            return None;
        };
        assert_eq!(
            err,
            RuntimeError::WorkerSessionMismatch { expected: Some(binding_b), actual: binding_a }
        );
        assert_eq!(drops.load(Ordering::SeqCst), 0);
        assert_eq!(returned_worker.session_binding(), Some(binding_a));

        let recovered_a = Coordinator::try_recover_with_context_sink(
            a.store().clone(),
            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
            returned_worker,
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            a.contexts().clone(),
            crate::event_store::NoopContextSink,
        );
        assert!(recovered_a.is_ok());
        assert_eq!(drops.load(Ordering::SeqCst), 0);
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn restores_persisted_cursor_past_refused_reports_for_fresh_ordered_worker() {
    let checked = (|| -> Option<()> {
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let j1 = JobId::const_new::<1>();
        let tag = GuardTag::const_new::<1>();

        // Permanently refused Started(seq=2) advances durable cursor to 3.
        let mut coord = Coordinator::new(
            InMemoryEventLogStore::new(),
            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
            crate::OrderedWorkerPort::new(MockWorker::default()),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            ContextStore::new(),
        );
        assert!(
            coord.start_session(SessionId::const_new::<84>(), wf, Context::empty(), tag).is_ok()
        );
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(
            coord.worker_mut().enqueue_sequenced_report(crate::SequencedWorkerReport {
                seq: crate::JobReportSeq::const_new::<1>(),
                report: WorkerReport::Started { job: j1 },
            }),
            Ok(())
        );
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(
            coord.worker_mut().enqueue_sequenced_report(crate::SequencedWorkerReport {
                seq: crate::JobReportSeq::const_new::<2>(),
                report: WorkerReport::Started { job: j1 },
            }),
            Ok(())
        );
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));

        let mut rec = Coordinator::try_recover_with_context_sink(
            coord.store().clone(),
            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
            crate::OrderedWorkerPort::new(MockWorker::default()),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            coord.contexts().clone(),
            crate::event_store::NoopContextSink,
        )
        .ok()?;
        assert_eq!(
            rec.worker().orderer().next_expected_seq(j1),
            Some(crate::JobReportSeq::const_new::<3>())
        );
        assert_eq!(
            rec.worker_mut().enqueue_sequenced_report(crate::SequencedWorkerReport {
                seq: crate::JobReportSeq::const_new::<3>(),
                report: WorkerReport::Succeeded {
                    job: j1,
                    outcome: tag,
                    context_delta: vec!["ok".to_owned()],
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

#[test]
fn restores_persisted_cursor_past_capped_dropped_reports_for_fresh_ordered_worker() {
    let checked = (|| -> Option<()> {
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let j1 = JobId::const_new::<1>();
        let tag = GuardTag::const_new::<1>();
        let mut coord2 = Coordinator::new(
            InMemoryEventLogStore::new(),
            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
            crate::OrderedWorkerPort::new(MockWorker::default()),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            ContextStore::new(),
        );
        assert!(
            coord2.start_session(SessionId::const_new::<85>(), wf, Context::empty(), tag).is_ok()
        );
        assert_eq!(coord2.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord2.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(
            coord2.worker_mut().enqueue_sequenced_report(crate::SequencedWorkerReport {
                seq: crate::JobReportSeq::const_new::<1>(),
                report: WorkerReport::Failed { job: j1, reason: FailureKind::TimedOut },
            }),
            Ok(())
        );
        assert_eq!(coord2.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        let cap = symbiote_kernel::MAX_LATE_NOTIFICATIONS_PER_JOB as u64;
        for s in 2u64..=(cap + 1) {
            assert_eq!(
                coord2.worker_mut().enqueue_sequenced_report(crate::SequencedWorkerReport {
                    seq: crate::JobReportSeq::try_from_u64(s)?,
                    report: WorkerReport::LateNotification { job: j1, detail: format!("late-{s}") },
                }),
                Ok(())
            );
            assert_eq!(coord2.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        }
        // Next LateNotification exceeds MAX_LATE_NOTIFICATIONS_PER_JOB and is dropped.
        assert_eq!(
            coord2.worker_mut().enqueue_sequenced_report(crate::SequencedWorkerReport {
                seq: crate::JobReportSeq::try_from_u64(cap + 2)?,
                report: WorkerReport::LateNotification {
                    job: j1,
                    detail: "capped-drop".to_owned(),
                },
            }),
            Ok(())
        );
        assert_eq!(coord2.tick().map(|o| o.kind()), Ok(TickKind::Idle));
        let rec2 = Coordinator::try_recover_with_context_sink(
            coord2.store().clone(),
            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
            crate::OrderedWorkerPort::new(MockWorker::default()),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            coord2.contexts().clone(),
            crate::event_store::NoopContextSink,
        )
        .ok()?;
        assert_eq!(
            rec2.worker().orderer().next_expected_seq(j1),
            crate::JobReportSeq::try_from_u64(cap + 3)
        );
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[derive(Clone)]
struct FailCursorStore {
    inner: InMemoryEventLogStore,
    fail_cursor: bool,
}

impl EventLogStore for FailCursorStore {
    fn load_snapshot(&self) -> Result<crate::EventLogSnapshot, StoreError> {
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
        metadata: &crate::AcceptedReportMetadata,
    ) -> Result<(), StoreError> {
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
        if self.fail_cursor {
            return Err(StoreError::Io {
                op: crate::StoreIoOp::WriteFile,
                kind: crate::StoreIoErrorKind::Interrupted,
            });
        }
        self.inner.persist_job_report_cursor(job, cursor)
    }
    fn job_report_cursors(&self) -> std::collections::BTreeMap<JobId, crate::JobReportCursor> {
        self.inner.job_report_cursors()
    }
}

type FailCursorCoord = Coordinator<
    String,
    FailCursorStore,
    InMemoryPatternCatalog<CapabilityId, GuardTag>,
    crate::OrderedWorkerPort<DurableMockWorker, String>,
    DeterministicEnv,
>;

fn setup_capped_late_notification_session() -> Option<FailCursorCoord> {
    let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
    let j1 = JobId::const_new::<1>();
    let tag = GuardTag::const_new::<1>();
    let mut coord = Coordinator::new(
        FailCursorStore { inner: InMemoryEventLogStore::new(), fail_cursor: false },
        InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
        crate::OrderedWorkerPort::new(DurableMockWorker::default()),
        DeterministicEnv::new(),
        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
        ContextStore::new(),
    );
    coord.start_session(SessionId::const_new::<86>(), wf, Context::empty(), tag).ok()?;
    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
    coord
        .worker_mut()
        .enqueue_sequenced_report(crate::SequencedWorkerReport {
            seq: crate::JobReportSeq::const_new::<1>(),
            report: WorkerReport::Failed { job: j1, reason: FailureKind::TimedOut },
        })
        .ok()?;
    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
    let cap = symbiote_kernel::MAX_LATE_NOTIFICATIONS_PER_JOB as u64;
    for s in 2u64..=(cap + 1) {
        coord
            .worker_mut()
            .enqueue_sequenced_report(crate::SequencedWorkerReport {
                seq: crate::JobReportSeq::try_from_u64(s)?,
                report: WorkerReport::LateNotification { job: j1, detail: format!("late-{s}") },
            })
            .ok()?;
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
    }
    coord
        .worker_mut()
        .enqueue_sequenced_report(crate::SequencedWorkerReport {
            seq: crate::JobReportSeq::try_from_u64(cap + 2)?,
            report: WorkerReport::LateNotification { job: j1, detail: "capped-drop".to_owned() },
        })
        .ok()?;
    Some(coord)
}

#[test]
fn propagates_cursor_persistence_errors_on_capped_drop_during_tick_recovery_and_sync() {
    let checked = (|| -> Option<()> {
        let capped_seq = crate::JobReportSeq::try_from_u64(
            symbiote_kernel::MAX_LATE_NOTIFICATIONS_PER_JOB as u64 + 2,
        )?;
        let coord = setup_capped_late_notification_session()?;
        let mut unacked_worker = coord.worker().clone();
        assert!(unacked_worker.poll_durable_report().is_some());

        // 1. Recovery path propagates cursor persistence error and keeps report unacknowledged.
        let mut failing_store = coord.store().clone();
        failing_store.fail_cursor = true;
        let Err((returned_w, rec_err)) = Coordinator::try_recover_with_context_sink(
            failing_store.clone(),
            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
            unacked_worker.clone(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            coord.contexts().clone(),
            crate::event_store::NoopContextSink,
        ) else {
            return None;
        };
        assert!(matches!(rec_err, RuntimeError::Store(StoreError::Io { .. })));
        assert_eq!(returned_w.unacknowledged_report_seq(), Some(capped_seq));

        // 2. tick() capped-drop path propagates cursor persistence error without acknowledging.
        let mut tick_coord = Coordinator::try_recover_with_context_sink(
            failing_store.clone(),
            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
            coord.worker().clone(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            coord.contexts().clone(),
            crate::event_store::NoopContextSink,
        )
        .ok()?;
        assert!(matches!(tick_coord.tick(), Err(RuntimeError::Store(StoreError::Io { .. }))));
        assert_eq!(tick_coord.worker().unacknowledged_report_seq(), Some(capped_seq));

        // 3. sync_worker_after_mut path (via worker_mut() + tick()) propagates cursor error.
        let mut sync_coord = Coordinator::try_recover_with_context_sink(
            failing_store,
            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
            crate::OrderedWorkerPort::new(DurableMockWorker::default()),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            coord.contexts().clone(),
            crate::event_store::NoopContextSink,
        )
        .ok()?;
        *sync_coord.worker_mut() = unacked_worker;
        assert!(matches!(sync_coord.tick(), Err(RuntimeError::Store(StoreError::Io { .. }))));
        assert_eq!(sync_coord.worker().unacknowledged_report_seq(), Some(capped_seq));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn swapped_ordered_worker_advances_cursor_when_buffered_report_commits() {
    let checked = (|| -> Option<()> {
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let j1 = JobId::const_new::<1>();
        let tag = GuardTag::const_new::<1>();
        let mut coord = Coordinator::new(
            InMemoryEventLogStore::new(),
            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
            crate::OrderedWorkerPort::new(DurableMockWorker::default()),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            ContextStore::new(),
        );
        drop(coord.start_session(SessionId::const_new::<89>(), wf, Context::empty(), tag).ok()?);
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

        // W1 holds unacknowledged Started(seq=1).
        let mut w1 = coord.worker().clone();
        w1.enqueue_sequenced_report(crate::SequencedWorkerReport {
            seq: crate::JobReportSeq::const_new::<1>(),
            report: WorkerReport::Started { job: j1 },
        })
        .ok()?;
        assert!(w1.poll_durable_report().is_some());

        // W2 is a replacement ordered wrapper with Succeeded(seq=2) buffered ahead.
        let mut w2 = coord.worker().clone();
        w2.enqueue_sequenced_report(crate::SequencedWorkerReport {
            seq: crate::JobReportSeq::const_new::<2>(),
            report: WorkerReport::Succeeded {
                job: j1,
                outcome: tag,
                context_delta: vec!["ok".to_owned()],
                expansion: None,
            },
        })
        .ok()?;

        let mut rec = Coordinator::try_recover_with_context_sink(
            coord.store().clone(),
            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
            w1,
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            coord.contexts().clone(),
            crate::event_store::NoopContextSink,
        )
        .ok()?;
        *rec.worker_mut() = w2;

        // Tick 1 commits W1's Started(1) and advances W2's cursor to 2, releasing seq=2.
        assert_eq!(rec.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(rec.view().job(j1).map(JobRecord::phase), Some(JobPhase::Running));
        // Tick 2 commits W2's released Succeeded(2); Tick 3 completes.
        assert_eq!(rec.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(rec.view().job(j1).map(JobRecord::phase), Some(JobPhase::Succeeded));
        assert_eq!(rec.tick().map(|o| o.kind()), Ok(TickKind::Completed));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn verify_recovered_contexts_against_sink_reports_missing_context_id() {
    let checked = (|| -> Option<()> {
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let tag = GuardTag::const_new::<1>();
        let mut coord = make_coordinator(1);
        drop(coord.start_session(SessionId::const_new::<97>(), wf, Context::empty(), tag).ok()?);
        let mut sink = crate::event_store::NoopContextSink;
        let err = crate::coordinator::verify_recovered_contexts_against_sink(
            coord.view(),
            &ContextStore::<String>::new(),
            &mut sink,
        );
        assert!(matches!(err, Err(RuntimeError::IncompleteContextRecovery(_))));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}
