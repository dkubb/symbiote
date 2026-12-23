use symbiote_scheduler::Capacity;

use super::{
    BranchSelection, CAP_GUARD_PATH_ALPHA, CAP_GUARD_PATH_BETA, CAP_GUARD_PATH_GAMMA,
    EXPECTED_GUARDED_CONTEXT, GuardedBranchingScenario, GuardedOutcome, TAG_CONTROL_ALLOW,
    TAG_CONTROL_DENY, TAG_PATH_ALPHA, TAG_PATH_BETA, TAG_PATH_GAMMA, TAG_PATH_UNMATCHED,
    run_guarded_branching_scenario,
};
use crate::fault::FaultProfile;
use crate::rng::SimSeed;
use crate::scenario::SimError;

fn expected_context() -> Vec<String> {
    EXPECTED_GUARDED_CONTEXT.iter().map(|s| (*s).to_owned()).collect()
}

mod branch_selection {
    use super::*;

    #[test]
    fn maps_seed_modulo_and_tags_for_all_five_modes() {
        let cases = [
            (
                0u64,
                BranchSelection::Alpha,
                TAG_PATH_ALPHA,
                TAG_CONTROL_ALLOW,
                Some(CAP_GUARD_PATH_ALPHA),
            ),
            (1, BranchSelection::Beta, TAG_PATH_BETA, TAG_CONTROL_ALLOW, Some(CAP_GUARD_PATH_BETA)),
            (
                2,
                BranchSelection::Gamma,
                TAG_PATH_GAMMA,
                TAG_CONTROL_ALLOW,
                Some(CAP_GUARD_PATH_GAMMA),
            ),
            (3, BranchSelection::UnmatchedRouter, TAG_PATH_UNMATCHED, TAG_CONTROL_ALLOW, None),
            (
                4,
                BranchSelection::UnmatchedControl,
                TAG_PATH_ALPHA,
                TAG_CONTROL_DENY,
                Some(CAP_GUARD_PATH_ALPHA),
            ),
        ];
        for (raw, sel, router_tag, merge_tag, branch_cap) in cases {
            assert_eq!(BranchSelection::for_seed(SimSeed(raw)), sel);
            assert_eq!(sel.router_tag(), router_tag);
            assert_eq!(sel.merge_tag(), merge_tag);
            assert_eq!(sel.expected_branch_capability(), branch_cap);
        }
    }
}

mod guarded_branching_scenario {
    use super::*;

    #[test]
    fn matched_paths_enforce_control_isolation_and_unmatched_paths_report_stuck() {
        let scenario = GuardedBranchingScenario::default()
            .with_capacity(Capacity::const_new::<4>())
            .with_confluence_trials(8)
            .with_max_ticks(2048);

        for (seed, selection, expected_cap) in [
            (10u64, BranchSelection::Alpha, CAP_GUARD_PATH_ALPHA),
            (11, BranchSelection::Beta, CAP_GUARD_PATH_BETA),
            (12, BranchSelection::Gamma, CAP_GUARD_PATH_GAMMA),
        ] {
            let rep = scenario.run_selection(SimSeed(seed), FaultProfile::chaos(), selection);
            assert_eq!(
                rep.map(|r| {
                    assert_eq!(r.selection, selection);
                    assert_eq!(r.confluence_trials_passed, 8);
                    assert_eq!(
                        r.outcome,
                        GuardedOutcome::Completed {
                            executed_branches: vec![expected_cap],
                            final_context_items: expected_context(),
                        }
                    );
                }),
                Ok(())
            );
        }

        // Unmatched router GuardTag triggers TickOutcome::Stuck (never Idle).
        let stuck_router = scenario.run_selection(
            SimSeed(13),
            FaultProfile::chaos(),
            BranchSelection::UnmatchedRouter,
        );
        assert_eq!(
            stuck_router.map(|r| {
                assert_eq!(r.confluence_trials_passed, 8);
                let matched = matches!(
                    &r.outcome,
                    GuardedOutcome::Stuck { unmatched }
                        if unmatched.len() == 1 && *unmatched[0].token.tag() == TAG_PATH_UNMATCHED
                );
                assert!(matched);
            }),
            Ok(())
        );

        // Unmatched downstream Control port GuardTag also triggers TickOutcome::Stuck.
        let stuck_control = scenario.run_selection(
            SimSeed(14),
            FaultProfile::chaos(),
            BranchSelection::UnmatchedControl,
        );
        assert_eq!(
            stuck_control.map(|r| {
                assert_eq!(r.confluence_trials_passed, 8);
                let matched = matches!(
                    &r.outcome,
                    GuardedOutcome::Stuck { unmatched }
                        if unmatched.len() == 1 && *unmatched[0].token.tag() == TAG_CONTROL_DENY
                );
                assert!(matched);
            }),
            Ok(())
        );

        // Tick budget enforcement.
        let budget = scenario.with_max_ticks(2).run(SimSeed(0), FaultProfile::clean());
        assert_eq!(budget, Err(SimError::TickBudgetExceeded { limit: 2 }));
    }

    #[test]
    fn finalize_propagates_snapshot_load_error() {
        use symbiote_atlas::InMemoryPatternCatalog;
        use symbiote_context::ContextStore;
        use symbiote_event_log::{Accepted, EventId};
        use symbiote_kernel::Fact;
        use symbiote_runtime::{
            Coordinator, DeterministicEnv, EventLogSnapshot, EventLogStore, RuntimeError,
            StoreError,
        };
        use symbiote_scheduler::{CausalFifoRanker, SchedulerPolicy};

        use super::super::GuardedLoopStats;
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
            SchedulerPolicy::new(Capacity::const_new::<4>(), CausalFifoRanker),
            ContextStore::new(),
        );
        let res = GuardedBranchingScenario::new().finalize(
            SimSeed(1),
            BranchSelection::Alpha,
            GuardedLoopStats { ticks: 1, ..GuardedLoopStats::default() },
            &coord,
            GuardedOutcome::Stuck { unmatched: Vec::new() },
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

mod run_guarded_branching_scenario {
    use super::*;

    #[test]
    fn exercises_all_five_selections_across_twenty_five_chaos_seeds() {
        let mut completed = 0usize;
        let mut stuck = 0usize;
        for seed in 0u64..25 {
            let report = run_guarded_branching_scenario(seed, FaultProfile::chaos());
            assert_eq!(
                report.map(|rep| match rep.outcome {
                    GuardedOutcome::Completed { executed_branches, final_context_items } => {
                        assert_eq!(executed_branches.len(), 1);
                        assert_eq!(final_context_items, expected_context());
                        completed += 1;
                    }
                    GuardedOutcome::Stuck { unmatched } => {
                        assert_eq!(unmatched.len(), 1);
                        stuck += 1;
                    }
                }),
                Ok(())
            );
        }
        assert_eq!(completed, 15);
        assert_eq!(stuck, 10);
    }
}
