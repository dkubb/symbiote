use std::num::{NonZeroU16, NonZeroU32};

use super::{
    AttemptInclusion, AttemptProgress, AuditRuleId, AxisCounts, BisectProbeOutcome, BisectWindow,
    CheckEvidence, CollapseAction, CollapseFailureKind, CoverageAxis, CoverageFloor, CoverageMode,
    CoverageSuite, CoverageSuiteSelection, CoverageToolchain, CoverageTotals, CrateEdge, CrateTier,
    DEFAULT_MUTANT_TIMEOUT_SECS, DepSection, DstMutantsMode, FullGitSha, GATE_REJECTED_EXIT_CODE,
    GateExit, GherkinStepKeyword, GitBaseRef, GitOid, GlossaryScope, LeadingDashError,
    MAX_MUTANT_TIMEOUT_SECS, MIN_MUTANT_TIMEOUT_SECS, MutantTimeoutSecs, MutantsPathFilter,
    NonEmptyProvenanceField, PackageName, ParentTipChoice, ParentTipRelation, ProbeDisposition,
    ProvenanceKey, PublicTraitKind, PushAction, ReplayExit, ScenarioTag, SourceColumnNumber,
    SourceLineNumber, StaticCrateEdge, TaskId, TierDependencyKind, VerusLinkageTier, WhatIfCiState,
    WhatIfVerdictKind, classify_check_evidence, classify_gate_exit, classify_replay_exit,
    classify_suite_attempt, decide_collapse_action, decide_probe_disposition,
    decide_push_what_if_action, resolve_parent_tip, summarize_attempt_verdict,
};

#[test]
fn coverage_axis_and_mode_closed_sets_round_trip_and_format_display_names() {
    for &axis in CoverageAxis::members() {
        assert_eq!(CoverageAxis::parse(axis.as_str()), Ok(axis));
        assert_ne!(axis.display_name(), "");
    }
    assert!(CoverageAxis::parse("unknown").is_err());

    for &mode in CoverageMode::members() {
        assert_eq!(CoverageMode::parse(mode.as_str()), Ok(mode));
    }
    assert_eq!(CoverageMode::parse("strict"), Ok(CoverageMode::Strict));
    assert_eq!(CoverageMode::parse("floor"), Ok(CoverageMode::Floor));
    assert_eq!(CoverageMode::parse("report-only"), Ok(CoverageMode::ReportOnly));
    assert!(CoverageMode::parse("unknown").is_err());

    for &suite in CoverageSuite::members() {
        assert_eq!(CoverageSuite::parse(suite.as_str()), Ok(suite));
    }
    assert_eq!(CoverageSuite::parse("combined"), Ok(CoverageSuite::Combined));
    assert_eq!(CoverageSuite::parse("fixed"), Ok(CoverageSuite::Fixed));
    assert_eq!(CoverageSuite::parse("property"), Ok(CoverageSuite::Property));
    assert!(CoverageSuite::parse("unknown").is_err());

    assert_eq!(CoverageSuite::Combined.nextest_filter_expr(), None);
    assert_eq!(CoverageSuite::Combined.legacy_nextest_filter_expr(), None);
    assert_eq!(CoverageSuite::Combined.proptest_rng_seed(), None);
    assert_eq!(
        CoverageSuite::Fixed.nextest_filter_expr(),
        Some("not (binary(=property) | test(/(^|::)proptests::/))")
    );
    assert_eq!(
        CoverageSuite::Fixed.legacy_nextest_filter_expr(),
        Some("not test(/(^|::)proptests::/)")
    );
    assert_eq!(CoverageSuite::Fixed.proptest_rng_seed(), None);
    assert_eq!(
        CoverageSuite::Property.nextest_filter_expr(),
        Some("binary(=property) | test(/(^|::)proptests::/)")
    );
    assert_eq!(
        CoverageSuite::Property.legacy_nextest_filter_expr(),
        Some("test(/(^|::)proptests::/)")
    );
    assert_eq!(CoverageSuite::Property.proptest_rng_seed(), Some("0"));

    for &selection in CoverageSuiteSelection::members() {
        assert_eq!(CoverageSuiteSelection::parse(selection.as_str()), Ok(selection));
    }
    assert_eq!(CoverageSuiteSelection::parse("combined"), Ok(CoverageSuiteSelection::Combined));
    assert_eq!(CoverageSuiteSelection::parse("fixed"), Ok(CoverageSuiteSelection::Fixed));
    assert_eq!(CoverageSuiteSelection::parse("property"), Ok(CoverageSuiteSelection::Property));
    assert_eq!(CoverageSuiteSelection::parse("both"), Ok(CoverageSuiteSelection::Both));
    assert!(CoverageSuiteSelection::parse("unknown").is_err());
    assert_eq!(CoverageSuiteSelection::Combined.suites(), &[CoverageSuite::Combined]);
    assert_eq!(CoverageSuiteSelection::Fixed.suites(), &[CoverageSuite::Fixed]);
    assert_eq!(CoverageSuiteSelection::Property.suites(), &[CoverageSuite::Property]);
    assert_eq!(
        CoverageSuiteSelection::Both.suites(),
        &[CoverageSuite::Fixed, CoverageSuite::Property]
    );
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

    let vacuous_regions = CoverageTotals::new(AxisCounts::zero(), ok_axis, ok_axis, ok_axis);
    let vacuous_functions = CoverageTotals::new(ok_axis, AxisCounts::zero(), ok_axis, ok_axis);
    let vacuous_lines = CoverageTotals::new(ok_axis, ok_axis, AxisCounts::zero(), ok_axis);
    let totals_vacuous = CoverageTotals::new(ok_axis, ok_axis, ok_axis, AxisCounts::zero());
    for vac in [vacuous_regions, vacuous_functions, vacuous_lines, totals_vacuous] {
        assert!(!vac.is_non_vacuous());
        assert!(!vac.has_misses());
        assert!(!vac.passes_strict());
    }
    let miss_regions = CoverageTotals::new(miss_axis, ok_axis, ok_axis, ok_axis);
    let miss_functions = CoverageTotals::new(ok_axis, miss_axis, ok_axis, ok_axis);
    let miss_lines = CoverageTotals::new(ok_axis, ok_axis, miss_axis, ok_axis);
    for missed_only in [miss_regions, miss_functions, miss_lines, totals_miss] {
        assert!(missed_only.is_non_vacuous());
        assert!(missed_only.has_misses());
        assert!(!missed_only.passes_strict());
    }

    let doubled = totals_ok.checked_add(totals_ok);
    assert!(doubled.is_some());
    if let Some(sum) = doubled {
        assert_eq!(sum.axis(CoverageAxis::Regions).total_count(), 20);
        assert!(sum.passes_strict());
    }
    Ok(())
}

#[test]
fn coverage_floor_enforces_axis_limits_non_vacuity_and_ratchet_detection() -> Result<(), String> {
    let floor = CoverageFloor::from_limits(10, 2, 8, 4);
    assert_eq!(floor.axis_limit(CoverageAxis::Regions), 10);
    assert_eq!(floor.axis_limit(CoverageAxis::Functions), 2);
    assert_eq!(floor.axis_limit(CoverageAxis::Lines), 8);
    assert_eq!(floor.axis_limit(CoverageAxis::Branches), 4);

    let at_floor = CoverageTotals::new(
        AxisCounts::try_new(100, 90, 10).map_err(|e| e.to_string())?,
        AxisCounts::try_new(20, 18, 2).map_err(|e| e.to_string())?,
        AxisCounts::try_new(80, 72, 8).map_err(|e| e.to_string())?,
        AxisCounts::try_new(40, 36, 4).map_err(|e| e.to_string())?,
    );
    assert!(floor.passes_floor(at_floor));
    assert!(!floor.can_ratchet(at_floor));

    let below_regions = CoverageTotals::new(
        AxisCounts::try_new(100, 91, 9).map_err(|e| e.to_string())?,
        AxisCounts::try_new(20, 18, 2).map_err(|e| e.to_string())?,
        AxisCounts::try_new(80, 72, 8).map_err(|e| e.to_string())?,
        AxisCounts::try_new(40, 36, 4).map_err(|e| e.to_string())?,
    );
    let below_functions = CoverageTotals::new(
        AxisCounts::try_new(100, 90, 10).map_err(|e| e.to_string())?,
        AxisCounts::try_new(20, 19, 1).map_err(|e| e.to_string())?,
        AxisCounts::try_new(80, 72, 8).map_err(|e| e.to_string())?,
        AxisCounts::try_new(40, 36, 4).map_err(|e| e.to_string())?,
    );
    let below_lines = CoverageTotals::new(
        AxisCounts::try_new(100, 90, 10).map_err(|e| e.to_string())?,
        AxisCounts::try_new(20, 18, 2).map_err(|e| e.to_string())?,
        AxisCounts::try_new(80, 73, 7).map_err(|e| e.to_string())?,
        AxisCounts::try_new(40, 36, 4).map_err(|e| e.to_string())?,
    );
    let below_branches = CoverageTotals::new(
        AxisCounts::try_new(100, 90, 10).map_err(|e| e.to_string())?,
        AxisCounts::try_new(20, 18, 2).map_err(|e| e.to_string())?,
        AxisCounts::try_new(80, 72, 8).map_err(|e| e.to_string())?,
        AxisCounts::try_new(40, 37, 3).map_err(|e| e.to_string())?,
    );
    for below in [below_regions, below_functions, below_lines, below_branches] {
        assert!(floor.passes_floor(below));
        assert!(floor.can_ratchet(below));
    }

    let exceeds_regions = CoverageTotals::new(
        AxisCounts::try_new(100, 89, 11).map_err(|e| e.to_string())?,
        AxisCounts::try_new(20, 18, 2).map_err(|e| e.to_string())?,
        AxisCounts::try_new(80, 72, 8).map_err(|e| e.to_string())?,
        AxisCounts::try_new(40, 36, 4).map_err(|e| e.to_string())?,
    );
    let exceeds_functions = CoverageTotals::new(
        AxisCounts::try_new(100, 90, 10).map_err(|e| e.to_string())?,
        AxisCounts::try_new(20, 17, 3).map_err(|e| e.to_string())?,
        AxisCounts::try_new(80, 72, 8).map_err(|e| e.to_string())?,
        AxisCounts::try_new(40, 36, 4).map_err(|e| e.to_string())?,
    );
    let exceeds_lines = CoverageTotals::new(
        AxisCounts::try_new(100, 90, 10).map_err(|e| e.to_string())?,
        AxisCounts::try_new(20, 18, 2).map_err(|e| e.to_string())?,
        AxisCounts::try_new(80, 71, 9).map_err(|e| e.to_string())?,
        AxisCounts::try_new(40, 36, 4).map_err(|e| e.to_string())?,
    );
    let exceeds_branches = CoverageTotals::new(
        AxisCounts::try_new(100, 95, 5).map_err(|e| e.to_string())?,
        AxisCounts::try_new(20, 20, 0).map_err(|e| e.to_string())?,
        AxisCounts::try_new(80, 80, 0).map_err(|e| e.to_string())?,
        AxisCounts::try_new(40, 35, 5).map_err(|e| e.to_string())?,
    );
    assert!(floor.exceeds(CoverageAxis::Branches, exceeds_branches.axis(CoverageAxis::Branches)));
    for exceeding in [exceeds_regions, exceeds_functions, exceeds_lines, exceeds_branches] {
        assert!(!floor.passes_floor(exceeding));
        assert!(!floor.can_ratchet(exceeding));
    }

    let slack_cap = super::CoverageSlackCap::from_limits(0, 0, 0, 0);
    assert!(slack_cap.within_slack(floor, at_floor));
    assert!(!slack_cap.within_slack(floor, exceeds_branches));
    assert!(!slack_cap.exceeds_slack(
        floor,
        CoverageAxis::Branches,
        exceeds_branches.axis(CoverageAxis::Branches)
    ));
    for over_slack in [below_regions, below_functions, below_lines, below_branches] {
        assert!(!slack_cap.within_slack(floor, over_slack));
    }

    let vacuous = CoverageTotals::new(
        AxisCounts::try_new(100, 100, 0).map_err(|e| e.to_string())?,
        AxisCounts::try_new(20, 20, 0).map_err(|e| e.to_string())?,
        AxisCounts::try_new(80, 80, 0).map_err(|e| e.to_string())?,
        AxisCounts::zero(),
    );
    assert!(!floor.passes_floor(vacuous));
    assert!(!floor.can_ratchet(vacuous));
    Ok(())
}

