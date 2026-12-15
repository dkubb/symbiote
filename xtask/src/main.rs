//! Self-hosted repository automation for `symbiote`.

#![forbid(unsafe_code)]

mod coverage;
mod domain;
mod primitive_audit;
mod verify_checks;

use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::fs;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::str::FromStr as _;
use std::sync::LazyLock;

use proc_macro2::{Delimiter, TokenStream, TokenTree};
use regex_lite::Regex;
use syn::ext::IdentExt as _;

static NEGATIVE_NUMERIC_VALUE_RE: LazyLock<Regex> = LazyLock::new(|| {
    #[expect(
        clippy::expect_used,
        reason = "compile-time static regex literal verified by unit tests"
    )]
    Regex::new(r"^-[0-9]+$").expect("NEGATIVE_NUMERIC_VALUE_RE must compile")
});

static PYTHON_PROGRAM_RE: LazyLock<Regex> = LazyLock::new(|| {
    #[expect(
        clippy::expect_used,
        reason = "compile-time static regex literal verified by unit tests"
    )]
    Regex::new(r"(?i)(?:^|[/\\])(?:python|pypy)[0-9.]*$").expect("PYTHON_PROGRAM_RE must compile")
});

// Intentionally unanchored ASCII identifier-run extractor for Tier 0 vocabulary scans.
static ASCII_IDENT_RUN_RE: LazyLock<Regex> = LazyLock::new(|| {
    #[expect(
        clippy::expect_used,
        reason = "compile-time static regex literal verified by unit tests"
    )]
    Regex::new(r"[A-Za-z0-9_]+").expect("ASCII_IDENT_RUN_RE must compile")
});

/// Supported `cargo xtask` subcommands.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TaskCommand {
    /// Type-check workspace and `xtask`.
    #[verin(wire = "check")]
    Check,
    /// Check formatting across workspace and `xtask`.
    #[verin(wire = "fmt-check")]
    FmtCheck,
    /// Run Clippy across workspace and `xtask`.
    #[verin(wire = "lint")]
    Lint,
    /// Run unit, integration, and doc tests.
    #[verin(wire = "test")]
    Test,
    /// Check Markdown files with `mado`.
    #[verin(wire = "docs")]
    Docs,
    /// Build rustdoc with warnings denied.
    #[verin(wire = "doc-build")]
    DocBuild,
    /// Verify AST hygiene, layer isolation, and TCB manifest.
    #[verin(wire = "verify")]
    Verify,
    /// Run Verus formal verification on Verus-enabled crates.
    #[verin(wire = "verus")]
    Verus,
    /// Run LLVM-cov coverage gate (`--floor`, `--report-only`, or strict default) across the workspace.
    #[verin(wire = "coverage")]
    Coverage,
    /// Run opt-in DST-only LLVM-cov coverage across production crates.
    #[verin(wire = "dst-cov")]
    DstCov,
    /// Run `cargo-deny` supply-chain checks.
    #[verin(wire = "deny")]
    Deny,
    /// Run diff-scoped RTI isolated coverage and mutation gate.
    #[verin(wire = "rti")]
    Rti,
    /// Run full-workspace RTI isolated coverage and mutation audit.
    #[verin(wire = "rti-all")]
    RtiAll,
    /// Run `ast-grep` primitive-obsession audit across crates and apps.
    #[verin(wire = "primitive-audit")]
    PrimitiveAudit,
    /// Run the full PR verification gate.
    #[verin(wire = "ci")]
    Ci,
}

pub(crate) fn is_valid_xtask_command(raw: &str) -> bool {
    TaskCommand::parse(raw).is_ok()
}

fn main() -> ExitCode {
    let mut args = env::args().skip(1);
    let Some(raw_cmd) = args.next() else {
        print_usage();
        return ExitCode::FAILURE;
    };
    let extra_args: Vec<String> = args.collect();

    let Ok(cmd) = TaskCommand::parse(&raw_cmd) else {
        eprintln!("unknown xtask command: `{raw_cmd}`");
        print_usage();
        return ExitCode::FAILURE;
    };

    let repo_root = match resolve_repo_root() {
        Ok(path) => path,
        Err(err) => {
            eprintln!("error: {err}");
            return ExitCode::FAILURE;
        }
    };

    match dispatch(cmd, &repo_root, &extra_args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("xtask `{}` failed: {err}", cmd.as_str());
            ExitCode::FAILURE
        }
    }
}

fn print_usage() {
    eprintln!("Usage: cargo xtask <command>");
    eprintln!("Commands:");
    for &variant in TaskCommand::members() {
        if variant == TaskCommand::Coverage {
            eprintln!("  coverage [--floor|--report-only]");
        } else {
            eprintln!("  {}", variant.as_str());
        }
    }
}

fn resolve_repo_root() -> Result<PathBuf, String> {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    manifest_dir
        .parent()
        .map(Path::to_path_buf)
        .ok_or_else(|| "xtask manifest has no parent repository directory".to_owned())
}

fn dispatch(cmd: TaskCommand, repo_root: &Path, extra_args: &[String]) -> Result<(), String> {
    match cmd {
        TaskCommand::Check => run_check(repo_root),
        TaskCommand::FmtCheck => run_fmt_check(repo_root),
        TaskCommand::Lint => run_lint(repo_root),
        TaskCommand::Test => run_test(repo_root),
        TaskCommand::Docs => run_docs(repo_root),
        TaskCommand::DocBuild => run_doc_build(repo_root),
        TaskCommand::Verify => run_verify(repo_root),
        TaskCommand::Verus => run_verus(repo_root),
        TaskCommand::Coverage => coverage::run(repo_root, extra_args),
        TaskCommand::DstCov => run_dst_coverage(repo_root, extra_args),
        TaskCommand::Deny => run_deny(repo_root),
        TaskCommand::Rti => run_rti(repo_root, false, extra_args),
        TaskCommand::RtiAll => run_rti(repo_root, true, extra_args),
        TaskCommand::PrimitiveAudit => primitive_audit::run(repo_root, extra_args),
        TaskCommand::Ci => {
            run_fmt_check(repo_root)?;
            run_check(repo_root)?;
            run_lint(repo_root)?;
            run_test(repo_root)?;
            run_docs(repo_root)?;
            run_doc_build(repo_root)?;
            run_verify(repo_root)?;
            run_verus(repo_root)
        }
    }
}

fn resolve_rti_mutants_bin(repo_root: &Path, override_value: Option<String>) -> Option<String> {
    if let Some(value) = override_value.filter(|value| !value.trim().is_empty()) {
        return Some(value);
    }
    let parent = repo_root.parent()?;
    for profile in ["release", "debug"] {
        let candidate =
            parent.join("verus-mutants/target").join(profile).join("cargo-verus-mutants");
        if candidate.is_file() {
            return Some(candidate.to_string_lossy().into_owned());
        }
    }
    None
}

fn rti_env_vars_with(
    toolchain_override: Option<String>,
    mutants_bin: Option<String>,
) -> Vec<(&'static str, String)> {
    // Out-of-line `#[path = "../tests/property/<mod>.rs"]` modules make
    // `proptest`'s default `SourceParallel` failure persistence resolve
    // `proptest-regressions/../tests/property/<mod>.txt`, writing files into
    // `tests/property/` whenever a property test kills a mutant and causing
    // `rti`'s workspace watcher to abort as superseded.
    //
    // Also default `RTI_COVERAGE_TOOLCHAIN` to the workspace's pinned nightly
    // coverage toolchain (`>= 1.100.1` MSRV) so `rti`'s instrumented build does
    // not fall back to an older host nightly rejected by `rust-version`.
    let coverage_toolchain = toolchain_override
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| coverage::DEFAULT_COVERAGE_TOOLCHAIN.to_owned());
    let mut envs = vec![
        ("PROPTEST_DISABLE_FAILURE_PERSISTENCE", "1".to_owned()),
        ("RTI_COVERAGE_TOOLCHAIN", coverage_toolchain),
    ];
    if let Some(bin) = mutants_bin.filter(|value| !value.trim().is_empty()) {
        envs.push(("RTI_MUTANTS", bin));
    }
    envs
}

fn rti_env_vars(repo_root: &Path) -> Vec<(&'static str, String)> {
    let toolchain_override = env::var("RTI_COVERAGE_TOOLCHAIN").ok();
    let mutants_bin = resolve_rti_mutants_bin(repo_root, env::var("RTI_MUTANTS").ok());
    rti_env_vars_with(toolchain_override, mutants_bin)
}

fn run_rti(repo_root: &Path, all_functions: bool, extra_args: &[String]) -> Result<(), String> {
    let rti_bin = env::var("RTI_BIN").unwrap_or_else(|_| "rti".to_owned());
    let mut owned_args = vec!["--coverage".to_owned(), "--mutate".to_owned()];
    if all_functions {
        owned_args.push("--all-functions".to_owned());
    }
    owned_args.extend(extra_args.iter().cloned());
    let arg_refs: Vec<&str> = owned_args.iter().map(String::as_str).collect();
    let envs = rti_env_vars(repo_root);
    run_status(repo_root, &rti_bin, &arg_refs, &envs)
}

pub(crate) fn run_status(
    repo_root: &Path,
    program: &str,
    args: &[&str],
    envs: &[(&str, String)],
) -> Result<(), String> {
    let mut command = Command::new(program);
    command.current_dir(repo_root).args(args).stdin(Stdio::inherit());
    for (k, v) in envs {
        command.env(k, v);
    }
    let status = command.status().map_err(|err| format!("failed to spawn `{program}`: {err}"))?;
    if !status.success() {
        return Err(format!("`{program} {}` exited with {status}", args.join(" ")));
    }
    Ok(())
}

const UNIFIED_CHECK_FEATURES: &[&str] = &["proptest", "serde", "schemars", "routing"];
const ISOLATED_LIB_CHECK_FEATURES: &[&str] = &["serde", "schemars", "routing"];

fn run_check(repo_root: &Path) -> Result<(), String> {
    run_status(repo_root, "cargo", &["check", "--workspace", "--all-targets"], &[])?;
    let unified_features = discover_unified_check_features(repo_root)?;
    if !unified_features.is_empty() {
        let joined = unified_features.join(",");
        run_status(
            repo_root,
            "cargo",
            &["check", "--workspace", "--all-targets", "--features", &joined],
            &[],
        )?;
    }
    for (package, feature) in discover_isolated_lib_feature_checks(repo_root)? {
        run_status(
            repo_root,
            "cargo",
            &["check", "-p", &package, "--lib", "--no-default-features", "--features", feature],
            &[],
        )?;
    }
    run_status(
        repo_root,
        "cargo",
        &["check", "--manifest-path", "xtask/Cargo.toml", "--all-targets"],
        &[],
    )
}

fn discover_isolated_lib_feature_checks(
    repo_root: &Path,
) -> Result<Vec<(String, &'static str)>, String> {
    let mut checks = Vec::new();
    for root in ["crates", "apps"] {
        let dir = repo_root.join(root);
        if !dir.is_dir() {
            continue;
        }
        let entries = fs::read_dir(&dir)
            .map_err(|err| format!("failed to read `{}`: {err}", dir.display()))?;
        for entry in entries {
            let entry = entry.map_err(|err| format!("failed to read crate entry: {err}"))?;
            let pkg_dir = entry.path();
            let manifest_path = pkg_dir.join("Cargo.toml");
            if !manifest_path.is_file() || !pkg_dir.join("src/lib.rs").is_file() {
                continue;
            }
            let content = fs::read_to_string(&manifest_path)
                .map_err(|err| format!("failed to read `{}`: {err}", manifest_path.display()))?;
            checks
                .extend(collect_isolated_manifest_features(&content, ISOLATED_LIB_CHECK_FEATURES)?);
        }
    }
    checks.sort();
    Ok(checks)
}

fn discover_isolated_schemars_test_packages(repo_root: &Path) -> Result<Vec<String>, String> {
    let mut packages = Vec::new();
    for root in ["crates", "apps"] {
        let dir = repo_root.join(root);
        if !dir.is_dir() {
            continue;
        }
        let entries = fs::read_dir(&dir)
            .map_err(|err| format!("failed to read `{}`: {err}", dir.display()))?;
        for entry in entries {
            let entry = entry.map_err(|err| format!("failed to read crate entry: {err}"))?;
            let pkg_dir = entry.path();
            let manifest_path = pkg_dir.join("Cargo.toml");
            let has_schema_tests = pkg_dir.join("tests/integration/schema_tests.rs").is_file()
                || pkg_dir.join("tests/schema_tests.rs").is_file();
            if !manifest_path.is_file() || !has_schema_tests {
                continue;
            }
            let content = fs::read_to_string(&manifest_path)
                .map_err(|err| format!("failed to read `{}`: {err}", manifest_path.display()))?;
            let table = parse_manifest_table(&content)
                .map_err(|err| format!("failed to parse `{}`: {err}", manifest_path.display()))?;
            if table_has_feature(&table, "schemars") {
                let name = table_package_name(&table).ok_or_else(|| {
                    format!("missing package name in `{}`", manifest_path.display())
                })?;
                packages.push(name);
            }
        }
    }
    packages.sort();
    Ok(packages)
}

