use std::ffi::{OsStr, OsString};

use super::test_support::{
    build_command_specs, build_xtask_command_specs, evaluate_gate, evaluate_gate_with_floor,
    evaluate_gate_with_floor_and_slack, format_report, format_report_with_floor,
    parse_llvm_cov_totals,
};
use super::{
    AxisCounts, CoverageAxis, CoverageConfig, CoverageFloor, CoverageMode, CoverageSlackCap,
    CoverageSuite, CoverageSuiteSelection, CoverageToolchain, CoverageTotals,
    DEFAULT_COVERAGE_TOOLCHAIN, PROPTEST_RNG_SEED_ENV, WORKSPACE_COVERAGE_FLOOR,
    WORKSPACE_COVERAGE_SLACK_CAP, XTASK_COVERAGE_FLOOR, XTASK_COVERAGE_SLACK_CAP,
    decode_report_stdout, parse_args, resolve_coverage_toolchain, resolve_coverage_toolchain_with,
    run,
};

fn sample_json(
    regions: (u64, u64, u64),
    functions: (u64, u64),
    lines: (u64, u64),
    branches: (u64, u64, u64),
) -> String {
    format!(
        r#"{{
                "data": [{{
                    "files": [{{
                        "filename": "crates/demo/src/\"totals\".rs",
                        "summary": {{
                            "regions": {{"count": {}, "covered": {}, "notcovered": {}, "percent": 100.0}},
                            "functions": {{"count": {}, "covered": {}, "percent": 100.0}},
                            "lines": {{"count": {}, "covered": {}, "percent": 100.0}},
                            "branches": {{"count": {}, "covered": {}, "notcovered": {}, "percent": 0.0}}
                        }}
                    }}],
                    "totals": {{
                        "regions": {{"count": {}, "covered": {}, "notcovered": {}, "percent": 100.0}},
                        "functions": {{"count": {}, "covered": {}, "percent": 100.0}},
                        "lines": {{"count": {}, "covered": {}, "percent": 100.0}},
                        "branches": {{"count": {}, "covered": {}, "notcovered": {}, "percent": 0.0}}
                    }}
                }}],
                "type": "llvm.coverage.json.export",
                "version": "3.1.0"
            }}"#,
        regions.0,
        regions.1,
        regions.2,
        functions.0,
        functions.1,
        lines.0,
        lines.1,
        branches.0,
        branches.1,
        branches.2,
        regions.0,
        regions.1,
        regions.2,
        functions.0,
        functions.1,
        lines.0,
        lines.1,
        branches.0,
        branches.1,
        branches.2,
    )
}

#[test]
fn parses_mode_and_suite_flags_and_rejects_duplicates_or_unknown_flags() {
    assert_eq!(
        parse_args(&[]),
        Ok(CoverageConfig { mode: CoverageMode::Strict, suite: CoverageSuiteSelection::Combined })
    );
    assert_eq!(
        parse_args(&["--floor".to_owned()]),
        Ok(CoverageConfig { mode: CoverageMode::Floor, suite: CoverageSuiteSelection::Combined })
    );
    assert_eq!(
        parse_args(&["--report-only".to_owned()]),
        Ok(CoverageConfig {
            mode: CoverageMode::ReportOnly,
            suite: CoverageSuiteSelection::Combined,
        })
    );
    assert_eq!(
        parse_args(&["--allow-below".to_owned()]),
        Ok(CoverageConfig {
            mode: CoverageMode::ReportOnly,
            suite: CoverageSuiteSelection::Combined,
        })
    );
    assert_eq!(
        parse_args(&["--fixed".to_owned()]),
        Ok(CoverageConfig { mode: CoverageMode::Strict, suite: CoverageSuiteSelection::Fixed })
    );
    assert_eq!(
        parse_args(&["--property".to_owned(), "--report-only".to_owned()]),
        Ok(CoverageConfig {
            mode: CoverageMode::ReportOnly,
            suite: CoverageSuiteSelection::Property,
        })
    );
    assert_eq!(
        parse_args(&["--both".to_owned()]),
        Ok(CoverageConfig { mode: CoverageMode::Strict, suite: CoverageSuiteSelection::Both })
    );
    assert_eq!(
        parse_args(&["--floor".to_owned(), "--combined".to_owned()]),
        Ok(CoverageConfig { mode: CoverageMode::Floor, suite: CoverageSuiteSelection::Combined })
    );
    assert_eq!(
        parse_args(&["--suite".to_owned(), "fixed".to_owned()]),
        Ok(CoverageConfig { mode: CoverageMode::Strict, suite: CoverageSuiteSelection::Fixed })
    );
    assert_eq!(
        parse_args(&["--suite".to_owned(), "both".to_owned()]),
        Ok(CoverageConfig { mode: CoverageMode::Strict, suite: CoverageSuiteSelection::Both })
    );
    assert_eq!(
        parse_args(&["--suite=property".to_owned(), "--floor".to_owned()]),
        Ok(CoverageConfig { mode: CoverageMode::Floor, suite: CoverageSuiteSelection::Property })
    );
    assert_eq!(
        parse_args(&["--suite=both".to_owned(), "--report-only".to_owned()]),
        Ok(CoverageConfig { mode: CoverageMode::ReportOnly, suite: CoverageSuiteSelection::Both })
    );
    assert!(parse_args(&["--unknown".to_owned()]).is_err());
    assert!(parse_args(&["--floor".to_owned(), "--report-only".to_owned()]).is_err());
    assert!(parse_args(&["--report-only".to_owned(), "--floor".to_owned()]).is_err());
    assert!(parse_args(&["--fixed".to_owned(), "--property".to_owned()]).is_err());
    assert!(parse_args(&["--fixed".to_owned(), "--combined".to_owned()]).is_err());
    assert!(parse_args(&["--both".to_owned(), "--fixed".to_owned()]).is_err());
    assert!(parse_args(&["--both".to_owned(), "--both".to_owned()]).is_err());
    assert!(parse_args(&["--suite".to_owned()]).is_err());
    assert!(parse_args(&["--suite".to_owned(), "bogus".to_owned()]).is_err());
    assert!(parse_args(&["--suite=bogus".to_owned()]).is_err());
    assert!(parse_args(&["--suite=fixed".to_owned(), "--fixed".to_owned()]).is_err());
    assert!(parse_args(&["--fixed".to_owned(), "--suite".to_owned(), "fixed".to_owned()]).is_err());
    assert!(parse_args(&["--fixed".to_owned(), "--suite=fixed".to_owned()]).is_err());
}

#[test]
fn workspace_and_xtask_coverage_floors_pin_ratcheted_limits() {
    assert_eq!(WORKSPACE_COVERAGE_FLOOR.axis_limit(CoverageAxis::Regions), 0);
    assert_eq!(WORKSPACE_COVERAGE_FLOOR.axis_limit(CoverageAxis::Functions), 0);
    assert_eq!(WORKSPACE_COVERAGE_FLOOR.axis_limit(CoverageAxis::Lines), 0);
    assert_eq!(WORKSPACE_COVERAGE_FLOOR.axis_limit(CoverageAxis::Branches), 0);

    assert_eq!(XTASK_COVERAGE_FLOOR.axis_limit(CoverageAxis::Regions), 0);
    assert_eq!(XTASK_COVERAGE_FLOOR.axis_limit(CoverageAxis::Functions), 0);
    assert_eq!(XTASK_COVERAGE_FLOOR.axis_limit(CoverageAxis::Lines), 0);
    assert_eq!(XTASK_COVERAGE_FLOOR.axis_limit(CoverageAxis::Branches), 0);
}

#[test]
fn builds_standalone_xtask_coverage_command_specs_with_manifest_path() {
    let (clean, test_run, report) =
        build_xtask_command_specs(DEFAULT_COVERAGE_TOOLCHAIN, CoverageSuite::Combined, false);
    assert_eq!(
        clean.args,
        vec![
            OsString::from("llvm-cov"),
            OsString::from("clean"),
            OsString::from("--manifest-path"),
            OsString::from("xtask/Cargo.toml"),
        ]
    );
    assert_eq!(
        test_run.args,
        vec![
            OsString::from("llvm-cov"),
            OsString::from("nextest"),
            OsString::from("--manifest-path"),
            OsString::from("xtask/Cargo.toml"),
            OsString::from("--config-file"),
            OsString::from("xtask/.config/nextest.toml"),
            OsString::from("--all-targets"),
            OsString::from("--branch"),
            OsString::from("--no-report"),
        ]
    );
    assert_eq!(
        report.args,
        vec![
            OsString::from("llvm-cov"),
            OsString::from("report"),
            OsString::from("--manifest-path"),
            OsString::from("xtask/Cargo.toml"),
            OsString::from("--json"),
            OsString::from("--summary-only"),
        ]
    );

    let (_, fixed_test, _) =
        build_xtask_command_specs(DEFAULT_COVERAGE_TOOLCHAIN, CoverageSuite::Fixed, false);
    assert_eq!(
        fixed_test.args.last_chunk::<2>(),
        Some(&[OsString::from("-E"), OsString::from("not test(/(^|::)proptests::/)")])
    );
    assert!(!fixed_test.envs.iter().any(|(k, _)| k == PROPTEST_RNG_SEED_ENV));

    let (_, prop_test, _) =
        build_xtask_command_specs(DEFAULT_COVERAGE_TOOLCHAIN, CoverageSuite::Property, false);
    assert_eq!(
        prop_test.args.last_chunk::<2>(),
        Some(&[OsString::from("-E"), OsString::from("test(/(^|::)proptests::/)")])
    );
    assert!(prop_test.envs.iter().any(|(k, v)| k == PROPTEST_RNG_SEED_ENV && v == OsStr::new("0")));

    let (_, ext_fixed, _) =
        build_xtask_command_specs(DEFAULT_COVERAGE_TOOLCHAIN, CoverageSuite::Fixed, true);
    assert_eq!(
        ext_fixed.args.last_chunk::<2>(),
        Some(&[
            OsString::from("-E"),
            OsString::from("not (binary(=property) | test(/(^|::)proptests::/))"),
        ])
    );

    let (_, ext_prop, _) =
        build_xtask_command_specs(DEFAULT_COVERAGE_TOOLCHAIN, CoverageSuite::Property, true);
    assert_eq!(
        ext_prop.args.last_chunk::<2>(),
        Some(&[
            OsString::from("-E"),
            OsString::from("binary(=property) | test(/(^|::)proptests::/)")
        ])
    );
}

#[test]
fn resolves_default_pinned_nightly_toolchain_and_validates_overrides() {
    assert_eq!(
        resolve_coverage_toolchain(None).map(CoverageToolchain::into_inner),
        Ok(DEFAULT_COVERAGE_TOOLCHAIN.to_owned())
    );
    assert_eq!(
        resolve_coverage_toolchain(Some(OsStr::new("nightly-2026-11-01")))
            .map(CoverageToolchain::into_inner),
        Ok("nightly-2026-11-01".to_owned())
    );
    assert!(resolve_coverage_toolchain(Some(OsStr::new(""))).is_err());
    assert!(resolve_coverage_toolchain(Some(OsStr::new("   "))).is_err());
    assert!(resolve_coverage_toolchain(Some(OsStr::new("nightly bad"))).is_err());
    assert!(resolve_coverage_toolchain(Some(OsStr::new("nightly/evil"))).is_err());
    let bad_default = resolve_coverage_toolchain_with(None, "bad default");
    assert!(bad_default.as_ref().is_err_and(|msg| msg.contains("invalid default toolchain")));
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt as _;
        let invalid_utf8 = OsStr::from_bytes(b"nightly-\xff");
        let err = resolve_coverage_toolchain(Some(invalid_utf8));
        assert!(err.as_ref().is_err_and(|msg| msg.contains("UTF-8")));
    }
}

