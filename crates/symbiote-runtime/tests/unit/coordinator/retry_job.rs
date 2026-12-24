use super::*;

#[test]
fn rejects_retry_job_while_pending_report_awaits_flush_and_preserves_reconciliation() {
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
        drop(coord.start_session(SessionId::const_new::<1>(), wf, Context::empty(), tag).ok()?);
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        drop(coord.mark_in_doubt(j1).ok()?);
        let evidence = RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<77>());
        let ev_acc = coord.record_retry_evidence(j1, evidence).ok()?;

        // WorkerReport::Reconciled hits transient StoreError and buffers in pending_report.
        coord.worker_mut().reports.push_back(WorkerReport::Reconciled { job: j1 });
        coord.store_mut().fail_accept = true;
        assert!(matches!(coord.tick(), Err(RuntimeError::Store(_))));
        assert!(coord.pending_reports.front().is_some());
        coord.store_mut().fail_accept = false;

        // retry_job must fail closed with PendingWorkerReport without superseding j1
        // or allocating replacement JobId 2.
        assert_eq!(coord.retry_job(j1, ev_acc.id()), Err(RuntimeError::PendingWorkerReport(j1)));
        assert_eq!(coord.view().job(j1).map(JobRecord::phase), Some(JobPhase::InDoubt));
        assert_eq!(coord.view().job(JobId::const_new::<2>()), None);

        // Flushing pending_report via tick reconciles j1 back to Running and completes.
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.view().job(j1).map(JobRecord::phase), Some(JobPhase::Running));
        coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
            job: j1,
            outcome: tag,
            context_delta: vec!["reconciled".to_owned()],
            expansion: None,
        });
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Completed));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn rejects_foreign_bound_worker() {
    let checked = (|| -> Option<()> {
        let mut a = make_running_durable_session(SessionId::const_new::<120>(), "goal-a")?;
        let b = make_running_durable_session(SessionId::const_new::<121>(), "goal-b")?;
        let binding_a = a.session_binding()?;
        let binding_b = b.session_binding()?;
        *a.worker_mut() = b.worker().clone();
        assert_eq!(
            a.retry_job(JobId::const_new::<1>(), EventId::try_new(1, 1).ok()?),
            Err(RuntimeError::WorkerSessionMismatch {
                expected: Some(binding_a),
                actual: binding_b,
            })
        );
        Some(())
    })();
    assert_eq!(checked, Some(()));
}