fn collect_isolated_manifest_features(
    cargo_toml: &str,
    feature_names: &[&'static str],
) -> Result<Vec<(String, &'static str)>, String> {
    let table = parse_manifest_table(cargo_toml)?;
    let matching: Vec<&'static str> = feature_names
        .iter()
        .copied()
        .filter(|&feature| table_has_feature(&table, feature))
        .collect();
    if matching.is_empty() {
        return Ok(Vec::new());
    }
    let name = table_package_name(&table)
        .ok_or_else(|| "missing package name in workspace manifest".to_owned())?;
    Ok(matching.into_iter().map(|feature| (name.clone(), feature)).collect())
}

fn discover_unified_check_features(repo_root: &Path) -> Result<Vec<String>, String> {
    let mut flags = Vec::new();
    for root in ["crates", "apps"] {
        let dir = repo_root.join(root);
        if !dir.is_dir() {
            continue;
        }
        let entries = fs::read_dir(&dir)
            .map_err(|err| format!("failed to read `{}`: {err}", dir.display()))?;
        for entry in entries {
            let entry = entry.map_err(|err| format!("failed to read crate entry: {err}"))?;
            let manifest_path = entry.path().join("Cargo.toml");
            if !manifest_path.is_file() {
                continue;
            }
            let content = fs::read_to_string(&manifest_path)
                .map_err(|err| format!("failed to read `{}`: {err}", manifest_path.display()))?;
            flags.extend(collect_manifest_feature_flags(&content, UNIFIED_CHECK_FEATURES)?);
        }
    }
    flags.sort();
    Ok(flags)
}

fn collect_manifest_feature_flags(
    cargo_toml: &str,
    feature_names: &[&str],
) -> Result<Vec<String>, String> {
    let table = parse_manifest_table(cargo_toml)?;
    let matching: Vec<&str> = feature_names
        .iter()
        .copied()
        .filter(|&feature| table_has_feature(&table, feature))
        .collect();
    if matching.is_empty() {
        return Ok(Vec::new());
    }
    let name = table_package_name(&table)
        .ok_or_else(|| "missing package name in workspace manifest".to_owned())?;
    Ok(matching.into_iter().map(|feature| format!("{name}/{feature}")).collect())
}

fn run_fmt_check(repo_root: &Path) -> Result<(), String> {
    run_status(repo_root, "cargo", &["fmt", "--all", "--", "--check"], &[])?;
    run_status(
        repo_root,
        "cargo",
        &["fmt", "--manifest-path", "xtask/Cargo.toml", "--", "--check"],
        &[],
    )
}

fn run_lint(repo_root: &Path) -> Result<(), String> {
    run_status(
        repo_root,
        "cargo",
        &["clippy", "--workspace", "--all-targets", "--", "-D", "warnings"],
        &[],
    )?;
    run_status(
        repo_root,
        "cargo",
        &["clippy", "--manifest-path", "xtask/Cargo.toml", "--all-targets", "--", "-D", "warnings"],
        &[],
    )
}

fn has_library_crates(repo_root: &Path) -> bool {
    let crates_dir = repo_root.join("crates");
    fs::read_dir(&crates_dir).is_ok_and(|entries| {
        entries.flatten().any(|entry| entry.path().join("src/lib.rs").is_file())
    })
}

fn plan_test_invocations(
    unified_features: &[String],
    isolated_schemars_packages: &[String],
    has_libs: bool,
) -> Vec<Vec<String>> {
    let mut commands = vec![vec![
        "nextest".to_owned(),
        "run".to_owned(),
        "--workspace".to_owned(),
        "--all-targets".to_owned(),
    ]];
    if !unified_features.is_empty() {
        let joined = unified_features.join(",");
        commands.push(vec![
            "nextest".to_owned(),
            "run".to_owned(),
            "--workspace".to_owned(),
            "--all-targets".to_owned(),
            "--features".to_owned(),
            joined,
        ]);
    }
    for package in isolated_schemars_packages {
        commands.push(vec![
            "nextest".to_owned(),
            "run".to_owned(),
            "-p".to_owned(),
            package.clone(),
            "--no-default-features".to_owned(),
            "--features".to_owned(),
            "schemars".to_owned(),
            "--test".to_owned(),
            "schema_tests".to_owned(),
        ]);
    }
    if has_libs {
        commands.push(vec!["test".to_owned(), "--workspace".to_owned(), "--doc".to_owned()]);
        if !unified_features.is_empty() {
            let joined = unified_features.join(",");
            commands.push(vec![
                "test".to_owned(),
                "--workspace".to_owned(),
                "--doc".to_owned(),
                "--features".to_owned(),
                joined,
            ]);
        }
    }
    commands.push(vec![
        "nextest".to_owned(),
        "run".to_owned(),
        "--manifest-path".to_owned(),
        "xtask/Cargo.toml".to_owned(),
        "--config-file".to_owned(),
        ".config/nextest.toml".to_owned(),
    ]);
    commands
}

fn run_test(repo_root: &Path) -> Result<(), String> {
    let unified_features = discover_unified_check_features(repo_root)?;
    let isolated_schemars = discover_isolated_schemars_test_packages(repo_root)?;
    let has_libs = has_library_crates(repo_root);
    for args in plan_test_invocations(&unified_features, &isolated_schemars, has_libs) {
        let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
        run_status(repo_root, "cargo", &arg_refs, &[])?;
    }
    Ok(())
}

fn run_docs(repo_root: &Path) -> Result<(), String> {
    run_status(repo_root, "mado", &["check", "."], &[])
}

fn run_doc_build(repo_root: &Path) -> Result<(), String> {
    run_status(
        repo_root,
        "cargo",
        &["doc", "--no-deps", "--workspace"],
        &[("RUSTDOCFLAGS", "-D warnings".to_owned())],
    )
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct CovCounts {
    regions: domain::AxisCounts,
    functions: domain::AxisCounts,
    lines: domain::AxisCounts,
}

impl CovCounts {
    fn add(&mut self, other: Self) {
        if let Some(regions) = self.regions.checked_add(other.regions) {
            self.regions = regions;
        }
        if let Some(functions) = self.functions.checked_add(other.functions) {
            self.functions = functions;
        }
        if let Some(lines) = self.lines.checked_add(other.lines) {
            self.lines = lines;
        }
    }
}

fn parse_llvm_cov_summary_line(line: &str) -> Option<(String, CovCounts)> {
    let cols: Vec<&str> = line.split_whitespace().collect();
    if cols.len() < 10 {
        return None;
    }
    let path = cols[0];
    let normalized = path.split("crates/").nth(1).unwrap_or(path);
    let crate_name = normalized
        .split('/')
        .next()
        .filter(|name| name.starts_with("symbiote-") && *name != "symbiote-sim")?;
    let counts = CovCounts {
        regions: domain::AxisCounts::from_count_and_missed(
            cols[1].parse().ok()?,
            cols[2].parse().ok()?,
        )?,
        functions: domain::AxisCounts::from_count_and_missed(
            cols[4].parse().ok()?,
            cols[5].parse().ok()?,
        )?,
        lines: domain::AxisCounts::from_count_and_missed(
            cols[7].parse().ok()?,
            cols[8].parse().ok()?,
        )?,
    };
    Some((crate_name.to_owned(), counts))
}

fn aggregate_dst_coverage_by_crate(summary: &str) -> Vec<(String, CovCounts)> {
    let mut per_crate: std::collections::BTreeMap<String, CovCounts> =
        std::collections::BTreeMap::new();
    for line in summary.lines() {
        if let Some((name, counts)) = parse_llvm_cov_summary_line(line) {
            per_crate.entry(name).or_default().add(counts);
        }
    }
    per_crate.into_iter().collect()
}

fn forbidden_dst_coverage_target_selector(arg: &str) -> Option<&'static str> {
    if let Some(long_flag) = arg.strip_prefix("--") {
        let flag_name = long_flag.split_once('=').map_or(long_flag, |(name, _)| name);
        return match flag_name {
            "lib" => Some("--lib"),
            "bins" => Some("--bins"),
            "bin" => Some("--bin"),
            "examples" => Some("--examples"),
            "example" => Some("--example"),
            "benches" => Some("--benches"),
            "bench" => Some("--bench"),
            "tests" => Some("--tests"),
            "test" => Some("--test"),
            "all-targets" => Some("--all-targets"),
            "workspace" => Some("--workspace"),
            "all" => Some("--all"),
            "package" => Some("--package"),
            "manifest-path" => Some("--manifest-path"),
            "exclude" => Some("--exclude"),
            "exclude-from-test" => Some("--exclude-from-test"),
            "exclude-from-report" => Some("--exclude-from-report"),
            "doc" => Some("--doc"),
            "doctests" => Some("--doctests"),
            "dep-coverage" => Some("--dep-coverage"),
            "cargo-metadata" => Some("--cargo-metadata"),
            "archive-file" => Some("--archive-file"),
            "nextest-archive-file" => Some("--nextest-archive-file"),
            "archive-format" => Some("--archive-format"),
            "extract-to" => Some("--extract-to"),
            "extract-overwrite" => Some("--extract-overwrite"),
            "persist-extract-tempdir" => Some("--persist-extract-tempdir"),
            "binaries-metadata" => Some("--binaries-metadata"),
            "workspace-remap" => Some("--workspace-remap"),
            "target-dir-remap" => Some("--target-dir-remap"),
            "build-dir-remap" => Some("--build-dir-remap"),
            _ => None,
        };
    }

    if let Some(short_cluster) = arg.strip_prefix('-')
        && !short_cluster.is_empty()
    {
        for ch in short_cluster.chars() {
            if ch == 'p' {
                return Some("-p");
            }
            if is_nextest_value_short_option(ch) {
                break;
            }
        }
    }

    None
}

fn reject_dst_coverage_target_selector(arg: &str) -> Result<(), String> {
    if let Some(selector) = forbidden_dst_coverage_target_selector(arg) {
        return Err(format!(
            "`dst-cov` is fixed to `-p symbiote-sim --test sim_scenarios`; target selector `{selector}` is not allowed"
        ));
    }
    Ok(())
}

fn is_nextest_value_long_option(flag: &str) -> bool {
    matches!(
        flag,
        "--build-jobs"
            | "--cargo-message-format"
            | "--cargo-profile"
            | "--color"
            | "--config"
            | "--config-file"
            | "--debugger"
            | "--fail-uncovered-functions"
            | "--fail-uncovered-lines"
            | "--fail-uncovered-regions"
            | "--fail-under-file-lines"
            | "--fail-under-functions"
            | "--fail-under-lines"
            | "--fail-under-regions"
            | "--failure-mode"
            | "--failure-output"
            | "--features"
            | "--filter-expr"
            | "--filterset"
            | "--final-status-level"
            | "--flaky-result"
            | "--ignore-filename-regex"
            | "--jobs"
            | "--max-fail"
            | "--max-progress-running"
            | "--message-format"
            | "--message-format-version"
            | "--no-tests"
            | "--output-dir"
            | "--output-path"
            | "--partition"
            | "--platform-filter"
            | "--profile"
            | "--rerun"
            | "--retries"
            | "--run-id"
            | "--run-ignored"
            | "--show-progress"
            | "--status-level"
            | "--stress-count"
            | "--stress-duration"
            | "--success-output"
            | "--target"
            | "--target-dir"
            | "--test-threads"
            | "--tool-config-file"
            | "--tracer"
            | "--user-config-file"
    )
}

fn is_nextest_optional_attached_value_long_option(flag: &str) -> bool {
    matches!(flag, "--timings")
}

fn is_nextest_value_short_option(ch: char) -> bool {
    matches!(ch, 'E' | 'F' | 'P' | 'R' | 'Z' | 'j')
}

fn short_option_value_flag(arg: &str) -> Option<char> {
    let cluster = arg.strip_prefix('-')?;
    if cluster.is_empty() || cluster.starts_with('-') {
        return None;
    }
    let mut chars = cluster.chars();
    while let Some(ch) = chars.next() {
        if is_nextest_value_short_option(ch) {
            return chars.as_str().is_empty().then_some(ch);
        }
    }
    None
}

fn short_option_empty_attached_flag(arg: &str) -> Option<&str> {
    let cluster = arg.strip_prefix('-')?;
    if cluster.is_empty() || cluster.starts_with('-') {
        return None;
    }
    let mut chars = cluster.chars();
    while let Some(ch) = chars.next() {
        if is_nextest_value_short_option(ch) {
            if chars.as_str() == "=" {
                return arg.strip_suffix('=');
            }
            return None;
        }
    }
    None
}

fn option_accepts_negative_numeric_value(arg: &str) -> bool {
    matches!(arg, "--test-threads" | "--jobs" | "--build-jobs")
        || short_option_value_flag(arg) == Some('j')
}

fn is_negative_numeric_value(value: &str) -> bool {
    NEGATIVE_NUMERIC_VALUE_RE.is_match(value)
}

fn parse_emulated_libtest_arg(
    arg: &str,
    rest: &mut std::slice::Iter<'_, String>,
    out: &mut Vec<String>,
) -> Result<bool, String> {
    if let Some(pattern) = arg.strip_prefix("--skip=") {
        if pattern.is_empty() || pattern.starts_with('-') {
            return Err(format!(
                "`--skip=` requires a non-empty test filter pattern, got `{pattern}`"
            ));
        }
        out.push("--skip".to_owned());
        out.push(pattern.to_owned());
        return Ok(true);
    }

    match arg {
        "--ignored" | "--include-ignored" | "--exact" => {
            out.push(arg.to_owned());
            Ok(true)
        }
        "--skip" => {
            let Some(pattern) = rest.next() else {
                return Err("`--skip` requires a test filter pattern".to_owned());
            };
            if pattern.is_empty() || pattern.starts_with('-') {
                return Err(format!(
                    "`--skip` requires a non-empty test filter pattern, got `{pattern}`"
                ));
            }
            out.push("--skip".to_owned());
            out.push(pattern.clone());
            Ok(true)
        }
        _ => {
            if let Some((flag, _)) = arg.split_once('=')
                && matches!(flag, "--ignored" | "--include-ignored" | "--exact")
            {
                return Err(format!("`{flag}` does not accept a value"));
            }
            Ok(false)
        }
    }
}

fn append_dst_coverage_post_sep_args(
    post_sep: Option<&[String]>,
    trailing_literal_filters: &mut Vec<String>,
    run_args: &mut Vec<String>,
) -> Result<(), String> {
    if let Some(post_args) = post_sep {
        let mut post_iter = post_args.iter();
        while let Some(arg) = post_iter.next() {
            if arg == "--" {
                run_args.push(arg.clone());
                run_args.append(trailing_literal_filters);
                run_args.extend(post_iter.cloned());
                break;
            }
            if arg == "-" {
                trailing_literal_filters.push(arg.clone());
                continue;
            }
            if !parse_emulated_libtest_arg(arg, &mut post_iter, run_args)? {
                run_args.push(arg.clone());
            }
        }
    }

    if !trailing_literal_filters.is_empty() {
        run_args.push("--".to_owned());
        run_args.append(trailing_literal_filters);
    }

    Ok(())
}

fn plan_dst_coverage_run_args(extra_args: &[String]) -> Result<Vec<String>, String> {
    let mut run_args = vec![
        "llvm-cov".to_owned(),
        "nextest".to_owned(),
        "--no-report".to_owned(),
        "-p".to_owned(),
        "symbiote-sim".to_owned(),
        "--test".to_owned(),
        "sim_scenarios".to_owned(),
    ];
    if extra_args.is_empty() {
        return Ok(run_args);
    }

    let (pre_sep, post_sep) = match extra_args.iter().position(|arg| arg == "--") {
        Some(idx) => (&extra_args[..idx], Some(&extra_args[idx + 1..])),
        None => (extra_args, None),
    };

    let mut native_args = Vec::new();
    let mut pre_positionals = Vec::new();
    let mut pre_emulated = Vec::new();
    let mut has_pre_exact = false;

    let mut pre_iter = pre_sep.iter();
    while let Some(arg) = pre_iter.next() {
        if parse_emulated_libtest_arg(arg, &mut pre_iter, &mut pre_emulated)? {
            if arg == "--exact" {
                has_pre_exact = true;
            }
            continue;
        }

        if arg.starts_with('-') && arg != "-" {
            reject_dst_coverage_target_selector(arg)?;
            if let Some((flag, value)) = arg.split_once('=')
                && (is_nextest_value_long_option(flag)
                    || is_nextest_optional_attached_value_long_option(flag))
                && value.is_empty()
            {
                return Err(format!("option `{flag}` requires a non-empty value"));
            }
            if let Some(flag) = short_option_empty_attached_flag(arg) {
                return Err(format!("option `{flag}` requires a non-empty value"));
            }
            native_args.push(arg.clone());
            let takes_value = if arg.starts_with("--") {
                !arg.contains('=') && is_nextest_value_long_option(arg)
            } else {
                short_option_value_flag(arg).is_some()
            };
            if takes_value {
                let Some(value) = pre_iter.next() else {
                    return Err(format!("option `{arg}` requires a value"));
                };
                if value.is_empty() {
                    return Err(format!("option `{arg}` requires a non-empty value"));
                }
                if value.starts_with('-')
                    && !(option_accepts_negative_numeric_value(arg)
                        && is_negative_numeric_value(value))
                {
                    reject_dst_coverage_target_selector(value)?;
                    return Err(format!("option `{arg}` requires a value, got `{value}`"));
                }
                native_args.push(value.clone());
            }
        } else {
            pre_positionals.push(arg.clone());
        }
    }

    run_args.extend(native_args);

    let needs_separator = post_sep.is_some() || !pre_emulated.is_empty();
    let mut trailing_literal_filters = Vec::new();
    if has_pre_exact {
        run_args.push("--".to_owned());
        let (hyphens, normal_positionals): (Vec<String>, Vec<String>) =
            pre_positionals.into_iter().partition(|arg| arg == "-");
        trailing_literal_filters = hyphens;
        run_args.extend(normal_positionals);
        run_args.extend(pre_emulated);
    } else {
        run_args.extend(pre_positionals);
        if needs_separator {
            run_args.push("--".to_owned());
            run_args.extend(pre_emulated);
        }
    }

    append_dst_coverage_post_sep_args(post_sep, &mut trailing_literal_filters, &mut run_args)?;

    Ok(run_args)
}

fn run_dst_coverage(repo_root: &Path, extra_args: &[String]) -> Result<(), String> {
    let target_dir = repo_root.join("target").join("dst-cov");
    let target_env = target_dir.to_string_lossy().into_owned();

    let run_args = plan_dst_coverage_run_args(extra_args)?;
    let run_arg_refs: Vec<&str> = run_args.iter().map(String::as_str).collect();
    run_status(repo_root, "cargo", &run_arg_refs, &[("CARGO_TARGET_DIR", target_env.clone())])?;

    let report_args = [
        "llvm-cov",
        "report",
        "--summary-only",
        "--ignore-filename-regex",
        r"(crates/symbiote-sim/|apps/|tests/|\.tools/)",
    ];
    let output = Command::new("cargo")
        .current_dir(repo_root)
        .env("CARGO_TARGET_DIR", &target_env)
        .args(report_args)
        .output()
        .map_err(|err| format!("failed to spawn `cargo llvm-cov report`: {err}"))?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !output.status.success() {
        eprint!("{stderr}");
        return Err(format!("`cargo llvm-cov report` exited with {}", output.status));
    }

    let rows = aggregate_dst_coverage_by_crate(&stdout);
    let mut total = CovCounts::default();
    println!("=== DST-ONLY PRODUCTION COVERAGE (symbiote-sim --test sim_scenarios) ===");
    println!("{:<24} {:>10} {:>10} {:>10}", "Crate", "Regions", "Functions", "Lines");
    println!("{}", "-".repeat(58));
    for (name, counts) in &rows {
        total.add(*counts);
        println!(
            "{:<24} {:>10} {:>10} {:>10}",
            name,
            counts.regions.format_dst_pct(),
            counts.functions.format_dst_pct(),
            counts.lines.format_dst_pct(),
        );
    }
    println!("{}", "-".repeat(58));
    println!(
        "{:<24} {:>10} {:>10} {:>10}  (lines: {}/{})",
        "TOTAL",
        total.regions.format_dst_pct(),
        total.functions.format_dst_pct(),
        total.lines.format_dst_pct(),
        total.lines.covered_count(),
        total.lines.total_count(),
    );
    Ok(())
}

const DENY_INVOCATIONS: &[&[&str]] = &[
    &["deny", "check"],
    &["deny", "--manifest-path", "xtask/Cargo.toml", "--config", ".cargo/deny.toml", "check"],
];

fn run_deny(repo_root: &Path) -> Result<(), String> {
    run_deny_with(repo_root, run_status)
}

fn run_deny_with<F>(repo_root: &Path, mut runner: F) -> Result<(), String>
where
    F: FnMut(&Path, &str, &[&str], &[(&str, String)]) -> Result<(), String>,
{
    for args in DENY_INVOCATIONS {
        runner(repo_root, "cargo", args, &[])?;
    }
    Ok(())
}

/// Structured constraint provenance for top-level mechanical checks invoked by
/// [`run_verify`].
pub(crate) const TOP_LEVEL_VERIFY_CHECK_DESCRIPTORS: &[verify_checks::VerifyCheckDescriptor] = &[
    verify_checks::VerifyCheckDescriptor {
        name: "check_no_python",
        origin_task: "T-PETRI (bootstrap commit f132ec9d; hardened in T-VERIFY-SYN-ESCAPES-AND-BRANCH-COV, T-VERIFY-GATE-HARDENING-R3, T-VERIFY-GATE-HARDENING-CODEX)",
        enforcement_owner: "xtask verify (xtask/src/main.rs::check_no_python) (active)",
        revisit_when: "an indispensable verification tool exists only in Python with no viable Rust or POSIX/bash equivalent",
    },
    verify_checks::VerifyCheckDescriptor {
        name: "check_tcb_manifest",
        origin_task: "T-PETRI (bootstrap commit f132ec9d; content and linkage audit added in T-VERIFY-GATE-AND-DOC-HONESTY)",
        enforcement_owner: "xtask verify (xtask/src/main.rs::check_tcb_manifest) (active)",
        revisit_when: "docs/verification.md is generated mechanically from Cargo manifests and Verus verification output",
    },
    verify_checks::VerifyCheckDescriptor {
        name: "check_rust_hygiene",
        origin_task: "T-PETRI (bootstrap commit f132ec9d; migrated to syn AST in T-VERIFY-SYN-ESCAPES-AND-BRANCH-COV)",
        enforcement_owner: "xtask verify (xtask/src/main.rs::check_rust_hygiene) (active)",
        revisit_when: "rustc and Verus natively forbid proof-escape macros, #[coverage(off)], and missing #![forbid(unsafe_code)] workspace-wide",
    },
    verify_checks::VerifyCheckDescriptor {
        name: "check_tier0_isolation",
        origin_task: "T-PETRI (bootstrap commit f132ec9d; hardened in T-VERIFY-SYN-ESCAPES-AND-BRANCH-COV, T-VERIFY-GATE-HARDENING-R3)",
        enforcement_owner: "xtask verify (xtask/src/main.rs::check_tier0_isolation) (active)",
        revisit_when: "Tier 0 crates merge or architectural layer boundaries are formally revised in docs/architecture.md",
    },
];

fn run_verify(repo_root: &Path) -> Result<(), String> {
    check_no_python(repo_root)?;
    check_tcb_manifest(repo_root)?;
    check_rust_hygiene(repo_root)?;
    check_tier0_isolation(repo_root)?;
    verify_checks::run_all(repo_root)?;
    println!(
        "verify: passed no-Python, TCB manifest (zero-escape policy & crate linkage parity), AST hygiene, Tier 0 isolation, and SDLC ratchets"
    );
    Ok(())
}

pub(crate) fn collect_files(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), String> {
    if !dir.exists() {
        return Ok(());
    }
    let entries = fs::read_dir(dir)
        .map_err(|err| format!("failed to read directory `{}`: {err}", dir.display()))?;
    for entry in entries {
        let entry = entry.map_err(|err| format!("failed to read entry: {err}"))?;
        let path = entry.path();
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if matches!(name_str.as_ref(), ".git" | "target" | ".tools" | "mutants.out") {
            continue;
        }
        if path.is_dir() {
            collect_files(&path, out)?;
        } else {
            out.push(path);
        }
    }
    Ok(())
}

fn is_python_extension(path: &Path) -> bool {
    path.extension().and_then(|e| e.to_str()).is_some_and(|ext| {
        ext.eq_ignore_ascii_case("py")
            || ext.eq_ignore_ascii_case("pyw")
            || ext.eq_ignore_ascii_case("pyi")
            || ext.eq_ignore_ascii_case("pyz")
    })
}

fn tokenize_shebang_args(line: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut in_token = false;
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;

    for ch in line.chars() {
        if escaped {
            escaped = false;
            if in_double {
                current.push(if ch == '_' { ' ' } else { ch });
                in_token = true;
            } else if ch == '_' {
                if in_token {
                    tokens.push(std::mem::take(&mut current));
                    in_token = false;
                }
            } else if ch == 'c' {
                break;
            } else {
                current.push(ch);
                in_token = true;
            }
            continue;
        }
        if in_single {
            if ch == '\'' {
                in_single = false;
            } else {
                current.push(ch);
            }
            continue;
        }
        if in_double {
            if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_double = false;
            } else {
                current.push(ch);
            }
            continue;
        }
        match ch {
            '\\' => {
                escaped = true;
            }
            '#' if !in_token => break,
            '\'' => {
                in_single = true;
                in_token = true;
            }
            '"' => {
                in_double = true;
                in_token = true;
            }
            c if c.is_whitespace() => {
                if in_token {
                    tokens.push(std::mem::take(&mut current));
                    in_token = false;
                }
            }
            _ => {
                current.push(ch);
                in_token = true;
            }
        }
    }
    if in_token {
        tokens.push(current);
    }
    tokens
}

