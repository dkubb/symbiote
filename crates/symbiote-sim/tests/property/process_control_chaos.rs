use proptest::prelude::*;
use symbiote_adapter_cli::{ContainmentTier, SessionEscapeStatus};

use crate::fault::FaultProfile;

use super::{
    EXPECTED_PROCESS_CONTROL_CONTEXT, build_process_control_workflow, run_process_control_chaos,
    run_setsid_containment_chaos,
};

mod build_process_control_workflow {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(4))]

        #[test]
        fn workflow_structure_is_deterministic(_seed in any::<u8>()) {
            let wf = build_process_control_workflow();
            prop_assert!(wf.is_some());
        }
    }
}

mod run_process_control_chaos {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(4))]

        #[test]
        fn converges_to_canonical_context_under_random_seeds(seed in 1u64..1000) {
            let expected: Vec<String> =
                EXPECTED_PROCESS_CONTROL_CONTEXT.iter().map(|s| (*s).to_owned()).collect();
            let rep = run_process_control_chaos(seed, FaultProfile::chaos());
            prop_assert!(rep.is_ok());
            if let Ok(rep) = rep {
                prop_assert_eq!(rep.final_context_items, expected);
                prop_assert!(rep.abort_exhaustion_verified);
                prop_assert!(rep.init_cleanup_verified);
                prop_assert_eq!(rep.confluence_trials_passed, 8);
            }
        }
    }
}

mod run_setsid_containment_chaos {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(4))]

        #[test]
        fn honors_containment_tier_invariants_across_random_seeds(
            seed in 1u64..1000,
            full in any::<bool>(),
        ) {
            let tier = if full {
                ContainmentTier::FullContainment
            } else {
                ContainmentTier::ProcessGroupOnly
            };
            let expected: Vec<String> =
                EXPECTED_PROCESS_CONTROL_CONTEXT.iter().map(|s| (*s).to_owned()).collect();
            let rep = run_setsid_containment_chaos(seed, tier, FaultProfile::chaos());
            prop_assert!(rep.is_ok());
            if let Ok(rep) = rep {
                prop_assert_eq!(rep.final_context_items, expected);
                prop_assert_eq!(rep.completed_output_tier, tier);
                prop_assert_eq!(rep.confluence_trials_passed, 8);
                if full {
                    prop_assert_eq!(rep.surviving_escaped_descendants, 0);
                    prop_assert_eq!(rep.escapee_witness_status, SessionEscapeStatus::Contained);
                } else {
                    prop_assert_eq!(rep.full_containment_kills, 0);
                    prop_assert!(rep.surviving_escaped_descendants > 0);
                    prop_assert_eq!(
                        rep.escapee_witness_status,
                        SessionEscapeStatus::EscapeDetected
                    );
                    prop_assert_eq!(
                        rep.same_group_witness_status,
                        SessionEscapeStatus::UnverifiedProcessGroupOnly
                    );
                }
            }
        }
    }
}

mod run_clock_deadline_and_stop_contract_track {
    use proptest::prelude::*;

    use super::super::run_clock_deadline_and_stop_contract_track;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(4))]

        #[test]
        fn deterministic_and_valid_for_any_seed(seed in any::<u64>()) {
            let a = run_clock_deadline_and_stop_contract_track(seed);
            let b = run_clock_deadline_and_stop_contract_track(seed);
            prop_assert_eq!(&a, &b);
            prop_assert!(a.is_ok());
        }
    }
}

mod run_port_lifecycle_and_orphan_drain_track {
    use proptest::prelude::*;

    use super::super::run_port_lifecycle_and_orphan_drain_track;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(4))]

        #[test]
        fn deterministic_and_valid_for_any_seed(seed in any::<u64>()) {
            let a = run_port_lifecycle_and_orphan_drain_track(seed);
            let b = run_port_lifecycle_and_orphan_drain_track(seed);
            prop_assert_eq!(&a, &b);
            prop_assert!(a.is_ok());
        }
    }
}
