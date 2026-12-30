use super::*;

/// Bound to `spec/features/runtime.feature` (`@RT-20`).
#[test]
fn distinguishes_not_done_from_a_failed_provider_after_recovery() {
    let checked = (|| -> Option<()> {
        let job = JobId::const_new::<1>();
        let replacement = JobId::const_new::<2>();
        let mut coord = make_coordinator(1);
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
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
        for _ in 0..2 {
            assert_eq!(coord.tick().ok()?.kind(), TickKind::Progressed);
        }
        coord
            .worker_mut()
            .reports
            .push_back(WorkerReport::Failed { job, reason: FailureKind::CapabilityError });
        let TickOutcome::Progressed(failed) = coord.tick().ok()? else { return None };
        let mut recovered = Coordinator::recover(
            coord.store().clone(),
            InMemoryPatternCatalog::new(),
            MockWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            coord.contexts().clone(),
        )
        .ok()?;
        assert!(!recovered.store().accepted_report_metadata(failed.id())?.is_not_done(job));

        let retry = recovered.retry_job(job, failed.id()).ok()?;

        assert!(
            matches!(retry.payload(), Fact::JobRetried { superseded, replacement: id, evidence_event, .. }
            if *superseded == job && *id == replacement && *evidence_event == failed.id())
        );
        assert_eq!(recovered.view().admission_count(), 0);
        let not_done = WorkerReport::NotDone { job: replacement };
        assert!(not_done.is_terminal());
        recovered.worker_mut().reports.push_back(not_done.clone());
        assert_eq!(recovered.tick().ok()?.kind(), TickKind::ReportRefused);
        assert_eq!(recovered.view().job(replacement)?.phase(), JobPhase::Created);
        assert_eq!(recovered.tick().ok()?.kind(), TickKind::Progressed);
        recovered.worker_mut().reports.push_back(not_done.clone());
        let TickOutcome::Progressed(stop) = recovered.tick().ok()? else { return None };
        let meta = recovered.store().accepted_report_metadata(stop.id())?;
        assert!(meta.is_not_done(replacement));
        assert!(!meta.is_not_done(job));
        let recorded = |report| {
            crate::coordinator::is_unacknowledged_report_already_persisted(
                &recovered.persisted,
                &recovered.catalog,
                &recovered.contexts,
                &BTreeMap::new(),
                &BTreeMap::new(),
                &report,
            )
        };
        assert!(recorded(not_done));
        assert!(!recorded(WorkerReport::NotDone { job }));
        assert_eq!(recovered.view().job(replacement)?.phase(), JobPhase::Failed);
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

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