fn is_python_program(token: &str) -> bool {
    PYTHON_PROGRAM_RE.is_match(token)
}

fn extract_shebang_command(tokens: &[String]) -> Option<(&str, &[String])> {
    let (first, rest) = tokens.split_first()?;
    let first_base = first.rsplit(['/', '\\']).next().unwrap_or(first);
    if !first_base.eq_ignore_ascii_case("env") {
        return Some((first.as_str(), rest));
    }

    let mut skip_next = false;
    let mut end_of_opts = false;
    for (idx, token) in rest.iter().enumerate() {
        if skip_next {
            skip_next = false;
            continue;
        }
        if !end_of_opts {
            if token == "--" {
                end_of_opts = true;
                continue;
            }
            if matches!(
                token.as_str(),
                "-u" | "--unset" | "-C" | "--chdir" | "-a" | "--argv0" | "-P"
            ) {
                skip_next = true;
                continue;
            }
            if let Some(after_s) = token.strip_prefix("-S")
                && !after_s.is_empty()
            {
                if matches!(after_s, "-u" | "--unset" | "-C" | "--chdir" | "-a" | "--argv0" | "-P")
                {
                    skip_next = true;
                    continue;
                }
                if after_s == "--" {
                    end_of_opts = true;
                    continue;
                }
                if !after_s.starts_with('-') && !after_s.contains('=') {
                    return Some((after_s, &rest[idx + 1..]));
                }
                continue;
            }
            if token.starts_with('-') {
                continue;
            }
        }
        if token.contains('=') || token.is_empty() {
            continue;
        }
        return Some((token.as_str(), &rest[idx + 1..]));
    }
    None
}

