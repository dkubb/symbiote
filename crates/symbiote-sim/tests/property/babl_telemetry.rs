use proptest::prelude::*;
use symbiote_atlas::InMemoryPatternCatalog;
use symbiote_babl::SignalLog;
use symbiote_context::ContextStore;
use symbiote_kernel::CapabilityId;
use symbiote_petri::GuardTag;
use symbiote_runtime::{Coordinator, DeterministicEnv, InMemoryEventLogStore, resolve_commit_oid};
use symbiote_scheduler::{Capacity, CausalFifoRanker, SchedulerPolicy};

use super::{
    run_babl_telemetry_observation_scenario, step_babl_sim_tick,
    verify_direct_observed_to_accepted_refused,
};
use crate::{FaultProfile, SimSeed, SimWorker};

mod babl_telemetry {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(8))]

        #[test]
        fn telemetry_observation_scenario_is_deterministic_and_enforces_observed_boundary(
            seed in 1u64..=1_000,
        ) {
            let a = run_babl_telemetry_observation_scenario(seed);
            let b = run_babl_telemetry_observation_scenario(seed);
            prop_assert_eq!(a, b);
            prop_assert!(a.soft_limit_events >= 1);
            prop_assert!(a.operational_events >= 2);
            prop_assert_eq!(a.auto_accept_refusals, 2);
            prop_assert!(a.direct_transition_refused);
            prop_assert!(a.durable_replay_matched);

            if let Some(oid) = resolve_commit_oid(None) {
                let mut empty = SignalLog::with_defaults();
                prop_assert!(!verify_direct_observed_to_accepted_refused(&mut empty, oid.clone()));
                let mut idle_coord = Coordinator::new(
                    InMemoryEventLogStore::new(),
                    InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                    SimWorker::new(SimSeed(seed), FaultProfile::clean()),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    ContextStore::new(),
                );
                let mut seq = 1u64;
                let mut parent = None;
                prop_assert!(!step_babl_sim_tick(
                    &mut idle_coord,
                    &oid,
                    &mut empty,
                    &mut seq,
                    &mut parent,
                ));
            }
        }
    }
}
