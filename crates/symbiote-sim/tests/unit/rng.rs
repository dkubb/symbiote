use super::{SeedDimension, SimRng, SimSeed, SimulationSeedTriple};

mod seed_dimension {
    use super::*;

    #[test]
    fn parses_all_wire_names_and_rejects_unknown() {
        for &dim in SeedDimension::members() {
            assert_eq!(SeedDimension::parse(dim.as_str()), Ok(dim));
        }
        assert_eq!(SeedDimension::parse("workflow"), Ok(SeedDimension::Workflow));
        assert_eq!(SeedDimension::parse("schedule"), Ok(SeedDimension::Schedule));
        assert_eq!(SeedDimension::parse("fault"), Ok(SeedDimension::Fault));
        assert!(SeedDimension::parse("unknown").is_err());
    }
}

mod simulation_seed_triple {
    use super::*;

    #[test]
    fn constructs_derives_formats_and_isolates_dimensions() {
        let explicit = SimulationSeedTriple::new(11, 22, 33);
        assert_eq!(*explicit.workflow_seed(), 11);
        assert_eq!(*explicit.schedule_seed(), 22);
        assert_eq!(*explicit.fault_seed(), 33);
        assert_eq!(explicit.workflow_sim_seed(), SimSeed(11));
        assert_eq!(explicit.schedule_sim_seed(), SimSeed(22));
        assert_eq!(explicit.fault_sim_seed(), SimSeed(33));
        assert_eq!(explicit.workflow_rng().state(), 11);
        assert_eq!(explicit.schedule_rng().state(), 22);
        assert_eq!(explicit.fault_rng().state(), 33);
        assert_eq!(explicit.to_string(), "(workflow=11, schedule=22, fault=33)");

        let derived = SimulationSeedTriple::from_single_seed(42);
        assert_eq!(derived, SimulationSeedTriple::from(SimSeed(42)));
        assert_ne!(derived.workflow_seed(), derived.schedule_seed());
        assert_ne!(derived.schedule_seed(), derived.fault_seed());
        assert_ne!(derived.workflow_seed(), derived.fault_seed());

        let advanced = explicit.advance(5);
        assert_eq!(advanced, SimulationSeedTriple::new(16, 27, 38));

        assert_eq!(explicit.dimension_value(SeedDimension::Workflow), 11);
        assert_eq!(explicit.dimension_value(SeedDimension::Schedule), 22);
        assert_eq!(explicit.dimension_value(SeedDimension::Fault), 33);

        assert_eq!(
            explicit.with_dimension(SeedDimension::Workflow, 99),
            SimulationSeedTriple::new(99, 22, 33)
        );
        assert_eq!(
            explicit.with_dimension(SeedDimension::Schedule, 88),
            SimulationSeedTriple::new(11, 88, 33)
        );
        assert_eq!(
            explicit.with_dimension(SeedDimension::Fault, 77),
            SimulationSeedTriple::new(11, 22, 77)
        );
        let mut ordered = std::collections::BTreeSet::new();
        ordered.insert(explicit);
        ordered.insert(advanced);
        assert_eq!(ordered.len(), 2);
        assert!(explicit < advanced);
        let mut hashed = std::collections::HashSet::new();
        hashed.insert(explicit);
        assert!(hashed.contains(&explicit));
    }

    mod shrink_step {
        use super::*;