#[test]
fn crate_tier_bounds_and_dependency_classification() -> Result<(), String> {
    assert!(CrateTier::try_new(6).is_err());
    assert!(CrateTier::try_new(255).is_err());
    let t0 = CrateTier::try_new(0).map_err(|e| e.to_string())?;
    let t1 = CrateTier::try_new(1).map_err(|e| e.to_string())?;
    let t3 = CrateTier::try_new(3).map_err(|e| e.to_string())?;
    let t5 = CrateTier::MAX;

    assert_eq!(t0.as_u8(), 0);
    assert_eq!(*t0.as_inner(), 0);
    assert_eq!(t0.into_inner(), 0);
    assert_eq!(CrateTier::try_from(3), Ok(t3));
    assert_eq!("3".parse::<CrateTier>(), Ok(t3));
    assert!("9".parse::<CrateTier>().is_err());
    assert!("abc".parse::<CrateTier>().is_err());
    assert_eq!(t5.as_u8(), 5);
    assert_eq!(format!("{t3}"), "3");

    assert_eq!(t0.classify_dependency(t0), TierDependencyKind::Tier0Forbidden);
    assert_eq!(t0.classify_dependency(t1), TierDependencyKind::Tier0Forbidden);
    assert_eq!(t3.classify_dependency(t1), TierDependencyKind::Downward);
    assert_eq!(t3.classify_dependency(t3), TierDependencyKind::Lateral);
    assert_eq!(t1.classify_dependency(t3), TierDependencyKind::Upward);
    assert!(t3.is_strictly_downward(t1));
    assert!(!t3.is_strictly_downward(t3));
    assert!(!t0.is_strictly_downward(t0));
    Ok(())
}

#[test]
fn package_name_and_crate_edge_validate_and_format() -> Result<(), String> {
    let from = PackageName::try_new("symbiote-scheduler".to_owned()).map_err(|e| e.to_string())?;
    let to = PackageName::try_new("symbiote-kernel".to_owned()).map_err(|e| e.to_string())?;
    let edge = CrateEdge::new(from, to);
    assert_eq!(format!("{edge}"), "symbiote-scheduler -> symbiote-kernel");

    let from_static =
        CrateEdge::try_from_static(StaticCrateEdge::new("symbiote-scheduler", "symbiote-kernel"))?;
    assert_eq!(from_static, edge);
    assert!(CrateEdge::try_from_static(StaticCrateEdge::new("", "symbiote-kernel")).is_err());
    assert!(CrateEdge::try_from_static(StaticCrateEdge::new("symbiote-a", "bad/name")).is_err());
    assert!(PackageName::try_new(String::new()).is_err());
    assert!(PackageName::try_new("a".repeat(65)).is_err());
    Ok(())
}

#[test]
fn architecture_and_manifest_closed_sets_round_trip() {
    for &scope in GlossaryScope::members() {
        assert_eq!(GlossaryScope::parse(scope.as_str()), Ok(scope));
    }
    assert!(GlossaryScope::parse("unknown").is_err());

    for &kind in PublicTraitKind::members() {
        assert_eq!(PublicTraitKind::parse(kind.as_str()), Ok(kind));
    }
    assert!(PublicTraitKind::Port.requires_sim_impl());
    assert!(!PublicTraitKind::DomainTrait.requires_sim_impl());
    assert!(PublicTraitKind::parse("Other").is_err());

    for &section in DepSection::members() {
        assert_eq!(DepSection::parse(section.as_str()), Ok(section));
    }
    for &tier in VerusLinkageTier::members() {
        assert_eq!(VerusLinkageTier::parse(tier.as_str()), Ok(tier));
    }
    for &kind in TierDependencyKind::members() {
        assert_eq!(TierDependencyKind::parse(kind.as_str()), Ok(kind));
    }
    for &kw in GherkinStepKeyword::members() {
        assert_eq!(GherkinStepKeyword::parse(kw.as_str()), Ok(kw));
    }
    for &key in ProvenanceKey::members() {
        assert_eq!(ProvenanceKey::parse(key.as_str()), Ok(key));
    }
}

#[test]
fn git_oid_full_sha_and_zero_padded_placeholder_checks() -> Result<(), String> {
    let short_oid = GitOid::try_new("8a4d624".to_owned()).map_err(|e| e.to_string())?;
    assert!(!short_oid.is_zero_padded_placeholder());

    let valid_full = GitOid::try_new("125026ed390ff25d6d20344377719a699ed61cb8".to_owned())
        .map_err(|e| e.to_string())?;
    assert!(!valid_full.is_zero_padded_placeholder());

    let placeholder = GitOid::try_new("125026ed390ff25d6d2034430000000000000000".to_owned())
        .map_err(|e| e.to_string())?;
    assert!(placeholder.is_zero_padded_placeholder());

    let non_placeholder_last =
        GitOid::try_new("125026ed390ff25d6d2034430000000000000001".to_owned())
            .map_err(|e| e.to_string())?;
    assert!(!non_placeholder_last.is_zero_padded_placeholder());

    assert!(GitOid::try_new("123456".to_owned()).is_err());
    assert!(GitOid::try_new("1".repeat(41)).is_err());
    assert!(GitOid::try_new("123456g".to_owned()).is_err());

    assert!(FullGitSha::try_new("125026ed390ff25d6d20344377719a699ed61cb8".to_owned()).is_ok());
    assert!(FullGitSha::try_new("125026ED390ff25d6d20344377719a699ed61cb8".to_owned()).is_err());
    assert!(FullGitSha::try_new("125026ed".to_owned()).is_err());
    Ok(())
}

#[test]
fn task_id_scenario_tag_provenance_and_audit_location_domains() -> Result<(), String> {
    let task_id = TaskId::try_new("  T-MODEL-XTASK-VERIN-AND-VERUS  ".to_owned())
        .map_err(|e| e.to_string())?;
    assert_eq!(task_id.as_str(), "T-MODEL-XTASK-VERIN-AND-VERUS");
    assert!(TaskId::try_new("   ".to_owned()).is_err());
    assert!(TaskId::try_new("bad task id".to_owned()).is_err());

    let tag = ScenarioTag::parse_tag("@PETRI-01")?;
    assert_eq!(tag.prefix().as_str(), "PETRI");
    assert_eq!(tag.digits().as_str(), "01");
    assert_eq!(format!("{tag}"), "@PETRI-01");
    assert!(ScenarioTag::parse_tag("PETRI-01").is_err());
    assert!(ScenarioTag::parse_tag("@PETRI01").is_err());
    assert!(ScenarioTag::parse_tag("@petri-01").is_err());
    assert!(ScenarioTag::parse_tag("@PETRI-").is_err());
    assert!(ScenarioTag::parse_tag("@-01").is_err());

    let field = NonEmptyProvenanceField::try_new("  T-AUDIT-VERIN  ".to_owned())
        .map_err(|e| e.to_string())?;
    assert_eq!(field.as_str(), "T-AUDIT-VERIN");
    assert!(!field.is_placeholder());
    for raw in ["TBD", "`todo`", "none.", "N/A", " `tbd`. "] {
        let placeholder =
            NonEmptyProvenanceField::try_new(raw.to_owned()).map_err(|e| e.to_string())?;
        assert!(placeholder.is_placeholder(), "expected placeholder for `{raw}`");
    }
    for raw in [
        "...", "```", "ab", "abcde", "tbx", "txd", "n/x", "nxa", "xyz", "todx", "toxd", "txdo",
        "nonx", "noxe", "nxne", "wxyz", "012", "ZZZ",
    ] {
        let non_placeholder =
            NonEmptyProvenanceField::try_new(raw.to_owned()).map_err(|e| e.to_string())?;
        assert!(!non_placeholder.is_placeholder(), "expected non-placeholder for `{raw}`");
    }
    assert!(NonEmptyProvenanceField::try_new("   ".to_owned()).is_err());

    let one = NonZeroU32::MIN;
    let line = SourceLineNumber::try_new(one).map_err(|e| e.to_string())?;
    assert_eq!(line.as_u32(), 1);
    assert_eq!(line.as_usize(), 1);
    assert_eq!(*line.as_inner(), one);
    assert_eq!(line.into_inner(), one);
    assert_eq!(SourceLineNumber::try_from(one), Ok(line));
    assert_eq!("1".parse::<SourceLineNumber>(), Ok(line));
    assert!("0".parse::<SourceLineNumber>().is_err());
    assert_eq!(format!("{line}"), "1");
    assert_eq!(std::mem::size_of::<Option<SourceLineNumber>>(), std::mem::size_of::<u32>());
    let over_line = NonZeroU32::new(10_000_001).ok_or("nonzero literal")?;
    assert!(SourceLineNumber::try_new(over_line).is_err());

    let col = SourceColumnNumber::try_new(one).map_err(|e| e.to_string())?;
    assert_eq!(col.as_u32(), 1);
    assert_eq!(col.as_usize(), 1);
    assert_eq!(*col.as_inner(), one);
    assert_eq!(col.into_inner(), one);
    assert_eq!(SourceColumnNumber::try_from(one), Ok(col));
    assert_eq!("1".parse::<SourceColumnNumber>(), Ok(col));
    assert!("0".parse::<SourceColumnNumber>().is_err());
    assert_eq!(format!("{col}"), "1");
    assert_eq!(std::mem::size_of::<Option<SourceColumnNumber>>(), std::mem::size_of::<u32>());
    let over_col = NonZeroU32::new(1_000_001).ok_or("nonzero literal")?;
    assert!(SourceColumnNumber::try_new(over_col).is_err());
    assert!(AuditRuleId::try_new("pub-struct-bare-int-field".to_owned()).is_ok());
    assert!(AuditRuleId::try_new(String::new()).is_err());
    assert!(AuditRuleId::try_new("bad rule".to_owned()).is_err());
    Ok(())
}

