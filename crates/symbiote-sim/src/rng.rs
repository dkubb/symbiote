//! Pure, zero-unsafe `SplitMix64` deterministic random generator and 3-seed
//! stream separation (`SimulationSeedTriple`) for simulation worlds.

use core::fmt;

/// Distinct `SplitMix64` mixing salt for deriving the workflow generation seed stream.
const WORKFLOW_SEED_SALT: u64 = 0x9e37_79b9_7f4a_7c15;
/// Distinct `SplitMix64` mixing salt for deriving the schedule/delivery seed stream.
const SCHEDULE_SEED_SALT: u64 = 0xbf58_476d_1ce4_e5b9;
/// Distinct `SplitMix64` mixing salt for deriving the fault-injection seed stream.
const FAULT_SEED_SALT: u64 = 0x94d0_49bb_1331_11eb;

/// Explicit 64-bit seed controlling deterministic simulation choices on one stream.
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

/// Closed three-dimension axis taxonomy for independent DST seed separation
/// and per-dimension shrinking (`workflow`, `schedule`, `fault`).
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SeedDimension {
    /// Workflow topology, catalog, and domain-input generation stream.
    #[verin(wire = "workflow")]
    Workflow,
    /// Scheduler policy, delivery ordering, and latency interleaving stream.
    #[verin(wire = "schedule")]
    Schedule,
    /// Fault-injection profile, crash recovery, store faults, and replay confluence stream.
    #[verin(wire = "fault")]
    Fault,
}

/// Pure `SplitMix64` finalizer mapping a 64-bit input into a well-mixed 64-bit seed.
#[inline]
#[must_use]
const fn splitmix64_mix(mut z: u64) -> u64 {
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

/// Independent three-stream deterministic seed triple separating workflow
/// generation (`workflow_seed`), scheduling/delivery (`schedule_seed`), and
/// fault injection (`fault_seed`).
#[verin::model]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SimulationSeedTriple {
    /// Independent 64-bit seed governing workflow topology and input generation.
    workflow_seed: u64,
    /// Independent 64-bit seed governing scheduling, ranker, and delivery order.
    schedule_seed: u64,
    /// Independent 64-bit seed governing fault injection, crash timing, and confluence trials.
    fault_seed: u64,
}

impl SimulationSeedTriple {
    /// Deterministically derive three independent seed streams from a single legacy `u64` seed.
    #[inline]
    #[must_use]
    pub const fn from_single_seed(seed: u64) -> Self {
        Self::new(
            splitmix64_mix(seed.wrapping_add(WORKFLOW_SEED_SALT)),
            splitmix64_mix(seed.wrapping_add(SCHEDULE_SEED_SALT)),
            splitmix64_mix(seed.wrapping_add(FAULT_SEED_SALT)),
        )
    }

    /// Wrap the `workflow_seed` component as a [`SimSeed`].
    #[inline]
    #[must_use]
    pub const fn workflow_sim_seed(self) -> SimSeed {
        SimSeed(self.workflow_seed)
    }

    /// Wrap the `schedule_seed` component as a [`SimSeed`].
    #[inline]
    #[must_use]
    pub const fn schedule_sim_seed(self) -> SimSeed {
        SimSeed(self.schedule_seed)
    }

    /// Wrap the `fault_seed` component as a [`SimSeed`].
    #[inline]
    #[must_use]
    pub const fn fault_sim_seed(self) -> SimSeed {
        SimSeed(self.fault_seed)
    }

    /// Construct a fresh [`SimRng`] seeded solely by `workflow_seed`.
    #[inline]
    #[must_use]
    pub const fn workflow_rng(self) -> SimRng {
        SimRng::from_u64(self.workflow_seed)
    }

    /// Construct a fresh [`SimRng`] seeded solely by `schedule_seed`.
    #[inline]
    #[must_use]
    pub const fn schedule_rng(self) -> SimRng {
        SimRng::from_u64(self.schedule_seed)
    }

    /// Construct a fresh [`SimRng`] seeded solely by `fault_seed`.
    #[inline]
    #[must_use]
    pub const fn fault_rng(self) -> SimRng {
        SimRng::from_u64(self.fault_seed)
    }

    /// Advance all three streams deterministically by `offset` for multi-seed sweeps.
    #[inline]
    #[must_use]
    pub const fn advance(self, offset: u64) -> Self {
        Self::new(
            self.workflow_seed.wrapping_add(offset),
            self.schedule_seed.wrapping_add(offset),
            self.fault_seed.wrapping_add(offset),
        )
    }

