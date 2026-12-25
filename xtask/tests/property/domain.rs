use proptest::prelude::*;

use super::{
    AxisCounts, CoverageAxis, CoverageFloor, CoverageSuite, CoverageTotals, CrateTier, GitOid,
    MAX_MUTANT_TIMEOUT_SECS, MIN_MUTANT_TIMEOUT_SECS, MutantTimeoutSecs, ScenarioTag,
    TierDependencyKind,
};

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

    #[test]
    fn coverage_floor_predicates_match_per_axis_limits_and_strict_implication(
        r_cov in 0u64..100,
        r_miss in 0u64..20,
        f_cov in 0u64..100,
        f_miss in 0u64..20,
        l_cov in 0u64..100,
        l_miss in 0u64..20,
        b_cov in 0u64..100,
        b_miss in 0u64..20,
        r_lim in 0u64..20,
        f_lim in 0u64..20,
        l_lim in 0u64..20,
        b_lim in 0u64..20,
    ) {
        let floor = CoverageFloor::from_limits(r_lim, f_lim, l_lim, b_lim);
        let r = AxisCounts::try_new(r_cov + r_miss, r_cov, r_miss);
        let f = AxisCounts::try_new(f_cov + f_miss, f_cov, f_miss);
        let l = AxisCounts::try_new(l_cov + l_miss, l_cov, l_miss);
        let b = AxisCounts::try_new(b_cov + b_miss, b_cov, b_miss);
        if let (Ok(r), Ok(f), Ok(l), Ok(b)) = (r, f, l, b) {
            let totals = CoverageTotals::new(r, f, l, b);
            for &kind in CoverageAxis::members() {
                prop_assert_eq!(
                    floor.exceeds(kind, totals.axis(kind)),
                    totals.axis(kind).missed_count() > floor.axis_limit(kind)
                );
            }
            let expected_pass = totals.is_non_vacuous()
                && r_miss <= r_lim
                && f_miss <= f_lim
                && l_miss <= l_lim
                && b_miss <= b_lim;
            prop_assert_eq!(floor.passes_floor(totals), expected_pass);
            if totals.passes_strict() {
                prop_assert!(floor.passes_floor(totals));
            }
            let expected_ratchet = expected_pass
                && (r_miss < r_lim || f_miss < f_lim || l_miss < l_lim || b_miss < b_lim);
            prop_assert_eq!(floor.can_ratchet(totals), expected_ratchet);
        }
    }

    #[test]
    fn crate_tier_dependency_classification_matches_strict_order(
        raw_from in 0u8..=5,
        raw_to in 0u8..=5,
    ) {
        let from = CrateTier::try_new(raw_from);
        let to = CrateTier::try_new(raw_to);
        prop_assert!(from.is_ok() && to.is_ok());
        if let (Ok(from), Ok(to)) = (from, to) {
            let kind = from.classify_dependency(to);
            let expected = if raw_from == 0 {
                TierDependencyKind::Tier0Forbidden
            } else if raw_to > raw_from {
                TierDependencyKind::Upward
            } else if raw_to == raw_from {
                TierDependencyKind::Lateral
            } else {
                TierDependencyKind::Downward
            };
            prop_assert_eq!(kind, expected);
            prop_assert_eq!(from.is_strictly_downward(to), kind == TierDependencyKind::Downward);
        }
    }

    #[test]
    fn git_oid_placeholder_predicate_matches_suffix_oracle(
        prefix in "[0-9a-fA-F]{24}",
        suffix in prop_oneof![Just("0000000000000000".to_owned()), "[0-9a-fA-F]{16}"],
    ) {
        let full = format!("{prefix}{suffix}");
        let oid = GitOid::try_new(full.clone());
        prop_assert!(oid.is_ok());
        if let Ok(oid) = oid {
            prop_assert_eq!(
                oid.is_zero_padded_placeholder(),
                full.len() == 40 && full.ends_with("0000000000000000")
            );
        }
    }

    #[test]
    fn scenario_tag_parse_and_display_round_trip(
        prefix in "[A-Z]{1,12}",
        digits in "[0-9]{1,6}",
    ) {
        let raw = format!("@{prefix}-{digits}");
        let parsed = ScenarioTag::parse_tag(&raw);
        prop_assert!(parsed.is_ok());
        if let Ok(tag) = parsed {
            prop_assert_eq!(tag.to_string(), raw);
        }
    }

    #[test]
    fn mutant_timeout_secs_from_u16_accepts_iff_within_bounded_range(raw in 0u16..=1000) {
        let parsed = MutantTimeoutSecs::from_u16(raw);
        let in_bounds = (MIN_MUTANT_TIMEOUT_SECS..=MAX_MUTANT_TIMEOUT_SECS).contains(&raw);
        prop_assert_eq!(parsed.is_some(), in_bounds);
        if let Some(timeout) = parsed {
            prop_assert_eq!(timeout.as_u16(), raw);
        }
    }

    #[test]
    fn coverage_suite_wire_round_trip_and_seed_policy_matches_variant(idx in 0usize..3) {
        let suite = CoverageSuite::members()[idx];
        prop_assert_eq!(CoverageSuite::parse(suite.as_str()), Ok(suite));
        prop_assert_eq!(
            suite.proptest_rng_seed().is_some(),
            suite == CoverageSuite::Property
        );
        prop_assert_eq!(
            suite.nextest_filter_expr().is_some(),
            suite != CoverageSuite::Combined
        );
    }
}
