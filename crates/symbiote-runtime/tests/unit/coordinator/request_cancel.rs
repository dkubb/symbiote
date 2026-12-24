use super::*;

#[test]
fn blocks_request_cancel_while_premature_cancel_ack_refusal_awaits_flush() {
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
        coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.view().job(j1).map(JobRecord::phase), Some(JobPhase::Running));

        // Premature CancelAcknowledged hits transient refusal persistence failure.
        let bogus_ev = EventId::try_new(9, 1).ok()?;
        coord
            .worker_mut()
            .reports
            .push_back(WorkerReport::CancelAcknowledged { job: j1, cancel_event: bogus_ev });
        coord.store_mut().fail_reject = true;
        assert!(matches!(coord.tick(), Err(RuntimeError::Store(_))));
        assert!(coord.pending_reports.front().is_some());
        coord.store_mut().fail_reject = false;

        // request_cancel must fail closed without notifying worker or mutating state.
        assert_eq!(coord.request_cancel(j1), Err(RuntimeError::PendingWorkerReport(j1)));
        assert_eq!(coord.worker().cancelled, Vec::new());
        assert_eq!(coord.view().job(j1).map(JobRecord::is_cancel_requested), Some(false));

        // Flushing first preserves the CancelNotRequested refusal, then allows
        // request_cancel and a racing Succeeded report to complete cleanly.
        let expected_refusal =
            ReportRefusalReason::DomainRejected(KernelError::CancelNotRequested(j1));
        assert!(matches!(
            coord.tick(),
            Ok(TickOutcome::ReportRefused { ref reason, .. })
                if *reason == expected_refusal
        ));
        assert!(coord.request_cancel(j1).is_ok());
        assert_eq!(coord.worker().cancelled, vec![j1]);
        coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
            job: j1,
            outcome: tag,
            context_delta: vec!["race-won".to_owned()],
            expansion: None,
        });
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Completed));
        assert_eq!(coord.view().job(j1).map(JobRecord::phase), Some(JobPhase::Succeeded));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}
