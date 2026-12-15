//! Verus-verified `verin` domain types, closed sets, and models for `xtask`.

#[cfg(verus_keep_ghost)]
use vstd::prelude::{int, use_type_invariant};

/// Closed four-axis LLVM-cov coverage metric taxonomy.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum CoverageAxis {
    /// Instrumented region coverage.
    #[verin(wire = "regions")]
    Regions,
    /// Instrumented function coverage.
    #[verin(wire = "functions")]
    Functions,
    /// Instrumented line coverage.
    #[verin(wire = "lines")]
    Lines,
    /// Instrumented branch coverage (nightly `--branch`).
    #[verin(wire = "branches")]
    Branches,
}

impl CoverageAxis {
    /// Return the capitalized display label used in summary tables.
    #[must_use]
    pub const fn display_name(self) -> &'static str {
        match self {
            Self::Regions => "Regions",
            Self::Functions => "Functions",
            Self::Lines => "Lines",
            Self::Branches => "Branches",
        }
    }
}

/// Validated Rustup toolchain identifier for `cargo xtask coverage` (`1..=128` ASCII bytes).
#[verin::domain(
    normalize(trim_ascii),
    bytes(1..=128),
    each_char(ascii_alphanumeric | '-' | '_' | '.')
)]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CoverageToolchain(String);

/// Coverage counts for one LLVM-cov metric axis with Verus-verified accounting
/// invariant `covered + notcovered == count`.
#[verin::model]
#[verin::check(
    InconsistentCounts,
    "coverage axis counts must satisfy covered + notcovered == count",
    exec = Self::check_counts,
    spec = Self::spec_counts
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AxisCounts {
    /// Total instrumented items on this axis.
    count: u64,
    /// Covered items on this axis.
    covered: u64,
    /// Uncovered (missed) items on this axis (`count - covered`).
    notcovered: u64,
}

impl Default for AxisCounts {
    #[inline]
    fn default() -> Self {
        Self::zero()
    }
}

impl AxisCounts {
    /// Format the strict coverage percentage, flagging zero-count axes as vacuous.
    #[must_use]
    pub fn format_pct(self) -> String {
        if !self.is_non_vacuous() {
            return "0.00% (vacuous)".to_owned();
        }
        let bps = u128::from(self.covered)
            .saturating_mul(10_000)
            .checked_div(u128::from(self.count))
            .unwrap_or(0);
        let whole = bps / 100;
        let frac = bps % 100;
        format!("{whole}.{frac:02}%")
    }

    /// Format the DST-only coverage percentage (`100.00%` when zero items exist).
    #[must_use]
    pub fn format_dst_pct(self) -> String {
        if !self.is_non_vacuous() {
            return "100.00%".to_owned();
        }
        let bps = u128::from(self.covered)
            .saturating_mul(10_000)
            .checked_div(u128::from(self.count))
            .unwrap_or(0);
        let whole = bps / 100;
        let frac = bps % 100;
        format!("{whole}.{frac:02}%")
    }
}

/// Four-axis workspace totals parsed from `cargo llvm-cov --branch --json --summary-only`.
#[verin::model]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CoverageTotals {
    /// Region coverage totals.
    regions: AxisCounts,
    /// Function coverage totals.
    functions: AxisCounts,
    /// Line coverage totals.
    lines: AxisCounts,
    /// Branch coverage totals measured via nightly `--branch` instrumentation.
    branches: AxisCounts,
}

impl Default for CoverageTotals {
    #[inline]
    fn default() -> Self {
        Self::zero()
    }
}