fn has_uv_run_script_flag(run_args: &[String]) -> bool {
    for arg in run_args {
        if arg == "--" {
            break;
        }
        if arg == "--script" || arg.starts_with("--script=") {
            return true;
        }
        if let Some(short_flags) = arg.strip_prefix('-')
            && !short_flags.starts_with('-')
        {
            for flag in short_flags.chars() {
                if flag == 's' {
                    return true;
                }
                if matches!(flag, 'p' | 'w' | 'm' | 'C') {
                    break;
                }
            }
        }
    }
    false
}

fn is_python_command(cmd: &str, args: &[String]) -> bool {
    if is_python_program(cmd) {
        return true;
    }
    let base = cmd.rsplit(['/', '\\']).next().unwrap_or(cmd).to_ascii_lowercase();
    match base.as_str() {
        "uv" => args
            .iter()
            .position(|arg| arg == "run")
            .is_some_and(|run_idx| has_uv_run_script_flag(&args[run_idx + 1..])),
        "pipx" => args.iter().find(|arg| !arg.starts_with('-')).is_some_and(|sub| sub == "run"),
        _ => false,
    }
}

fn has_python_shebang(prefix: &[u8]) -> bool {
    if !prefix.starts_with(b"#!") || prefix.starts_with(b"#![") {
        return false;
    }
    let first_line_end =
        prefix.iter().position(|&b| b == b'\n' || b == b'\r').unwrap_or(prefix.len());
    let first_line = String::from_utf8_lossy(&prefix[2..first_line_end]);
    let tokens = tokenize_shebang_args(&first_line);
    let Some((cmd, args)) = extract_shebang_command(&tokens) else {
        return false;
    };
    is_python_command(cmd, args)
}

fn file_has_python_shebang(path: &Path) -> Result<bool, String> {
    let mut file = fs::File::open(path)
        .map_err(|err| format!("failed to open `{}`: {err}", path.display()))?;
    let mut buf = [0u8; 256];
    let n =
        file.read(&mut buf).map_err(|err| format!("failed to read `{}`: {err}", path.display()))?;
    Ok(has_python_shebang(&buf[..n]))
}

fn check_no_python(repo_root: &Path) -> Result<(), String> {
    let mut files = Vec::new();
    collect_files(repo_root, &mut files)?;
    for file in files {
        if is_python_extension(&file) {
            return Err(format!("Python script forbidden: `{}`", file.display()));
        }
        if file_has_python_shebang(&file)? {
            return Err(format!("Python shebang script forbidden: `{}`", file.display()));
        }
    }
    Ok(())
}

const REQUIRED_TCB_ZERO_ESCAPE_MARKERS: &[&str] = &[
    "#![forbid(unsafe_code)]",
    "#[coverage(off)]",
    "admit(",
    "assume(",
    "assume_",
    "uninterp",
    "fndecl",
    "verus_verify",
    "exec_spec_unverified",
    "inline_air_stmt",
    "#[verifier::external_body]",
];

fn discover_all_verus_package_names(repo_root: &Path) -> Result<BTreeSet<String>, String> {
    let mut names = BTreeSet::new();
    for root in ["crates", "apps"] {
        let dir = repo_root.join(root);
        if !dir.is_dir() {
            continue;
        }
        let entries = fs::read_dir(&dir)
            .map_err(|err| format!("failed to read `{}`: {err}", dir.display()))?;
        for entry in entries {
            let entry = entry.map_err(|err| format!("failed to read crate entry: {err}"))?;
            let manifest_path = entry.path().join("Cargo.toml");
            if !manifest_path.is_file() {
                continue;
            }
            let content = fs::read_to_string(&manifest_path)
                .map_err(|err| format!("failed to read `{}`: {err}", manifest_path.display()))?;
            let table = parse_manifest_table(&content)
                .map_err(|err| format!("failed to parse `{}`: {err}", manifest_path.display()))?;
            if table_has_verus_verify(&table) {
                let name = table_package_name(&table).ok_or_else(|| {
                    format!("missing package name in `{}`", manifest_path.display())
                })?;
                names.insert(name);
            }
        }
    }
    let xtask_manifest = repo_root.join("xtask/Cargo.toml");
    if xtask_manifest.is_file() {
        let content = fs::read_to_string(&xtask_manifest)
            .map_err(|err| format!("failed to read `{}`: {err}", xtask_manifest.display()))?;
        let table = parse_manifest_table(&content)
            .map_err(|err| format!("failed to parse `{}`: {err}", xtask_manifest.display()))?;
        if table_has_verus_verify(&table) {
            let name = table_package_name(&table)
                .ok_or_else(|| format!("missing package name in `{}`", xtask_manifest.display()))?;
            names.insert(name);
        }
    }
    Ok(names)
}

fn is_markdown_table_separator(cells: &[&str]) -> bool {
    !cells.is_empty() && cells.iter().all(|cell| verify_checks::is_markdown_separator_cell(cell))
}

fn parse_tcb_proof_surface_table(
    manifest_path: &Path,
    content: &str,
) -> Result<BTreeMap<String, String>, String> {
    let mut in_section = false;
    let mut header_cols: Option<(usize, usize)> = None;
    let mut saw_separator = false;
    let mut documented: BTreeMap<String, String> = BTreeMap::new();

    for (line_idx, raw_line) in content.lines().enumerate() {
        let trimmed = raw_line.trim();
        if trimmed.starts_with("## ") {
            if in_section {
                break;
            }
            if trimmed.to_ascii_lowercase().contains("verus proof surface") {
                in_section = true;
            }
            continue;
        }
        if !in_section {
            continue;
        }
        if !trimmed.starts_with('|') {
            if header_cols.is_some() && saw_separator {
                break;
            }
            continue;
        }

        let cells: Vec<&str> = trimmed.trim_matches('|').split('|').map(str::trim).collect();
        if let Some((crate_col, linkage_col)) = header_cols {
            if !saw_separator && is_markdown_table_separator(&cells) {
                saw_separator = true;
                continue;
            }
            if cells.len() <= crate_col || cells.len() <= linkage_col {
                return Err(format!(
                    "malformed Verus proof surface row at `{}:{}`",
                    manifest_path.display(),
                    line_idx + 1,
                ));
            }
            let crate_name = cells[crate_col].trim_matches(|ch| ch == '`' || ch == '*').trim();
            if crate_name.is_empty() {
                return Err(format!(
                    "empty crate name in Verus proof surface table at `{}:{}`",
                    manifest_path.display(),
                    line_idx + 1,
                ));
            }
            let linkage = cells[linkage_col];
            if !domain::VerusLinkageTier::members()
                .iter()
                .any(|tier| linkage.contains(tier.as_str()))
            {
                return Err(format!(
                    "TCB manifest `{}:{}` for `{crate_name}` must declare a canonical linkage tier (`exec ensures`, `verified helper call`, or `model + tests/DST`), found `{linkage}`",
                    manifest_path.display(),
                    line_idx + 1,
                ));
            }
            if documented.insert(crate_name.to_owned(), linkage.to_owned()).is_some() {
                return Err(format!(
                    "duplicate crate `{crate_name}` in Verus proof surface table at `{}:{}`",
                    manifest_path.display(),
                    line_idx + 1,
                ));
            }
        } else {
            let crate_col = cells.iter().position(|c| c.eq_ignore_ascii_case("crate"));
            let linkage_col =
                cells.iter().position(|c| c.eq_ignore_ascii_case("bound to executable by"));
            if let (Some(c_idx), Some(l_idx)) = (crate_col, linkage_col) {
                header_cols = Some((c_idx, l_idx));
            }
        }
    }

    if header_cols.is_none() || !saw_separator {
        return Err(format!(
            "TCB manifest `{}` must include a `## 2. Verus Proof Surface by Crate` table with `Crate` and `Bound to executable by` columns",
            manifest_path.display(),
        ));
    }

    Ok(documented)
}

