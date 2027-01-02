use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use super::{
    ISOLATED_LIB_CHECK_FEATURES, TaskCommand, UNIFIED_CHECK_FEATURES, VerusPackage,
    aggregate_dst_coverage_by_crate, check_no_python, check_rust_hygiene, check_tier0_isolation,
    collect_isolated_manifest_features, collect_manifest_feature_flags, contains_identifier_word,
    discover_isolated_lib_feature_checks, discover_isolated_schemars_test_packages,
    discover_unified_check_features, discover_verus_packages, find_forbidden_tier0_manifest_dep,
    find_rust_hygiene_violations, has_manifest_feature, has_python_shebang, parse_package_name,
    parse_workspace_dependencies, plan_dst_coverage_run_args, plan_lint_invocations,
    plan_test_invocations, resolve_repo_root,
};

static TEST_TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);
const MAX_TEST_TEMP_ATTEMPTS: usize = 64;

pub(crate) struct TestTempDir {
    pub(crate) path: PathBuf,
}

impl TestTempDir {
    pub(crate) fn new(label: &str) -> Result<Self, String> {
        Self::create_in(&std::env::temp_dir(), label, &TEST_TEMP_COUNTER, MAX_TEST_TEMP_ATTEMPTS)
    }

    fn create_in(
        base: &Path,
        label: &str,
        counter: &AtomicU64,
        max_attempts: usize,
    ) -> Result<Self, String> {
        let pid = std::process::id();
        for _ in 0..max_attempts {
            let id = counter.fetch_add(1, Ordering::Relaxed);
            let path = base.join(format!("symbiote-xtask-main-{label}-{pid}-{id}"));
            match fs::create_dir(&path) {
                Ok(()) => return Ok(Self { path }),
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
                Err(err) => {
                    return Err(format!("failed to create temp dir `{}`: {err}", path.display()));
                }
            }
        }
        Err(format!(
            "failed to create exclusive temp dir under `{}` after {max_attempts} attempts",
            base.display()
        ))
    }

    pub(crate) fn write(&self, rel: &str, content: &str) -> Result<(), String> {
        let target = self.path.join(rel);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)
                .map_err(|err| format!("failed to create parent `{}`: {err}", parent.display()))?;
        }
        fs::write(&target, content)
            .map_err(|err| format!("failed to write `{}`: {err}", target.display()))
    }
}

impl Drop for TestTempDir {
    fn drop(&mut self) {
        drop(fs::remove_dir_all(&self.path));
    }
}

#[test]
fn command_wire_round_trip() {
    for &cmd in TaskCommand::members() {
        assert_eq!(TaskCommand::parse(cmd.as_str()), Ok(cmd));
    }
    assert_eq!(TaskCommand::parse("dst"), Ok(TaskCommand::Dst));
    assert_eq!(TaskCommand::parse("gate"), Ok(TaskCommand::Gate));
    assert!(super::is_valid_xtask_command("dst"));
    assert_eq!(TaskCommand::parse("dst-canary"), Ok(TaskCommand::DstCanary));
    assert!(super::is_valid_xtask_command("dst-canary"));
    assert_eq!(TaskCommand::parse("dst-mutants"), Ok(TaskCommand::DstMutants));
    assert!(super::is_valid_xtask_command("dst-mutants"));
    assert_eq!(TaskCommand::parse("pr"), Ok(TaskCommand::Pr));
    assert!(super::is_valid_xtask_command("pr"));
    assert!(TaskCommand::parse("merge-pr").is_err());
    assert!(!super::is_valid_xtask_command("merge-pr"));
    assert_eq!(TaskCommand::parse("ci-fail-fast"), Ok(TaskCommand::CiFailFast));
    assert!(super::is_valid_xtask_command("ci-fail-fast"));
    assert_eq!(TaskCommand::parse("try-reparent"), Ok(TaskCommand::TryReparent));
    assert!(super::is_valid_xtask_command("try-reparent"));
    assert_eq!(TaskCommand::parse("preferences"), Ok(TaskCommand::Preferences));
    assert!(super::is_valid_xtask_command("preferences"));
    assert_eq!(TaskCommand::parse("wt-gc"), Ok(TaskCommand::WtGc));
    assert!(super::is_valid_xtask_command("wt-gc"));
    assert_eq!(TaskCommand::parse("wt-add"), Ok(TaskCommand::WtAdd));
    assert!(super::is_valid_xtask_command("wt-add"));
    super::print_usage();
}

#[test]
fn identifier_word_boundary_matching() {
    assert!(contains_identifier_word("let session_id = 1;", "session_id"));
    assert!(contains_identifier_word("let session_id = 1;", "session"));
    assert!(contains_identifier_word("fn run(session: u64)", "session"));
    assert!(contains_identifier_word("pub struct SessionId(u64);", "session"));
    assert!(contains_identifier_word("pub struct JobId(u64);", "job"));
    assert!(contains_identifier_word("struct Coordinator;", "coordinator"));
    assert!(contains_identifier_word("struct FileEventLogStore;", "event_log"));
    assert!(contains_identifier_word("struct LLMSession;", "llm"));
    assert!(contains_identifier_word("struct LLMSession;", "session"));
    assert!(contains_identifier_word("pub struct Sessions;", "session"));
    assert!(contains_identifier_word("let active_sessions = 1;", "session"));
    assert!(contains_identifier_word("let jobs = vec![];", "job"));
    assert!(contains_identifier_word("struct Coordinators;", "coordinator"));
    assert!(contains_identifier_word("struct EventLogs;", "event_log"));
    assert!(contains_identifier_word("let event_logs = 1;", "event_log"));
    assert!(contains_identifier_word("struct Workflows;", "workflow"));
    assert!(contains_identifier_word("struct Capabilities;", "capability"));
    assert!(contains_identifier_word("struct LLMs;", "llm"));
    assert!(contains_identifier_word("struct LLMsPool;", "llm"));
    assert!(contains_identifier_word("struct LLMIsReady;", "llm"));
    assert!(contains_identifier_word("struct LLMAsInput;", "llm"));
    assert!(contains_identifier_word("struct JOBIsReady;", "job"));
    assert!(!contains_identifier_word("struct HTTPIsReady;", "llm"));
    assert!(!contains_identifier_word("let obsession = 1;", "session"));
    assert!(!contains_identifier_word("let obsessions = 1;", "session"));
    assert!(!contains_identifier_word("struct ObsessionState;", "session"));
    assert!(!contains_identifier_word("let jobless = true;", "job"));
}

#[test]
fn parses_package_name_from_manifest() {
    let toml = "[package]\nname = \"symbiote-petri\"\nversion = \"0.0.0\"\n";
    assert_eq!(parse_package_name(toml).as_deref(), Some("symbiote-petri"));
    assert_eq!(
        parse_package_name("package.name = 'symbiote-dotted'\n").as_deref(),
        Some("symbiote-dotted")
    );
}

#[test]
fn detects_manifest_features_only_in_features_section() {
    let with_serde = "[package]\nname = \"a\"\n[features]\nverus = []\nserde = [\"dep:serde\"]\n[dependencies]\nserde = \"1.0\"\n";
    assert!(has_manifest_feature(with_serde, "serde"));
    assert!(has_manifest_feature(with_serde, "verus"));
    assert!(!has_manifest_feature(with_serde, "schemars"));

    let dep_only = "[package]\nname = \"b\"\n[features]\n# serde = []\nverus = []\n[dependencies]\nserde = \"1.0\"\n";
    assert!(!has_manifest_feature(dep_only, "serde"));
    assert!(has_manifest_feature(dep_only, "verus"));

    let dotted = "package.name = \"c\"\nfeatures.serde = []\n";
    assert!(has_manifest_feature(dotted, "serde"));
}

#[test]
fn discovers_verus_packages_via_structured_toml_metadata() -> Result<(), String> {
    let dir = TestTempDir::new("discover-verus-toml")?;
    dir.write(
            "crates/dotted/Cargo.toml",
            "package.name = \"symbiote-dotted\"\npackage.metadata.verus.verify = true\nfeatures.serde = []\nfeatures.schemars = []\n",
        )?;
    dir.write(
        "crates/commented/Cargo.toml",
        "[package]\nname = \"symbiote-commented\"\n# [package.metadata.verus]\n# verify = true\n",
    )?;
    dir.write(
            "crates/disabled/Cargo.toml",
            "[package]\nname = \"symbiote-disabled\"\n[package.metadata.verus]\nverify = false\n[package.metadata.other]\nverify = true\n",
        )?;
    dir.write(
        "apps/symbiote/Cargo.toml",
        "[package]\nname = \"symbiote\"\n[package.metadata.verus]\nverify = true\n",
    )?;
    assert_eq!(
        discover_verus_packages(&dir.path),
        Ok(vec![
            VerusPackage {
                name: "symbiote".to_owned(),
                has_serde: false,
                has_schemars: false,
                has_routing: false,
            },
            VerusPackage {
                name: "symbiote-dotted".to_owned(),
                has_serde: true,
                has_schemars: true,
                has_routing: false,
            },
        ])
    );

    dir.write("crates/broken/Cargo.toml", "[package\nname = \"oops\"\n")?;
    assert!(discover_verus_packages(&dir.path).is_err());
    Ok(())
}

#[test]
fn collects_unified_check_features_excluding_verus() {
    let toml = "[package]\nname = \"symbiote-demo\"\n[features]\ndefault = []\nverus = [\"verin/verus\"]\nproptest = [\"verin/proptest\"]\nserde = [\"verin/serde\"]\n";
    assert_eq!(
        collect_manifest_feature_flags(toml, UNIFIED_CHECK_FEATURES),
        Ok(vec!["symbiote-demo/proptest".to_owned(), "symbiote-demo/serde".to_owned()])
    );

    let no_matching = "[package]\nname = \"symbiote-none\"\n[features]\nverus = []\n";
    assert_eq!(collect_manifest_feature_flags(no_matching, UNIFIED_CHECK_FEATURES), Ok(Vec::new()));

    let missing_name = "[features]\nproptest = []\n";
    assert!(collect_manifest_feature_flags(missing_name, UNIFIED_CHECK_FEATURES).is_err());

    let repo_root = resolve_repo_root();
    assert!(repo_root.is_ok());
    if let Ok(root) = repo_root {
        let discovered = discover_unified_check_features(&root);
        assert!(discovered.is_ok());
        if let Ok(flags) = discovered {
            assert!(flags.iter().any(|flag| flag == "symbiote-plan/proptest"));
            assert!(flags.iter().any(|flag| flag == "symbiote-petri/proptest"));
            assert!(!flags.iter().any(|flag| flag.ends_with("/verus")));
        }
    }
}