#[test]
fn dst_mutants_domains_and_closed_set_enforce_bounds_and_flag_safety() -> Result<(), String> {
    for &mode in DstMutantsMode::members() {
        assert_eq!(DstMutantsMode::parse(mode.as_str()), Ok(mode));
    }
    assert!(!DstMutantsMode::Run.is_list_only());
    assert!(DstMutantsMode::List.is_list_only());
    assert!(DstMutantsMode::parse("check").is_err());

    let default_timeout = MutantTimeoutSecs::default_timeout();
    assert_eq!(default_timeout.as_u16(), DEFAULT_MUTANT_TIMEOUT_SECS);
    assert_eq!(std::mem::size_of::<Option<MutantTimeoutSecs>>(), std::mem::size_of::<u16>());

    assert_eq!(MutantTimeoutSecs::from_u16(0), None);
    assert_eq!(MutantTimeoutSecs::from_u16(MIN_MUTANT_TIMEOUT_SECS - 1), None);
    assert_eq!(MutantTimeoutSecs::from_u16(MAX_MUTANT_TIMEOUT_SECS + 1), None);

    let min_timeout = MutantTimeoutSecs::from_u16(MIN_MUTANT_TIMEOUT_SECS)
        .ok_or("min timeout should be valid")?;
    let max_timeout = MutantTimeoutSecs::from_u16(MAX_MUTANT_TIMEOUT_SECS)
        .ok_or("max timeout should be valid")?;
    assert_eq!(min_timeout.as_u16(), MIN_MUTANT_TIMEOUT_SECS);
    assert_eq!(max_timeout.as_u16(), MAX_MUTANT_TIMEOUT_SECS);

    let nz_valid = NonZeroU16::new(45).ok_or("nonzero literal")?;
    let valid_timeout = MutantTimeoutSecs::try_new(nz_valid).map_err(|e| e.to_string())?;
    assert_eq!(valid_timeout.as_u16(), 45);
    assert_eq!(*valid_timeout.as_inner(), nz_valid);
    assert_eq!(valid_timeout.into_inner(), nz_valid);
    assert_eq!(MutantTimeoutSecs::try_from(nz_valid), Ok(valid_timeout));
    assert_eq!("45".parse::<MutantTimeoutSecs>(), Ok(valid_timeout));
    assert!("0".parse::<MutantTimeoutSecs>().is_err());
    assert_eq!(format!("{valid_timeout}"), "45");
    let nz_low = NonZeroU16::new(4).ok_or("nonzero literal")?;
    assert!(MutantTimeoutSecs::try_new(nz_low).is_err());
    let nz_high = NonZeroU16::new(601).ok_or("nonzero literal")?;
    assert!(MutantTimeoutSecs::try_new(nz_high).is_err());

    assert_eq!(format!("{LeadingDashError}"), "value must not start with `-`");

    let base = GitBaseRef::try_new("  origin/main  ".to_owned()).map_err(|e| e.to_string())?;
    assert_eq!(base.as_str(), "origin/main");
    assert!(GitBaseRef::try_new("HEAD~1".to_owned()).is_ok());
    assert!(GitBaseRef::try_new("abcd1234~1..abcd1234".to_owned()).is_ok());
    assert!(GitBaseRef::try_new("HEAD@{1}".to_owned()).is_ok());
    assert!(GitBaseRef::try_new("   ".to_owned()).is_err());
    assert!(GitBaseRef::try_new("--ext-diff".to_owned()).is_err());
    assert!(GitBaseRef::try_new("origin main".to_owned()).is_err());
    assert!(GitBaseRef::try_new("a".repeat(257)).is_err());

    let filter = MutantsPathFilter::try_new("  crates/symbiote-runtime/src/*.rs  ".to_owned())
        .map_err(|e| e.to_string())?;
    assert_eq!(filter.as_str(), "crates/symbiote-runtime/src/*.rs");
    assert!(MutantsPathFilter::try_new(String::new()).is_err());
    assert!(MutantsPathFilter::try_new("   ".to_owned()).is_err());
    assert!(MutantsPathFilter::try_new("--in-place".to_owned()).is_err());
    assert!(MutantsPathFilter::try_new("crates/foo\nbar.rs".to_owned()).is_err());
    assert!(MutantsPathFilter::try_new("a".repeat(513)).is_err());
    Ok(())
}

#[test]
fn dst_sweep_domain_types_enforce_bounds_and_wire_names() -> Result<(), String> {
    use super::{
        BOUNDED_DST_SEED_COUNT, DEFAULT_DST_CONFLUENCE_TRIALS, DEFAULT_DST_SEED_COUNT,
        DstConfluenceTrials, DstFilterExpr, DstSeedCount, DstSweepProfile, FULL_DST_SEED_COUNT,
        MAX_DST_CONFLUENCE_TRIALS, MAX_DST_SEED_COUNT, MIN_DST_CONFLUENCE_TRIALS,
        MIN_DST_SEED_COUNT,
    };

    for &profile in DstSweepProfile::members() {
        assert_eq!(DstSweepProfile::parse(profile.as_str()), Ok(profile));
    }
    assert!(DstSweepProfile::parse("invalid").is_err());
    assert!(!DstSweepProfile::Bounded.runs_ignored());
    assert!(DstSweepProfile::Deep.runs_ignored());
    assert!(DstSweepProfile::Full.runs_ignored());
    assert_eq!(DstSweepProfile::Bounded.default_seed_count().as_u32(), BOUNDED_DST_SEED_COUNT);
    assert_eq!(DstSweepProfile::Deep.default_seed_count().as_u32(), DEFAULT_DST_SEED_COUNT);
    assert_eq!(DstSweepProfile::Full.default_seed_count().as_u32(), FULL_DST_SEED_COUNT);

    assert_eq!(DstSeedCount::from_u32(0), None);
    assert_eq!(DstSeedCount::from_u32(MAX_DST_SEED_COUNT + 1), None);
    let min_seeds = DstSeedCount::from_u32(MIN_DST_SEED_COUNT).ok_or("min seeds valid")?;
    let max_seeds = DstSeedCount::from_u32(MAX_DST_SEED_COUNT).ok_or("max seeds valid")?;
    assert_eq!(min_seeds.as_u32(), MIN_DST_SEED_COUNT);
    assert_eq!(max_seeds.as_u32(), MAX_DST_SEED_COUNT);
    assert_eq!(min_seeds.as_inner().get(), MIN_DST_SEED_COUNT);
    assert_eq!(min_seeds.into_inner().get(), MIN_DST_SEED_COUNT);
    assert_eq!(format!("{min_seeds}"), "1");
    assert!(DstSeedCount::try_new(std::num::NonZeroU32::MIN).is_ok());
    assert!(DstSeedCount::try_new(std::num::NonZeroU32::MAX).is_err());
    assert_eq!(DstSeedCount::try_from(std::num::NonZeroU32::MIN), Ok(min_seeds));
    assert_eq!("1".parse::<DstSeedCount>(), Ok(min_seeds));
    assert!("0".parse::<DstSeedCount>().is_err());

    assert_eq!(DstConfluenceTrials::from_u8(0), None);
    assert_eq!(DstConfluenceTrials::from_u8(MAX_DST_CONFLUENCE_TRIALS + 1), None);
    assert_eq!(DstConfluenceTrials::default_trials().as_u8(), DEFAULT_DST_CONFLUENCE_TRIALS);
    let min_t = DstConfluenceTrials::from_u8(MIN_DST_CONFLUENCE_TRIALS).ok_or("min trials")?;
    let max_t = DstConfluenceTrials::from_u8(MAX_DST_CONFLUENCE_TRIALS).ok_or("max trials")?;
    assert_eq!(min_t.as_u8(), MIN_DST_CONFLUENCE_TRIALS);
    assert_eq!(max_t.as_u8(), MAX_DST_CONFLUENCE_TRIALS);
    assert_eq!(min_t.as_inner().get(), MIN_DST_CONFLUENCE_TRIALS);
    assert_eq!(min_t.into_inner().get(), MIN_DST_CONFLUENCE_TRIALS);
    assert_eq!(format!("{min_t}"), "1");
    assert!(DstConfluenceTrials::try_new(std::num::NonZeroU8::MIN).is_ok());
    assert!(DstConfluenceTrials::try_new(std::num::NonZeroU8::MAX).is_err());
    assert_eq!(DstConfluenceTrials::try_from(std::num::NonZeroU8::MIN), Ok(min_t));
    assert_eq!("1".parse::<DstConfluenceTrials>(), Ok(min_t));
    assert!("0".parse::<DstConfluenceTrials>().is_err());

    let expr = DstFilterExpr::try_new("  test(sim_23)  ".to_owned()).map_err(|e| e.to_string())?;
    assert_eq!(expr.as_str(), "test(sim_23)");
    assert!(DstFilterExpr::try_new(String::new()).is_err());
    assert!(DstFilterExpr::try_new("--release".to_owned()).is_err());
    assert!(DstFilterExpr::try_new("a\nb".to_owned()).is_err());
    assert!(DstFilterExpr::try_new("x".repeat(257)).is_err());
    Ok(())
}

