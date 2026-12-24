use super::*;

#[test]
fn reflects_configured_and_recovered_persisted_salt() {
    let checked = (|| -> Option<()> {
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let tag = GuardTag::const_new::<1>();
        let sid = SessionId::const_new::<84>();
        let salt = crate::domain::SessionRunSalt::const_new::<99>();

        let unsalted = Coordinator::new(
            InMemoryEventLogStore::new(),
            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
            DurableMockWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            ContextStore::<String>::new(),
        );
        assert_eq!(unsalted.run_salt(), None);

        let mut salted = unsalted.with_run_salt(salt).ok()?;
        assert_eq!(salted.run_salt(), Some(salt));
        drop(salted.start_session(sid, wf, Context::empty(), tag).ok()?);
        assert_eq!(salted.run_salt(), Some(salt));

        let recovered = Coordinator::recover(
            salted.store().clone(),
            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
            salted.worker().clone(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            salted.contexts().clone(),
        )
        .ok()?;
        assert_eq!(recovered.run_salt(), Some(salt));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}