#[test]
fn aggregates_dst_coverage_per_production_crate() -> Result<(), String> {
    let sample = r#"{
        "data": [{
            "files": [
                {
                    "filename": "/repo/crates/symbiote-kernel/src/domain.rs",
                    "summary": {
                        "regions": {"count": 100, "covered": 80, "notcovered": 20, "percent": 80.0},
                        "functions": {"count": 10, "covered": 8, "percent": 80.0},
                        "lines": {"count": 50, "covered": 40, "percent": 80.0},
                        "branches": {"count": 0, "covered": 0, "notcovered": 0, "percent": 0.0}
                    }
                },
                {
                    "filename": "symbiote-kernel/src/state.rs",
                    "summary": {
                        "regions": {"count": 200, "covered": 150, "notcovered": 50, "percent": 75.0},
                        "functions": {"count": 20, "covered": 15, "percent": 75.0},
                        "lines": {"count": 150, "covered": 120, "percent": 80.0}
                    }
                },
                {
                    "filename": "/repo/crates/symbiote-sim/src/oracle.rs",
                    "summary": {
                        "regions": {"count": 300, "covered": 300, "notcovered": 0, "percent": 100.0},
                        "functions": {"count": 30, "covered": 30, "percent": 100.0},
                        "lines": {"count": 200, "covered": 200, "percent": 100.0}
                    }
                },
                {
                    "filename": "/repo/apps/symbiote/src/main.rs",
                    "summary": {
                        "regions": {"count": 50, "covered": 25, "notcovered": 25, "percent": 50.0},
                        "functions": {"count": 5, "covered": 3, "percent": 60.0},
                        "lines": {"count": 40, "covered": 20, "percent": 50.0}
                    }
                }
            ]
        }],
        "type": "llvm.coverage.json.export",
        "version": "3.1.0"
    }"#;
    let rows = aggregate_dst_coverage_by_crate(sample)?;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].0, "symbiote-kernel");
    assert_eq!(
        rows[0].1,
        super::domain::CoverageTotals::new(
            super::domain::AxisCounts::try_new(300, 230, 70).map_err(|e| e.to_string())?,
            super::domain::AxisCounts::try_new(30, 23, 7).map_err(|e| e.to_string())?,
            super::domain::AxisCounts::try_new(200, 160, 40).map_err(|e| e.to_string())?,
            super::domain::AxisCounts::zero(),
        )
    );
    assert_eq!(rows[0].1.axis(super::domain::CoverageAxis::Lines).format_dst_pct(), "80.00%");
    assert_eq!(super::domain::AxisCounts::zero().format_dst_pct(), "100.00%");

    assert!(aggregate_dst_coverage_by_crate("").is_err());
    assert!(aggregate_dst_coverage_by_crate(r#"{"data":[]}"#).is_err());
    assert!(
        aggregate_dst_coverage_by_crate(
            r#"{"data":[{"files":[{"filename":"crates/symbiote-kernel/src/lib.rs","summary":{"regions":{"count":10,"covered":11,"notcovered":0},"functions":{"count":1,"covered":1},"lines":{"count":1,"covered":1}}}]}]}"#
        )
        .is_err()
    );
    Ok(())
}

fn dst_cov_base(tail: &[&str]) -> Vec<String> {
    let mut args = vec![
        "llvm-cov".to_owned(),
        "nextest".to_owned(),
        "--no-report".to_owned(),
        "-p".to_owned(),
        "symbiote-sim".to_owned(),
        "--test".to_owned(),
        "sim_scenarios".to_owned(),
    ];
    args.extend(tail.iter().map(|arg| (*arg).to_owned()));
    args
}

fn owned_args(args: &[&str]) -> Vec<String> {
    args.iter().map(|arg| (*arg).to_owned()).collect()
}

#[test]
fn plans_dst_coverage_nextest_run_args_and_passthrough_flags() {
    assert_eq!(plan_dst_coverage_run_args(&[]), Ok(dst_cov_base(&[])));
    assert_eq!(plan_dst_coverage_run_args(&owned_args(&["sim_01"])), Ok(dst_cov_base(&["sim_01"])));
    assert_eq!(
        plan_dst_coverage_run_args(&owned_args(&["--test-threads=1", "sim_01"])),
        Ok(dst_cov_base(&["--test-threads=1", "sim_01"]))
    );
    assert_eq!(
        plan_dst_coverage_run_args(&owned_args(&["--run-ignored", "all"])),
        Ok(dst_cov_base(&["--run-ignored", "all"]))
    );
    assert_eq!(
        plan_dst_coverage_run_args(&owned_args(&["--ignored"])),
        Ok(dst_cov_base(&["--", "--ignored"]))
    );
    assert_eq!(
        plan_dst_coverage_run_args(&owned_args(&["--", "--ignored"])),
        Ok(dst_cov_base(&["--", "--ignored"]))
    );
    assert_eq!(plan_dst_coverage_run_args(&owned_args(&["--"])), Ok(dst_cov_base(&["--"])));
}

#[test]
fn partitions_mixed_nextest_and_emulated_libtest_arguments() {
    assert_eq!(
        plan_dst_coverage_run_args(&owned_args(&["--test-threads=1", "--ignored"])),
        Ok(dst_cov_base(&["--test-threads=1", "--", "--ignored"]))
    );
    assert_eq!(
        plan_dst_coverage_run_args(&owned_args(&["--run-ignored", "all", "--skip", "sim_01"])),
        Ok(dst_cov_base(&["--run-ignored", "all", "--", "--skip", "sim_01"]))
    );
    assert_eq!(
        plan_dst_coverage_run_args(&owned_args(&["--skip=sim_01"])),
        Ok(dst_cov_base(&["--", "--skip", "sim_01"]))
    );
    assert_eq!(
        plan_dst_coverage_run_args(&owned_args(&["--test-threads", "1", "sim_01", "--exact"])),
        Ok(dst_cov_base(&["--test-threads", "1", "--", "sim_01", "--exact"]))
    );
    assert_eq!(
        plan_dst_coverage_run_args(&owned_args(&["--filter-expr", "test(sim_01)", "--ignored",])),
        Ok(dst_cov_base(&["--filter-expr", "test(sim_01)", "--", "--ignored"]))
    );
    assert_eq!(
        plan_dst_coverage_run_args(&owned_args(&[
            "-E",
            "test(sim_01)",
            "--status-level",
            "pass",
            "--final-status-level",
            "all",
            "--failure-output",
            "immediate",
            "--success-output",
            "never",
            "--retries",
            "0",
            "--no-fail-fast",
            "--fail-fast",
            "--profile",
            "default",
            "--nocapture",
            "--no-capture",
            "--include-ignored",
        ])),
        Ok(dst_cov_base(&[
            "-E",
            "test(sim_01)",
            "--status-level",
            "pass",
            "--final-status-level",
            "all",
            "--failure-output",
            "immediate",
            "--success-output",
            "never",
            "--retries",
            "0",
            "--no-fail-fast",
            "--fail-fast",
            "--profile",
            "default",
            "--nocapture",
            "--no-capture",
            "--",
            "--include-ignored",
        ]))
    );
    assert_eq!(
        plan_dst_coverage_run_args(&owned_args(&["-j1", "-P", "default", "--skip=sim_02"])),
        Ok(dst_cov_base(&["-j1", "-P", "default", "--", "--skip", "sim_02"]))
    );
    assert_eq!(
        plan_dst_coverage_run_args(&owned_args(&[
            "-F",
            "adapters",
            "-Z",
            "panic-abort-tests",
            "--ignored",
        ])),
        Ok(dst_cov_base(&["-F", "adapters", "-Z", "panic-abort-tests", "--", "--ignored"]))
    );
    assert_eq!(
        plan_dst_coverage_run_args(&owned_args(&["-j=1", "-E=test(sim_01)", "--ignored"])),
        Ok(dst_cov_base(&["-j=1", "-E=test(sim_01)", "--", "--ignored"]))
    );
}

#[test]
fn preserves_nextest_0_9_152_value_options_in_dst_coverage() {
    assert_eq!(
        plan_dst_coverage_run_args(&owned_args(
            &["--flaky-result", "fail", "--test-threads", "1",]
        )),
        Ok(dst_cov_base(&["--flaky-result", "fail", "--test-threads", "1"]))
    );
    assert_eq!(
        plan_dst_coverage_run_args(&owned_args(&["--flaky-result", "fail", "--ignored"])),
        Ok(dst_cov_base(&["--flaky-result", "fail", "--", "--ignored"]))
    );
    assert_eq!(
        plan_dst_coverage_run_args(&owned_args(&[
            "--cargo-message-format",
            "json",
            "--user-config-file",
            "user.toml",
            "--rerun",
            "latest",
            "--ignored",
        ])),
        Ok(dst_cov_base(&[
            "--cargo-message-format",
            "json",
            "--user-config-file",
            "user.toml",
            "--rerun",
            "latest",
            "--",
            "--ignored",
        ]))
    );
    assert_eq!(
        plan_dst_coverage_run_args(&owned_args(&["-R", "latest", "--ignored"])),
        Ok(dst_cov_base(&["-R", "latest", "--", "--ignored"]))
    );
    assert_eq!(
        plan_dst_coverage_run_args(&owned_args(&["-vR", "latest.zip", "--ignored"])),
        Ok(dst_cov_base(&["-vR", "latest.zip", "--", "--ignored"]))
    );
    assert_eq!(
        plan_dst_coverage_run_args(&owned_args(&["-Rlatest.zip", "--ignored"])),
        Ok(dst_cov_base(&["-Rlatest.zip", "--", "--ignored"]))
    );
    assert_eq!(
        plan_dst_coverage_run_args(&owned_args(&["--run-id", "latest", "--test-threads", "1",])),
        Ok(dst_cov_base(&["--run-id", "latest", "--test-threads", "1"]))
    );
    assert_eq!(
        plan_dst_coverage_run_args(&owned_args(&["--run-id", "latest", "--ignored"])),
        Ok(dst_cov_base(&["--run-id", "latest", "--", "--ignored"]))
    );
    assert_eq!(
        plan_dst_coverage_run_args(&owned_args(&["--run-id=latest", "--test-threads", "1"])),
        Ok(dst_cov_base(&["--run-id=latest", "--test-threads", "1"]))
    );
    assert_eq!(
        plan_dst_coverage_run_args(&owned_args(&["--run-id"])),
        Err("option `--run-id` requires a value".to_owned())
    );
    assert_eq!(
        plan_dst_coverage_run_args(&owned_args(&["--run-id", "--test-threads", "1"])),
        Err("option `--run-id` requires a value, got `--test-threads`".to_owned())
    );
    assert_eq!(
        plan_dst_coverage_run_args(&owned_args(&["--run-id="])),
        Err("option `--run-id` requires a non-empty value".to_owned())
    );
    assert_eq!(
        plan_dst_coverage_run_args(&owned_args(&["--run-id", ""])),
        Err("option `--run-id` requires a non-empty value".to_owned())
    );
}

#[test]
fn rejects_reuse_build_options_in_dst_coverage() {
    let reuse_build_cases: &[(&[&str], &str)] = &[
        (&["--build-dir-remap"], "--build-dir-remap"),
        (&["--build-dir-remap", "custom-build", "--test-threads", "1"], "--build-dir-remap"),
        (&["--build-dir-remap=custom-build"], "--build-dir-remap"),
        (&["--build-dir-remap="], "--build-dir-remap"),
        (&["--test-threads", "--build-dir-remap"], "--build-dir-remap"),
        (&["--test-threads", "--build-dir-remap=custom-build"], "--build-dir-remap"),
        (&["--target-dir-remap", "custom-target"], "--target-dir-remap"),
        (&["--target-dir-remap=custom-target"], "--target-dir-remap"),
        (&["--test-threads", "--target-dir-remap"], "--target-dir-remap"),
        (&["--workspace-remap", "custom-workspace"], "--workspace-remap"),
        (&["--workspace-remap=custom-workspace"], "--workspace-remap"),
        (&["--test-threads", "--workspace-remap"], "--workspace-remap"),
        (&["--archive-format", "tar-zst"], "--archive-format"),
        (&["--archive-format=tar-zst"], "--archive-format"),
        (&["--test-threads", "--archive-format"], "--archive-format"),
        (&["--extract-to", "extract-dir"], "--extract-to"),
        (&["--extract-to=extract-dir"], "--extract-to"),
        (&["--test-threads", "--extract-to"], "--extract-to"),
        (&["--extract-overwrite"], "--extract-overwrite"),
        (&["--extract-overwrite=true"], "--extract-overwrite"),
        (&["--test-threads", "--extract-overwrite"], "--extract-overwrite"),
        (&["--persist-extract-tempdir"], "--persist-extract-tempdir"),
        (&["--persist-extract-tempdir=true"], "--persist-extract-tempdir"),
        (&["--test-threads", "--persist-extract-tempdir"], "--persist-extract-tempdir"),
    ];

    for (args, expected_selector) in reuse_build_cases {
        let expected_err = format!(
            "`dst-cov` is fixed to `-p symbiote-sim --test sim_scenarios`; target selector `{expected_selector}` is not allowed"
        );
        assert_eq!(
            plan_dst_coverage_run_args(&owned_args(args)),
            Err(expected_err),
            "expected reuse-build rejection for {args:?}"
        );
    }
}

#[test]
fn allows_negative_numeric_thread_counts_in_dst_coverage() {
    assert_eq!(
        plan_dst_coverage_run_args(&owned_args(&["--test-threads", "-1"])),
        Ok(dst_cov_base(&["--test-threads", "-1"]))
    );
    assert_eq!(
        plan_dst_coverage_run_args(&owned_args(&["--test-threads=-1"])),
        Ok(dst_cov_base(&["--test-threads=-1"]))
    );
    assert_eq!(
        plan_dst_coverage_run_args(&owned_args(&["-j", "-1"])),
        Ok(dst_cov_base(&["-j", "-1"]))
    );
    assert_eq!(plan_dst_coverage_run_args(&owned_args(&["-j-1"])), Ok(dst_cov_base(&["-j-1"])));
    assert_eq!(
        plan_dst_coverage_run_args(&owned_args(&["-vj", "-1"])),
        Ok(dst_cov_base(&["-vj", "-1"]))
    );
    assert_eq!(
        plan_dst_coverage_run_args(&owned_args(&["--jobs", "-2"])),
        Ok(dst_cov_base(&["--jobs", "-2"]))
    );
    assert_eq!(
        plan_dst_coverage_run_args(&owned_args(&["--build-jobs", "-1", "--ignored"])),
        Ok(dst_cov_base(&["--build-jobs", "-1", "--", "--ignored"]))
    );

    for (flag, value) in [
        ("--retries", "-1"),
        ("--test-threads", "-"),
        ("--test-threads", "--1"),
        ("-j", "-abc"),
        ("-E", "-1"),
    ] {
        assert_eq!(
            plan_dst_coverage_run_args(&owned_args(&[flag, value])),
            Err(format!("option `{flag}` requires a value, got `{value}`")),
            "expected error for invalid negative option value: [{flag}, {value}]"
        );
    }
}

#[test]
fn preserves_explicit_separator_and_normalizes_trailing_skip() {
    assert_eq!(
        plan_dst_coverage_run_args(&owned_args(&[
            "--test-threads=1",
            "sim_01",
            "--",
            "--skip=sim_02",
            "--ignored",
        ])),
        Ok(dst_cov_base(&["--test-threads=1", "sim_01", "--", "--skip", "sim_02", "--ignored",]))
    );
    assert_eq!(
        plan_dst_coverage_run_args(&owned_args(
            &["--test-threads=1", "--ignored", "--", "sim_01",]
        )),
        Ok(dst_cov_base(&["--test-threads=1", "--", "--ignored", "sim_01"]))
    );
    assert_eq!(
        plan_dst_coverage_run_args(&owned_args(&["sim_01", "--exact", "--", "--ignored"])),
        Ok(dst_cov_base(&["--", "sim_01", "--exact", "--ignored"]))
    );
    assert_eq!(
        plan_dst_coverage_run_args(&owned_args(&["sim_01", "--include-ignored", "--", "--exact",])),
        Ok(dst_cov_base(&["sim_01", "--", "--include-ignored", "--exact"]))
    );
    assert_eq!(
        plan_dst_coverage_run_args(&owned_args(&[
            "sim_01",
            "--include-ignored",
            "--",
            "sim_02",
            "--exact",
        ])),
        Ok(dst_cov_base(&["sim_01", "--", "--include-ignored", "sim_02", "--exact"]))
    );
    assert_eq!(
        plan_dst_coverage_run_args(&owned_args(&["sim_01", "--include-ignored"])),
        Ok(dst_cov_base(&["sim_01", "--", "--include-ignored"]))
    );
    assert_eq!(
        plan_dst_coverage_run_args(&owned_args(&["--exact", "sim_01"])),
        Ok(dst_cov_base(&["--", "sim_01", "--exact"]))
    );
    assert_eq!(
        plan_dst_coverage_run_args(&owned_args(&["-", "--exact"])),
        Ok(dst_cov_base(&["--", "--exact", "--", "-"]))
    );
    assert_eq!(
        plan_dst_coverage_run_args(&owned_args(&["-", "--test-threads=1"])),
        Ok(dst_cov_base(&["--test-threads=1", "-"]))
    );
}

#[test]
fn routes_lone_hyphen_after_second_separator_when_exact_applies() {
    assert_eq!(
        plan_dst_coverage_run_args(&owned_args(&["--exact", "-"])),
        Ok(dst_cov_base(&["--", "--exact", "--", "-"]))
    );
    assert_eq!(
        plan_dst_coverage_run_args(&owned_args(&["sim_01", "-", "--exact"])),
        Ok(dst_cov_base(&["--", "sim_01", "--exact", "--", "-"]))
    );
    assert_eq!(
        plan_dst_coverage_run_args(&owned_args(&["-", "-", "--exact"])),
        Ok(dst_cov_base(&["--", "--exact", "--", "-", "-"]))
    );
    assert_eq!(
        plan_dst_coverage_run_args(&owned_args(&["-", "--test-threads=1", "--exact"])),
        Ok(dst_cov_base(&["--test-threads=1", "--", "--exact", "--", "-"]))
    );
    assert_eq!(
        plan_dst_coverage_run_args(&owned_args(&["-", "--exact", "--", "--ignored"])),
        Ok(dst_cov_base(&["--", "--exact", "--ignored", "--", "-"]))
    );
    assert_eq!(
        plan_dst_coverage_run_args(&owned_args(&["-", "--exact", "--", "sim_01"])),
        Ok(dst_cov_base(&["--", "--exact", "sim_01", "--", "-"]))
    );
    assert_eq!(
        plan_dst_coverage_run_args(&owned_args(&["-", "--exact", "--", "--", "foo"])),
        Ok(dst_cov_base(&["--", "--exact", "--", "-", "foo"]))
    );
    assert_eq!(
        plan_dst_coverage_run_args(&owned_args(&["-", "--exact", "--", "--", "-"])),
        Ok(dst_cov_base(&["--", "--exact", "--", "-", "-"]))
    );
    assert_eq!(
        plan_dst_coverage_run_args(&owned_args(&["-", "--exact", "--", "--"])),
        Ok(dst_cov_base(&["--", "--exact", "--", "-"]))
    );
    assert_eq!(
        plan_dst_coverage_run_args(&owned_args(&[
            "-",
            "--exact",
            "--",
            "--ignored",
            "--",
            "--skip=foo",
        ])),
        Ok(dst_cov_base(&["--", "--exact", "--ignored", "--", "-", "--skip=foo"]))
    );
    assert_eq!(
        plan_dst_coverage_run_args(&owned_args(&[
            "-",
            "--exact",
            "--",
            "--skip=sim_02",
            "--",
            "foo",
        ])),
        Ok(dst_cov_base(&["--", "--exact", "--skip", "sim_02", "--", "-", "foo"]))
    );
    assert_eq!(
        plan_dst_coverage_run_args(&owned_args(&["-", "--include-ignored", "--", "--exact"])),
        Ok(dst_cov_base(&["-", "--", "--include-ignored", "--exact"]))
    );
}

#[test]
fn routes_lone_hyphen_between_separators_after_second_separator() {
    assert_eq!(
        plan_dst_coverage_run_args(&owned_args(&["--exact", "--", "-"])),
        Ok(dst_cov_base(&["--", "--exact", "--", "-"]))
    );
    assert_eq!(
        plan_dst_coverage_run_args(&owned_args(&["--exact", "--", "-", "--", "foo"])),
        Ok(dst_cov_base(&["--", "--exact", "--", "-", "foo"]))
    );
    assert_eq!(
        plan_dst_coverage_run_args(&owned_args(&["--", "-"])),
        Ok(dst_cov_base(&["--", "--", "-"]))
    );
    assert_eq!(
        plan_dst_coverage_run_args(&owned_args(&["--", "-", "--", "foo"])),
        Ok(dst_cov_base(&["--", "--", "-", "foo"]))
    );
    assert_eq!(
        plan_dst_coverage_run_args(&owned_args(&["--", "-", "--exact"])),
        Ok(dst_cov_base(&["--", "--exact", "--", "-"]))
    );
    assert_eq!(
        plan_dst_coverage_run_args(&owned_args(&["--", "--exact", "-", "--", "foo"])),
        Ok(dst_cov_base(&["--", "--exact", "--", "-", "foo"]))
    );
    assert_eq!(
        plan_dst_coverage_run_args(&owned_args(&["-", "--exact", "--", "-", "--", "foo"])),
        Ok(dst_cov_base(&["--", "--exact", "--", "-", "-", "foo"]))
    );
    assert_eq!(
        plan_dst_coverage_run_args(&owned_args(&["-", "--include-ignored", "--", "-", "--exact",])),
        Ok(dst_cov_base(&["-", "--", "--include-ignored", "--exact", "--", "-"]))
    );
    assert_eq!(
        plan_dst_coverage_run_args(&owned_args(&[
            "--",
            "-",
            "sim_01",
            "--skip=sim_02",
            "-",
            "--",
            "--skip=foo",
        ])),
        Ok(dst_cov_base(&["--", "sim_01", "--skip", "sim_02", "--", "-", "-", "--skip=foo"]))
    );
}

#[test]
fn preserves_arguments_verbatim_after_second_separator_in_dst_coverage() {
    assert_eq!(
        plan_dst_coverage_run_args(&owned_args(&["--", "--", "--skip=sim_01"])),
        Ok(dst_cov_base(&["--", "--", "--skip=sim_01"]))
    );
    assert_eq!(
        plan_dst_coverage_run_args(&owned_args(&["--", "--", "--skip"])),
        Ok(dst_cov_base(&["--", "--", "--skip"]))
    );
    assert_eq!(
        plan_dst_coverage_run_args(&owned_args(&["--", "--", "--exact=true"])),
        Ok(dst_cov_base(&["--", "--", "--exact=true"]))
    );
    assert_eq!(
        plan_dst_coverage_run_args(&owned_args(&[
            "--",
            "--skip=sim_01",
            "--",
            "--skip=sim_02",
            "--skip",
        ])),
        Ok(dst_cov_base(&["--", "--skip", "sim_01", "--", "--skip=sim_02", "--skip"]))
    );
    assert_eq!(
        plan_dst_coverage_run_args(&owned_args(&[
            "sim_01",
            "--include-ignored",
            "--",
            "--",
            "--skip=sim_01",
        ])),
        Ok(dst_cov_base(&["sim_01", "--", "--include-ignored", "--", "--skip=sim_01"]))
    );
    assert_eq!(
        plan_dst_coverage_run_args(&owned_args(&["--test-threads", "1", "--", "--"])),
        Ok(dst_cov_base(&["--test-threads", "1", "--", "--"]))
    );
}

#[test]
fn rejects_malformed_dst_coverage_option_values() {
    for invalid in [
        &["--test-threads"][..],
        &["--test-threads="][..],
        &["--test-threads", ""][..],
        &["--test-threads", "--ignored"][..],
        &["--run-ignored"][..],
        &["--run-ignored="][..],
        &["--run-ignored", ""][..],
        &["--flaky-result="][..],
        &["--flaky-result", ""][..],
        &["--filter-expr"][..],
        &["-E"][..],
        &["-E="][..],
        &["-E", ""][..],
        &["-F="][..],
        &["-F", ""][..],
        &["-P="][..],
        &["-P", ""][..],
        &["-j="][..],
        &["-j", ""][..],
        &["-vj="][..],
        &["-R="][..],
        &["-R", ""][..],
        &["-vR="][..],
        &["-Z="][..],
        &["-Z", ""][..],
        &["-vj"][..],
        &["--test-threads", "--", "--ignored"][..],
        &["fail", "--flaky-result"][..],
        &["--cargo-message-format"][..],
        &["--user-config-file"][..],
        &["--rerun"][..],
        &["--run-id"][..],
        &["--run-id="][..],
        &["--run-id", ""][..],
        &["-R"][..],
        &["-vR"][..],
        &["--skip"][..],
        &["--skip="][..],
        &["--skip", ""][..],
        &["--skip", "--ignored"][..],
        &["--skip=--ignored"][..],
        &["--", "--skip"][..],
        &["--", "--skip="][..],
        &["--", "--skip", ""][..],
        &["--ignored=true"][..],
        &["--include-ignored=true"][..],
        &["--exact=true"][..],
        &["--", "--exact=true"][..],
    ] {
        assert!(
            plan_dst_coverage_run_args(&owned_args(invalid)).is_err(),
            "expected error for invalid args: {invalid:?}"
        );
    }
}

#[test]
fn validates_optional_attached_timings_option_in_dst_coverage() {
    assert_eq!(
        plan_dst_coverage_run_args(&owned_args(&["--timings="])),
        Err("option `--timings` requires a non-empty value".to_owned())
    );
    assert_eq!(
        plan_dst_coverage_run_args(&owned_args(&["--timings=", "sim_01"])),
        Err("option `--timings` requires a non-empty value".to_owned())
    );
    assert_eq!(
        plan_dst_coverage_run_args(&owned_args(&["--timings"])),
        Ok(dst_cov_base(&["--timings"]))
    );
    assert_eq!(
        plan_dst_coverage_run_args(&owned_args(&["--timings", "sim_01"])),
        Ok(dst_cov_base(&["--timings", "sim_01"]))
    );
    assert_eq!(
        plan_dst_coverage_run_args(&owned_args(&["--timings", "sim_01", "--test-threads", "1"])),
        Ok(dst_cov_base(&["--timings", "--test-threads", "1", "sim_01"]))
    );
    assert_eq!(
        plan_dst_coverage_run_args(&owned_args(&["--timings", "sim_01", "--exact"])),
        Ok(dst_cov_base(&["--timings", "--", "sim_01", "--exact"]))
    );
    assert_eq!(
        plan_dst_coverage_run_args(&owned_args(&["--timings", "--ignored"])),
        Ok(dst_cov_base(&["--timings", "--", "--ignored"]))
    );
    assert_eq!(
        plan_dst_coverage_run_args(&owned_args(&["--timings=html"])),
        Ok(dst_cov_base(&["--timings=html"]))
    );
    assert_eq!(
        plan_dst_coverage_run_args(&owned_args(&["--timings=html,json", "sim_01", "--ignored"])),
        Ok(dst_cov_base(&["--timings=html,json", "sim_01", "--", "--ignored"]))
    );
    assert_eq!(
            plan_dst_coverage_run_args(&owned_args(&["--timings", "--lib"])),
            Err(
                "`dst-cov` is fixed to `-p symbiote-sim --test sim_scenarios`; target selector `--lib` is not allowed"
                    .to_owned()
            )
        );
}

#[test]
fn rejects_cargo_target_selection_flags_in_dst_coverage() {
    let forbidden_cases: &[(&[&str], &str)] = &[
        (&["--lib"], "--lib"),
        (&["--lib", "max_places_race_rejects_overflow"], "--lib"),
        (&["--bins"], "--bins"),
        (&["--bin", "symbiote"], "--bin"),
        (&["--bin=symbiote"], "--bin"),
        (&["--examples"], "--examples"),
        (&["--example", "demo"], "--example"),
        (&["--example=demo"], "--example"),
        (&["--benches"], "--benches"),
        (&["--bench", "perf"], "--bench"),
        (&["--bench=perf"], "--bench"),
        (&["--tests"], "--tests"),
        (&["--test", "other_suite"], "--test"),
        (&["--test=other_suite"], "--test"),
        (&["--all-targets"], "--all-targets"),
        (&["--workspace"], "--workspace"),
        (&["--all"], "--all"),
        (&["-p", "symbiote-kernel"], "-p"),
        (&["-psymbiote-kernel"], "-p"),
        (&["-vp", "symbiote-kernel"], "-p"),
        (&["--package", "symbiote-kernel"], "--package"),
        (&["--package=symbiote-kernel"], "--package"),
        (&["--manifest-path", "xtask/Cargo.toml"], "--manifest-path"),
        (&["--manifest-path=xtask/Cargo.toml"], "--manifest-path"),
        (&["--exclude", "symbiote-sim"], "--exclude"),
        (&["--exclude=symbiote-sim"], "--exclude"),
        (&["--exclude-from-test", "symbiote-sim"], "--exclude-from-test"),
        (&["--exclude-from-test=symbiote-sim"], "--exclude-from-test"),
        (&["--exclude-from-report", "symbiote-sim"], "--exclude-from-report"),
        (&["--exclude-from-report=symbiote-sim"], "--exclude-from-report"),
        (&["--doc"], "--doc"),
        (&["--doctests"], "--doctests"),
        (&["--dep-coverage", "serde"], "--dep-coverage"),
        (&["--dep-coverage=serde"], "--dep-coverage"),
        (&["--cargo-metadata", "meta.json"], "--cargo-metadata"),
        (&["--archive-file", "suite.tar.zst"], "--archive-file"),
        (&["--nextest-archive-file", "suite.tar.zst"], "--nextest-archive-file"),
        (&["--nextest-archive-file=suite.tar.zst"], "--nextest-archive-file"),
        (&["--test-threads", "--nextest-archive-file=suite.tar.zst"], "--nextest-archive-file"),
        (&["--binaries-metadata", "bins.json"], "--binaries-metadata"),
        (&["--test-threads=1", "--lib", "--", "sim_01"], "--lib"),
        (&["--test-threads", "--lib", "1"], "--lib"),
        (&["--test-threads", "-p", "symbiote-kernel", "1"], "-p"),
        (&["--test-threads", "-psymbiote-kernel", "1"], "-p"),
        (&["-E", "--workspace", "test(sim_01)"], "--workspace"),
        (&["-P", "--manifest-path=xtask/Cargo.toml", "default"], "--manifest-path"),
        (&["--flaky-result", "--lib", "fail"], "--lib"),
        (&["--run-id", "--lib"], "--lib"),
        (&["--run-id", "-p", "symbiote-kernel"], "-p"),
        (&["-R", "-p", "symbiote-kernel"], "-p"),
        (&["-F", "--lib"], "--lib"),
        (&["-Z", "-p", "symbiote-kernel"], "-p"),
        (&["-j", "-p", "symbiote-kernel"], "-p"),
        (&["--jobs", "--lib"], "--lib"),
        (&["--build-jobs", "--workspace"], "--workspace"),
        (&["--cargo-profile", "--lib"], "--lib"),
        (&["--build-dir-remap", "--lib"], "--build-dir-remap"),
        (&["-vj", "-1p"], "-p"),
    ];

    for (args, expected_selector) in forbidden_cases {
        let expected_err = format!(
            "`dst-cov` is fixed to `-p symbiote-sim --test sim_scenarios`; target selector `{expected_selector}` is not allowed"
        );
        assert_eq!(
            plan_dst_coverage_run_args(&owned_args(args)),
            Err(expected_err),
            "expected selector-specific rejection for {args:?}"
        );
    }

    // Attached short values containing `p` must not be confused with `-p`.
    assert_eq!(
        plan_dst_coverage_run_args(&owned_args(&[
            "-Epackage(symbiote-sim)",
            "-Fproptest",
            "-Pspecial",
            "-Rlatest.zip",
            "-vRlatest.zip",
            "-Zpanic-abort-tests",
        ])),
        Ok(dst_cov_base(&[
            "-Epackage(symbiote-sim)",
            "-Fproptest",
            "-Pspecial",
            "-Rlatest.zip",
            "-vRlatest.zip",
            "-Zpanic-abort-tests",
        ]))
    );
}

#[test]
fn hygiene_catches_verus_escapes_without_blocking_event_log_admit() -> Result<(), String> {
    let clean = r#"
            // proof { admit(); assume(false); #[coverage(off)] }
            const FIXTURE: &str = "vstd::prelude::admit(); #[verifier::external_body] #![coverage(off)]";
            pub struct EventLog;
            impl EventLog {
                pub fn admit(&mut self) {}
            }
            pub fn call_method(log: &mut EventLog) { log.admit(); EventLog::admit(log); }
            verus! {
                pub trait HasSpec {
                    spec fn ok_trait_decl(&self) -> int;
                }
                impl EventLog {
                    #[verifier::type_invariant]
                    closed spec fn inv(self) -> bool { true }
                }
            }
        "#;
    assert_eq!(find_rust_hygiene_violations(clean)?, Vec::<String>::new());

    let forbidden_cases = [
        ("free admit", "verus! { proof fn p() { admit(); } }", "`admit`"),
        ("spaced admit", "verus! { proof fn p() { admit (); } }", "`admit`"),
        ("raw admit", "verus! { proof fn p() { r#admit(); } }", "`admit`"),
        ("vstd prelude admit", "verus! { proof fn p() { vstd::prelude::admit(); } }", "`admit`"),
        (
            "vstd pervasive admit",
            "verus! { proof fn p() { vstd::pervasive::admit(); } }",
            "`admit`",
        ),
        ("aliased admit import", "use vstd::prelude::admit as trust;", "`admit`"),
        ("free assume", "verus! { proof fn p() { assume(true); } }", "`assume`"),
        (
            "verus_builtin assume",
            "verus! { proof fn p() { verus_builtin::assume(true); } }",
            "`assume`",
        ),
        (
            "assume_specification",
            "verus! { assume_specification[core::mem::drop](); }",
            "`assume_specification`",
        ),
        ("assume_new", "verus! { proof fn p() { assume_new(); } }", "`assume_new`"),
        ("assume_ wildcard", "verus! { proof fn p() { assume_magic(); } }", "`assume_magic`"),
        ("uninterp", "verus! { uninterp spec fn f() -> int; }", "`uninterp`"),
        ("fndecl", "verus! { fndecl!(fn f() -> int); }", "`fndecl`"),
        ("verus_verify", "use vstd::verus_verify;", "`verus_verify`"),
        (
            "exec_spec_unverified",
            "verus! { exec_spec_unverified! { fn f() {} } }",
            "`exec_spec_unverified`",
        ),
        ("inline_air_stmt", "verus! { inline_air_stmt!(); }", "`inline_air_stmt`"),
        ("axiom fn", "verus! { axiom fn bad(); }", "`axiom fn`"),
        ("axiom proof fn", "verus! { axiom proof fn bad(); }", "`axiom proof`"),
        (
            "bodiless non-trait spec fn",
            "verus! { pub spec fn uninterpreted() -> int; }",
            "bodiless non-trait `spec fn`",
        ),
        ("verifier external", "#[verifier::external] fn f() {}", "`verifier::external`"),
        (
            "verifier external_body",
            "verus! { #[verifier::external_body] fn f() {} }",
            "`verifier::external_body`",
        ),
        (
            "legacy verifier(external_body)",
            "#[verifier(external_body)] fn f() {}",
            "`verifier::external_body`",
        ),
        (
            "verifier external_fn_specification",
            "#[verifier::external_fn_specification] fn f() {}",
            "`verifier::external_fn_specification`",
        ),
        (
            "verifier external_type_specification",
            "#[verifier::external_type_specification] struct S;",
            "`verifier::external_type_specification`",
        ),
        (
            "cfg_attr verifier external_body",
            "#[cfg_attr(verus_keep_ghost, verifier::external_body)] fn f() {}",
            "`verifier::external_body`",
        ),
    ];

    for (label, snippet, expected_needle) in forbidden_cases {
        let violations = find_rust_hygiene_violations(snippet)?;
        assert!(
            violations.iter().any(|v| v.contains(expected_needle)),
            "case `{label}` expected violation containing {expected_needle}, got: {violations:?}"
        );
    }

    assert!(find_rust_hygiene_violations("fn broken(").is_err());
    Ok(())
}

#[test]
fn hygiene_allows_qualified_type_admit_and_rejects_verus_aliases() -> Result<(), String> {
    let allowed = "
            pub fn call_qualified(log: &mut EventLog) {
                EventLog::admit(log);
                symbiote_event_log::EventLog::admit(log);
                EventLog::<u8>::admit(log);
                <EventLog as LogExt>::admit(log);
            }
        ";
    assert_eq!(find_rust_hygiene_violations(allowed)?, Vec::<String>::new());

    for (label, snippet) in [
        (
            "aliased verus prelude as type name",
            "use vstd::prelude as EventLog; fn f() { EventLog::admit(); }",
        ),
        ("aliased vstd crate", "use vstd as v; fn f() { v::pervasive::admit(); }"),
        ("extern crate vstd alias", "extern crate vstd as V; fn f() { V::prelude::admit(); }"),
        ("lowercase module admit", "fn f() { other_mod::admit(); }"),
        ("prelude bare qualifier", "fn f() { prelude::admit(); }"),
    ] {
        let violations = find_rust_hygiene_violations(snippet)?;
        assert!(
            violations.iter().any(|v| v.contains("`admit`")),
            "case `{label}` expected admit violation, got: {violations:?}"
        );
    }
    Ok(())
}

#[test]
fn hygiene_catches_coverage_attributes_and_scans_xtask_root() -> Result<(), String> {
    for (label, snippet) in [
        ("outer coverage(off)", "#[coverage(off)] fn f() {}"),
        ("inner coverage(off)", "#![coverage(off)]\nfn f() {}"),
        ("core coverage(off)", "#[core::coverage(off)] fn f() {}"),
        ("cfg_attr outer coverage(off)", "#[cfg_attr(coverage_nightly, coverage(off))] fn f() {}"),
        ("cfg_attr coverage predicate + off", "#[cfg_attr(coverage, coverage(off))] fn f() {}"),
        ("cfg_attr inner coverage(off)", "#![cfg_attr(all(), core::coverage(off))]\nfn f() {}"),
        ("macro body coverage(off)", "verus! { #[coverage(off)] fn f() {} }"),
    ] {
        let violations = find_rust_hygiene_violations(snippet)?;
        assert!(
            violations.iter().any(|v| v.contains("`coverage(...)`")),
            "case `{label}` expected coverage violation, got: {violations:?}"
        );
    }

    for (label, allowed_snippet) in [
        ("cfg(coverage)", "#[cfg(coverage)] fn f() {}"),
        ("cfg(all(coverage, unix))", "#[cfg(all(coverage, unix))] fn f() {}"),
        ("cfg_attr(coverage, derive(Debug))", "#[cfg_attr(coverage, derive(Debug))] struct S;"),
        ("macro cfg(coverage)", "mark!(cfg(coverage));"),
        ("macro call coverage(x)", "fn f(x: u8) { assert_eq!(coverage(x), 1); }"),
        ("ordinary call coverage(on)", "fn f(on: bool) { coverage(on); }"),
        ("ordinary call coverage(off)", "fn f(off: bool) { coverage(off); }"),
        (
            "ordinary fn verifier(external: bool)",
            "fn verifier(external: bool) { let _ = external; }",
        ),
        ("ordinary path verifier::external()", "fn f() { verifier::external(); }"),
    ] {
        assert_eq!(
            find_rust_hygiene_violations(allowed_snippet)?,
            Vec::<String>::new(),
            "case `{label}` must not trigger forbidden-attribute diagnostics"
        );
    }

    for (label, macro_attr_snippet, expected_needle) in [
        ("macro-nested coverage(off)", "mark!(#[coverage(off)] fn f() {});", "`coverage(...)`"),
        (
            "macro-nested core::coverage(off)",
            "mark!(#[core::coverage(off)] fn f() {});",
            "`coverage(...)`",
        ),
        (
            "macro-nested cfg_attr coverage(off)",
            "mark!(#[cfg_attr(coverage, coverage(off))] fn f() {});",
            "`coverage(...)`",
        ),
        (
            "macro-nested verifier::external_body",
            "mark!(#[verifier::external_body] fn f() {});",
            "`verifier::external_body`",
        ),
        (
            "macro-nested verifier(external_body)",
            "mark!(#[verifier(external_body)] fn f() {});",
            "`verifier::external_body`",
        ),
    ] {
        let violations = find_rust_hygiene_violations(macro_attr_snippet)?;
        assert!(
            violations.iter().any(|v| v.contains(expected_needle)),
            "case `{label}` expected violation containing {expected_needle}, got: {violations:?}"
        );
    }

    let dir = TestTempDir::new("hygiene")?;
    dir.write("xtask/src/fixture.rs", "const TEST_STR: &str = \"#[coverage(off)] admit();\";\n")?;
    assert_eq!(check_rust_hygiene(&dir.path), Ok(()));

    dir.write("xtask/src/escape.rs", "#![coverage(off)]\nfn f() {}\n")?;
    let err = check_rust_hygiene(&dir.path);
    assert!(err.as_ref().is_err_and(|m| m.contains("coverage(...)")));
    Ok(())
}

#[test]
fn hygiene_catches_macro_forwarded_attributes_without_ordinary_false_positives()
-> Result<(), String> {
    for (label, forwarded_snippet, expected_needle) in [
        (
            "macro-forwarded coverage(off)",
            "macro_rules! mark { ($m:meta) => { #[$m] fn f() {} } } mark!(coverage(off));",
            "`coverage(...)`",
        ),
        ("macro-forwarded core::coverage(off)", "mark!(core::coverage(off));", "`coverage(...)`"),
        (
            "macro-forwarded cfg_attr coverage(off)",
            "mark!(cfg_attr(coverage, coverage(off)));",
            "`coverage(...)`",
        ),
        (
            "macro-forwarded verifier::external_body",
            "mark!(verifier::external_body);",
            "`verifier::external_body`",
        ),
        (
            "macro-forwarded verifier(external_body)",
            "mark!(verifier(external_body));",
            "`verifier::external_body`",
        ),
    ] {
        let violations = find_rust_hygiene_violations(forwarded_snippet)?;
        assert!(
            violations.iter().any(|v| v.contains(expected_needle)),
            "case `{label}` expected violation containing {expected_needle}, got: {violations:?}"
        );
    }

    for (label, allowed_snippet) in [
        ("ordinary call coverage(on)", "fn f(on: bool) { coverage(on); }"),
        ("ordinary call coverage(off)", "fn f(off: bool) { coverage(off); }"),
        (
            "ordinary fn verifier(external: bool)",
            "fn verifier(external: bool) { let _ = external; }",
        ),
        ("ordinary path verifier::external()", "fn f() { verifier::external(); }"),
        ("macro call coverage(x)", "fn f(x: u8) { assert_eq!(coverage(x), 1); }"),
        (
            "macro-body fn verifier(external: bool) and call",
            "verus! { fn verifier(external: bool) { let _ = external; } fn f() { verifier::external(); } }",
        ),
    ] {
        assert_eq!(
            find_rust_hygiene_violations(allowed_snippet)?,
            Vec::<String>::new(),
            "case `{label}` must not trigger forbidden-attribute diagnostics"
        );
    }
    Ok(())
}

#[test]
fn hygiene_follows_included_and_path_non_rs_source_files() -> Result<(), String> {
    // 1. Clean include! and #[path = "..."] non-.rs files pass (including cyclic includes and inert stringify!).
    let clean = TestTempDir::new("hygiene-inc-clean")?;
    clean.write(
        "crates/demo/src/lib.rs",
        concat!(
            "#![forbid(unsafe_code)]\n",
            "const IGNORED: &str = \"include!(\\\"missing.inc\\\")\";\n",
            "const INERT: &str = stringify!(include!(\"missing.inc\"));\n",
            "include!(\"a.inc\");\n",
            "#[path = \"helper.inc\"]\n",
            "pub mod helper;\n",
        ),
    )?;
    clean.write("crates/demo/src/a.inc", "pub fn from_a() {}\ninclude!(\"b.inc\");\n")?;
    clean.write("crates/demo/src/b.inc", "include!(\"a.inc\");\n")?;
    clean.write("crates/demo/src/helper.inc", "pub fn ok() {}\n")?;
    assert_eq!(check_rust_hygiene(&clean.path), Ok(()));

    // 2. include!("...") and trailing-comma include!("...",) carrying #[coverage(off)] are caught.
    let cov_inc = TestTempDir::new("hygiene-inc-cov")?;
    cov_inc
        .write("crates/demo/src/lib.rs", "#![forbid(unsafe_code)]\ninclude!(\"hidden.inc\");\n")?;
    cov_inc.write("crates/demo/src/hidden.inc", "#[coverage(off)]\nfn f() {}\n")?;
    let err = check_rust_hygiene(&cov_inc.path);
    assert!(
        err.as_ref().is_err_and(|m| m.contains("hidden.inc") && m.contains("coverage(...)")),
        "expected coverage violation in hidden.inc, got: {err:?}"
    );

    let trailing_comma_inc = TestTempDir::new("hygiene-inc-trailing-comma")?;
    trailing_comma_inc
        .write("crates/demo/src/lib.rs", "#![forbid(unsafe_code)]\ninclude!(\"hidden.inc\",);\n")?;
    trailing_comma_inc.write("crates/demo/src/hidden.inc", "#[coverage(off)]\nfn f() {}\n")?;
    let err = check_rust_hygiene(&trailing_comma_inc.path);
    assert!(
        err.as_ref().is_err_and(|m| m.contains("hidden.inc") && m.contains("coverage(...)")),
        "expected trailing-comma include! violation in hidden.inc, got: {err:?}"
    );

    let manifest_env_inc = TestTempDir::new("hygiene-inc-manifest-env")?;
    manifest_env_inc
        .write("crates/demo/Cargo.toml", "[package]\nname = \"demo\"\nversion = \"0.0.0\"\n")?;
    manifest_env_inc.write(
        "crates/demo/src/sub/mod.rs",
        "include!(concat!(env!(\"CARGO_MANIFEST_DIR\"), \"/src/hidden.inc\"));\n",
    )?;
    manifest_env_inc.write("crates/demo/src/hidden.inc", "#[coverage(off)]\nfn f() {}\n")?;
    let err = check_rust_hygiene(&manifest_env_inc.path);
    assert!(
        err.as_ref().is_err_and(|m| m.contains("hidden.inc") && m.contains("coverage(...)")),
        "expected CARGO_MANIFEST_DIR include! violation in hidden.inc, got: {err:?}"
    );

    // 3. Expression/statement fragment via core::include!(concat!(...)) inherits Verus aliases.
    let expr_inc = TestTempDir::new("hygiene-inc-expr")?;
    expr_inc.write(
            "crates/demo/src/lib.rs",
            "#![forbid(unsafe_code)]\nuse vstd::prelude as EventLog;\nfn f() { core::include!(concat!(\"sub/\", \"body.inc\")) }\n",
        )?;
    expr_inc.write("crates/demo/src/sub/body.inc", "EventLog::admit();\n")?;
    let err = check_rust_hygiene(&expr_inc.path);
    assert!(
        err.as_ref().is_err_and(|m| m.contains("body.inc") && m.contains("`admit`")),
        "expected admit violation in sub/body.inc, got: {err:?}"
    );

    // 4. #[path = "..."] and #[cfg_attr(..., path = "...")] non-.rs module files are caught.
    let mod_inc = TestTempDir::new("hygiene-mod-path")?;
    mod_inc.write(
            "crates/demo/src/lib.rs",
            "#![forbid(unsafe_code)]\n#[path = \"sub\"]\nmod outer {\n    #[cfg_attr(all(), path = \"escape.inc\")]\n    pub(crate) mod inner;\n}\n",
        )?;
    mod_inc.write(
        "crates/demo/src/sub/escape.inc",
        "verus! { #[verifier::external_body] fn bypass() {} }\n",
    )?;
    let err = check_rust_hygiene(&mod_inc.path);
    assert!(
        err.as_ref()
            .is_err_and(|m| m.contains("escape.inc") && m.contains("verifier::external_body")),
        "expected verifier::external_body violation in escape.inc, got: {err:?}"
    );

    // 5. Top-level #[path = "part.inc"] in src/a.rs resolves src/part.inc (not src/a/part.inc),
    //    while un-attributed inline `mod inner` resolves src/a/inner/leaf.inc.
    let sibling_precedence = TestTempDir::new("hygiene-mod-path-precedence")?;
    sibling_precedence.write("crates/demo/src/lib.rs", "#![forbid(unsafe_code)]\npub mod a;\n")?;
    sibling_precedence.write("crates/demo/src/a.rs", "#[path = \"part.inc\"] pub mod part;\n")?;
    sibling_precedence.write("crates/demo/src/a/part.inc", "pub fn clean_decoy() {}\n")?;
    sibling_precedence.write("crates/demo/src/part.inc", "#[coverage(off)]\npub fn bad() {}\n")?;
    let err = check_rust_hygiene(&sibling_precedence.path);
    assert!(
        err.as_ref().is_err_and(|m| m.contains("part.inc") && m.contains("coverage(...)")),
        "expected src/part.inc violation over src/a/part.inc decoy, got: {err:?}"
    );

    let inline_submod = TestTempDir::new("hygiene-inline-submod-path")?;
    inline_submod.write("crates/demo/src/lib.rs", "#![forbid(unsafe_code)]\npub mod a;\n")?;
    inline_submod.write(
        "crates/demo/src/a.rs",
        "pub mod inner { #[path = \"leaf.inc\"] pub mod leaf; }\n",
    )?;
    inline_submod.write("crates/demo/src/inner/leaf.inc", "pub fn clean_decoy() {}\n")?;
    inline_submod
        .write("crates/demo/src/a/inner/leaf.inc", "#[coverage(off)]\npub fn bad() {}\n")?;
    let err = check_rust_hygiene(&inline_submod.path);
    assert!(
        err.as_ref().is_err_and(|m| m.contains("leaf.inc") && m.contains("coverage(...)")),
        "expected src/a/inner/leaf.inc violation over src/inner/leaf.inc decoy, got: {err:?}"
    );

    Ok(())
}

#[test]
fn hygiene_propagates_inherited_verus_aliases_through_local_realiases() -> Result<(), String> {
    let dir = TestTempDir::new("hygiene-inherited-realias")?;
    dir.write(
        "crates/demo/src/lib.rs",
        "#![forbid(unsafe_code)]\nuse vstd::prelude as V;\ninclude!(\"child.inc\");\n",
    )?;
    dir.write("crates/demo/src/child.inc", "use V as X;\npub fn bypass() { X::admit(); }\n")?;
    let err = check_rust_hygiene(&dir.path);
    assert!(
        err.as_ref().is_err_and(|m| m.contains("child.inc") && m.contains("`admit`")),
        "expected inherited realias violation in child.inc, got: {err:?}"
    );
    Ok(())
}

#[test]
fn hygiene_requires_forbid_unsafe_code_on_all_crate_roots() -> Result<(), String> {
    let clean = TestTempDir::new("hygiene-forbid-unsafe-clean")?;
    clean.write("crates/demo/src/lib.rs", "#![forbid(unsafe_code)]\npub mod sub;\n")?;
    clean.write("crates/demo/src/sub.rs", "pub fn ok() {}\n")?;
    clean.write("apps/cli/src/main.rs", "#![forbid(unsafe_code)]\nfn main() {}\n")?;
    clean.write("apps/cli/src/bin/alias.rs", "#![forbid(unsafe_code)]\nfn main() {}\n")?;
    clean.write("xtask/src/main.rs", "#![forbid(unsafe_code)]\nfn main() {}\n")?;
    assert_eq!(check_rust_hygiene(&clean.path), Ok(()));

    for (label, rel_path, content) in [
        ("missing in crate lib.rs", "crates/demo/src/lib.rs", "pub fn ok() {}\n"),
        ("missing in app main.rs", "apps/cli/src/main.rs", "fn main() {}\n"),
        ("missing in app bin target", "apps/cli/src/bin/alias.rs", "fn main() {}\n"),
        ("missing in xtask main.rs", "xtask/src/main.rs", "fn main() {}\n"),
        (
            "conditional cfg_attr forbid",
            "crates/demo/src/lib.rs",
            "#![cfg_attr(not(test), forbid(unsafe_code))]\npub fn ok() {}\n",
        ),
        (
            "outer forbid attribute",
            "crates/demo/src/lib.rs",
            "#[forbid(unsafe_code)]\npub fn ok() {}\n",
        ),
        (
            "commented out forbid",
            "crates/demo/src/lib.rs",
            "// #![forbid(unsafe_code)]\npub fn ok() {}\n",
        ),
    ] {
        let dir = TestTempDir::new("hygiene-forbid-unsafe-bad")?;
        dir.write(rel_path, content)?;
        let err = check_rust_hygiene(&dir.path);
        assert!(
            err.as_ref().is_err_and(|m| m.contains("missing crate-root `#![forbid(unsafe_code)]`")),
            "case `{label}` expected missing forbid(unsafe_code) error, got: {err:?}"
        );
    }

    Ok(())
}

#[test]
fn hygiene_rescans_repeated_includes_under_distinct_verus_namespaces() -> Result<(), String> {
    let dir = TestTempDir::new("hygiene-repeated-include-ns")?;
    dir.write(
        "crates/demo/src/a.rs",
        "pub struct Log;\nimpl Log { pub fn admit() {} }\ninclude!(\"shared.inc\");\n",
    )?;
    dir.write("crates/demo/src/b.rs", "use vstd::prelude as Log;\ninclude!(\"shared.inc\");\n")?;
    dir.write("crates/demo/src/shared.inc", "pub fn run() { Log::admit(); }\n")?;
    let err = check_rust_hygiene(&dir.path);
    assert!(
        err.as_ref().is_err_and(|m| m.contains("shared.inc") && m.contains("`admit`")),
        "expected repeated include with Verus alias to catch Log::admit(), got: {err:?}"
    );
    Ok(())
}

#[test]
fn collects_isolated_lib_feature_checks_for_serde_and_schemars() {
    let toml = "[package]\nname = \"symbiote-demo\"\n[features]\ndefault = [\"serde\", \"schemars\"]\nverus = []\nserde = []\nschemars = []\n";
    assert_eq!(
        collect_isolated_manifest_features(toml, ISOLATED_LIB_CHECK_FEATURES),
        Ok(vec![("symbiote-demo".to_owned(), "serde"), ("symbiote-demo".to_owned(), "schemars"),])
    );

    let no_matching = "[package]\nname = \"symbiote-none\"\n[features]\nverus = []\n";
    assert_eq!(
        collect_isolated_manifest_features(no_matching, ISOLATED_LIB_CHECK_FEATURES),
        Ok(Vec::new())
    );

    let missing_name = "[features]\nschemars = []\n";
    assert!(collect_isolated_manifest_features(missing_name, ISOLATED_LIB_CHECK_FEATURES).is_err());

    let repo_root = resolve_repo_root();
    assert!(repo_root.is_ok());
    if let Ok(root) = repo_root {
        let discovered = discover_isolated_lib_feature_checks(&root);
        assert!(discovered.is_ok());
        if let Ok(checks) = discovered {
            assert!(checks.contains(&("symbiote-atlas".to_owned(), "schemars")));
            assert!(checks.contains(&("symbiote-atlas".to_owned(), "serde")));
            assert!(checks.contains(&("symbiote-petri".to_owned(), "schemars")));
            assert!(checks.contains(&("symbiote-petri".to_owned(), "serde")));
            assert!(checks.contains(&("symbiote-kernel".to_owned(), "schemars")));
            assert!(checks.contains(&("symbiote-kernel".to_owned(), "serde")));
            assert!(!checks.iter().any(|(_, feature)| *feature == "verus"));
        }
        let schema_pkgs = discover_isolated_schemars_test_packages(&root);
        assert_eq!(schema_pkgs, Ok(vec!["symbiote-atlas".to_owned(), "symbiote-petri".to_owned()]));
    }
}

#[test]
fn discovers_isolated_lib_and_schema_tests_under_apps_and_crates() -> Result<(), String> {
    let dir = TestTempDir::new("discover-apps")?;
    dir.write(
        "apps/demo-app/Cargo.toml",
        "[package]\nname = \"demo-app\"\n[features]\nserde = []\nschemars = []\n",
    )?;
    dir.write("apps/demo-app/src/lib.rs", "")?;
    dir.write("apps/demo-app/tests/schema_tests.rs", "")?;

    assert_eq!(
        discover_isolated_lib_feature_checks(&dir.path),
        Ok(vec![("demo-app".to_owned(), "schemars"), ("demo-app".to_owned(), "serde"),])
    );
    assert_eq!(
        discover_isolated_schemars_test_packages(&dir.path),
        Ok(vec!["demo-app".to_owned()])
    );
    Ok(())
}

#[test]
fn discovers_isolated_schemars_tests_in_integration_and_legacy_paths() -> Result<(), String> {
    let dir = TestTempDir::new("discover-schema-paths")?;
    dir.write(
        "crates/layered-pkg/Cargo.toml",
        "[package]\nname = \"layered-pkg\"\n[features]\nschemars = []\n",
    )?;
    dir.write("crates/layered-pkg/tests/integration/schema_tests.rs", "")?;

    dir.write(
        "crates/legacy-pkg/Cargo.toml",
        "[package]\nname = \"legacy-pkg\"\n[features]\nschemars = []\n",
    )?;
    dir.write("crates/legacy-pkg/tests/schema_tests.rs", "")?;

    dir.write(
        "crates/no-test-pkg/Cargo.toml",
        "[package]\nname = \"no-test-pkg\"\n[features]\nschemars = []\n",
    )?;

    dir.write("crates/no-feature-pkg/Cargo.toml", "[package]\nname = \"no-feature-pkg\"\n")?;
    dir.write("crates/no-feature-pkg/tests/integration/schema_tests.rs", "")?;

    assert_eq!(
        discover_isolated_schemars_test_packages(&dir.path),
        Ok(vec!["layered-pkg".to_owned(), "legacy-pkg".to_owned()])
    );
    Ok(())
}

#[test]
fn plans_each_workspace_test_and_doctest_once_with_optional_features() {
    let with_features = plan_test_invocations(
        &["symbiote-petri/proptest".to_owned(), "symbiote-petri/serde".to_owned()],
        &["symbiote-petri".to_owned()],
        true,
    );
    assert_eq!(
        with_features,
        vec![
            vec![
                "nextest",
                "run",
                "--workspace",
                "--all-targets",
                "--features",
                "symbiote-petri/proptest,symbiote-petri/serde",
            ],
            vec![
                "nextest",
                "run",
                "-p",
                "symbiote-petri",
                "--no-default-features",
                "--features",
                "schemars",
                "--test",
                "schema_tests",
            ],
            vec![
                "test",
                "--workspace",
                "--doc",
                "--features",
                "symbiote-petri/proptest,symbiote-petri/serde",
            ],
            vec![
                "nextest",
                "run",
                "--manifest-path",
                "xtask/Cargo.toml",
                "--config-file",
                "xtask/.config/nextest.toml",
            ],
        ]
    );

    let default_only_no_libs = plan_test_invocations(&[], &[], false);
    assert_eq!(
        default_only_no_libs,
        vec![
            vec!["nextest", "run", "--workspace", "--all-targets"],
            vec![
                "nextest",
                "run",
                "--manifest-path",
                "xtask/Cargo.toml",
                "--config-file",
                "xtask/.config/nextest.toml",
            ],
        ]
    );
}

#[test]
fn plans_both_default_and_optional_feature_clippy_lint_passes() {
    let with_features = plan_lint_invocations(&[
        "symbiote-petri/proptest".to_owned(),
        "symbiote-petri/schemars".to_owned(),
    ]);
    assert_eq!(
        with_features,
        vec![
            vec!["clippy", "--workspace", "--all-targets", "--", "-D", "warnings"],
            vec![
                "clippy",
                "--workspace",
                "--all-targets",
                "--features",
                "symbiote-petri/proptest,symbiote-petri/schemars",
                "--",
                "-D",
                "warnings",
            ],
            vec![
                "clippy",
                "--manifest-path",
                "xtask/Cargo.toml",
                "--all-targets",
                "--",
                "-D",
                "warnings",
            ],
        ]
    );

    assert_eq!(
        plan_lint_invocations(&[]),
        vec![
            vec!["clippy", "--workspace", "--all-targets", "--", "-D", "warnings"],
            vec![
                "clippy",
                "--manifest-path",
                "xtask/Cargo.toml",
                "--all-targets",
                "--",
                "-D",
                "warnings",
            ],
        ]
    );
}

#[test]
fn no_python_check_rejects_extensions_and_shebangs_while_allowing_shell_and_rust()
-> Result<(), String> {
    for bad in [
        b"#!/usr/bin/env python\nprint(1)\n".as_slice(),
        b"#!/usr/bin/env python3\n".as_slice(),
        b"#!/usr/bin/env -S python3.12 -u\n".as_slice(),
        b"#!/usr/bin/env -S \"python3\" -u\n".as_slice(),
        b"#!/usr/bin/env -S \"python3\"\\_-u\n".as_slice(),
        b"#!/usr/bin/env -S FOO=\"one\\_two\" \"python3\"\n".as_slice(),
        b"#!/usr/bin/env -S python3\\c ignored\n".as_slice(),
        b"#!/usr/bin/env -P /usr/local/bin python3\n".as_slice(),
        b"#!/usr/bin/env -S uv\\_run\\_--script\n".as_slice(),
        b"#!/usr/bin/env -S pipx\\_run\n".as_slice(),
        b"#!/usr/bin/env -S 'python3.12' -u\n".as_slice(),
        b"#!/usr/bin/env -S \"/usr/bin/python3\" -u\n".as_slice(),
        b"#!/usr/bin/env -S \"FOO=1\" \"python3\"\n".as_slice(),
        b"#!/usr/bin/env -S FOO=\"one two\" \"python3\" -u\n".as_slice(),
        b"#!/usr/bin/env -S FOO='one two' 'python3.12' -u\n".as_slice(),
        b"#!/usr/bin/env -S FOO=one\\ two python3\n".as_slice(),
        b"#!/usr/bin/env -SFOO=\"one two\" python3\n".as_slice(),
        b"#!/usr/bin/env -Spython3\n".as_slice(),
        b"#!/usr/bin/env -u PYTHONPATH FOO=1 python3\n".as_slice(),
        b"#!/usr/bin/python\n".as_slice(),
        b"#!/usr/bin/python3\n".as_slice(),
        b"#!/usr/local/bin/python3.11\r\n".as_slice(),
        b"#! /bin/pypy3\n".as_slice(),
        b"#!/usr/bin/env -S uv run --script\n".as_slice(),
        b"#!/usr/bin/env -S uv --quiet run --with requests --script\n".as_slice(),
        b"#!/usr/bin/env -S uv run -s\n".as_slice(),
        b"#!/usr/bin/env -S uv run -qs\n".as_slice(),
        b"#!/usr/bin/env -S uv run -vqs\n".as_slice(),
        b"#!/usr/local/bin/uv run --script\n".as_slice(),
        b"#!/usr/bin/env -S pipx run\n".as_slice(),
        b"#!/usr/bin/env -S pipx --quiet run black\n".as_slice(),
        b"#!/usr/bin/pipx run\n".as_slice(),
    ] {
        assert!(
            has_python_shebang(bad),
            "expected python shebang detection for {:?}",
            String::from_utf8_lossy(bad)
        );
    }

    for ok in [
        b"#!/usr/bin/env bash\necho hi\n".as_slice(),
        b"#!/usr/bin/env -S \"bash\" -u\n".as_slice(),
        b"#!/usr/bin/env -S FOO=\"one two\" \"bash\" -u\n".as_slice(),
        b"#!/usr/bin/env -S FOO=\"python3\" bash\n".as_slice(),
        b"#!/usr/bin/env -S FOO=\"uv run --script\" bash\n".as_slice(),
        b"#!/usr/bin/env uv --version\n".as_slice(),
        b"#!/usr/bin/env -S uv run -- echo -s\n".as_slice(),
        b"#!/bin/sh\necho python3\n".as_slice(),
        b"#![forbid(unsafe_code)]\n".as_slice(),
        b"#!/usr/bin/env pythonic-tool\n".as_slice(),
        b"\x00\xFF\xFEnot a shebang".as_slice(),
    ] {
        assert!(
            !has_python_shebang(ok),
            "unexpected python shebang detection for {:?}",
            String::from_utf8_lossy(ok)
        );
    }

    let dir = TestTempDir::new("nopy")?;
    dir.write("ok.sh", "#!/usr/bin/env bash\necho ok\n")?;
    dir.write("lib.rs", "#![forbid(unsafe_code)]\n")?;
    assert_eq!(check_no_python(&dir.path), Ok(()));

    dir.write("helper", "#!/usr/bin/env python3\nprint('hi')\n")?;
    let err = check_no_python(&dir.path);
    assert!(err.as_ref().is_err_and(|m| m.contains("Python shebang")));
    fs::remove_file(dir.path.join("helper")).map_err(|e| e.to_string())?;

    dir.write("stubs.PYI", "x: int\n")?;
    let err = check_no_python(&dir.path);
    assert!(err.as_ref().is_err_and(|m| m.contains("Python script")));
    fs::remove_file(dir.path.join("stubs.PYI")).map_err(|e| e.to_string())?;

    dir.write("bundle.pyz", "PK\x03\x04")?;
    let err = check_no_python(&dir.path);
    assert!(err.as_ref().is_err_and(|m| m.contains("Python script")));
    Ok(())
}

#[test]
fn test_temp_dir_preserves_preexisting_marker_on_collision_and_early_error() -> Result<(), String> {
    let sandbox = TestTempDir::new("collision-sandbox")?;
    let pid = std::process::id();
    let colliding = sandbox.path.join(format!("symbiote-xtask-main-fixture-{pid}-0"));
    let marker = colliding.join("owner");
    fs::create_dir(&colliding).map_err(|err| err.to_string())?;
    fs::write(&marker, b"previous owner").map_err(|err| err.to_string())?;

    // 1. Exhausted retry budget: Drop is never armed and colliding marker survives.
    assert!(TestTempDir::create_in(&sandbox.path, "fixture", &AtomicU64::new(0), 1).is_err());
    assert_eq!(fs::read_to_string(&marker).ok().as_deref(), Some("previous owner"));

    // 2. Normal completion: retries past colliding dir and cleans only owned dir.
    let owned = TestTempDir::create_in(&sandbox.path, "fixture", &AtomicU64::new(0), 4)?;
    let owned_path = owned.path.clone();
    assert_ne!(owned_path, colliding);
    owned.write("xtask/src/ok.rs", "pub fn ok() {}\n")?;
    assert_eq!(check_rust_hygiene(&owned.path), Ok(()));
    drop(owned);
    assert!(!owned_path.exists());
    assert_eq!(fs::read_to_string(&marker).ok().as_deref(), Some("previous owner"));

    // 3. Early-error check failure after exclusive creation: owned dir cleaned, marker intact.
    let owned_err = TestTempDir::create_in(&sandbox.path, "fixture", &AtomicU64::new(0), 4)?;
    let err_path = owned_err.path.clone();
    owned_err.write("xtask/src/bad.rs", "#![coverage(off)]\nfn f() {}\n")?;
    assert!(check_rust_hygiene(&owned_err.path).is_err());
    drop(owned_err);
    assert!(!err_path.exists());
    assert_eq!(fs::read_to_string(&marker).ok().as_deref(), Some("previous owner"));
    Ok(())
}

#[test]
fn tier0_manifest_check_rejects_direct_table_renamed_and_path_symbiote_deps() -> Result<(), String>
{
    let workspace_toml = r#"
[workspace.dependencies]
serde = "1.0"
ctx = { package = "symbiote-context", path = "crates/symbiote-context" }
ker_path = { path = "crates/symbiote-kernel/" }
"#;
    let workspace_deps = parse_workspace_dependencies(workspace_toml)?;

    let clean = r#"
[package]
name = "symbiote-petri"
version = "0.0.0"

[dependencies]
verin = { workspace = true }
serde = { workspace = true, optional = true }
# symbiote-kernel = { path = "../symbiote-kernel" }
"#;
    assert_eq!(find_forbidden_tier0_manifest_dep(clean, &workspace_deps), Ok(None));

    for (label, manifest) in [
        ("direct key", "[dependencies]\nsymbiote-kernel = { path = \"../symbiote-kernel\" }\n"),
        (
            "quoted key",
            "[dependencies]\n\"symbiote-context\" = { path = \"../symbiote-context\" }\n",
        ),
        ("table header", "[dependencies.symbiote-event-log]\npath = \"../symbiote-event-log\"\n"),
        (
            "dev-dependencies table header",
            "[dev-dependencies.symbiote-petri]\npath = \"../symbiote-petri\"\n",
        ),
        (
            "target-scoped table header",
            "[target.'cfg(unix)'.dependencies.symbiote-kernel]\nversion = \"0.0.0\"\n",
        ),
        (
            "inline renamed package",
            "[dependencies]\nker = { package = \"symbiote-kernel\", path = \"../ker\" }\n",
        ),
        (
            "table renamed package",
            "[dependencies.ker]\npackage = \"symbiote-kernel\"\nversion = \"0.0.0\"\n",
        ),
        ("aliased path dependency", "[dependencies]\nker = { path = \"../symbiote-kernel/\" }\n"),
        ("dotted dependency package key", "[dependencies]\nctx.package = \"symbiote-context\"\n"),
        ("dotted dependency path key", "[dependencies]\nctx.path = \"../symbiote-context\"\n"),
        (
            "dotted dev-dependencies package key",
            "[dev-dependencies]\nctx.package = \"symbiote-context\"\n",
        ),
        (
            "dotted target dependencies path key",
            "[target.'cfg(unix)'.dependencies]\nctx.path = \"../symbiote-context\"\n",
        ),
        (
            "target table dotted dependencies package key",
            "[target.'cfg(unix)']\ndependencies.ctx.package = \"symbiote-context\"\n",
        ),
        (
            "top-level quoted target cfg with equals",
            "target.'cfg(target_os = \"linux\")'.dependencies.ctx.package = \"symbiote-context\"\n",
        ),
        (
            "quoted target cfg table with equals",
            "[target.'cfg(target_os = \"linux\")'.dependencies.ctx]\npackage = \"symbiote-context\"\n",
        ),
        (
            "unicode-escaped package name",
            "[dependencies]\nctx = { package = \"symbiote-\\u0063ontext\" }\n",
        ),
        ("workspace inherited renamed package", "[dependencies]\nctx = { workspace = true }\n"),
        (
            "target workspace inherited path dep",
            "[target.'cfg(target_os = \"linux\")'.dependencies]\nker_path.workspace = true\n",
        ),
    ] {
        let found = find_forbidden_tier0_manifest_dep(manifest, &workspace_deps)?;
        assert!(found.is_some(), "expected Tier 0 manifest violation for {label}");
    }
    Ok(())
}

#[test]
fn tier0_isolation_resolves_workspace_inherited_dependencies() -> Result<(), String> {
    let workspace_toml = r#"
[workspace.dependencies]
serde = "1.0"
ctx = { package = "symbiote-context", path = "crates/symbiote-context" }
"#;
    let dir = TestTempDir::new("tier0-workspace-dep")?;
    dir.write("Cargo.toml", workspace_toml)?;
    dir.write(
        "crates/symbiote-petri/Cargo.toml",
        "[package]\nname = \"symbiote-petri\"\n[dependencies]\nserde = { workspace = true }\n",
    )?;
    dir.write("crates/symbiote-petri/src/lib.rs", "pub struct Net;\n")?;
    assert_eq!(check_tier0_isolation(&dir.path), Ok(()));

    dir.write(
        "crates/symbiote-petri/Cargo.toml",
        "[package]\nname = \"symbiote-petri\"\n[dependencies]\nctx = { workspace = true }\n",
    )?;
    let err = check_tier0_isolation(&dir.path);
    assert!(
        err.as_ref().is_err_and(|m| m.contains("symbiote-context") && m.contains("workspace")),
        "expected workspace-inherited Tier 0 violation, got: {err:?}"
    );
    Ok(())
}

#[test]
fn run_deny_audits_workspace_and_xtask_manifests() -> Result<(), String> {
    let root = Path::new("/tmp/symbiote-deny-test");
    let mut seen: Vec<(String, Vec<String>)> = Vec::new();
    super::run_deny_with(root, |dir, gate, prog, args, envs| {
        assert_eq!(dir, root);
        assert_eq!(gate, super::domain::GateKind::Deny);
        assert_eq!(envs, []);
        seen.push((prog.to_owned(), args.iter().map(|s| (*s).to_owned()).collect()));
        Ok(())
    })?;
    assert_eq!(
        seen,
        vec![
            ("cargo".to_owned(), vec!["deny".to_owned(), "check".to_owned()]),
            (
                "cargo".to_owned(),
                vec![
                    "deny".to_owned(),
                    "--manifest-path".to_owned(),
                    "xtask/Cargo.toml".to_owned(),
                    "--config".to_owned(),
                    ".cargo/deny.toml".to_owned(),
                    "check".to_owned(),
                ],
            ),
        ]
    );

    let mut fail_root_calls = 0usize;
    let root_err = super::run_deny_with(root, |_dir, _gate, _prog, _args, _envs| {
        fail_root_calls += 1;
        Err("root deny failed".to_owned())
    });
    assert_eq!(root_err, Err("root deny failed".to_owned()));
    assert_eq!(fail_root_calls, 1);

    let mut fail_xtask_calls = 0usize;
    let xtask_err = super::run_deny_with(root, |_dir, _gate, _prog, _args, _envs| {
        fail_xtask_calls += 1;
        if fail_xtask_calls == 2 { Err("xtask deny failed".to_owned()) } else { Ok(()) }
    });
    assert_eq!(xtask_err, Err("xtask deny failed".to_owned()));
    assert_eq!(fail_xtask_calls, 2);
    Ok(())
}

fn sample_valid_tcb_manifest(rows: &str) -> String {
    format!(
        "\
# Verification and TCB Manifest

## 1. Zero-Escape Policy

- `#![forbid(unsafe_code)]`
- `#[coverage(off)]`
- `admit(`, `assume(`, `assume_`, `uninterp`, `fndecl`, `verus_verify`,
  `exec_spec_unverified`, `inline_air_stmt`, `#[verifier::external_body]`

## 2. Verus Proof Surface by Crate

| Crate | Verified Proof Surface | Bound to executable by |
| --- | --- | --- |
{rows}
"
    )
}

#[test]
fn tcb_manifest_verifies_zero_escape_policy_crate_parity_and_linkage_tiers() -> Result<(), String> {
    let dir = TestTempDir::new("tcb-manifest-audit")?;
    dir.write(
        "crates/symbiote-a/Cargo.toml",
        "[package]\nname = \"symbiote-a\"\n[package.metadata.verus]\nverify = true\n",
    )?;
    dir.write(
        "crates/symbiote-b/Cargo.toml",
        "[package]\nname = \"symbiote-b\"\n[package.metadata.verus]\nverify = false\n",
    )?;

    // Missing file fails.
    let missing = super::check_tcb_manifest(&dir.path);
    assert!(missing.as_ref().is_err_and(|m| m.contains("missing TCB manifest")));

    // Valid manifest passes.
    dir.write(
        "docs/verification.md",
        &sample_valid_tcb_manifest(
            "| `symbiote-a` | Bounded domain proofs. | `exec ensures` (`lib.rs`). |",
        ),
    )?;
    assert_eq!(super::check_tcb_manifest(&dir.path), Ok(()));

    // Missing zero-escape marker fails.
    let no_marker = sample_valid_tcb_manifest(
        "| `symbiote-a` | Bounded domain proofs. | `exec ensures` (`lib.rs`). |",
    )
    .replace("#[verifier::external_body]", "");
    dir.write("docs/verification.md", &no_marker)?;
    let marker_err = super::check_tcb_manifest(&dir.path);
    assert!(marker_err.as_ref().is_err_and(|m| m.contains("missing zero-escape policy marker")));

    // Invalid linkage tier fails.
    dir.write(
        "docs/verification.md",
        &sample_valid_tcb_manifest(
            "| `symbiote-a` | Bounded domain proofs. | manual inspection only |",
        ),
    )?;
    let linkage_err = super::check_tcb_manifest(&dir.path);
    assert!(linkage_err.as_ref().is_err_and(|m| m.contains("canonical linkage tier")));

    // Missing verify=true crate fails.
    dir.write("docs/verification.md", &sample_valid_tcb_manifest(""))?;
    let missing_crate = super::check_tcb_manifest(&dir.path);
    assert!(
        missing_crate.as_ref().is_err_and(|m| m.contains("symbiote-a") && m.contains("missing"))
    );

    // Stale crate without verify=true fails.
    dir.write(
            "docs/verification.md",
            &sample_valid_tcb_manifest(
                "| `symbiote-a` | Proofs. | `verified helper call`. |\n| `symbiote-b` | Unverified. | `model + tests/DST`. |",
            ),
        )?;
    let stale_crate = super::check_tcb_manifest(&dir.path);
    assert!(
        stale_crate.as_ref().is_err_and(|m| m.contains("stale crate") && m.contains("symbiote-b"))
    );

    // Duplicate crate row fails.
    dir.write(
            "docs/verification.md",
            &sample_valid_tcb_manifest(
                "| `symbiote-a` | Proofs. | `exec ensures`. |\n| `symbiote-a` | Dup. | `exec ensures`. |",
            ),
        )?;
    let dup_crate = super::check_tcb_manifest(&dir.path);
    assert!(dup_crate.as_ref().is_err_and(|m| m.contains("duplicate crate")));

    // Verus-enabled `xtask/Cargo.toml` must also be listed in TCB manifest.
    dir.write(
        "xtask/Cargo.toml",
        "[package]\nname = \"xtask\"\n[package.metadata.verus]\nverify = true\n",
    )?;
    assert_eq!(super::discover_xtask_verus_enabled(&dir.path), Ok(true));
    dir.write(
        "docs/verification.md",
        &sample_valid_tcb_manifest(
            "| `symbiote-a` | Bounded domain proofs. | `exec ensures` (`lib.rs`). |",
        ),
    )?;
    let missing_xtask = super::check_tcb_manifest(&dir.path);
    assert!(missing_xtask.as_ref().is_err_and(|m| m.contains("xtask") && m.contains("missing")));
    dir.write(
        "docs/verification.md",
        &sample_valid_tcb_manifest(
            "| `symbiote-a` | Bounded domain proofs. | `exec ensures` (`lib.rs`). |\n| `xtask` | Xtask proofs. | `exec ensures` (`domain.rs`). |",
        ),
    )?;
    assert_eq!(super::check_tcb_manifest(&dir.path), Ok(()));

    Ok(())
}

#[test]
fn rti_env_disables_proptest_failure_persistence_and_pins_coverage_toolchain() {
    assert_eq!(
        super::rti_env_vars_with(None, None),
        vec![
            ("PROPTEST_DISABLE_FAILURE_PERSISTENCE", "1".to_owned()),
            ("RTI_COVERAGE_TOOLCHAIN", super::coverage::DEFAULT_COVERAGE_TOOLCHAIN.to_owned()),
        ]
    );
    assert_eq!(
        super::rti_env_vars_with(Some("   ".to_owned()), Some(" ".to_owned())),
        vec![
            ("PROPTEST_DISABLE_FAILURE_PERSISTENCE", "1".to_owned()),
            ("RTI_COVERAGE_TOOLCHAIN", super::coverage::DEFAULT_COVERAGE_TOOLCHAIN.to_owned()),
        ]
    );
    assert_eq!(
        super::rti_env_vars_with(
            Some("nightly-2026-12-15".to_owned()),
            Some("/opt/bin/cargo-verus-mutants".to_owned()),
        ),
        vec![
            ("PROPTEST_DISABLE_FAILURE_PERSISTENCE", "1".to_owned()),
            ("RTI_COVERAGE_TOOLCHAIN", "nightly-2026-12-15".to_owned()),
            ("RTI_MUTANTS", "/opt/bin/cargo-verus-mutants".to_owned()),
        ]
    );
}

#[test]
fn main_regex_helpers_enforce_ascii_only_digits_and_program_boundaries() {
    assert!(super::is_negative_numeric_value("-1"));
    assert!(super::is_negative_numeric_value("-42"));
    assert!(!super::is_negative_numeric_value("-"));
    assert!(!super::is_negative_numeric_value("--1"));
    assert!(!super::is_negative_numeric_value("-\u{0661}"));

    assert!(super::is_python_program("python"));
    assert!(super::is_python_program("PYTHON3.12"));
    assert!(super::is_python_program("C:\\Python\\pypy3"));
    assert!(!super::is_python_program("mypython3"));
    assert!(!super::is_python_program("python/"));
    assert!(!super::is_python_program("python\u{0663}"));
}

#[test]
fn run_cli_handles_missing_unknown_repo_root_and_executor_outcomes() {
    use std::process::ExitCode;

    let ok_exec: fn(TaskCommand, &Path, &[String]) -> Result<ExitCode, String> =
        |_, _, _| Ok(ExitCode::SUCCESS);
    let coded_exec: fn(TaskCommand, &Path, &[String]) -> Result<ExitCode, String> =
        |_, _, _| Ok(ExitCode::from(2));
    let err_exec: fn(TaskCommand, &Path, &[String]) -> Result<ExitCode, String> =
        |_, _, _| Err("boom".to_owned());

    assert_eq!(super::run_cli(&[], Ok(PathBuf::from(".")), ok_exec), ExitCode::FAILURE);
    assert_eq!(
        super::run_cli(&["nope".to_owned()], Ok(PathBuf::from(".")), ok_exec),
        ExitCode::FAILURE
    );
    assert_eq!(
        super::run_cli(&["check".to_owned()], Err("no root".to_owned()), ok_exec),
        ExitCode::FAILURE
    );
    assert_eq!(
        super::run_cli(&["check".to_owned()], Ok(PathBuf::from(".")), ok_exec),
        ExitCode::SUCCESS
    );
    assert_eq!(
        super::run_cli(&["ci-fail-fast".to_owned()], Ok(PathBuf::from(".")), coded_exec),
        ExitCode::from(2)
    );
    assert_eq!(
        super::run_cli(&["check".to_owned()], Ok(PathBuf::from(".")), err_exec),
        ExitCode::FAILURE
    );
    assert!(super::resolve_repo_root_from(Path::new("/")).is_err());
    assert!(super::dispatch(TaskCommand::Coverage, Path::new("."), &["--bad".to_owned()]).is_err());
}

#[test]
fn dispatch_refuses_a_verify_check_that_does_not_exist() {
    let words = ["--check".to_owned(), "no-such-check".to_owned()];
    // Here is no repository, so that verify itself ends at once.
    let nowhere = Path::new("/no-such-repository");
    let told = super::dispatch(TaskCommand::Verify, nowhere, &words);
    let error = told.expect_err("a check that does not exist");
    assert!(error.contains("no-such-check"), "the unknown check is not named: {error}");
    for &check in super::domain::VerifyCheck::members() {
        assert!(
            error.contains(check.as_str()),
            "valid check `{}` missing from error: {error}",
            check.as_str()
        );
    }
}

#[test]
fn verify_arg_parsing_pass_formatting_and_descriptor_parity_preserve_contracts() {
    use super::domain::{RatchetVerifyCheck, TopLevelVerifyCheck, VerifyCheck};

    assert_eq!(super::parse_verify_args(&[]), Ok(super::VerifySelection::All));
    assert!(
        super::format_verify_pass_message(super::VerifySelection::All)
            .contains("verify: passed no-Python")
    );

    for &check in VerifyCheck::members() {
        let split_args = ["--check".to_owned(), check.as_str().to_owned()];
        assert_eq!(
            super::parse_verify_args(&split_args),
            Ok(super::VerifySelection::Single(check))
        );
        let eq_args = [format!("--check={}", check.as_str())];
        assert_eq!(super::parse_verify_args(&eq_args), Ok(super::VerifySelection::Single(check)));
        assert_eq!(
            super::format_verify_pass_message(super::VerifySelection::Single(check)),
            format!("verify: passed {}", check.as_str())
        );
    }

    for missing in [
        vec!["--check".to_owned()],
        vec!["--check".to_owned(), String::new()],
        vec!["--check=".to_owned()],
    ] {
        let err = super::parse_verify_args(&missing).expect_err("missing check value");
        assert!(err.contains("missing value for `--check`"), "unexpected error: {err}");
        assert!(err.contains("check_no_python"), "missing check list: {err}");
    }

    let eq_unknown =
        super::parse_verify_args(&["--check=bogus_check".to_owned()]).expect_err("unknown check");
    assert!(eq_unknown.contains("bogus_check"), "unexpected error: {eq_unknown}");
    assert!(eq_unknown.contains("check_verin_domain_backing"), "missing check list: {eq_unknown}");

    let single_bad =
        super::parse_verify_args(&["--unknown".to_owned()]).expect_err("unsupported single arg");
    assert!(single_bad.contains("unsupported verify argument"), "unexpected error: {single_bad}");
    assert!(single_bad.contains("--unknown"), "unexpected error: {single_bad}");

    for extra in [
        vec!["--check".to_owned(), "check_no_python".to_owned(), "extra".to_owned()],
        vec!["--foo".to_owned(), "bar".to_owned()],
    ] {
        let err = super::parse_verify_args(&extra).expect_err("unsupported verify args");
        assert!(err.contains("unsupported verify arguments"), "unexpected error: {err}");
    }

    let top_members: Vec<&str> =
        TopLevelVerifyCheck::members().iter().map(|c| c.as_str()).collect();
    let top_descs: Vec<&str> =
        super::TOP_LEVEL_VERIFY_CHECK_DESCRIPTORS.iter().map(|d| d.name).collect();
    assert_eq!(top_members, top_descs);

    let all_members: Vec<&str> = VerifyCheck::members().iter().map(|c| c.as_str()).collect();
    let all_descs: Vec<&str> = super::TOP_LEVEL_VERIFY_CHECK_DESCRIPTORS
        .iter()
        .chain(super::verify_checks::VERIFY_CHECK_DESCRIPTORS)
        .map(|d| d.name)
        .collect();
    assert_eq!(all_members, all_descs);
    assert_eq!(
        RatchetVerifyCheck::members().len() + TopLevelVerifyCheck::members().len(),
        VerifyCheck::members().len()
    );
}

#[test]
fn dispatch_with_routes_every_command_and_propagates_ci_step_errors() {
    use std::process::ExitCode;

    let ok_path: fn(&Path) -> Result<(), String> = |_| Ok(());
    let ok_rec: fn(&Path, &mut super::ci_telemetry::CiTelemetryRecorder) -> Result<(), String> =
        |_, _| Ok(());
    let ok_args: fn(&Path, &[String]) -> Result<(), String> = |_, _| Ok(());
    let ok_cov: fn(
        &Path,
        &[String],
        &mut super::ci_telemetry::CiTelemetryRecorder,
    ) -> Result<(), String> = |_, _, _| Ok(());
    let ok_exit_path: fn(&Path) -> Result<ExitCode, String> = |_| Ok(ExitCode::SUCCESS);
    let ok_exit_args: fn(&Path, &[String]) -> Result<ExitCode, String> =
        |_, _| Ok(ExitCode::SUCCESS);
    let ok_rti: fn(&Path, bool, &[String]) -> Result<ExitCode, String> =
        |_, _, _| Ok(ExitCode::SUCCESS);
    let fail_path: fn(&Path) -> Result<(), String> = |_| Err("step failed".to_owned());
    let fail_rec: fn(&Path, &mut super::ci_telemetry::CiTelemetryRecorder) -> Result<(), String> =
        |_, _| Err("step failed".to_owned());
    let fail_args: fn(&Path, &[String]) -> Result<(), String> =
        |_, _| Err("step failed".to_owned());

    let ok_handlers = super::CommandHandlers {
        gate: ok_args,
        check: ok_exit_path,
        isolated_check: ok_rec,
        fmt_check: ok_path,
        lint: ok_rec,
        test: ok_rec,
        docs: ok_path,
        doc_build: ok_path,
        verify: ok_args,
        commit_msg: ok_args,
        verus: ok_rec,
        coverage: ok_cov,
        dst: ok_args,
        dst_canary: ok_args,
        dst_cov: ok_args,
        dst_mutants: ok_args,
        deny: ok_rec,
        rti: ok_rti,
        primitive_audit: ok_args,
        pr: ok_args,
        ci_fail_fast: ok_exit_args,
        try_reparent: ok_args,
        preferences: ok_args,
        wt_gc: ok_args,
        wt_add: ok_args,
    };

    let stray = ["--unexpected".to_owned()];
    for &cmd in TaskCommand::members() {
        assert_eq!(
            super::dispatch_with(cmd, Path::new("."), &[], &ok_handlers),
            Ok(ExitCode::SUCCESS)
        );
        let with_extra = super::dispatch_with(cmd, Path::new("."), &stray, &ok_handlers);
        if cmd.accepts_extra_args() {
            assert_eq!(with_extra, Ok(ExitCode::SUCCESS));
        } else {
            let err = with_extra.expect_err("no-arg command must refuse extra args");
            assert!(err.contains(cmd.as_str()), "missing command name in error: {err}");
            assert!(err.contains("--unexpected"), "missing extra arg in error: {err}");
        }
    }

    // Verify every `?` short-circuit inside `TaskCommand::Ci`.
    let ci_fail_variants = [
        super::CommandHandlers { fmt_check: fail_path, ..ok_handlers },
        super::CommandHandlers { commit_msg: fail_args, ..ok_handlers },
        super::CommandHandlers { docs: fail_path, ..ok_handlers },
        super::CommandHandlers { verify: fail_args, ..ok_handlers },
        super::CommandHandlers { lint: fail_rec, ..ok_handlers },
        super::CommandHandlers { isolated_check: fail_rec, ..ok_handlers },
        super::CommandHandlers { test: fail_rec, ..ok_handlers },
        super::CommandHandlers { doc_build: fail_path, ..ok_handlers },
        super::CommandHandlers { verus: fail_rec, ..ok_handlers },
    ];
    for handlers in ci_fail_variants {
        assert!(super::dispatch_with(TaskCommand::Ci, Path::new("."), &[], &handlers).is_err());
    }

    assert_eq!(super::run_verify_tail(Path::new("."), ok_path), Ok(()));
    assert!(super::run_verify_tail(Path::new("."), fail_path).is_err());
}

#[test]
fn dispatch_with_telemetry_exports_reports_and_propagates_start_errors() -> Result<(), String> {
    use std::process::ExitCode;

    let ok_path: fn(&Path) -> Result<(), String> = |_| Ok(());
    let ok_rec: fn(&Path, &mut super::ci_telemetry::CiTelemetryRecorder) -> Result<(), String> =
        |_, _| Ok(());
    let ok_args: fn(&Path, &[String]) -> Result<(), String> = |_, _| Ok(());
    let ok_cov: fn(
        &Path,
        &[String],
        &mut super::ci_telemetry::CiTelemetryRecorder,
    ) -> Result<(), String> = |_, _, _| Ok(());
    let ok_handlers = super::CommandHandlers {
        gate: ok_args,
        check: |_| Ok(ExitCode::SUCCESS),
        isolated_check: ok_rec,
        fmt_check: ok_path,
        lint: ok_rec,
        test: ok_rec,
        docs: ok_path,
        doc_build: ok_path,
        verify: ok_args,
        commit_msg: ok_args,
        verus: ok_rec,
        coverage: ok_cov,
        dst: ok_args,
        dst_canary: ok_args,
        dst_cov: ok_args,
        dst_mutants: ok_args,
        deny: ok_rec,
        rti: |_, _, _| Ok(ExitCode::SUCCESS),
        primitive_audit: ok_args,
        pr: ok_args,
        ci_fail_fast: |_, _| Ok(ExitCode::SUCCESS),
        try_reparent: ok_args,
        preferences: ok_args,
        wt_gc: ok_args,
        wt_add: ok_args,
    };

    let missing_repo = Path::new("/nonexistent-symbiote-telemetry-repo");
    let rejected_handlers = super::CommandHandlers {
        check: |_| Ok(ExitCode::from(crate::domain::GATE_REJECTED_EXIT_CODE)),
        rti: |_, _, _| Ok(ExitCode::from(crate::domain::GATE_REJECTED_EXIT_CODE)),
        ..ok_handlers
    };
    for cmd in [TaskCommand::Check, TaskCommand::Rti, TaskCommand::RtiAll] {
        assert_eq!(
            super::dispatch_with_telemetry(cmd, missing_repo, &[], &rejected_handlers, None),
            Ok(ExitCode::from(crate::domain::GATE_REJECTED_EXIT_CODE))
        );
    }
    let temp_dir = TestTempDir::new("dispatch-telemetry-err")?;
    for cmd in [TaskCommand::Ci, TaskCommand::Coverage, TaskCommand::Deny] {
        assert!(
            super::dispatch_with_telemetry(
                cmd,
                missing_repo,
                &[],
                &ok_handlers,
                Some(&temp_dir.path)
            )
            .is_err()
        );
    }

    let live_root = super::resolve_repo_root()?;
    for (cmd, name) in
        [(TaskCommand::Ci, "ci"), (TaskCommand::Coverage, "coverage"), (TaskCommand::Deny, "deny")]
    {
        let out_dir = temp_dir.path.join(name);
        assert_eq!(
            super::dispatch_with_telemetry(cmd, &live_root, &[], &ok_handlers, Some(&out_dir)),
            Ok(ExitCode::SUCCESS)
        );
        let written =
            std::fs::read_to_string(out_dir.join(super::ci_telemetry::CI_STEP_TIMINGS_FILE_NAME))
                .map_err(|err| format!("read timings: {err}"))?;
        let parsed: super::ci_telemetry::CiStepTimingsReport =
            serde_json::from_str(&written).map_err(|err| format!("parse timings: {err}"))?;
        assert_eq!(parsed.format_version, 1);
        assert_eq!(parsed.command, name);
        assert_eq!(parsed.outcome, super::ci_telemetry::CiStepOutcome::Passed);
        assert_eq!(parsed.exit_code, 0);
    }
    Ok(())
}

#[test]
fn ci_dispatch_runs_cheap_gates_before_slow_gates() {
    thread_local! {
        static CI_ORDER: std::cell::RefCell<Vec<&'static str>> = const {
            std::cell::RefCell::new(Vec::new())
        };
    }
    fn record_step(name: &'static str) {
        CI_ORDER.with(|steps| steps.borrow_mut().push(name));
    }
    let ok_rec: fn(&Path, &mut super::ci_telemetry::CiTelemetryRecorder) -> Result<(), String> =
        |_, _| Ok(());
    let ok_args: fn(&Path, &[String]) -> Result<(), String> = |_, _| Ok(());
    let ok_cov: fn(
        &Path,
        &[String],
        &mut super::ci_telemetry::CiTelemetryRecorder,
    ) -> Result<(), String> = |_, _, _| Ok(());
    let ok_rti: fn(&Path, bool, &[String]) -> Result<std::process::ExitCode, String> =
        |_, _, _| Ok(std::process::ExitCode::SUCCESS);
    let recording_handlers = super::CommandHandlers {
        gate: ok_args,
        check: |_| Ok(std::process::ExitCode::SUCCESS),
        commit_msg: |_, _| {
            record_step("commit_msg");
            Ok(())
        },
        fmt_check: |_| {
            record_step("fmt_check");
            Ok(())
        },
        docs: |_| {
            record_step("docs");
            Ok(())
        },
        verify: |_, _| {
            record_step("verify");
            Ok(())
        },
        lint: |_, _| {
            record_step("lint");
            Ok(())
        },
        isolated_check: |_, _| {
            record_step("isolated_check");
            Ok(())
        },
        test: |_, _| {
            record_step("test");
            Ok(())
        },
        doc_build: |_| {
            record_step("doc_build");
            Ok(())
        },
        verus: |_, _| {
            record_step("verus");
            Ok(())
        },
        coverage: ok_cov,
        dst: ok_args,
        dst_canary: ok_args,
        dst_cov: ok_args,
        dst_mutants: ok_args,
        deny: ok_rec,
        rti: ok_rti,
        primitive_audit: ok_args,
        pr: ok_args,
        ci_fail_fast: |_, _| Ok(std::process::ExitCode::SUCCESS),
        try_reparent: ok_args,
        preferences: ok_args,
        wt_gc: ok_args,
        wt_add: ok_args,
    };
    CI_ORDER.with(|steps| steps.borrow_mut().clear());
    assert_eq!(
        super::dispatch_with(TaskCommand::Ci, Path::new("."), &[], &recording_handlers),
        Ok(std::process::ExitCode::SUCCESS)
    );
    CI_ORDER.with(|steps| {
        assert_eq!(
            steps.borrow().as_slice(),
            &[
                "fmt_check",
                "commit_msg",
                "docs",
                "verify",
                "lint",
                "isolated_check",
                "test",
                "doc_build",
                "verus",
            ]
        );
    });
}

