use proptest::prelude::*;

use super::{
    DemoScenario, EXPECTED_DEMO_CONTEXT, run_concurrent_splice_overflow_chaos,
    run_hierarchical_splice_demo, run_hierarchical_splice_demo_with_seeds, run_seed_sweep,
};
use crate::fault::FaultProfile;
use crate::rng::{SimSeed, SimulationSeedTriple};

mod demo_scenario {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(16))]

        #[test]
        fn any_seed_under_chaos_completes_with_canonical_context_and_replays_deterministically(
            seed in any::<u64>(),
        ) {
            prop_assert_eq!(DemoScenario::default(), DemoScenario::new());
            let first = DemoScenario::new()
                .with_confluence_trials(4)
                .run(SimSeed(seed), FaultProfile::chaos());
            let second = DemoScenario::new()
                .with_confluence_trials(4)
                .run(SimSeed(seed), FaultProfile::chaos());
            prop_assert_eq!(&first, &second);
            prop_assert!(first.is_ok());
            if let Ok(rep) = first {
                let expected: Vec<String> =
                    EXPECTED_DEMO_CONTEXT.iter().map(|s| (*s).to_owned()).collect();
                prop_assert_eq!(rep.final_context_items, expected);
                prop_assert_eq!(rep.splices_admitted, 2);
                prop_assert_eq!(rep.confluence_trials_passed, 4);
            }
        }
    }
}

mod run_hierarchical_splice_demo {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(12))]

        #[test]
        fn clean_profile_produces_identical_report_across_all_seeds(seed in any::<u64>()) {
            let report = run_hierarchical_splice_demo(seed, FaultProfile::clean());
            prop_assert!(report.is_ok());
            if let Ok(rep) = report {
                let expected: Vec<String> =
                    EXPECTED_DEMO_CONTEXT.iter().map(|s| (*s).to_owned()).collect();
                prop_assert_eq!(rep.final_context_items, expected);
                prop_assert_eq!(rep.crashes_recovered, 0);
                prop_assert_eq!(rep.rejected_events, 0);
                prop_assert_eq!(rep.splices_admitted, 2);
            }
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(2))]

        #[test]
        fn explicit_seed_triple_sweep_and_overflow_entrypoints_succeed(seed in any::<u64>()) {
            let triple = SimulationSeedTriple::from_single_seed(seed);
            let with_seeds = run_hierarchical_splice_demo_with_seeds(triple, FaultProfile::clean());
            prop_assert!(with_seeds.is_ok());
            let sweep = run_seed_sweep(seed, 2, FaultProfile::clean());
            prop_assert!(sweep.is_ok_and(|reps| reps.len() == 2));
            let overflow = run_concurrent_splice_overflow_chaos(seed, FaultProfile::clean());
            prop_assert!(overflow.is_ok_and(|r| r.splices_admitted == 1 && r.splices_rejected == 1));
        }
    }
}