#[test]
fn builds_clean_test_and_stdout_json_report_command_specs_without_temp_files() {
    let (clean, test_run, report) =
        build_command_specs(DEFAULT_COVERAGE_TOOLCHAIN, CoverageSuite::Combined, false);

    assert_eq!(clean.program, OsString::from("cargo"));
    assert_eq!(
        clean.args,
        vec![OsString::from("llvm-cov"), OsString::from("clean"), OsString::from("--workspace"),]
    );
    assert_eq!(
        clean.envs,
        vec![(OsString::from("RUSTUP_TOOLCHAIN"), OsString::from(DEFAULT_COVERAGE_TOOLCHAIN),)]
    );

    assert_eq!(test_run.program, OsString::from("cargo"));
    assert_eq!(
        test_run.args,
        vec![
            OsString::from("llvm-cov"),
            OsString::from("nextest"),
            OsString::from("--workspace"),
            OsString::from("--all-targets"),
            OsString::from("--branch"),
            OsString::from("--no-report"),
        ]
    );
    assert_eq!(test_run.envs, clean.envs);

    let (_, fixed_run, _) =
        build_command_specs(DEFAULT_COVERAGE_TOOLCHAIN, CoverageSuite::Fixed, false);
    assert_eq!(
        fixed_run.args.last_chunk::<2>(),
        Some(&[OsString::from("-E"), OsString::from("not test(/(^|::)proptests::/)")])
    );
    assert_eq!(fixed_run.envs, clean.envs);

    let (_, prop_run, _) =
        build_command_specs(DEFAULT_COVERAGE_TOOLCHAIN, CoverageSuite::Property, false);
    assert_eq!(
        prop_run.args.last_chunk::<2>(),
        Some(&[OsString::from("-E"), OsString::from("test(/(^|::)proptests::/)")])
    );

    let (_, ext_fixed_run, _) =
        build_command_specs(DEFAULT_COVERAGE_TOOLCHAIN, CoverageSuite::Fixed, true);
    assert_eq!(
        ext_fixed_run.args.last_chunk::<2>(),
        Some(&[
            OsString::from("-E"),
            OsString::from("not (binary(=property) | test(/(^|::)proptests::/))"),
        ])
    );

    let (_, ext_prop_run, _) =
        build_command_specs(DEFAULT_COVERAGE_TOOLCHAIN, CoverageSuite::Property, true);
    assert_eq!(
        ext_prop_run.args.last_chunk::<2>(),
        Some(&[
            OsString::from("-E"),
            OsString::from("binary(=property) | test(/(^|::)proptests::/)")
        ])
    );
    assert!(prop_run.envs.iter().any(|(k, v)| k == PROPTEST_RNG_SEED_ENV && v == OsStr::new("0")));

    assert_eq!(report.program, OsString::from("cargo"));
    assert_eq!(
        report.args,
        vec![
            OsString::from("llvm-cov"),
            OsString::from("report"),
            OsString::from("--json"),
            OsString::from("--summary-only"),
        ]
    );
    assert!(!report.args.iter().any(|arg| arg == "--output-path"));
    assert_eq!(report.envs, clean.envs);
}