fn check_tcb_manifest(repo_root: &Path) -> Result<(), String> {
    let manifest = repo_root.join("docs/verification.md");
    if !manifest.is_file() {
        return Err(format!("missing TCB manifest `{}`", manifest.display()));
    }
    let content = fs::read_to_string(&manifest)
        .map_err(|err| format!("failed to read TCB manifest `{}`: {err}", manifest.display()))?;

    for marker in REQUIRED_TCB_ZERO_ESCAPE_MARKERS {
        if !content.contains(marker) {
            return Err(format!(
                "TCB manifest `{}` is missing zero-escape policy marker `{marker}`",
                manifest.display(),
            ));
        }
    }

    let documented = parse_tcb_proof_surface_table(&manifest, &content)?;
    let workspace_verus = discover_all_verus_package_names(repo_root)?;

    for pkg in &workspace_verus {
        if !documented.contains_key(pkg) {
            return Err(format!(
                "Verus-verified crate `{pkg}` (`[package.metadata.verus] verify = true`) is missing from TCB manifest `{}`",
                manifest.display(),
            ));
        }
    }

    for pkg in documented.keys() {
        if !workspace_verus.contains(pkg) {
            return Err(format!(
                "stale crate `{pkg}` listed in TCB manifest `{}` does not declare `[package.metadata.verus] verify = true`",
                manifest.display(),
            ));
        }
    }

    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TokenScope {
    TopLevel,
    TraitBody,
    Attribute,
}

#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ForbiddenVerifierDirective {
    #[verin(wire = "external")]
    External,
    #[verin(wire = "external_body")]
    ExternalBody,
    #[verin(wire = "external_derive")]
    ExternalDerive,
    #[verin(wire = "external_fn_specification")]
    ExternalFnSpecification,
    #[verin(wire = "external_type_specification")]
    ExternalTypeSpecification,
    #[verin(wire = "external_trait_specification")]
    ExternalTraitSpecification,
    #[verin(wire = "external_trait_extension")]
    ExternalTraitExtension,
    #[verin(wire = "assume_termination")]
    AssumeTermination,
    #[verin(wire = "exec_allows_no_decreases_clause")]
    ExecAllowsNoDecreasesClause,
    #[verin(wire = "exec_spec_unverified")]
    ExecSpecUnverified,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum IncludedSource {
    Include(PathBuf),
    ModPath { path: PathBuf, require_syn_file: bool },
}

fn check_rust_hygiene(repo_root: &Path) -> Result<(), String> {
    let mut violations = Vec::new();
    let mut visited: BTreeMap<PathBuf, Vec<(bool, BTreeSet<String>)>> = BTreeMap::new();
    let empty_namespaces = BTreeSet::new();
    for root in ["crates", "apps", "xtask"] {
        let mut files = Vec::new();
        collect_files(&repo_root.join(root), &mut files)?;
        files.sort();
        for file in files {
            if file.extension().and_then(|e| e.to_str()) != Some("rs") {
                continue;
            }
            scan_rust_file_hygiene(
                repo_root,
                &file,
                true,
                false,
                &empty_namespaces,
                &mut visited,
                &mut violations,
            )?;
        }
    }
    if !violations.is_empty() {
        return Err(format!("Rust AST hygiene violations:\n  {}", violations.join("\n  ")));
    }
    Ok(())
}

fn find_crate_manifest_dir(file: &Path, repo_root: &Path) -> Option<PathBuf> {
    let abs_root = fs::canonicalize(repo_root).unwrap_or_else(|_| repo_root.to_path_buf());
    let abs_file = fs::canonicalize(file).unwrap_or_else(|_| file.to_path_buf());
    let mut current = abs_file.parent();
    while let Some(dir) = current {
        if !dir.starts_with(&abs_root) {
            break;
        }
        if dir.join("Cargo.toml").is_file() {
            return Some(dir.to_path_buf());
        }
        if dir == abs_root {
            break;
        }
        current = dir.parent();
    }
    None
}

fn scan_rust_file_hygiene(
    repo_root: &Path,
    file: &Path,
    require_syn_file: bool,
    is_path_attr_mod: bool,
    inherited_namespaces: &BTreeSet<String>,
    visited: &mut BTreeMap<PathBuf, Vec<(bool, BTreeSet<String>)>>,
    violations: &mut Vec<String>,
) -> Result<(), String> {
    let canonical = fs::canonicalize(file).unwrap_or_else(|_| file.to_path_buf());
    let seen_states = visited.entry(canonical).or_default();
    if seen_states.iter().any(|(prev_req_syn, prev_ns)| {
        (!require_syn_file || *prev_req_syn) && inherited_namespaces.is_subset(prev_ns)
    }) {
        return Ok(());
    }
    seen_states.push((require_syn_file, inherited_namespaces.clone()));
    let content = fs::read_to_string(file)
        .map_err(|err| format!("failed to read `{}`: {err}", file.display()))?;
    let stream = match TokenStream::from_str(&content) {
        Ok(stream) => stream,
        Err(err) => {
            violations.push(format!("{}: failed to lex Rust source: {err}", file.display()));
            return Ok(());
        }
    };
    let (verus_namespaces, file_violations) =
        match scan_stream_hygiene(&stream, require_syn_file, inherited_namespaces) {
            Ok(result) => result,
            Err(err) => {
                violations.push(format!("{}: {err}", file.display()));
                return Ok(());
            }
        };
    for msg in file_violations {
        violations.push(format!("{}: {msg}", file.display()));
    }

    let mut included = Vec::new();
    let parent_dir = file.parent().unwrap_or_else(|| Path::new(""));
    let manifest_dir = find_crate_manifest_dir(file, repo_root);
    let (path_attr_dir, submod_dir) = rust_module_dirs(file, is_path_attr_mod);
    let ctx = IncludeScanContext {
        file_dir: parent_dir,
        manifest_dir: manifest_dir.as_deref(),
        path_attr_dir: &path_attr_dir,
        submod_dir: &submod_dir,
        in_macro: false,
    };
    collect_included_sources(stream, ctx, &mut included);
    for target in included {
        match target {
            IncludedSource::Include(path) => {
                scan_rust_file_hygiene(
                    repo_root,
                    &path,
                    false,
                    is_path_attr_mod,
                    &verus_namespaces,
                    visited,
                    violations,
                )?;
            }
            IncludedSource::ModPath { path, require_syn_file: mod_requires_syn } => {
                let empty = BTreeSet::new();
                scan_rust_file_hygiene(
                    repo_root,
                    &path,
                    mod_requires_syn,
                    true,
                    &empty,
                    visited,
                    violations,
                )?;
            }
        }
    }
    Ok(())
}

fn rust_module_dirs(file: &Path, is_path_attr_mod: bool) -> (PathBuf, PathBuf) {
    let parent = file.parent().unwrap_or_else(|| Path::new("")).to_path_buf();
    let file_name = file.file_name().and_then(|name| name.to_str()).unwrap_or("");
    let parent_name = parent.file_name().and_then(|name| name.to_str()).unwrap_or("");
    if is_path_attr_mod
        || matches!(file_name, "lib.rs" | "main.rs" | "mod.rs" | "build.rs")
        || matches!(parent_name, "tests" | "benches" | "examples" | "bin")
    {
        return (parent.clone(), parent);
    }
    if let Some(stem) = file.file_stem().and_then(|stem| stem.to_str())
        && !stem.is_empty()
    {
        return (parent.clone(), parent.join(stem));
    }
    (parent.clone(), parent)
}

fn strip_std_macro_prefix(
    tokens: &[TokenTree],
) -> Option<(&proc_macro2::Ident, &proc_macro2::Group)> {
    let mut idx = 0;
    if matches!(
        tokens.get(idx..idx + 2),
        Some([TokenTree::Punct(p1), TokenTree::Punct(p2)])
            if p1.as_char() == ':' && p2.as_char() == ':'
    ) {
        idx += 2;
    }
    if matches!(
        tokens.get(idx..idx + 3),
        Some([TokenTree::Ident(ns), TokenTree::Punct(p1), TokenTree::Punct(p2)])
            if matches!(unraw_ident(ns).as_str(), "core" | "std")
                && p1.as_char() == ':'
                && p2.as_char() == ':'
    ) {
        idx += 3;
    }
    let [TokenTree::Ident(name), TokenTree::Punct(bang), TokenTree::Group(group)] =
        tokens.get(idx..)?
    else {
        return None;
    };
    (bang.as_char() == '!').then_some((name, group))
}

fn eval_static_string_expr(stream: TokenStream, manifest_dir: Option<&Path>) -> Option<String> {
    let mut tokens: Vec<TokenTree> = stream.into_iter().collect();
    if matches!(tokens.last(), Some(TokenTree::Punct(p)) if p.as_char() == ',') {
        tokens.pop();
    }
    match tokens.as_slice() {
        [TokenTree::Literal(_)] => {
            syn::parse2::<syn::LitStr>(tokens.into_iter().collect()).ok().map(|lit| lit.value())
        }
        _ => eval_static_macro_expr(&tokens, manifest_dir),
    }
}

fn eval_static_macro_expr(tokens: &[TokenTree], manifest_dir: Option<&Path>) -> Option<String> {
    let (name, group) = strip_std_macro_prefix(tokens)?;
    match unraw_ident(name).as_str() {
        "concat" => {
            let mut out = String::new();
            let mut part_tokens = Vec::new();
            for tt in group.stream() {
                if matches!(&tt, TokenTree::Punct(p) if p.as_char() == ',') {
                    if !part_tokens.is_empty() {
                        let part =
                            eval_static_string_expr(part_tokens.drain(..).collect(), manifest_dir)?;
                        out.push_str(&part);
                    }
                } else {
                    part_tokens.push(tt);
                }
            }
            if !part_tokens.is_empty() {
                let part =
                    eval_static_string_expr(part_tokens.into_iter().collect(), manifest_dir)?;
                out.push_str(&part);
            }
            Some(out)
        }
        "env" => {
            let mut first_arg = Vec::new();
            for tt in group.stream() {
                if matches!(&tt, TokenTree::Punct(p) if p.as_char() == ',') {
                    break;
                }
                first_arg.push(tt);
            }
            let var_name = eval_static_string_expr(first_arg.into_iter().collect(), manifest_dir)?;
            if var_name == "CARGO_MANIFEST_DIR" {
                return manifest_dir.and_then(Path::to_str).map(str::to_owned);
            }
            None
        }
        _ => None,
    }
}

fn extract_path_attrs_from_meta(meta: &syn::Meta, out: &mut Vec<String>) {
    let segs: Vec<String> =
        meta.path().segments.iter().map(|seg| unraw_ident(&seg.ident)).collect();
    let seg_refs: Vec<&str> = segs.iter().map(String::as_str).collect();
    if seg_refs.as_slice() == ["path"]
        && let syn::Meta::NameValue(nv) = meta
        && let syn::Expr::Lit(syn::ExprLit { lit: syn::Lit::Str(lit), .. }) = &nv.value
    {
        out.push(lit.value());
        return;
    }
    if matches!(seg_refs.as_slice(), ["cfg_attr"] | ["core" | "std", "cfg_attr"])
        && let syn::Meta::List(list) = meta
    {
        let mut iter = list.tokens.clone().into_iter();
        for tt in &mut iter {
            if matches!(tt, TokenTree::Punct(ref p) if p.as_char() == ',') {
                break;
            }
        }
        let rest: TokenStream = iter.collect();
        let parser = syn::punctuated::Punctuated::<syn::Meta, syn::Token![,]>::parse_terminated;
        if let Ok(nested) = syn::parse::Parser::parse2(parser, rest) {
            for item in &nested {
                extract_path_attrs_from_meta(item, out);
            }
        }
    }
}

fn is_include_macro_invocation(before: &[TokenTree], name: &proc_macro2::Ident) -> bool {
    if unraw_ident(name) != "include" {
        return false;
    }
    if !ends_with_double_colon(before) {
        return true;
    }
    let prefix = &before[..before.len() - 2];
    match prefix {
        [.., TokenTree::Ident(ns)] => matches!(unraw_ident(ns).as_str(), "core" | "std"),
        _ => false,
    }
}

#[derive(Clone, Copy)]
struct IncludeScanContext<'a> {
    file_dir: &'a Path,
    manifest_dir: Option<&'a Path>,
    path_attr_dir: &'a Path,
    submod_dir: &'a Path,
    in_macro: bool,
}

fn collect_inline_mod_sources(
    mod_name: &proc_macro2::Ident,
    body: &proc_macro2::Group,
    pending_mod_paths: &mut Vec<String>,
    ctx: IncludeScanContext<'_>,
    out: &mut Vec<IncludedSource>,
) {
    let mod_ident = unraw_ident(mod_name);
    let inner_dir = pending_mod_paths
        .last()
        .map_or_else(|| ctx.submod_dir.join(&mod_ident), |rel| ctx.path_attr_dir.join(rel));
    pending_mod_paths.clear();
    let inner_ctx = IncludeScanContext {
        file_dir: ctx.file_dir,
        manifest_dir: ctx.manifest_dir,
        path_attr_dir: &inner_dir,
        submod_dir: &inner_dir,
        in_macro: ctx.in_macro,
    };
    collect_included_sources(body.stream(), inner_ctx, out);
}

