use super::*;

#[test]
fn drains_in_flight_job_without_submitting_queued_created_jobs() {
    let checked = (|| -> Option<()> {
        let wf =
            sequence(vec![CapabilityId::const_new::<1>(), CapabilityId::const_new::<2>()]).ok()?;
        let mut coord = Coordinator::new(
            InMemoryEventLogStore::new(),
            InMemoryPatternCatalog::new(),
            MockWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
            ContextStore::new(),
        );
        let tag = GuardTag::const_new::<1>();
        drop(coord.start_session(SessionId::const_new::<1>(), wf, Context::empty(), tag).ok()?);

        // Create and submit Job 1 via normal ticks.
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.worker().dispatched.len(), 1);
        let j1 = JobId::const_new::<1>();

        // While Job 1 is Submitted with no report yet, tick_drain_only returns Blocked.
        assert_eq!(
            coord.tick_drain_only(),
            Ok(TickOutcome::Blocked(
                BlockedCounts::try_new(
                    AdmissionCount::const_new::<1>(),
                    CreatedJobCount::const_new::<0>(),
                )
                .ok()?
            ))
        );

        // Deliver Started and Succeeded for Job 1 during drain-only mode.
        coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
        coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
            job: j1,
            outcome: tag,
            context_delta: vec!["step-1".to_owned()],
            expansion: None,
        });
        assert_eq!(coord.tick_drain_only().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick_drain_only().map(|o| o.kind()), Ok(TickKind::Progressed));
        // Materializes step-2 as Created (structural step), then refuses submission!
        assert_eq!(coord.tick_drain_only().map(|o| o.kind()), Ok(TickKind::Progressed));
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
        assert_eq!(coord.worker().dispatched.len(), 1);
        assert_eq!(
            coord.view().job(JobId::const_new::<2>()).map(JobRecord::phase),
            Some(JobPhase::Created)
        );

        // Store failure propagates cleanly from tick_drain_only.
        let mut failing = Coordinator::new(
            FailingStore::new(false, false, false),
            InMemoryPatternCatalog::new(),
            MockWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            ContextStore::new(),
        );
        let one_wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        drop(
            failing
                .start_session(SessionId::const_new::<2>(), one_wf, Context::empty(), tag)
                .ok()?,
        );
        // Exercise Progressed, Blocked, and Store-error outcomes on the same Coordinator type.
        assert_eq!(failing.tick_drain_only().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(failing.tick_drain_only().map(|o| o.kind()), Ok(TickKind::Blocked));
        assert_eq!(failing.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        failing.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
        failing.store_mut().fail_accept = true;
        assert!(matches!(failing.tick_drain_only(), Err(RuntimeError::Store(_))));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}
