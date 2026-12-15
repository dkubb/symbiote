use super::{AxisCounts, CoverageAxis, CoverageToolchain, CoverageTotals};

#[test]
fn coverage_axis_closed_set_round_trips_and_formats_display_names() {
    for &axis in CoverageAxis::members() {
        assert_eq!(CoverageAxis::parse(axis.as_str()), Ok(axis));
        assert_ne!(axis.display_name(), "");
    }
    assert!(CoverageAxis::parse("unknown").is_err());
}

#[test]
fn coverage_toolchain_normalizes_and_rejects_invalid_characters() {
    assert_eq!(
        CoverageToolchain::try_new("  nightly-2026-12-09  ".to_owned())
            .map(CoverageToolchain::into_inner),
        Ok("nightly-2026-12-09".to_owned())
    );
    assert!(CoverageToolchain::try_new(String::new()).is_err());
    assert!(CoverageToolchain::try_new("   ".to_owned()).is_err());
    assert!(CoverageToolchain::try_new("nightly bad".to_owned()).is_err());
    assert!(CoverageToolchain::try_new("nightly/evil".to_owned()).is_err());
    assert!(CoverageToolchain::try_new("a".repeat(129)).is_err());
}

#[test]
fn axis_counts_enforces_accounting_invariant_and_predicates() -> Result<(), String> {
    let full = AxisCounts::try_new(100, 100, 0).map_err(|e| e.to_string())?;
    assert!(full.is_non_vacuous());
    assert!(!full.has_misses());
    assert!(full.passes_strict());
    assert_eq!(full.total_count(), 100);
    assert_eq!(full.covered_count(), 100);
    assert_eq!(full.missed_count(), 0);
    assert_eq!(full.format_pct(), "100.00%");
    assert_eq!(full.format_dst_pct(), "100.00%");

    let missed = AxisCounts::try_new(100, 99, 1).map_err(|e| e.to_string())?;
    assert!(missed.is_non_vacuous());
    assert!(missed.has_misses());
    assert!(!missed.passes_strict());
    assert_eq!(missed.format_pct(), "99.00%");

    let vacuous = AxisCounts::zero();
    assert!(!vacuous.is_non_vacuous());
    assert!(!vacuous.has_misses());
    assert!(!vacuous.passes_strict());
    assert_eq!(vacuous.format_pct(), "0.00% (vacuous)");
    assert_eq!(vacuous.format_dst_pct(), "100.00%");

    assert!(AxisCounts::try_new(10, 11, 0).is_err());
    assert!(AxisCounts::try_new(10, 5, 6).is_err());
    assert!(AxisCounts::try_new(10, 5, 4).is_err());
    assert!(AxisCounts::try_new(u64::MAX, u64::MAX, 1).is_err());
    assert_eq!(AxisCounts::from_count_and_covered(10, 11), None);
    assert_eq!(AxisCounts::from_count_and_missed(10, 11), None);
    assert_eq!(
        AxisCounts::from_count_and_missed(200, 40).map(AxisCounts::covered_count),
        Some(160)
    );
    assert_eq!(
        AxisCounts::from_count_and_covered(200, 160).map(AxisCounts::missed_count),
        Some(40)
    );

    let max_axis = AxisCounts::try_new(u64::MAX, u64::MAX, 0).map_err(|e| e.to_string())?;
    let one = AxisCounts::try_new(1, 1, 0).map_err(|e| e.to_string())?;
    assert_eq!(max_axis.checked_add(one), None);
    Ok(())
}

#[test]
fn coverage_totals_tracks_non_vacuous_and_strict_gates() -> Result<(), String> {
    let ok_axis = AxisCounts::try_new(10, 10, 0).map_err(|e| e.to_string())?;
    let miss_axis = AxisCounts::try_new(10, 9, 1).map_err(|e| e.to_string())?;
    let totals_ok = CoverageTotals::new(ok_axis, ok_axis, ok_axis, ok_axis);
    assert!(totals_ok.is_non_vacuous());
    assert!(!totals_ok.has_misses());
    assert!(totals_ok.passes_strict());
    assert_eq!(totals_ok.axis(CoverageAxis::Branches), ok_axis);

    let totals_miss = CoverageTotals::new(ok_axis, ok_axis, ok_axis, miss_axis);
    assert!(totals_miss.is_non_vacuous());
    assert!(totals_miss.has_misses());
    assert!(!totals_miss.passes_strict());

    let totals_vacuous = CoverageTotals::new(ok_axis, ok_axis, ok_axis, AxisCounts::zero());
    assert!(!totals_vacuous.is_non_vacuous());
    assert!(!totals_vacuous.has_misses());
    assert!(!totals_vacuous.passes_strict());

    let doubled = totals_ok.checked_add(totals_ok);
    assert!(doubled.is_some());
    if let Some(sum) = doubled {
        assert_eq!(sum.axis(CoverageAxis::Regions).total_count(), 20);
        assert!(sum.passes_strict());
    }
    Ok(())
}