fn collect_included_sources(
    stream: TokenStream,
    ctx: IncludeScanContext<'_>,
    out: &mut Vec<IncludedSource>,
) {
    let tokens: Vec<TokenTree> = stream.into_iter().collect();
    let mut idx = 0;
    let mut pending_mod_paths: Vec<String> = Vec::new();

    while idx < tokens.len() {
        match &tokens[idx..] {
            [TokenTree::Punct(p), TokenTree::Group(group), ..]
                if p.as_char() == '#' && group.delimiter() == Delimiter::Bracket =>
            {
                if let Ok(meta) = syn::parse2::<syn::Meta>(group.stream()) {
                    extract_path_attrs_from_meta(&meta, &mut pending_mod_paths);
                }
                idx += 2;
                continue;
            }
            [TokenTree::Punct(p), TokenTree::Punct(bang), TokenTree::Group(_), ..]
                if p.as_char() == '#' && bang.as_char() == '!' =>
            {
                idx += 3;
                continue;
            }
            [TokenTree::Ident(name), TokenTree::Punct(bang), TokenTree::Group(group), ..]
                if bang.as_char() == '!' =>
            {
                pending_mod_paths.clear();
                if !matches!(unraw_ident(name).as_str(), "stringify" | "concat") {
                    if is_include_macro_invocation(&tokens[..idx], name) {
                        if let Some(rel) = eval_static_string_expr(group.stream(), ctx.manifest_dir)
                        {
                            out.push(IncludedSource::Include(ctx.file_dir.join(rel)));
                        }
                    } else {
                        let macro_ctx = IncludeScanContext { in_macro: true, ..ctx };
                        collect_included_sources(group.stream(), macro_ctx, out);
                    }
                }
                idx += 3;
                continue;
            }
            [TokenTree::Ident(kw), TokenTree::Ident(_), TokenTree::Punct(semi), ..]
                if kw == "mod" && semi.as_char() == ';' =>
            {
                for rel in pending_mod_paths.drain(..) {
                    out.push(IncludedSource::ModPath {
                        path: ctx.path_attr_dir.join(&rel),
                        require_syn_file: !ctx.in_macro,
                    });
                }
                idx += 3;
                continue;
            }
            [TokenTree::Ident(kw), TokenTree::Ident(mod_name), TokenTree::Group(body), ..]
                if kw == "mod" && body.delimiter() == Delimiter::Brace =>
            {
                collect_inline_mod_sources(mod_name, body, &mut pending_mod_paths, ctx, out);
                idx += 3;
                continue;
            }
            [TokenTree::Ident(vis), ..]
                if matches!(unraw_ident(vis).as_str(), "pub" | "unsafe") =>
            {
                if vis == "pub"
                    && matches!(
                        tokens.get(idx + 1),
                        Some(TokenTree::Group(g)) if g.delimiter() == Delimiter::Parenthesis
                    )
                {
                    idx += 2;
                    continue;
                }
            }
            [TokenTree::Group(group), ..] => {
                pending_mod_paths.clear();
                collect_included_sources(group.stream(), ctx, out);
            }
            _ => {
                pending_mod_paths.clear();
            }
        }
        idx += 1;
    }
}

fn scan_stream_hygiene(
    stream: &TokenStream,
    require_syn_file: bool,
    inherited_namespaces: &BTreeSet<String>,
) -> Result<(BTreeSet<String>, Vec<String>), String> {
    if require_syn_file {
        let _parsed = syn::parse2::<syn::File>(stream.clone())
            .map_err(|err| format!("failed to parse Rust AST: {err}"))?;
    }

    let verus_namespaces = collect_verus_namespaces(stream.clone(), inherited_namespaces);
    let mut violations = Vec::new();
    scan_code_tokens(
        stream.clone(),
        TokenScope::TopLevel,
        false,
        &verus_namespaces,
        &mut violations,
    );
    Ok((verus_namespaces, violations))
}

#[cfg(test)]
fn find_rust_hygiene_violations(source: &str) -> Result<Vec<String>, String> {
    let stream =
        TokenStream::from_str(source).map_err(|err| format!("failed to lex Rust source: {err}"))?;
    let (_, violations) = scan_stream_hygiene(&stream, true, &BTreeSet::new())?;
    Ok(violations)
}

fn unraw_ident(ident: &proc_macro2::Ident) -> String {
    ident.unraw().to_string()
}

fn flatten_use_tree_for_namespaces(
    tree: &syn::UseTree,
    prefix: &[String],
    out: &mut Vec<(Vec<String>, Option<String>)>,
) {
    match tree {
        syn::UseTree::Path(node) => {
            let mut next = prefix.to_vec();
            next.push(unraw_ident(&node.ident));
            flatten_use_tree_for_namespaces(&node.tree, &next, out);
        }
        syn::UseTree::Name(node) => {
            let name = unraw_ident(&node.ident);
            let mut full = prefix.to_vec();
            if name != "self" {
                full.push(name.clone());
            }
            if !full.is_empty() {
                let local = if name == "self" { full.last().cloned() } else { Some(name) };
                out.push((full, local));
            }
        }
        syn::UseTree::Rename(node) => {
            let alias = unraw_ident(&node.rename);
            if alias == "_" {
                return;
            }
            let name = unraw_ident(&node.ident);
            let mut full = prefix.to_vec();
            if name != "self" {
                full.push(name);
            }
            if !full.is_empty() {
                out.push((full, Some(alias)));
            }
        }
        syn::UseTree::Glob(_) => {}
        syn::UseTree::Group(group) => {
            for item in &group.items {
                flatten_use_tree_for_namespaces(item, prefix, out);
            }
        }
    }
}

fn collect_namespace_bindings(stream: TokenStream, out: &mut Vec<(Vec<String>, Option<String>)>) {
    let tokens: Vec<TokenTree> = stream.into_iter().collect();
    let mut i = 0;
    while i < tokens.len() {
        match &tokens[i] {
            TokenTree::Ident(id) if id == "use" => {
                if let Some(semi_rel) = tokens[i + 1..]
                    .iter()
                    .position(|tt| matches!(tt, TokenTree::Punct(p) if p.as_char() == ';'))
                {
                    let end = i + 1 + semi_rel;
                    let stmt_stream: TokenStream = tokens[i..=end].iter().cloned().collect();
                    if let Ok(item_use) = syn::parse2::<syn::ItemUse>(stmt_stream) {
                        flatten_use_tree_for_namespaces(&item_use.tree, &[], out);
                    }
                    i = end + 1;
                    continue;
                }
            }
            TokenTree::Ident(id) if id == "extern" => {
                if let Some(TokenTree::Ident(next)) = tokens.get(i + 1)
                    && next == "crate"
                    && let Some(semi_rel) = tokens[i + 2..]
                        .iter()
                        .position(|tt| matches!(tt, TokenTree::Punct(p) if p.as_char() == ';'))
                {
                    let end = i + 2 + semi_rel;
                    let stmt_stream: TokenStream = tokens[i..=end].iter().cloned().collect();
                    if let Ok(ext) = syn::parse2::<syn::ItemExternCrate>(stmt_stream)
                        && let Some((_, alias_ident)) = &ext.rename
                    {
                        let alias = unraw_ident(alias_ident);
                        if alias != "_" {
                            out.push((vec![unraw_ident(&ext.ident)], Some(alias)));
                        }
                    }
                    i = end + 1;
                    continue;
                }
            }
            TokenTree::Group(group) => {
                collect_namespace_bindings(group.stream(), out);
            }
            _ => {}
        }
        i += 1;
    }
}

fn collect_verus_namespaces(
    stream: TokenStream,
    inherited_namespaces: &BTreeSet<String>,
) -> BTreeSet<String> {
    let mut bindings = Vec::new();
    collect_namespace_bindings(stream, &mut bindings);
    let mut namespaces: BTreeSet<String> =
        ["vstd", "verus_builtin", "builtin", "prelude", "pervasive"]
            .into_iter()
            .map(str::to_owned)
            .collect();
    namespaces.extend(inherited_namespaces.iter().cloned());
    loop {
        let prev_len = namespaces.len();
        for (path, local) in &bindings {
            if path.iter().any(|seg| namespaces.contains(seg))
                && let Some(alias) = local
            {
                namespaces.insert(alias.clone());
            }
        }
        if namespaces.len() == prev_len {
            break;
        }
    }
    namespaces
}

fn ends_with_double_colon(tokens: &[TokenTree]) -> bool {
    matches!(
        tokens,
        [.., TokenTree::Punct(p1), TokenTree::Punct(p2)]
            if p1.as_char() == ':' && p2.as_char() == ':'
    )
}

fn is_allowed_admit_position(before: &[TokenTree], verus_namespaces: &BTreeSet<String>) -> bool {
    match before.last() {
        Some(TokenTree::Punct(p)) if p.as_char() == '.' => return true,
        Some(TokenTree::Ident(prev)) if prev == "fn" => return true,
        _ => {}
    }

    if !ends_with_double_colon(before) {
        return false;
    }

    let mut cursor = before.len() - 2;
    let mut has_angle_qualifier = false;
    if matches!(before[..cursor].last(), Some(TokenTree::Punct(p)) if p.as_char() == '>') {
        let mut depth: usize = 0;
        let mut found_open = false;
        while cursor > 0 {
            cursor -= 1;
            if let TokenTree::Punct(p) = &before[cursor] {
                if p.as_char() == '>' {
                    depth += 1;
                } else if p.as_char() == '<' {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        found_open = true;
                        break;
                    }
                }
            }
        }
        if !found_open {
            return false;
        }
        has_angle_qualifier = true;
        if ends_with_double_colon(&before[..cursor]) {
            cursor -= 2;
        }
    }

    let mut path_segs = Vec::new();
    while cursor > 0 {
        let Some(TokenTree::Ident(seg)) = before.get(cursor - 1) else {
            break;
        };
        path_segs.push(unraw_ident(seg));
        cursor -= 1;
        if ends_with_double_colon(&before[..cursor]) {
            cursor -= 2;
        } else {
            break;
        }
    }
    path_segs.reverse();

    if path_segs.iter().any(|seg| verus_namespaces.contains(seg)) {
        return false;
    }

    if has_angle_qualifier {
        return true;
    }

    path_segs.last().is_some_and(|seg| seg.as_bytes().first().is_some_and(u8::is_ascii_uppercase))
}

fn is_coverage_mode_group(group: &proc_macro2::Group) -> bool {
    if group.delimiter() != Delimiter::Parenthesis {
        return false;
    }
    let inner: Vec<TokenTree> = group.stream().into_iter().collect();
    matches!(
        inner.as_slice(),
        [TokenTree::Ident(arg)] if matches!(unraw_ident(arg).as_str(), "off" | "on")
    )
}

fn group_contains_colon(group: &proc_macro2::Group) -> bool {
    group.stream().into_iter().any(|tt| matches!(tt, TokenTree::Punct(p) if p.as_char() == ':'))
}

fn check_verifier_directive(
    id: &proc_macro2::Ident,
    before: &[TokenTree],
    after: &[TokenTree],
    in_attribute: bool,
    violations: &mut Vec<String>,
) -> usize {
    if !in_attribute
        && (matches!(before.last(), Some(TokenTree::Punct(p)) if p.as_char() == '.')
            || matches!(before.last(), Some(TokenTree::Ident(prev)) if prev == "fn"))
    {
        return 0;
    }
    let line = id.span().start().line;
    match after {
        [TokenTree::Punct(p1), TokenTree::Punct(p2), TokenTree::Ident(dir), rest @ ..]
            if p1.as_char() == ':' && p2.as_char() == ':' =>
        {
            if !in_attribute
                && matches!(
                    rest.first(),
                    Some(TokenTree::Group(group)) if group.delimiter() == Delimiter::Parenthesis
                )
            {
                return 0;
            }
            let dir_name = unraw_ident(dir);
            if ForbiddenVerifierDirective::parse(&dir_name).is_ok() {
                violations
                    .push(format!("line {line}: forbidden Verus directive `verifier::{dir_name}`"));
            }
            3
        }
        [TokenTree::Group(group), ..] if group.delimiter() == Delimiter::Parenthesis => {
            if !in_attribute && group_contains_colon(group) {
                return 0;
            }
            for inner in group.stream() {
                if let TokenTree::Ident(dir) = inner {
                    let dir_name = unraw_ident(&dir);
                    if ForbiddenVerifierDirective::parse(&dir_name).is_ok() {
                        let dir_line = dir.span().start().line;
                        violations.push(format!(
                            "line {dir_line}: forbidden Verus directive `verifier::{dir_name}`"
                        ));
                    }
                }
            }
            1
        }
        _ => 0,
    }
}

