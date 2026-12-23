use symbiote_atlas::{InMemoryPatternCatalog, guarded_branch};
use symbiote_context::Context;
use symbiote_kernel::{CapabilityId, KernelError, ROOT_SCOPE_ID, RevisionId, ScopeInstanceId};
use symbiote_petri::GuardTag;
use symbiote_runtime::{RuntimeError, TickKind};
use symbiote_scheduler::Capacity;

use super::{
    CAP_PLAN, DemoScenario, EXPECTED_DEMO_CONTEXT, SimError, run_hierarchical_splice_demo,
    run_seed_sweep,
};
use crate::fault::{FaultProfile, Percent};
use crate::oracle::OracleError;
use crate::rng::SimSeed;
use crate::worker::{CancelRaceMode, CapabilityBehavior, SimWorker};

fn expected_context() -> Vec<String> {
    EXPECTED_DEMO_CONTEXT.iter().map(|s| (*s).to_owned()).collect()
}

mod sim_error {
    use super::*;

    #[test]
    fn displays_all_variants() {
        let cases = [
            SimError::Runtime(RuntimeError::Kernel(KernelError::SessionNotStarted)),
            SimError::Oracle(OracleError::StateMismatch { field: "scope_rollup" }),
            SimError::TickBudgetExceeded { limit: 10 },
            SimError::SessionDidNotComplete(TickKind::Stuck),
        ];
        for err in cases {
            assert_eq!(err.clone(), err);
            assert_ne!(format!("{err:?}"), "");
            assert_ne!(err.to_string(), "");
        }
    }
}

mod demo_scenario {
    use super::*;

    #[test]
    fn clean_run_executes_hierarchical_composite_and_both_dynamic_splices() {
        let scenario = DemoScenario::default()
            .with_capacity(Capacity::const_new::<4>())
            .with_confluence_trials(8)
            .with_max_ticks(512);
        let report = scenario.run(SimSeed(1), FaultProfile::clean());
        assert_eq!(
            report.map(|rep| {
                assert_eq!(rep.seed, SimSeed(1));
                assert_eq!(rep.crashes_recovered, 0);
                assert_eq!(rep.splices_admitted, 2);
                assert_eq!(rep.retries_executed, 0);
                assert_eq!(rep.cancel_races_tested, 0);
                assert_eq!(rep.rejected_events, 0);
                assert_eq!(rep.confluence_trials_passed, 8);
                assert_eq!(rep.final_context_items, expected_context());
                assert_eq!(rep.scope_rollup.len(), 2);
                assert_eq!(rep.scope_rollup[0].scope_id, ROOT_SCOPE_ID);
                assert_eq!(rep.scope_rollup[0].revision, RevisionId::const_new::<3>());
                assert!(rep.scope_rollup[0].output_state.is_returned());
                assert!(rep.scope_rollup[0].drain_state.is_drained());
                assert_eq!(rep.scope_rollup[1].scope_id, ScopeInstanceId::const_new::<2>());
                assert!(rep.scope_rollup[1].output_state.is_returned());
                assert!(rep.scope_rollup[1].drain_state.is_drained());
            }),
            Ok(())
        );
    }

    #[test]
    fn detects_tick_budget_exceeded_stuck_and_idle_halts() {
        let budget_err =
            DemoScenario::new().with_max_ticks(3).run(SimSeed(1), FaultProfile::clean());
        assert_eq!(budget_err, Err(SimError::TickBudgetExceeded { limit: 3 }));

        // Unmatched guarded token triggers SessionDidNotComplete(Stuck).
        let stuck_wf = guarded_branch(
            CAP_PLAN,
            vec![(GuardTag::const_new::<9>(), CapabilityId::const_new::<2>())],
            None,
        )
        .ok();
        let init = Context::try_new(vec!["goal".to_owned()]).ok();
        let checked = stuck_wf.zip(init).map(|(wf, ctx)| {
            let mut worker = SimWorker::new(SimSeed(1), FaultProfile::clean());
            let _ = worker.register_capability(
                CAP_PLAN,
                CapabilityBehavior::ok("router").with_outcome(GuardTag::const_new::<1>()),
            );
            let res = DemoScenario::new().run_custom(
                SimSeed(1),
                FaultProfile::clean(),
                wf,
                &InMemoryPatternCatalog::new(),
                worker,
                ctx,
            );
            assert_eq!(res, Err(SimError::SessionDidNotComplete(TickKind::Stuck)));
        });
        assert_eq!(checked, Some(()));

        // Single atomic step cancelled with AlwaysAckFirst halts in Idle without root exit.
        let linear_wf = symbiote_atlas::sequence(vec![CAP_PLAN]).ok();
        let init2 = Context::try_new(vec!["goal".to_owned()]).ok();
        let checked_idle = linear_wf.zip(init2).map(|(wf, ctx)| {
            let profile =
                FaultProfile { cancel_race_pct: Percent::HUNDRED, ..FaultProfile::clean() };
            let worker = SimWorker::new(SimSeed(2), profile)
                .with_cancel_race_mode(CancelRaceMode::AlwaysAckFirst);
            let res = DemoScenario::new().run_custom(
                SimSeed(2),
                profile,
                wf,
                &InMemoryPatternCatalog::new(),
                worker,
                ctx,
            );
            assert_eq!(res, Err(SimError::SessionDidNotComplete(TickKind::Idle)));
        });
        assert_eq!(checked_idle, Some(()));
    }