#[test]
fn dst_canary_domain_types_enforce_bounds_targets_and_window_math() -> Result<(), String> {
    use super::{
        CanaryPassBudgetSecs, CanaryWindowSize, DEFAULT_CANARY_PASS_BUDGET_SECS,
        DEFAULT_CANARY_WINDOW_SIZE, DstCanarySelection, DstCanaryTarget,
        MAX_CANARY_PASS_BUDGET_SECS, MAX_CANARY_WINDOW_SIZE, MIN_CANARY_PASS_BUDGET_SECS,
        MIN_CANARY_WINDOW_SIZE,
    };

    for &target in DstCanaryTarget::members() {
        assert_eq!(DstCanaryTarget::parse(target.as_str()), Ok(target));
    }
    assert!(DstCanaryTarget::parse("unknown").is_err());

    for &sel in DstCanarySelection::members() {
        assert_eq!(DstCanarySelection::parse(sel.as_str()), Ok(sel));
    }
    assert!(DstCanarySelection::parse("unknown").is_err());
    assert_eq!(DstCanarySelection::All.targets(), DstCanaryTarget::members());
    assert_eq!(DstCanarySelection::Kernel.targets(), &[DstCanaryTarget::Kernel]);
    assert_eq!(DstCanarySelection::FileStore.targets(), &[DstCanaryTarget::FileStore]);
    assert_eq!(DstCanarySelection::App.targets(), &[DstCanaryTarget::App]);

    for &target in DstCanaryTarget::members() {
        assert!(DstCanarySelection::All.includes(target));
        assert_eq!(DstCanarySelection::Kernel.includes(target), target == DstCanaryTarget::Kernel);
        assert_eq!(
            DstCanarySelection::FileStore.includes(target),
            target == DstCanaryTarget::FileStore
        );
        assert_eq!(DstCanarySelection::App.includes(target), target == DstCanaryTarget::App);
    }

    let def_win = CanaryWindowSize::default_window();
    assert_eq!(def_win.as_u8(), DEFAULT_CANARY_WINDOW_SIZE);
    assert_eq!(def_win.second_window_start(), 2);
    assert_eq!(def_win.second_window_next(), 4);
    assert_eq!(def_win.target_seed(), 3);
    assert_eq!(CanaryWindowSize::from_u8(0), None);
    assert_eq!(CanaryWindowSize::from_u8(MAX_CANARY_WINDOW_SIZE + 1), None);
    let min_win = CanaryWindowSize::from_u8(MIN_CANARY_WINDOW_SIZE).ok_or("min window")?;
    let max_win = CanaryWindowSize::from_u8(MAX_CANARY_WINDOW_SIZE).ok_or("max window")?;
    assert_eq!(min_win.as_u8(), MIN_CANARY_WINDOW_SIZE);
    assert_eq!(min_win.target_seed(), 1);
    assert_eq!(max_win.as_u8(), MAX_CANARY_WINDOW_SIZE);
    assert_eq!(max_win.target_seed(), 31);
    assert_eq!(min_win.as_inner().get(), MIN_CANARY_WINDOW_SIZE);
    assert_eq!(min_win.into_inner().get(), MIN_CANARY_WINDOW_SIZE);
    assert_eq!(CanaryWindowSize::try_from(std::num::NonZeroU8::MIN), Ok(min_win));
    assert_eq!(format!("{min_win}"), "1");
    assert_eq!("2".parse::<CanaryWindowSize>(), Ok(def_win));
    assert!("0".parse::<CanaryWindowSize>().is_err());

    let def_budget = CanaryPassBudgetSecs::default_budget();
    assert_eq!(def_budget.as_u16(), DEFAULT_CANARY_PASS_BUDGET_SECS);
    assert_eq!(CanaryPassBudgetSecs::from_u16(0), None);
    assert_eq!(CanaryPassBudgetSecs::from_u16(MIN_CANARY_PASS_BUDGET_SECS - 1), None);
    assert_eq!(CanaryPassBudgetSecs::from_u16(MAX_CANARY_PASS_BUDGET_SECS + 1), None);
    let min_b = CanaryPassBudgetSecs::from_u16(MIN_CANARY_PASS_BUDGET_SECS).ok_or("min budget")?;
    let max_b = CanaryPassBudgetSecs::from_u16(MAX_CANARY_PASS_BUDGET_SECS).ok_or("max budget")?;
    assert_eq!(min_b.as_u16(), MIN_CANARY_PASS_BUDGET_SECS);
    assert_eq!(max_b.as_u16(), MAX_CANARY_PASS_BUDGET_SECS);
    assert_eq!(min_b.as_inner().get(), MIN_CANARY_PASS_BUDGET_SECS);
    assert_eq!(min_b.into_inner().get(), MIN_CANARY_PASS_BUDGET_SECS);
    let nz_min_b = NonZeroU16::new(MIN_CANARY_PASS_BUDGET_SECS).ok_or("nonzero min budget")?;
    assert_eq!(CanaryPassBudgetSecs::try_from(nz_min_b), Ok(min_b));
    assert_eq!(format!("{min_b}"), "30");
    assert_eq!("600".parse::<CanaryPassBudgetSecs>(), Ok(def_budget));
    assert!("0".parse::<CanaryPassBudgetSecs>().is_err());
    assert!("10".parse::<CanaryPassBudgetSecs>().is_err());
    Ok(())
}

#[test]
fn merge_pr_domain_types_enforce_bounds_and_wire_names() -> Result<(), String> {
    use super::{
        GitBranchName, GitRemoteName, InvalidGitBranchNameError, PrMergeStateStatus,
        PrMergeableState, PrReviewDecision, PrState, PullRequestNumber, QueuePlace,
    };

    assert_eq!(QueuePlace::from_u32(0), None);
    let place = QueuePlace::from_u32(7).ok_or("place 7 valid")?;
    assert_eq!(place.to_string(), "7");
    assert_eq!(place.as_u32(), 7);
    assert_eq!(place.into_inner().get(), 7);
    assert_eq!("7".parse::<QueuePlace>(), Ok(place));
    assert!("0".parse::<QueuePlace>().is_err());
    assert_eq!(PullRequestNumber::from_u32(0), None);
    let pr11 = PullRequestNumber::from_u32(11).ok_or("PR 11 valid")?;
    assert_eq!(pr11.as_u32(), 11);
    assert_eq!(format!("{pr11}"), "11");
    assert_eq!("11".parse::<PullRequestNumber>(), Ok(pr11));
    assert!("0".parse::<PullRequestNumber>().is_err());
    assert!(PullRequestNumber::try_new(std::num::NonZeroU32::MAX).is_ok());

    let main_branch = GitBranchName::try_new("  main  ".to_owned()).map_err(|e| e.to_string())?;
    assert_eq!(main_branch.as_str(), "main");
    let stacked =
        GitBranchName::try_new("dkubb/add/feature-a".to_owned()).map_err(|e| e.to_string())?;
    assert_eq!(stacked.as_str(), "dkubb/add/feature-a");
    for bad in [
        "",
        "   ",
        "-bad",
        "/leading",
        "trailing/",
        ".leading",
        "trailing.",
        "a..b",
        "a//b",
        "a/.hidden",
        "branch.lock",
        "has space",
    ] {
        assert!(GitBranchName::try_new(bad.to_owned()).is_err(), "expected `{bad}` to fail");
    }
    assert!(GitBranchName::try_new("a".repeat(257)).is_err());
    assert_eq!(InvalidGitBranchNameError.to_string(), "invalid Git branch name");

    let remote = GitRemoteName::try_new(" origin ".to_owned()).map_err(|e| e.to_string())?;
    assert_eq!(remote.as_str(), "origin");
    assert!(GitRemoteName::try_new(String::new()).is_err());
    assert!(GitRemoteName::try_new("-origin".to_owned()).is_err());
    assert!(GitRemoteName::try_new("bad/remote".to_owned()).is_err());
    assert!(GitRemoteName::try_new("r".repeat(129)).is_err());

    for &state in PrState::members() {
        assert_eq!(PrState::parse(state.as_str()), Ok(state));
    }
    assert!(PrState::parse("DRAFT").is_err());

    for &mergeable in PrMergeableState::members() {
        assert_eq!(PrMergeableState::parse(mergeable.as_str()), Ok(mergeable));
    }
    assert!(PrMergeableState::parse("READY").is_err());

    for &status in PrMergeStateStatus::members() {
        assert_eq!(PrMergeStateStatus::parse(status.as_str()), Ok(status));
        assert_eq!(
            status.is_ready_for_ff(),
            matches!(status, PrMergeStateStatus::Clean | PrMergeStateStatus::HasHooks)
        );
    }
    assert!(PrMergeStateStatus::parse("INVALID").is_err());

    for &decision in PrReviewDecision::members() {
        assert_eq!(PrReviewDecision::parse(decision.as_str()), Ok(decision));
        assert_eq!(decision.blocks_merge(), decision != PrReviewDecision::Approved);
    }
    assert!(PrReviewDecision::parse("COMMENTED").is_err());
    assert_eq!(super::AxisCounts::default(), super::AxisCounts::zero());

    for &mode in super::DstTrackSelectionMode::members() {
        assert_eq!(super::DstTrackSelectionMode::parse(mode.as_str()), Ok(mode));
        assert_eq!(mode.requires_all_seed_tracks(), mode != super::DstTrackSelectionMode::Filtered);
        assert_eq!(
            mode.is_seed_tracks_only(),
            mode == super::DstTrackSelectionMode::SeedTracksOnly
        );
    }
    assert!(super::DstTrackSelectionMode::parse("invalid").is_err());

    let filter_expr =
        super::DstFilterExpr::try_new("test(sim)".to_owned()).map_err(|e| e.to_string())?;
    let all_sel = super::DstTrackSelection::AllTests;
    let seed_sel = super::DstTrackSelection::SeedTracksOnly;
    let filtered_sel = super::DstTrackSelection::Filtered(filter_expr);
    assert_eq!(all_sel.mode(), super::DstTrackSelectionMode::AllTests);
    assert_eq!(seed_sel.mode(), super::DstTrackSelectionMode::SeedTracksOnly);
    assert_eq!(filtered_sel.mode(), super::DstTrackSelectionMode::Filtered);
    assert!(all_sel.requires_all_seed_tracks());
    assert!(!all_sel.is_seed_tracks_only());
    assert!(seed_sel.requires_all_seed_tracks());
    assert!(seed_sel.is_seed_tracks_only());
    assert!(!filtered_sel.requires_all_seed_tracks());
    assert!(!filtered_sel.is_seed_tracks_only());
    Ok(())
}

