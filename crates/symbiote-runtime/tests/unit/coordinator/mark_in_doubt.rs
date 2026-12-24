use super::*;

#[test]
fn rejects_mark_in_doubt_while_pending_report_or_worker_owns_job() {
    let checked = (|| -> Option<()> {
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let tag = GuardTag::const_new::<1>();
        let j1 = JobId::const_new::<1>();

        // 1. Buffered pending_report (non-owning MockWorker after StoreError).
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
                .start_session(SessionId::const_new::<1>(), wf.clone(), Context::empty(), tag)
                .ok()?,
        );
        // Created job refuses mark_in_doubt via kernel.
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert!(matches!(coord.mark_in_doubt(j1), Err(RuntimeError::Refused { .. })));

        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
            job: j1,
            outcome: tag,
            context_delta: vec!["buffered".to_owned()],
            expansion: None,
        });
        coord.store_mut().fail_accept = true;
        assert!(matches!(coord.tick(), Err(RuntimeError::Store(_))));
        assert!(coord.pending_reports.front().is_some());
        coord.store_mut().fail_accept = false;

        // Must fail closed with PendingWorkerReport so buffered JobSucceeded is preserved.
        assert_eq!(coord.mark_in_doubt(j1), Err(RuntimeError::PendingWorkerReport(j1)));
        assert_eq!(coord.view().job(j1).map(JobRecord::phase), Some(JobPhase::Running));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.view().job(j1).map(JobRecord::phase), Some(JobPhase::Succeeded));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Completed));

        // 2. Worker-owned job (DurableMockWorker with unpolled JobSucceeded).
        let mut owned_coord = Coordinator::new(
            InMemoryEventLogStore::new(),
            InMemoryPatternCatalog::new(),
            DurableMockWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            ContextStore::new(),
        );
        drop(
            owned_coord
                .start_session(SessionId::const_new::<2>(), wf.clone(), Context::empty(), tag)
                .ok()?,
        );
        assert_eq!(owned_coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(owned_coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        owned_coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
        assert_eq!(owned_coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        owned_coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
            job: j1,
            outcome: tag,
            context_delta: vec!["owned".to_owned()],
            expansion: None,
        });
        assert_eq!(owned_coord.worker().job_ownership(j1), WorkerJobOwnership::Owned);

        assert_eq!(owned_coord.mark_in_doubt(j1), Err(RuntimeError::WorkerStillOwnsJob(j1)));
        assert_eq!(owned_coord.view().job(j1).map(JobRecord::phase), Some(JobPhase::Running));
        assert_eq!(owned_coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(owned_coord.view().job(j1).map(JobRecord::phase), Some(JobPhase::Succeeded));
        assert_eq!(owned_coord.tick().map(|o| o.kind()), Ok(TickKind::Completed));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn blocks_on_pending_dispatch_failure_and_clears_recovered_jobs_after_persist() {
    let checked = (|| -> Option<()> {
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let tag = GuardTag::const_new::<1>();
        let j1 = JobId::const_new::<1>();

        // 1. Pending dispatch failure blocks mark_in_doubt before kernel admission.
        let mut fail_dispatch = Coordinator::new(
            InMemoryEventLogStore::new(),
            InMemoryPatternCatalog::new(),
            MockWorker { reject_dispatch: Some("offline".to_owned()), ..MockWorker::default() },
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            ContextStore::new(),
        );
        drop(
            fail_dispatch
                .start_session(SessionId::const_new::<3>(), wf, Context::empty(), tag)
                .ok()?,
        );
        assert_eq!(fail_dispatch.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert!(matches!(fail_dispatch.tick(), Err(RuntimeError::Worker(_))));
        assert_eq!(fail_dispatch.mark_in_doubt(j1), Err(RuntimeError::PendingDispatchFailure(j1)));

        // 4. Recovered unowned job: store failure rolls back, success clears recovered_jobs
        //    so ReconcileRunning stays Running on subsequent ticks instead of re-entering InDoubt.
        let mut rec_store = FailingStore::new(false, false, false);
        rec_store.inner = fail_dispatch.store().clone();
        rec_store.fail_accept = true;
        let mut recovered = Coordinator::recover(
            rec_store,
            InMemoryPatternCatalog::new(),
            MockWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            fail_dispatch.contexts().clone(),
        )
        .ok()?;
        assert!(matches!(recovered.mark_in_doubt(j1), Err(RuntimeError::Store(_))));
        assert_eq!(recovered.view().job(j1).map(JobRecord::phase), Some(JobPhase::Submitted));

        recovered.store_mut().fail_accept = false;
        let marked = recovered.mark_in_doubt(j1).ok()?;
        assert!(matches!(marked.payload(), Fact::JobInDoubt { job, .. } if *job == j1));
        assert_eq!(recovered.view().job(j1).map(JobRecord::phase), Some(JobPhase::InDoubt));
        recovered.worker_mut().reports.push_back(WorkerReport::Reconciled { job: j1 });
        assert_eq!(recovered.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(recovered.view().job(j1).map(JobRecord::phase), Some(JobPhase::Running));
        // If mark_in_doubt failed to clear recovered_jobs, this tick would emit JobInDoubt!
        assert_eq!(recovered.tick().map(|o| o.kind()), Ok(TickKind::Blocked));
        assert_eq!(recovered.view().job(j1).map(JobRecord::phase), Some(JobPhase::Running));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}
