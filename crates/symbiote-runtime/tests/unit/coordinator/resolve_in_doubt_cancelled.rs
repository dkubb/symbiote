use super::*;

#[test]
fn rejects_foreign_bound_worker_and_propagates_store_persistence_error() {
    let checked = (|| -> Option<()> {
        let j1 = JobId::const_new::<1>();
        let mut a = make_running_durable_session(SessionId::const_new::<124>(), "goal-a")?;
        let b = make_running_durable_session(SessionId::const_new::<125>(), "goal-b")?;
        let binding_a = a.session_binding()?;
        let binding_b = b.session_binding()?;
        *a.worker_mut() = b.worker().clone();
        assert_eq!(
            a.resolve_in_doubt_cancelled(j1),
            Err(RuntimeError::WorkerSessionMismatch {
                expected: Some(binding_a),
                actual: binding_b,
            })
        );

        // Store persistence error propagates from resolve_in_doubt_cancelled.
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let tag = GuardTag::const_new::<1>();
        let mut coord = Coordinator::new(
            FailingStore::new(false, false, false),
            InMemoryPatternCatalog::new(),
            MockWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            ContextStore::new(),
        );
        drop(coord.start_session(SessionId::const_new::<126>(), wf, Context::empty(), tag).ok()?);
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        drop(coord.request_cancel(j1).ok()?);
        drop(coord.mark_in_doubt(j1).ok()?);
        coord.store_mut().fail_accept = true;
        assert!(matches!(coord.resolve_in_doubt_cancelled(j1), Err(RuntimeError::Store(_))));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn resolves_orphaned_cancelled_in_doubt_job_and_frees_capacity() {
    let checked = (|| -> Option<()> {
        let j1 = JobId::const_new::<1>();
        let mut before = make_running_durable_session(SessionId::const_new::<85>(), "g")?;
        assert_eq!(
            before.resolve_in_doubt_cancelled(j1),
            Err(RuntimeError::WorkerStillOwnsJob(j1))
        );
        drop(before.request_cancel(j1).ok()?);
        assert_eq!(
            before.resolve_in_doubt_cancelled(j1),
            Err(RuntimeError::WorkerStillOwnsJob(j1))
        );

        // Recover with a fresh unowning worker -> tick marks j1 InDoubt.
        let mut after = Coordinator::recover(
            before.store().clone(),
            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
            DurableMockWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            before.contexts().clone(),
        )
        .ok()?;
        assert_eq!(
            after.resolve_in_doubt_cancelled(j1),
            Err(RuntimeError::Kernel(KernelError::InvalidPhaseTransition {
                job: j1,
                phase: JobPhase::Running,
            }))
        );
        assert_eq!(after.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(after.view().job(j1).map(JobRecord::phase), Some(JobPhase::InDoubt));
        assert_eq!(after.view().job(j1).map(JobRecord::is_cancel_requested), Some(true));
        assert_eq!(after.view().admission_count(), 1);
        assert_eq!(
            after.resolve_in_doubt_cancelled(JobId::const_new::<99>()),
            Err(RuntimeError::Kernel(KernelError::UnknownJob(JobId::const_new::<99>())))
        );

        // Pending unacknowledged report blocks resolve_in_doubt_cancelled.
        after.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
        assert_eq!(
            after.worker_mut().poll_durable_report(),
            Some(WorkerReport::Started { job: j1 })
        );
        assert_eq!(
            after.resolve_in_doubt_cancelled(j1),
            Err(RuntimeError::PendingWorkerReport(j1))
        );
        assert_eq!(after.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));

        // Now resolve_in_doubt_cancelled terminates j1 as Cancelled and frees capacity.
        let cancelled = after.resolve_in_doubt_cancelled(j1).ok()?;
        assert!(matches!(
            cancelled.payload(),
            Fact::JobCancelled { job, .. } if *job == j1
        ));
        assert_eq!(after.view().job(j1).map(JobRecord::phase), Some(JobPhase::Cancelled));
        assert_eq!(after.view().admission_count(), 0);
        assert_eq!(
            after.resolve_in_doubt_cancelled(j1),
            Err(RuntimeError::Kernel(KernelError::InvalidPhaseTransition {
                job: j1,
                phase: JobPhase::Cancelled,
            }))
        );
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn rejects_uncancelled_in_doubt_job_with_cancel_not_requested() {
    let checked = (|| -> Option<()> {
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let tag = GuardTag::const_new::<1>();
        let j1 = JobId::const_new::<1>();
        let mut uncancelled = Coordinator::new(
            InMemoryEventLogStore::new(),
            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
            DurableMockWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            ContextStore::<String>::new(),
        );
        drop(
            uncancelled
                .start_session(SessionId::const_new::<86>(), wf, Context::empty(), tag)
                .ok()?,
        );
        assert_eq!(uncancelled.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(uncancelled.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        let mut uncancelled_rec = Coordinator::recover(
            uncancelled.store().clone(),
            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
            DurableMockWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            uncancelled.contexts().clone(),
        )
        .ok()?;
        assert_eq!(uncancelled_rec.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(
            uncancelled_rec.resolve_in_doubt_cancelled(j1),
            Err(RuntimeError::Kernel(KernelError::CancelNotRequested(j1)))
        );
        Some(())
    })();
    assert_eq!(checked, Some(()));
}