fn split_trait_header_and_body(
    after_trait: &[TokenTree],
) -> Option<(&[TokenTree], &proc_macro2::Group, &[TokenTree])> {
    if !matches!(after_trait.first(), Some(TokenTree::Ident(_))) {
        return None;
    }
    let mut angle_depth: usize = 0;
    let mut prev_dash = false;
    for (idx, tok) in after_trait.iter().enumerate().skip(1) {
        match tok {
            TokenTree::Punct(p) if p.as_char() == '<' => {
                angle_depth += 1;
                prev_dash = false;
            }
            TokenTree::Punct(p) if p.as_char() == '>' => {
                if !prev_dash {
                    angle_depth = angle_depth.saturating_sub(1);
                }
                prev_dash = false;
            }
            TokenTree::Punct(p) if p.as_char() == ';' => return None,
            TokenTree::Group(g) if g.delimiter() == Delimiter::Brace && angle_depth == 0 => {
                return Some((&after_trait[..idx], g, &after_trait[idx + 1..]));
            }
            TokenTree::Punct(p) => prev_dash = p.as_char() == '-',
            _ => prev_dash = false,
        }
    }
    None
}

fn token_continues_spec_decl(next: Option<&TokenTree>) -> bool {
    match next {
        Some(TokenTree::Punct(p)) => matches!(
            p.as_char(),
            ';' | ','
                | ':'
                | '.'
                | '@'
                | '?'
                | '+'
                | '-'
                | '*'
                | '/'
                | '%'
                | '&'
                | '|'
                | '^'
                | '='
                | '!'
                | '<'
                | '>'
        ),
        Some(TokenTree::Group(_)) => true,
        Some(TokenTree::Ident(next_id)) => matches!(
            unraw_ident(next_id).as_str(),
            "recommends"
                | "decreases"
                | "when"
                | "via"
                | "where"
                | "requires"
                | "ensures"
                | "returns"
                | "default_ensures"
                | "opens_invariants"
                | "no_unwind"
                | "else"
                | "is"
                | "matches"
                | "as"
                | "by"
                | "with"
                | "atomic"
        ),
        _ => false,
    }
}

fn has_bodiless_spec_fn(after_spec: &[TokenTree]) -> bool {
    let tail = match after_spec {
        [TokenTree::Ident(next), rest @ ..] if unraw_ident(next) == "fn" => rest,
        [TokenTree::Group(g), TokenTree::Ident(next), rest @ ..]
            if g.delimiter() == Delimiter::Parenthesis && unraw_ident(next) == "fn" =>
        {
            rest
        }
        _ => return false,
    };
    for (idx, tok) in tail.iter().enumerate() {
        match tok {
            TokenTree::Punct(p) if p.as_char() == ';' => return true,
            TokenTree::Group(g)
                if g.delimiter() == Delimiter::Brace
                    && !token_continues_spec_decl(tail.get(idx + 1)) =>
            {
                return false;
            }
            _ => {}
        }
    }
    false
}

fn check_forbidden_ident_token(
    id: &proc_macro2::Ident,
    before: &[TokenTree],
    after: &[TokenTree],
    scope: TokenScope,
    in_macro_arg: bool,
    verus_namespaces: &BTreeSet<String>,
    violations: &mut Vec<String>,
) -> usize {
    let name = unraw_ident(id);
    let line = id.span().start().line;
    match name.as_str() {
        "coverage" if scope == TokenScope::Attribute => {
            if matches!(
                after.first(),
                Some(TokenTree::Group(group)) if group.delimiter() == Delimiter::Parenthesis
            ) {
                violations.push(format!("line {line}: forbidden `coverage(...)` attribute"));
                return 1;
            }
            0
        }
        "coverage" if in_macro_arg => {
            if !matches!(before.last(), Some(TokenTree::Punct(p)) if p.as_char() == '.')
                && !matches!(before.last(), Some(TokenTree::Ident(prev)) if prev == "fn")
                && matches!(after.first(), Some(TokenTree::Group(group)) if is_coverage_mode_group(group))
            {
                violations.push(format!("line {line}: forbidden `coverage(...)` attribute"));
                return 1;
            }
            0
        }
        "verifier" if scope == TokenScope::Attribute || in_macro_arg => {
            check_verifier_directive(id, before, after, scope == TokenScope::Attribute, violations)
        }
        "admit" if !is_allowed_admit_position(before, verus_namespaces) => {
            violations.push(format!("line {line}: forbidden Verus soundness escape `admit`"));
            0
        }
        "assume" | "uninterp" | "fndecl" | "inline_air_stmt" => {
            violations.push(format!("line {line}: forbidden Verus soundness escape `{name}`"));
            0
        }
        "verus_verify" => {
            violations
                .push(format!("line {line}: forbidden Verus attribute or import `verus_verify`"));
            0
        }
        "exec_spec_unverified" => {
            violations
                .push(format!("line {line}: forbidden Verus TCB bypass `exec_spec_unverified`"));
            0
        }
        "axiom" => {
            if let Some(TokenTree::Ident(next)) = after.first() {
                let next_name = unraw_ident(next);
                if matches!(next_name.as_str(), "fn" | "proof" | "spec" | "broadcast") {
                    violations.push(format!(
                        "line {line}: forbidden Verus soundness escape `axiom {next_name}`"
                    ));
                }
            }
            0
        }
        "spec" if scope == TokenScope::TopLevel => {
            if has_bodiless_spec_fn(after) {
                violations.push(format!("line {line}: forbidden bodiless non-trait `spec fn`"));
            }
            0
        }
        other if other.starts_with("assume_") => {
            violations.push(format!("line {line}: forbidden Verus soundness escape `{other}`"));
            0
        }
        _ => 0,
    }
}

fn try_scan_attribute_prefix(
    rest: &[TokenTree],
    in_macro_arg: bool,
    verus_namespaces: &BTreeSet<String>,
    violations: &mut Vec<String>,
) -> Option<usize> {
    match rest {
        [TokenTree::Punct(p), TokenTree::Group(group), ..]
            if p.as_char() == '#' && group.delimiter() == Delimiter::Bracket =>
        {
            scan_code_tokens(
                group.stream(),
                TokenScope::Attribute,
                in_macro_arg,
                verus_namespaces,
                violations,
            );
            Some(2)
        }
        [TokenTree::Punct(p), TokenTree::Punct(bang), TokenTree::Group(group), ..]
            if p.as_char() == '#'
                && bang.as_char() == '!'
                && group.delimiter() == Delimiter::Bracket =>
        {
            scan_code_tokens(
                group.stream(),
                TokenScope::Attribute,
                in_macro_arg,
                verus_namespaces,
                violations,
            );
            Some(3)
        }
        _ => None,
    }
}

fn scan_code_tokens(
    stream: TokenStream,
    scope: TokenScope,
    in_macro_arg: bool,
    verus_namespaces: &BTreeSet<String>,
    violations: &mut Vec<String>,
) {
    let tokens: Vec<TokenTree> = stream.into_iter().collect();
    let mut idx = 0;

    while idx < tokens.len() {
        let rest = &tokens[idx..];
        if let Some(advance) =
            try_scan_attribute_prefix(rest, in_macro_arg, verus_namespaces, violations)
        {
            idx += advance;
            continue;
        }

        let before = &tokens[..idx];
        let after = &tokens[idx + 1..];
        let nested_scope = if scope == TokenScope::Attribute {
            TokenScope::Attribute
        } else {
            TokenScope::TopLevel
        };

        if scope != TokenScope::Attribute
            && let [TokenTree::Ident(mac_name), TokenTree::Punct(bang), TokenTree::Group(group), ..] =
                rest
            && bang.as_char() == '!'
        {
            let _ = check_forbidden_ident_token(
                mac_name,
                before,
                after,
                scope,
                in_macro_arg,
                verus_namespaces,
                violations,
            );
            scan_code_tokens(group.stream(), nested_scope, true, verus_namespaces, violations);
            idx += 3;
            continue;
        }

        match &tokens[idx] {
            TokenTree::Ident(id) => {
                if scope != TokenScope::Attribute
                    && id == "trait"
                    && let Some((header, body, tail)) = split_trait_header_and_body(after)
                {
                    let header_stream: TokenStream = header.iter().cloned().collect();
                    scan_code_tokens(
                        header_stream,
                        TokenScope::TopLevel,
                        in_macro_arg,
                        verus_namespaces,
                        violations,
                    );
                    scan_code_tokens(
                        body.stream(),
                        TokenScope::TraitBody,
                        in_macro_arg,
                        verus_namespaces,
                        violations,
                    );
                    idx = tokens.len() - tail.len();
                    continue;
                }
                let consumed = check_forbidden_ident_token(
                    id,
                    before,
                    after,
                    scope,
                    in_macro_arg,
                    verus_namespaces,
                    violations,
                );
                idx += consumed;
            }
            TokenTree::Group(group) => {
                scan_code_tokens(
                    group.stream(),
                    nested_scope,
                    in_macro_arg,
                    verus_namespaces,
                    violations,
                );
            }
            TokenTree::Punct(_) | TokenTree::Literal(_) => {}
        }
        idx += 1;
    }
}

pub(crate) fn parse_workspace_dependencies(root_cargo_toml: &str) -> Result<toml::Table, String> {
    let parsed: toml::Table = toml::from_str(root_cargo_toml)
        .map_err(|err| format!("failed to parse workspace Cargo.toml: {err}"))?;
    let deps = parsed
        .get("workspace")
        .and_then(toml::Value::as_table)
        .and_then(|ws| ws.get("dependencies"))
        .and_then(toml::Value::as_table)
        .cloned()
        .unwrap_or_default();
    Ok(deps)
}

fn path_targets_symbiote_crate(raw_path: &str) -> bool {
    let normalized = raw_path.replace('\\', "/");
    Path::new(&normalized)
        .components()
        .filter_map(|comp| match comp {
            std::path::Component::Normal(seg) => seg.to_str(),
            _ => None,
        })
        .next_back()
        .is_some_and(|leaf| leaf.starts_with("symbiote-"))
}

fn check_dep_spec_forbidden(
    dep_key: &str,
    dep_val: &toml::Value,
    workspace_deps: &toml::Table,
    allow_workspace_lookup: bool,
) -> Option<String> {
    if dep_key.starts_with("symbiote-") {
        return Some(dep_key.to_owned());
    }
    let spec = dep_val.as_table()?;
    if let Some(pkg) = spec.get("package").and_then(toml::Value::as_str)
        && pkg.starts_with("symbiote-")
    {
        return Some(format!("{dep_key} (package = {pkg})"));
    }
    if let Some(path) = spec.get("path").and_then(toml::Value::as_str)
        && path_targets_symbiote_crate(path)
    {
        return Some(format!("{dep_key} (path = {path})"));
    }
    if allow_workspace_lookup
        && spec.get("workspace").and_then(toml::Value::as_bool) == Some(true)
        && let Some(ws_val) = workspace_deps.get(dep_key)
    {
        return check_dep_spec_forbidden(dep_key, ws_val, workspace_deps, false)
            .map(|reason| format!("{reason} via workspace"));
    }
    None
}

fn check_dep_tables_forbidden(table: &toml::Table, workspace_deps: &toml::Table) -> Option<String> {
    for &section in domain::DepSection::members() {
        let Some(deps) = table.get(section.as_str()).and_then(toml::Value::as_table) else {
            continue;
        };
        for (dep_key, dep_val) in deps {
            if let Some(found) = check_dep_spec_forbidden(dep_key, dep_val, workspace_deps, true) {
                return Some(found);
            }
        }
    }
    None
}

fn find_forbidden_tier0_manifest_dep(
    cargo_toml: &str,
    workspace_deps: &toml::Table,
) -> Result<Option<String>, String> {
    let parsed: toml::Table =
        toml::from_str(cargo_toml).map_err(|err| format!("invalid Cargo.toml: {err}"))?;
    if let Some(found) = check_dep_tables_forbidden(&parsed, workspace_deps) {
        return Ok(Some(found));
    }
    if let Some(targets) = parsed.get("target").and_then(toml::Value::as_table) {
        for target_val in targets.values() {
            if let Some(target_tbl) = target_val.as_table()
                && let Some(found) = check_dep_tables_forbidden(target_tbl, workspace_deps)
            {
                return Ok(Some(found));
            }
        }
    }
    Ok(None)
}