#[test]
fn verify_check_closed_sets_round_trip_and_classify_bijectively() -> Result<(), String> {
    for &top in super::TopLevelVerifyCheck::members() {
        assert_eq!(super::TopLevelVerifyCheck::parse(top.as_str()), Ok(top));
        let full = super::VerifyCheck::parse(top.as_str()).map_err(|e| e.to_string())?;
        assert_eq!(full.classify(), super::VerifyCheckKind::TopLevel(top));
    }
    assert!(super::TopLevelVerifyCheck::parse("check_unknown").is_err());

    for &ratchet in super::RatchetVerifyCheck::members() {
        assert_eq!(super::RatchetVerifyCheck::parse(ratchet.as_str()), Ok(ratchet));
        let full = super::VerifyCheck::parse(ratchet.as_str()).map_err(|e| e.to_string())?;
        assert_eq!(full.classify(), super::VerifyCheckKind::Ratchet(ratchet));
    }
    assert!(super::RatchetVerifyCheck::parse("check_unknown").is_err());

    let mut top_count = 0usize;
    let mut ratchet_count = 0usize;
    for &check in super::VerifyCheck::members() {
        assert_eq!(super::VerifyCheck::parse(check.as_str()), Ok(check));
        match check.classify() {
            super::VerifyCheckKind::TopLevel(top) => {
                assert_eq!(top.as_str(), check.as_str());
                top_count += 1;
            }
            super::VerifyCheckKind::Ratchet(ratchet) => {
                assert_eq!(ratchet.as_str(), check.as_str());
                ratchet_count += 1;
            }
        }
    }
    assert_eq!(top_count, super::TopLevelVerifyCheck::members().len());
    assert_eq!(ratchet_count, super::RatchetVerifyCheck::members().len());
    assert_eq!(top_count + ratchet_count, super::VerifyCheck::members().len());
    assert!(super::VerifyCheck::parse("no-such-check").is_err());
    Ok(())
}

#[test]
fn gate_timeout_secs_and_gate_kind_enforce_bounds_and_round_trip() -> Result<(), String> {
    use std::time::Duration;

    use super::{GateKind, GateTimeoutSecs, MAX_GATE_TIMEOUT_SECS, MIN_GATE_TIMEOUT_SECS};

    assert_eq!(GateTimeoutSecs::from_u16(0), None);
    assert_eq!(GateTimeoutSecs::from_u16(MAX_GATE_TIMEOUT_SECS + 1), None);
    let min_t = GateTimeoutSecs::from_u16(MIN_GATE_TIMEOUT_SECS).ok_or("min gate timeout")?;
    let max_t = GateTimeoutSecs::from_u16(MAX_GATE_TIMEOUT_SECS).ok_or("max gate timeout")?;
    assert_eq!(min_t.as_u16(), MIN_GATE_TIMEOUT_SECS);
    assert_eq!(min_t.as_millis(), 1_000);
    assert_eq!(min_t.as_duration(), Duration::from_secs(1));
    assert_eq!(min_t.as_inner().get(), MIN_GATE_TIMEOUT_SECS);
    assert_eq!(min_t.into_inner().get(), MIN_GATE_TIMEOUT_SECS);
    assert_eq!(GateTimeoutSecs::try_from(std::num::NonZeroU16::MIN), Ok(min_t));
    assert_eq!(format!("{min_t}"), "1");
    assert_eq!("60".parse::<GateTimeoutSecs>(), Ok(GateKind::Docs.timeout()));
    assert!("0".parse::<GateTimeoutSecs>().is_err());
    assert!("14401".parse::<GateTimeoutSecs>().is_err());
    assert_eq!(max_t.as_u16(), MAX_GATE_TIMEOUT_SECS);
    assert_eq!(max_t.as_millis(), u64::from(MAX_GATE_TIMEOUT_SECS) * 1_000);
    assert_eq!(max_t.as_duration(), Duration::from_secs(u64::from(MAX_GATE_TIMEOUT_SECS)));

    for &kind in GateKind::members() {
        assert_eq!(GateKind::parse(kind.as_str()), Ok(kind));
        let timeout = kind.timeout();
        assert!(timeout.as_u16() >= MIN_GATE_TIMEOUT_SECS);
        assert!(timeout.as_u16() <= MAX_GATE_TIMEOUT_SECS);
        assert_eq!(timeout.as_millis(), u64::from(timeout.as_u16()) * 1_000);
        assert_eq!(timeout.as_duration(), Duration::from_secs(u64::from(timeout.as_u16())));
    }
    assert_eq!(GateKind::FailFastHelper.timeout().as_u16(), super::FAIL_FAST_HELPER_TIMEOUT_SECS);
    assert_eq!(super::FAIL_FAST_HELPER_TIMEOUT_SECS, 30);
    assert_eq!(super::FAIL_FAST_HELPER_TIMEOUT_MS, 30_000);
    assert_eq!(super::WATCHER_TIMEOUT_MINUTES, 8);
    assert_eq!(super::WATCHER_COLD_BUILD_RESERVE_SECS, 180);
    assert_eq!(super::WATCHER_TIMEOUT_KILL_GRACE_SECS, 10);
    assert_eq!(super::LAYER3_AGGREGATE_BUDGET_SECS, 120);
    assert_eq!(super::LAYER3_AGGREGATE_BUDGET_MS, 120_000);
    assert!(GateKind::parse("no-such-gate").is_err());
    Ok(())
}

#[test]
fn pre_push_decision_allows_push_only_when_both_refs_match() {
    use super::{PrePushDecision, PrePushRefStatus, decide_pre_push};

    let statuses =
        [PrePushRefStatus::Matched, PrePushRefStatus::Changed, PrePushRefStatus::Missing];
    for base in statuses {
        for pr_head in statuses {
            let decision = decide_pre_push(base, pr_head);
            let expected = match (base, pr_head) {
                (PrePushRefStatus::Missing, _) => PrePushDecision::BaseMissing,
                (PrePushRefStatus::Changed, _) => PrePushDecision::BaseChanged,
                (PrePushRefStatus::Matched, PrePushRefStatus::Missing) => {
                    PrePushDecision::PrHeadMissing
                }
                (PrePushRefStatus::Matched, PrePushRefStatus::Changed) => {
                    PrePushDecision::PrHeadChanged
                }
                (PrePushRefStatus::Matched, PrePushRefStatus::Matched) => {
                    PrePushDecision::AllowPush
                }
            };
            assert_eq!(decision, expected);
            assert_eq!(
                decision == PrePushDecision::AllowPush,
                base == PrePushRefStatus::Matched && pr_head == PrePushRefStatus::Matched
            );
        }
    }
}

#[test]
fn repo_slug_enforces_strict_owner_and_repo_rules() -> Result<(), String> {
    use super::{InvalidRepoSlugError, RepoSlug};

    assert_eq!(
        format!("{InvalidRepoSlugError}"),
        "invalid GitHub repository slug (expected `owner/repo`)"
    );

    let slug = RepoSlug::try_new("  dkubb/symbiote-2026.dec_1  \n".to_owned())
        .map_err(|err| err.to_string())?;
    assert_eq!(slug.as_str(), "dkubb/symbiote-2026.dec_1");
    assert_eq!(format!("{slug}"), "dkubb/symbiote-2026.dec_1");
    assert_eq!("dkubb/symbiote-2026.dec_1".parse::<RepoSlug>(), Ok(slug.clone()));
    assert_eq!(slug.into_inner(), "dkubb/symbiote-2026.dec_1");

    let valid_dash_owner =
        RepoSlug::try_new("my-org-1/my_repo.rs".to_owned()).map_err(|err| err.to_string())?;
    assert_eq!(valid_dash_owner.as_str(), "my-org-1/my_repo.rs");

    for bad in [
        "",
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
        "owner/repo/extra",
        "owner/repo?per_page=1#",
        "owner/repo#frag",
        "owner/repo%2F",
        "owner/re po",
        "owner/repo\x07",
    ] {
        assert!(
            RepoSlug::try_new(bad.to_owned()).is_err(),
            "expected invalid RepoSlug `{bad}` to be rejected"
        );
    }
    Ok(())
}

