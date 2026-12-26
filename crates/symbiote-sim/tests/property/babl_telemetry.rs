use proptest::prelude::*;
use symbiote_atlas::InMemoryPatternCatalog;
use symbiote_babl::SignalLog;
use symbiote_context::ContextStore;
use symbiote_kernel::CapabilityId;
use symbiote_petri::GuardTag;
use symbiote_runtime::{
    Coordinator, DeterministicEnv, InMemoryEventLogStore, LogTailHealth, SignalLogStore as _,
    resolve_commit_oid,
};
use symbiote_scheduler::{Capacity, CausalFifoRanker, SchedulerPolicy};

use super::{
    SimSignalLogStore, run_babl_signal_store_fault_scenario,
    run_babl_telemetry_observation_scenario, step_babl_sim_tick,
    verify_direct_observed_to_accepted_refused,
};
use crate::{FaultProfile, SimSeed, SimWorker};

mod babl_telemetry {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(8))]

        #[test]
        fn telemetry_observation_and_signal_store_fault_scenarios_are_deterministic(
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

            let fa = run_babl_signal_store_fault_scenario(seed);
            let fb = run_babl_signal_store_fault_scenario(seed);
            prop_assert_eq!(fa, fb);
            prop_assert_eq!(fa.write_failures_recovered, 2);
            prop_assert_eq!(fa.lock_refusals_enforced, 1);
            prop_assert!(fa.torn_tail_recovered);
            prop_assert!(fa.rollback_poison_enforced);
            prop_assert!(fa.file_store_parity_passed);

            #[cfg(feature = "adapters")]
            {
                let ra = crate::run_babl_runner_orchestration_scenario(seed);
                let rb = crate::run_babl_runner_orchestration_scenario(seed);
                prop_assert_eq!(ra, rb);
                prop_assert!(ra.telemetry_events_emitted >= 1);
                prop_assert_eq!(ra.review_signals_recorded, 2);
                prop_assert!(ra.proposals_recorded >= 1);
                prop_assert!(ra.write_fault_refused_cleanly);
                prop_assert!(ra.ruling_accepted);
            }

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
                let mut sim_store = SimSignalLogStore::new(SimSeed(seed));
                prop_assert_eq!(sim_store.tail_health(), LogTailHealth::Clean);
                prop_assert!(!step_babl_sim_tick(&mut idle_coord, &oid, &mut sim_store));
            }
        }
    }
}

mod run_babl_signal_store_fault_scenario {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(8))]

        #[test]
        fn deterministic_and_verifies_all_fault_classes(seed in 1u64..=1_000) {
            let a = super::run_babl_signal_store_fault_scenario(seed);
            let b = super::run_babl_signal_store_fault_scenario(seed);
            prop_assert_eq!(a, b);
            prop_assert_eq!(a.seed.0, seed);
            prop_assert_eq!(a.write_failures_recovered, 2);
            prop_assert_eq!(a.lock_refusals_enforced, 1);
            prop_assert!(a.torn_tail_recovered);
            prop_assert!(a.rollback_poison_enforced);
            prop_assert!(a.file_store_parity_passed);
        }
    }
}

#[cfg(feature = "adapters")]
mod run_babl_runner_orchestration_scenario {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(8))]

        #[test]
        fn deterministic_tier3_runner_simulation(seed in 1u64..=1_000) {
            let a = crate::run_babl_runner_orchestration_scenario(seed);
            let b = crate::run_babl_runner_orchestration_scenario(seed);
            prop_assert_eq!(a, b);
            prop_assert_eq!(a.seed.0, seed);
            prop_assert!(a.telemetry_events_emitted >= 1);
            prop_assert_eq!(a.review_signals_recorded, 2);
            prop_assert!(a.proposals_recorded >= 1);
            prop_assert!(a.write_fault_refused_cleanly);
            prop_assert!(a.ruling_accepted);
        }
    }
}