#[test]
fn run_verify_executes_full_suite_or_isolated_single_check() -> Result<(), String> {
    let bad_py = TestTempDir::new("run-verify-py")?;
    bad_py.write("bad.py", "print('hi')\n")?;
    assert!(super::run_verify(&bad_py.path, &[]).is_err());
    let py_err =
        super::run_verify(&bad_py.path, &["--check".to_owned(), "check_no_python".to_owned()])
            .expect_err("single top-level check must fail on Python file");
    assert!(py_err.contains("verify check `check_no_python` failed:"), "got: {py_err}");
    // Single ratchet check ignores top-level `bad.py` and missing `docs/verification.md`.
    assert_eq!(
        super::run_verify(
            &bad_py.path,
            &["--check".to_owned(), "check_no_personal_paths".to_owned()]
        ),
        Ok(())
    );
    let ratchet_err = super::run_verify(
        &bad_py.path,
        &["--check".to_owned(), "check_glossary_forbidden_synonyms".to_owned()],
    )
    .expect_err("single ratchet check must fail when glossary is absent");
    assert!(
        ratchet_err.contains("verify check `check_glossary_forbidden_synonyms` failed:"),
        "got: {ratchet_err}"
    );

    // Single top-level check runs without touching TCB manifest or ratchet checks.
    let no_tcb = TestTempDir::new("run-verify-tcb")?;
    assert!(super::run_verify(&no_tcb.path, &[]).is_err());
    assert_eq!(
        super::run_verify(&no_tcb.path, &["--check".to_owned(), "check_no_python".to_owned()]),
        Ok(())
    );

    let bad_rust = TestTempDir::new("run-verify-rust")?;
    bad_rust.write("docs/verification.md", &sample_valid_tcb_manifest(""))?;
    bad_rust.write("crates/demo/src/lib.rs", "pub fn missing_forbid() {}\n")?;
    assert!(super::run_verify(&bad_rust.path, &[]).is_err());

    let bad_tier0 = TestTempDir::new("run-verify-tier0")?;
    bad_tier0.write("docs/verification.md", &sample_valid_tcb_manifest(""))?;
    bad_tier0
        .write("crates/symbiote-petri/Cargo.toml", "[package]\nname = \"symbiote-petri\"\n")?;
    bad_tier0.write(
        "crates/symbiote-petri/src/lib.rs",
        "#![forbid(unsafe_code)]\npub fn leak_session() {}\n",
    )?;
    assert!(super::run_verify(&bad_tier0.path, &[]).is_err());

    let bad_checks = TestTempDir::new("run-verify-checks")?;
    bad_checks.write("docs/verification.md", &sample_valid_tcb_manifest(""))?;
    assert!(super::run_verify(&bad_checks.path, &[]).is_err());
    Ok(())
}