    /// Generate strictly smaller independent per-dimension shrink candidates
    /// moving one dimension at a time toward `0` while keeping the other two fixed.
    #[must_use]
    pub fn shrink_candidates(self) -> Vec<Self> {
        let mut out = Vec::with_capacity(6);
        for &dim in SeedDimension::members() {
            let cur = self.dimension_value(dim);
            if cur == 0 {
                continue;
            }
            let zeroed = self.with_dimension(dim, 0);
            out.push(zeroed);
            let halved = self.with_dimension(dim, cur / 2);
            if halved != zeroed {
                out.push(halved);
            }
        }
        out
    }

    fn shrink_failing_dyn(self, still_fails: &mut dyn FnMut(Self) -> bool) -> Self {
        let mut best = self;
        for &dim in SeedDimension::members() {
            let current = best.dimension_value(dim);
            if current == 0 {
                continue;
            }
            let zero_cand = best.with_dimension(dim, 0);
            if still_fails(zero_cand) {
                best = zero_cand;
                continue;
            }
            // Binary search over `(lo, hi]` where `lo` passes and `hi` fails.
            let mut lo = 0u64;
            let mut hi = current;
            while hi - lo > 1 {
                let mid = lo + (hi - lo) / 2;
                let cand = best.with_dimension(dim, mid);
                if still_fails(cand) {
                    hi = mid;
                    best = cand;
                } else {
                    lo = mid;
                }
            }
        }
        best
    }

    /// Deterministically shrink `self` one dimension at a time (`Workflow`, then
    /// `Schedule`, then `Fault`) using binary reduction while `still_fails`
    /// returns `true`, returning the minimal failing [`SimulationSeedTriple`].
    #[must_use]
    pub fn shrink_failing<F>(self, mut still_fails: F) -> Self
    where
        F: FnMut(Self) -> bool,
    {
        self.shrink_failing_dyn(&mut still_fails)
    }

    fn shrink_same_failure_dyn(
        self,
        classify_failure: &mut dyn FnMut(Self) -> Option<String>,
    ) -> Option<(Self, String)> {
        let initial_failure = classify_failure(self)?;
        let target_sig = normalize_failure_signature(&initial_failure);
        let mut best_failure = initial_failure;
        let best_triple = self.shrink_failing_dyn(&mut |cand| match classify_failure(cand) {
            Some(err) if normalize_failure_signature(&err) == target_sig => {
                best_failure = err;
                true
            }
            Some(_) | None => false,
        });
        Some((best_triple, best_failure))
    }

    /// Deterministically shrink `self` one dimension at a time (`Workflow`, then
    /// `Schedule`, then `Fault`) while `classify_failure` reproduces the **same**
    /// normalized failure class ([`normalize_failure_signature`]).
    ///
    /// Returns `None` when `self` does not fail; otherwise returns the minimal
    /// failing triple together with its matching failure message, refusing any
    /// candidate that substitutes a different error class.
    #[must_use]
    pub fn shrink_same_failure<F>(self, mut classify_failure: F) -> Option<(Self, String)>
    where
        F: FnMut(Self) -> Option<String>,
    {
        self.shrink_same_failure_dyn(&mut classify_failure)
    }
}

/// Return `true` when an ASCII digit run immediately following `prefix` belongs
/// to a domain identifier (`*Id(`, `*Id { ...`, `job `, `event `, `scope `).
fn precedes_id_number(prefix: &str) -> bool {
    let in_id_delimiter = prefix
        .rfind(['(', '{'])
        .filter(|&at| !prefix[at..].contains([')', '}']))
        .is_some_and(|at| prefix[..at].trim_end().ends_with("Id"));
    in_id_delimiter || ["job ", "event ", "scope "].iter().any(|word| prefix.ends_with(word))
}

/// Normalize a diagnostic failure string for failure-class equivalence by
/// eliding only numeric values belonging to domain identifiers while preserving
/// every non-identifier number and error variant verbatim.
#[must_use]
pub fn normalize_failure_signature(failure: &str) -> String {
    let mut out = String::with_capacity(failure.len());
    let mut rest = failure;
    while let Some(at) = rest.find(|c: char| c.is_ascii_digit()) {
        let (before, from) = rest.split_at(at);
        let end = from.find(|c: char| !c.is_ascii_digit()).unwrap_or(from.len());
        out.push_str(before);
        if !precedes_id_number(&out) {
            out.push_str(&from[..end]);
        }
        rest = &from[end..];
    }
    out.push_str(rest);
    out
}