#[test]
fn fail_fast_helper_check_and_check_run_decisions_fail_closed() {
    use super::{
        CheckRunOutcomeClass, CheckRunRole, FailFastHelperCheck, WorkflowDispatchSkippedCheck,
        classify_check_run_outcome, classify_check_run_role,
    };

    assert_eq!(FailFastHelperCheck::members().len(), 3);
    for &helper in FailFastHelperCheck::members() {
        assert_eq!(FailFastHelperCheck::parse(helper.as_str()), Ok(helper));
        assert_eq!(classify_check_run_role(helper.as_str()), CheckRunRole::FailFastHelper);
    }
    assert!(FailFastHelperCheck::parse("CI Gate").is_err());

    assert_eq!(WorkflowDispatchSkippedCheck::members().len(), 1);
    for &skipped in WorkflowDispatchSkippedCheck::members() {
        assert_eq!(WorkflowDispatchSkippedCheck::parse(skipped.as_str()), Ok(skipped));
        assert_eq!(classify_check_run_role(skipped.as_str()), CheckRunRole::PullRequestOnlyGate);
    }
    assert!(WorkflowDispatchSkippedCheck::parse("CI Gate").is_err());
    assert_eq!(classify_check_run_role("CI Gate"), CheckRunRole::VerificationGate);

    assert_eq!(
        classify_check_run_outcome("IN_PROGRESS", ""),
        CheckRunOutcomeClass::OtherNonPassing
    );
    assert_eq!(
        classify_check_run_outcome("COMPLETED", "SUCCESS"),
        CheckRunOutcomeClass::CompletedSuccess
    );
    assert_eq!(
        classify_check_run_outcome("completed", "skipped"),
        CheckRunOutcomeClass::CompletedSkipped
    );
    assert_eq!(
        classify_check_run_outcome("completed", "cancelled"),
        CheckRunOutcomeClass::CompletedCancelled
    );
    assert_eq!(
        classify_check_run_outcome("completed", "failure"),
        CheckRunOutcomeClass::OtherNonPassing
    );
}

#[test]
fn check_run_head_and_ancestor_truth_tables_fail_closed() {
    use super::{
        AncestorCheckRunDecision, CheckRunOutcomeClass, CheckRunRole, HeadCheckRunDecision,
        HeadCheckScope, decide_ancestor_check_run, decide_head_check_run,
    };

    let outcomes = [
        CheckRunOutcomeClass::CompletedSuccess,
        CheckRunOutcomeClass::CompletedSkipped,
        CheckRunOutcomeClass::CompletedCancelled,
        CheckRunOutcomeClass::OtherNonPassing,
    ];
    let roles = [
        CheckRunRole::VerificationGate,
        CheckRunRole::PullRequestOnlyGate,
        CheckRunRole::FailFastHelper,
    ];
    let scopes = [HeadCheckScope::PullRequestHead, HeadCheckScope::WorkflowDispatchWhatIf];

    for outcome in outcomes {
        for role in roles {
            for scope in scopes {
                for is_required in [false, true] {
                    for has_same_name_passing in [false, true] {
                        let decision = decide_head_check_run(
                            outcome,
                            role,
                            scope,
                            is_required,
                            has_same_name_passing,
                        );
                        let expected = match (outcome, role) {
                            (
                                CheckRunOutcomeClass::CompletedSuccess,
                                CheckRunRole::FailFastHelper,
                            ) => {
                                if is_required {
                                    HeadCheckRunDecision::Reject
                                } else {
                                    HeadCheckRunDecision::Ignore
                                }
                            }
                            (CheckRunOutcomeClass::CompletedSuccess, _) => {
                                HeadCheckRunDecision::Pass
                            }
                            (
                                CheckRunOutcomeClass::CompletedSkipped,
                                CheckRunRole::FailFastHelper,
                            ) if !is_required => HeadCheckRunDecision::Ignore,
                            (
                                CheckRunOutcomeClass::CompletedSkipped,
                                CheckRunRole::PullRequestOnlyGate,
                            ) if has_same_name_passing
                                || (scope == HeadCheckScope::WorkflowDispatchWhatIf
                                    && !is_required) =>
                            {
                                HeadCheckRunDecision::Ignore
                            }
                            _ => HeadCheckRunDecision::Reject,
                        };
                        assert_eq!(decision, expected);
                    }
                }
            }
            let accepted = outcome == CheckRunOutcomeClass::CompletedSuccess
                || (outcome == CheckRunOutcomeClass::CompletedSkipped
                    && role != CheckRunRole::VerificationGate);
            let decision = decide_ancestor_check_run(outcome, role);
            assert_eq!(decision == AncestorCheckRunDecision::Accept, accepted);
        }
    }
}

#[test]
fn try_reparent_verus_decision_models_and_bisect_window_hold_invariants() {
    assert_eq!(WhatIfCiState::parse("pending"), Ok(WhatIfCiState::Pending));
    assert_eq!(WhatIfCiState::Pending.as_str(), "pending");

    for verdict in [
        WhatIfVerdictKind::Empty,
        WhatIfVerdictKind::Pending,
        WhatIfVerdictKind::Passed,
        WhatIfVerdictKind::Failed,
    ] {
        let push_expected = match verdict {
            WhatIfVerdictKind::Passed => PushAction::AcceptPassed,
            WhatIfVerdictKind::Pending => PushAction::PreservePending,
            WhatIfVerdictKind::Empty | WhatIfVerdictKind::Failed => PushAction::DispatchWorkflow,
        };
        assert_eq!(decide_push_what_if_action(verdict), push_expected);
        let collapse_expected = match verdict {
            WhatIfVerdictKind::Passed => CollapseAction::AcceptPassed,
            WhatIfVerdictKind::Pending => CollapseAction::WaitOnPending,
            WhatIfVerdictKind::Empty => CollapseAction::RequirePriorDispatch,
            WhatIfVerdictKind::Failed => CollapseAction::DeleteProbeAndFail,
        };
        assert_eq!(decide_collapse_action(verdict), collapse_expected);
    }
    for pending in [0usize, 1] {
        for failed in [0usize, 1] {
            for missing in [0usize, 1] {
                for passed in [0usize, 1] {
                    let expected = if pending > 0 {
                        CheckEvidence::AnyPending
                    } else if failed > 0 {
                        CheckEvidence::AnyFailed
                    } else if missing > 0 {
                        CheckEvidence::MissingRequired
                    } else if passed > 0 {
                        CheckEvidence::CompletePassing
                    } else {
                        CheckEvidence::NoneObserved
                    };
                    assert_eq!(classify_check_evidence(pending, failed, missing, passed), expected);
                }
            }
        }
    }

    for (rel, expected) in [
        (ParentTipRelation::LocalOnly, ParentTipChoice::UseLocal),
        (ParentTipRelation::Equal, ParentTipChoice::UseLocal),
        (ParentTipRelation::LocalAhead, ParentTipChoice::UseLocal),
        (ParentTipRelation::RemoteOnly, ParentTipChoice::UseRemote),
        (ParentTipRelation::RemoteAhead, ParentTipChoice::UseRemote),
        (ParentTipRelation::Diverged, ParentTipChoice::RejectDiverged),
    ] {
        assert_eq!(resolve_parent_tip(rel), expected);
    }

    for latest in [None, Some(10), Some(20)] {
        for run_sid in [None, Some(10), Some(20), Some(30)] {
            for is_wd in [false, true] {
                let got = classify_suite_attempt(latest, run_sid, is_wd);
                let expected = match (latest, run_sid) {
                    (Some(l), Some(s)) if s == l => AttemptInclusion::LatestAttempt,
                    (Some(l), Some(s)) if is_wd && s < l => AttemptInclusion::SupersededAttempt,
                    _ => AttemptInclusion::UnrelatedSuite,
                };
                assert_eq!(got, expected);
            }
        }
    }
    {
        use {AttemptProgress as Ap, CheckEvidence as Ce, WhatIfVerdictKind as Wv};
        for p in [Ap::NoDispatch, Ap::InProgress, Ap::CompletedSuccess, Ap::CompletedFailed] {
            for e in [
                Ce::NoneObserved,
                Ce::AnyPending,
                Ce::AnyFailed,
                Ce::MissingRequired,
                Ce::CompletePassing,
            ] {
                let expected = match (p, e) {
                    (Ap::NoDispatch, _) => Wv::Empty,
                    (Ap::InProgress, _)
                    | (
                        Ap::CompletedSuccess,
                        Ce::AnyPending | Ce::MissingRequired | Ce::NoneObserved,
                    ) => Wv::Pending,
                    (Ap::CompletedFailed, _) | (Ap::CompletedSuccess, Ce::AnyFailed) => Wv::Failed,
                    (Ap::CompletedSuccess, Ce::CompletePassing) => Wv::Passed,
                };
                assert_eq!(summarize_attempt_verdict(p, e), expected);
            }
        }
    }

    for (kind, expected) in [
        (CollapseFailureKind::CandidateRejected, ProbeDisposition::DeleteWithLease),
        (CollapseFailureKind::BranchMoved, ProbeDisposition::PreserveProbe),
        (CollapseFailureKind::Infrastructure, ProbeDisposition::PreserveProbe),
    ] {
        assert_eq!(decide_probe_disposition(kind), expected);
    }
}

#[test]
fn bisect_window_and_gate_exit_verus_models_hold_invariants() {
    assert_eq!(GATE_REJECTED_EXIT_CODE, 3);
    assert_eq!(classify_gate_exit(Some(0)), GateExit::Passed);
    assert_eq!(classify_gate_exit(Some(i32::from(GATE_REJECTED_EXIT_CODE))), GateExit::Rejected);
    for infra in [None, Some(1), Some(2), Some(101), Some(127), Some(-1)] {
        assert_eq!(classify_gate_exit(infra), GateExit::Infrastructure);
    }
    for confirmed in [false, true] {
        assert_eq!(classify_replay_exit(Some(0), confirmed), ReplayExit::Applied);
        assert_eq!(classify_replay_exit(None, confirmed), ReplayExit::Infrastructure);
        assert_eq!(classify_replay_exit(Some(128), confirmed), ReplayExit::Infrastructure);
        assert_eq!(classify_replay_exit(Some(2), confirmed), ReplayExit::Infrastructure);
    }
    assert_eq!(classify_replay_exit(Some(1), true), ReplayExit::Conflict);
    assert_eq!(classify_replay_exit(Some(1), false), ReplayExit::Infrastructure);

    for len in 0usize..=6 {
        for threshold in 0usize..=len {
            let mut w = BisectWindow::new(len);
            while let Some(mid) = w.next_mid() {
                let outcome = if mid >= threshold {
                    BisectProbeOutcome::Passed
                } else {
                    BisectProbeOutcome::Failed
                };
                w = w.step(outcome);
            }
            let expected = if threshold < len { Some(threshold) } else { None };
            assert_eq!(w.best(), expected);
        }
    }
}