#[test]
fn resolve_repo_root_prefers_checkout_directory_and_falls_back_to_manifest_parent()
-> Result<(), String> {
    let compiled_checkout = TestTempDir::new("repo-root-compiled")?;
    compiled_checkout.write("xtask/Cargo.toml", "[package]\nname = \"xtask\"\n")?;
    let compiled_subdir = compiled_checkout.path.join("crates/demo");
    fs::create_dir_all(&compiled_subdir)
        .map_err(|err| format!("failed to create compiled subdir: {err}"))?;
    let manifest_dir = compiled_checkout.path.join("xtask");
    let canonical_compiled_root = fs::canonicalize(&compiled_checkout.path)
        .map_err(|err| format!("failed to canonicalize compiled root: {err}"))?;

    let with_git = TestTempDir::new("repo-root-git")?;
    with_git.write(".git", "gitdir: ../main/.git/worktrees/linked\n")?;
    let canonical_with_git = fs::canonicalize(&with_git.path)
        .map_err(|err| format!("failed to canonicalize git root: {err}"))?;
    assert_eq!(
        super::resolve_repo_root_in(Some(&with_git.path), None, &manifest_dir),
        Ok(canonical_with_git.clone())
    );
    assert_eq!(
        super::resolve_repo_root_in(Some(&with_git.path), Some(&manifest_dir), &manifest_dir),
        Ok(canonical_with_git)
    );

    let with_xtask_manifest = TestTempDir::new("repo-root-xtask")?;
    with_xtask_manifest.write("xtask/Cargo.toml", "[package]\nname = \"xtask\"\n")?;
    let canonical_with_xtask = fs::canonicalize(&with_xtask_manifest.path)
        .map_err(|err| format!("failed to canonicalize xtask root: {err}"))?;
    assert_eq!(
        super::resolve_repo_root_in(Some(&with_xtask_manifest.path), None, &manifest_dir),
        Ok(canonical_with_xtask)
    );

    // Unset CARGO_MANIFEST_DIR inside compiled checkout falls back to canonical compiled root.
    assert_eq!(
        super::resolve_repo_root_in(Some(&compiled_subdir), None, &manifest_dir),
        Ok(canonical_compiled_root.clone())
    );
    assert_eq!(
        super::resolve_repo_root_in(Some(&compiled_subdir), Some(&manifest_dir), &manifest_dir),
        Ok(canonical_compiled_root.clone())
    );

    // Matching runtime CARGO_MANIFEST_DIR outside any checkout uses canonical compiled root.
    let fs_root =
        canonical_compiled_root.ancestors().last().ok_or("compiled root has no filesystem root")?;
    let canonical_fs_root = fs::canonicalize(fs_root)
        .map_err(|err| format!("failed to canonicalize filesystem root: {err}"))?;
    if super::has_checkout_root_markers(fs_root)? {
        assert_eq!(
            super::resolve_repo_root_in(Some(fs_root), Some(&manifest_dir), &manifest_dir),
            Ok(canonical_fs_root)
        );
    } else {
        assert_eq!(
            super::resolve_repo_root_in(Some(fs_root), Some(&manifest_dir), &manifest_dir),
            Ok(canonical_compiled_root.clone())
        );
        assert!(
            super::resolve_repo_root_in(Some(fs_root), Some(fs_root), fs_root).is_err(),
            "root manifest dir has no parent repository directory"
        );
    }
    assert_eq!(
        super::resolve_repo_root_from(fs_root),
        Err("xtask manifest has no parent repository directory".to_owned())
    );
    let empty = TestTempDir::new("repo-root-empty")?;
    let empty_canonical = fs::canonicalize(&empty.path)
        .map_err(|err| format!("failed to canonicalize empty temp dir: {err}"))?;
    if super::any_ancestor_has_checkout_root_markers(empty_canonical.ancestors().skip(1))? {
        let err_empty_inside_ancestor =
            super::resolve_repo_root_in(Some(&empty.path), Some(&manifest_dir), &manifest_dir)
                .err()
                .ok_or("expected empty dir inside checkout TMPDIR to fail closed")?;
        assert!(
            err_empty_inside_ancestor.contains("inside another checkout rather than at its root"),
            "unexpected empty-in-checkout error: {err_empty_inside_ancestor}"
        );
    } else {
        assert_eq!(
            super::resolve_repo_root_in(Some(&empty.path), Some(&manifest_dir), &manifest_dir),
            Ok(canonical_compiled_root)
        );
    }

    Ok(())
}

