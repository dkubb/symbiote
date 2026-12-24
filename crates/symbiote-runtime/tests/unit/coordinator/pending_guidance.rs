use super::*;
use crate::SteeringGuidance;

#[test]
fn returns_buffered_guidance_in_fifo_order_across_with_artifact_store_and_recovery() {
    let checked = (|| -> Option<()> {
        let tag = GuardTag::const_new::<1>();
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let mut coord = Coordinator::new(
            InMemoryEventLogStore::new(),
            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
            MockWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            ContextStore::<String>::new(),
        );
        drop(coord.start_session(SessionId::const_new::<504>(), wf, Context::empty(), tag).ok()?);
        let g1 = SteeringGuidance::try_new("first".to_owned()).ok()?;
        let g2 = SteeringGuidance::try_new("second".to_owned()).ok()?;
        drop(coord.inject_guidance(g1.clone()).ok()?);
        drop(coord.inject_guidance(g2.clone()).ok()?);
        let coord = coord.with_artifact_store(crate::InMemoryArtifactStore::new());
        assert_eq!(coord.pending_guidance(), &[g1.clone(), g2.clone()]);

        let recovered = Coordinator::recover(
            coord.store().clone(),
            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
            MockWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            coord.contexts().clone(),
        )
        .ok()?;
        assert_eq!(recovered.pending_guidance(), &[g1, g2]);
        Some(())
    })();
    assert_eq!(checked, Some(()));
}
