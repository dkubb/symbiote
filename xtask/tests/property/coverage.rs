use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
use std::path::Path;

use proptest::prelude::*;
use serde_json::json;

use super::test_support::{
    build_command_specs, build_xtask_command_specs, evaluate_gate, evaluate_gate_with_floor,
    evaluate_gate_with_floor_and_slack, format_report, format_report_with_floor,
    parse_llvm_cov_totals,
};
use super::{
    CoverageCleanMode, CoverageFloor, CoverageMode, CoverageSlackCap, CoverageSuite,
    CoverageSuiteSelection, CoverageToolchain, CoverageTotals, DEFAULT_COVERAGE_TOOLCHAIN,
    LlvmCovAxisDto, SHARED_TARGET_OVERRIDE_ENVS, WORKSPACE_COVERAGE_FLOOR,
    WORKSPACE_COVERAGE_SLACK_CAP, WORKSPACE_PROPERTY_COVERAGE_FLOOR,
    WORKSPACE_PROPERTY_COVERAGE_SLACK_CAP, XTASK_COVERAGE_FLOOR, XTASK_COVERAGE_SLACK_CAP,
    XTASK_PROPERTY_COVERAGE_FLOOR, XTASK_PROPERTY_COVERAGE_SLACK_CAP, append_uncovered_files,
    build_command_specs_with, build_xtask_command_specs_with, decode_report_stdout,
    has_shared_target_override, lookup_env_override, parse_args, parse_axis_dto,
    parse_llvm_cov_report, parse_profdata_path_from_metadata, remove_stale_profdata_file,
    resolve_coverage_toolchain, resolve_coverage_toolchain_with, run, run_command_stdout,
    run_with_cargo, workspace_floor_for_suite, xtask_floor_for_suite,
};
use crate::domain::{AxisCounts, CoverageAxis};

struct FailOnReport {
    fail_on: usize,
    calls: usize,
}

