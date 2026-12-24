use super::*;
use crate::{CoordinatorSteeringState, SteeringGuidance};

#[test]
fn resumes_submission_and_delivers_pending_guidance() {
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
        drop(coord.start_session(SessionId::const_new::<502>(), wf, Context::empty(), tag).ok()?);
        drop(coord.pause_admissions().ok()?);
        let g1 = SteeringGuidance::try_new("stay focused".to_owned()).ok()?;
        drop(coord.inject_guidance(g1).ok()?);
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Blocked));
        assert_eq!(coord.pending_guidance().len(), 1);

        drop(coord.resume_admissions().ok()?);
        assert_eq!(coord.steering_state(), CoordinatorSteeringState::Running);
        // Guidance is durably consumed on JobSubmitted and delivered to worker.
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.pending_guidance(), []);
        assert_eq!(coord.worker().dispatched.len(), 1);
        Some(())
    })();
    assert_eq!(checked, Some(()));
}
