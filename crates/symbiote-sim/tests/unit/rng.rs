use super::{SimRng, SimSeed};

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
