use super::*;
use crate::CoordinatorSteeringState;

#[test]
fn pauses_job_submission_while_draining_in_flight_reports_and_survives_recovery() {
    let checked = (|| -> Option<()> {
        let tag = GuardTag::const_new::<1>();
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let mut coord = Coordinator::new(
            InMemoryEventLogStore::new(),
            InMemoryPatternCatalog::new(),
            MockWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            ContextStore::<String>::new(),
        );
        drop(coord.start_session(SessionId::const_new::<501>(), wf, Context::empty(), tag).ok()?);
        drop(coord.pause_admissions().ok()?);
        assert_eq!(coord.steering_state(), CoordinatorSteeringState::Paused);
        // Materialize atomic transition -> JobCreated.
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        // Submission is withheld while paused.
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Blocked));
        assert_eq!(coord.worker().dispatched.len(), 0);

        // Recover from the persisted store and verify Paused state survives restart.
        let store = coord.store().clone();
        let contexts = coord.contexts().clone();
        let mut recovered = Coordinator::recover(
            store,
            InMemoryPatternCatalog::new(),
            MockWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            contexts,
        )
        .ok()?;
        assert_eq!(recovered.steering_state(), CoordinatorSteeringState::Paused);
        assert_eq!(recovered.tick().map(|o| o.kind()), Ok(TickKind::Blocked));
        assert_eq!(recovered.worker().dispatched.len(), 0);
        Some(())
    })();
    assert_eq!(checked, Some(()));
}
