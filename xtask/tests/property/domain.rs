use std::num::{NonZeroU8, NonZeroU16, NonZeroU32};
use std::str::FromStr as _;

use proptest::prelude::*;
use verin::Predicate as _;

use super::{
    AxisCounts, CoverageAxis, CoverageFloor, CoverageSuite, CoverageSuiteSelection, CoverageTotals,
    CrateEdge, CrateTier, DstConfluenceTrials, DstSeedCount, GitOid, InvalidGitBranchNameError,
    LeadingDashError, MAX_MUTANT_TIMEOUT_SECS, MIN_MUTANT_TIMEOUT_SECS, MutantTimeoutSecs,
    NoLeadingDash, PullRequestNumber, QueuePlace, ScenarioTag, SourceColumnNumber,
    SourceLineNumber, StaticCrateEdge, TierDependencyKind, ValidGitBranchName, WorkStratum,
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
        prop_assert!(AxisCounts::try_new(u64::MAX, u64::MAX, 1).is_err());
        prop_assert!(!AxisCounts::zero().passes_strict());
        let from_missed = AxisCounts::from_count_and_missed(count, notcovered);
        prop_assert_eq!(from_missed.is_some(), notcovered <= count);
        if let Some(axis) = from_missed {
            prop_assert_eq!(axis.total_count(), count);
            prop_assert_eq!(axis.missed_count(), notcovered);
            prop_assert_eq!(axis.covered_count(), count - notcovered);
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
            if let Ok(ok) = AxisCounts::try_new(1, 1, 0) {
                for vac in [
                    CoverageTotals::new(AxisCounts::zero(), ok, ok, ok),
                    CoverageTotals::new(ok, AxisCounts::zero(), ok, ok),
                    CoverageTotals::new(ok, ok, AxisCounts::zero(), ok),
                    CoverageTotals::new(ok, ok, ok, AxisCounts::zero()),
                ] {
                    prop_assert!(!vac.is_non_vacuous());
                    prop_assert!(!vac.passes_strict());
                }
            }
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
        // Deterministic boundary checks across every axis for passes_floor, can_ratchet, and CoverageSlackCap.
        let fixed_floor = CoverageFloor::from_limits(10, 10, 10, 10);
        let slack_cap = super::CoverageSlackCap::from_limits(0, 0, 0, 0);
        if let (Ok(at_10), Ok(at_9), Ok(at_11)) = (
            AxisCounts::try_new(20, 10, 10),
            AxisCounts::try_new(20, 11, 9),
            AxisCounts::try_new(20, 9, 11),
        ) {
            let exact = CoverageTotals::new(at_10, at_10, at_10, at_10);
            prop_assert!(fixed_floor.passes_floor(exact));
            prop_assert!(!fixed_floor.can_ratchet(exact));
            prop_assert!(slack_cap.within_slack(fixed_floor, exact));
            for below in [
                CoverageTotals::new(at_9, at_10, at_10, at_10),
                CoverageTotals::new(at_10, at_9, at_10, at_10),
                CoverageTotals::new(at_10, at_10, at_9, at_10),
                CoverageTotals::new(at_10, at_10, at_10, at_9),
            ] {
                prop_assert!(fixed_floor.can_ratchet(below));
                prop_assert!(!slack_cap.within_slack(fixed_floor, below));
            }
            let vacuous = CoverageTotals::new(at_10, at_10, at_10, AxisCounts::zero());
            prop_assert!(!fixed_floor.passes_floor(vacuous));
            prop_assert!(!slack_cap.within_slack(fixed_floor, vacuous));
            let over_b = CoverageTotals::new(at_10, at_10, at_10, at_11);
            prop_assert!(!fixed_floor.passes_floor(over_b));
            prop_assert!(!slack_cap.exceeds_slack(fixed_floor, CoverageAxis::Branches, at_11));
            prop_assert!(!slack_cap.within_slack(fixed_floor, over_b));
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
            prop_assert_eq!(from.as_u8(), raw_from);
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
        if let Ok(short) = GitOid::try_new("abcdef1".to_owned()) {
            prop_assert!(!short.is_zero_padded_placeholder());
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
        prop_assert_eq!(
            suite.legacy_nextest_filter_expr().is_some(),
            suite != CoverageSuite::Combined
        );
        if suite == CoverageSuite::Fixed {
            prop_assert_eq!(
                suite.nextest_filter_expr(),
                Some("not (binary(=property) | test(/(^|::)proptests::/))")
            );
            prop_assert_eq!(
                suite.legacy_nextest_filter_expr(),
                Some("not test(/(^|::)proptests::/)")
            );
        } else if suite == CoverageSuite::Property {
            prop_assert_eq!(
                suite.nextest_filter_expr(),
                Some("binary(=property) | test(/(^|::)proptests::/)")
            );
            prop_assert_eq!(
                suite.legacy_nextest_filter_expr(),
                Some("test(/(^|::)proptests::/)")
            );
        }
    }

    #[test]
    fn axis_formatting_defaults_edges_and_domain_predicates_enforce_all_bounds(
        cov in 0u64..1_000,
        miss in 0u64..1_000,
        pkg_a in "[a-z][a-z0-9_-]{0,12}",
        pkg_b in "[a-z][a-z0-9_-]{0,12}",
        stratum_idx in 0usize..4,
    ) {
        // CoverageAxis display names & Defaults
        let expected_names = ["Regions", "Functions", "Lines", "Branches"];
        for (&axis, &name) in CoverageAxis::members().iter().zip(expected_names.iter()) {
            prop_assert_eq!(axis.display_name(), name);
        }
        prop_assert_eq!(AxisCounts::default(), AxisCounts::zero());
        prop_assert_eq!(CoverageTotals::default(), CoverageTotals::zero());
        prop_assert_eq!(AxisCounts::zero().format_pct(), "0.00% (vacuous)");
        prop_assert_eq!(AxisCounts::zero().format_dst_pct(), "100.00%");

        if let Ok(non_empty) = AxisCounts::try_new(cov + miss + 1, cov, miss + 1) {
            let pct = non_empty.format_pct();
            let dst_pct = non_empty.format_dst_pct();
            prop_assert!(pct.ends_with('%'));
            prop_assert_eq!(pct, dst_pct);
        }

        // Bounded integer domain out-of-range + FromStr checks (verin::domain error arms)
        prop_assert!(CrateTier::try_new(6).is_err());
        prop_assert!(CrateTier::from_str("abc").is_err());
        prop_assert!(CrateTier::from_str("6").is_err());
        prop_assert_eq!(CrateTier::from_str("3").map(CrateTier::into_inner), Ok(3));
        if let Some(bad_line) = NonZeroU32::new(10_000_001) {
            prop_assert!(SourceLineNumber::try_new(bad_line).is_err());
        }
        prop_assert!(SourceLineNumber::from_str("0").is_err());
        prop_assert!(SourceLineNumber::from_str("abc").is_err());
        prop_assert!(SourceLineNumber::from_str("10000001").is_err());
        if let Some(ok_line) = NonZeroU32::new(1) {
            let parsed_line = SourceLineNumber::try_new(ok_line);
            prop_assert!(parsed_line.is_ok());
            if let Ok(line) = parsed_line {
                prop_assert_eq!(line.as_u32(), 1);
                prop_assert_eq!(line.as_usize(), 1);
            }
            prop_assert_eq!(SourceLineNumber::from_str("1").map(SourceLineNumber::into_inner), Ok(ok_line));
        }
        if let Some(bad_col) = NonZeroU32::new(1_000_001) {
            prop_assert!(SourceColumnNumber::try_new(bad_col).is_err());
        }
        prop_assert!(SourceColumnNumber::from_str("0").is_err());
        prop_assert!(SourceColumnNumber::from_str("abc").is_err());
        prop_assert!(SourceColumnNumber::from_str("1000001").is_err());
        if let Some(ok_col) = NonZeroU32::new(1) {
            let parsed_col = SourceColumnNumber::try_new(ok_col);
            prop_assert!(parsed_col.is_ok());
            if let Ok(col) = parsed_col {
                prop_assert_eq!(col.as_u32(), 1);
                prop_assert_eq!(col.as_usize(), 1);
            }
            prop_assert_eq!(SourceColumnNumber::from_str("1").map(SourceColumnNumber::into_inner), Ok(ok_col));
        }
        prop_assert_eq!(MutantTimeoutSecs::from_u16(0), None);
        for &profile in super::DstSweepProfile::members() {
            prop_assert!(profile.default_seed_count().as_u32() >= super::MIN_DST_SEED_COUNT);
        }
        for raw in ["TBD", "`todo`", "none.", "N/A", " `tbd`. "] {
            let field = super::NonEmptyProvenanceField::try_new(raw.to_owned());
            prop_assert!(field.is_ok());
            if let Ok(f) = field {
                prop_assert!(f.is_placeholder());
            }
        }
        for raw in [
            "...", "```", "ab", "abcde", "tbx", "txd", "n/x", "nxa", "xyz",
            "todx", "toxd", "txdo", "nonx", "noxe", "nxne", "wxyz", "012", "ZZZ",
        ] {
            let field = super::NonEmptyProvenanceField::try_new(raw.to_owned());
            prop_assert!(field.is_ok());
            if let Ok(f) = field {
                prop_assert!(!f.is_placeholder());
            }
        }
        if let Some(bad_to) = NonZeroU16::new(4) {
            prop_assert!(MutantTimeoutSecs::try_new(bad_to).is_err());
        }
        prop_assert!(MutantTimeoutSecs::from_str("0").is_err());
        prop_assert!(MutantTimeoutSecs::from_str("4").is_err());
        prop_assert!(MutantTimeoutSecs::from_str("abc").is_err());
        prop_assert_eq!(MutantTimeoutSecs::from_str("5").map(MutantTimeoutSecs::as_u16), Ok(5));
        if let Some(bad_seed) = NonZeroU32::new(100_001) {
            prop_assert!(DstSeedCount::try_new(bad_seed).is_err());
        }
        prop_assert!(DstSeedCount::from_str("0").is_err());
        prop_assert!(DstSeedCount::from_str("100001").is_err());
        prop_assert!(DstSeedCount::from_str("abc").is_err());
        if let Some(ok_seed) = NonZeroU32::new(1) {
            prop_assert!(DstSeedCount::try_new(ok_seed).is_ok());
            prop_assert_eq!(DstSeedCount::from_str("1").map(DstSeedCount::into_inner), Ok(ok_seed));
        }
        if let Some(bad_trials) = NonZeroU8::new(65) {
            prop_assert!(DstConfluenceTrials::try_new(bad_trials).is_err());
        }
        prop_assert!(DstConfluenceTrials::from_str("0").is_err());
        prop_assert!(DstConfluenceTrials::from_str("65").is_err());
        prop_assert!(DstConfluenceTrials::from_str("abc").is_err());
        if let Some(ok_trials) = NonZeroU8::new(1) {
            prop_assert!(DstConfluenceTrials::try_new(ok_trials).is_ok());
            prop_assert_eq!(DstConfluenceTrials::from_str("1").map(DstConfluenceTrials::into_inner), Ok(ok_trials));
        }
        prop_assert_eq!(QueuePlace::from_u32(0), None);
        prop_assert_eq!(QueuePlace::from_u32(7).map(QueuePlace::as_u32), Some(7));
        prop_assert_eq!(QueuePlace::from_str("7").map(|place| place.to_string()), Ok("7".to_owned()));
        prop_assert_eq!(QueuePlace::from_str("7").map(|place| place.into_inner().get()), Ok(7));
        prop_assert!(QueuePlace::from_str("0").is_err());
        prop_assert!(PullRequestNumber::from_str("0").is_err());
        prop_assert!(PullRequestNumber::from_str("abc").is_err());
        if let Some(ok_pr) = NonZeroU32::new(1) {
            prop_assert!(PullRequestNumber::try_new(ok_pr).is_ok());
            prop_assert_eq!(PullRequestNumber::from_str("1").map(PullRequestNumber::into_inner), Ok(ok_pr));
        }

        // StaticCrateEdge & CrateEdge::try_from_static + Display
        let static_ok = StaticCrateEdge::new("symbiote-kernel", "symbiote-petri");
        let parsed_ok = CrateEdge::try_from_static(static_ok);
        prop_assert!(parsed_ok.is_ok());
        if let Ok(edge) = parsed_ok {
            prop_assert_eq!(edge.to_string(), "symbiote-kernel -> symbiote-petri");
        }
        prop_assert!(CrateEdge::try_from_static(StaticCrateEdge::new("", "symbiote-petri")).is_err());
        prop_assert!(CrateEdge::try_from_static(StaticCrateEdge::new("symbiote-kernel", "")).is_err());

        // ScenarioTag error arms
        prop_assert!(ScenarioTag::parse_tag("NOAT-1").is_err());
        prop_assert!(ScenarioTag::parse_tag("@NODASH").is_err());
        prop_assert!(ScenarioTag::parse_tag("@bad-1").is_err());
        prop_assert!(ScenarioTag::parse_tag("@GOOD-abc").is_err());

        // NoLeadingDash & LeadingDashError
        prop_assert_eq!(LeadingDashError.to_string(), "value must not start with `-`");
        prop_assert_eq!(NoLeadingDash::check(&format!("-{pkg_a}")), Err(LeadingDashError));
        prop_assert_eq!(NoLeadingDash::check(&pkg_a), Ok(()));

        // ValidGitBranchName & InvalidGitBranchNameError (every rejection clause + valid branch)
        prop_assert_eq!(InvalidGitBranchNameError.to_string(), "invalid Git branch name");
        let valid_branch = format!("{pkg_a}/{pkg_b}");
        prop_assert_eq!(ValidGitBranchName::check(&valid_branch), Ok(()));
        let invalid_branches = [
            format!("-{pkg_a}"),
            format!("/{pkg_a}"),
            format!("{pkg_a}/"),
            format!(".{pkg_a}"),
            format!("{pkg_a}."),
            format!("{pkg_a}..{pkg_b}"),
            format!("{pkg_a}//{pkg_b}"),
            format!("{pkg_a}/.{pkg_b}"),
            format!("{pkg_a}/{pkg_b}.lock"),
        ];
        for bad in &invalid_branches {
            prop_assert_eq!(ValidGitBranchName::check(bad), Err(InvalidGitBranchNameError));
        }

        // WorkStratum::parse_flexible (exact full label, L4..L1 codes with backticks/dots, invalid)
        let stratum = WorkStratum::members()[stratum_idx];
        prop_assert_eq!(WorkStratum::parse_flexible(stratum.as_str()), Ok(stratum));
        prop_assert_eq!(WorkStratum::parse_flexible("`L4`."), Ok(WorkStratum::L4Governance));
        prop_assert_eq!(WorkStratum::parse_flexible("l3"), Ok(WorkStratum::L3ArchitectureAndBoundaries));
        prop_assert_eq!(WorkStratum::parse_flexible("L2"), Ok(WorkStratum::L2ContractsAndDataModels));
        prop_assert_eq!(WorkStratum::parse_flexible("L1"), Ok(WorkStratum::L1ConcreteExecutionAndTriage));
        let bad_stratum = format!("L9-{pkg_a}");
        prop_assert!(WorkStratum::parse_flexible(&bad_stratum).is_err());

        // DstTrackSelectionMode & DstTrackSelection predicates
        for &mode in super::DstTrackSelectionMode::members() {
            prop_assert_eq!(super::DstTrackSelectionMode::parse(mode.as_str()), Ok(mode));
            prop_assert_eq!(
                mode.requires_all_seed_tracks(),
                mode != super::DstTrackSelectionMode::Filtered
            );
            prop_assert_eq!(
                mode.is_seed_tracks_only(),
                mode == super::DstTrackSelectionMode::SeedTracksOnly
            );
        }
        prop_assert!(super::DstTrackSelectionMode::parse("invalid").is_err());

        let all_sel = super::DstTrackSelection::AllTests;
        let seed_sel = super::DstTrackSelection::SeedTracksOnly;
        prop_assert_eq!(all_sel.mode(), super::DstTrackSelectionMode::AllTests);
        prop_assert_eq!(seed_sel.mode(), super::DstTrackSelectionMode::SeedTracksOnly);
        prop_assert!(all_sel.requires_all_seed_tracks());
        prop_assert!(!all_sel.is_seed_tracks_only());
        prop_assert!(seed_sel.requires_all_seed_tracks());
        prop_assert!(seed_sel.is_seed_tracks_only());
        if let Ok(expr) = super::DstFilterExpr::try_new(format!("test({pkg_a})")) {
            let filtered_sel = super::DstTrackSelection::Filtered(expr);
            prop_assert_eq!(filtered_sel.mode(), super::DstTrackSelectionMode::Filtered);
            prop_assert!(!filtered_sel.requires_all_seed_tracks());
            prop_assert!(!filtered_sel.is_seed_tracks_only());
        }

        // DstCanaryTarget, DstCanarySelection, CanaryWindowSize, and CanaryPassBudgetSecs
        for &target in super::DstCanaryTarget::members() {
            prop_assert_eq!(super::DstCanaryTarget::parse(target.as_str()), Ok(target));
        }
        prop_assert!(super::DstCanaryTarget::parse(&bad_stratum).is_err());
        for &sel in super::DstCanarySelection::members() {
            prop_assert_eq!(super::DstCanarySelection::parse(sel.as_str()), Ok(sel));
            let targets = sel.targets();
            prop_assert!(!targets.is_empty());
            for &target in super::DstCanaryTarget::members() {
                prop_assert_eq!(sel.includes(target), targets.contains(&target));
            }
        }
        prop_assert!(super::DstCanarySelection::parse(&bad_stratum).is_err());

        let def_win = super::CanaryWindowSize::default_window();
        prop_assert_eq!(def_win.as_u8(), super::DEFAULT_CANARY_WINDOW_SIZE);
        for raw in 1u8..=super::MAX_CANARY_WINDOW_SIZE {
            let win = super::CanaryWindowSize::from_u8(raw);
            prop_assert!(win.is_some());
            if let Some(w) = win {
                prop_assert_eq!(w.as_u8(), raw);
                prop_assert_eq!(w.as_inner().get(), raw);
                prop_assert_eq!(w.into_inner().get(), raw);
                prop_assert_eq!(format!("{w}"), raw.to_string());
                prop_assert_eq!(raw.to_string().parse::<super::CanaryWindowSize>(), Ok(w));
                prop_assert_eq!(super::CanaryWindowSize::try_from(w.into_inner()), Ok(w));
                prop_assert_eq!(w.second_window_start(), u64::from(raw));
                prop_assert_eq!(w.second_window_next(), u64::from(raw) * 2);
                prop_assert!(w.target_seed() >= w.second_window_start());
                prop_assert!(w.target_seed() < w.second_window_next());
            }
        }
        prop_assert_eq!(super::CanaryWindowSize::from_u8(0), None);
        prop_assert_eq!(super::CanaryWindowSize::from_u8(super::MAX_CANARY_WINDOW_SIZE + 1), None);
        prop_assert!("0".parse::<super::CanaryWindowSize>().is_err());

        let def_budget = super::CanaryPassBudgetSecs::default_budget();
        prop_assert_eq!(def_budget.as_u16(), super::DEFAULT_CANARY_PASS_BUDGET_SECS);
        prop_assert_eq!(super::CanaryPassBudgetSecs::from_u16(0), None);
        prop_assert_eq!(
            super::CanaryPassBudgetSecs::from_u16(super::MIN_CANARY_PASS_BUDGET_SECS - 1),
            None
        );
        prop_assert_eq!(
            super::CanaryPassBudgetSecs::from_u16(super::MAX_CANARY_PASS_BUDGET_SECS + 1),
            None
        );
        let min_b = super::CanaryPassBudgetSecs::from_u16(super::MIN_CANARY_PASS_BUDGET_SECS);
        let max_b = super::CanaryPassBudgetSecs::from_u16(super::MAX_CANARY_PASS_BUDGET_SECS);
        prop_assert_eq!(min_b.map(super::CanaryPassBudgetSecs::as_u16), Some(super::MIN_CANARY_PASS_BUDGET_SECS));
        prop_assert_eq!(max_b.map(super::CanaryPassBudgetSecs::as_u16), Some(super::MAX_CANARY_PASS_BUDGET_SECS));
        if let Some(mb) = min_b {
            prop_assert_eq!(mb.as_inner().get(), super::MIN_CANARY_PASS_BUDGET_SECS);
            prop_assert_eq!(mb.into_inner().get(), super::MIN_CANARY_PASS_BUDGET_SECS);
            prop_assert_eq!(super::CanaryPassBudgetSecs::try_from(mb.into_inner()), Ok(mb));
            prop_assert_eq!(format!("{mb}"), super::MIN_CANARY_PASS_BUDGET_SECS.to_string());
            prop_assert_eq!(
                super::MIN_CANARY_PASS_BUDGET_SECS.to_string().parse::<super::CanaryPassBudgetSecs>(),
                Ok(mb)
            );
        }
        prop_assert!("0".parse::<super::CanaryPassBudgetSecs>().is_err());
        prop_assert!("10".parse::<super::CanaryPassBudgetSecs>().is_err());

        // CoverageSuiteSelection round-trip and concrete suite expansion
        for &selection in CoverageSuiteSelection::members() {
            prop_assert_eq!(CoverageSuiteSelection::parse(selection.as_str()), Ok(selection));
            let suites = selection.suites();
            let expected: &[CoverageSuite] = match selection {
                CoverageSuiteSelection::Combined => &[CoverageSuite::Combined],
                CoverageSuiteSelection::Fixed => &[CoverageSuite::Fixed],
                CoverageSuiteSelection::Property => &[CoverageSuite::Property],
                CoverageSuiteSelection::Both => &[CoverageSuite::Fixed, CoverageSuite::Property],
            };
            prop_assert_eq!(suites, expected);
        }
        prop_assert!(CoverageSuiteSelection::parse(&bad_stratum).is_err());

        // TopLevelVerifyCheck, RatchetVerifyCheck, VerifyCheck, and classify bijection
        for &top in super::TopLevelVerifyCheck::members() {
            prop_assert_eq!(super::TopLevelVerifyCheck::parse(top.as_str()), Ok(top));
            prop_assert_eq!(
                super::VerifyCheck::parse(top.as_str()).map(super::VerifyCheck::classify),
                Ok(super::VerifyCheckKind::TopLevel(top))
            );
        }
        prop_assert!(super::TopLevelVerifyCheck::parse(&bad_stratum).is_err());

        for &ratchet in super::RatchetVerifyCheck::members() {
            prop_assert_eq!(super::RatchetVerifyCheck::parse(ratchet.as_str()), Ok(ratchet));
            prop_assert_eq!(
                super::VerifyCheck::parse(ratchet.as_str()).map(super::VerifyCheck::classify),
                Ok(super::VerifyCheckKind::Ratchet(ratchet))
            );
        }
        prop_assert!(super::RatchetVerifyCheck::parse(&bad_stratum).is_err());

        for &check in super::VerifyCheck::members() {
            prop_assert_eq!(super::VerifyCheck::parse(check.as_str()), Ok(check));
            match check.classify() {
                super::VerifyCheckKind::TopLevel(top) => prop_assert_eq!(top.as_str(), check.as_str()),
                super::VerifyCheckKind::Ratchet(ratchet) => {
                    prop_assert_eq!(ratchet.as_str(), check.as_str());
                }
            }
        }
        prop_assert!(super::VerifyCheck::parse(&bad_stratum).is_err());

        // GateTimeoutSecs & GateKind
        prop_assert_eq!(super::GateTimeoutSecs::from_u16(0), None);
        prop_assert_eq!(super::GateTimeoutSecs::from_u16(super::MAX_GATE_TIMEOUT_SECS + 1), None);
        prop_assert!("0".parse::<super::GateTimeoutSecs>().is_err());
        prop_assert!("14401".parse::<super::GateTimeoutSecs>().is_err());
        for &kind in super::GateKind::members() {
            prop_assert_eq!(super::GateKind::parse(kind.as_str()), Ok(kind));
            let timeout = kind.timeout();
            let raw = timeout.as_u16();
            prop_assert!(raw >= super::MIN_GATE_TIMEOUT_SECS);
            prop_assert!(raw <= super::MAX_GATE_TIMEOUT_SECS);
            prop_assert_eq!(super::GateTimeoutSecs::from_u16(raw), Some(timeout));
            prop_assert_eq!(timeout.as_inner().get(), raw);
            prop_assert_eq!(timeout.into_inner().get(), raw);
            prop_assert_eq!(super::GateTimeoutSecs::try_from(timeout.into_inner()), Ok(timeout));
            prop_assert_eq!(format!("{timeout}"), raw.to_string());
            prop_assert_eq!(raw.to_string().parse::<super::GateTimeoutSecs>(), Ok(timeout));
            prop_assert_eq!(timeout.as_millis(), u64::from(raw) * 1_000);
            prop_assert_eq!(timeout.as_duration(), std::time::Duration::from_secs(u64::from(raw)));
        }
        prop_assert_eq!(
            super::GateKind::FailFastHelper.timeout().as_u16(),
            super::FAIL_FAST_HELPER_TIMEOUT_SECS
        );
        prop_assert_eq!(super::FAIL_FAST_HELPER_TIMEOUT_SECS, 30);
        prop_assert_eq!(super::FAIL_FAST_HELPER_TIMEOUT_MS, 30_000);
        prop_assert_eq!(super::WATCHER_TIMEOUT_MINUTES, 8);
        prop_assert_eq!(super::WATCHER_COLD_BUILD_RESERVE_SECS, 180);
        prop_assert_eq!(super::WATCHER_TIMEOUT_KILL_GRACE_SECS, 10);
        prop_assert_eq!(super::LAYER3_AGGREGATE_BUDGET_SECS, 120);
        prop_assert_eq!(super::LAYER3_AGGREGATE_BUDGET_MS, 120_000);
        prop_assert!(super::GateKind::parse(&bad_stratum).is_err());

        // PrePushRefStatus & PrePushDecision
        let pre_push_statuses = [
            super::PrePushRefStatus::Matched,
            super::PrePushRefStatus::Changed,
            super::PrePushRefStatus::Missing,
        ];
        for base in pre_push_statuses {
            for pr_head in pre_push_statuses {
                let decision = super::decide_pre_push(base, pr_head);
                let expected = match (base, pr_head) {
                    (super::PrePushRefStatus::Missing, _) => super::PrePushDecision::BaseMissing,
                    (super::PrePushRefStatus::Changed, _) => super::PrePushDecision::BaseChanged,
                    (super::PrePushRefStatus::Matched, super::PrePushRefStatus::Missing) => {
                        super::PrePushDecision::PrHeadMissing
                    }
                    (super::PrePushRefStatus::Matched, super::PrePushRefStatus::Changed) => {
                        super::PrePushDecision::PrHeadChanged
                    }
                    (super::PrePushRefStatus::Matched, super::PrePushRefStatus::Matched) => {
                        super::PrePushDecision::AllowPush
                    }
                };
                prop_assert_eq!(decision, expected);
                prop_assert_eq!(
                    decision == super::PrePushDecision::AllowPush,
                    base == super::PrePushRefStatus::Matched
                        && pr_head == super::PrePushRefStatus::Matched
                );
            }
        }

        // RepoSlug
        prop_assert_eq!(
            format!("{}", super::InvalidRepoSlugError),
            "invalid GitHub repository slug (expected `owner/repo`)"
        );
        if let Ok(slug) = super::RepoSlug::try_new("  my-org/my_repo.1 \n".to_owned()) {
            prop_assert_eq!(slug.as_str(), "my-org/my_repo.1");
            prop_assert_eq!(format!("{slug}"), "my-org/my_repo.1");
            prop_assert_eq!("my-org/my_repo.1".parse::<super::RepoSlug>(), Ok(slug.clone()));
            prop_assert_eq!(slug.into_inner(), "my-org/my_repo.1");
        } else {
            prop_assert!(false, "valid RepoSlug must succeed");
        }
        for bad_slug in [
            "ab",
            "noslash",
            "/repo",
            "owner/",
            "-owner/repo",
            "owner-/repo",
            "own.er/repo",
            "own_er/repo",
            "owner/-repo",
            "owner/.",
            "owner/..",
            "owner/a..b",
            "../evil",
            "owner/a/b",
            "owner/repo?per_page=1#",
            "owner/repo%2F",
            "owner/repo\x07",
        ] {
            prop_assert!(super::RepoSlug::try_new(bad_slug.to_owned()).is_err());
        }

        // FailFastHelperCheck, WorkflowDispatchSkippedCheck, classify_check_run_*, and check decisions
        for &helper in super::FailFastHelperCheck::members() {
            prop_assert_eq!(super::FailFastHelperCheck::parse(helper.as_str()), Ok(helper));
            prop_assert_eq!(
                super::classify_check_run_role(helper.as_str()),
                super::CheckRunRole::FailFastHelper
            );
        }
        prop_assert!(super::FailFastHelperCheck::parse(&bad_stratum).is_err());
        for &skipped in super::WorkflowDispatchSkippedCheck::members() {
            prop_assert_eq!(
                super::WorkflowDispatchSkippedCheck::parse(skipped.as_str()),
                Ok(skipped)
            );
            prop_assert_eq!(
                super::classify_check_run_role(skipped.as_str()),
                super::CheckRunRole::PullRequestOnlyGate
            );
        }
        prop_assert!(super::WorkflowDispatchSkippedCheck::parse(&bad_stratum).is_err());
        prop_assert_eq!(
            super::classify_check_run_role(&bad_stratum),
            super::CheckRunRole::VerificationGate
        );
        prop_assert_eq!(
            super::classify_check_run_outcome("IN_PROGRESS", ""),
            super::CheckRunOutcomeClass::OtherNonPassing
        );
        prop_assert_eq!(
            super::classify_check_run_outcome("COMPLETED", "SUCCESS"),
            super::CheckRunOutcomeClass::CompletedSuccess
        );
        prop_assert_eq!(
            super::classify_check_run_outcome("COMPLETED", "SKIPPED"),
            super::CheckRunOutcomeClass::CompletedSkipped
        );
        prop_assert_eq!(
            super::classify_check_run_outcome("COMPLETED", "CANCELLED"),
            super::CheckRunOutcomeClass::CompletedCancelled
        );
        prop_assert_eq!(
            super::classify_check_run_outcome("COMPLETED", "FAILURE"),
            super::CheckRunOutcomeClass::OtherNonPassing
        );
        let outcomes = [
            super::CheckRunOutcomeClass::CompletedSuccess,
            super::CheckRunOutcomeClass::CompletedSkipped,
            super::CheckRunOutcomeClass::CompletedCancelled,
            super::CheckRunOutcomeClass::OtherNonPassing,
        ];
        let roles = [
            super::CheckRunRole::VerificationGate,
            super::CheckRunRole::PullRequestOnlyGate,
            super::CheckRunRole::FailFastHelper,
        ];
        let scopes = [
            super::HeadCheckScope::PullRequestHead,
            super::HeadCheckScope::WorkflowDispatchWhatIf,
        ];
        for outcome in outcomes {
            for role in roles {
                for scope in scopes {
                    for is_required in [false, true] {
                        for has_same_name_passing in [false, true] {
                            let decision = super::decide_head_check_run(
                                outcome,
                                role,
                                scope,
                                is_required,
                                has_same_name_passing,
                            );
                            let expected = match (outcome, role) {
                                (
                                    super::CheckRunOutcomeClass::CompletedSuccess,
                                    super::CheckRunRole::FailFastHelper,
                                ) => {
                                    if is_required {
                                        super::HeadCheckRunDecision::Reject
                                    } else {
                                        super::HeadCheckRunDecision::Ignore
                                    }
                                }
                                (super::CheckRunOutcomeClass::CompletedSuccess, _) => {
                                    super::HeadCheckRunDecision::Pass
                                }
                                (
                                    super::CheckRunOutcomeClass::CompletedSkipped,
                                    super::CheckRunRole::FailFastHelper,
                                ) if !is_required => super::HeadCheckRunDecision::Ignore,
                                (
                                    super::CheckRunOutcomeClass::CompletedSkipped,
                                    super::CheckRunRole::PullRequestOnlyGate,
                                ) if has_same_name_passing
                                    || (scope == super::HeadCheckScope::WorkflowDispatchWhatIf
                                        && !is_required) =>
                                {
                                    super::HeadCheckRunDecision::Ignore
                                }
                                _ => super::HeadCheckRunDecision::Reject,
                            };
                            prop_assert_eq!(decision, expected);
                        }
                    }
                }
                let accepted = outcome == super::CheckRunOutcomeClass::CompletedSuccess
                    || (outcome == super::CheckRunOutcomeClass::CompletedSkipped
                        && role != super::CheckRunRole::VerificationGate);
                let decision = super::decide_ancestor_check_run(outcome, role);
                prop_assert_eq!(decision == super::AncestorCheckRunDecision::Accept, accepted);
            }
        }
    }

    #[test]
    fn try_reparent_verus_models_and_bisect_window_hold_invariants(
        len in 0usize..=16,
        threshold_offset in 0usize..=16,
    ) {
        prop_assert_eq!(super::WhatIfCiState::parse("pending"), Ok(super::WhatIfCiState::Pending));
        prop_assert_eq!(super::WhatIfCiState::Pending.as_str(), "pending");

        for verdict in [
            super::WhatIfVerdictKind::Empty,
            super::WhatIfVerdictKind::Pending,
            super::WhatIfVerdictKind::Passed,
            super::WhatIfVerdictKind::Failed,
        ] {
            let push_expected = match verdict {
                super::WhatIfVerdictKind::Passed => super::PushAction::AcceptPassed,
                super::WhatIfVerdictKind::Pending => super::PushAction::PreservePending,
                super::WhatIfVerdictKind::Empty | super::WhatIfVerdictKind::Failed => {
                    super::PushAction::DispatchWorkflow
                }
            };
            prop_assert_eq!(super::decide_push_what_if_action(verdict), push_expected);
            let collapse_expected = match verdict {
                super::WhatIfVerdictKind::Passed => super::CollapseAction::AcceptPassed,
                super::WhatIfVerdictKind::Pending => super::CollapseAction::WaitOnPending,
                super::WhatIfVerdictKind::Empty => super::CollapseAction::RequirePriorDispatch,
                super::WhatIfVerdictKind::Failed => super::CollapseAction::DeleteProbeAndFail,
            };
            prop_assert_eq!(super::decide_collapse_action(verdict), collapse_expected);
        }
        for pending in [0usize, 1] {
            for failed in [0usize, 1] {
                for missing in [0usize, 1] {
                    for passed in [0usize, 1] {
                        let expected = if pending > 0 {
                            super::CheckEvidence::AnyPending
                        } else if failed > 0 {
                            super::CheckEvidence::AnyFailed
                        } else if missing > 0 {
                            super::CheckEvidence::MissingRequired
                        } else if passed > 0 {
                            super::CheckEvidence::CompletePassing
                        } else {
                            super::CheckEvidence::NoneObserved
                        };
                        prop_assert_eq!(
                            super::classify_check_evidence(pending, failed, missing, passed),
                            expected
                        );
                    }
                }
            }
        }

        for (rel, expected) in [
            (super::ParentTipRelation::LocalOnly, super::ParentTipChoice::UseLocal),
            (super::ParentTipRelation::Equal, super::ParentTipChoice::UseLocal),
            (super::ParentTipRelation::LocalAhead, super::ParentTipChoice::UseLocal),
            (super::ParentTipRelation::RemoteOnly, super::ParentTipChoice::UseRemote),
            (super::ParentTipRelation::RemoteAhead, super::ParentTipChoice::UseRemote),
            (super::ParentTipRelation::Diverged, super::ParentTipChoice::RejectDiverged),
        ] {
            prop_assert_eq!(super::resolve_parent_tip(rel), expected);
        }

        for latest in [None, Some(10), Some(20)] {
            for run_sid in [None, Some(10), Some(20), Some(30)] {
                for is_wd in [false, true] {
                    let got = super::classify_suite_attempt(latest, run_sid, is_wd);
                    let expected = match (latest, run_sid) {
                        (Some(l), Some(s)) if s == l => super::AttemptInclusion::LatestAttempt,
                        (Some(l), Some(s)) if is_wd && s < l => {
                            super::AttemptInclusion::SupersededAttempt
                        }
                        _ => super::AttemptInclusion::UnrelatedSuite,
                    };
                    prop_assert_eq!(got, expected);
                }
            }
        }
        {
            use super::{AttemptProgress as Ap, CheckEvidence as Ce, WhatIfVerdictKind as Wv};
            for p in [Ap::NoDispatch, Ap::InProgress, Ap::CompletedSuccess, Ap::CompletedFailed] {
                for e in [Ce::NoneObserved, Ce::AnyPending, Ce::AnyFailed, Ce::MissingRequired, Ce::CompletePassing] {
                    let expected = match (p, e) {
                        (Ap::NoDispatch, _) => Wv::Empty,
                        (Ap::InProgress, _)
                        | (Ap::CompletedSuccess, Ce::AnyPending | Ce::MissingRequired | Ce::NoneObserved) => {
                            Wv::Pending
                        }
                        (Ap::CompletedFailed, _) | (Ap::CompletedSuccess, Ce::AnyFailed) => Wv::Failed,
                        (Ap::CompletedSuccess, Ce::CompletePassing) => Wv::Passed,
                    };
                    prop_assert_eq!(super::summarize_attempt_verdict(p, e), expected);
                }
            }
        }

        for (kind, expected) in [
            (
                super::CollapseFailureKind::CandidateRejected,
                super::ProbeDisposition::DeleteWithLease,
            ),
            (super::CollapseFailureKind::BranchMoved, super::ProbeDisposition::PreserveProbe),
            (super::CollapseFailureKind::Infrastructure, super::ProbeDisposition::PreserveProbe),
        ] {
            prop_assert_eq!(super::decide_probe_disposition(kind), expected);
        }

        prop_assert_eq!(super::GATE_REJECTED_EXIT_CODE, 3);
        prop_assert_eq!(super::classify_gate_exit(Some(0)), super::GateExit::Passed);
        prop_assert_eq!(super::classify_gate_exit(Some(3)), super::GateExit::Rejected);
        for infra in [None, Some(1), Some(2), Some(101), Some(127), Some(-1)] {
            prop_assert_eq!(super::classify_gate_exit(infra), super::GateExit::Infrastructure);
        }
        for confirmed in [false, true] {
            prop_assert_eq!(super::classify_replay_exit(Some(0), confirmed), super::ReplayExit::Applied);
            prop_assert_eq!(super::classify_replay_exit(None, confirmed), super::ReplayExit::Infrastructure);
            prop_assert_eq!(super::classify_replay_exit(Some(128), confirmed), super::ReplayExit::Infrastructure);
            prop_assert_eq!(super::classify_replay_exit(Some(2), confirmed), super::ReplayExit::Infrastructure);
        }
        prop_assert_eq!(super::classify_replay_exit(Some(1), true), super::ReplayExit::Conflict);
        prop_assert_eq!(super::classify_replay_exit(Some(1), false), super::ReplayExit::Infrastructure);

        let threshold = threshold_offset.min(len);
        let mut w = super::BisectWindow::new(len);
        while let Some(mid) = w.next_mid() {
            let outcome = if mid >= threshold {
                super::BisectProbeOutcome::Passed
            } else {
                super::BisectProbeOutcome::Failed
            };
            w = w.step(outcome);
        }
        let expected = if threshold < len { Some(threshold) } else { None };
        prop_assert_eq!(w.best(), expected);
    }

    #[test]
    fn pr_namespace_domain_types_and_decisions_satisfy_invariants(
        unresolved in 0usize..8,
        incomplete in any::<bool>(),
        owner in "[a-z][a-z0-9]{0,5}",
        slug in "[a-z][a-z0-9]{0,6}(-[a-z0-9]{1,5}){0,2}",
        scope in "[a-z][a-z0-9_-]{0,6}[a-z0-9]",
        verb in proptest::sample::select(super::PrTitleVerb::members()),
    ) {
        for &sub in super::PrSubcommand::members() {
            prop_assert_eq!(super::PrSubcommand::parse(sub.as_str()), Ok(sub));
        }
        prop_assert!(super::PrSubcommand::parse("nope").is_err());

        for &ty in super::ConventionalCommitType::members() {
            prop_assert_eq!(super::ConventionalCommitType::parse(ty.as_str()), Ok(ty));
        }
        prop_assert!(super::ConventionalCommitType::parse("nope").is_err());

        for &tv in super::PrTitleVerb::members() {
            prop_assert_eq!(super::PrTitleVerb::parse(tv.as_str()), Ok(tv));
        }
        prop_assert!(super::PrTitleVerb::parse("documenting").is_err());

        for &kind in super::PrHygieneViolationKind::members() {
            prop_assert_eq!(super::PrHygieneViolationKind::parse(kind.as_str()), Ok(kind));
        }
        prop_assert!(super::PrHygieneViolationKind::parse("nope").is_err());

        for &bv in super::BranchVerb::members() {
            prop_assert_eq!(super::BranchVerb::parse(bv.as_str()), Ok(bv));
        }
        prop_assert!(super::BranchVerb::parse("invalid").is_err());

        prop_assert!(!super::InvalidGitHubLoginError.to_string().is_empty());
        prop_assert!(!super::InvalidPrTitleScopeError.to_string().is_empty());
        prop_assert!(!super::InvalidBranchSegmentError.to_string().is_empty());
        prop_assert!(!super::InvalidPrSectionControlCharError.to_string().is_empty());

        let default_assignee = super::PrAssignee::default();
        prop_assert_eq!(default_assignee.as_str(), "@me");
        prop_assert_eq!(default_assignee.to_string(), "@me");
        prop_assert_eq!(super::PrAssignee::parse("@me"), Ok(super::PrAssignee::SelfAssignee));
        let user_res = super::PrAssignee::parse(&owner);
        prop_assert!(user_res.is_ok());
        if let Ok(user) = user_res {
            prop_assert_eq!(user.as_str(), owner.as_str());
            prop_assert_eq!(user.to_string(), owner.as_str());
        }
        for bad in ["", "-x", "x-", "a--b"] {
            prop_assert!(super::PrAssignee::parse(bad).is_err());
        }
        let login_ok = super::GitHubLogin::try_new(owner.clone());
        prop_assert!(login_ok.is_ok());
        if let Ok(login) = login_ok {
            prop_assert_eq!(login.to_string(), owner.as_str());
        }
        prop_assert!(!super::is_valid_github_login_bytes(b""));
        prop_assert!(!super::is_valid_pr_title_scope_bytes(b""));
        prop_assert!(!super::is_valid_pr_title_scope_bytes(b"a_"));
        prop_assert!(!super::is_valid_branch_segment_bytes(b""));
        prop_assert!(!super::is_valid_pr_title_summary_parts(3, b""));
        prop_assert!(!super::is_valid_pr_title_summary_parts(121, b"ok"));
        prop_assert!(!super::is_valid_pr_title_summary_parts(3, &[b'a'; 121]));
        prop_assert!(!super::is_valid_pr_title_summary_parts(3, &[b'a'; 117]));
        prop_assert!(super::is_valid_pr_title_summary_parts(3, &[b'a'; 116]));
        prop_assert!(!super::is_clean_pr_section_bytes(b"a\x7fb"));
        let c1_ctrl = "a\u{0085}b";
        prop_assert!(!super::is_clean_pr_section_bytes(c1_ctrl.as_bytes()));
        let non_c1_c2 = "a\u{00a1}b\n\t";
        prop_assert!(super::is_clean_pr_section_bytes(non_c1_c2.as_bytes()));

        let raw_title = format!("feat({scope}): {} behavior", verb.as_str());
        let parsed_title = super::PrTitle::parse(&raw_title);
        prop_assert!(parsed_title.is_ok(), "unexpected error for `{raw_title}`: {parsed_title:?}");
        if let Ok(title) = parsed_title {
            prop_assert_eq!(title.verb(), verb);
            prop_assert_eq!(title.summary().verb(), verb);
            prop_assert_eq!(title.summary().to_string(), format!("{} behavior", verb.as_str()));
            prop_assert_eq!(title.to_string(), raw_title);
        }
        for bad in [
            "plain title",
            "feat: no scope",
            "feat(scope: unclosed",
            "bogus(scope): add summary",
            "feat(Bad): add upper scope",
            "feat(-bad): add leading dash",
            "feat(bad-): add trailing dash",
            "feat(a//b): add double slash",
            "feat(scope):  add extra space",
            "feat(scope): Add upper summary",
            "feat(scope): add period.",
            "feat(scope): add",
            "feat(scope): add \u{00a0}",
            "feat(scope): add \x07bell",
            "feat(scope): add  double space",
            "feat(scope): documenting workflow",
            "feat(scope): added: pr",
            "feat(scope): rebased queue",
            "feat(scope): the summary",
        ] {
            prop_assert!(super::PrTitle::parse(bad).is_err());
        }
        prop_assert!(super::PrTitleSummary::parse("").is_err());
        let too_long_summary = format!("add {}", "a".repeat(120));
        prop_assert!(super::PrTitleSummary::parse(&too_long_summary).is_err());

        let raw_branch = format!("{owner}/add/{slug}");
        let parsed_branch = super::RepoBranchName::parse(&raw_branch);
        prop_assert!(parsed_branch.is_ok(), "unexpected error for `{raw_branch}`: {parsed_branch:?}");
        if let Ok(branch) = parsed_branch {
            prop_assert_eq!(branch.owner().to_string(), owner.as_str());
            prop_assert_eq!(branch.slug().to_string(), slug.as_str());
            prop_assert_eq!(branch.to_string(), raw_branch);
        }
        for bad in [
            "main",
            "a/b",
            "a/b/c/d",
            "Bad/add/slug",
            "-bad/add/slug",
            "bad-/add/slug",
            "a--b/add/slug",
            "dkubb/update/slug",
            "dkubb/add/Bad",
            "dkubb/add/-slug",
            "dkubb/add/slug-",
            "dkubb/add/a--b",
            "dkubb/add/bad.lock",
        ] {
            prop_assert!(super::RepoBranchName::parse(bad).is_err());
        }

        let intent = super::PrSectionContent::parse_multiline("Intent line.\r\nSecond.");
        let design = super::PrSectionContent::parse_multiline("Design line.");
        prop_assert!(intent.is_ok() && design.is_ok());
        if let (Ok(intent), Ok(design)) = (intent, design) {
            prop_assert_eq!(intent.to_string(), "Intent line.\nSecond.");
            let sections = super::PrBodySections::new(intent.clone(), design.clone(), Some(intent.clone()), Some(design.clone()));
            prop_assert_eq!(sections.intent(), &intent);
            prop_assert_eq!(sections.design(), &design);
            prop_assert_eq!(sections.dependencies(), Some(&intent));
            prop_assert_eq!(sections.acceptance(), Some(&design));
        }
        prop_assert!(super::PrSectionContent::parse_multiline("   ").is_err());
        let unicode_blank = "\u{00a0}\u{2003}";
        prop_assert!(super::PrSectionContent::parse_multiline(unicode_blank).is_err());
        prop_assert!(super::PrSectionContent::parse_multiline("a\0b").is_err());
        prop_assert!(super::PrSectionContent::parse_multiline("a\x07b").is_err());
        let body_ok = super::PrBodyText::try_new("Body text.".to_owned());
        prop_assert!(body_ok.is_ok());
        if let Ok(body_val) = body_ok {
            prop_assert_eq!(body_val.to_string(), "Body text.");
        }
        prop_assert!(super::PrBodyText::try_new("a\0b".to_owned()).is_err());
        prop_assert!(super::PrBodyText::try_new("a".repeat(65_537)).is_err());

        let parsed_slug_res = super::RepoSlug::try_new(format!("{owner}/{slug}"));
        prop_assert!(parsed_slug_res.is_ok());
        if let Ok(parsed_slug) = parsed_slug_res {
            prop_assert_eq!(parsed_slug.owner(), owner.as_str());
            prop_assert_eq!(parsed_slug.repo(), slug.as_str());
        }

        for &flag in super::PrCliFlag::members() {
            prop_assert_eq!(super::PrCliFlag::parse(flag.as_str()), Ok(flag));
        }
        for &mode in super::PrExecutionMode::members() {
            prop_assert_eq!(super::PrExecutionMode::parse(mode.as_str()), Ok(mode));
        }

        let (done_zero, step_zero) = super::ReviewThreadPaginationState::new().step(
            super::ReviewThreadPageSummary {
                total_count: unresolved,
                page_new_nodes: unresolved,
                page_unresolved_nodes: if incomplete { unresolved + 1 } else { unresolved },
                has_next_page: false,
                next_cursor_valid: false,
            },
        );
        prop_assert_eq!(
            matches!(step_zero, super::ReviewThreadPaginationStep::CompleteZeroUnresolved { .. }),
            !incomplete && unresolved == 0
        );
        let (_, post_term) = done_zero.step(super::ReviewThreadPageSummary {
            total_count: 0,
            page_new_nodes: 0,
            page_unresolved_nodes: 0,
            has_next_page: false,
            next_cursor_valid: false,
        });
        prop_assert_eq!(
            post_term,
            super::ReviewThreadPaginationStep::Refuse(super::ReviewThreadRefusal::AlreadyTerminated)
        );

        let (p1, p1_step) = super::ReviewThreadPaginationState::new().step(
            super::ReviewThreadPageSummary {
                total_count: 2,
                page_new_nodes: 1,
                page_unresolved_nodes: 0,
                has_next_page: true,
                next_cursor_valid: true,
            },
        );
        prop_assert_eq!(p1_step, super::ReviewThreadPaginationStep::Continue);
        let (_, drift_step) = p1.step(super::ReviewThreadPageSummary {
            total_count: 3,
            page_new_nodes: 1,
            page_unresolved_nodes: 0,
            has_next_page: false,
            next_cursor_valid: false,
        });
        let is_drift = matches!(
            drift_step,
            super::ReviewThreadPaginationStep::Refuse(
                super::ReviewThreadRefusal::TotalCountChanged { .. }
            )
        );
        prop_assert!(is_drift);
        let (_, exceed_step) = p1.step(super::ReviewThreadPageSummary {
            total_count: 2,
            page_new_nodes: 2,
            page_unresolved_nodes: 0,
            has_next_page: false,
            next_cursor_valid: false,
        });
        let is_exceed = matches!(
            exceed_step,
            super::ReviewThreadPaginationStep::Refuse(
                super::ReviewThreadRefusal::NodeCountExceedsTotal { .. }
            )
        );
        prop_assert!(is_exceed);
        let (_, bad_cur_step) = p1.step(super::ReviewThreadPageSummary {
            total_count: 2,
            page_new_nodes: 1,
            page_unresolved_nodes: 0,
            has_next_page: true,
            next_cursor_valid: false,
        });
        prop_assert_eq!(
            bad_cur_step,
            super::ReviewThreadPaginationStep::Refuse(
                super::ReviewThreadRefusal::InvalidOrRepeatedCursor
            )
        );
        let (_, contra_step) = p1.step(super::ReviewThreadPageSummary {
            total_count: 2,
            page_new_nodes: 1,
            page_unresolved_nodes: 0,
            has_next_page: true,
            next_cursor_valid: true,
        });
        let is_contra = matches!(
            contra_step,
            super::ReviewThreadPaginationStep::Refuse(
                super::ReviewThreadRefusal::ContradictoryContinuation { .. }
            )
        );
        prop_assert!(is_contra);
        let (_, contra_zero_step) = p1.step(super::ReviewThreadPageSummary {
            total_count: 2,
            page_new_nodes: 0,
            page_unresolved_nodes: 0,
            has_next_page: true,
            next_cursor_valid: true,
        });
        let is_contra_zero = matches!(
            contra_zero_step,
            super::ReviewThreadPaginationStep::Refuse(
                super::ReviewThreadRefusal::ContradictoryContinuation { .. }
            )
        );
        prop_assert!(is_contra_zero);
        let (_, inc_step) = p1.step(super::ReviewThreadPageSummary {
            total_count: 2,
            page_new_nodes: 0,
            page_unresolved_nodes: 0,
            has_next_page: false,
            next_cursor_valid: false,
        });
        let is_inc = matches!(
            inc_step,
            super::ReviewThreadPaginationStep::Refuse(
                super::ReviewThreadRefusal::IncompleteCount { .. }
            )
        );
        prop_assert!(is_inc);
        // Multi-page sequence oracle: total unresolved threads across continuing pages
        // always matches the exact sum and refuses completion whenever any page had unresolved > 0.
        let p1_unres = usize::from(unresolved > 0);
        let p2_unres = usize::from(unresolved > 1);
        let (s1, st1) = super::ReviewThreadPaginationState::new().step(
            super::ReviewThreadPageSummary {
                total_count: 2,
                page_new_nodes: 1,
                page_unresolved_nodes: p1_unres,
                has_next_page: true,
                next_cursor_valid: true,
            },
        );
        prop_assert_eq!(st1, super::ReviewThreadPaginationStep::Continue);
        let (_, st2) = s1.step(super::ReviewThreadPageSummary {
            total_count: 2,
            page_new_nodes: 1,
            page_unresolved_nodes: p2_unres,
            has_next_page: false,
            next_cursor_valid: false,
        });
        let total_unres = p1_unres + p2_unres;
        if let Some(nz) = std::num::NonZeroUsize::new(total_unres) {
            prop_assert_eq!(
                st2,
                super::ReviewThreadPaginationStep::Refuse(
                    super::ReviewThreadRefusal::UnresolvedThreads { unresolved_count: nz }
                )
            );
        } else {
            prop_assert_eq!(
                st2,
                super::ReviewThreadPaginationStep::CompleteZeroUnresolved { total_count: 2 }
            );
        }
        let slug = super::RepoSlug::try_new("dkubb/symbiote".to_owned())
            .map_err(|e| TestCaseError::fail(e.to_string()))?;
        prop_assert_eq!(slug.github_host_qualified(), "github.com/dkubb/symbiote");
        prop_assert!(super::GitHubLogin::try_new("a-b".to_owned()).is_ok());
        prop_assert!(super::PrTitleScope::try_new("a/b".to_owned()).is_ok());
        prop_assert!(super::PrTitleScope::try_new(String::new()).is_err());
        prop_assert!(super::PrTitleScope::try_new("aBc".to_owned()).is_err());
        let above_z_first = super::is_valid_pr_title_scope_bytes(b"~");
        let above_z_last = super::is_valid_pr_title_scope_bytes(b"a~");
        prop_assert!(!above_z_first);
        prop_assert!(!above_z_last);
        prop_assert!(super::is_clean_pr_section_bytes(&[0xc2, b'a']));
        prop_assert!(super::BranchOwner::try_new(String::new()).is_err());
        prop_assert!(super::BranchSlug::try_new(String::new()).is_err());
        let nbsp_ok = super::PrSectionContent::parse_multiline("a\u{00a0}b").is_ok();
        prop_assert!(nbsp_ok);
        prop_assert!(super::PrTitle::parse("fix(xtask): the merge queue").is_err());
        prop_assert!(super::PrBodyText::try_new("ok".to_owned()).is_ok());
        prop_assert!(super::PrBodyText::try_new("x".repeat(65_537)).is_err());
        let mut cap_state = super::ReviewThreadPaginationState::new();
        for idx in 1..=super::MAX_REVIEW_THREAD_PAGES {
            let (next, step) = cap_state.step(super::ReviewThreadPageSummary {
                total_count: super::MAX_REVIEW_THREAD_PAGES + 5,
                page_new_nodes: 1,
                page_unresolved_nodes: 0,
                has_next_page: true,
                next_cursor_valid: true,
            });
            cap_state = next;
            if idx == super::MAX_REVIEW_THREAD_PAGES {
                prop_assert_eq!(
                    step,
                    super::ReviewThreadPaginationStep::Refuse(
                        super::ReviewThreadRefusal::PageLimitExceeded
                    )
                );
            }
        }
    }
}
