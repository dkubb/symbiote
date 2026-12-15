use proptest::prelude::*;

use super::{AxisCounts, CoverageTotals};

proptest! {
    #[test]
    fn axis_counts_accepts_iff_covered_plus_notcovered_equals_count(
        count in 0u64..10_000,
        covered in 0u64..10_000,
        notcovered in 0u64..10_000,
    ) {
        let res = AxisCounts::try_new(count, covered, notcovered);
        let valid = covered.checked_add(notcovered) == Some(count);
        prop_assert_eq!(res.is_ok(), valid);
        if let Ok(axis) = res {
            prop_assert_eq!(axis.is_non_vacuous(), count > 0);
            prop_assert_eq!(axis.has_misses(), notcovered > 0);
            prop_assert_eq!(axis.passes_strict(), count > 0 && notcovered == 0);
        }
    }

    #[test]
    fn axis_counts_checked_add_preserves_accounting_invariant(
        a_cov in 0u64..1_000_000,
        a_miss in 0u64..1_000_000,
        b_cov in 0u64..1_000_000,
        b_miss in 0u64..1_000_000,
    ) {
        let a = AxisCounts::try_new(a_cov + a_miss, a_cov, a_miss);
        let b = AxisCounts::try_new(b_cov + b_miss, b_cov, b_miss);
        prop_assert!(a.is_ok() && b.is_ok());
        if let (Ok(a), Ok(b)) = (a, b) {
            let sum = a.checked_add(b);
            prop_assert!(sum.is_some());
            if let Some(sum) = sum {
                prop_assert_eq!(sum.total_count(), a.total_count() + b.total_count());
                prop_assert_eq!(sum.covered_count(), a.covered_count() + b.covered_count());
                prop_assert_eq!(sum.missed_count(), a.missed_count() + b.missed_count());
                prop_assert_eq!(sum.covered_count() + sum.missed_count(), sum.total_count());
            }
        }
    }

    #[test]
    fn coverage_totals_passes_strict_iff_non_vacuous_and_no_misses(
        r_cov in 0u64..100,
        r_miss in 0u64..5,
        f_cov in 0u64..100,
        f_miss in 0u64..5,
        l_cov in 0u64..100,
        l_miss in 0u64..5,
        b_cov in 0u64..100,
        b_miss in 0u64..5,
    ) {
        let r = AxisCounts::try_new(r_cov + r_miss, r_cov, r_miss);
        let f = AxisCounts::try_new(f_cov + f_miss, f_cov, f_miss);
        let l = AxisCounts::try_new(l_cov + l_miss, l_cov, l_miss);
        let b = AxisCounts::try_new(b_cov + b_miss, b_cov, b_miss);
        if let (Ok(r), Ok(f), Ok(l), Ok(b)) = (r, f, l, b) {
            let totals = CoverageTotals::new(r, f, l, b);
            prop_assert_eq!(totals.passes_strict(), totals.is_non_vacuous() && !totals.has_misses());
        }
    }
}
