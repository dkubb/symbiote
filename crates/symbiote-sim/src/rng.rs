//! Pure, zero-unsafe `SplitMix64` deterministic random generator for simulation worlds.

use core::fmt;

/// Explicit 64-bit seed controlling all deterministic simulation choices.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SimSeed(pub u64);

impl SimSeed {
    /// Wrap a raw `u64` value as a [`SimSeed`].
    #[inline]
    #[must_use]
    pub const fn new(raw: u64) -> Self {
        Self(raw)
    }

    /// Return the underlying raw `u64` seed value.
    #[inline]
    #[must_use]
    pub const fn as_u64(self) -> u64 {
        self.0
    }
}

impl From<u64> for SimSeed {
    #[inline]
    fn from(raw: u64) -> Self {
        Self(raw)
    }
}

impl fmt::Display for SimSeed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Deterministic `SplitMix64` pseudorandom number generator with zero external dependencies.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SimRng {
    state: u64,
}

impl SimRng {
    /// Construct a fresh [`SimRng`] initialized from `seed`.
    #[inline]
    #[must_use]
    pub const fn new(seed: SimSeed) -> Self {
        Self { state: seed.0 }
    }

    /// Construct a fresh [`SimRng`] directly from a raw `u64` seed.
    #[inline]
    #[must_use]
    pub const fn from_u64(seed: u64) -> Self {
        Self { state: seed }
    }

    /// Return the current internal 64-bit `SplitMix64` state.
    #[inline]
    #[must_use]
    pub const fn state(&self) -> u64 {
        self.state
    }

    /// Advance the `SplitMix64` state and return the next pseudorandom `u64`.
    #[inline]
    #[must_use]
    pub const fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    /// Return a pseudorandom `usize` strictly below `bound`, or `0` when `bound <= 1`.
    #[inline]
    #[must_use]
    pub fn next_usize_below(&mut self, bound: usize) -> usize {
        if bound <= 1 {
            return 0;
        }
        let span = u64::try_from(bound).unwrap_or(u64::MAX);
        let raw = self.next_u64() % span;
        usize::try_from(raw).unwrap_or(0)
    }

    /// Return `true` with approximate probability `pct` percent (`0` never, `>= 100` always).
    #[inline]
    #[must_use]
    pub const fn chance_percent(&mut self, pct: u8) -> bool {
        if pct == 0 {
            return false;
        }
        if pct >= 100 {
            return true;
        }
        (self.next_u64() % 100) < (pct as u64)
    }

    /// Deterministically permute `slice` in place using a Fisher-Yates shuffle.
    pub fn shuffle<T>(&mut self, slice: &mut [T]) {
        let len = slice.len();
        for i in (1..len).rev() {
            let j = self.next_usize_below(i + 1);
            slice.swap(i, j);
        }
    }
}

#[cfg(test)]
mod tests {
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
}

#[cfg(test)]
mod proptests {
    use proptest::prelude::*;

    use super::{SimRng, SimSeed};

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
}