        #[test]
        fn halves_nonzero_dimension_and_returns_none_at_zero() {
            let zero = SimulationSeedTriple::new(0, 0, 0);
            for &dim in SeedDimension::members() {
                assert_eq!(zero.shrink_step(dim), None);
                assert_eq!(dim.to_string(), dim.as_str());
                assert_eq!(dim.as_str().parse::<SeedDimension>(), Ok(dim));
                let dim_json = serde_json::to_string(&dim);
                assert!(dim_json.is_ok());
                if let Ok(raw) = dim_json {
                    assert_eq!(serde_json::from_str::<SeedDimension>(&raw).ok(), Some(dim));
                }
            }
            assert!("invalid".parse::<SeedDimension>().is_err());
            assert!(serde_json::from_str::<SeedDimension>("\"bogus\"").is_err());
            assert!(serde_json::from_str::<SeedDimension>("123").is_err());
            let sample = SimulationSeedTriple::new(11, 22, 33);
            assert_eq!(sample.into_parts(), (11, 22, 33));
            let triple_json = serde_json::to_string(&sample);
            assert!(triple_json.is_ok());
            if let Ok(raw) = triple_json {
                assert_eq!(serde_json::from_str::<SimulationSeedTriple>(&raw).ok(), Some(sample));
            }
            assert!(serde_json::from_str::<SimulationSeedTriple>("{}").is_err());
            assert!(serde_json::from_str::<SimulationSeedTriple>("[11,22,33]").is_err());
            assert!(serde_json::from_str::<SimulationSeedTriple>("123").is_err());
            let triple = SimulationSeedTriple::new(10, 1, 7);
            assert_eq!(
                triple.shrink_step(SeedDimension::Workflow),
                Some(SimulationSeedTriple::new(5, 1, 7))
            );
            assert_eq!(
                triple.shrink_step(SeedDimension::Schedule),
                Some(SimulationSeedTriple::new(10, 0, 7))
            );
            assert_eq!(
                triple.shrink_step(SeedDimension::Fault),
                Some(SimulationSeedTriple::new(10, 1, 3))
            );
            assert!(SimulationSeedTriple::new(5, 1, 7).strictly_dominates_smaller(triple));
            assert!(SimulationSeedTriple::new(10, 0, 7).strictly_dominates_smaller(triple));
            assert!(SimulationSeedTriple::new(10, 1, 3).strictly_dominates_smaller(triple));
            assert!(!triple.strictly_dominates_smaller(triple));
            assert!(!SimulationSeedTriple::new(11, 0, 0).strictly_dominates_smaller(triple));
        }
    }

    mod shrink_candidates {
        use super::*;

        #[test]
        fn generates_per_dimension_strictly_smaller_candidates() {
            assert_eq!(
                SimulationSeedTriple::new(0, 0, 0).shrink_candidates(),
                Vec::<SimulationSeedTriple>::new()
            );

            let one = SimulationSeedTriple::new(1, 0, 4);
            let cands = one.shrink_candidates();
            assert_eq!(
                cands,
                vec![
                    SimulationSeedTriple::new(0, 0, 4),
                    SimulationSeedTriple::new(1, 0, 0),
                    SimulationSeedTriple::new(1, 0, 2),
                ]
            );
            for cand in cands {
                assert!(cand.strictly_dominates_smaller(one));
            }
        }
    }

    mod shrink_failing {
        use super::*;

        #[test]
        fn independently_minimizes_each_dimension_to_exact_failure_threshold() {
            let initial = SimulationSeedTriple::new(1000, 500, 250);
            let min_workflow_and_fault =
                initial.shrink_failing(|t| *t.workflow_seed() >= 37 && *t.fault_seed() >= 19);
            assert_eq!(min_workflow_and_fault, SimulationSeedTriple::new(37, 0, 19));

            let already_zero = SimulationSeedTriple::new(0, 0, 0).shrink_failing(|_| true);
            assert_eq!(already_zero, SimulationSeedTriple::new(0, 0, 0));

            let zero_fails = initial.shrink_failing(|_| true);
            assert_eq!(zero_fails, SimulationSeedTriple::new(0, 0, 0));
        }
    }

    mod shrink_same_failure {
        use super::*;

        #[test]
        fn preserves_exact_failure_class_and_rejects_error_substitution() {
            let start = SimulationSeedTriple::new(100, 50, 25);

            // Non-failing seed returns None.
            assert_eq!(start.shrink_same_failure(|_| None), None);

            // Below threshold 10 on workflow or 7 on fault, a DIFFERENT failure class fires.
            // The shrinker must NOT substitute the different failure class.
            let shrunk = start.shrink_same_failure(|t| {
                let w = *t.workflow_seed();
                let f = *t.fault_seed();
                if w >= 10 && f >= 7 {
                    Some(format!("InvalidPhase {{ job: JobId({}) }} expected 1, got 2", w + f))
                } else if w < 10 {
                    Some("InvalidPhase { job: JobId(1) } expected 2, got 1".to_owned())
                } else {
                    Some("UnknownJob(JobId(1))".to_owned())
                }
            });
            assert_eq!(
                shrunk,
                Some((
                    SimulationSeedTriple::new(10, 0, 7),
                    "InvalidPhase { job: JobId(17) } expected 1, got 2".to_owned(),
                ))
            );
        }
    }
}