#[test]
fn resolve_repo_root_requires_marked_compiled_parent_for_inside_compiled_checkout()
-> Result<(), String> {
    let unmarked_compiled = TestTempDir::new("repo-root-unmarked-compiled")?;
    let unmarked_manifest = unmarked_compiled.path.join("xtask");
    let unmarked_subdir = unmarked_compiled.path.join("crates/sub");
    fs::create_dir_all(&unmarked_manifest)
        .map_err(|err| format!("failed to create unmarked manifest dir: {err}"))?;
    fs::create_dir_all(&unmarked_subdir)
        .map_err(|err| format!("failed to create unmarked subdir: {err}"))?;
    let canonical_unmarked = fs::canonicalize(&unmarked_compiled.path)
        .map_err(|err| format!("failed to canonicalize unmarked compiled dir: {err}"))?;
    let unmarked_has_ancestor =
        super::any_ancestor_has_checkout_root_markers(canonical_unmarked.ancestors().skip(1))?;
    let unmarked_unset_err =
        super::resolve_repo_root_in(Some(&unmarked_subdir), None, &unmarked_manifest).err().ok_or(
            "expected unmarked compiled parent to refuse when CARGO_MANIFEST_DIR is unset",
        )?;
    if unmarked_has_ancestor {
        assert!(
            unmarked_unset_err.contains("inside another checkout rather than at its root"),
            "unexpected unmarked-in-checkout unset error: {unmarked_unset_err}"
        );
        let unmarked_match_err = super::resolve_repo_root_in(
            Some(&unmarked_subdir),
            Some(&unmarked_manifest),
            &unmarked_manifest,
        )
        .err()
        .ok_or("expected unmarked compiled parent inside checkout TMPDIR to refuse")?;
        assert!(
            unmarked_match_err.contains("inside another checkout rather than at its root"),
            "unexpected unmarked-in-checkout matching error: {unmarked_match_err}"
        );
    } else {
        assert!(
            unmarked_unset_err.contains("CARGO_MANIFEST_DIR is unset")
                && unmarked_unset_err.contains("outside any checkout"),
            "unexpected unmarked outside-checkout unset error: {unmarked_unset_err}"
        );
        assert_eq!(
            super::resolve_repo_root_in(
                Some(&unmarked_subdir),
                Some(&unmarked_manifest),
                &unmarked_manifest,
            ),
            Ok(canonical_unmarked)
        );
    }
    Ok(())
}