fn check_tier0_isolation(repo_root: &Path) -> Result<(), String> {
    const TIER0_CRATES: &[(&str, &[&str])] = &[
        (
            "symbiote-petri",
            &[
                "session",
                "revision",
                "context",
                "capability",
                "executor",
                "scheduler",
                "coordinator",
                "job",
                "llm",
            ],
        ),
        (
            "symbiote-event-log",
            &[
                "petri",
                "workflow",
                "session",
                "revision",
                "context",
                "capability",
                "executor",
                "scheduler",
                "coordinator",
                "job",
                "llm",
            ],
        ),
        (
            "symbiote-context",
            &[
                "petri",
                "workflow",
                "session",
                "revision",
                "executor",
                "scheduler",
                "coordinator",
                "job",
                "event_log",
                "llm",
            ],
        ),
    ];

    let root_manifest_path = repo_root.join("Cargo.toml");
    let workspace_deps = if root_manifest_path.is_file() {
        let root_toml = fs::read_to_string(&root_manifest_path)
            .map_err(|err| format!("failed to read `{}`: {err}", root_manifest_path.display()))?;
        parse_workspace_dependencies(&root_toml)?
    } else {
        toml::Table::new()
    };

    for (crate_name, banned_words) in TIER0_CRATES {
        let crate_dir = repo_root.join("crates").join(crate_name);
        if !crate_dir.is_dir() {
            continue;
        }
        let cargo_toml = fs::read_to_string(crate_dir.join("Cargo.toml"))
            .map_err(|err| format!("failed to read Cargo.toml for `{crate_name}`: {err}"))?;
        if let Some(dep) = find_forbidden_tier0_manifest_dep(&cargo_toml, &workspace_deps)
            .map_err(|err| format!("failed to parse Cargo.toml for `{crate_name}`: {err}"))?
        {
            return Err(format!("Tier 0 crate `{crate_name}` must not depend on `{dep}`"));
        }

        let mut src_files = Vec::new();
        collect_files(&crate_dir.join("src"), &mut src_files)?;
        for file in src_files {
            if file.extension().and_then(|e| e.to_str()) != Some("rs") {
                continue;
            }
            let content = fs::read_to_string(&file)
                .map_err(|err| format!("failed to read `{}`: {err}", file.display()))?;
            for word in *banned_words {
                if contains_identifier_word(&content, word) {
                    return Err(format!(
                        "Tier 0 vocabulary leak: `{word}` found in `{}`",
                        file.display()
                    ));
                }
            }
        }
    }
    Ok(())
}

fn split_identifier_words(ident: &str, keep_acronym_plural_s: bool) -> Vec<String> {
    let mut words = Vec::new();
    for part in ident.split('_') {
        if part.is_empty() {
            continue;
        }
        let bytes = part.as_bytes();
        let mut start = 0usize;
        for i in 1..bytes.len() {
            let prev = bytes[i - 1];
            let curr = bytes[i];
            let next = bytes.get(i + 1).copied();
            let lower_or_digit_to_upper =
                (prev.is_ascii_lowercase() || prev.is_ascii_digit()) && curr.is_ascii_uppercase();
            let is_acronym_plural_s = keep_acronym_plural_s
                && next == Some(b's')
                && bytes.get(i + 2).is_none_or(|b| !b.is_ascii_lowercase());
            let acronym_end = prev.is_ascii_uppercase()
                && curr.is_ascii_uppercase()
                && next.is_some_and(|n| n.is_ascii_lowercase())
                && !is_acronym_plural_s;
            if lower_or_digit_to_upper || acronym_end {
                words.push(part[start..i].to_ascii_lowercase());
                start = i;
            }
        }
        words.push(part[start..].to_ascii_lowercase());
    }
    words
}

fn words_match_needle(words: &[String], prefix_needles: &[String], last_needle: &str) -> bool {
    let window_len = prefix_needles.len() + 1;
    words.windows(window_len).any(|window| {
        &window[..prefix_needles.len()] == prefix_needles
            && word_matches_stem(&window[prefix_needles.len()], last_needle)
    })
}

fn word_matches_stem(word: &str, stem: &str) -> bool {
    if word == stem {
        return true;
    }
    if let Some(stem_prefix) = stem.strip_suffix('y')
        && stem_prefix
            .bytes()
            .last()
            .is_some_and(|b| !matches!(b, b'a' | b'e' | b'i' | b'o' | b'u'))
        && word.strip_suffix("ies") == Some(stem_prefix)
    {
        return true;
    }
    if (stem.ends_with('s')
        || stem.ends_with('x')
        || stem.ends_with('z')
        || stem.ends_with("ch")
        || stem.ends_with("sh"))
        && word.strip_suffix("es") == Some(stem)
    {
        return true;
    }
    word.strip_suffix('s') == Some(stem)
}

fn contains_identifier_word(haystack: &str, needle: &str) -> bool {
    let needle_words = split_identifier_words(needle, false);
    let Some((last_needle, prefix_needles)) = needle_words.split_last() else {
        return false;
    };
    for m in ASCII_IDENT_RUN_RE.find_iter(haystack) {
        let ident = m.as_str();
        let standard = split_identifier_words(ident, false);
        if words_match_needle(&standard, prefix_needles, last_needle) {
            return true;
        }
        let acronym_plural = split_identifier_words(ident, true);
        if acronym_plural != standard
            && words_match_needle(&acronym_plural, prefix_needles, last_needle)
        {
            return true;
        }
    }
    false
}

fn find_verus_dir(repo_root: &Path) -> Option<PathBuf> {
    if let Ok(custom) = env::var("VERUS_BIN_DIR") {
        let dir = PathBuf::from(custom);
        if dir.join("cargo-verus").is_file() {
            return Some(fs::canonicalize(&dir).unwrap_or(dir));
        }
    }
    let candidates = [
        repo_root.join(".tools/verus-arm64-macos"),
        repo_root.join("../vs-next/.tools/verus-arm64-macos"),
    ];
    candidates
        .into_iter()
        .find(|p| p.join("cargo-verus").is_file())
        .map(|dir| fs::canonicalize(&dir).unwrap_or(dir))
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct VerusPackage {
    name: String,
    has_serde: bool,
    has_routing: bool,
}

fn parse_manifest_table(cargo_toml: &str) -> Result<toml::Table, String> {
    toml::from_str(cargo_toml).map_err(|err| format!("invalid Cargo.toml: {err}"))
}

fn table_package_name(table: &toml::Table) -> Option<String> {
    table
        .get("package")
        .and_then(toml::Value::as_table)
        .and_then(|pkg| pkg.get("name"))
        .and_then(toml::Value::as_str)
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
}

fn table_has_feature(table: &toml::Table, feature_name: &str) -> bool {
    table
        .get("features")
        .and_then(toml::Value::as_table)
        .is_some_and(|features| features.contains_key(feature_name))
}

fn table_has_verus_verify(table: &toml::Table) -> bool {
    table
        .get("package")
        .and_then(toml::Value::as_table)
        .and_then(|pkg| pkg.get("metadata"))
        .and_then(toml::Value::as_table)
        .and_then(|meta| meta.get("verus"))
        .and_then(toml::Value::as_table)
        .and_then(|verus| verus.get("verify"))
        .and_then(toml::Value::as_bool)
        == Some(true)
}

fn discover_verus_packages(repo_root: &Path) -> Result<Vec<VerusPackage>, String> {
    let mut packages = Vec::new();
    for root in ["crates", "apps"] {
        let dir = repo_root.join(root);
        if !dir.is_dir() {
            continue;
        }
        let entries = fs::read_dir(&dir)
            .map_err(|err| format!("failed to read `{}`: {err}", dir.display()))?;
        for entry in entries {
            let entry = entry.map_err(|err| format!("failed to read crate entry: {err}"))?;
            let manifest_path = entry.path().join("Cargo.toml");
            if !manifest_path.is_file() {
                continue;
            }
            let content = fs::read_to_string(&manifest_path)
                .map_err(|err| format!("failed to read `{}`: {err}", manifest_path.display()))?;
            let table = parse_manifest_table(&content)
                .map_err(|err| format!("failed to parse `{}`: {err}", manifest_path.display()))?;
            if table_has_verus_verify(&table) {
                let name = table_package_name(&table).ok_or_else(|| {
                    format!("missing package name in `{}`", manifest_path.display())
                })?;
                let has_serde = table_has_feature(&table, "serde");
                let has_routing = table_has_feature(&table, "routing");
                packages.push(VerusPackage { name, has_serde, has_routing });
            }
        }
    }
    packages.sort();
    Ok(packages)
}

#[cfg(test)]
fn has_manifest_feature(cargo_toml: &str, feature_name: &str) -> bool {
    parse_manifest_table(cargo_toml).is_ok_and(|table| table_has_feature(&table, feature_name))
}

#[cfg(test)]
fn parse_package_name(cargo_toml: &str) -> Option<String> {
    parse_manifest_table(cargo_toml).ok().and_then(|table| table_package_name(&table))
}

fn discover_xtask_verus_enabled(repo_root: &Path) -> Result<bool, String> {
    let manifest_path = repo_root.join("xtask/Cargo.toml");
    if !manifest_path.is_file() {
        return Ok(false);
    }
    let content = fs::read_to_string(&manifest_path)
        .map_err(|err| format!("failed to read `{}`: {err}", manifest_path.display()))?;
    let table = parse_manifest_table(&content)
        .map_err(|err| format!("failed to parse `{}`: {err}", manifest_path.display()))?;
    Ok(table_has_verus_verify(&table))
}

fn run_verus(repo_root: &Path) -> Result<(), String> {
    let packages = discover_verus_packages(repo_root)?;
    let xtask_verus_enabled = discover_xtask_verus_enabled(repo_root)?;
    if packages.is_empty() && !xtask_verus_enabled {
        println!("verus: no crates with `[package.metadata.verus] verify = true` yet");
        return Ok(());
    }

    let mut envs = Vec::new();
    let program = if let Some(dir) = find_verus_dir(repo_root) {
        let existing_path = env::var("PATH").unwrap_or_default();
        envs.push(("PATH", format!("{}:{existing_path}", dir.display())));
        envs.push(("VERUS_Z3_PATH", dir.join("z3").display().to_string()));
        dir.join("cargo-verus").display().to_string()
    } else {
        "cargo-verus".to_owned()
    };

    for pkg in packages {
        run_verus_for_features(repo_root, &program, &envs, &pkg.name, "verus")?;
        if pkg.has_serde {
            run_verus_for_features(repo_root, &program, &envs, &pkg.name, "verus,serde")?;
        }
        if pkg.has_routing {
            run_verus_for_features(repo_root, &program, &envs, &pkg.name, "verus,routing")?;
            if pkg.has_serde {
                run_verus_for_features(
                    repo_root,
                    &program,
                    &envs,
                    &pkg.name,
                    "verus,serde,routing",
                )?;
            }
        }
    }
    if xtask_verus_enabled {
        run_verus_for_manifest(repo_root, &program, &envs, "xtask/Cargo.toml", "xtask", "verus")?;
    }
    Ok(())
}

fn run_verus_for_features(
    repo_root: &Path,
    program: &str,
    envs: &[(&str, String)],
    pkg: &str,
    features: &str,
) -> Result<(), String> {
    let args = ["verify", "--features", features, "--no-default-features", "--package", pkg];
    run_verus_command(repo_root, program, envs, &args, pkg, features)
}

fn run_verus_for_manifest(
    repo_root: &Path,
    program: &str,
    envs: &[(&str, String)],
    manifest_path: &str,
    pkg: &str,
    features: &str,
) -> Result<(), String> {
    let args = [
        "verify",
        "--manifest-path",
        manifest_path,
        "--features",
        features,
        "--no-default-features",
    ];
    run_verus_command(repo_root, program, envs, &args, pkg, features)
}

fn run_verus_command(
    repo_root: &Path,
    program: &str,
    envs: &[(&str, String)],
    args: &[&str],
    pkg: &str,
    features: &str,
) -> Result<(), String> {
    let mut command = Command::new(program);
    command.current_dir(repo_root).args(args);
    for (k, v) in envs {
        command.env(k, v);
    }
    let output = command
        .output()
        .map_err(|err| format!("failed to run `{program}` for `{pkg}` ({features}): {err}"))?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    print!("{stdout}");
    eprint!("{stderr}");
    if !output.status.success() {
        return Err(format!("cargo-verus failed for `{pkg}` with `--features {features}`"));
    }
    if stdout.contains("automatically chose triggers")
        || stderr.contains("automatically chose triggers")
    {
        return Err(format!(
            "`{pkg}` emitted Verus auto-chosen trigger notes with `--features {features}`"
        ));
    }
    Ok(())
}

#[cfg(test)]
#[path = "../tests/unit/main.rs"]
mod tests;