#[test]
fn decodes_utf8_stdout_json_and_rejects_invalid_utf8_bytes() {
    assert_eq!(decode_report_stdout(br#"{"data":[]}"#.to_vec()), Ok(r#"{"data":[]}"#.to_owned()));
    let err = decode_report_stdout(vec![0xff, 0xfe]);
    assert!(err.as_ref().is_err_and(|msg| msg.contains("non-UTF-8")));
}

#[test]
fn passes_strict_gate_when_all_four_axes_are_non_vacuous_and_have_zero_misses() -> Result<(), String>
{
    let nightly_full = sample_json((488, 488, 0), (58, 58), (286, 286), (42, 42, 0));
    let totals = parse_llvm_cov_totals(&nightly_full)?;
    assert_eq!(
        totals,
        CoverageTotals::new(
            AxisCounts::try_new(488, 488, 0).map_err(|e| e.to_string())?,
            AxisCounts::try_new(58, 58, 0).map_err(|e| e.to_string())?,
            AxisCounts::try_new(286, 286, 0).map_err(|e| e.to_string())?,
            AxisCounts::try_new(42, 42, 0).map_err(|e| e.to_string())?,
        )
    );
    assert_eq!(evaluate_gate(totals, CoverageMode::Strict), Ok(()));

    let toolchain = CoverageToolchain::try_new(DEFAULT_COVERAGE_TOOLCHAIN.to_owned())
        .map_err(|e| e.to_string())?;
    let rendered = format_report(totals, CoverageSuite::Combined, CoverageMode::Strict, &toolchain);
    assert!(rendered.contains("suite=combined"));
    assert!(rendered.contains("mode=strict"));
    assert!(rendered.contains(DEFAULT_COVERAGE_TOOLCHAIN));
    assert!(rendered.contains("100.00%"));
    assert!(rendered.contains("42"));
    assert!(!rendered.contains("vacuous"));
    Ok(())
}

#[test]
fn rejects_vacuous_zero_count_axes_loudly_in_both_strict_and_report_only_modes()
-> Result<(), String> {
    let cases = [
        ("regions", sample_json((0, 0, 0), (20, 20), (80, 80), (10, 10, 0))),
        ("functions", sample_json((100, 100, 0), (0, 0), (80, 80), (10, 10, 0))),
        ("lines", sample_json((100, 100, 0), (20, 20), (0, 0), (10, 10, 0))),
        ("branches", sample_json((100, 100, 0), (20, 20), (80, 80), (0, 0, 0))),
    ];
    let toolchain =
        CoverageToolchain::try_new("nightly-2026-12-09".to_owned()).map_err(|e| e.to_string())?;

    for (axis_name, payload) in cases {
        let totals = parse_llvm_cov_totals(&payload)?;
        for mode in [CoverageMode::Strict, CoverageMode::Floor, CoverageMode::ReportOnly] {
            let err = evaluate_gate(totals, mode);
            assert!(
                err.as_ref().is_err_and(|msg| msg.contains("vacuous")
                    && msg.contains(axis_name)
                    && msg.contains("0 instrumented")),
                "expected vacuous failure for {axis_name} in mode={mode:?}, got: {err:?}"
            );
        }
        let rendered =
            format_report(totals, CoverageSuite::Combined, CoverageMode::ReportOnly, &toolchain);
        assert!(rendered.contains("0.00% (vacuous)"));
    }
    Ok(())
}

#[test]
fn floor_gate_passes_at_and_below_floor_and_fails_when_any_axis_exceeds_by_one()
-> Result<(), String> {
    let floor = CoverageFloor::from_limits(10, 2, 8, 4);
    let toolchain = CoverageToolchain::try_new(DEFAULT_COVERAGE_TOOLCHAIN.to_owned())
        .map_err(|e| e.to_string())?;

    let exact_payload = sample_json((100, 90, 10), (20, 18), (80, 72), (40, 36, 4));
    let exact_totals = parse_llvm_cov_totals(&exact_payload)?;
    assert_eq!(evaluate_gate_with_floor(exact_totals, CoverageMode::Floor, floor), Ok(()));
    let exact_report = format_report_with_floor(
        exact_totals,
        CoverageSuite::Combined,
        CoverageMode::Floor,
        &toolchain,
        floor,
    );
    assert!(exact_report.contains("suite=combined"));
    assert!(exact_report.contains("mode=floor"));
    assert!(exact_report.contains("Floor"));
    assert!(exact_report.contains("<= 10"));
    assert!(exact_report.contains("<= 2"));
    assert!(exact_report.contains("<= 8"));
    assert!(exact_report.contains("<= 4"));
    assert!(!exact_report.contains("ratchet `WORKSPACE_COVERAGE_FLOOR`"));

    let below_payload = sample_json((100, 91, 9), (20, 19), (80, 72), (40, 37, 3));
    let below_totals = parse_llvm_cov_totals(&below_payload)?;
    assert_eq!(evaluate_gate_with_floor(below_totals, CoverageMode::Floor, floor), Ok(()));
    let below_report = format_report_with_floor(
        below_totals,
        CoverageSuite::Fixed,
        CoverageMode::Floor,
        &toolchain,
        floor,
    );
    assert!(below_report.contains("suite=fixed"));
    assert!(below_report.contains("ratchet `WORKSPACE_COVERAGE_FLOOR`"));
    assert!(below_report.contains("regions=9, functions=1, lines=8, branches=3"));

    let over_by_one_cases = [
        (
            "regions",
            "11 missed > floor 10",
            sample_json((100, 89, 11), (20, 18), (80, 72), (40, 36, 4)),
        ),
        (
            "functions",
            "3 missed > floor 2",
            sample_json((100, 90, 10), (20, 17), (80, 72), (40, 36, 4)),
        ),
        (
            "lines",
            "9 missed > floor 8",
            sample_json((100, 90, 10), (20, 18), (80, 71), (40, 36, 4)),
        ),
        (
            "branches",
            "5 missed > floor 4",
            sample_json((100, 90, 10), (20, 18), (80, 72), (40, 35, 5)),
        ),
    ];
    for (axis_name, expected_fragment, payload) in over_by_one_cases {
        let totals = parse_llvm_cov_totals(&payload)?;
        let err = evaluate_gate_with_floor(totals, CoverageMode::Floor, floor);
        assert!(
            err.as_ref().is_err_and(|msg| msg.contains(axis_name)
                && msg.contains(expected_fragment)
                && msg.contains("ratchet `WORKSPACE_COVERAGE_FLOOR`")),
            "expected floor failure for {axis_name} (`{expected_fragment}`), got: {err:?}"
        );
    }
    Ok(())
}

#[test]
fn floor_gate_rejects_excess_slack_and_accepts_current_platform_baselines() -> Result<(), String> {
    // Current macOS, Linux, and xtask baselines must all pass comfortably inside their slack caps.
    let macos_floor = CoverageFloor::from_limits(720, 29, 295, 62);
    let macos_baseline = parse_llvm_cov_totals(&sample_json(
        (36_000, 36_000 - 718, 718),
        (4_300, 4_300 - 27),
        (36_000, 36_000 - 292),
        (4_300, 4_300 - 60, 60),
    ))?;
    assert_eq!(
        evaluate_gate_with_floor_and_slack(
            macos_baseline,
            CoverageMode::Floor,
            macos_floor,
            WORKSPACE_COVERAGE_SLACK_CAP,
        ),
        Ok(())
    );

    let linux_floor = CoverageFloor::from_limits(760, 32, 320, 78);
    let linux_baseline = parse_llvm_cov_totals(&sample_json(
        (36_000, 36_000 - 758, 758),
        (4_300, 4_300 - 30),
        (36_000, 36_000 - 318),
        (4_300, 4_300 - 76, 76),
    ))?;
    assert_eq!(
        evaluate_gate_with_floor_and_slack(
            linux_baseline,
            CoverageMode::Floor,
            linux_floor,
            WORKSPACE_COVERAGE_SLACK_CAP,
        ),
        Ok(())
    );

    let xtask_baseline = parse_llvm_cov_totals(&sample_json(
        (16_000, 16_000, 0),
        (1_350, 1_350),
        (14_800, 14_800),
        (4_200, 4_200, 0),
    ))?;
    assert_eq!(
        evaluate_gate_with_floor_and_slack(
            xtask_baseline,
            CoverageMode::Floor,
            XTASK_COVERAGE_FLOOR,
            XTASK_COVERAGE_SLACK_CAP,
        ),
        Ok(())
    );

    // Dropping exactly `cap` below floor passes; dropping `cap + 1` on any axis fails.
    let floor = CoverageFloor::from_limits(100, 20, 80, 30);
    let cap = CoverageSlackCap::from_limits(15, 5, 15, 5);
    let exact_cap = parse_llvm_cov_totals(&sample_json(
        (500, 500 - 85, 85),
        (100, 100 - 15),
        (400, 400 - 65),
        (200, 200 - 25, 25),
    ))?;
    assert_eq!(
        evaluate_gate_with_floor_and_slack(exact_cap, CoverageMode::Floor, floor, cap),
        Ok(())
    );

    let excess_cases = [
        (
            "regions",
            "84 missed is 16 below floor 100 (max slack 15)",
            sample_json((500, 416, 84), (100, 85), (400, 335), (200, 175, 25)),
        ),
        (
            "functions",
            "14 missed is 6 below floor 20 (max slack 5)",
            sample_json((500, 415, 85), (100, 86), (400, 335), (200, 175, 25)),
        ),
        (
            "lines",
            "64 missed is 16 below floor 80 (max slack 15)",
            sample_json((500, 415, 85), (100, 85), (400, 336), (200, 175, 25)),
        ),
        (
            "branches",
            "24 missed is 6 below floor 30 (max slack 5)",
            sample_json((500, 415, 85), (100, 85), (400, 335), (200, 176, 24)),
        ),
    ];
    for (axis_name, expected_fragment, payload) in excess_cases {
        let totals = parse_llvm_cov_totals(&payload)?;
        let err = evaluate_gate_with_floor_and_slack(totals, CoverageMode::Floor, floor, cap);
        assert!(
            err.as_ref().is_err_and(|msg| msg.contains("slack cap exceeded")
                && msg.contains("tighten `WORKSPACE_COVERAGE_FLOOR`")
                && msg.contains(axis_name)
                && msg.contains(expected_fragment)),
            "expected slack cap failure for {axis_name} (`{expected_fragment}`), got: {err:?}"
        );
    }

    Ok(())
}

#[test]
fn fails_strict_gate_on_single_miss_in_any_axis_and_allows_report_only() -> Result<(), String> {
    let cases = [
        ("regions", sample_json((100, 99, 1), (20, 20), (80, 80), (10, 10, 0))),
        ("functions", sample_json((100, 100, 0), (20, 19), (80, 80), (10, 10, 0))),
        ("lines", sample_json((100, 100, 0), (20, 20), (80, 79), (10, 10, 0))),
        ("branches", sample_json((100, 100, 0), (20, 20), (80, 80), (10, 9, 1))),
    ];

    for (axis_name, payload) in cases {
        let totals = parse_llvm_cov_totals(&payload)?;
        let err = evaluate_gate(totals, CoverageMode::Strict);
        assert!(
            err.as_ref().is_err_and(|msg| msg.contains(axis_name) && msg.contains("1 missed")),
            "expected strict failure for missed {axis_name}, got: {err:?}"
        );
        assert_eq!(evaluate_gate(totals, CoverageMode::ReportOnly), Ok(()));
    }
    Ok(())
}

#[test]
fn rejects_malformed_or_inconsistent_llvm_cov_json() {
    assert!(parse_llvm_cov_totals("").is_err());
    assert!(parse_llvm_cov_totals("[]").is_err());
    assert!(parse_llvm_cov_totals(r#"{"data":[]}"#).is_err());
    assert!(parse_llvm_cov_totals(r#"{"data":[{}]}"#).is_err());
    assert!(
        parse_llvm_cov_totals(r#"{"data":[{"totals":{"regions":{"count":1,"covered":1}}}]}"#)
            .is_err()
    );
    let covered_gt_count = sample_json((10, 11, 0), (5, 5), (5, 5), (0, 0, 0));
    assert!(parse_llvm_cov_totals(&covered_gt_count).is_err());

    // Omitted `notcovered` with `covered > count` triggers the None-branch error,
    // and invalid `lines` / `branches` axes also fail closed.
    let omitted_notcovered_gt = sample_json((10, 10, 0), (5, 6), (5, 5), (2, 2, 0));
    let omitted_err = parse_llvm_cov_totals(&omitted_notcovered_gt);
    assert!(omitted_err.as_ref().is_err_and(|msg| msg.contains("covered (6) exceeds count (5)")));
    let invalid_lines = sample_json((10, 10, 0), (5, 5), (5, 6), (2, 2, 0));
    assert!(parse_llvm_cov_totals(&invalid_lines).is_err());
    let invalid_branches = sample_json((10, 10, 0), (5, 5), (5, 5), (2, 2, 1));
    assert!(parse_llvm_cov_totals(&invalid_branches).is_err());

    // Summing multiple `data` entries past `u64::MAX` triggers overflow rejection.
    let overflow_json = format!(
        r#"{{"data":[
            {{"totals":{{"regions":{{"count":{max},"covered":{max},"notcovered":0}},"functions":{{"count":1,"covered":1}},"lines":{{"count":1,"covered":1}},"branches":{{"count":1,"covered":1,"notcovered":0}}}}}},
            {{"totals":{{"regions":{{"count":1,"covered":1,"notcovered":0}},"functions":{{"count":1,"covered":1}},"lines":{{"count":1,"covered":1}},"branches":{{"count":1,"covered":1,"notcovered":0}}}}}}
        ]}}"#,
        max = u64::MAX
    );
    let overflow_err = parse_llvm_cov_totals(&overflow_json);
    assert!(overflow_err.as_ref().is_err_and(|msg| msg.contains("overflowed u64")));

    // Public `run` validates CLI flags before invoking cargo.
    let bad_run = run(std::path::Path::new("."), &["--unsupported".to_owned()]);
    assert!(bad_run.as_ref().is_err_and(|msg| msg.contains("unsupported coverage arguments")));
}

#[cfg(unix)]
mod subprocess_tests {
    use std::ffi::{OsStr, OsString};
    use std::fs;
    use std::io::Write as _;
    use std::os::unix::ffi::OsStrExt as _;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::thread;

    use super::super::{
        CoverageCleanMode, CoverageSuite, SHARED_TARGET_OVERRIDE_ENVS, WORKSPACE_COVERAGE_FLOOR,
        XTASK_COVERAGE_FLOOR, build_command_specs_with, has_shared_target_override,
        lookup_env_override, parse_profdata_path_from_metadata, remove_stale_profdata_file,
        run_command_spec, run_command_stdout, run_with_cargo,
    };
    use super::{CoverageAxis, sample_json};

    static TEST_TEMP_COUNTER: AtomicUsize = AtomicUsize::new(0);

    struct TestTempDir {
        path: PathBuf,
    }

    impl TestTempDir {
        fn new(prefix: &str) -> Result<Self, String> {
            let base = std::env::temp_dir();
            let pid = std::process::id();
            for _ in 0..64 {
                let seq = TEST_TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
                let candidate = base.join(format!("symbiote-cov-{prefix}-{pid}-{seq}"));
                match fs::create_dir(&candidate) {
                    Ok(()) => return Ok(Self { path: candidate }),
                    Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
                    Err(err) => {
                        return Err(format!(
                            "failed to create temp dir `{}`: {err}",
                            candidate.display()
                        ));
                    }
                }
            }
            Err(format!("exhausted temp dir candidates for `{prefix}`"))
        }

        fn write_file(&self, rel: &str, content: &str) -> Result<PathBuf, String> {
            let target = self.path.join(rel);
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent)
                    .map_err(|err| format!("failed to create `{}`: {err}", parent.display()))?;
            }
            fs::write(&target, content)
                .map_err(|err| format!("failed to write `{}`: {err}", target.display()))?;
            Ok(target)
        }

        // Write and chmod the script inside a dedicated child process so the
        // parent test process never holds an open writable FD to the script
        // inode. On Linux, an open write FD in the parent can be inherited
        // across a sibling test thread's `fork()` before `execve()`, causing
        // `ETXTBSY` (`os error 26`) when executing the freshly written script.
        fn write_executable_script(&self, rel: &str, script: &str) -> Result<PathBuf, String> {
            let target = self.path.join(rel);
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent)
                    .map_err(|err| format!("failed to create `{}`: {err}", parent.display()))?;
            }
            let mut child = Command::new("/bin/sh")
                .args(["-c", "cat > \"$1\" && chmod 0755 \"$1\"", "_"])
                .arg(&target)
                .stdin(Stdio::piped())
                .spawn()
                .map_err(|err| {
                    format!("failed to spawn script writer for `{}`: {err}", target.display())
                })?;
            {
                let mut stdin = child
                    .stdin
                    .take()
                    .ok_or_else(|| format!("missing piped stdin for `{}`", target.display()))?;
                stdin.write_all(script.as_bytes()).map_err(|err| {
                    format!("failed to pipe script to `{}`: {err}", target.display())
                })?;
            }
            let status = child.wait().map_err(|err| {
                format!("failed to wait on script writer for `{}`: {err}", target.display())
            })?;
            if !status.success() {
                return Err(format!(
                    "script writer for `{}` exited with {status}",
                    target.display()
                ));
            }
            Ok(target)
        }
    }

    impl Drop for TestTempDir {
        fn drop(&mut self) {
            drop(fs::remove_dir_all(&self.path));
        }
    }

    struct FailOnWriteNumber {
        fail_on: usize,
        seen: usize,
    }

    impl std::io::Write for FailOnWriteNumber {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.seen += 1;
            if self.seen == self.fail_on {
                return Err(std::io::Error::other("simulated write failure"));
            }
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn install_fake_cargo(
        dir: &TestTempDir,
        json_payload: &str,
    ) -> Result<(PathBuf, PathBuf, PathBuf, PathBuf), String> {
        let repo_dir = dir.path.join("repo");
        fs::create_dir_all(&repo_dir)
            .map_err(|err| format!("failed to create `{}`: {err}", repo_dir.display()))?;
        drop(dir.write_file("repo/Cargo.toml", "[workspace]\nmembers = []\n")?);
        let log_path = dir.path.join("invocations.log");
        let json_path = dir.write_file("report.json", json_payload)?;
        let script = "\
#!/bin/sh
printf '%s|%s|%s\\n' \"$RUSTUP_TOOLCHAIN\" \"$PROPTEST_RNG_SEED\" \"$*\" >> \"$FAKE_CARGO_LOG\"
if [ \"$1\" = \"metadata\" ]; then
  if [ \"$FAKE_CARGO_MODE\" = \"fail-metadata\" ]; then
    exit 6
  fi
  case \"$*\" in
    *xtask/Cargo.toml*)
      printf '{\"target_directory\":\"%s/xtask/target\",\"workspace_root\":\"%s/xtask\"}\\n' \"$PWD\" \"$PWD\"
      ;;
    *)
      printf '{\"target_directory\":\"%s/target\",\"workspace_root\":\"%s\"}\\n' \"$PWD\" \"$PWD\"
      ;;
  esac
  exit 0
fi
case \"$2\" in
  clean)
    if [ \"$FAKE_CARGO_MODE\" = \"fail-clean\" ]; then
      printf 'simulated clean failure\\n' >&2
      exit 7
    fi
    case \"$*\" in
      *xtask/Cargo.toml*)
        if [ \"$FAKE_CARGO_MODE\" = \"fail-xtask-clean\" ]; then
          exit 7
        fi
        ;;
    esac
    exit 0
    ;;
  report)
    if [ \"$FAKE_CARGO_MODE\" != \"ok-silent\" ]; then
      printf 'warning: noisy stderr that must stay separate from stdout\\n' >&2
    fi
    report_file=\"$FAKE_CARGO_JSON_FILE\"
    case \"$*\" in
      *xtask/Cargo.toml*)
        if [ \"$FAKE_CARGO_MODE\" = \"fail-xtask-report\" ]; then
          exit 9
        fi
        if [ -n \"$FAKE_CARGO_XTASK_JSON_FILE\" ]; then
          report_file=\"$FAKE_CARGO_XTASK_JSON_FILE\"
        fi
        if [ -n \"$FAKE_CARGO_XTASK_PROP_JSON_FILE\" ] && grep -q 'xtask/Cargo.toml --profraw-only' \"$FAKE_CARGO_LOG\"; then
          report_file=\"$FAKE_CARGO_XTASK_PROP_JSON_FILE\"
        fi
        ;;
      *)
        if [ -n \"$FAKE_CARGO_WS_PROP_JSON_FILE\" ] && grep -q 'llvm-cov clean --profraw-only' \"$FAKE_CARGO_LOG\"; then
          report_file=\"$FAKE_CARGO_WS_PROP_JSON_FILE\"
        fi
        ;;
    esac
    if [ \"$FAKE_CARGO_MODE\" = \"fail-report\" ]; then
      cat \"$report_file\"
      exit 9
    fi
    if [ \"$FAKE_CARGO_MODE\" = \"non-utf8-report\" ]; then
      printf '\\377\\376\\n'
      exit 0
    fi
    cat \"$report_file\"
    exit 0
    ;;
  nextest)
    if [ \"$FAKE_CARGO_MODE\" = \"fail-test\" ]; then
      printf 'simulated test failure\\n' >&2
      exit 8
    fi
    case \"$*\" in
      *xtask/Cargo.toml*)
        if [ \"$FAKE_CARGO_MODE\" = \"fail-xtask-test\" ]; then
          exit 8
        fi
        ;;
    esac
    exit 0
    ;;
  *)
    printf 'unexpected llvm-cov subcommand: %s\\n' \"$2\" >&2
    exit 99
    ;;
esac
";
        let cargo_path = dir.write_executable_script("bin/fake-cargo", script)?;
        Ok((repo_dir, cargo_path, log_path, json_path))
    }

    fn base_envs(log_path: &Path, json_path: &Path, mode: &str) -> Vec<(OsString, OsString)> {
        vec![
            (OsString::from("FAKE_CARGO_LOG"), log_path.as_os_str().to_os_string()),
            (OsString::from("FAKE_CARGO_JSON_FILE"), json_path.as_os_str().to_os_string()),
            (OsString::from("FAKE_CARGO_MODE"), OsString::from(mode)),
        ]
    }

    #[test]
    fn executes_stages_in_order_and_separates_report_stdout_from_stderr() -> Result<(), String> {
        let dir = TestTempDir::new("order-stderr")?;
        let full_json = sample_json((200, 200, 0), (30, 30), (150, 150), (24, 24, 0));
        let (repo_dir, cargo_path, log_path, json_path) = install_fake_cargo(&dir, &full_json)?;
        let envs = base_envs(&log_path, &json_path, "ok");

        let mut out = Vec::new();
        let result = run_with_cargo(
            &repo_dir,
            &[],
            Some(OsStr::new("nightly-2026-12-10")),
            cargo_path.as_os_str(),
            &envs,
            &mut out,
        );
        assert_eq!(result, Ok(()));

        let rendered =
            String::from_utf8(out).map_err(|err| format!("report output was not UTF-8: {err}"))?;
        assert!(rendered.contains("mode=strict"));
        assert!(rendered.contains("toolchain=nightly-2026-12-10"));
        assert!(rendered.contains("100.00%"));
        assert!(!rendered.contains("noisy stderr"));

        let log = fs::read_to_string(&log_path)
            .map_err(|err| format!("failed to read `{}`: {err}", log_path.display()))?;
        let lines: Vec<&str> = log.lines().collect();
        assert_eq!(
            lines,
            vec![
                "nightly-2026-12-10||llvm-cov clean --workspace",
                "nightly-2026-12-10||llvm-cov nextest --workspace --all-targets --branch --no-report",
                "nightly-2026-12-10||llvm-cov report --json --summary-only",
            ]
        );

        let fixed_dir = TestTempDir::new("suite-fixed-and-property")?;
        let (fixed_repo, fixed_cargo, fixed_log, fixed_json) =
            install_fake_cargo(&fixed_dir, &full_json)?;
        let fixed_envs = base_envs(&fixed_log, &fixed_json, "ok");
        let mut fixed_out = Vec::new();
        assert_eq!(
            run_with_cargo(
                &fixed_repo,
                &["--fixed".to_owned()],
                Some(OsStr::new("nightly-2026-12-10")),
                fixed_cargo.as_os_str(),
                &fixed_envs,
                &mut fixed_out,
            ),
            Ok(())
        );
        assert!(String::from_utf8_lossy(&fixed_out).contains("suite=fixed"));
        let mut prop_out = Vec::new();
        assert_eq!(
            run_with_cargo(
                &fixed_repo,
                &["--property".to_owned(), "--report-only".to_owned()],
                Some(OsStr::new("nightly-2026-12-10")),
                fixed_cargo.as_os_str(),
                &fixed_envs,
                &mut prop_out,
            ),
            Ok(())
        );
        assert!(String::from_utf8_lossy(&prop_out).contains("suite=property"));
        let suite_log = fs::read_to_string(&fixed_log)
            .map_err(|err| format!("failed to read `{}`: {err}", fixed_log.display()))?;
        let suite_lines: Vec<&str> = suite_log.lines().collect();
        assert_eq!(
            suite_lines,
            vec![
                "nightly-2026-12-10||llvm-cov clean --workspace",
                "nightly-2026-12-10||llvm-cov nextest --workspace --all-targets --branch --no-report -E not test(/(^|::)proptests::/)",
                "nightly-2026-12-10||llvm-cov report --json --summary-only",
                "nightly-2026-12-10||llvm-cov clean --workspace",
                "nightly-2026-12-10|0|llvm-cov nextest --workspace --all-targets --branch --no-report -E test(/(^|::)proptests::/)",
                "nightly-2026-12-10||llvm-cov report --json --summary-only",
            ]
        );
        Ok(())
    }

    #[test]
    fn propagates_nonzero_stage_exits_and_rejects_non_utf8_report_stdout() -> Result<(), String> {
        let full_json = sample_json((100, 100, 0), (20, 20), (80, 80), (12, 12, 0));

        for (mode, expected_invocations, expected_err) in [
            ("fail-clean", 1usize, "exited with"),
            ("fail-test", 2usize, "exited with"),
            ("fail-report", 3usize, "exited with"),
            ("non-utf8-report", 3usize, "non-UTF-8"),
        ] {
            let dir = TestTempDir::new(mode)?;
            let (repo_dir, cargo_path, log_path, json_path) = install_fake_cargo(&dir, &full_json)?;
            let envs = base_envs(&log_path, &json_path, mode);

            let mut out = Vec::new();
            let result =
                run_with_cargo(&repo_dir, &[], None, cargo_path.as_os_str(), &envs, &mut out);
            assert!(
                result.as_ref().is_err_and(|msg| msg.contains(expected_err)),
                "mode `{mode}` expected error containing `{expected_err}`, got: {result:?}"
            );
            assert!(out.is_empty(), "mode `{mode}` must not emit a coverage report after failure");

            let log = fs::read_to_string(&log_path)
                .map_err(|err| format!("failed to read `{}`: {err}", log_path.display()))?;
            assert_eq!(
                log.lines().count(),
                expected_invocations,
                "mode `{mode}` ran unexpected number of stages: {log}"
            );
        }
        Ok(())
    }

    #[test]
    fn succeeds_without_temp_files_under_relative_non_unicode_and_missing_tmpdir()
    -> Result<(), String> {
        let full_json = sample_json((100, 100, 0), (20, 20), (80, 80), (12, 12, 0));
        let tmpdir_cases: [(&str, OsString); 3] = [
            ("relative-dot", OsString::from(".")),
            ("non-unicode", OsStr::from_bytes(b"bad-\xff-tmpdir").to_os_string()),
            ("nonexistent", OsString::from("/nonexistent-symbiote-coverage-tmpdir")),
        ];

        for (label, tmpdir_val) in tmpdir_cases {
            let dir = TestTempDir::new(label)?;
            let (repo_dir, cargo_path, log_path, json_path) = install_fake_cargo(&dir, &full_json)?;
            let mut envs = base_envs(&log_path, &json_path, "ok");
            envs.push((OsString::from("TMPDIR"), tmpdir_val));

            let mut out = Vec::new();
            let result =
                run_with_cargo(&repo_dir, &[], None, cargo_path.as_os_str(), &envs, &mut out);
            assert_eq!(result, Ok(()), "TMPDIR case `{label}` should succeed");

            let leftover: Vec<PathBuf> = fs::read_dir(&repo_dir)
                .map_err(|err| format!("failed to read `{}`: {err}", repo_dir.display()))?
                .filter_map(Result::ok)
                .map(|entry| entry.path())
                .collect();
            assert_eq!(
                leftover,
                vec![repo_dir.join("Cargo.toml")],
                "TMPDIR case `{label}` must not create extra files in repo_root: {leftover:?}"
            );
        }
        Ok(())
    }

    #[test]
    fn enforces_strict_and_report_only_gates_end_to_end() -> Result<(), String> {
        let dir = TestTempDir::new("gate-modes")?;
        let missed_json = sample_json((100, 100, 0), (20, 20), (80, 80), (12, 11, 1));
        let (repo_dir, cargo_path, log_path, json_path) = install_fake_cargo(&dir, &missed_json)?;
        let envs = base_envs(&log_path, &json_path, "ok");

        let mut strict_out = Vec::new();
        let strict_res =
            run_with_cargo(&repo_dir, &[], None, cargo_path.as_os_str(), &envs, &mut strict_out);
        assert!(
            strict_res
                .as_ref()
                .is_err_and(|msg| msg.contains("branches") && msg.contains("1 missed")),
            "expected strict mode branch-miss failure, got: {strict_res:?}"
        );
        assert!(String::from_utf8_lossy(&strict_out).contains("mode=strict"));

        let mut report_out = Vec::new();
        let report_res = run_with_cargo(
            &repo_dir,
            &["--report-only".to_owned()],
            None,
            cargo_path.as_os_str(),
            &envs,
            &mut report_out,
        );
        assert_eq!(report_res, Ok(()));
        assert!(String::from_utf8_lossy(&report_out).contains("mode=report-only"));

        let floor_regions = WORKSPACE_COVERAGE_FLOOR.axis_limit(CoverageAxis::Regions);
        let floor_functions = WORKSPACE_COVERAGE_FLOOR.axis_limit(CoverageAxis::Functions);
        let floor_lines = WORKSPACE_COVERAGE_FLOOR.axis_limit(CoverageAxis::Lines);
        let floor_branches = WORKSPACE_COVERAGE_FLOOR.axis_limit(CoverageAxis::Branches);

        let exact_floor_json = sample_json(
            (10_000, 10_000 - floor_regions, floor_regions),
            (1_000, 1_000 - floor_functions),
            (8_000, 8_000 - floor_lines),
            (2_000, 2_000 - floor_branches, floor_branches),
        );
        let pass_dir = TestTempDir::new("gate-floor-pass")?;
        let (pass_repo, pass_cargo, pass_log, pass_json) =
            install_fake_cargo(&pass_dir, &exact_floor_json)?;
        let pass_envs = base_envs(&pass_log, &pass_json, "ok");
        let mut floor_pass_out = Vec::new();
        let floor_pass_res = run_with_cargo(
            &pass_repo,
            &["--floor".to_owned()],
            None,
            pass_cargo.as_os_str(),
            &pass_envs,
            &mut floor_pass_out,
        );
        assert_eq!(floor_pass_res, Ok(()));

        let floor_pass_rendered = String::from_utf8_lossy(&floor_pass_out);
        assert!(floor_pass_rendered.contains("mode=floor"));
        assert!(floor_pass_rendered.contains(&format!("<= {floor_branches}")));

        let over_regions = floor_regions + 1;
        let over_floor_json = sample_json(
            (10_000, 10_000 - over_regions, over_regions),
            (1_000, 1_000 - floor_functions),
            (8_000, 8_000 - floor_lines),
            (2_000, 2_000 - floor_branches, floor_branches),
        );
        let over_dir = TestTempDir::new("gate-floor-fail")?;
        let (over_repo, over_cargo, over_log, over_json) =
            install_fake_cargo(&over_dir, &over_floor_json)?;
        let over_envs = base_envs(&over_log, &over_json, "ok");
        let mut floor_fail_out = Vec::new();
        let floor_fail_res = run_with_cargo(
            &over_repo,
            &["--floor".to_owned()],
            None,
            over_cargo.as_os_str(),
            &over_envs,
            &mut floor_fail_out,
        );
        let expected_err = format!("regions: {over_regions} missed > floor {floor_regions}");
        assert!(
            floor_fail_res.as_ref().is_err_and(|msg| msg.contains(&expected_err)),
            "expected --floor regression failure, got: {floor_fail_res:?}"
        );
        Ok(())
    }

    #[test]
    fn enforces_dual_workspace_and_xtask_floor_gates_end_to_end() -> Result<(), String> {
        let floor_regions = WORKSPACE_COVERAGE_FLOOR.axis_limit(CoverageAxis::Regions);
        let floor_functions = WORKSPACE_COVERAGE_FLOOR.axis_limit(CoverageAxis::Functions);
        let floor_lines = WORKSPACE_COVERAGE_FLOOR.axis_limit(CoverageAxis::Lines);
        let floor_branches = WORKSPACE_COVERAGE_FLOOR.axis_limit(CoverageAxis::Branches);
        let exact_floor_json = sample_json(
            (10_000, 10_000 - floor_regions, floor_regions),
            (1_000, 1_000 - floor_functions),
            (8_000, 8_000 - floor_lines),
            (2_000, 2_000 - floor_branches, floor_branches),
        );

        let xtask_regions = XTASK_COVERAGE_FLOOR.axis_limit(CoverageAxis::Regions);
        let xtask_functions = XTASK_COVERAGE_FLOOR.axis_limit(CoverageAxis::Functions);
        let xtask_lines = XTASK_COVERAGE_FLOOR.axis_limit(CoverageAxis::Lines);
        let xtask_branches = XTASK_COVERAGE_FLOOR.axis_limit(CoverageAxis::Branches);
        let xtask_exact_floor_json = sample_json(
            (20_000, 20_000 - xtask_regions, xtask_regions),
            (2_000, 2_000 - xtask_functions),
            (15_000, 15_000 - xtask_lines),
            (5_000, 5_000 - xtask_branches, xtask_branches),
        );
        let xtask_dir = TestTempDir::new("gate-xtask-dual")?;
        let (xtask_repo, xtask_cargo, xtask_log, xtask_json) =
            install_fake_cargo(&xtask_dir, &exact_floor_json)?;
        let xtask_only_json = xtask_dir.write_file("xtask-report.json", &xtask_exact_floor_json)?;
        fs::create_dir_all(xtask_repo.join("xtask"))
            .map_err(|err| format!("failed to create xtask dir: {err}"))?;
        fs::write(xtask_repo.join("xtask/Cargo.toml"), "[package]\nname = \"xtask\"\n")
            .map_err(|err| format!("failed to write xtask/Cargo.toml: {err}"))?;
        let mut xtask_envs = base_envs(&xtask_log, &xtask_json, "ok");
        xtask_envs.push((
            OsString::from("FAKE_CARGO_XTASK_JSON_FILE"),
            xtask_only_json.as_os_str().to_os_string(),
        ));
        let mut dual_out = Vec::new();
        let dual_res = run_with_cargo(
            &xtask_repo,
            &["--floor".to_owned()],
            None,
            xtask_cargo.as_os_str(),
            &xtask_envs,
            &mut dual_out,
        );
        assert_eq!(dual_res, Ok(()));
        let dual_rendered = String::from_utf8_lossy(&dual_out);
        assert!(dual_rendered.contains("=== WORKSPACE COVERAGE SUMMARY"));
        assert!(dual_rendered.contains("=== XTASK COVERAGE SUMMARY"));
        assert!(dual_rendered.contains(&format!("<= {xtask_branches}")));
        let dual_log = fs::read_to_string(&xtask_log)
            .map_err(|err| format!("failed to read `{}`: {err}", xtask_log.display()))?;
        assert_eq!(dual_log.lines().count(), 6);
        assert!(dual_log.contains("--manifest-path xtask/Cargo.toml"));
        Ok(())
    }

    #[test]
    fn handles_silent_stderr_writer_spawn_and_xtask_stage_failures() -> Result<(), String> {
        let ok_json = sample_json((100, 100, 0), (20, 20), (80, 80), (12, 12, 0));
        let xtask_dir = TestTempDir::new("gate-xtask-errors")?;
        let (xtask_repo, xtask_cargo, xtask_log, xtask_json) =
            install_fake_cargo(&xtask_dir, &ok_json)?;
        let xtask_only_json = xtask_dir.write_file("xtask-report.json", &ok_json)?;
        fs::create_dir_all(xtask_repo.join("xtask"))
            .map_err(|err| format!("failed to create xtask dir: {err}"))?;
        fs::write(xtask_repo.join("xtask/Cargo.toml"), "[package]\nname = \"xtask\"\n")
            .map_err(|err| format!("failed to write xtask/Cargo.toml: {err}"))?;
        let mut xtask_envs = base_envs(&xtask_log, &xtask_json, "ok");
        xtask_envs.push((
            OsString::from("FAKE_CARGO_XTASK_JSON_FILE"),
            xtask_only_json.as_os_str().to_os_string(),
        ));

        // Silent-stderr report path plus write failures on workspace and xtask reports.
        let silent_envs = base_envs(&xtask_log, &xtask_json, "ok-silent");
        let mut silent_out = Vec::new();
        assert_eq!(
            run_with_cargo(
                &xtask_repo,
                &["--report-only".to_owned()],
                None,
                xtask_cargo.as_os_str(),
                &silent_envs,
                &mut silent_out,
            ),
            Ok(())
        );

        let ws_write_err = run_with_cargo(
            &xtask_repo,
            &["--report-only".to_owned()],
            None,
            xtask_cargo.as_os_str(),
            &xtask_envs,
            &mut FailOnWriteNumber { fail_on: 1, seen: 0 },
        );
        assert!(
            ws_write_err.as_ref().is_err_and(|m| m.contains("failed to write coverage report"))
        );

        let xtask_write_err = run_with_cargo(
            &xtask_repo,
            &["--report-only".to_owned()],
            None,
            xtask_cargo.as_os_str(),
            &xtask_envs,
            &mut FailOnWriteNumber { fail_on: 2, seen: 0 },
        );
        assert!(
            xtask_write_err
                .as_ref()
                .is_err_and(|m| m.contains("failed to write xtask coverage report"))
        );

        // Spawn failures for both `run_command_spec` and `run_command_stdout`.
        let (bad_clean, _, bad_report) = build_command_specs_with(
            OsStr::new("/nonexistent/symbiote-missing-cargo"),
            "nightly",
            CoverageSuite::Combined,
            CoverageCleanMode::Full,
            false,
            &[],
        );
        let spec_spawn_err = run_command_spec(&xtask_repo, &bad_clean);
        assert!(spec_spawn_err.as_ref().is_err_and(|m| m.contains("failed to spawn")));
        let stdout_spawn_err = run_command_stdout(&xtask_repo, &bad_report);
        assert!(stdout_spawn_err.as_ref().is_err_and(|m| m.contains("failed to spawn")));
        Ok(())
    }

    #[test]
    fn propagates_invalid_toolchain_and_xtask_stage_failures() -> Result<(), String> {
        let ok_json = sample_json((100, 100, 0), (20, 20), (80, 80), (12, 12, 0));
        let xtask_dir = TestTempDir::new("gate-xtask-stages")?;
        let (xtask_repo, xtask_cargo, xtask_log, xtask_json) =
            install_fake_cargo(&xtask_dir, &ok_json)?;
        let xtask_only_json = xtask_dir.write_file("xtask-report.json", &ok_json)?;
        fs::create_dir_all(xtask_repo.join("xtask"))
            .map_err(|err| format!("failed to create xtask dir: {err}"))?;
        fs::write(xtask_repo.join("xtask/Cargo.toml"), "[package]\nname = \"xtask\"\n")
            .map_err(|err| format!("failed to write xtask/Cargo.toml: {err}"))?;
        let mut xtask_envs = base_envs(&xtask_log, &xtask_json, "ok");
        xtask_envs.push((
            OsString::from("FAKE_CARGO_XTASK_JSON_FILE"),
            xtask_only_json.as_os_str().to_os_string(),
        ));

        // Invalid toolchain override, invalid workspace JSON, and xtask stage/JSON failures.
        let mut scratch_out = Vec::new();
        let bad_tc_err = run_with_cargo(
            &xtask_repo,
            &["--report-only".to_owned()],
            Some(OsStr::new("bad toolchain")),
            xtask_cargo.as_os_str(),
            &xtask_envs,
            &mut scratch_out,
        );
        assert!(bad_tc_err.as_ref().is_err_and(|m| m.contains("LLVM_COV_TOOLCHAIN")));

        let bad_json_file = xtask_dir.write_file("bad.json", "{not-json")?;
        let bad_ws_envs = base_envs(&xtask_log, &bad_json_file, "ok");
        let bad_ws_err = run_with_cargo(
            &xtask_repo,
            &["--report-only".to_owned()],
            None,
            xtask_cargo.as_os_str(),
            &bad_ws_envs,
            &mut scratch_out,
        );
        assert!(bad_ws_err.as_ref().is_err_and(|m| m.contains("failed to parse llvm-cov JSON")));

        for fail_mode in ["fail-xtask-clean", "fail-xtask-test", "fail-xtask-report"] {
            let mut mode_envs = base_envs(&xtask_log, &xtask_json, fail_mode);
            mode_envs.push((
                OsString::from("FAKE_CARGO_XTASK_JSON_FILE"),
                xtask_only_json.as_os_str().to_os_string(),
            ));
            let err = run_with_cargo(
                &xtask_repo,
                &["--report-only".to_owned()],
                None,
                xtask_cargo.as_os_str(),
                &mode_envs,
                &mut scratch_out,
            );
            assert!(
                err.as_ref().is_err_and(|m| m.contains("exited with")),
                "mode `{fail_mode}` expected exit error, got: {err:?}"
            );
        }

        let mut bad_xtask_json_envs = base_envs(&xtask_log, &xtask_json, "ok");
        bad_xtask_json_envs.push((
            OsString::from("FAKE_CARGO_XTASK_JSON_FILE"),
            bad_json_file.as_os_str().to_os_string(),
        ));
        let bad_xtask_json_err = run_with_cargo(
            &xtask_repo,
            &["--report-only".to_owned()],
            None,
            xtask_cargo.as_os_str(),
            &bad_xtask_json_envs,
            &mut scratch_out,
        );
        assert!(
            bad_xtask_json_err.as_ref().is_err_and(|m| m.contains("failed to parse llvm-cov JSON"))
        );
        Ok(())
    }

    #[test]
    fn detects_declared_property_test_binaries_across_manifests() -> Result<(), String> {
        let ok_json = sample_json((100, 100, 0), (20, 20), (80, 80), (12, 12, 0));
        let det_dir = TestTempDir::new("detect-property-target")?;
        let (det_repo, det_cargo, det_log, det_json) = install_fake_cargo(&det_dir, &ok_json)?;
        let det_envs = base_envs(&det_log, &det_json, "ok");
        let run_suite = |flag: &str| -> Result<String, String> {
            fs::write(&det_log, "").map_err(|e| e.to_string())?;
            let mut out = Vec::new();
            run_with_cargo(
                &det_repo,
                &[flag.to_owned()],
                None,
                det_cargo.as_os_str(),
                &det_envs,
                &mut out,
            )?;
            fs::read_to_string(&det_log).map_err(|e| e.to_string())
        };

        drop(det_dir.write_file("repo/Cargo.toml", "[workspace]\nmembers = [\"crates/demo\"]\n")?);
        drop(det_dir.write_file(
            "repo/crates/demo/Cargo.toml",
            "[package]\nname = \"demo\"\n[[test]]\nname = \"unit\"\npath = \"tests/unit/main.rs\"\n",
        )?);
        drop(det_dir.write_file("repo/crates/demo/tests/property/main.rs", "// undeclared\n")?);
        let log_undeclared = run_suite("--property")?;
        assert!(log_undeclared.contains("-E test(/(^|::)proptests::/)"), "{log_undeclared}");
        assert!(!log_undeclared.contains("binary(=property)"), "{log_undeclared}");

        // Asymmetric case 1: workspace member declares `property`, xtask does not.
        drop(det_dir.write_file(
            "repo/crates/demo/Cargo.toml",
            "[package]\nname = \"demo\"\n[[test]]\nname = \"property\"\npath = \"tests/custom_prop.rs\"\n",
        )?);
        drop(det_dir.write_file("repo/xtask/Cargo.toml", "[package]\nname = \"xtask\"\n")?);
        let log_ws_only = run_suite("--fixed")?;
        assert!(
            log_ws_only.contains("--workspace --all-targets --branch --no-report -E not (binary(=property) | test(/(^|::)proptests::/))"),
            "{log_ws_only}"
        );
        assert!(
            log_ws_only.contains("--manifest-path xtask/Cargo.toml --config-file xtask/.config/nextest.toml --all-targets --branch --no-report -E not test(/(^|::)proptests::/)"),
            "{log_ws_only}"
        );

        // Asymmetric case 2: xtask declares `property`, workspace does not.
        drop(det_dir.write_file(
            "repo/crates/demo/Cargo.toml",
            "[package]\nname = \"demo\"\n[[test]]\nname = \"unit\"\npath = \"tests/unit/main.rs\"\n",
        )?);
        drop(det_dir.write_file(
            "repo/xtask/Cargo.toml",
            "[package]\nname = \"xtask\"\n[[test]]\nname = \"property\"\npath = \"tests/custom_xtask_prop.rs\"\n",
        )?);
        let log_xtask_only = run_suite("--property")?;
        assert!(
            log_xtask_only.contains(
                "--workspace --all-targets --branch --no-report -E test(/(^|::)proptests::/)"
            ),
            "{log_xtask_only}"
        );
        assert!(
            log_xtask_only.contains("--manifest-path xtask/Cargo.toml --config-file xtask/.config/nextest.toml --all-targets --branch --no-report -E binary(=property) | test(/(^|::)proptests::/)"),
            "{log_xtask_only}"
        );

        // Symmetric case: both workspace member and xtask declare custom-path `property` binaries.
        drop(det_dir.write_file(
            "repo/crates/demo/Cargo.toml",
            "[package]\nname = \"demo\"\n[[test]]\nname = \"property\"\npath = \"tests/custom_prop.rs\"\n",
        )?);
        let log_declared = run_suite("--fixed")?;
        assert_eq!(
            log_declared.matches("not (binary(=property) | test(/(^|::)proptests::/))").count(),
            2,
            "{log_declared}"
        );

        // Root `Cargo.toml` declaring `[[test]] name = "property"` directly enables it too.
        drop(det_dir.write_file(
            "repo/Cargo.toml",
            "[package]\nname = \"root-pkg\"\n[[test]]\nname = \"property\"\npath = \"tests/p.rs\"\n",
        )?);
        drop(fs::remove_file(det_repo.join("xtask/Cargo.toml")));
        let log_root = run_suite("--property")?;
        assert!(log_root.contains("binary(=property) | test(/(^|::)proptests::/)"), "{log_root}");
        Ok(())
    }

    #[test]
    fn fails_closed_on_malformed_or_missing_manifests_during_property_detection()
    -> Result<(), String> {
        let ok_json = sample_json((100, 100, 0), (20, 20), (80, 80), (12, 12, 0));
        let det_dir = TestTempDir::new("detect-property-errors")?;
        let (det_repo, det_cargo, det_log, det_json) = install_fake_cargo(&det_dir, &ok_json)?;
        let det_envs = base_envs(&det_log, &det_json, "ok");
        let mut out = Vec::new();

        // A malformed later member manifest must fail closed even after an earlier member matches.
        drop(det_dir.write_file(
            "repo/Cargo.toml",
            "[workspace]\nmembers = [\"crates/demo\", \"crates/later\"]\n",
        )?);
        drop(det_dir.write_file(
            "repo/crates/demo/Cargo.toml",
            "[package]\nname = \"demo\"\n[[test]]\nname = \"property\"\npath = \"tests/p.rs\"\n",
        )?);
        drop(det_dir.write_file("repo/crates/later/Cargo.toml", "not = [valid toml")?);
        assert!(
            run_with_cargo(&det_repo, &[], None, det_cargo.as_os_str(), &det_envs, &mut out)
                .is_err()
        );

        // Invalid xtask, member, and root manifests propagate errors instead of falling back.
        drop(det_dir.write_file(
            "repo/Cargo.toml",
            "[package]\nname = \"root-pkg\"\n[[test]]\nname = \"property\"\npath = \"tests/p.rs\"\n",
        )?);
        drop(det_dir.write_file("repo/xtask/Cargo.toml", "not = [valid toml")?);
        assert!(
            run_with_cargo(&det_repo, &[], None, det_cargo.as_os_str(), &det_envs, &mut out)
                .is_err()
        );
        drop(fs::remove_file(det_repo.join("xtask/Cargo.toml")));

        drop(det_dir.write_file("repo/Cargo.toml", "[workspace]\nmembers = [\"crates/demo\"]\n")?);
        drop(det_dir.write_file("repo/crates/demo/Cargo.toml", "not = [valid toml")?);
        assert!(
            run_with_cargo(&det_repo, &[], None, det_cargo.as_os_str(), &det_envs, &mut out)
                .is_err()
        );

        drop(det_dir.write_file("repo/Cargo.toml", "[package]\nname = \"no-workspace\"\n")?);
        assert!(
            run_with_cargo(&det_repo, &[], None, det_cargo.as_os_str(), &det_envs, &mut out)
                .is_err()
        );

        drop(fs::remove_file(det_repo.join("Cargo.toml")));
        assert!(
            run_with_cargo(&det_repo, &[], None, det_cargo.as_os_str(), &det_envs, &mut out)
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn installs_and_executes_fake_cargo_under_parallel_spawns() -> Result<(), String> {
        let full_json = sample_json((100, 100, 0), (20, 20), (80, 80), (12, 12, 0));
        let mut handles = Vec::new();
        for worker in 0..4usize {
            let payload = full_json.clone();
            handles.push(thread::spawn(move || -> Result<(), String> {
                for iter in 0..4usize {
                    let dir = TestTempDir::new(&format!("parallel-{worker}-{iter}"))?;
                    let (repo_dir, cargo_path, log_path, json_path) =
                        install_fake_cargo(&dir, &payload)?;
                    let envs = base_envs(&log_path, &json_path, "ok");
                    let mut out = Vec::new();
                    run_with_cargo(&repo_dir, &[], None, cargo_path.as_os_str(), &envs, &mut out)?;
                }
                Ok(())
            }));
        }
        for handle in handles {
            handle
                .join()
                .map_err(|_| "parallel fake-cargo worker thread panicked".to_owned())??;
        }
        Ok(())
    }

    #[test]
    fn coverage_subprocesses_receive_null_stdin_in_status_and_output_modes() -> Result<(), String> {
        let dir = TestTempDir::new("null-stdin")?;
        let script = dir.write_executable_script(
            "bin/check-stdin",
            "#!/bin/sh\nif read -r line; then printf 'got:%s\\n' \"$line\"; exit 1; else printf 'eof\\n'; fi\n",
        )?;
        let spec = super::super::CommandSpec {
            program: script.as_os_str().to_os_string(),
            args: Vec::new(),
            envs: Vec::new(),
        };
        assert_eq!(run_command_spec(&dir.path, &spec), Ok(()));
        assert_eq!(run_command_stdout(&dir.path, &spec)?, "eof\n");
        Ok(())
    }

    fn clear_target_override_envs(envs: &mut Vec<(OsString, OsString)>) {
        for &key in SHARED_TARGET_OVERRIDE_ENVS {
            envs.push((OsString::from(key), OsString::new()));
        }
    }

    #[test]
    fn detects_shared_target_and_build_override_envs() {
        let overrides = vec![
            (OsString::from("CARGO_TARGET_DIR"), OsString::from("/tmp/override-a")),
            (OsString::from("CARGO_TARGET_DIR"), OsString::from("/tmp/override-b")),
        ];
        assert_eq!(
            lookup_env_override(&overrides, "CARGO_TARGET_DIR"),
            Some(OsString::from("/tmp/override-b"))
        );
        assert_eq!(lookup_env_override(&[], "SYMBIOTE_UNSET_COV_ENV_FOR_TEST"), None);

        let mut cleared = Vec::new();
        clear_target_override_envs(&mut cleared);
        assert!(!has_shared_target_override(&cleared));

        for &key in SHARED_TARGET_OVERRIDE_ENVS {
            let mut with_one = cleared.clone();
            with_one.push((OsString::from(key), OsString::from("/tmp/shared")));
            assert!(has_shared_target_override(&with_one), "expected override for {key}");
        }
    }

    #[test]
    fn skips_xtask_cleanup_after_workspace_miss_under_shared_target_override() -> Result<(), String>
    {
        let full_json = sample_json((200, 200, 0), (30, 30), (150, 150), (24, 24, 0));
        let miss_json = sample_json((100, 99, 1), (20, 20), (80, 80), (12, 12, 0));
        let dir = TestTempDir::new("shared-override-skip")?;
        let (repo_dir, cargo_path, log_path, json_path) = install_fake_cargo(&dir, &full_json)?;
        fs::create_dir_all(repo_dir.join("xtask"))
            .map_err(|err| format!("failed to create xtask dir: {err}"))?;
        fs::write(repo_dir.join("xtask/Cargo.toml"), "[package]\nname = \"xtask\"\n")
            .map_err(|err| format!("failed to write xtask/Cargo.toml: {err}"))?;
        let miss_file = dir.write_file("miss.json", &miss_json)?;
        let mut shared_miss_envs = base_envs(&log_path, &miss_file, "ok");
        shared_miss_envs.push((
            OsString::from("FAKE_CARGO_XTASK_JSON_FILE"),
            json_path.as_os_str().to_os_string(),
        ));
        clear_target_override_envs(&mut shared_miss_envs);
        shared_miss_envs.push((OsString::from("CARGO_LLVM_COV_TARGET_DIR"), OsString::from(".")));
        let mut shared_out = Vec::new();
        let shared_err = run_with_cargo(
            &repo_dir,
            &["--both".to_owned()],
            Some(OsStr::new("nightly-2026-12-10")),
            cargo_path.as_os_str(),
            &shared_miss_envs,
            &mut shared_out,
        );
        assert!(shared_err.as_ref().is_err_and(|m| m.contains("workspace coverage gate failed")));
        let shared_log = fs::read_to_string(&log_path)
            .map_err(|err| format!("failed to read `{}`: {err}", log_path.display()))?;
        assert_eq!(shared_log.lines().count(), 3);
        assert!(!shared_log.contains("xtask/Cargo.toml"));
        Ok(())
    }

    #[test]
    fn resolves_workspace_profdata_and_removes_only_target_file() -> Result<(), String> {
        let dir = TestTempDir::new("profdata-clean")?;
        let repo = &dir.path;
        let sample_meta = format!(
            r#"{{"target_directory":"{}/custom-target","workspace_root":"{}"}}"#,
            repo.display(),
            repo.display()
        );
        let ws_name = repo
            .file_name()
            .and_then(OsStr::to_str)
            .ok_or_else(|| "temp dir missing UTF-8 file name".to_owned())?;
        assert_eq!(
            parse_profdata_path_from_metadata(repo, &sample_meta, None),
            Ok(repo.join(format!("custom-target/llvm-cov-target/{ws_name}.profdata")))
        );
        assert_eq!(
            parse_profdata_path_from_metadata(repo, &sample_meta, Some(OsStr::new(""))),
            Ok(repo.join(format!("custom-target/llvm-cov-target/{ws_name}.profdata")))
        );
        assert_eq!(
            parse_profdata_path_from_metadata(
                repo,
                &sample_meta,
                Some(OsStr::new("/tmp/custom-cov")),
            ),
            Ok(PathBuf::from(format!("/tmp/custom-cov/{ws_name}.profdata")))
        );
        assert_eq!(
            parse_profdata_path_from_metadata(repo, &sample_meta, Some(OsStr::new("relative-cov"))),
            Ok(repo.join(format!("relative-cov/{ws_name}.profdata")))
        );
        assert!(parse_profdata_path_from_metadata(repo, "{not-json", None).is_err());
        assert!(
            parse_profdata_path_from_metadata(
                repo,
                r#"{"target_directory":"/tmp/t","workspace_root":"/"}"#,
                None,
            )
            .is_err()
        );

        // Missing file is a clean no-op.
        assert_eq!(remove_stale_profdata_file(&repo.join("does-not-exist.profdata")), Ok(()));

        // Removes only the targeted `.profdata` file and preserves sibling `.profdata` files.
        let target_pd = dir.write_file("target/llvm-cov-target/ws.profdata", "old")?;
        let other_pd = dir.write_file("target/llvm-cov-target/other.profdata", "keep")?;
        assert_eq!(remove_stale_profdata_file(&target_pd), Ok(()));
        assert!(!target_pd.exists());
        assert!(other_pd.exists());

        // A directory at the target `.profdata` path triggers remove_file error cleanly.
        let bad_profdata_dir = repo.join("target/llvm-cov-target/dir.profdata");
        fs::create_dir_all(&bad_profdata_dir)
            .map_err(|err| format!("failed to create dir.profdata: {err}"))?;
        let err = remove_stale_profdata_file(&bad_profdata_dir);
        assert!(err.as_ref().is_err_and(|m| m.contains("failed to remove stale")));
        Ok(())
    }

    #[test]
    fn runs_both_suites_with_profraw_only_reuse_and_cleans_profdata() -> Result<(), String> {
        let full_json = sample_json((200, 200, 0), (30, 30), (150, 150), (24, 24, 0));
        let dir = TestTempDir::new("suite-both-reuse")?;
        let (repo_dir, cargo_path, log_path, json_path) = install_fake_cargo(&dir, &full_json)?;
        fs::create_dir_all(repo_dir.join("xtask"))
            .map_err(|err| format!("failed to create xtask dir: {err}"))?;
        fs::write(repo_dir.join("xtask/Cargo.toml"), "[package]\nname = \"xtask\"\n")
            .map_err(|err| format!("failed to write xtask/Cargo.toml: {err}"))?;
        let ws_profdata = dir.write_file("repo/target/llvm-cov-target/repo.profdata", "stale")?;
        let ws_other_profdata =
            dir.write_file("repo/target/llvm-cov-target/other.profdata", "keep")?;
        let xtask_profdata =
            dir.write_file("repo/xtask/target/llvm-cov-target/xtask.profdata", "stale")?;
        let xtask_other_profdata =
            dir.write_file("repo/xtask/target/llvm-cov-target/other.profdata", "keep")?;
        let mut envs = base_envs(&log_path, &json_path, "ok");
        clear_target_override_envs(&mut envs);

        let mut out = Vec::new();
        assert_eq!(
            run_with_cargo(
                &repo_dir,
                &["--suite".to_owned(), "both".to_owned()],
                Some(OsStr::new("nightly-2026-12-10")),
                cargo_path.as_os_str(),
                &envs,
                &mut out,
            ),
            Ok(())
        );
        assert!(!ws_profdata.exists(), "workspace stale profdata must be removed");
        assert!(ws_other_profdata.exists(), "unrelated workspace profdata must stay intact");
        assert!(!xtask_profdata.exists(), "xtask stale profdata must be removed");
        assert!(xtask_other_profdata.exists(), "unrelated xtask profdata must stay intact");
        let rendered = String::from_utf8_lossy(&out);
        assert_eq!(rendered.matches("suite=fixed").count(), 2);
        assert_eq!(rendered.matches("suite=property").count(), 2);

        let log = fs::read_to_string(&log_path)
            .map_err(|err| format!("failed to read `{}`: {err}", log_path.display()))?;
        let lines: Vec<&str> = log.lines().collect();
        assert_eq!(
            lines,
            vec![
                "nightly-2026-12-10||llvm-cov clean --workspace",
                "nightly-2026-12-10||llvm-cov nextest --workspace --all-targets --branch --no-report -E not test(/(^|::)proptests::/)",
                "nightly-2026-12-10||llvm-cov report --json --summary-only",
                "nightly-2026-12-10||metadata --no-deps --format-version 1",
                "nightly-2026-12-10||llvm-cov clean --profraw-only",
                "nightly-2026-12-10|0|llvm-cov nextest --workspace --all-targets --branch --no-report -E test(/(^|::)proptests::/)",
                "nightly-2026-12-10||llvm-cov report --json --summary-only",
                "nightly-2026-12-10||llvm-cov clean --manifest-path xtask/Cargo.toml",
                "nightly-2026-12-10||llvm-cov nextest --manifest-path xtask/Cargo.toml --config-file xtask/.config/nextest.toml --all-targets --branch --no-report -E not test(/(^|::)proptests::/)",
                "nightly-2026-12-10||llvm-cov report --manifest-path xtask/Cargo.toml --json --summary-only",
                "nightly-2026-12-10||metadata --no-deps --format-version 1 --manifest-path xtask/Cargo.toml",
                "nightly-2026-12-10||llvm-cov clean --manifest-path xtask/Cargo.toml --profraw-only",
                "nightly-2026-12-10|0|llvm-cov nextest --manifest-path xtask/Cargo.toml --config-file xtask/.config/nextest.toml --all-targets --branch --no-report -E test(/(^|::)proptests::/)",
                "nightly-2026-12-10||llvm-cov report --manifest-path xtask/Cargo.toml --json --summary-only",
            ]
        );
        Ok(())
    }

    #[test]
    fn isolates_fixed_and_property_misses_across_both_targets() -> Result<(), String> {
        let full_json = sample_json((200, 200, 0), (30, 30), (150, 150), (24, 24, 0));
        let miss_json = sample_json((100, 99, 1), (20, 20), (80, 80), (12, 12, 0));
        let dir = TestTempDir::new("suite-both-misses")?;
        let (repo_dir, cargo_path, log_path, json_path) = install_fake_cargo(&dir, &full_json)?;
        fs::create_dir_all(repo_dir.join("xtask"))
            .map_err(|err| format!("failed to create xtask dir: {err}"))?;
        fs::write(repo_dir.join("xtask/Cargo.toml"), "[package]\nname = \"xtask\"\n")
            .map_err(|err| format!("failed to write xtask/Cargo.toml: {err}"))?;
        let miss_file = dir.write_file("miss.json", &miss_json)?;
        let mut envs = base_envs(&log_path, &json_path, "ok");
        clear_target_override_envs(&mut envs);

        // Workspace fixed miss stops workspace before property (preserving workspace `.profraw`),
        // while still running standalone `xtask` and returning the workspace error first.
        let mut miss_envs = base_envs(&log_path, &miss_file, "ok");
        miss_envs.push((
            OsString::from("FAKE_CARGO_XTASK_JSON_FILE"),
            json_path.as_os_str().to_os_string(),
        ));
        clear_target_override_envs(&mut miss_envs);
        let mut fail_out = Vec::new();
        let err = run_with_cargo(
            &repo_dir,
            &["--both".to_owned()],
            Some(OsStr::new("nightly-2026-12-10")),
            cargo_path.as_os_str(),
            &miss_envs,
            &mut fail_out,
        );
        assert!(err.as_ref().is_err_and(|m| m.contains("workspace coverage gate failed")));
        let fail_log = fs::read_to_string(&log_path)
            .map_err(|err| format!("failed to read `{}`: {err}", log_path.display()))?;
        assert_eq!(fail_log.lines().count(), 10);
        assert!(!fail_log.contains("llvm-cov clean --profraw-only"));
        assert!(
            fail_log.contains("llvm-cov clean --manifest-path xtask/Cargo.toml --profraw-only")
        );

        // Workspace fixed passes, workspace property misses: catches workspace property miss
        // while still running xtask.
        fs::write(&log_path, "").map_err(|err| format!("failed to clear log: {err}"))?;
        let mut ws_prop_miss_envs = envs.clone();
        ws_prop_miss_envs.push((
            OsString::from("FAKE_CARGO_WS_PROP_JSON_FILE"),
            miss_file.as_os_str().to_os_string(),
        ));
        let mut ws_prop_out = Vec::new();
        let ws_prop_err = run_with_cargo(
            &repo_dir,
            &["--suite=both".to_owned()],
            Some(OsStr::new("nightly-2026-12-10")),
            cargo_path.as_os_str(),
            &ws_prop_miss_envs,
            &mut ws_prop_out,
        );
        assert!(ws_prop_err.as_ref().is_err_and(|m| m.contains("workspace coverage gate failed")));
        let ws_prop_log = fs::read_to_string(&log_path)
            .map_err(|err| format!("failed to read `{}`: {err}", log_path.display()))?;
        assert_eq!(ws_prop_log.lines().count(), 14);

        // Xtask fixed passes, xtask property misses: catches xtask property miss.
        fs::write(&log_path, "").map_err(|err| format!("failed to clear log: {err}"))?;
        let mut xtask_prop_miss_envs = envs.clone();
        xtask_prop_miss_envs.push((
            OsString::from("FAKE_CARGO_XTASK_PROP_JSON_FILE"),
            miss_file.as_os_str().to_os_string(),
        ));
        let mut xtask_prop_out = Vec::new();
        let xtask_prop_err = run_with_cargo(
            &repo_dir,
            &["--suite=both".to_owned()],
            Some(OsStr::new("nightly-2026-12-10")),
            cargo_path.as_os_str(),
            &xtask_prop_miss_envs,
            &mut xtask_prop_out,
        );
        assert!(xtask_prop_err.as_ref().is_err_and(|m| m.contains("xtask coverage gate failed")));

        // Metadata failure and blocked `.profdata` removal both abort before the second suite.
        let mut meta_fail_envs = base_envs(&log_path, &json_path, "fail-metadata");
        clear_target_override_envs(&mut meta_fail_envs);
        let mut meta_fail_out = Vec::new();
        assert!(
            run_with_cargo(
                &repo_dir,
                &["--both".to_owned()],
                Some(OsStr::new("nightly-2026-12-10")),
                cargo_path.as_os_str(),
                &meta_fail_envs,
                &mut meta_fail_out,
            )
            .is_err()
        );

        let blocked = repo_dir.join("target/llvm-cov-target/repo.profdata");
        fs::create_dir_all(&blocked)
            .map_err(|err| format!("failed to create repo.profdata dir: {err}"))?;
        let mut blocked_out = Vec::new();
        let blocked_err = run_with_cargo(
            &repo_dir,
            &["--both".to_owned()],
            Some(OsStr::new("nightly-2026-12-10")),
            cargo_path.as_os_str(),
            &envs,
            &mut blocked_out,
        );
        assert!(blocked_err.as_ref().is_err_and(|m| m.contains("failed to remove stale")));
        Ok(())
    }

    #[test]
    fn archives_coverage_summary_and_fails_closed_on_telemetry_errors() -> Result<(), String> {
        let dir = TestTempDir::new("cov-telemetry")?;
        let full_json = sample_json((100, 100, 0), (20, 20), (80, 80), (12, 12, 0));
        let (repo_dir, cargo_path, log_path, json_path) = install_fake_cargo(&dir, &full_json)?;
        // Pin `NEXTEST_PROFILE=default` so this test stays hermetic even when CI runs with `NEXTEST_PROFILE=ci`.
        let mut envs = base_envs(&log_path, &json_path, "ok");
        envs.push((OsString::from("NEXTEST_PROFILE"), OsString::from("default")));

        let telem_dir = dir.path.join("cov-telemetry");
        let mut ok_rec = crate::ci_telemetry::CiTelemetryRecorder::start_with(
            &repo_dir,
            "coverage",
            Some(&telem_dir),
            |_| Ok(("1".repeat(40), "2".repeat(40))),
            crate::ci_telemetry::WorkflowMetadata::default,
        )?;
        let mut telem_out = Vec::new();
        super::super::run_with_cargo_and_telemetry(
            &repo_dir,
            &["--fixed".to_owned()],
            Some(OsStr::new("nightly-2026-12-10")),
            cargo_path.as_os_str(),
            &envs,
            &mut telem_out,
            &mut ok_rec,
        )?;
        assert!(telem_dir.join("coverage/workspace-fixed-summary.json").is_file());

        // Block `prepare_junit_source` by turning `junit.xml` into a directory.
        let junit_dir =
            crate::ci_telemetry::nextest_junit_path(&repo_dir, false, Some(OsStr::new("ci")));
        fs::create_dir_all(&junit_dir)
            .map_err(|err| format!("failed to create junit blocker dir: {err}"))?;
        let mut junit_envs = base_envs(&log_path, &json_path, "ok");
        junit_envs.push((OsString::from("NEXTEST_PROFILE"), OsString::from("ci")));
        let mut err_rec = crate::ci_telemetry::CiTelemetryRecorder::start_with(
            &repo_dir,
            "coverage",
            Some(&telem_dir),
            |_| Ok(("1".repeat(40), "2".repeat(40))),
            crate::ci_telemetry::WorkflowMetadata::default,
        )?;
        let mut err_out = Vec::new();
        assert!(
            super::super::run_with_cargo_and_telemetry(
                &repo_dir,
                &["--fixed".to_owned()],
                Some(OsStr::new("nightly-2026-12-10")),
                cargo_path.as_os_str(),
                &junit_envs,
                &mut err_out,
                &mut err_rec,
            )
            .is_err()
        );
        drop(fs::remove_dir_all(&junit_dir));

        // Passing under `NEXTEST_PROFILE=ci` without writing `junit.xml` fails closed after printing report.
        let mut missing_junit_rec = crate::ci_telemetry::CiTelemetryRecorder::start_with(
            &repo_dir,
            "coverage",
            Some(&telem_dir),
            |_| Ok(("1".repeat(40), "2".repeat(40))),
            crate::ci_telemetry::WorkflowMetadata::default,
        )?;
        let mut missing_junit_out = Vec::new();
        let missing_junit_outcome = super::super::run_with_cargo_and_telemetry(
            &repo_dir,
            &["--fixed".to_owned()],
            Some(OsStr::new("nightly-2026-12-10")),
            cargo_path.as_os_str(),
            &junit_envs,
            &mut missing_junit_out,
            &mut missing_junit_rec,
        );
        assert!(missing_junit_outcome.as_ref().is_err_and(|m| m.contains("nextest JUnit XML")));
        assert!(String::from_utf8_lossy(&missing_junit_out).contains("WORKSPACE COVERAGE SUMMARY"));

        // Block `archive_coverage_summary` by placing a file at `<telem_dir>/coverage`.
        let cov_block_dir = dir.path.join("cov-telemetry-blocked");
        let mut cov_err_rec = crate::ci_telemetry::CiTelemetryRecorder::start_with(
            &repo_dir,
            "coverage",
            Some(&cov_block_dir),
            |_| Ok(("1".repeat(40), "2".repeat(40))),
            crate::ci_telemetry::WorkflowMetadata::default,
        )?;
        fs::write(cov_block_dir.join("coverage"), b"not-a-dir")
            .map_err(|err| format!("failed to write coverage dir blocker: {err}"))?;
        let mut cov_err_out = Vec::new();
        let cov_archive_outcome = super::super::run_with_cargo_and_telemetry(
            &repo_dir,
            &["--fixed".to_owned()],
            Some(OsStr::new("nightly-2026-12-10")),
            cargo_path.as_os_str(),
            &envs,
            &mut cov_err_out,
            &mut cov_err_rec,
        );
        assert!(
            cov_archive_outcome
                .as_ref()
                .is_err_and(|m| m.contains("failed to create CI telemetry directory"))
        );
        assert!(String::from_utf8_lossy(&cov_err_out).contains("WORKSPACE COVERAGE SUMMARY"));
        Ok(())
    }

    #[test]
    fn coverage_gate_failure_takes_precedence_over_telemetry_archive_errors() -> Result<(), String>
    {
        let dir = TestTempDir::new("cov-gate-over-telem")?;
        let full_json = sample_json((100, 100, 0), (20, 20), (80, 80), (12, 12, 0));
        let miss_json = sample_json((100, 99, 1), (20, 20), (80, 80), (12, 12, 0));
        let (repo_dir, cargo_path, log_path, json_path) = install_fake_cargo(&dir, &miss_json)?;
        let xtask_pass_json = dir.write_file("xtask_pass.json", &full_json)?;
        fs::create_dir_all(repo_dir.join("xtask")).map_err(|err| format!("mkdir xtask: {err}"))?;
        fs::write(repo_dir.join("xtask/Cargo.toml"), "[package]\nname = \"xtask\"\n")
            .map_err(|err| format!("write xtask Cargo.toml: {err}"))?;

        let cov_block_dir = dir.path.join("cov-blocked");
        let mut rec = crate::ci_telemetry::CiTelemetryRecorder::start_with(
            &repo_dir,
            "coverage",
            Some(&cov_block_dir),
            |_| Ok(("1".repeat(40), "2".repeat(40))),
            crate::ci_telemetry::WorkflowMetadata::default,
        )?;
        fs::write(cov_block_dir.join("coverage"), b"not-a-dir")
            .map_err(|err| format!("write coverage blocker: {err}"))?;
        // Workspace misses coverage (Ok(Err(gate))) while xtask passes coverage and fails
        // telemetry archival (outer Err): workspace coverage failure must still win.
        let mut envs = base_envs(&log_path, &json_path, "ok");
        clear_target_override_envs(&mut envs);
        envs.push((
            OsString::from("FAKE_CARGO_XTASK_JSON_FILE"),
            xtask_pass_json.as_os_str().to_os_string(),
        ));
        envs.push((OsString::from("NEXTEST_PROFILE"), OsString::from("ci")));
        let mut out = Vec::new();
        let res = super::super::run_with_cargo_and_telemetry(
            &repo_dir,
            &["--fixed".to_owned()],
            Some(OsStr::new("nightly-2026-12-10")),
            cargo_path.as_os_str(),
            &envs,
            &mut out,
            &mut rec,
        );
        assert!(
            res.as_ref().is_err_and(|m| m.contains("workspace coverage gate failed")),
            "expected workspace coverage gate error to take precedence over telemetry errors, got: {res:?}"
        );
        let rendered = String::from_utf8_lossy(&out);
        assert!(rendered.contains("WORKSPACE COVERAGE SUMMARY"));
        assert!(rendered.contains("XTASK COVERAGE SUMMARY"));
        Ok(())
    }
}

#[test]
fn floor_selectors_dispatch_combined_fixed_and_property_suites() {
    use super::{
        WORKSPACE_PROPERTY_COVERAGE_FLOOR, WORKSPACE_PROPERTY_COVERAGE_SLACK_CAP,
        XTASK_PROPERTY_COVERAGE_FLOOR, XTASK_PROPERTY_COVERAGE_SLACK_CAP,
        workspace_floor_for_suite, xtask_floor_for_suite,
    };

    for suite in [CoverageSuite::Combined, CoverageSuite::Fixed] {
        assert_eq!(
            workspace_floor_for_suite(suite),
            ("WORKSPACE_COVERAGE_FLOOR", WORKSPACE_COVERAGE_FLOOR, WORKSPACE_COVERAGE_SLACK_CAP)
        );
        assert_eq!(
            xtask_floor_for_suite(suite),
            ("XTASK_COVERAGE_FLOOR", XTASK_COVERAGE_FLOOR, XTASK_COVERAGE_SLACK_CAP)
        );
    }
    assert_eq!(
        workspace_floor_for_suite(CoverageSuite::Property),
        (
            "WORKSPACE_PROPERTY_COVERAGE_FLOOR",
            WORKSPACE_PROPERTY_COVERAGE_FLOOR,
            WORKSPACE_PROPERTY_COVERAGE_SLACK_CAP,
        )
    );
    assert_eq!(
        xtask_floor_for_suite(CoverageSuite::Property),
        (
            "XTASK_PROPERTY_COVERAGE_FLOOR",
            XTASK_PROPERTY_COVERAGE_FLOOR,
            XTASK_PROPERTY_COVERAGE_SLACK_CAP,
        )
    );
}
