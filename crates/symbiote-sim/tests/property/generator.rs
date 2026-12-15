use proptest::prelude::*;

use super::{arb_generated_world, arb_workflow_net, run_generated_workflow_chaos};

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