verin::verus! {
    impl AxisCounts {
        /// Specification predicate enforcing exact axis accounting (`covered + notcovered == count`).
        pub open spec fn spec_counts(count: u64, covered: u64, notcovered: u64) -> bool {
            (covered as int) + (notcovered as int) == (count as int)
        }

        /// Executable accounting predicate matching [`Self::spec_counts`].
        #[inline]
        const fn check_counts(count: &u64, covered: &u64, notcovered: &u64) -> (out: bool)
            ensures
                out == Self::spec_counts(*count, *covered, *notcovered),
        {
            match covered.checked_add(*notcovered) {
                Some(sum) => sum == *count,
                None => false,
            }
        }

        /// Specification predicate: `true` when at least one item is instrumented (`count > 0`).
        pub open spec fn spec_is_non_vacuous(self) -> bool {
            self.spec_count() > 0
        }

        /// Specification predicate: `true` when at least one instrumented item is uncovered.
        pub open spec fn spec_has_misses(self) -> bool {
            self.spec_notcovered() > 0
        }

        /// Specification predicate: `true` when non-vacuous with zero uncovered items.
        pub open spec fn spec_passes_strict(self) -> bool {
            self.spec_count() > 0 && self.spec_notcovered() == 0
        }

        /// Construct an all-zero [`AxisCounts`] (`count = 0, covered = 0, notcovered = 0`).
        #[inline]
        #[must_use]
        #[expect(
            clippy::unwrap_used,
            reason = "Verus statically proves AxisCounts::try_new(0, 0, 0) is Ok"
        )]
        pub fn zero() -> (out: Self)
            ensures
                out.spec_count() == 0,
                out.spec_covered() == 0,
                out.spec_notcovered() == 0,
        {
            Self::try_new(0, 0, 0).unwrap()
        }

        /// Construct [`AxisCounts`] from `(count, covered)`, deriving `notcovered = count - covered`.
        #[inline]
        #[must_use]
        #[expect(
            clippy::unwrap_used,
            reason = "Verus statically proves covered + (count - covered) == count when covered <= count"
        )]
        pub(crate) fn from_count_and_covered(count: u64, covered: u64) -> (out: Option<Self>)
            ensures
                match out {
                    Some(axis) => {
                        covered <= count
                            && axis.spec_count() == count
                            && axis.spec_covered() == covered
                            && axis.spec_notcovered() == (count - covered) as u64
                    }
                    None => covered > count,
                },
        {
            if covered <= count {
                Some(Self::try_new(count, covered, count - covered).unwrap())
            } else {
                None
            }
        }

        /// Construct [`AxisCounts`] from `(count, missed)`, deriving `covered = count - missed`.
        #[inline]
        #[must_use]
        #[expect(
            clippy::unwrap_used,
            reason = "Verus statically proves (count - missed) + missed == count when missed <= count"
        )]
        pub(crate) fn from_count_and_missed(count: u64, missed: u64) -> (out: Option<Self>)
            ensures
                match out {
                    Some(axis) => {
                        missed <= count
                            && axis.spec_count() == count
                            && axis.spec_covered() == (count - missed) as u64
                            && axis.spec_notcovered() == missed
                    }
                    None => missed > count,
                },
        {
            if missed <= count {
                Some(Self::try_new(count, count - missed, missed).unwrap())
            } else {
                None
            }
        }

        /// Return the total instrumented count.
        #[inline]
        #[must_use]
        pub const fn total_count(self) -> (out: u64)
            ensures
                out == self.spec_count(),
        {
            self.count
        }

        /// Return the covered item count.
        #[inline]
        #[must_use]
        pub const fn covered_count(self) -> (out: u64)
            ensures
                out == self.spec_covered(),
                out <= self.spec_count(),
        {
            proof {
                use_type_invariant(&self);
            }
            self.covered
        }

        /// Return the missed (`notcovered`) item count.
        #[inline]
        #[must_use]
        pub const fn missed_count(self) -> (out: u64)
            ensures
                out == self.spec_notcovered(),
                out <= self.spec_count(),
                (self.spec_covered() as int) + (out as int) == (self.spec_count() as int),
        {
            proof {
                use_type_invariant(&self);
            }
            self.notcovered
        }

        /// Return `true` when at least one item is instrumented (`count > 0`).
        #[inline]
        #[must_use]
        pub const fn is_non_vacuous(self) -> (out: bool)
            ensures
                out == self.spec_is_non_vacuous(),
        {
            self.count > 0
        }

        /// Return `true` when at least one item is missed (`notcovered > 0`).
        #[inline]
        #[must_use]
        pub const fn has_misses(self) -> (out: bool)
            ensures
                out == self.spec_has_misses(),
        {
            self.notcovered > 0
        }

        /// Return `true` when this axis is non-vacuous and has zero missed items.
        #[inline]
        #[must_use]
        pub const fn passes_strict(self) -> (out: bool)
            ensures
                out == self.spec_passes_strict(),
                out ==> (self.spec_count() > 0 && self.spec_covered() == self.spec_count()),
        {
            proof {
                use_type_invariant(&self);
            }
            self.count > 0 && self.notcovered == 0
        }

        /// Checked component-wise sum preserving `covered + notcovered == count`.
        #[inline]
        #[must_use]
        #[expect(
            clippy::unwrap_used,
            reason = "Verus statically proves sum of valid AxisCounts preserves covered + notcovered == count"
        )]
        #[expect(
            clippy::manual_map,
            reason = "explicit match avoids Option::map closure specs in Verus"
        )]
        pub fn checked_add(self, other: Self) -> (out: Option<Self>)
            ensures
                match out {
                    Some(sum) => {
                        (self.spec_count() as int) + (other.spec_count() as int) <= u64::MAX as int
                            && sum.spec_count() == (self.spec_count() + other.spec_count()) as u64
                            && sum.spec_covered() == (self.spec_covered() + other.spec_covered()) as u64
                            && sum.spec_notcovered()
                                == (self.spec_notcovered() + other.spec_notcovered()) as u64
                    }
                    None => {
                        (self.spec_count() as int) + (other.spec_count() as int) > u64::MAX as int
                    }
                },
        {
            proof {
                use_type_invariant(&self);
                use_type_invariant(&other);
            }
            match self.count.checked_add(other.count) {
                Some(count) => Some(
                    Self::try_new(
                        count,
                        self.covered + other.covered,
                        self.notcovered + other.notcovered,
                    )
                    .unwrap(),
                ),
                None => None,
            }
        }
    }

    impl CoverageTotals {
        /// Specification predicate: `true` when every axis has at least one instrumented item.
        pub open spec fn spec_is_non_vacuous(self) -> bool {
            self.spec_regions().spec_is_non_vacuous()
                && self.spec_functions().spec_is_non_vacuous()
                && self.spec_lines().spec_is_non_vacuous()
                && self.spec_branches().spec_is_non_vacuous()
        }

        /// Specification predicate: `true` when any axis has at least one missed item.
        pub open spec fn spec_has_misses(self) -> bool {
            self.spec_regions().spec_has_misses()
                || self.spec_functions().spec_has_misses()
                || self.spec_lines().spec_has_misses()
                || self.spec_branches().spec_has_misses()
        }

        /// Specification predicate: `true` when every axis passes strict zero-miss gating.
        pub open spec fn spec_passes_strict(self) -> bool {
            self.spec_regions().spec_passes_strict()
                && self.spec_functions().spec_passes_strict()
                && self.spec_lines().spec_passes_strict()
                && self.spec_branches().spec_passes_strict()
        }

        /// Construct an all-zero [`CoverageTotals`].
        #[inline]
        #[must_use]
        pub fn zero() -> (out: Self)
            ensures
                out.spec_regions().spec_count() == 0,
                out.spec_functions().spec_count() == 0,
                out.spec_lines().spec_count() == 0,
                out.spec_branches().spec_count() == 0,
        {
            Self::new(
                AxisCounts::zero(),
                AxisCounts::zero(),
                AxisCounts::zero(),
                AxisCounts::zero(),
            )
        }

        /// Return the [`AxisCounts`] for the requested [`CoverageAxis`].
        #[inline]
        #[must_use]
        pub const fn axis(self, kind: CoverageAxis) -> (out: AxisCounts)
            ensures
                match kind {
                    CoverageAxis::Regions => out == self.spec_regions(),
                    CoverageAxis::Functions => out == self.spec_functions(),
                    CoverageAxis::Lines => out == self.spec_lines(),
                    CoverageAxis::Branches => out == self.spec_branches(),
                },
        {
            match kind {
                CoverageAxis::Regions => self.regions,
                CoverageAxis::Functions => self.functions,
                CoverageAxis::Lines => self.lines,
                CoverageAxis::Branches => self.branches,
            }
        }

        /// Return `true` when all four axes have at least one instrumented item.
        #[inline]
        #[must_use]
        pub const fn is_non_vacuous(self) -> (out: bool)
            ensures
                out == self.spec_is_non_vacuous(),
        {
            self.regions.is_non_vacuous()
                && self.functions.is_non_vacuous()
                && self.lines.is_non_vacuous()
                && self.branches.is_non_vacuous()
        }

        /// Return `true` when any axis has at least one missed item.
        #[inline]
        #[must_use]
        pub const fn has_misses(self) -> (out: bool)
            ensures
                out == self.spec_has_misses(),
        {
            self.regions.has_misses()
                || self.functions.has_misses()
                || self.lines.has_misses()
                || self.branches.has_misses()
        }

        /// Return `true` when all four axes are non-vacuous and have zero missed items.
        #[inline]
        #[must_use]
        pub const fn passes_strict(self) -> (out: bool)
            ensures
                out == self.spec_passes_strict(),
                out <==> (self.spec_is_non_vacuous() && !self.spec_has_misses()),
        {
            self.regions.passes_strict()
                && self.functions.passes_strict()
                && self.lines.passes_strict()
                && self.branches.passes_strict()
        }

        /// Checked component-wise sum across all four coverage axes.
        #[inline]
        #[must_use]
        pub fn checked_add(self, other: Self) -> (out: Option<Self>)
            ensures
                match out {
                    Some(sum) => {
                        sum.spec_regions().spec_count()
                            == (self.spec_regions().spec_count()
                                + other.spec_regions().spec_count()) as u64
                            && sum.spec_functions().spec_count()
                                == (self.spec_functions().spec_count()
                                    + other.spec_functions().spec_count()) as u64
                            && sum.spec_lines().spec_count()
                                == (self.spec_lines().spec_count()
                                    + other.spec_lines().spec_count()) as u64
                            && sum.spec_branches().spec_count()
                                == (self.spec_branches().spec_count()
                                    + other.spec_branches().spec_count()) as u64
                    }
                    None => {
                        (self.spec_regions().spec_count() as int)
                            + (other.spec_regions().spec_count() as int) > u64::MAX as int
                            || (self.spec_functions().spec_count() as int)
                                + (other.spec_functions().spec_count() as int) > u64::MAX as int
                            || (self.spec_lines().spec_count() as int)
                                + (other.spec_lines().spec_count() as int) > u64::MAX as int
                            || (self.spec_branches().spec_count() as int)
                                + (other.spec_branches().spec_count() as int) > u64::MAX as int
                    }
                },
        {
            match (
                self.regions.checked_add(other.regions),
                self.functions.checked_add(other.functions),
                self.lines.checked_add(other.lines),
                self.branches.checked_add(other.branches),
            ) {
                (Some(regions), Some(functions), Some(lines), Some(branches)) => {
                    Some(Self::new(regions, functions, lines, branches))
                }
                _ => None,
            }
        }
    }
}

#[cfg(test)]
#[path = "../tests/unit/domain.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/domain.rs"]
mod proptests;