#[test]
fn pr_namespace_domain_types_and_decisions_validate_and_round_trip() -> Result<(), String> {
    use super::{
        BranchVerb, ConventionalCommitType, GitHubLogin, InvalidBranchSegmentError,
        InvalidGitHubLoginError, InvalidPrSectionControlCharError, InvalidPrTitleScopeError,
        PrAssignee, PrHygieneViolationKind, PrSubcommand, PrTitleVerb,
    };

    for &sub in PrSubcommand::members() {
        assert_eq!(PrSubcommand::parse(sub.as_str()), Ok(sub));
    }
    assert!(PrSubcommand::parse("close").is_err());

    for &ty in ConventionalCommitType::members() {
        assert_eq!(ConventionalCommitType::parse(ty.as_str()), Ok(ty));
    }
    assert!(ConventionalCommitType::parse("unknown").is_err());

    for &verb in PrTitleVerb::members() {
        assert_eq!(PrTitleVerb::parse(verb.as_str()), Ok(verb));
    }
    assert!(PrTitleVerb::parse("documenting").is_err());

    for &kind in PrHygieneViolationKind::members() {
        assert_eq!(PrHygieneViolationKind::parse(kind.as_str()), Ok(kind));
    }
    assert!(PrHygieneViolationKind::parse("other").is_err());

    for &bv in BranchVerb::members() {
        assert_eq!(BranchVerb::parse(bv.as_str()), Ok(bv));
    }
    assert!(BranchVerb::parse("update").is_err());

    assert_eq!(
        InvalidGitHubLoginError.to_string(),
        "GitHub login must not start or end with `-` or contain `--`"
    );
    assert_eq!(
        InvalidPrTitleScopeError.to_string(),
        "PR title scope must use lowercase ASCII `[a-z0-9_/-]`, start and end with `[a-z0-9]`, and avoid `//`"
    );
    assert_eq!(
        InvalidBranchSegmentError.to_string(),
        "branch segment must use lowercase ASCII `[a-z0-9-]`, start and end with `[a-z0-9]`, and avoid `--`"
    );
    assert_eq!(
        InvalidPrSectionControlCharError.to_string(),
        "PR section text must not contain NUL or control characters other than LF/TAB"
    );

    assert_eq!(PrAssignee::default(), PrAssignee::SelfAssignee);
    assert_eq!(PrAssignee::default().as_str(), "@me");
    assert_eq!(PrAssignee::default().to_string(), "@me");
    assert_eq!(PrAssignee::parse(" @me ")?, PrAssignee::SelfAssignee);
    let user = PrAssignee::parse("dkubb")?;
    assert_eq!(user.as_str(), "dkubb");
    assert_eq!(user.to_string(), "dkubb");
    let octo = GitHubLogin::try_new("octo-cat".to_owned())?;
    assert_eq!(octo.to_string(), "octo-cat");
    for bad in ["", "-bad", "bad-", "bad--user", "bad_user", &"a".repeat(40)] {
        assert!(PrAssignee::parse(bad).is_err(), "expected invalid assignee `{bad}`");
    }
    assert!(!super::is_valid_github_login_bytes(b""));
    assert!(!super::is_valid_pr_title_scope_bytes(b""));
    assert!(!super::is_valid_pr_title_scope_bytes(b"a_"));
    assert!(!super::is_valid_branch_segment_bytes(b""));
    assert!(!super::is_valid_pr_title_summary_parts(3, b""));
    assert!(!super::is_valid_pr_title_summary_parts(121, b"ok"));
    assert!(!super::is_valid_pr_title_summary_parts(3, &[b'a'; 121]));
    assert!(!super::is_valid_pr_title_summary_parts(3, &[b'a'; 117]));
    assert!(super::is_valid_pr_title_summary_parts(3, &[b'a'; 116]));
    assert!(!super::is_clean_pr_section_bytes(b"a\x7fb"));
    assert!(!super::is_clean_pr_section_bytes("a\u{0085}b".as_bytes()));
    assert!(super::is_clean_pr_section_bytes("a\u{00a1}b\n\t".as_bytes()));
    Ok(())
}

#[test]
fn pr_title_and_repo_branch_domains_enforce_strict_syntax() -> Result<(), String> {
    use super::{
        BranchOwner, BranchSlug, BranchVerb, ConventionalCommitType, PrTitle, PrTitleScope,
        PrTitleSummary, PrTitleVerb, RepoBranchName,
    };

    let title = PrTitle::parse("feat(xtask/pr): add pr create and edit")?;
    assert_eq!(title.commit_type(), ConventionalCommitType::Feat);
    assert_eq!(title.scope().as_str(), "xtask/pr");
    assert_eq!(title.verb(), PrTitleVerb::Add);
    assert_eq!(title.summary().verb(), PrTitleVerb::Add);
    assert_eq!(title.summary().rest().as_str(), "pr create and edit");
    assert_eq!(title.summary().to_string(), "add pr create and edit");
    assert_eq!(title.to_string(), "feat(xtask/pr): add pr create and edit");
    for bad in [
        "no separator",
        "feat: missing scope",
        "feat(xtask: unclosed scope",
        "unknown(xtask): add valid summary",
        "feat(XTASK): add uppercase scope",
        "feat(-xtask): add leading dash scope",
        "feat(xtask-): add trailing dash scope",
        "feat(a//b): add double slash scope",
        "feat(): add empty scope",
        "feat(xtask):  add two spaces",
        "feat(xtask): Add uppercase start",
        "feat(xtask): add trailing period.",
        "feat(xtask): add",
        "feat(xtask): add \u{00a0}",
        "feat(xtask): add \x07bell",
        "feat(xtask): add  double space after verb",
        "feat(xtask): ",
    ] {
        assert!(PrTitle::parse(bad).is_err(), "expected invalid PR title `{bad}`");
    }
    assert_eq!(PrTitleScope::try_new("xtask_1".to_owned())?.to_string(), "xtask_1");
    assert!(PrTitleSummary::parse("fix parser").is_ok());
    assert!(PrTitleSummary::parse("").is_err());
    assert!(PrTitleSummary::parse(&format!("add {}", "a".repeat(120))).is_err());

    let branch = RepoBranchName::parse("dkubb/add/xtask-pr-namespace")?;
    assert_eq!(branch.owner().as_str(), "dkubb");
    assert_eq!(branch.verb(), BranchVerb::Add);
    assert_eq!(branch.slug().as_str(), "xtask-pr-namespace");
    assert_eq!(branch.to_string(), "dkubb/add/xtask-pr-namespace");
    assert_eq!(BranchOwner::try_new("a1".to_owned())?.to_string(), "a1");
    assert_eq!(BranchSlug::try_new("a-b".to_owned())?.to_string(), "a-b");
    for bad in [
        "main",
        "dkubb/add",
        "dkubb/add/a/b",
        "Dkubb/add/slug",
        "-dkubb/add/slug",
        "dkubb-/add/slug",
        "dk--ubb/add/slug",
        "dkubb/update/slug",
        "dkubb/add/Bad-Slug",
        "dkubb/add/-slug",
        "dkubb/add/slug-",
        "dkubb/add/a--b",
        "dkubb/add/slug.lock",
    ] {
        assert!(RepoBranchName::parse(bad).is_err(), "expected invalid branch `{bad}`");
    }
    Ok(())
}

#[test]
fn pr_namespace_sections_and_review_thread_pagination_state_hold_invariants() -> Result<(), String>
{
    use super::{PrBodySections, PrCliFlag, PrExecutionMode, PrSectionContent, RepoSlug};

    let slug = RepoSlug::try_new("dkubb/symbiote".to_owned()).map_err(|e| e.to_string())?;
    assert_eq!(slug.owner(), "dkubb");
    assert_eq!(slug.repo(), "symbiote");

    for &flag in PrCliFlag::members() {
        assert_eq!(PrCliFlag::parse(flag.as_str()), Ok(flag));
    }
    for &mode in PrExecutionMode::members() {
        assert_eq!(PrExecutionMode::parse(mode.as_str()), Ok(mode));
    }

    let intent = PrSectionContent::parse_multiline("Line one.\r\n\tLine two.")?;
    assert_eq!(intent.as_str(), "Line one.\n\tLine two.");
    let design = PrSectionContent::parse_multiline("Keep parsing pure.")?;
    let deps = PrSectionContent::parse_multiline("- [x] #314")?;
    let acc = PrSectionContent::parse_multiline("- [ ] Run manual check.")?;
    let body =
        PrBodySections::new(intent.clone(), design.clone(), Some(deps.clone()), Some(acc.clone()));
    assert_eq!(body.intent(), &intent);
    assert_eq!(body.design(), &design);
    assert_eq!(body.dependencies(), Some(&deps));
    assert_eq!(body.acceptance(), Some(&acc));
    assert!(PrSectionContent::parse_multiline("   \n\t  ").is_err());
    assert!(PrSectionContent::parse_multiline("nul\0byte").is_err());
    assert!(PrSectionContent::parse_multiline("bell\x07char").is_err());
    Ok(())
}