mod normalize_failure_signature {
    use super::super::normalize_failure_signature;

    #[test]
    fn elides_only_identifier_numbers_and_distinguishes_all_other_numbers() {
        for (a, b) in [
            ("InvalidPhase { job: JobId(68) }", "InvalidPhase { job: JobId(7) }"),
            ("job 12 of scope 3 is lost", "job 9 of scope 41 is lost"),
            (
                "Repeated(EventId { producer: 1, seq: 20 })",
                "Repeated(EventId { producer: 2, seq: 3 })",
            ),
            ("event 99 failed", "event 1 failed"),
        ] {
            assert_eq!(normalize_failure_signature(a), normalize_failure_signature(b));
        }

        for (a, b) in [
            ("UnknownJob(JobId(68))", "InvalidPhase { job: JobId(68) }"),
            ("panic: expected 1, got 2", "panic: expected 2, got 1"),
            ("JobId(4) after 30 ms", "JobId(4) after 40 ms"),
            ("Backend(\"os error 28\")", "Backend(\"os error 2\")"),
        ] {
            assert_ne!(normalize_failure_signature(a), normalize_failure_signature(b));
        }
    }
}

mod sim_seed {
    use super::*;

    #[test]
    fn wraps_formats_and_converts_raw_u64() {
        let seed = SimSeed::new(42);
        assert_eq!(seed, SimSeed(42));
        assert_eq!(seed, SimSeed::from(42u64));
        assert_eq!(seed.as_u64(), 42);
        assert_eq!(seed.to_string(), "42");
    }
}

mod sim_rng {
    use super::*;

    mod next_u64 {
        use super::*;

        #[test]
        fn matches_known_splitmix64_vectors_and_replays_identically() {
            let mut a = SimRng::new(SimSeed::new(0));
            let mut b = SimRng::from_u64(0);
            assert_eq!(a.state(), 0);
            // Canonical SplitMix64 reference output for initial state 0.
            let first = a.next_u64();
            assert_eq!(first, 0xe220_a839_7b1d_cdaf);
            assert_eq!(b.next_u64(), first);
            assert_eq!(a.state(), 0x9e37_79b9_7f4a_7c15);
            assert_eq!(a.next_u64(), b.next_u64());
        }
    }

    mod next_usize_below {
        use super::*;

        #[test]
        fn returns_zero_for_trivial_bounds_and_respects_upper_limit() {
            let mut rng = SimRng::from_u64(7);
            assert_eq!(rng.next_usize_below(0), 0);
            assert_eq!(rng.next_usize_below(1), 0);
            for _ in 0..64 {
                let val = rng.next_usize_below(5);
                assert!(val < 5);
            }
        }
    }

    mod chance_percent {
        use super::*;

        #[test]
        fn honors_zero_hundred_and_interior_probabilities() {
            let mut rng = SimRng::from_u64(12345);
            let state_before = rng.state();
            assert!(!rng.chance_percent(0));
            assert!(rng.chance_percent(100));
            assert!(rng.chance_percent(255));
            assert_eq!(rng.state(), state_before);

            let mut hits = 0usize;
            for _ in 0..200 {
                if rng.chance_percent(50) {
                    hits += 1;
                }
            }
            assert!(hits > 50 && hits < 150);
        }
    }

    mod shuffle {
        use super::*;

        #[test]
        fn permutes_elements_deterministically_and_handles_short_slices() {
            let mut empty: [u32; 0] = [];
            let mut single = [9u32];
            let mut rng = SimRng::from_u64(99);
            rng.shuffle(&mut empty);
            rng.shuffle(&mut single);
            assert_eq!(single, [9]);

            let mut first = [1, 2, 3, 4, 5, 6, 7, 8];
            let mut second = first;
            SimRng::from_u64(99).shuffle(&mut first);
            SimRng::from_u64(99).shuffle(&mut second);
            assert_eq!(first, second);
            assert_ne!(first, [1, 2, 3, 4, 5, 6, 7, 8]);
            first.sort_unstable();
            assert_eq!(first, [1, 2, 3, 4, 5, 6, 7, 8]);
        }
    }
}
