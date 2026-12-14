//! Self-hosted repository automation for `symbiote`.

#![forbid(unsafe_code)]

mod coverage;
mod primitive_audit;
mod verify_checks;

use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::fs;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::str::FromStr as _;

use proc_macro2::{Delimiter, TokenStream, TokenTree};
use syn::ext::IdentExt as _;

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
    /// Run LLVM-cov coverage summary across the workspace.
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
    for variant in TaskCommand::members() {
        eprintln!("  {}", variant.as_str());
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

fn run_rti(repo_root: &Path, all_functions: bool, extra_args: &[String]) -> Result<(), String> {
    let rti_bin = env::var("RTI_BIN").unwrap_or_else(|_| "rti".to_owned());
    let mut owned_args = vec!["--coverage".to_owned(), "--mutate".to_owned()];
    if all_functions {
        owned_args.push("--all-functions".to_owned());
    }
    owned_args.extend(extra_args.iter().cloned());
    let arg_refs: Vec<&str> = owned_args.iter().map(String::as_str).collect();
    run_status(repo_root, &rti_bin, &arg_refs, &[])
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

const UNIFIED_CHECK_FEATURES: &[&str] = &["proptest", "serde", "schemars"];
const ISOLATED_LIB_CHECK_FEATURES: &[&str] = &["serde", "schemars"];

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
            if !manifest_path.is_file() || !pkg_dir.join("tests/schema_tests.rs").is_file() {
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
    regions_total: u64,
    regions_missed: u64,
    functions_total: u64,
    functions_missed: u64,
    lines_total: u64,
    lines_missed: u64,
}

impl CovCounts {
    const fn add(&mut self, other: Self) {
        self.regions_total += other.regions_total;
        self.regions_missed += other.regions_missed;
        self.functions_total += other.functions_total;
        self.functions_missed += other.functions_missed;
        self.lines_total += other.lines_total;
        self.lines_missed += other.lines_missed;
    }

    fn format_pct(total: u64, missed: u64) -> String {
        if total == 0 {
            return "100.00%".to_owned();
        }
        let covered = total.saturating_sub(missed);
        let bps = u128::from(covered).saturating_mul(10_000) / u128::from(total);
        let whole = bps / 100;
        let frac = bps % 100;
        format!("{whole}.{frac:02}%")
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
        regions_total: cols[1].parse().ok()?,
        regions_missed: cols[2].parse().ok()?,
        functions_total: cols[4].parse().ok()?,
        functions_missed: cols[5].parse().ok()?,
        lines_total: cols[7].parse().ok()?,
        lines_missed: cols[8].parse().ok()?,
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
    value.strip_prefix('-').is_some_and(|digits| {
        !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit())
    })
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
            CovCounts::format_pct(counts.regions_total, counts.regions_missed),
            CovCounts::format_pct(counts.functions_total, counts.functions_missed),
            CovCounts::format_pct(counts.lines_total, counts.lines_missed),
        );
    }
    println!("{}", "-".repeat(58));
    println!(
        "{:<24} {:>10} {:>10} {:>10}  (lines: {}/{})",
        "TOTAL",
        CovCounts::format_pct(total.regions_total, total.regions_missed),
        CovCounts::format_pct(total.functions_total, total.functions_missed),
        CovCounts::format_pct(total.lines_total, total.lines_missed),
        total.lines_total.saturating_sub(total.lines_missed),
        total.lines_total,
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
    let base = token.rsplit(['/', '\\']).next().unwrap_or(token).to_ascii_lowercase();
    if let Some(suffix) = base.strip_prefix("python") {
        return suffix.is_empty() || suffix.bytes().all(|b| b.is_ascii_digit() || b == b'.');
    }
    if let Some(suffix) = base.strip_prefix("pypy") {
        return suffix.is_empty() || suffix.bytes().all(|b| b.is_ascii_digit() || b == b'.');
    }
    false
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

const CANONICAL_VERUS_LINKAGE_TIERS: &[&str] =
    &["exec ensures", "verified helper call", "model + tests/DST"];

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
    Ok(names)
}

fn is_markdown_table_separator(cells: &[&str]) -> bool {
    !cells.is_empty()
        && cells.iter().all(|cell| {
            !cell.is_empty()
                && cell.chars().all(|ch| ch == '-' || ch == ':' || ch.is_ascii_whitespace())
        })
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
            if !CANONICAL_VERUS_LINKAGE_TIERS.iter().any(|tier| linkage.contains(tier)) {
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
    for section in ["dependencies", "dev-dependencies", "build-dependencies"] {
        let Some(deps) = table.get(section).and_then(toml::Value::as_table) else {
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
    let bytes = haystack.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if !is_ident_char(bytes[i]) {
            i += 1;
            continue;
        }
        let start = i;
        while i < bytes.len() && is_ident_char(bytes[i]) {
            i += 1;
        }
        let ident = &haystack[start..i];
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

const fn is_ident_char(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

fn find_verus_dir(repo_root: &Path) -> Option<PathBuf> {
    if let Ok(custom) = env::var("VERUS_BIN_DIR") {
        let dir = PathBuf::from(custom);
        if dir.join("cargo-verus").is_file() {
            return Some(dir);
        }
    }
    let candidates = [
        repo_root.join(".tools/verus-arm64-macos"),
        repo_root.join("../vs-next/.tools/verus-arm64-macos"),
    ];
    candidates.into_iter().find(|p| p.join("cargo-verus").is_file())
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct VerusPackage {
    name: String,
    has_serde: bool,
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
    let crates_dir = repo_root.join("crates");
    if !crates_dir.is_dir() {
        return Ok(Vec::new());
    }
    let mut packages = Vec::new();
    let entries = fs::read_dir(&crates_dir)
        .map_err(|err| format!("failed to read `{}`: {err}", crates_dir.display()))?;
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
            let name = table_package_name(&table)
                .ok_or_else(|| format!("missing package name in `{}`", manifest_path.display()))?;
            let has_serde = table_has_feature(&table, "serde");
            packages.push(VerusPackage { name, has_serde });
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

fn run_verus(repo_root: &Path) -> Result<(), String> {
    let packages = discover_verus_packages(repo_root)?;
    if packages.is_empty() {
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
    let mut command = Command::new(program);
    command.current_dir(repo_root).args([
        "verify",
        "--features",
        features,
        "--no-default-features",
        "--package",
        pkg,
    ]);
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
mod tests {
    use std::fs;
    use std::io;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::{
        CovCounts, ISOLATED_LIB_CHECK_FEATURES, TaskCommand, UNIFIED_CHECK_FEATURES, VerusPackage,
        aggregate_dst_coverage_by_crate, check_no_python, check_rust_hygiene,
        check_tier0_isolation, collect_isolated_manifest_features, collect_manifest_feature_flags,
        contains_identifier_word, discover_isolated_lib_feature_checks,
        discover_isolated_schemars_test_packages, discover_unified_check_features,
        discover_verus_packages, find_forbidden_tier0_manifest_dep, find_rust_hygiene_violations,
        has_manifest_feature, has_python_shebang, parse_package_name, parse_workspace_dependencies,
        plan_dst_coverage_run_args, plan_test_invocations, resolve_repo_root,
    };

    static TEST_TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);
    const MAX_TEST_TEMP_ATTEMPTS: usize = 64;

    struct TestTempDir {
        path: PathBuf,
    }

    impl TestTempDir {
        fn new(label: &str) -> Result<Self, String> {
            Self::create_in(
                &std::env::temp_dir(),
                label,
                &TEST_TEMP_COUNTER,
                MAX_TEST_TEMP_ATTEMPTS,
            )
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
                        return Err(format!(
                            "failed to create temp dir `{}`: {err}",
                            path.display()
                        ));
                    }
                }
            }
            Err(format!(
                "failed to create exclusive temp dir under `{}` after {max_attempts} attempts",
                base.display()
            ))
        }

        fn write(&self, rel: &str, content: &str) -> Result<(), String> {
            let target = self.path.join(rel);
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent).map_err(|err| {
                    format!("failed to create parent `{}`: {err}", parent.display())
                })?;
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
            "package.name = \"symbiote-dotted\"\npackage.metadata.verus.verify = true\nfeatures.serde = []\n",
        )?;
        dir.write(
            "crates/commented/Cargo.toml",
            "[package]\nname = \"symbiote-commented\"\n# [package.metadata.verus]\n# verify = true\n",
        )?;
        dir.write(
            "crates/disabled/Cargo.toml",
            "[package]\nname = \"symbiote-disabled\"\n[package.metadata.verus]\nverify = false\n[package.metadata.other]\nverify = true\n",
        )?;
        assert_eq!(
            discover_verus_packages(&dir.path),
            Ok(vec![VerusPackage { name: "symbiote-dotted".to_owned(), has_serde: true }])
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
        assert_eq!(
            collect_manifest_feature_flags(no_matching, UNIFIED_CHECK_FEATURES),
            Ok(Vec::new())
        );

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
    fn aggregates_dst_coverage_per_production_crate() {
        let sample = "\
Filename                                  Regions    Missed Regions     Cover   Functions  Missed Functions  Executed       Lines      Missed Lines     Cover\n\
------------------------------------------------------------------------------------------------------------------------------------------------------------\n\
crates/symbiote-kernel/src/domain.rs          100                20    80.00%          10                 2    80.00%          50                10    80.00%\n\
symbiote-kernel/src/state.rs                  200                50    75.00%          20                 5    75.00%         150                30    80.00%\n\
symbiote-sim/src/oracle.rs                    300                 0   100.00%          30                 0   100.00%         200                 0   100.00%\n\
TOTAL                                         600                70    88.33%          60                 7    88.33%         400                40    90.00%\n";
        let rows = aggregate_dst_coverage_by_crate(sample);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].0, "symbiote-kernel");
        assert_eq!(
            rows[0].1,
            CovCounts {
                regions_total: 300,
                regions_missed: 70,
                functions_total: 30,
                functions_missed: 7,
                lines_total: 200,
                lines_missed: 40,
            }
        );
        assert_eq!(CovCounts::format_pct(200, 40), "80.00%");
        assert_eq!(CovCounts::format_pct(0, 0), "100.00%");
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
        assert_eq!(
            plan_dst_coverage_run_args(&owned_args(&["sim_01"])),
            Ok(dst_cov_base(&["sim_01"]))
        );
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
            plan_dst_coverage_run_args(&owned_args(&[
                "--filter-expr",
                "test(sim_01)",
                "--ignored",
            ])),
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
            plan_dst_coverage_run_args(&owned_args(&[
                "--flaky-result",
                "fail",
                "--test-threads",
                "1",
            ])),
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
            plan_dst_coverage_run_args(&owned_args(
                &["--run-id", "latest", "--test-threads", "1",]
            )),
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
            Ok(dst_cov_base(&[
                "--test-threads=1",
                "sim_01",
                "--",
                "--skip",
                "sim_02",
                "--ignored",
            ]))
        );
        assert_eq!(
            plan_dst_coverage_run_args(&owned_args(&[
                "--test-threads=1",
                "--ignored",
                "--",
                "sim_01",
            ])),
            Ok(dst_cov_base(&["--test-threads=1", "--", "--ignored", "sim_01"]))
        );
        assert_eq!(
            plan_dst_coverage_run_args(&owned_args(&["sim_01", "--exact", "--", "--ignored"])),
            Ok(dst_cov_base(&["--", "sim_01", "--exact", "--ignored"]))
        );
        assert_eq!(
            plan_dst_coverage_run_args(&owned_args(&[
                "sim_01",
                "--include-ignored",
                "--",
                "--exact",
            ])),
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
            plan_dst_coverage_run_args(&owned_args(&[
                "-",
                "--include-ignored",
                "--",
                "-",
                "--exact",
            ])),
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
            plan_dst_coverage_run_args(&owned_args(&[
                "--timings",
                "sim_01",
                "--test-threads",
                "1"
            ])),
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
            plan_dst_coverage_run_args(&owned_args(&[
                "--timings=html,json",
                "sim_01",
                "--ignored"
            ])),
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
            (
                "vstd prelude admit",
                "verus! { proof fn p() { vstd::prelude::admit(); } }",
                "`admit`",
            ),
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
            (
                "cfg_attr outer coverage(off)",
                "#[cfg_attr(coverage_nightly, coverage(off))] fn f() {}",
            ),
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
        dir.write(
            "xtask/src/fixture.rs",
            "const TEST_STR: &str = \"#[coverage(off)] admit();\";\n",
        )?;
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
            (
                "macro-forwarded core::coverage(off)",
                "mark!(core::coverage(off));",
                "`coverage(...)`",
            ),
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
        cov_inc.write("crates/demo/src/lib.rs", "include!(\"hidden.inc\");\n")?;
        cov_inc.write("crates/demo/src/hidden.inc", "#[coverage(off)]\nfn f() {}\n")?;
        let err = check_rust_hygiene(&cov_inc.path);
        assert!(
            err.as_ref().is_err_and(|m| m.contains("hidden.inc") && m.contains("coverage(...)")),
            "expected coverage violation in hidden.inc, got: {err:?}"
        );

        let trailing_comma_inc = TestTempDir::new("hygiene-inc-trailing-comma")?;
        trailing_comma_inc.write("crates/demo/src/lib.rs", "include!(\"hidden.inc\",);\n")?;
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
            "use vstd::prelude as EventLog;\nfn f() { core::include!(concat!(\"sub/\", \"body.inc\")) }\n",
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
            "#[path = \"sub\"]\nmod outer {\n    #[cfg_attr(all(), path = \"escape.inc\")]\n    pub(crate) mod inner;\n}\n",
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
        sibling_precedence.write("crates/demo/src/lib.rs", "pub mod a;\n")?;
        sibling_precedence
            .write("crates/demo/src/a.rs", "#[path = \"part.inc\"] pub mod part;\n")?;
        sibling_precedence.write("crates/demo/src/a/part.inc", "pub fn clean_decoy() {}\n")?;
        sibling_precedence
            .write("crates/demo/src/part.inc", "#[coverage(off)]\npub fn bad() {}\n")?;
        let err = check_rust_hygiene(&sibling_precedence.path);
        assert!(
            err.as_ref().is_err_and(|m| m.contains("part.inc") && m.contains("coverage(...)")),
            "expected src/part.inc violation over src/a/part.inc decoy, got: {err:?}"
        );

        let inline_submod = TestTempDir::new("hygiene-inline-submod-path")?;
        inline_submod.write("crates/demo/src/lib.rs", "pub mod a;\n")?;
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
        dir.write("crates/demo/src/lib.rs", "use vstd::prelude as V;\ninclude!(\"child.inc\");\n")?;
        dir.write("crates/demo/src/child.inc", "use V as X;\npub fn bypass() { X::admit(); }\n")?;
        let err = check_rust_hygiene(&dir.path);
        assert!(
            err.as_ref().is_err_and(|m| m.contains("child.inc") && m.contains("`admit`")),
            "expected inherited realias violation in child.inc, got: {err:?}"
        );
        Ok(())
    }

    #[test]
    fn hygiene_rescans_repeated_includes_under_distinct_verus_namespaces() -> Result<(), String> {
        let dir = TestTempDir::new("hygiene-repeated-include-ns")?;
        dir.write(
            "crates/demo/src/a.rs",
            "pub struct Log;\nimpl Log { pub fn admit() {} }\ninclude!(\"shared.inc\");\n",
        )?;
        dir.write(
            "crates/demo/src/b.rs",
            "use vstd::prelude as Log;\ninclude!(\"shared.inc\");\n",
        )?;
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
            Ok(vec![
                ("symbiote-demo".to_owned(), "serde"),
                ("symbiote-demo".to_owned(), "schemars"),
            ])
        );

        let no_matching = "[package]\nname = \"symbiote-none\"\n[features]\nverus = []\n";
        assert_eq!(
            collect_isolated_manifest_features(no_matching, ISOLATED_LIB_CHECK_FEATURES),
            Ok(Vec::new())
        );

        let missing_name = "[features]\nschemars = []\n";
        assert!(
            collect_isolated_manifest_features(missing_name, ISOLATED_LIB_CHECK_FEATURES).is_err()
        );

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
            assert_eq!(
                schema_pkgs,
                Ok(vec!["symbiote-atlas".to_owned(), "symbiote-petri".to_owned()])
            );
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
    fn plans_both_default_and_optional_feature_test_and_doctest_passes() {
        let with_features = plan_test_invocations(
            &["symbiote-petri/proptest".to_owned(), "symbiote-petri/serde".to_owned()],
            &["symbiote-petri".to_owned()],
            true,
        );
        assert_eq!(
            with_features,
            vec![
                vec!["nextest", "run", "--workspace", "--all-targets"],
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
                vec!["test", "--workspace", "--doc"],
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
                    ".config/nextest.toml",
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
                    ".config/nextest.toml",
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
    fn test_temp_dir_preserves_preexisting_marker_on_collision_and_early_error()
    -> Result<(), String> {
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
    fn tier0_manifest_check_rejects_direct_table_renamed_and_path_symbiote_deps()
    -> Result<(), String> {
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
            (
                "table header",
                "[dependencies.symbiote-event-log]\npath = \"../symbiote-event-log\"\n",
            ),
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
            (
                "aliased path dependency",
                "[dependencies]\nker = { path = \"../symbiote-kernel/\" }\n",
            ),
            (
                "dotted dependency package key",
                "[dependencies]\nctx.package = \"symbiote-context\"\n",
            ),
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
        super::run_deny_with(root, |dir, prog, args, envs| {
            assert_eq!(dir, root);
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
        let root_err = super::run_deny_with(root, |_dir, _prog, _args, _envs| {
            fail_root_calls += 1;
            Err("root deny failed".to_owned())
        });
        assert_eq!(root_err, Err("root deny failed".to_owned()));
        assert_eq!(fail_root_calls, 1);

        let mut fail_xtask_calls = 0usize;
        let xtask_err = super::run_deny_with(root, |_dir, _prog, _args, _envs| {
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
    fn tcb_manifest_verifies_zero_escape_policy_crate_parity_and_linkage_tiers()
    -> Result<(), String> {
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
        assert!(
            marker_err.as_ref().is_err_and(|m| m.contains("missing zero-escape policy marker"))
        );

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
            missing_crate
                .as_ref()
                .is_err_and(|m| m.contains("symbiote-a") && m.contains("missing"))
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
            stale_crate
                .as_ref()
                .is_err_and(|m| m.contains("stale crate") && m.contains("symbiote-b"))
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

        Ok(())
    }
}