#[test]
fn review_thread_pagination_state_enforces_complete_zero_unresolved_and_refusals() {
    use super::{
        ReviewThreadPageSummary, ReviewThreadPaginationState, ReviewThreadPaginationStep,
        ReviewThreadRefusal,
    };

    // Zero threads completes on page 1, and any subsequent step refuses as AlreadyTerminated.
    let (done, step) = ReviewThreadPaginationState::new().step(ReviewThreadPageSummary {
        total_count: 0,
        page_new_nodes: 0,
        page_unresolved_nodes: 0,
        has_next_page: false,
        next_cursor_valid: false,
    });
    assert_eq!(step, ReviewThreadPaginationStep::CompleteZeroUnresolved { total_count: 0 });
    let (_, after_done) = done.step(ReviewThreadPageSummary {
        total_count: 0,
        page_new_nodes: 0,
        page_unresolved_nodes: 0,
        has_next_page: false,
        next_cursor_valid: false,
    });
    assert_eq!(
        after_done,
        ReviewThreadPaginationStep::Refuse(ReviewThreadRefusal::AlreadyTerminated)
    );

    // InvalidPageCounts, TotalCountChanged, NodeCountExceedsTotal, InvalidOrRepeatedCursor,
    // ContradictoryContinuation (reached total and zero new nodes), IncompleteCount,
    // UnresolvedThreads, and PageLimitExceeded.
    let (refused_state, bad_counts) =
        ReviewThreadPaginationState::new().step(ReviewThreadPageSummary {
            total_count: 2,
            page_new_nodes: 1,
            page_unresolved_nodes: 2,
            has_next_page: false,
            next_cursor_valid: false,
        });
    assert_eq!(
        bad_counts,
        ReviewThreadPaginationStep::Refuse(ReviewThreadRefusal::InvalidPageCounts)
    );
    let (_, after_refused) = refused_state.step(ReviewThreadPageSummary {
        total_count: 0,
        page_new_nodes: 0,
        page_unresolved_nodes: 0,
        has_next_page: false,
        next_cursor_valid: false,
    });
    assert_eq!(
        after_refused,
        ReviewThreadPaginationStep::Refuse(ReviewThreadRefusal::AlreadyTerminated)
    );

    let (p1, cont) = ReviewThreadPaginationState::new().step(ReviewThreadPageSummary {
        total_count: 2,
        page_new_nodes: 1,
        page_unresolved_nodes: 0,
        has_next_page: true,
        next_cursor_valid: true,
    });
    assert_eq!(cont, ReviewThreadPaginationStep::Continue);
    let (_, drift) = p1.step(ReviewThreadPageSummary {
        total_count: 3,
        page_new_nodes: 1,
        page_unresolved_nodes: 0,
        has_next_page: false,
        next_cursor_valid: false,
    });
    assert_eq!(
        drift,
        ReviewThreadPaginationStep::Refuse(ReviewThreadRefusal::TotalCountChanged {
            previous: 2,
            current: 3
        })
    );
    let (_, exceeds) = p1.step(ReviewThreadPageSummary {
        total_count: 2,
        page_new_nodes: 2,
        page_unresolved_nodes: 0,
        has_next_page: false,
        next_cursor_valid: false,
    });
    assert_eq!(
        exceeds,
        ReviewThreadPaginationStep::Refuse(ReviewThreadRefusal::NodeCountExceedsTotal {
            observed_before: 1,
            page_new_nodes: 2,
            total_count: 2
        })
    );
    let (_, bad_cur) = p1.step(ReviewThreadPageSummary {
        total_count: 2,
        page_new_nodes: 0,
        page_unresolved_nodes: 0,
        has_next_page: true,
        next_cursor_valid: false,
    });
    assert_eq!(
        bad_cur,
        ReviewThreadPaginationStep::Refuse(ReviewThreadRefusal::InvalidOrRepeatedCursor)
    );
}

#[test]
fn review_thread_pagination_state_enforces_continuation_count_unresolved_and_page_cap()
-> Result<(), String> {
    use std::num::NonZeroUsize;

    use super::{
        MAX_REVIEW_THREAD_PAGES, ReviewThreadPageSummary, ReviewThreadPaginationState,
        ReviewThreadPaginationStep, ReviewThreadRefusal,
    };

    let (p1, cont) = ReviewThreadPaginationState::new().step(ReviewThreadPageSummary {
        total_count: 2,
        page_new_nodes: 1,
        page_unresolved_nodes: 0,
        has_next_page: true,
        next_cursor_valid: true,
    });
    assert_eq!(cont, ReviewThreadPaginationStep::Continue);
    let (_, contra_full) = p1.step(ReviewThreadPageSummary {
        total_count: 2,
        page_new_nodes: 1,
        page_unresolved_nodes: 0,
        has_next_page: true,
        next_cursor_valid: true,
    });
    assert_eq!(
        contra_full,
        ReviewThreadPaginationStep::Refuse(ReviewThreadRefusal::ContradictoryContinuation {
            observed: 2,
            total_count: 2
        })
    );
    let (_, contra_empty) = p1.step(ReviewThreadPageSummary {
        total_count: 2,
        page_new_nodes: 0,
        page_unresolved_nodes: 0,
        has_next_page: true,
        next_cursor_valid: true,
    });
    assert_eq!(
        contra_empty,
        ReviewThreadPaginationStep::Refuse(ReviewThreadRefusal::ContradictoryContinuation {
            observed: 1,
            total_count: 2
        })
    );
    let (_, incomplete) = p1.step(ReviewThreadPageSummary {
        total_count: 2,
        page_new_nodes: 0,
        page_unresolved_nodes: 0,
        has_next_page: false,
        next_cursor_valid: false,
    });
    assert_eq!(
        incomplete,
        ReviewThreadPaginationStep::Refuse(ReviewThreadRefusal::IncompleteCount {
            observed: 1,
            total_count: 2
        })
    );
    let (_, unresolved) = p1.step(ReviewThreadPageSummary {
        total_count: 2,
        page_new_nodes: 1,
        page_unresolved_nodes: 1,
        has_next_page: false,
        next_cursor_valid: false,
    });
    assert_eq!(
        unresolved,
        ReviewThreadPaginationStep::Refuse(ReviewThreadRefusal::UnresolvedThreads {
            unresolved_count: NonZeroUsize::new(1).ok_or("nz 1")?,
        })
    );

    let mut capped = ReviewThreadPaginationState::new();
    for page_idx in 1..=MAX_REVIEW_THREAD_PAGES {
        let (next, step_out) = capped.step(ReviewThreadPageSummary {
            total_count: MAX_REVIEW_THREAD_PAGES + 10,
            page_new_nodes: 1,
            page_unresolved_nodes: 0,
            has_next_page: true,
            next_cursor_valid: true,
        });
        capped = next;
        if page_idx < MAX_REVIEW_THREAD_PAGES {
            assert_eq!(step_out, ReviewThreadPaginationStep::Continue);
        } else {
            assert_eq!(
                step_out,
                ReviewThreadPaginationStep::Refuse(ReviewThreadRefusal::PageLimitExceeded)
            );
        }
    }
    Ok(())
}

#[test]
fn review_thread_pagination_state_preserves_page_1_unresolved_across_continue() -> Result<(), String>
{
    use std::num::NonZeroUsize;

    use super::{
        ReviewThreadPageSummary, ReviewThreadPaginationState, ReviewThreadPaginationStep,
        ReviewThreadRefusal,
    };

    let (u1, u1_step) = ReviewThreadPaginationState::new().step(ReviewThreadPageSummary {
        total_count: 2,
        page_new_nodes: 1,
        page_unresolved_nodes: 1,
        has_next_page: true,
        next_cursor_valid: true,
    });
    assert_eq!(u1_step, ReviewThreadPaginationStep::Continue);
    let (_, u2_step) = u1.step(ReviewThreadPageSummary {
        total_count: 2,
        page_new_nodes: 1,
        page_unresolved_nodes: 0,
        has_next_page: false,
        next_cursor_valid: false,
    });
    assert_eq!(
        u2_step,
        ReviewThreadPaginationStep::Refuse(ReviewThreadRefusal::UnresolvedThreads {
            unresolved_count: NonZeroUsize::new(1).ok_or("nz 1")?,
        })
    );
    Ok(())
}

#[test]
fn pr_domain_parity_host_qualification_imperative_title_and_body_cap_hold() -> Result<(), String> {
    let commit_verbs: Vec<String> = super::AtomicCommitVerb::members()
        .iter()
        .map(|v| v.as_str().to_ascii_lowercase())
        .collect();
    let branch_verbs: Vec<String> =
        super::BranchVerb::members().iter().map(|v| v.as_str().to_owned()).collect();
    assert_eq!(branch_verbs, commit_verbs);
    let slug = super::RepoSlug::try_new("dkubb/symbiote".to_owned()).map_err(|e| e.to_string())?;
    assert_eq!(slug.github_host_qualified(), "github.com/dkubb/symbiote");
    for bad in [
        "fix(xtask): the merge queue",
        "feat(xtask): added pr namespace",
        "feat(xtask): added: pr namespace",
        "feat(xtask): adds pr namespace",
        "docs(xtask): documenting pull request workflow",
        "fix(xtask): rebased the queue",
    ] {
        assert!(super::PrTitle::parse(bad).is_err(), "expected non-imperative rejection `{bad}`");
    }
    let section = super::PrSectionContent::parse_multiline("Intent line.")?;
    assert_eq!(section.to_string(), "Intent line.");
    assert!(super::PrSectionContent::parse_multiline("a\u{00a0}b").is_ok());
    assert!(super::PrSectionContent::parse_multiline("\u{00a0}\u{2003}").is_err());
    assert!(super::BranchOwner::try_new(String::new()).is_err());
    assert!(super::BranchSlug::try_new(String::new()).is_err());
    assert!(super::PrTitleScope::try_new("aBc".to_owned()).is_err());
    assert!(!super::is_valid_pr_title_scope_bytes(b"{"));
    assert!(!super::is_valid_pr_title_scope_bytes(b"a{"));
    assert!(super::is_clean_pr_section_bytes(&[0xc2, b'a']));
    let max_body = super::PrBodyText::try_new("a".repeat(65_536))?;
    assert_eq!(max_body.to_string().len(), 65_536);
    assert!(super::PrBodyText::try_new("a".repeat(65_537)).is_err());
    assert!(super::PrBodyText::try_new("a\0b".to_owned()).is_err());

    let (p1, cont) =
        super::ReviewThreadPaginationState::new().step(super::ReviewThreadPageSummary {
            total_count: 3,
            page_new_nodes: 1,
            page_unresolved_nodes: 0,
            has_next_page: true,
            next_cursor_valid: true,
        });
    assert_eq!(cont, super::ReviewThreadPaginationStep::Continue);
    let (_, drift_cont) = p1.step(super::ReviewThreadPageSummary {
        total_count: 4,
        page_new_nodes: 1,
        page_unresolved_nodes: 0,
        has_next_page: true,
        next_cursor_valid: true,
    });
    assert_eq!(
        drift_cont,
        super::ReviewThreadPaginationStep::Refuse(super::ReviewThreadRefusal::TotalCountChanged {
            previous: 3,
            current: 4,
        })
    );
    Ok(())
}
