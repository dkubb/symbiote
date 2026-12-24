use super::*;

fn start_salted_run(salt: Option<crate::domain::SessionRunSalt>) -> Option<DurableCoord> {
    let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
    let tag = GuardTag::const_new::<1>();
    let sid = SessionId::const_new::<1>();
    let base = Coordinator::new(
        InMemoryEventLogStore::new(),
        InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
        DurableMockWorker::default(),
        DeterministicEnv::new(),
        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
        ContextStore::new(),
    );
    let mut coord = match salt {
        Some(s) => base.with_run_salt(s).ok()?,
        None => base,
    };
    assert_eq!(coord.run_salt(), salt);
    drop(coord.start_session(sid, wf, Context::empty(), tag).ok()?);
    Some(coord)
}

#[test]
fn disambiguates_identical_independent_runs() {
    let checked = (|| -> Option<()> {
        let salt_1 = crate::domain::SessionRunSalt::const_new::<1>();
        let salt_2 = crate::domain::SessionRunSalt::const_new::<2>();
        let run_1 = start_salted_run(Some(salt_1))?;
        let run_2 = start_salted_run(Some(salt_2))?;
        let unsalted = start_salted_run(None)?;

        let (b1, b2, b0) =
            (run_1.session_binding()?, run_2.session_binding()?, unsalted.session_binding()?);
        assert_ne!(b1, b2);
        assert_ne!(b1, b0);
        assert_ne!(b2, b0);

        assert_eq!(
            DurableCoord::verify_worker_binding(run_2.store(), run_2.contexts(), run_1.worker(),),
            Err(RuntimeError::WorkerSessionMismatch { expected: Some(b2), actual: b1 })
        );
        assert_eq!(
            Coordinator::recover(
                run_1.store().clone(),
                InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                unsalted.worker().clone(),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                run_1.contexts().clone(),
            )
            .err(),
            Some(RuntimeError::WorkerSessionMismatch { expected: Some(b1), actual: b0 })
        );
        assert_eq!(
            Coordinator::recover(
                unsalted.store().clone(),
                InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                run_1.worker().clone(),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                unsalted.contexts().clone(),
            )
            .err(),
            Some(RuntimeError::WorkerSessionMismatch { expected: Some(b0), actual: b1 })
        );
        assert_eq!(
            DurableCoord::verify_worker_binding(run_1.store(), run_1.contexts(), run_1.worker(),),
            Ok(Some(b1))
        );
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn rejects_reconfiguration_after_start_and_recovery() {
    let checked = (|| -> Option<()> {
        let salt_1 = crate::domain::SessionRunSalt::const_new::<1>();
        let salt_2 = crate::domain::SessionRunSalt::const_new::<2>();
        let run_1 = start_salted_run(Some(salt_1))?;
        let b1 = run_1.session_binding()?;
        let rec_1 = Coordinator::recover(
            run_1.store().clone(),
            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
            run_1.worker().clone(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            run_1.contexts().clone(),
        )
        .ok()?;
        assert_eq!(rec_1.run_salt(), Some(salt_1));
        assert_eq!(rec_1.session_binding(), Some(b1));
        assert_eq!(
            rec_1.with_run_salt(salt_2).err(),
            Some(RuntimeError::Kernel(KernelError::SessionAlreadyStarted))
        );
        assert_eq!(
            run_1.with_run_salt(salt_2).err(),
            Some(RuntimeError::Kernel(KernelError::SessionAlreadyStarted))
        );
        Some(())
    })();
    assert_eq!(checked, Some(()));
}
