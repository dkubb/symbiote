use symbiote_kernel::{JobId, SessionStatus};
use symbiote_scheduler::Capacity;

use super::*;
use crate::fault::Percent;

mod multi_session_chaos_scenario {
    use super::*;

    mod default {
        use super::*;

        #[test]
        fn matches_new() {
            assert_eq!(MultiSessionChaosScenario::default(), MultiSessionChaosScenario::new());
        }
    }

    mod new {
        use super::*;

        #[test]
        fn configures_default_budget_and_confluence_trials() {
            let scenario = MultiSessionChaosScenario::new();
            assert_eq!(scenario, MultiSessionChaosScenario::default());
        }
    }

    mod with_confluence_trials {
        use super::*;

        #[test]
        fn overrides_confluence_trial_count() {
            let scenario = MultiSessionChaosScenario::new().with_confluence_trials(2);
            let res = scenario.run_with_capacity(
                SimSeed(7),
                Capacity::const_new::<4>(),
                FaultProfile::clean(),
            );
            assert!(res.is_ok(), "unexpected error: {res:?}");
            if let Ok(rep) = res {
                assert_eq!(rep.confluence_trials_passed, 2);
            }
        }
    }

    mod with_max_ticks {
        use super::*;

        #[test]
        fn rejects_insufficient_tick_budget() {
            let scenario = MultiSessionChaosScenario::new().with_max_ticks(1);
            assert_eq!(
                scenario.run_with_capacity(
                    SimSeed(3),
                    Capacity::const_new::<1>(),
                    FaultProfile::clean(),
                ),
                Err(SimError::TickBudgetExceeded { limit: 1 })
            );
        }
    }

    mod run_with_capacity {
        use super::*;

        #[test]
        fn executes_three_concurrent_sessions_with_isolation_under_faults() {
            let profile = FaultProfile {
                crash_recover_pct: Percent::const_new::<25>(),
                store_fault_pct: Percent::const_new::<15>(),
                in_doubt_pct: Percent::const_new::<80>(),
                ..FaultProfile::chaos()
            };
            let res = MultiSessionChaosScenario::new().with_confluence_trials(4).run_with_capacity(
                SimSeed(42),
                Capacity::const_new::<1>(),
                profile,
            );
            assert!(res.is_ok(), "unexpected error: {res:?}");
            if let Ok(rep) = res {
                assert_eq!(rep.session_1_status, SessionStatus::Completed);
                assert_eq!(rep.session_2_status, SessionStatus::Completed);
                assert_eq!(rep.session_3_status, SessionStatus::Cancelled);
                assert_eq!(
                    rep.session_1_head_items,
                    EXPECTED_SESSION_ONE_CONTEXT
                        .iter()
                        .map(|s| (*s).to_owned())
                        .collect::<Vec<_>>()
                );
                assert_eq!(
                    rep.session_2_head_items,
                    EXPECTED_SESSION_TWO_CONTEXT
                        .iter()
                        .map(|s| (*s).to_owned())
                        .collect::<Vec<_>>()
                );
                assert_eq!(rep.session_2_guidance_consumed, 1);
                assert!(rep.session_3_cancelled_jobs >= 1);
                assert_eq!(rep.confluence_trials_passed, 4);
                assert!(rep.ticks > 0);
            }
        }
    }

    mod run {
        use super::*;

        #[test]
        fn produces_identical_outcomes_under_capacity_one_and_four() {
            let res = MultiSessionChaosScenario::new()
                .with_confluence_trials(3)
                .run(SimSeed(19), FaultProfile::chaos());
            assert!(res.is_ok(), "unexpected error: {res:?}");
            if let Ok([cap1, cap4]) = res {
                assert_eq!(cap1.capacity, Capacity::const_new::<1>());
                assert_eq!(cap4.capacity, Capacity::const_new::<4>());
                assert_eq!(cap1.session_1_status, SessionStatus::Completed);
                assert_eq!(cap4.session_1_status, SessionStatus::Completed);
                assert_eq!(cap1.session_2_status, SessionStatus::Completed);
                assert_eq!(cap4.session_2_status, SessionStatus::Completed);
                assert_eq!(cap1.session_3_status, SessionStatus::Cancelled);
                assert_eq!(cap4.session_3_status, SessionStatus::Cancelled);
                assert_eq!(cap1.session_1_head_items, cap4.session_1_head_items);
                assert_eq!(cap1.session_2_head_items, cap4.session_2_head_items);
            }
        }
    }
}

mod run_multi_session_chaos_scenario {
    use super::*;

    #[test]
    fn deterministic_across_repeated_runs_for_same_seed() {
        let first = run_multi_session_chaos_scenario(SimSeed(11), FaultProfile::clean());
        let second = run_multi_session_chaos_scenario(SimSeed(11), FaultProfile::clean());
        assert!(first.is_ok(), "unexpected error: {first:?}");
        assert_eq!(first, second);
    }

    #[test]
    fn rejects_unexpected_idle_outcome_in_outcome_stepper() {
        let mut coord = Coordinator::new(
            FaultyEventLogStore::new(SimSeed(1), Percent::ZERO),
            InMemoryPatternCatalog::new(),
            build_multi_session_worker(SimSeed(1), FaultProfile::clean()),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), SessionPriorityRanker),
            ContextStore::new(),
        );
        let mut rng = SimRng::from_u64(1);
        let mut counters = MultiSessionCounters::default();
        assert_eq!(
            step_multi_session_outcome(
                &mut coord,
                Capacity::const_new::<1>(),
                FaultProfile::clean(),
                &mut rng,
                &mut counters,
                &TickOutcome::ReportDropped {
                    job: JobId::const_new::<1>(),
                    cause: symbiote_runtime::ReportDropCause::NumberUsed {
                        seq: symbiote_runtime::JobReportSeq::const_new::<1>(),
                        other_recorded: false,
                    },
                },
            ),
            Ok(())
        );
        assert_eq!(
            step_multi_session_outcome(
                &mut coord,
                Capacity::const_new::<1>(),
                FaultProfile::clean(),
                &mut rng,
                &mut counters,
                &TickOutcome::Idle,
            ),
            Err(SimError::SessionDidNotComplete(TickKind::Stuck))
        );
    }
}
