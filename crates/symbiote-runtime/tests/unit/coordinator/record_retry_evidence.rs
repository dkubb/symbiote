use super::*;

#[test]
fn rejects_foreign_bound_worker() {
    let checked = (|| -> Option<()> {
        let mut a = make_running_durable_session(SessionId::const_new::<122>(), "goal-a")?;
        let b = make_running_durable_session(SessionId::const_new::<123>(), "goal-b")?;
        let binding_a = a.session_binding()?;
        let binding_b = b.session_binding()?;
        *a.worker_mut() = b.worker().clone();
        let evidence = RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<12>());
        assert_eq!(
            a.record_retry_evidence(JobId::const_new::<1>(), evidence),
            Err(RuntimeError::WorkerSessionMismatch {
                expected: Some(binding_a),
                actual: binding_b,
            })
        );
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn persists_evidence_for_in_doubt_job_and_enforces_preconditions() {
    let checked = (|| -> Option<()> {
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let mut coord = Coordinator::new(
            FailingStore::new(false, false, false),
            InMemoryPatternCatalog::new(),
            MockWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            ContextStore::new(),
        );
        drop(
            coord
                .start_session(
                    SessionId::const_new::<1>(),
                    wf,
                    Context::empty(),
                    GuardTag::const_new::<1>(),
                )
                .ok()?,
        );
        // CreateJob + SubmitJob -> Job 1 is Submitted.
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        let j1 = JobId::const_new::<1>();
        let evidence = RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<11>());

        // Non-InDoubt job is refused cleanly by the kernel.
        assert!(matches!(
            coord.record_retry_evidence(j1, evidence),
            Err(RuntimeError::Refused { .. })
        ));

        // Mark InDoubt, test store failure rollback, then succeed and retry.
        assert!(coord.mark_in_doubt(j1).is_ok());
        coord.store_mut().fail_accept = true;
        assert!(matches!(coord.record_retry_evidence(j1, evidence), Err(RuntimeError::Store(_))));
        coord.store_mut().fail_accept = false;
        let recorded = coord.record_retry_evidence(j1, evidence).ok()?;
        assert!(matches!(
            recorded.payload(),
            Fact::RetryEvidenceRecorded { job, evidence: recorded_ev, .. }
                if *job == j1 && *recorded_ev == evidence
        ));
        assert_eq!(coord.view().retry_evidence(j1, recorded.id()), Some(&evidence));
        assert!(coord.retry_job(j1, recorded.id()).is_ok());

        // Pending dispatch failure blocks record_retry_evidence until flushed.
        let failing_worker =
            MockWorker { reject_dispatch: Some("offline".to_owned()), ..MockWorker::default() };
        let mut fail_coord = Coordinator::new(
            InMemoryEventLogStore::new(),
            InMemoryPatternCatalog::new(),
            failing_worker,
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            ContextStore::new(),
        );
        let wf2 = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        drop(
            fail_coord
                .start_session(
                    SessionId::const_new::<1>(),
                    wf2,
                    Context::empty(),
                    GuardTag::const_new::<1>(),
                )
                .ok()?,
        );
        assert_eq!(fail_coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert!(matches!(fail_coord.tick(), Err(RuntimeError::Worker(_))));
        assert_eq!(
            fail_coord.record_retry_evidence(j1, evidence),
            Err(RuntimeError::PendingDispatchFailure(j1))
        );
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn rejects_record_retry_evidence_while_pending_report_awaits_flush() {
    let checked = (|| -> Option<()> {
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let j1 = JobId::const_new::<1>();
        let evidence = RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<11>());
        let mut pending_coord = Coordinator::new(
            FailingStore::new(false, false, false),
            InMemoryPatternCatalog::new(),
            MockWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            ContextStore::new(),
        );
        drop(
            pending_coord
                .start_session(
                    SessionId::const_new::<2>(),
                    wf,
                    Context::empty(),
                    GuardTag::const_new::<1>(),
                )
                .ok()?,
        );
        assert_eq!(pending_coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(pending_coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert!(pending_coord.mark_in_doubt(j1).is_ok());
        pending_coord.worker_mut().reports.push_back(WorkerReport::Reconciled { job: j1 });
        pending_coord.store_mut().fail_accept = true;
        assert!(matches!(pending_coord.tick(), Err(RuntimeError::Store(_))));
        pending_coord.store_mut().fail_accept = false;
        assert_eq!(
            pending_coord.record_retry_evidence(j1, evidence),
            Err(RuntimeError::PendingWorkerReport(j1))
        );
        assert_eq!(pending_coord.view().job(j1).map(JobRecord::phase), Some(JobPhase::InDoubt));
        assert_eq!(pending_coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(pending_coord.view().job(j1).map(JobRecord::phase), Some(JobPhase::Running));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

struct OwnedInDoubtWorker {
    reports: VecDeque<WorkerReport<String>>,
    owned_job: Option<JobId>,
}

impl WorkerPort<String> for OwnedInDoubtWorker {
    fn dispatch(&mut self, job: DispatchedJob<String>) -> Result<(), WorkerError> {
        self.owned_job = Some(job.job_id);
        Ok(())
    }

    fn send_cancel(&mut self, _job: JobId, _signal: crate::CancelSignal) {}

    fn producer_provenance(&self, _job: &DispatchedJob<String>) -> crate::ProducerProvenance {
        crate::ProducerProvenance::Synthetic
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
        if self.owned_job == Some(job) {
            WorkerJobOwnership::Owned
        } else {
            WorkerJobOwnership::Unknown
        }
    }

    fn session_binding(&self) -> Option<SessionBinding> {
        None
    }

    fn bind_session(&mut self, _binding: SessionBinding) -> Result<(), WorkerSessionError> {
        Ok(())
    }

    impl_unit_retaining_worker_tail!(String);
}

#[test]
fn rejects_record_retry_evidence_and_retry_job_while_worker_still_owns_job() {
    let checked = (|| -> Option<()> {
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let tag = GuardTag::const_new::<1>();
        let j1 = JobId::const_new::<1>();
        let j2 = JobId::const_new::<2>();
        let evidence = RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<42>());

        let mut coord = Coordinator::new(
            InMemoryEventLogStore::new(),
            InMemoryPatternCatalog::new(),
            OwnedInDoubtWorker { reports: VecDeque::new(), owned_job: None },
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
            ContextStore::new(),
        );
        drop(coord.start_session(SessionId::const_new::<1>(), wf, Context::empty(), tag).ok()?);
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

        // Worker reports InDoubt + RetryEvidence while still retaining ownership of j1.
        coord.worker_mut().reports.push_back(WorkerReport::InDoubt { job: j1 });
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.view().job(j1).map(JobRecord::phase), Some(JobPhase::InDoubt));

        // Direct record_retry_evidence must fail closed without consuming an EventId.
        let events_before = coord.view().event_log().accepted().len();
        let rejected_before = coord.view().event_log().rejected().len();
        assert_eq!(
            coord.record_retry_evidence(j1, evidence),
            Err(RuntimeError::WorkerStillOwnsJob(j1))
        );
        assert_eq!(coord.view().event_log().accepted().len(), events_before);
        assert_eq!(coord.view().event_log().rejected().len(), rejected_before);

        // Even after WorkerReport::RetryEvidence persists evidence, retry_job must
        // fail closed while worker still owns j1 without leaking JobId 2.
        coord.worker_mut().reports.push_back(WorkerReport::RetryEvidence { job: j1, evidence });
        let TickOutcome::Progressed(ev_acc) = coord.tick().ok()? else {
            return None;
        };
        assert_eq!(coord.retry_job(j1, ev_acc.id()), Err(RuntimeError::WorkerStillOwnsJob(j1)));
        assert_eq!(coord.view().job(j1).map(JobRecord::phase), Some(JobPhase::InDoubt));
        assert_eq!(coord.view().job(j2), None);

        // Once worker releases ownership, retry_job succeeds with replacement JobId 2.
        coord.worker_mut().owned_job = None;
        let retried = coord.retry_job(j1, ev_acc.id()).ok()?;
        assert!(matches!(
            retried.payload(),
            Fact::JobRetried { superseded, replacement, .. }
                if *superseded == j1 && *replacement == j2
        ));
        assert_eq!(coord.view().job(j1).map(JobRecord::phase), Some(JobPhase::Retried));
        assert_eq!(coord.view().job(j2).map(JobRecord::phase), Some(JobPhase::Created));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}
