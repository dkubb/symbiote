use proptest::prelude::*;

use super::{SeedDimension, SimRng, SimSeed, SimulationSeedTriple};

mod simulation_seed_triple {
    use super::*;

    proptest! {
        #[test]
        fn single_seed_derivation_and_dimension_updates_preserve_isolation(
            raw in any::<u64>(),
            w in any::<u64>(),
            s in any::<u64>(),
            f in any::<u64>(),
            replacement in any::<u64>(),
        ) {
            let derived = SimulationSeedTriple::from_single_seed(raw);
            prop_assert_eq!(derived, SimulationSeedTriple::from(SimSeed(raw)));

            let triple = SimulationSeedTriple::new(w, s, f);
            for &dim in SeedDimension::members() {
                let updated = triple.with_dimension(dim, replacement);
                prop_assert_eq!(updated.dimension_value(dim), replacement);
                for &other in SeedDimension::members() {
                    if other != dim {
                        prop_assert_eq!(updated.dimension_value(other), triple.dimension_value(other));
                    }
                }
                if let Some(next) = triple.shrink_step(dim) {
                    prop_assert!(triple.dimension_value(dim) > 0);
                    prop_assert!(next.strictly_dominates_smaller(triple));
                } else {
                    prop_assert_eq!(triple.dimension_value(dim), 0);
                }
            }
            for cand in triple.shrink_candidates() {
                prop_assert!(cand.strictly_dominates_smaller(triple));
            }
        }

        #[test]
        fn shrink_failing_converges_to_exact_thresholds(
            tw in 0u64..=128,
            ts in 0u64..=128,
            tf in 0u64..=128,
            dw in 0u64..=256,
            ds in 0u64..=256,
            df in 0u64..=256,
        ) {
            let start = SimulationSeedTriple::new(tw + dw, ts + ds, tf + df);
            let shrunk = start.shrink_failing(|t| {
                *t.workflow_seed() >= tw && *t.schedule_seed() >= ts && *t.fault_seed() >= tf
            });
            prop_assert_eq!(shrunk, SimulationSeedTriple::new(tw, ts, tf));
        }

        #[test]
        fn shrink_same_failure_never_substitutes_different_error_class(
            tw in 1u64..=64,
            tf in 1u64..=64,
            dw in 0u64..=64,
            df in 0u64..=64,
        ) {
            let start = SimulationSeedTriple::new(tw + dw, 10, tf + df);
            let res = start.shrink_same_failure(|t| {
                if *t.workflow_seed() >= tw && *t.fault_seed() >= tf {
                    Some(format!(
                        "OracleMismatch {{ job: JobId({}) }} expected 1, got 2",
                        t.workflow_seed() + t.fault_seed()
                    ))
                } else {
                    Some("OracleMismatch { job: JobId(1) } expected 2, got 1".to_owned())
                }
            });
            prop_assert_eq!(
                res.map(|(triple, _)| triple),
                Some(SimulationSeedTriple::new(tw, 0, tf))
            );
        }
    }
}

mod normalize_failure_signature {
    use super::super::normalize_failure_signature;
    use super::*;

    proptest! {
        #[test]
        fn normalizes_job_id_and_preserves_distinct_error_codes(
            id_a in 1u64..=10_000,
            id_b in 1u64..=10_000,
            code_a in 1u16..=500,
            code_b in 1u16..=500,
        ) {
            let fa = format!("JobId({id_a}) failed with code {code_a}");
            let fb = format!("JobId({id_b}) failed with code {code_b}");
            prop_assert_eq!(
                normalize_failure_signature(&fa) == normalize_failure_signature(&fb),
                code_a == code_b
            );
        }
    }
}

mod sim_seed {
    use super::*;

    proptest! {
        #[test]
        fn round_trips_any_u64_seed(raw in any::<u64>()) {
            let seed = SimSeed::new(raw);
            prop_assert_eq!(seed.as_u64(), raw);
            prop_assert_eq!(SimSeed::from(raw), seed);
            prop_assert_eq!(seed.to_string(), raw.to_string());
        }
    }
}

mod sim_rng {
    use super::*;

    mod next_u64 {
        use super::*;

        proptest! {
            #[test]
            fn produces_identical_sequence_for_identical_seed(seed in any::<u64>()) {
                let mut a = SimRng::new(SimSeed(seed));
                let mut b = SimRng::from_u64(seed);
                for _ in 0..16 {
                    prop_assert_eq!(a.next_u64(), b.next_u64());
                }
                prop_assert_eq!(a.state(), b.state());
            }
        }
    }

    mod next_usize_below {
        use super::*;

        proptest! {
            #[test]
            fn always_stays_strictly_below_positive_bound(
                seed in any::<u64>(),
                bound in 0usize..=1024,
            ) {
                let mut rng = SimRng::from_u64(seed);
                let value = rng.next_usize_below(bound);
                if bound <= 1 {
                    prop_assert_eq!(value, 0);
                } else {
                    prop_assert!(value < bound);
                }
            }
        }
    }

    mod chance_percent {
        use super::*;

        proptest! {
            #[test]
            fn respects_exact_zero_and_saturated_bounds(
                seed in any::<u64>(),
                pct in any::<u8>(),
            ) {
                let mut a = SimRng::from_u64(seed);
                let mut b = SimRng::from_u64(seed);
                let res_a = a.chance_percent(pct);
                let res_b = b.chance_percent(pct);
                prop_assert_eq!(res_a, res_b);
                if pct == 0 {
                    prop_assert!(!res_a);
                } else if pct >= 100 {
                    prop_assert!(res_a);
                }
            }
        }
    }

    mod shuffle {
        use super::*;

        proptest! {
            #[test]
            fn preserves_multiset_and_is_deterministic(
                seed in any::<u64>(),
                items in prop::collection::vec(any::<i32>(), 0..=32),
            ) {
                let mut a = items.clone();
                let mut b = items.clone();
                SimRng::from_u64(seed).shuffle(&mut a);
                SimRng::from_u64(seed).shuffle(&mut b);
                prop_assert_eq!(&a, &b);
                let mut expected = items;
                expected.sort_unstable();
                a.sort_unstable();
                prop_assert_eq!(a, expected);
            }
        }
    }
}