#[test]
fn resolve_repo_root_refuses_unavailable_missing_and_outside_checkout_cwd() -> Result<(), String> {
    let compiled_checkout = TestTempDir::new("repo-root-refuse-compiled")?;
    compiled_checkout.write("xtask/Cargo.toml", "[package]\nname = \"xtask\"\n")?;
    let manifest_dir = compiled_checkout.path.join("xtask");
    let canonical_compiled_root = fs::canonicalize(&compiled_checkout.path)
        .map_err(|err| format!("failed to canonicalize compiled root: {err}"))?;
    let fs_root =
        canonical_compiled_root.ancestors().last().ok_or("compiled root has no filesystem root")?;

    let other_checkout = TestTempDir::new("repo-root-refuse-other")?;
    other_checkout.write("xtask/Cargo.toml", "[package]\nname = \"xtask\"\n")?;
    let other_subdir = other_checkout.path.join("crates/other");
    fs::create_dir_all(&other_subdir)
        .map_err(|err| format!("failed to create other subdir: {err}"))?;

    let empty = TestTempDir::new("repo-root-refuse-empty")?;
    let nonexistent_cwd = empty.path.join("does-not-exist");

    // Matching runtime CARGO_MANIFEST_DIR refuses unavailable, missing, or other-checkout cwd.
    let err_matching_none_cwd =
        super::resolve_repo_root_in(None, Some(&manifest_dir), &manifest_dir)
            .err()
            .ok_or("expected matching env with unavailable cwd to fail closed")?;
    assert!(
        err_matching_none_cwd.contains("current directory is unavailable"),
        "unexpected matching unavailable cwd error: {err_matching_none_cwd}"
    );
    let err_matching_missing_cwd =
        super::resolve_repo_root_in(Some(&nonexistent_cwd), Some(&manifest_dir), &manifest_dir)
            .err()
            .ok_or("expected matching env with missing cwd to fail closed")?;
    assert!(
        err_matching_missing_cwd.contains("cannot canonicalize current directory"),
        "unexpected matching missing cwd error: {err_matching_missing_cwd}"
    );
    let err_matching_other_subdir =
        super::resolve_repo_root_in(Some(&other_subdir), Some(&manifest_dir), &manifest_dir)
            .err()
            .ok_or("expected matching env in another checkout's subdir to fail closed")?;
    assert!(
        err_matching_other_subdir.contains("inside another checkout rather than at its root")
            && err_matching_other_subdir.contains(&other_subdir.display().to_string())
            && err_matching_other_subdir.contains("Change into the target checkout root"),
        "unexpected matching other subdir error: {err_matching_other_subdir}"
    );

    // Unset CARGO_MANIFEST_DIR outside compiled checkout refuses fail-closed.
    let err_other_subdir = super::resolve_repo_root_in(Some(&other_subdir), None, &manifest_dir)
        .err()
        .ok_or("expected unset env in another checkout's subdir to fail closed")?;
    assert!(
        err_other_subdir.contains("inside another checkout rather than at its root")
            && err_other_subdir.contains(&other_subdir.display().to_string())
            && err_other_subdir.contains("Change into the target checkout root"),
        "unexpected outside subdir error: {err_other_subdir}"
    );
    let canonical_fs_root = fs::canonicalize(fs_root)
        .map_err(|err| format!("failed to canonicalize filesystem root: {err}"))?;
    if super::has_checkout_root_markers(fs_root)? {
        assert_eq!(
            super::resolve_repo_root_in(Some(fs_root), None, &manifest_dir),
            Ok(canonical_fs_root)
        );
    } else {
        let err_fs_root = super::resolve_repo_root_in(Some(fs_root), None, &manifest_dir)
            .err()
            .ok_or("expected unset env at filesystem root to fail closed")?;
        assert!(
            err_fs_root.contains("CARGO_MANIFEST_DIR is unset")
                && err_fs_root.contains("outside any checkout"),
            "unexpected filesystem root error: {err_fs_root}"
        );
        assert!(super::resolve_repo_root_in(Some(fs_root), None, fs_root).is_err());
    }
    assert!(super::resolve_repo_root_in(Some(&empty.path), None, &manifest_dir).is_err());
    assert!(super::resolve_repo_root_in(Some(&empty.path), None, fs_root).is_err());
    let err_unset_missing_cwd =
        super::resolve_repo_root_in(Some(&nonexistent_cwd), None, &manifest_dir)
            .err()
            .ok_or("expected unset env with missing cwd to fail closed")?;
    assert!(
        err_unset_missing_cwd.contains("cannot canonicalize current directory"),
        "unexpected unset missing cwd error: {err_unset_missing_cwd}"
    );
    let err_none_cwd = super::resolve_repo_root_in(None, None, &manifest_dir)
        .err()
        .ok_or("expected unset env with unavailable cwd to fail closed")?;
    assert!(
        err_none_cwd.contains("current directory is unavailable"),
        "unexpected unavailable cwd error: {err_none_cwd}"
    );

    Ok(())
}

