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
#[path = "../tests/unit/rng.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/rng.rs"]
mod proptests;
