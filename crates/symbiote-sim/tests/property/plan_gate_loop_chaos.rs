use core::num::NonZeroU8;
use proptest::prelude::*;
use symbiote_plan::MaxTaskTries;

use super::*;
use crate::fault::{FaultProfile, Percent};

proptest! {
    #![proptest_config(ProptestConfig::with_cases(16))]

    #[test]
    fn gate_loop_chaos_is_deterministic_and_satisfies_oracle_and_confluence(
        seed in any::<u64>(),
        tries in 1u8..=4u8,
        mode_idx in 0usize..4usize,
    ) {
        let mode = [
            PlanGateLoopMode::RetryThenPass,
            PlanGateLoopMode::NotDoneHaltsEarly,
            PlanGateLoopMode::RetriesExhaustedHaltsStuck,
            PlanGateLoopMode::RandomizedMixed,
        ][mode_idx];
        let max_tries = MaxTaskTries::try_new(NonZeroU8::new(tries).expect("nz")).expect("tries");
        let profile = FaultProfile {
            crash_recover_pct: Percent::const_new::<20>(),
            store_fault_pct: Percent::const_new::<15>(),
            in_doubt_pct: Percent::const_new::<25>(),
            reorder_pct: Percent::const_new::<40>(),
            ..FaultProfile::clean()
        };
        let first = run_plan_gate_loop_chaos(seed, mode, max_tries, profile);
        let second = run_plan_gate_loop_chaos(seed, mode, max_tries, profile);
        prop_assert!(first.is_ok(), "gate loop chaos failed: {first:?}");
        prop_assert_eq!(first, second);
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(2))]

    #[test]
    fn gate_loop_sweep_covers_all_modes_and_enforces_tick_budget(seed in any::<u64>()) {
        let sweep = run_plan_gate_loop_sweep(seed, 4, FaultProfile::chaos());
        prop_assert!(sweep.is_ok());
        if let Ok(reps) = sweep {
            prop_assert_eq!(reps.len(), 4);
        }
        let budget_err = run_plan_gate_loop_sweep_with_max_ticks(
            seed,
            1,
            FaultProfile::clean(),
            0,
        );
        prop_assert_eq!(
            budget_err,
            Err(crate::SimError::Oracle(crate::oracle::OracleError::StateMismatch {
                field: "gate_loop_timeout",
            })),
        );
    }
}