impl From<SimSeed> for SimulationSeedTriple {
    #[inline]
    fn from(seed: SimSeed) -> Self {
        Self::from_single_seed(seed.as_u64())
    }
}

impl fmt::Display for SimulationSeedTriple {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "(workflow={}, schedule={}, fault={})",
            self.workflow_seed, self.schedule_seed, self.fault_seed
        )
    }
}

verin::verus! {
    impl SimulationSeedTriple {
        /// Specification helper selecting one dimension value from `self`.
        pub open spec fn spec_dimension_value(self, dim: SeedDimension) -> u64 {
            match dim {
                SeedDimension::Workflow => self.spec_workflow_seed(),
                SeedDimension::Schedule => self.spec_schedule_seed(),
                SeedDimension::Fault => self.spec_fault_seed(),
            }
        }

        /// Return the raw 64-bit seed stored in `dim`.
        #[inline]
        #[must_use]
        pub const fn dimension_value(self, dim: SeedDimension) -> (out: u64)
            ensures
                out == self.spec_dimension_value(dim),
        {
            match dim {
                SeedDimension::Workflow => self.workflow_seed,
                SeedDimension::Schedule => self.schedule_seed,
                SeedDimension::Fault => self.fault_seed,
            }
        }

        /// Return a copy of `self` replacing only `dim` with `value` and preserving
        /// the other two seed dimensions untouched.
        #[inline]
        #[must_use]
        pub const fn with_dimension(self, dim: SeedDimension, value: u64) -> (out: Self)
            ensures
                out.spec_dimension_value(dim) == value,
                dim != SeedDimension::Workflow ==> out.spec_workflow_seed() == self.spec_workflow_seed(),
                dim != SeedDimension::Schedule ==> out.spec_schedule_seed() == self.spec_schedule_seed(),
                dim != SeedDimension::Fault ==> out.spec_fault_seed() == self.spec_fault_seed(),
        {
            match dim {
                SeedDimension::Workflow => Self::new(value, self.schedule_seed, self.fault_seed),
                SeedDimension::Schedule => Self::new(self.workflow_seed, value, self.fault_seed),
                SeedDimension::Fault => Self::new(self.workflow_seed, self.schedule_seed, value),
            }
        }

        /// Halve the selected `dim` toward `0` while keeping the other two dimensions fixed.
        ///
        /// Returns `None` when `dim` is already `0`.
        #[inline]
        #[must_use]
        pub const fn shrink_step(self, dim: SeedDimension) -> (out: Option<Self>)
            ensures
                match out {
                    Some(next) => {
                        self.spec_dimension_value(dim) > 0
                            && next.spec_dimension_value(dim) < self.spec_dimension_value(dim)
                            && next.spec_dimension_value(dim) == self.spec_dimension_value(dim) / 2
                            && (dim != SeedDimension::Workflow
                                ==> next.spec_workflow_seed() == self.spec_workflow_seed())
                            && (dim != SeedDimension::Schedule
                                ==> next.spec_schedule_seed() == self.spec_schedule_seed())
                            && (dim != SeedDimension::Fault
                                ==> next.spec_fault_seed() == self.spec_fault_seed())
                    }
                    None => self.spec_dimension_value(dim) == 0,
                },
        {
            let current = self.dimension_value(dim);
            if current == 0 {
                None
            } else {
                Some(self.with_dimension(dim, current / 2))
            }
        }

        /// Return `true` when `self` is strictly smaller than `other` in at least one
        /// dimension and no larger in any dimension (component-wise dominance).
        #[inline]
        #[must_use]
        pub const fn strictly_dominates_smaller(self, other: Self) -> (out: bool)
            ensures
                out <==> (
                    self.spec_workflow_seed() <= other.spec_workflow_seed()
                        && self.spec_schedule_seed() <= other.spec_schedule_seed()
                        && self.spec_fault_seed() <= other.spec_fault_seed()
                        && (self.spec_workflow_seed() < other.spec_workflow_seed()
                            || self.spec_schedule_seed() < other.spec_schedule_seed()
                            || self.spec_fault_seed() < other.spec_fault_seed())
                ),
        {
            self.workflow_seed <= other.workflow_seed
                && self.schedule_seed <= other.schedule_seed
                && self.fault_seed <= other.fault_seed
                && (self.workflow_seed < other.workflow_seed
                    || self.schedule_seed < other.schedule_seed
                    || self.fault_seed < other.fault_seed)
        }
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
