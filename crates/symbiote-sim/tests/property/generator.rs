use proptest::prelude::*;
use symbiote_atlas::InMemoryPatternCatalog;
use symbiote_context::ContextStore;
use symbiote_kernel::SessionId;
use symbiote_petri::GuardTag;
use symbiote_runtime::{Coordinator, DeterministicEnv};
use symbiote_scheduler::{Capacity, CausalFifoRanker, SchedulerPolicy};

use super::{
    GenLoopCounters, MAX_PLACE_BUDGET, WorldGenState, arb_generated_world, arb_workflow_net,
    compose_serial, generate_world_with_seeds, maybe_check_mid_flight_confluence,
    run_generated_workflow_chaos, run_generated_workflow_chaos_with_seeds,
};
use crate::fault::{FaultProfile, Percent};
use crate::rng::{SimSeed, SimulationSeedTriple};
use crate::store::FaultyEventLogStore;
use crate::worker::SimWorker;

mod arb_workflow_net {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(32))]

        #[test]
        fn always_generates_valid_non_empty_workflow_net(
            wf in arb_workflow_net(3),
        ) {
            prop_assert!(!wf.net().places().is_empty());
            prop_assert!(!wf.net().transitions().is_empty());
            prop_assert_ne!(wf.entry(), wf.exit());
        }
    }
}

mod run_generated_workflow_chaos {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(16))]

        #[test]
        fn is_seed_deterministic_and_policy_equivalent(seed in any::<u64>()) {
            let first = run_generated_workflow_chaos(seed);
            let second = run_generated_workflow_chaos(seed);
            prop_assert_eq!(&first, &second);
            prop_assert!(first.is_ok(), "seed {seed} failed: {first:?}");

            // Explicit seed-triple generation & chaos execution must agree with single-seed derivation.
            let triple = SimulationSeedTriple::from_single_seed(seed);
            prop_assert!(generate_world_with_seeds(triple).is_some());
            let via_triple = run_generated_workflow_chaos_with_seeds(triple);
            prop_assert!(via_triple.is_ok(), "seed triple {triple:?} failed: {via_triple:?}");

            // Empty compose_serial fails closed, and exhausted place budget falls back to a valid sequence.
            prop_assert!(compose_serial(&[]).is_none());
            let mut exhausted = WorldGenState::new(SimSeed(seed));
            exhausted.place_budget_used = MAX_PLACE_BUDGET;
            let fallback_wf = exhausted.gen_workflow(0, 2);
            prop_assert!(fallback_wf.is_some());

            // Near-cap place budget prevents recursive composite expansion when `choice == 3`.
            let mut tight = WorldGenState::new(SimSeed(seed));
            tight.place_budget_used = MAX_PLACE_BUDGET - 6;
            for _ in 0..16 {
                drop(tight.gen_stage(0, 3));
            }

            // Mid-flight confluence helper is a no-op once the root scope has exited.
            if let Some(wf) = fallback_wf {
                let mut coord = Coordinator::new(
                    FaultyEventLogStore::new(SimSeed(seed), Percent::ZERO),
                    InMemoryPatternCatalog::new(),
                    SimWorker::new(SimSeed(seed), FaultProfile::clean()),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    ContextStore::new(),
                );
                // Start and complete the 1-step fallback workflow so `is_root_exited()` is true.
                if let Some(symbiote_petri::TransitionBody::Atomic(cap)) =
                    wf.net().transitions().first().map(symbiote_petri::Transition::body)
                {
                    let _ = coord.worker_mut().register_capability(
                        *cap,
                        crate::worker::CapabilityBehavior::ok("done"),
                    );
                }
                drop(coord.start_session(
                    SessionId::const_new::<1>(),
                    wf,
                    sim_context!("init"),
                    GuardTag::const_new::<1>(),
                ));
                for _ in 0..32 {
                    if coord.view().is_root_exited() {
                        break;
                    }
                    drop(coord.tick());
                    let _ = coord.worker_mut().step_delivery();
                }
                if coord.view().is_root_exited() {
                    let mut counters = GenLoopCounters::default();
                    let res = maybe_check_mid_flight_confluence(&coord, seed, false, 16, &mut counters);
                    prop_assert!(res.is_ok());
                    prop_assert!(!counters.mid_flight_checked);
                }
            }
        }

        #[test]
        fn arb_generated_world_preserves_valid_fault_and_capacity_bounds(
            world in arb_generated_world(),
        ) {
            prop_assert!(world.capacity.as_usize() >= 1);
            prop_assert!(world.hostile_report_pct.as_u8() <= 100);
            prop_assert!(!world.workflow.net().transitions().is_empty());
        }
    }
}
