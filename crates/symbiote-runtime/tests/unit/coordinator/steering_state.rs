use super::*;
use crate::CoordinatorSteeringState;

#[test]
fn defaults_to_running_and_reflects_durable_pause_resume_transitions() {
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
        assert_eq!(coord.steering_state(), CoordinatorSteeringState::Running);
        assert!(matches!(
            coord.pause_admissions(),
            Err(RuntimeError::Refused {
                refusal: symbiote_event_log::Refusal::DomainRejected(
                    KernelError::SessionNotStarted
                ),
                ..
            })
        ));
        drop(coord.start_session(SessionId::const_new::<500>(), wf, Context::empty(), tag).ok()?);
        assert!(matches!(coord.pause_admissions().ok()?.payload(), Fact::AdmissionsPaused { .. }));
        assert_eq!(coord.steering_state(), CoordinatorSteeringState::Paused);
        assert!(matches!(
            coord.resume_admissions().ok()?.payload(),
            Fact::AdmissionsResumed { .. }
        ));
        assert_eq!(coord.steering_state(), CoordinatorSteeringState::Running);
        Some(())
    })();
    assert_eq!(checked, Some(()));
}
