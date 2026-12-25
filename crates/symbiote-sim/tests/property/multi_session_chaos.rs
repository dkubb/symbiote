use proptest::prelude::*;
use symbiote_kernel::SessionStatus;
use symbiote_scheduler::Capacity;

use super::*;

mod multi_session_chaos_scenario {
    use super::*;

    mod default {
        use super::*;

        proptest! {
            #[test]
            fn always_equals_new(_dummy in 0u8..4) {
                prop_assert_eq!(MultiSessionChaosScenario::default(), MultiSessionChaosScenario::new());
            }
        }
    }

    mod new {
        use super::*;

        proptest! {
            #[test]
            fn produces_deterministic_config(_dummy in 0u8..4) {
                prop_assert_eq!(MultiSessionChaosScenario::new(), MultiSessionChaosScenario::default());
            }
        }
    }

    mod with_confluence_trials {
        use super::*;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(4))]

            #[test]
            fn runs_requested_confluence_trial_count(seed in 1u64..100, trials in 1usize..=3) {
                let res = MultiSessionChaosScenario::new()
                    .with_confluence_trials(trials)
                    .run_with_capacity(
                        SimSeed(seed),
                        Capacity::const_new::<4>(),
                        FaultProfile::clean(),
                    );
                prop_assert!(res.is_ok());
                if let Ok(rep) = res {
                    prop_assert_eq!(rep.confluence_trials_passed, trials);
                }
            }
        }
    }

    mod with_max_ticks {
        use super::*;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(4))]

            #[test]
            fn enforces_small_tick_budget_limit(seed in 1u64..100, limit in 1usize..=2) {
                let res = MultiSessionChaosScenario::new()
                    .with_max_ticks(limit)
                    .run_with_capacity(
                        SimSeed(seed),
                        Capacity::const_new::<1>(),
                        FaultProfile::clean(),
                    );
                prop_assert_eq!(res, Err(SimError::TickBudgetExceeded { limit }));
            }
        }
    }

    mod run_with_capacity {
        use super::*;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(4))]

            #[test]
            fn preserves_session_isolation_across_seeds_and_capacities(
                seed in 1u64..1_000,
                cap_raw in prop_oneof![Just(1usize), Just(2usize), Just(4usize)],
            ) {
                if let Some(cap) = Capacity::try_from_usize(cap_raw) {
                    let res = MultiSessionChaosScenario::new()
                        .with_confluence_trials(2)
                        .run_with_capacity(SimSeed(seed), cap, FaultProfile::chaos());
                    prop_assert!(res.is_ok(), "seed {seed} cap {cap_raw} failed: {res:?}");
                    if let Ok(rep) = res {
                        prop_assert_eq!(rep.session_1_status, SessionStatus::Completed);
                        prop_assert_eq!(rep.session_2_status, SessionStatus::Completed);
                        prop_assert_eq!(rep.session_3_status, SessionStatus::Cancelled);
                        prop_assert_eq!(rep.session_2_guidance_consumed, 1);
                    }
                }
            }
        }
    }

    mod run {
        use super::*;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(4))]

            #[test]
            fn capacity_one_and_four_match_for_any_seed(seed in 1u64..1_000) {
                let res = MultiSessionChaosScenario::new()
                    .with_confluence_trials(2)
                    .run(SimSeed(seed), FaultProfile::chaos());
                prop_assert!(res.is_ok(), "seed {seed} failed: {res:?}");
                if let Ok([cap1, cap4]) = res {
                    prop_assert_eq!(cap1.session_1_head_items, cap4.session_1_head_items);
                    prop_assert_eq!(cap1.session_2_head_items, cap4.session_2_head_items);
                    prop_assert_eq!(cap1.session_1_status, cap4.session_1_status);
                    prop_assert_eq!(cap1.session_2_status, cap4.session_2_status);
                    prop_assert_eq!(cap1.session_3_status, cap4.session_3_status);
                }
            }
        }
    }
}

mod run_multi_session_chaos_scenario {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(4))]

        #[test]
        fn reproduces_identical_reports_for_same_seed(seed in 1u64..1_000) {
            let a = run_multi_session_chaos_scenario(SimSeed(seed), FaultProfile::clean());
            let b = run_multi_session_chaos_scenario(SimSeed(seed), FaultProfile::clean());
            prop_assert!(a.is_ok());
            prop_assert_eq!(a, b);

            // Unexpected Idle / Completed / Stuck tick outcomes inside the multi-session loop
            // must fail closed with `SessionDidNotComplete(TickKind::Stuck)`.
            let mut coord = Coordinator::new(
                FaultyEventLogStore::new(SimSeed(seed), crate::fault::Percent::ZERO),
                InMemoryPatternCatalog::new(),
                SimWorker::new(SimSeed(seed), FaultProfile::clean()),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<1>(), SessionPriorityRanker),
                ContextStore::new(),
            );
            let mut rng = SimRng::from_u64(seed);
            let mut counters = MultiSessionCounters::default();
            let dropped = TickOutcome::ReportDropped {
                job: symbiote_kernel::JobId::const_new::<1>(),
                cause: symbiote_runtime::ReportDropCause::NumberUsed {
                    seq: symbiote_runtime::JobReportSeq::const_new::<1>(),
                    other_recorded: true,
                },
            };
            prop_assert_eq!(
                step_multi_session_outcome(
                    &mut coord,
                    Capacity::const_new::<1>(),
                    FaultProfile::clean(),
                    &mut rng,
                    &mut counters,
                    &dropped,
                ),
                Ok(()),
            );
            for unexpected in [
                TickOutcome::Idle,
                TickOutcome::Completed(Vec::new()),
                TickOutcome::Stuck(Vec::new()),
            ] {
                let res = step_multi_session_outcome(
                    &mut coord,
                    Capacity::const_new::<1>(),
                    FaultProfile::clean(),
                    &mut rng,
                    &mut counters,
                    &unexpected,
                );
                prop_assert_eq!(res, Err(SimError::SessionDidNotComplete(TickKind::Stuck)));
            }
        }
    }
}