    #[test]
    fn finalize_report_propagates_snapshot_load_error() {
        use symbiote_context::ContextStore;
        use symbiote_event_log::{Accepted, EventId};
        use symbiote_kernel::Fact;
        use symbiote_runtime::{
            Coordinator, DeterministicEnv, EventLogSnapshot, EventLogStore, StoreError,
        };
        use symbiote_scheduler::{CausalFifoRanker, SchedulerPolicy};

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
            SchedulerPolicy::new(Capacity::const_new::<4>(), CausalFifoRanker),
            ContextStore::new(),
        );
        let res = DemoScenario::new().finalize_report(
            SimSeed(1),
            crate::rng::SimulationSeedTriple::from_single_seed(1),
            1,
            0,
            0,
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
    }
}

mod run_seed_sweep {
    use super::*;

    #[test]
    fn fifty_plus_chaos_seeds_complete_with_identical_context_and_exercise_all_faults() {
        let sweep = run_seed_sweep(1, 56, FaultProfile::chaos());
        assert_eq!(
            sweep.map(|reports| {
                assert_eq!(reports.len(), 56);
                let mut total_crashes = 0usize;
                let mut total_store_faults = 0usize;
                let mut total_splices_rejected = 0usize;
                let mut total_retries = 0usize;
                let mut total_cancels = 0usize;
                let mut total_rejected = 0usize;

                for (idx, rep) in reports.iter().enumerate() {
                    assert_eq!(rep.seed, SimSeed(1 + idx as u64));
                    assert_eq!(rep.splices_admitted, 2);
                    assert_eq!(rep.confluence_trials_passed, 12);
                    assert_eq!(rep.final_context_items, expected_context());
                    assert_eq!(rep.scope_rollup.len(), 2);
                    assert!(rep.scope_rollup.iter().all(|r| {
                        r.output_state.is_returned()
                            && r.drain_state.is_drained()
                            && r.open_jobs == 0
                    }));
                    total_crashes += rep.crashes_recovered;
                    total_store_faults += rep.store_faults_recovered;
                    total_splices_rejected += rep.splices_rejected;
                    total_retries += rep.retries_executed;
                    total_cancels += rep.cancel_races_tested;
                    total_rejected += rep.rejected_events;
                }

                assert!(total_crashes > 0);
                assert!(total_store_faults > 0);
                assert!(total_splices_rejected > 0);
                assert!(total_retries > 0);
                assert!(total_cancels > 0);
                assert!(total_rejected > 0);
            }),
            Ok(())
        );

        // Determinism: identical seed + profile produces byte-for-byte identical SimReport.
        let first = run_hierarchical_splice_demo(2026, FaultProfile::chaos());
        let second = run_hierarchical_splice_demo(2026, FaultProfile::chaos());
        assert_eq!(first, second);
    }

    #[test]
    fn concurrent_splice_overflow_admits_first_and_rejects_second_under_chaos() {
        let expected: Vec<String> =
            ["goal", "plan", "verify", "ship"].into_iter().map(ToOwned::to_owned).collect();

        let mut total_store_faults = 0usize;
        let mut total_crashes = 0usize;
        for seed in 1u64..=12 {
            let rep =
                super::super::run_concurrent_splice_overflow_chaos(seed, FaultProfile::chaos());
            assert_eq!(
                rep.map(|r| {
                    assert_eq!(r.splices_admitted, 1);
                    assert_eq!(r.splices_rejected, 1);
                    assert_eq!(r.confluence_trials_passed, 12);
                    assert_eq!(r.final_context_items, expected);
                    total_store_faults += r.store_faults_recovered;
                    total_crashes += r.crashes_recovered;
                }),
                Ok(())
            );
        }
        assert!(total_store_faults > 0);
        assert!(total_crashes > 0);
    }
}