#[test]
fn resolve_repo_root_fails_closed_on_marker_inspection_errors() -> Result<(), String> {
    let compiled_checkout = TestTempDir::new("repo-root-marker-compiled")?;
    compiled_checkout.write("xtask/Cargo.toml", "[package]\nname = \"xtask\"\n")?;
    let manifest_dir = compiled_checkout.path.join("xtask");
    let canonical_compiled_root = fs::canonicalize(&compiled_checkout.path)
        .map_err(|err| format!("failed to canonicalize compiled root: {err}"))?;

    // Marker lookup treats NotADirectory and non-file `xtask/Cargo.toml` as absent,
    // while propagating non-NotFound/NotADirectory I/O errors fail-closed.
    let not_a_dir_marker = compiled_checkout.path.join("not-a-dir");
    compiled_checkout.write("not-a-dir/xtask", "regular file blocking xtask/Cargo.toml\n")?;
    assert_eq!(
        super::resolve_repo_root_in(Some(&not_a_dir_marker), Some(&manifest_dir), &manifest_dir),
        Ok(canonical_compiled_root.clone())
    );
    let dir_as_manifest = compiled_checkout.path.join("manifest-dir");
    fs::create_dir_all(dir_as_manifest.join("xtask/Cargo.toml"))
        .map_err(|err| format!("failed to create directory at xtask/Cargo.toml: {err}"))?;
    assert_eq!(
        super::resolve_repo_root_in(Some(&dir_as_manifest), Some(&manifest_dir), &manifest_dir),
        Ok(canonical_compiled_root)
    );
    let nul_canon_err =
        super::resolve_repo_root_in(Some(Path::new("bad\0dir")), None, &manifest_dir)
            .err()
            .ok_or("expected NUL path canonicalization to fail closed")?;
    assert!(
        nul_canon_err.contains("cannot canonicalize current directory"),
        "unexpected NUL canonicalization error: {nul_canon_err}"
    );
    let nul_marker_err = super::has_checkout_root_markers(Path::new("bad\0dir"))
        .err()
        .ok_or("expected NUL path marker inspection to fail closed")?;
    assert!(
        nul_marker_err.contains("cannot inspect checkout marker"),
        "unexpected NUL marker error: {nul_marker_err}"
    );

    #[cfg(unix)]
    {
        // Place self-referential symlink loops under `target/` so `check_no_python`
        // never encounters ELOOP when `TMPDIR` lies inside the checkout.
        let broken_root = compiled_checkout.path.join("target/broken-marker");
        let broken_ancestor_sub = broken_root.join("sub");
        let broken_xtask = broken_root.join("xtask");
        fs::create_dir_all(&broken_xtask)
            .map_err(|err| format!("failed to create broken-marker/xtask: {err}"))?;
        fs::create_dir_all(&broken_ancestor_sub)
            .map_err(|err| format!("failed to create broken-marker/sub: {err}"))?;
        std::os::unix::fs::symlink("Cargo.toml", broken_xtask.join("Cargo.toml"))
            .map_err(|err| format!("failed to create symlink loop: {err}"))?;
        let cwd_loop_err = super::resolve_repo_root_in(Some(&broken_root), None, &manifest_dir)
            .err()
            .ok_or("expected cwd symlink loop marker inspection to fail closed")?;
        assert!(
            cwd_loop_err.contains("cannot inspect checkout marker"),
            "unexpected cwd symlink loop error: {cwd_loop_err}"
        );
        let loop_err = super::resolve_repo_root_in(Some(&broken_ancestor_sub), None, &manifest_dir)
            .err()
            .ok_or("expected ancestor symlink loop marker inspection to fail closed")?;
        assert!(
            loop_err.contains("cannot inspect checkout marker"),
            "unexpected symlink loop error: {loop_err}"
        );
        let compiled_loop_err =
            super::resolve_repo_root_in(Some(&broken_ancestor_sub), None, &broken_xtask)
                .err()
                .ok_or("expected compiled-root symlink loop marker inspection to fail closed")?;
        assert!(
            compiled_loop_err.contains("cannot inspect checkout marker"),
            "unexpected compiled-root symlink loop error: {compiled_loop_err}"
        );
    }

    Ok(())
}

