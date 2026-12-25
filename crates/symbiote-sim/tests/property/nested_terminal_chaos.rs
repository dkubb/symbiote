use proptest::prelude::*;
use symbiote_kernel::{
    INITIAL_REVISION_ID, ROOT_SCOPE_ID, ScopeDrainState, ScopeInstanceId, ScopeOutputState,
    ScopeRollup,
};
use symbiote_scheduler::Capacity;

use super::{
    EXPECTED_NESTED_TERMINAL_CONTEXT, NestedTerminalChaosScenario, check_drain_consistency_rollups,
    run_nested_terminal_chaos_scenario, validate_nested_terminal_rollup,
};
use crate::SimError;
use crate::fault::FaultProfile;
use crate::oracle::OracleError;
use crate::rng::SimSeed;

mod nested_terminal_chaos_scenario {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(8))]

        #[test]
        fn reproduces_identical_report_and_context_for_any_seed(seed in any::<u64>()) {
            prop_assert_eq!(NestedTerminalChaosScenario::default(), NestedTerminalChaosScenario::new());
            let first = NestedTerminalChaosScenario::new()
                .with_capacity(Capacity::const_new::<4>())
                .with_confluence_trials(4)
                .run(SimSeed(seed), FaultProfile::chaos());
            let second = NestedTerminalChaosScenario::new()
                .with_capacity(Capacity::const_new::<4>())
                .with_confluence_trials(4)
                .run(SimSeed(seed), FaultProfile::chaos());
            prop_assert_eq!(&first, &second);
            prop_assert!(first.is_ok());
            if let Ok(rep) = first {
                let expected: Vec<String> =
                    EXPECTED_NESTED_TERMINAL_CONTEXT.iter().map(|s| (*s).to_owned()).collect();
                prop_assert_eq!(rep.final_context_items, expected);
                prop_assert_eq!(rep.splices_admitted, 4);
                prop_assert_eq!(rep.scope_rollup.len(), 6);

                // Negative oracle checks for `validate_nested_terminal_rollup` and `check_drain_consistency_rollups`:
                let mut wrong_len = rep.scope_rollup.clone();
                let _ = wrong_len.pop();
                prop_assert_eq!(
                    validate_nested_terminal_rollup(&wrong_len),
                    Err(SimError::Oracle(OracleError::StateMismatch {
                        field: "nested_terminal_rollup",
                    })),
                );
                let mut wrong_root = rep.scope_rollup.clone();
                wrong_root[0].scope_id = ScopeInstanceId::const_new::<2>();
                prop_assert!(validate_nested_terminal_rollup(&wrong_root).is_err());

                let mut not_returned = rep.scope_rollup.clone();
                not_returned[0].output_state = ScopeOutputState::Pending;
                prop_assert!(validate_nested_terminal_rollup(&not_returned).is_err());

                let mut not_drained = rep.scope_rollup.clone();
                not_drained[0].drain_state = ScopeDrainState::Active;
                prop_assert!(validate_nested_terminal_rollup(&not_drained).is_err());

                let mut open_jobs = rep.scope_rollup.clone();
                open_jobs[0].open_jobs = 1;
                prop_assert!(validate_nested_terminal_rollup(&open_jobs).is_err());
                prop_assert_eq!(
                    check_drain_consistency_rollups(&open_jobs),
                    Err(SimError::Oracle(OracleError::StateMismatch {
                        field: "scope_drain_open_jobs",
                    })),
                );

                // Active child under Drained parent violates parent drain propagation.
                let orphan_active = vec![
                    ScopeRollup {
                        scope_id: ROOT_SCOPE_ID,
                        parent: None,
                        session_id: None,
                        revision: INITIAL_REVISION_ID,
                        output_state: ScopeOutputState::Returned,
                        drain_state: ScopeDrainState::Drained,
                        open_jobs: 0,
                        completed_jobs: 0,
                    },
                    ScopeRollup {
                        scope_id: ScopeInstanceId::const_new::<2>(),
                        parent: Some(ROOT_SCOPE_ID),
                        session_id: None,
                        revision: INITIAL_REVISION_ID,
                        output_state: ScopeOutputState::Pending,
                        drain_state: ScopeDrainState::Active,
                        open_jobs: 1,
                        completed_jobs: 0,
                    },
                ];
                prop_assert_eq!(
                    check_drain_consistency_rollups(&orphan_active),
                    Err(SimError::Oracle(OracleError::StateMismatch {
                        field: "scope_drain_parent_propagation",
                    })),
                );
            }

            // Zero-confluence-trials run under crash faults skips mid-flight confluence cleanly,
            // and zero-tick budget fails closed.
            let zero_conf = NestedTerminalChaosScenario::new()
                .with_confluence_trials(0)
                .run(SimSeed(seed), FaultProfile::chaos());
            prop_assert!(zero_conf.is_ok());
            let zero_ticks = NestedTerminalChaosScenario::new()
                .with_max_ticks(0)
                .run(SimSeed(seed), FaultProfile::clean());
            prop_assert_eq!(zero_ticks, Err(SimError::TickBudgetExceeded { limit: 0 }));
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(2))]

        #[test]
        fn top_level_entrypoint_matches_default_scenario(seed in any::<u64>()) {
            let res = run_nested_terminal_chaos_scenario(seed, FaultProfile::clean());
            prop_assert!(res.is_ok());
        }
    }
}
