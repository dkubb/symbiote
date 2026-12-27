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
    BablSignalStoreFaultReport, BablTelemetrySimReport, SimSignalLogStore,
    run_babl_signal_store_fault_scenario, run_babl_telemetry_observation_scenario,
    step_babl_sim_tick, verify_direct_observed_to_accepted_refused,
};
use crate::{FaultProfile, SimSeed, SimWorker};

mod babl_telemetry {
    use super::*;

    #[test]
    fn simulator_exercises_event_log_soft_limit_observer_and_observed_telemetry() {
        let rep = run_babl_telemetry_observation_scenario(42);
        assert_eq!(rep.seed.0, 42);
        assert!(rep.soft_limit_events >= 1);
        assert!(rep.operational_events >= 2);
        assert_eq!(rep.auto_accept_refusals, 2);
        assert!(rep.direct_transition_refused);
        assert!(rep.durable_replay_matched);

        // Deterministic replay produces identical report.
        let rep2: BablTelemetrySimReport = run_babl_telemetry_observation_scenario(42);
        assert_eq!(rep, rep2);

        // SignalLogStore fault-injection scenario is deterministic and exercises all faults.
        let fault_rep = run_babl_signal_store_fault_scenario(42);
        assert_eq!(fault_rep.seed.0, 42);
        assert_eq!(fault_rep.write_failures_recovered, 2);
        assert_eq!(fault_rep.lock_refusals_enforced, 1);
        assert!(fault_rep.torn_tail_recovered);
        assert!(fault_rep.rollback_poison_enforced);
        assert!(fault_rep.file_store_parity_passed);
        let fault_rep2: BablSignalStoreFaultReport = run_babl_signal_store_fault_scenario(42);
        assert_eq!(fault_rep, fault_rep2);

        #[cfg(feature = "adapters")]
        {
            let runner_rep = crate::run_babl_runner_orchestration_scenario(42);
            assert_eq!(runner_rep.seed.0, 42);
            assert!(runner_rep.telemetry_events_emitted >= 1);
            assert_eq!(runner_rep.review_signals_recorded, 2);
            assert!(runner_rep.proposals_recorded >= 1);
            assert!(runner_rep.write_fault_refused_cleanly);
            assert!(runner_rep.ruling_accepted);
            let runner_rep2: crate::BablRunnerSimReport =
                crate::run_babl_runner_orchestration_scenario(42);
            assert_eq!(runner_rep, runner_rep2);
        }

        // Empty SignalLog returns false from direct-transition check, and idle Coordinator returns false.
        if let Some(oid) = resolve_commit_oid(None) {
            let mut empty = SignalLog::with_defaults();
            assert!(!verify_direct_observed_to_accepted_refused(&mut empty, oid.clone()));
            let mut idle_coord = Coordinator::new(
                InMemoryEventLogStore::new(),
                InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                SimWorker::new(SimSeed(1), FaultProfile::clean()),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                ContextStore::new(),
            );
            let mut sim_store = SimSignalLogStore::new(SimSeed(1));
            assert_eq!(sim_store.tail_health(), LogTailHealth::Clean);
            assert!(!step_babl_sim_tick(&mut idle_coord, &oid, &mut sim_store));
        }
    }
}

mod run_babl_signal_store_fault_scenario {
    #[test]
    fn exercises_lock_torn_tail_transient_write_and_poison_invariants() {
        let rep = super::run_babl_signal_store_fault_scenario(42);
        assert_eq!(rep.seed.0, 42);
        assert_eq!(rep.write_failures_recovered, 2);
        assert_eq!(rep.lock_refusals_enforced, 1);
        assert!(rep.torn_tail_recovered);
        assert!(rep.rollback_poison_enforced);
        assert!(rep.file_store_parity_passed);
    }
}

#[cfg(feature = "adapters")]
mod run_babl_runner_orchestration_scenario {
    #[test]
    fn simulates_tier3_babl_runner_workflows_over_sim_signal_store() {
        let rep = crate::run_babl_runner_orchestration_scenario(42);
        assert_eq!(rep.seed.0, 42);
        assert!(rep.telemetry_events_emitted >= 1);
        assert_eq!(rep.review_signals_recorded, 2);
        assert!(rep.proposals_recorded >= 1);
        assert!(rep.write_fault_refused_cleanly);
        assert!(rep.ruling_accepted);
    }
}