#[test]
fn resolve_repo_root_refuses_nested_worktree_subdir_and_allows_deleted_compiled_tree_at_root()
-> Result<(), String> {
    let compiled_checkout = TestTempDir::new("repo-root-nested-compiled")?;
    compiled_checkout.write("xtask/Cargo.toml", "[package]\nname = \"xtask\"\n")?;
    let manifest_dir = compiled_checkout.path.join("xtask");

    let nested_git_root = compiled_checkout.path.join(".worktrees/b");
    let nested_git_subdir = nested_git_root.join("crates");
    fs::create_dir_all(&nested_git_subdir)
        .map_err(|err| format!("failed to create nested git worktree subdir: {err}"))?;
    compiled_checkout.write(".worktrees/b/.git", "gitdir: ../../../.git/worktrees/b\n")?;
    let err_nested_git = super::resolve_repo_root_in(Some(&nested_git_subdir), None, &manifest_dir)
        .err()
        .ok_or("expected nested .git worktree subdir to fail closed when env is unset")?;
    assert!(
        err_nested_git.contains("inside another checkout rather than at its root")
            && err_nested_git.contains("Change into the target checkout root"),
        "unexpected nested worktree error: {err_nested_git}"
    );
    let err_nested_git_matching =
        super::resolve_repo_root_in(Some(&nested_git_subdir), Some(&manifest_dir), &manifest_dir)
            .err()
            .ok_or(
                "expected nested .git worktree subdir to fail closed when env matches compiled",
            )?;
    assert!(
        err_nested_git_matching.contains("inside another checkout rather than at its root")
            && err_nested_git_matching.contains("Change into the target checkout root"),
        "unexpected matching nested worktree error: {err_nested_git_matching}"
    );
    let canonical_nested_git_root = fs::canonicalize(&nested_git_root)
        .map_err(|err| format!("failed to canonicalize nested git root: {err}"))?;
    assert_eq!(
        super::resolve_repo_root_in(Some(&nested_git_root), None, &manifest_dir),
        Ok(canonical_nested_git_root)
    );

    let nested_xtask_subdir = compiled_checkout.path.join("target/b/crates");
    fs::create_dir_all(&nested_xtask_subdir)
        .map_err(|err| format!("failed to create nested xtask checkout subdir: {err}"))?;
    compiled_checkout.write("target/b/xtask/Cargo.toml", "[package]\nname = \"xtask\"\n")?;
    assert!(
        super::resolve_repo_root_in(Some(&nested_xtask_subdir), None, &manifest_dir).is_err(),
        "expected nested xtask checkout subdir to fail closed when env is unset"
    );
    assert!(
        super::resolve_repo_root_in(Some(&nested_xtask_subdir), Some(&manifest_dir), &manifest_dir)
            .is_err(),
        "expected nested xtask checkout subdir to fail closed when env matches compiled"
    );

    // Trusted-base binary copied out of a deleted worktree still works when invoked
    // from a marked checkout root with CARGO_MANIFEST_DIR unset.
    let with_git = TestTempDir::new("repo-root-deleted-git")?;
    with_git.write(".git", "gitdir: ../main/.git/worktrees/linked\n")?;
    let with_xtask_manifest = TestTempDir::new("repo-root-deleted-xtask")?;
    with_xtask_manifest.write("xtask/Cargo.toml", "[package]\nname = \"xtask\"\n")?;
    let empty = TestTempDir::new("repo-root-deleted-empty")?;
    let missing_manifest = empty.path.join("missing/xtask");

    let canonical_with_git = fs::canonicalize(&with_git.path)
        .map_err(|err| format!("failed to canonicalize deleted-tree git root: {err}"))?;
    let canonical_with_xtask = fs::canonicalize(&with_xtask_manifest.path)
        .map_err(|err| format!("failed to canonicalize deleted-tree xtask root: {err}"))?;
    assert_eq!(
        super::resolve_repo_root_in(Some(&with_git.path), None, &missing_manifest),
        Ok(canonical_with_git)
    );
    assert_eq!(
        super::resolve_repo_root_in(Some(&with_xtask_manifest.path), None, &missing_manifest),
        Ok(canonical_with_xtask)
    );
    // Missing or inaccessible manifest paths still fail closed whenever compiled_manifest_dir
    // is needed (non-root cwd with unset env, or any set CARGO_MANIFEST_DIR).
    let stale_unset_err = super::resolve_repo_root_in(Some(&empty.path), None, &missing_manifest)
        .err()
        .ok_or("missing compiled manifest must fail closed outside checkout roots")?;
    assert!(
        stale_unset_err.contains(&missing_manifest.display().to_string())
            && stale_unset_err.contains("outlived its build checkout")
            && stale_unset_err
                .contains("Change into the target checkout root before running `xtask` directly"),
        "expected stale-binary recovery guidance when CARGO_MANIFEST_DIR is unset, got: {stale_unset_err}"
    );
    assert!(
        super::resolve_repo_root_in(None, None, &missing_manifest).is_err(),
        "missing compiled manifest must fail closed when cwd is unavailable"
    );
    assert!(
        super::resolve_repo_root_in(Some(&empty.path), Some(&missing_manifest), &missing_manifest,)
            .is_err(),
        "identical missing paths must never count as MatchesCompiled"
    );
    assert!(
        super::resolve_repo_root_in(Some(&empty.path), Some(&missing_manifest), &manifest_dir)
            .is_err(),
        "missing runtime manifest must fail closed"
    );
    let stale_err =
        super::resolve_repo_root_in(Some(&with_git.path), Some(&manifest_dir), &missing_manifest)
            .err()
            .ok_or("missing compiled manifest must fail closed when CARGO_MANIFEST_DIR is set")?;
    assert!(
        stale_err.contains(&missing_manifest.display().to_string())
            && stale_err.contains(&manifest_dir.display().to_string())
            && stale_err.contains("CARGO_TARGET_DIR")
            && stale_err.contains("cargo clean --manifest-path xtask/Cargo.toml -p xtask"),
        "expected both paths and recovery guidance for stale binary error, got: {stale_err}"
    );

    Ok(())
}

#[test]
fn resolve_repo_root_refuses_mismatched_manifest_and_canonicalizes_symlinks() -> Result<(), String>
{
    let compiled_checkout = TestTempDir::new("repo-root-mismatch-compiled")?;
    compiled_checkout.write("xtask/Cargo.toml", "[package]\nname = \"xtask\"\n")?;
    let manifest_dir = compiled_checkout.path.join("xtask");
    let canonical_compiled_root = fs::canonicalize(&compiled_checkout.path)
        .map_err(|err| format!("failed to canonicalize compiled root: {err}"))?;

    let other_checkout = TestTempDir::new("repo-root-mismatch-other")?;
    other_checkout.write("xtask/Cargo.toml", "[package]\nname = \"xtask\"\n")?;
    let other_manifest_dir = other_checkout.path.join("xtask");
    let canonical_other_root = fs::canonicalize(&other_checkout.path)
        .map_err(|err| format!("failed to canonicalize other root: {err}"))?;

    let with_git = TestTempDir::new("repo-root-mismatch-git")?;
    with_git.write(".git", "gitdir: ../main/.git/worktrees/linked\n")?;
    let empty = TestTempDir::new("repo-root-mismatch-empty")?;

    // Mismatched runtime CARGO_MANIFEST_DIR fails closed regardless of current_dir markers.
    let err_with_git =
        super::resolve_repo_root_in(Some(&with_git.path), Some(&other_manifest_dir), &manifest_dir)
            .err()
            .ok_or("expected mismatched manifest dir with .git to fail closed")?;
    assert!(
        err_with_git.contains(&canonical_compiled_root.display().to_string()),
        "missing built checkout: {err_with_git}"
    );
    assert!(
        err_with_git.contains(&canonical_other_root.display().to_string()),
        "missing caller checkout: {err_with_git}"
    );
    assert!(
        err_with_git.contains("CARGO_TARGET_DIR")
            && err_with_git.contains("cargo clean --manifest-path xtask/Cargo.toml -p xtask"),
        "missing guidance: {err_with_git}"
    );

    let err_without_markers =
        super::resolve_repo_root_in(Some(&empty.path), Some(&other_manifest_dir), &manifest_dir)
            .err()
            .ok_or("expected mismatched manifest dir without markers to fail closed")?;
    assert!(err_without_markers.contains("CARGO_TARGET_DIR"));

    // Filesystem root has no parent, exercising checkout_label fallback on both sides.
    let fs_root =
        canonical_compiled_root.ancestors().last().ok_or("compiled root has no filesystem root")?;
    let canonical_fs_root = fs::canonicalize(fs_root)
        .map_err(|err| format!("failed to canonicalize filesystem root: {err}"))?;
    let expected_root_label = format!("`{}`", canonical_fs_root.display());
    let err_root_compiled =
        super::resolve_repo_root_in(Some(&with_git.path), Some(&other_manifest_dir), fs_root)
            .err()
            .ok_or("expected root compiled manifest mismatch to fail closed")?;
    assert!(
        err_root_compiled.contains(&expected_root_label),
        "expected `{expected_root_label}` in: {err_root_compiled}"
    );
    let err_root_runtime =
        super::resolve_repo_root_in(Some(&with_git.path), Some(fs_root), &manifest_dir)
            .err()
            .ok_or("expected root runtime manifest mismatch to fail closed")?;
    assert!(
        err_root_runtime.contains(&expected_root_label),
        "expected `{expected_root_label}` in: {err_root_runtime}"
    );

    #[cfg(unix)]
    {
        let real_checkout = TestTempDir::new("repo-root-symlink-real")?;
        real_checkout.write("xtask/Cargo.toml", "[package]\nname = \"xtask\"\n")?;
        let real_subdir = real_checkout.path.join("crates");
        fs::create_dir_all(&real_subdir)
            .map_err(|err| format!("failed to create real subdir: {err}"))?;
        let canonical_real = fs::canonicalize(&real_checkout.path)
            .map_err(|err| format!("failed to canonicalize real checkout: {err}"))?;
        let symlink_holder = TestTempDir::new("repo-root-symlink-alias")?;
        let alias_manifest = symlink_holder.path.join("xtask");
        std::os::unix::fs::symlink(canonical_real.join("xtask"), &alias_manifest)
            .map_err(|err| format!("failed to create symlink: {err}"))?;

        // Forward symlink: runtime points via symlink to compiled manifest dir.
        assert_eq!(
            super::resolve_repo_root_in(
                Some(&real_subdir),
                Some(&alias_manifest),
                &real_checkout.path.join("xtask"),
            ),
            Ok(canonical_real.clone())
        );

        // Reverse symlink: compiled manifest dir is a symlink to real checkout,
        // runtime is real checkout, no cwd markers -> resolves to canonical real checkout, not alias.
        assert_eq!(
            super::resolve_repo_root_in(
                Some(&real_subdir),
                Some(&real_checkout.path.join("xtask")),
                &alias_manifest,
            ),
            Ok(canonical_real)
        );
    }

    Ok(())
}

#[test]
fn repo_root_decision_refuses_mismatched_runtime_manifest_fail_closed() {
    use super::{CurrentDirCheckout, RepoRootDecision, RuntimeManifestStatus, decide_repo_root};

    let manifest_statuses = [
        RuntimeManifestStatus::Unset,
        RuntimeManifestStatus::MatchesCompiled,
        RuntimeManifestStatus::DiffersFromCompiled,
    ];
    let current_states = [
        CurrentDirCheckout::CheckoutRoot,
        CurrentDirCheckout::InsideCompiledCheckout,
        CurrentDirCheckout::InsideOtherCheckout,
        CurrentDirCheckout::OutsideAnyCheckout,
    ];
    for runtime_manifest in manifest_statuses {
        for current_dir in current_states {
            let decision = decide_repo_root(runtime_manifest, current_dir);
            let expected = match (runtime_manifest, current_dir) {
                (RuntimeManifestStatus::DiffersFromCompiled, _) => {
                    RepoRootDecision::RefuseMismatchedCheckout
                }
                (
                    RuntimeManifestStatus::Unset | RuntimeManifestStatus::MatchesCompiled,
                    CurrentDirCheckout::CheckoutRoot,
                ) => RepoRootDecision::UseCurrentDir,
                (
                    RuntimeManifestStatus::Unset | RuntimeManifestStatus::MatchesCompiled,
                    CurrentDirCheckout::InsideOtherCheckout,
                )
                | (RuntimeManifestStatus::Unset, CurrentDirCheckout::OutsideAnyCheckout) => {
                    RepoRootDecision::RefuseOutsideCheckout
                }
                (RuntimeManifestStatus::Unset, CurrentDirCheckout::InsideCompiledCheckout)
                | (
                    RuntimeManifestStatus::MatchesCompiled,
                    CurrentDirCheckout::InsideCompiledCheckout
                    | CurrentDirCheckout::OutsideAnyCheckout,
                ) => RepoRootDecision::UseCompiledManifestParent,
            };
            assert_eq!(decision, expected);
            assert_eq!(
                decision == RepoRootDecision::RefuseMismatchedCheckout,
                runtime_manifest == RuntimeManifestStatus::DiffersFromCompiled
            );
            assert_eq!(
                decision == RepoRootDecision::RefuseOutsideCheckout,
                runtime_manifest != RuntimeManifestStatus::DiffersFromCompiled
                    && (current_dir == CurrentDirCheckout::InsideOtherCheckout
                        || (runtime_manifest == RuntimeManifestStatus::Unset
                            && current_dir == CurrentDirCheckout::OutsideAnyCheckout))
            );
        }
    }
}