impl io::Write for FailOnReport {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.calls += 1;
        if self.calls >= self.fail_on {
            Err(io::Error::other("write error"))
        } else {
            Ok(buf.len())
        }
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(unix)]
fn write_script(path: &Path, body: &str) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt as _;
    fs::write(path, body).map_err(|e| e.to_string())?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).map_err(|e| e.to_string())
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(6))]

    #[test]
    fn coverage_args_toolchain_specs_gate_and_report_formatting_preserve_contracts(
        suite_idx in 0usize..3,
        mode_idx in 0usize..3,
        cov in 1u64..100,
        miss in 0u64..10,
    ) {
        let suite = CoverageSuite::members()[suite_idx];
        let mode = CoverageMode::members()[mode_idx];

        // Floor selectors
        prop_assert_eq!(
            workspace_floor_for_suite(CoverageSuite::Combined),
            ("WORKSPACE_COVERAGE_FLOOR", WORKSPACE_COVERAGE_FLOOR, WORKSPACE_COVERAGE_SLACK_CAP)
        );
        prop_assert_eq!(
            workspace_floor_for_suite(CoverageSuite::Fixed),
            ("WORKSPACE_COVERAGE_FLOOR", WORKSPACE_COVERAGE_FLOOR, WORKSPACE_COVERAGE_SLACK_CAP)
        );
        prop_assert_eq!(
            workspace_floor_for_suite(CoverageSuite::Property),
            (
                "WORKSPACE_PROPERTY_COVERAGE_FLOOR",
                WORKSPACE_PROPERTY_COVERAGE_FLOOR,
                WORKSPACE_PROPERTY_COVERAGE_SLACK_CAP,
            )
        );
        prop_assert_eq!(
            xtask_floor_for_suite(CoverageSuite::Combined),
            ("XTASK_COVERAGE_FLOOR", XTASK_COVERAGE_FLOOR, XTASK_COVERAGE_SLACK_CAP)
        );
        prop_assert_eq!(
            xtask_floor_for_suite(CoverageSuite::Property),
            (
                "XTASK_PROPERTY_COVERAGE_FLOOR",
                XTASK_PROPERTY_COVERAGE_FLOOR,
                XTASK_PROPERTY_COVERAGE_SLACK_CAP,
            )
        );

        // Specs builders across all suites and external-binary modes
        for has_prop_bin in [false, true] {
            let (c1, t1, r1) =
                build_command_specs(DEFAULT_COVERAGE_TOOLCHAIN, suite, has_prop_bin);
            let (c2, t2, r2) =
                build_xtask_command_specs(DEFAULT_COVERAGE_TOOLCHAIN, suite, has_prop_bin);
            prop_assert_eq!(c1.args.contains(&OsString::from("--workspace")), true);
            prop_assert_eq!(
                t1.args.contains(&OsString::from("-E")),
                suite != CoverageSuite::Combined
            );
            prop_assert_eq!(r1.args.contains(&OsString::from("--summary-only")), true);
            prop_assert_eq!(c2.args.contains(&OsString::from("xtask/Cargo.toml")), true);
            prop_assert_eq!(
                t2.args.contains(&OsString::from("-E")),
                suite != CoverageSuite::Combined
            );
            prop_assert_eq!(r2.args.contains(&OsString::from("xtask/Cargo.toml")), true);

            let (c1_prof, _, _) = build_command_specs_with(
                OsStr::new("cargo"),
                DEFAULT_COVERAGE_TOOLCHAIN,
                suite,
                CoverageCleanMode::ProfrawOnly,
                has_prop_bin,
                &[],
            );
            let (c2_prof, _, _) = build_xtask_command_specs_with(
                OsStr::new("cargo"),
                DEFAULT_COVERAGE_TOOLCHAIN,
                suite,
                CoverageCleanMode::ProfrawOnly,
                has_prop_bin,
                &[],
            );
            prop_assert!(c1_prof.args.contains(&OsString::from("--profraw-only")));
            prop_assert!(!c1_prof.args.contains(&OsString::from("--workspace")));
            prop_assert!(c2_prof.args.contains(&OsString::from("--profraw-only")));
        }

        // parse_args: every valid mode & suite flag + duplicates + missing value + unknown flag
        prop_assert!(parse_args(&[]).is_ok());
        prop_assert!(parse_args(&["--floor".to_owned(), "--fixed".to_owned()]).is_ok());
        prop_assert!(parse_args(&["--report-only".to_owned(), "--property".to_owned()]).is_ok());
        prop_assert!(parse_args(&["--allow-below".to_owned(), "--combined".to_owned()]).is_ok());
        prop_assert!(parse_args(&["--both".to_owned()]).is_ok());
        for &selection in CoverageSuiteSelection::members() {
            prop_assert!(parse_args(&["--suite".to_owned(), selection.as_str().to_owned()]).is_ok());
            let eq_suite = format!("--suite={}", selection.as_str());
            prop_assert!(parse_args(&[eq_suite]).is_ok());
        }

        let bad_args: &[&[&str]] = &[
            &["--floor", "--floor"],
            &["--floor", "--report-only"],
            &["--combined", "--combined"],
            &["--fixed", "--fixed"],
            &["--fixed", "--property"],
            &["--both", "--fixed"],
            &["--both", "--both"],
            &["--suite"],
            &["--suite", "invalid"],
            &["--suite=invalid"],
            &["--fixed", "--suite=property"],
            &["--fixed", "--suite", "property"],
            &["--unknown"],
        ];
        for case in bad_args {
            let owned: Vec<String> = case.iter().map(|s| (*s).to_owned()).collect();
            prop_assert!(parse_args(&owned).is_err());
        }

        // resolve_coverage_toolchain & invalid UTF-8 / invalid chars / invalid default
        prop_assert!(resolve_coverage_toolchain(None).is_ok());
        prop_assert!(resolve_coverage_toolchain(Some(OsStr::new("nightly-2026-12-09"))).is_ok());
        prop_assert!(resolve_coverage_toolchain(Some(OsStr::new("bad toolchain!"))).is_err());
        prop_assert!(resolve_coverage_toolchain_with(None, "bad default!").is_err());
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt as _;
            let bad_os = OsStr::from_bytes(&[0xff, 0xfe]);
            prop_assert!(resolve_coverage_toolchain(Some(bad_os)).is_err());
        }

        // decode_report_stdout & parse_axis_dto & parse_llvm_cov_totals
        let empty_obj = b"{}".to_vec();
        prop_assert!(decode_report_stdout(empty_obj).is_ok());
        prop_assert!(decode_report_stdout(vec![0xff, 0xfe]).is_err());
        let bad_dto_1 = LlvmCovAxisDto { count: 5, covered: 3, notcovered: Some(1) };
        let bad_dto_2 = LlvmCovAxisDto { count: 5, covered: 6, notcovered: None };
        prop_assert!(parse_axis_dto(bad_dto_1, CoverageAxis::Regions).is_err());
        prop_assert!(parse_axis_dto(bad_dto_2, CoverageAxis::Lines).is_err());
        prop_assert!(parse_llvm_cov_totals("not-json").is_err());
        let empty_data = r#"{"data":[]}"#;
        prop_assert!(parse_llvm_cov_totals(empty_data).is_err());
        for bad_axis in ["regions", "functions", "lines", "branches"] {
            let mut totals_obj = json!({
                "regions": {"count": 10, "covered": 10, "notcovered": 0},
                "functions": {"count": 10, "covered": 10, "notcovered": 0},
                "lines": {"count": 10, "covered": 10, "notcovered": 0},
                "branches": {"count": 10, "covered": 10, "notcovered": 0},
            });
            totals_obj[bad_axis] = json!({"count": 1, "covered": 2});
            let bad_doc = json!({"data": [{"totals": totals_obj}]}).to_string();
            prop_assert!(parse_llvm_cov_totals(&bad_doc).is_err());
        }
        let ovf_doc = json!({"data": [
            {"totals": {"regions":{"count":u64::MAX,"covered":u64::MAX},"functions":{"count":1,"covered":1},"lines":{"count":1,"covered":1},"branches":{"count":1,"covered":1}}},
            {"totals": {"regions":{"count":1,"covered":1},"functions":{"count":1,"covered":1},"lines":{"count":1,"covered":1},"branches":{"count":1,"covered":1}}}
        ]}).to_string();
        prop_assert!(parse_llvm_cov_totals(&ovf_doc).is_err());

        // parse_llvm_cov_report with covered and uncovered files (with & without `notcovered`)
        let rep_json = json!({"data": [{
            "files": [
                {"filename": "src/clean.rs", "summary": {
                    "regions": {"count": 5, "covered": 5, "notcovered": 0},
                    "functions": {"count": 1, "covered": 1},
                    "lines": {"count": 5, "covered": 5},
                    "branches": {"count": 2, "covered": 2, "notcovered": 0}
                }},
                {"filename": "src/miss.rs", "summary": {
                    "regions": {"count": 5, "covered": 4, "notcovered": 1},
                    "functions": {"count": 1, "covered": 1},
                    "lines": {"count": 5, "covered": 4},
                    "branches": {"count": 2, "covered": 1}
                }}
            ],
            "totals": {
                "regions": {"count": cov + miss, "covered": cov, "notcovered": miss},
                "functions": {"count": cov, "covered": cov, "notcovered": 0},
                "lines": {"count": cov + miss, "covered": cov, "notcovered": miss},
                "branches": {"count": cov, "covered": cov, "notcovered": 0}
            }
        }]}).to_string();
        let parsed_rep = parse_llvm_cov_report(&rep_json);
        prop_assert!(parsed_rep.is_ok());
        if let Ok((totals, uncovered)) = parsed_rep {
            prop_assert_eq!(uncovered.len(), 1);
            let tc = CoverageToolchain::try_new(DEFAULT_COVERAGE_TOOLCHAIN.to_owned());
            if let Ok(tc) = tc {
                let r_def = format_report(totals, suite, mode, &tc);
                let r_flr = format_report_with_floor(
                    totals,
                    suite,
                    CoverageMode::Floor,
                    &tc,
                    CoverageFloor::from_limits(miss + 5, 5, miss + 5, 5),
                );
                prop_assert!(r_flr.contains("ratchet"));
                let r_exact_flr = format_report_with_floor(
                    totals,
                    suite,
                    CoverageMode::Floor,
                    &tc,
                    CoverageFloor::from_limits(miss, 0, miss, 0),
                );
                prop_assert!(!r_exact_flr.contains("ratchet"));
                let with_unc = append_uncovered_files(r_def.clone(), &uncovered);
                prop_assert!(with_unc.contains("Uncovered files:"));
                let without_unc = append_uncovered_files(r_def, &[]);
                prop_assert!(!without_unc.contains("Uncovered files:"));
            }

            // evaluate_gate*: vacuous, ReportOnly, Strict ok/err, Floor ok/regressed/slack-exceeded
            prop_assert!(evaluate_gate(CoverageTotals::zero(), CoverageMode::ReportOnly).is_err());
            if let Ok(one) = AxisCounts::try_new(1, 1, 0) {
                let partial_vac = CoverageTotals::new(one, AxisCounts::zero(), one, one);
                prop_assert!(evaluate_gate(partial_vac, CoverageMode::Strict).is_err());
                let perfect = CoverageTotals::new(one, one, one, one);
                prop_assert!(evaluate_gate(perfect, CoverageMode::Strict).is_ok());
                prop_assert!(evaluate_gate(perfect, CoverageMode::ReportOnly).is_ok());
                prop_assert!(evaluate_gate_with_floor(perfect, CoverageMode::Floor, CoverageFloor::from_limits(0, 0, 0, 0)).is_ok());
                // Excess slack on Floor
                prop_assert!(
                    evaluate_gate_with_floor_and_slack(
                        perfect,
                        CoverageMode::Floor,
                        CoverageFloor::from_limits(50, 0, 0, 0),
                        CoverageSlackCap::from_limits(5, 5, 5, 5),
                    )
                    .is_err()
                );
            }
            if let (Ok(m_axis), Ok(ok_axis)) = (AxisCounts::try_new(10, 8, 2), AxisCounts::try_new(10, 10, 0)) {
                let missed_t = CoverageTotals::new(m_axis, ok_axis, m_axis, ok_axis);
                prop_assert!(evaluate_gate(missed_t, CoverageMode::Strict).is_err());
                prop_assert!(evaluate_gate_with_floor(missed_t, CoverageMode::Floor, CoverageFloor::from_limits(1, 0, 5, 0)).is_err());
            }
        }
    }

    #[test]
    fn run_with_cargo_exercises_workspace_and_xtask_pipelines_and_failure_modes(
        tag in "[a-z0-9]{3,8}",
    ) {
        let tmp = std::env::temp_dir().join(format!(
            "xtask-cov-prop-{}-{tag}",
            std::process::id()
        ));
        drop(fs::remove_dir_all(&tmp));
        prop_assert!(fs::create_dir_all(&tmp).is_ok());

        // Top-level run() fails cleanly on invalid args
        prop_assert!(run(&tmp, &["--bad".to_owned()]).is_err());

        let mut buf = Vec::new();
        prop_assert!(run_with_cargo(&tmp, &["--bad".to_owned()], None, OsStr::new("cargo"), &[], &mut buf).is_err());
        prop_assert!(run_with_cargo(&tmp, &[], Some(OsStr::new("bad!")), OsStr::new("cargo"), &[], &mut buf).is_err());
        // Missing root Cargo.toml fails closed before spawning cargo.
        prop_assert!(run_with_cargo(&tmp, &[], None, OsStr::new("cargo"), &[], &mut buf).is_err());
        prop_assert!(fs::write(tmp.join("Cargo.toml"), "[workspace]\nmembers = []\n").is_ok());
        prop_assert!(
            run_with_cargo(
                &tmp,
                &[],
                None,
                OsStr::new("/nonexistent/symbiote-missing-cargo"),
                &[],
                &mut buf,
            )
            .is_err()
        );
        let (_, _, miss_rep_spec) =
            build_command_specs(DEFAULT_COVERAGE_TOOLCHAIN, CoverageSuite::Combined, false);
        let mut missing_spec = miss_rep_spec;
        missing_spec.program = OsString::from("/nonexistent/symbiote-missing-cargo");
        prop_assert!(run_command_stdout(&tmp, &missing_spec).is_err());

        #[cfg(unix)]
        {
            let clean_json = json!({"data": [{"totals": {
                "regions": {"count": 10, "covered": 10, "notcovered": 0},
                "functions": {"count": 5, "covered": 5, "notcovered": 0},
                "lines": {"count": 10, "covered": 10, "notcovered": 0},
                "branches": {"count": 4, "covered": 4, "notcovered": 0}
            }}]}).to_string();
            let miss_json = json!({"data": [{"totals": {
                "regions": {"count": 10, "covered": 9, "notcovered": 1},
                "functions": {"count": 5, "covered": 5, "notcovered": 0},
                "lines": {"count": 10, "covered": 9, "notcovered": 1},
                "branches": {"count": 4, "covered": 4, "notcovered": 0}
            }}]}).to_string();
            let clean_f = tmp.join("clean.json");
            let miss_f = tmp.join("miss.json");
            prop_assert!(fs::write(&clean_f, &clean_json).is_ok());
            prop_assert!(fs::write(&miss_f, &miss_json).is_ok());

            // Script that checks env `FAIL_STEP` (`clean`, `nextest`, `report`, `x_clean`, `x_nextest`, `x_report`, `bad_json`, `ws_miss`)
            let args_log = tmp.join("args.log");
            let script = tmp.join("fake_cargo.sh");
            let body = format!(
                "#!/bin/sh\n\
                printf '%s\\n' \"$*\" >> \"{}\"\n\
                if [ \"$1\" = \"metadata\" ]; then\n\
                  if [ \"$FAIL_STEP\" = \"metadata\" ]; then exit 6; fi\n\
                  is_xtask=0\n\
                  for a in \"$@\"; do [ \"$a\" = \"xtask/Cargo.toml\" ] && is_xtask=1; done\n\
                  if [ \"$is_xtask\" = \"1\" ]; then\n\
                    printf '{{\"target_directory\":\"%s/xtask/target\",\"workspace_root\":\"%s/xtask\"}}\\n' \"$PWD\" \"$PWD\"\n\
                  else\n\
                    printf '{{\"target_directory\":\"%s/target\",\"workspace_root\":\"%s\"}}\\n' \"$PWD\" \"$PWD\"\n\
                  fi\n\
                  exit 0\n\
                fi\n\
                sub=\"$2\"\n\
                is_xtask=0\n\
                for a in \"$@\"; do [ \"$a\" = \"xtask/Cargo.toml\" ] && is_xtask=1; done\n\
                if [ \"$is_xtask\" = \"0\" ] && [ \"$FAIL_STEP\" = \"$sub\" ]; then echo \"fail $sub\" >&2; exit 1; fi\n\
                if [ \"$is_xtask\" = \"1\" ] && [ \"$FAIL_STEP\" = \"x_$sub\" ]; then echo \"fail x_$sub\" >&2; exit 1; fi\n\
                if [ \"$sub\" = \"report\" ]; then\n\
                  if [ \"$FAIL_STEP\" = \"ws_stderr\" ]; then echo \"warn\" >&2; fi\n\
                  if [ \"$FAIL_STEP\" = \"bad_json\" ] && [ \"$is_xtask\" = \"0\" ]; then echo '{{bad'; exit 0; fi\n\
                  if [ \"$FAIL_STEP\" = \"x_bad_json\" ] && [ \"$is_xtask\" = \"1\" ]; then echo '{{bad'; exit 0; fi\n\
                  if [ \"$FAIL_STEP\" = \"ws_miss\" ] && [ \"$is_xtask\" = \"0\" ]; then cat \"{}\"; exit 0; fi\n\
                  if [ \"$FAIL_STEP\" = \"ws_prop_miss\" ] && [ \"$is_xtask\" = \"0\" ] && grep -q 'llvm-cov clean --profraw-only' \"{}\"; then cat \"{}\"; exit 0; fi\n\
                  cat \"{}\"\n\
                fi\n\
                exit 0\n",
                args_log.display(),
                miss_f.display(),
                args_log.display(),
                miss_f.display(),
                clean_f.display(),
            );
            prop_assert!(write_script(&script, &body).is_ok());

            // 1) Repo WITHOUT xtask/Cargo.toml -> Ok (covers `else { Ok(()) }` branch!) + stderr note + clean/nextest/report/bad_json/write failures
            prop_assert!(
                run_with_cargo(
                    &tmp,
                    &[],
                    None,
                    script.as_os_str(),
                    &[(OsString::from("FAIL_STEP"), OsString::from("ws_stderr"))],
                    &mut buf,
                )
                .is_ok()
            );
            let mut fail_w1 = FailOnReport { fail_on: 1, calls: 0 };
            prop_assert!(
                run_with_cargo(&tmp, &[], None, script.as_os_str(), &[], &mut fail_w1).is_err()
            );
            for step in ["clean", "nextest", "report", "bad_json", "ws_miss"] {
                prop_assert!(
                    run_with_cargo(
                        &tmp,
                        &[],
                        None,
                        script.as_os_str(),
                        &[(OsString::from("FAIL_STEP"), OsString::from(step))],
                        &mut buf,
                    )
                    .is_err()
                );
            }

            // 2) Repo WITH xtask/Cargo.toml -> Ok (including `--suite both` profraw-only + targeted profdata cleanup) + property miss + x_clean/x_nextest/x_report/x_bad_json/2nd write failures
            let ws_name = tmp.file_name().and_then(OsStr::to_str).unwrap_or("tmp");
            prop_assert!(fs::create_dir_all(tmp.join("xtask/target/llvm-cov-target")).is_ok());
            prop_assert!(fs::create_dir_all(tmp.join("target/llvm-cov-target")).is_ok());
            let ws_pd = tmp.join(format!("target/llvm-cov-target/{ws_name}.profdata"));
            let ws_other_pd = tmp.join("target/llvm-cov-target/other.profdata");
            prop_assert!(fs::write(&ws_pd, "old").is_ok());
            prop_assert!(fs::write(&ws_other_pd, "keep").is_ok());
            prop_assert!(fs::write(tmp.join("xtask/target/llvm-cov-target/xtask.profdata"), "old").is_ok());
            prop_assert!(fs::write(tmp.join("xtask/Cargo.toml"), "[package]\nname=\"xtask\"\n").is_ok());
            prop_assert!(run_with_cargo(&tmp, &[], None, script.as_os_str(), &[], &mut buf).is_ok());

            // Exercise metadata parsing, env isolation, and targeted profdata removal error paths
            let sample_meta = json!({
                "target_directory": tmp.join("t").display().to_string(),
                "workspace_root": tmp.display().to_string(),
            })
            .to_string();
            prop_assert_eq!(
                parse_profdata_path_from_metadata(&tmp, &sample_meta, Some(OsStr::new("/custom/cov"))),
                Ok(std::path::PathBuf::from(format!("/custom/cov/{ws_name}.profdata")))
            );
            prop_assert_eq!(
                parse_profdata_path_from_metadata(&tmp, &sample_meta, Some(OsStr::new("rel-cov"))),
                Ok(tmp.join(format!("rel-cov/{ws_name}.profdata")))
            );
            prop_assert_eq!(
                parse_profdata_path_from_metadata(&tmp, &sample_meta, Some(OsStr::new(""))),
                Ok(tmp.join(format!("t/llvm-cov-target/{ws_name}.profdata")))
            );
            let bad_meta = "{bad";
            let root_meta = r#"{"target_directory":"/t","workspace_root":"/"}"#;
            prop_assert!(parse_profdata_path_from_metadata(&tmp, bad_meta, None).is_err());
            prop_assert!(parse_profdata_path_from_metadata(&tmp, root_meta, None).is_err());
            let env_pair = [(OsString::from("CARGO_TARGET_DIR"), OsString::from("/ov"))];
            prop_assert_eq!(
                lookup_env_override(&env_pair, "CARGO_TARGET_DIR"),
                Some(OsString::from("/ov"))
            );
            prop_assert_eq!(
                lookup_env_override(&[], "SYMBIOTE_UNSET_COV_ENV_FOR_TEST"),
                None
            );
            let clean_env: Vec<(OsString, OsString)> = SHARED_TARGET_OVERRIDE_ENVS
                .iter()
                .map(|&k| (OsString::from(k), OsString::new()))
                .collect();
            prop_assert!(!has_shared_target_override(&clean_env));
            for &key in SHARED_TARGET_OVERRIDE_ENVS {
                let mut with_one = clean_env.clone();
                with_one.push((OsString::from(key), OsString::from("/tmp/shared")));
                prop_assert!(has_shared_target_override(&with_one));
            }
            prop_assert!(remove_stale_profdata_file(&tmp.join("missing.profdata")).is_ok());

            prop_assert!(fs::write(&args_log, "").is_ok());
            prop_assert!(
                run_with_cargo(
                    &tmp,
                    &["--suite".to_owned(), "both".to_owned()],
                    None,
                    script.as_os_str(),
                    &clean_env,
                    &mut buf,
                )
                .is_ok()
            );
            prop_assert!(!ws_pd.exists());
            prop_assert!(ws_other_pd.exists());
            prop_assert!(!tmp.join("xtask/target/llvm-cov-target/xtask.profdata").exists());
            let both_ok = fs::read_to_string(&args_log).is_ok_and(|s| {
                s.contains("llvm-cov clean --profraw-only")
                    && !s.contains("llvm-cov clean --workspace --profraw-only")
                    && s.contains("llvm-cov clean --manifest-path xtask/Cargo.toml --profraw-only")
                    && s.lines().count() == 14
            });
            prop_assert!(both_ok);

            // Workspace fixed pass + workspace property miss fails closed (both unshared and shared-override skip)
            prop_assert!(fs::write(&args_log, "").is_ok());
            let mut ws_prop_miss_env = clean_env.clone();
            ws_prop_miss_env.push((OsString::from("FAIL_STEP"), OsString::from("ws_prop_miss")));
            prop_assert!(
                run_with_cargo(
                    &tmp,
                    &["--both".to_owned()],
                    None,
                    script.as_os_str(),
                    &ws_prop_miss_env,
                    &mut buf,
                )
                .is_err()
            );
            let mut shared_ws_miss_env = clean_env.clone();
            shared_ws_miss_env.push((OsString::from("FAIL_STEP"), OsString::from("ws_miss")));
            shared_ws_miss_env
                .push((OsString::from("CARGO_LLVM_COV_TARGET_DIR"), OsString::from(".")));
            prop_assert!(fs::write(&args_log, "").is_ok());
            prop_assert!(
                run_with_cargo(
                    &tmp,
                    &["--both".to_owned()],
                    None,
                    script.as_os_str(),
                    &shared_ws_miss_env,
                    &mut buf,
                )
                .is_err()
            );
            let skipped_xtask =
                fs::read_to_string(&args_log).is_ok_and(|s| !s.contains("xtask/Cargo.toml"));
            prop_assert!(skipped_xtask);

            // Metadata failure and blocked `.profdata` removal both abort `--both`
            let mut meta_fail_env = clean_env.clone();
            meta_fail_env.push((OsString::from("FAIL_STEP"), OsString::from("metadata")));
            prop_assert!(
                run_with_cargo(
                    &tmp,
                    &["--both".to_owned()],
                    None,
                    script.as_os_str(),
                    &meta_fail_env,
                    &mut buf,
                )
                .is_err()
            );
            prop_assert!(fs::create_dir_all(&ws_pd).is_ok());
            prop_assert!(
                run_with_cargo(
                    &tmp,
                    &["--both".to_owned()],
                    None,
                    script.as_os_str(),
                    &clean_env,
                    &mut buf,
                )
                .is_err()
            );
            drop(fs::remove_dir_all(&ws_pd));
            let mut fail_w2 = FailOnReport { fail_on: 2, calls: 0 };
            prop_assert!(
                run_with_cargo(&tmp, &[], None, script.as_os_str(), &[], &mut fail_w2).is_err()
            );
            for step in ["x_clean", "x_nextest", "x_report", "x_bad_json"] {
                prop_assert!(
                    run_with_cargo(
                        &tmp,
                        &[],
                        None,
                        script.as_os_str(),
                        &[(OsString::from("FAIL_STEP"), OsString::from(step))],
                        &mut buf,
                    )
                    .is_err()
                );
            }
            // 3) Manifest detection for external `[[test]] name = "property"` with exact emitted filters + parse errors
            prop_assert!(fs::create_dir_all(tmp.join("crates/demo/tests/property")).is_ok());
            prop_assert!(fs::create_dir_all(tmp.join("crates/later")).is_ok());
            prop_assert!(
                fs::write(tmp.join("Cargo.toml"), "[workspace]\nmembers = [\"crates/demo\"]\n")
                    .is_ok()
            );
            prop_assert!(
                fs::write(
                    tmp.join("crates/demo/Cargo.toml"),
                    "[package]\nname = \"demo\"\n[[test]]\nname = \"unit\"\npath = \"tests/unit/main.rs\"\n",
                )
                .is_ok()
            );
            prop_assert!(fs::write(tmp.join("crates/demo/tests/property/main.rs"), "").is_ok());
            prop_assert!(fs::write(&args_log, "").is_ok());
            prop_assert!(
                run_with_cargo(&tmp, &["--property".to_owned()], None, script.as_os_str(), &[], &mut buf)
                    .is_ok()
            );
            let undeclared_ok = fs::read_to_string(&args_log).is_ok_and(|s| {
                s.contains("-E test(/(^|::)proptests::/)") && !s.contains("binary(=property)")
            });
            prop_assert!(undeclared_ok);

            // Asymmetric: workspace declares `property`, xtask does not.
            prop_assert!(
                fs::write(
                    tmp.join("crates/demo/Cargo.toml"),
                    "[package]\nname = \"demo\"\n[[test]]\nname = \"property\"\npath = \"tests/custom.rs\"\n",
                )
                .is_ok()
            );
            prop_assert!(fs::write(&args_log, "").is_ok());
            prop_assert!(
                run_with_cargo(&tmp, &["--fixed".to_owned()], None, script.as_os_str(), &[], &mut buf)
                    .is_ok()
            );
            let asym_ok = fs::read_to_string(&args_log).is_ok_and(|s| {
                s.contains("--workspace --all-targets --branch --no-report -E not (binary(=property) | test(/(^|::)proptests::/))")
                    && s.contains("--manifest-path xtask/Cargo.toml --config-file xtask/.config/nextest.toml --all-targets --branch --no-report -E not test(/(^|::)proptests::/)")
            });
            prop_assert!(asym_ok);

            // Symmetric: xtask also declares `property`.
            prop_assert!(
                fs::write(
                    tmp.join("xtask/Cargo.toml"),
                    "[package]\nname = \"xtask\"\n[[test]]\nname = \"property\"\npath = \"tests/custom_x.rs\"\n",
                )
                .is_ok()
            );
            prop_assert!(fs::write(&args_log, "").is_ok());
            prop_assert!(
                run_with_cargo(&tmp, &["--fixed".to_owned()], None, script.as_os_str(), &[], &mut buf)
                    .is_ok()
            );
            let sym_ok = fs::read_to_string(&args_log).is_ok_and(|s| {
                s.matches("not (binary(=property) | test(/(^|::)proptests::/))").count() == 2
            });
            prop_assert!(sym_ok);

            // Later malformed member manifest must still error after an earlier match.
            prop_assert!(
                fs::write(
                    tmp.join("Cargo.toml"),
                    "[workspace]\nmembers = [\"crates/demo\", \"crates/later\"]\n",
                )
                .is_ok()
            );
            prop_assert!(fs::write(tmp.join("crates/later/Cargo.toml"), "bad = [toml").is_ok());
            prop_assert!(
                run_with_cargo(&tmp, &[], None, script.as_os_str(), &[], &mut buf).is_err()
            );

            prop_assert!(
                fs::write(
                    tmp.join("Cargo.toml"),
                    "[package]\nname = \"root-only\"\n[[test]]\nname = \"property\"\npath = \"tests/p.rs\"\n",
                )
                .is_ok()
            );
            prop_assert!(run_with_cargo(&tmp, &[], None, script.as_os_str(), &[], &mut buf).is_ok());
            prop_assert!(fs::write(tmp.join("xtask/Cargo.toml"), "bad = [toml").is_ok());
            prop_assert!(
                run_with_cargo(&tmp, &[], None, script.as_os_str(), &[], &mut buf).is_err()
            );
            drop(fs::remove_file(tmp.join("xtask/Cargo.toml")));
            prop_assert!(
                fs::write(tmp.join("Cargo.toml"), "[workspace]\nmembers = [\"crates/demo\"]\n")
                    .is_ok()
            );
            prop_assert!(fs::write(tmp.join("crates/demo/Cargo.toml"), "bad = [toml").is_ok());
            prop_assert!(
                run_with_cargo(&tmp, &[], None, script.as_os_str(), &[], &mut buf).is_err()
            );
            prop_assert!(fs::write(tmp.join("Cargo.toml"), "[package]\nname = \"no-ws\"\n").is_ok());
            prop_assert!(
                run_with_cargo(&tmp, &[], None, script.as_os_str(), &[], &mut buf).is_err()
            );

            // Enabled telemetry error paths in `run_target_suites`: junit prepare failure,
            // missing required junit under `ci`, & coverage summary archive failure.
            prop_assert!(fs::write(tmp.join("Cargo.toml"), "[workspace]\nmembers = []\n").is_ok());
            let junit_block =
                crate::ci_telemetry::nextest_junit_path(&tmp, false, Some(OsStr::new("ci")));
            prop_assert!(fs::create_dir_all(&junit_block).is_ok());
            if let Ok(mut rec) = crate::ci_telemetry::CiTelemetryRecorder::start_with(
                &tmp,
                "coverage",
                Some(&tmp.join("telem-a")),
                |_| Ok(("1".repeat(40), "2".repeat(40))),
                crate::ci_telemetry::WorkflowMetadata::default,
            ) {
                prop_assert!(
                    super::run_with_cargo_and_telemetry(
                        &tmp,
                        &["--fixed".to_owned()],
                        None,
                        script.as_os_str(),
                        &[(OsString::from("NEXTEST_PROFILE"), OsString::from("ci"))],
                        &mut buf,
                        &mut rec,
                    )
                    .is_err()
                );
            }
            drop(fs::remove_dir_all(&junit_block));
            if let Ok(mut rec) = crate::ci_telemetry::CiTelemetryRecorder::start_with(
                &tmp,
                "coverage",
                Some(&tmp.join("telem-missing-junit")),
                |_| Ok(("1".repeat(40), "2".repeat(40))),
                crate::ci_telemetry::WorkflowMetadata::default,
            ) {
                prop_assert!(
                    super::run_with_cargo_and_telemetry(
                        &tmp,
                        &["--fixed".to_owned()],
                        None,
                        script.as_os_str(),
                        &[(OsString::from("NEXTEST_PROFILE"), OsString::from("ci"))],
                        &mut buf,
                        &mut rec,
                    )
                    .is_err()
                );
            }
            let telem_b = tmp.join("telem-b");
            if let Ok(mut rec) = crate::ci_telemetry::CiTelemetryRecorder::start_with(
                &tmp,
                "coverage",
                Some(&telem_b),
                |_| Ok(("1".repeat(40), "2".repeat(40))),
                crate::ci_telemetry::WorkflowMetadata::default,
            ) {
                drop(fs::write(telem_b.join("coverage"), b"not-a-dir"));
                let summary_err = super::run_with_cargo_and_telemetry(
                    &tmp,
                    &["--fixed".to_owned()],
                    None,
                    script.as_os_str(),
                    &[(OsString::from("NEXTEST_PROFILE"), OsString::from("default"))],
                    &mut buf,
                    &mut rec,
                );
                prop_assert!(
                    summary_err
                        .as_ref()
                        .is_err_and(|m| m.contains("failed to create CI telemetry directory"))
                );
            }
        }

        drop(fs::remove_dir_all(&tmp));
    }
}
