use symbiote_scheduler::{Capacity, CausalFifoRanker};

use super::{
    CAP_SCHED_B1, CAP_SCHED_B2, CAP_SCHED_B3, CAP_SCHED_B4, CAP_SCHED_JOIN, CAP_SCHED_START,
    EXPECTED_SCHEDULER_CONTEXT, RankerKind, SchedulerStressScenario, run_scheduler_stress_scenario,
};
use crate::fault::FaultProfile;
use crate::rng::SimSeed;
use crate::scenario::SimError;

fn expected_context() -> Vec<String> {
    EXPECTED_SCHEDULER_CONTEXT.iter().map(|s| (*s).to_owned()).collect()
}

mod scheduler_stress_scenario {
    use super::*;

    #[test]
    fn clean_differential_proves_ranker_order_capacity_saturation_and_context_invariance() {
        let scenario =
            SchedulerStressScenario::default().with_confluence_trials(8).with_max_ticks(2048);
        let report = scenario.run_differential(SimSeed(1), FaultProfile::clean());
        assert_eq!(
            report.map(|diff| {
                assert_eq!(diff.runs.len(), 6);
                for run in &diff.runs {
                    assert!(run.max_admitted_observed <= run.capacity.as_usize());
                    assert_eq!(run.max_admitted_observed, run.capacity.as_usize());
                    assert!(run.blocked_ticks > 0);
                    assert_eq!(run.final_context_items, expected_context());
                    assert_eq!(run.confluence_trials_passed, 8);
                    if run.capacity.as_usize() < 4 {
                        assert!(run.saturated_blocked_ticks > 0);
                        assert!(run.max_queued_observed >= 4 - run.capacity.as_usize());
                    }
                }

                // Capacity = 1 cleanly separates CausalFifo vs CapabilityPriority submission order.
                assert_eq!(
                    diff.runs[0].submitted_capabilities,
                    vec![
                        CAP_SCHED_START,
                        CAP_SCHED_B4,
                        CAP_SCHED_B3,
                        CAP_SCHED_B2,
                        CAP_SCHED_B1,
                        CAP_SCHED_JOIN,
                    ]
                );
                assert_eq!(
                    diff.runs[1].submitted_capabilities,
                    vec![
                        CAP_SCHED_START,
                        CAP_SCHED_B1,
                        CAP_SCHED_B2,
                        CAP_SCHED_B3,
                        CAP_SCHED_B4,
                        CAP_SCHED_JOIN,
                    ]
                );
            }),
            Ok(())
        );

        // Tick budget enforcement (both single-policy and differential).
        let budget = scenario.with_max_ticks(2).run_policy(
            SimSeed(1),
            FaultProfile::clean(),
            Capacity::const_new::<1>(),
            CausalFifoRanker,
            RankerKind::CausalFifo,
        );
        assert_eq!(budget, Err(SimError::TickBudgetExceeded { limit: 2 }));
        assert_eq!(
            scenario.with_max_ticks(2).run_differential(SimSeed(1), FaultProfile::clean()),
            Err(SimError::TickBudgetExceeded { limit: 2 })
        );
    }

    #[test]
    fn finalize_policy_run_propagates_snapshot_load_error() {
        use symbiote_atlas::InMemoryPatternCatalog;
        use symbiote_context::ContextStore;
        use symbiote_event_log::{Accepted, EventId};
        use symbiote_kernel::Fact;
        use symbiote_runtime::{
            Coordinator, DeterministicEnv, EventLogSnapshot, EventLogStore, RuntimeError,
            StoreError,
        };
        use symbiote_scheduler::SchedulerPolicy;

        use super::super::PolicyStats;
        use crate::worker::SimWorker;

        struct FailingSnapshotStore;

        impl EventLogStore for FailingSnapshotStore {
            fn load_snapshot(&self) -> Result<EventLogSnapshot, StoreError> {
                Err(StoreError::Io {
                    op: symbiote_runtime::StoreIoOp::ReadFile,
                    kind: symbiote_runtime::StoreIoErrorKind::Other,
                })
            }

            fn persist_accepted(&mut self, _event: &Accepted<Fact>) -> Result<(), StoreError> {
                Ok(())
            }

            fn persist_rejected(&mut self, _id: EventId, _reason: &str) -> Result<(), StoreError> {
                Ok(())
            }
        }

        let coord = Coordinator::new(
            FailingSnapshotStore,
            InMemoryPatternCatalog::new(),
            SimWorker::new(SimSeed(1), FaultProfile::clean()),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            ContextStore::new(),
        );
        let res = SchedulerStressScenario::new().finalize_policy_run(
            SimSeed(1),
            Capacity::const_new::<1>(),
            RankerKind::CausalFifo,
            &PolicyStats::default(),
            &coord,
            &[],
        );
        assert_eq!(
            res,
            Err(SimError::Runtime(RuntimeError::Store(StoreError::Io {
                op: symbiote_runtime::StoreIoOp::ReadFile,
                kind: symbiote_runtime::StoreIoErrorKind::Other,
            })))
        );

        let mut stats = PolicyStats::default();
        super::super::record_blocked_counts(&mut stats, Capacity::const_new::<2>(), None);
        assert_eq!(stats.blocked_ticks, 0);
    }
}

mod run_scheduler_stress_scenario {
    use super::*;

    #[test]
    fn chaos_differential_preserves_bounds_and_canonical_context_across_twenty_seeds() {
        for seed in 1u64..=20 {
            let report = run_scheduler_stress_scenario(seed, FaultProfile::chaos());
            assert_eq!(
                report.map(|diff| {
                    assert_eq!(diff.runs.len(), 6);
                    for run in &diff.runs {
                        assert!(run.max_admitted_observed <= run.capacity.as_usize());
                        assert!(run.blocked_ticks > 0);
                        assert_eq!(run.final_context_items, expected_context());
                        assert_eq!(run.confluence_trials_passed, 8);
                        if run.capacity.as_usize() < 4 {
                            assert!(run.saturated_blocked_ticks > 0);
                        }
                    }
                }),
                Ok(())
            );
        }
    }
}
