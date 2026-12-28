//! Opt-in DST-only LLVM-cov runner (`cargo xtask dst-cov`).

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::io;
use std::path::Path;
use std::sync::LazyLock;

use regex_lite::Regex;
use serde::Deserialize;

use crate::coverage::{LlvmCovAxisDto, parse_axis_dto};
use crate::domain::{self, GateKind};
use crate::runner::{NullStdinCommand, run_status};

static NEGATIVE_NUMERIC_VALUE_RE: LazyLock<Regex> = LazyLock::new(|| {
    #[expect(
        clippy::expect_used,
        reason = "compile-time static regex literal verified by unit tests"
    )]
    Regex::new(r"^-[0-9]+$").expect("NEGATIVE_NUMERIC_VALUE_RE must compile")
});

#[derive(Debug, Deserialize)]
struct LlvmCovFilesExportDto {
    data: Vec<LlvmCovFilesDataDto>,
}

#[derive(Debug, Deserialize)]
struct LlvmCovFilesDataDto {
    files: Vec<LlvmCovFileDto>,
}

#[derive(Debug, Deserialize)]
struct LlvmCovFileDto {
    filename: String,
    summary: LlvmCovFileSummaryDto,
}

#[derive(Debug, Deserialize)]
struct LlvmCovFileSummaryDto {
    regions: LlvmCovAxisDto,
    functions: LlvmCovAxisDto,
    lines: LlvmCovAxisDto,
}

fn dst_production_crate_name(filename: &str) -> Option<String> {
    let normalized = filename.replace('\\', "/");
    let crate_rel = normalized.split("crates/").nth(1).unwrap_or(&normalized);
    crate_rel
        .split('/')
        .next()
        .filter(|name| name.starts_with("symbiote-") && *name != "symbiote-sim")
        .map(str::to_owned)
}

pub(crate) fn aggregate_dst_coverage_by_crate(
    json: &str,
) -> Result<Vec<(String, domain::CoverageTotals)>, String> {
    let report: LlvmCovFilesExportDto = serde_json::from_str(json)
        .map_err(|err| format!("failed to parse DST llvm-cov JSON summary: {err}"))?;
    if report.data.is_empty() {
        return Err("DST llvm-cov JSON summary `data` array is empty".to_owned());
    }

    let mut per_crate: BTreeMap<String, domain::CoverageTotals> = BTreeMap::new();
    for entry in report.data {
        for file in entry.files {
            let Some(name) = dst_production_crate_name(&file.filename) else {
                continue;
            };
            let counts = domain::CoverageTotals::new(
                parse_axis_dto(file.summary.regions, domain::CoverageAxis::Regions)?,
                parse_axis_dto(file.summary.functions, domain::CoverageAxis::Functions)?,
                parse_axis_dto(file.summary.lines, domain::CoverageAxis::Lines)?,
                domain::AxisCounts::zero(),
            );
            let entry_totals = per_crate.entry(name).or_default();
            *entry_totals = entry_totals
                .checked_add(counts)
                .ok_or_else(|| "DST llvm-cov coverage totals overflowed u64".to_owned())?;
        }
    }
    Ok(per_crate.into_iter().collect())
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

pub(crate) fn is_negative_numeric_value(value: &str) -> bool {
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

pub(crate) fn plan_dst_coverage_run_args(extra_args: &[String]) -> Result<Vec<String>, String> {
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

pub(crate) fn run_dst_coverage(repo_root: &Path, extra_args: &[String]) -> Result<(), String> {
    let mut stdout = io::stdout();
    run_dst_coverage_with(repo_root, extra_args, "cargo", &mut stdout)
}

fn format_dst_coverage_table(rows: &[(String, domain::CoverageTotals)]) -> Result<String, String> {
    let mut total = domain::CoverageTotals::default();
    let mut out = String::new();
    let _ =
        writeln!(out, "=== DST-ONLY PRODUCTION COVERAGE (symbiote-sim --test sim_scenarios) ===");
    let _ = writeln!(out, "{:<24} {:>10} {:>10} {:>10}", "Crate", "Regions", "Functions", "Lines");
    let _ = writeln!(out, "{}", "-".repeat(58));
    for (name, counts) in rows {
        total = total
            .checked_add(*counts)
            .ok_or_else(|| "DST llvm-cov coverage totals overflowed u64".to_owned())?;
        let _ = writeln!(
            out,
            "{:<24} {:>10} {:>10} {:>10}",
            name,
            counts.axis(domain::CoverageAxis::Regions).format_dst_pct(),
            counts.axis(domain::CoverageAxis::Functions).format_dst_pct(),
            counts.axis(domain::CoverageAxis::Lines).format_dst_pct(),
        );
    }
    let _ = writeln!(out, "{}", "-".repeat(58));
    let total_lines = total.axis(domain::CoverageAxis::Lines);
    let _ = writeln!(
        out,
        "{:<24} {:>10} {:>10} {:>10}  (lines: {}/{})",
        "TOTAL",
        total.axis(domain::CoverageAxis::Regions).format_dst_pct(),
        total.axis(domain::CoverageAxis::Functions).format_dst_pct(),
        total_lines.format_dst_pct(),
        total_lines.covered_count(),
        total_lines.total_count(),
    );
    Ok(out)
}

fn run_dst_coverage_with(
    repo_root: &Path,
    extra_args: &[String],
    cargo_program: &str,
    out: &mut dyn io::Write,
) -> Result<(), String> {
    let target_dir = repo_root.join("target").join("dst-cov");
    let target_env = target_dir.to_string_lossy().into_owned();

    let run_args = plan_dst_coverage_run_args(extra_args)?;
    let run_arg_refs: Vec<&str> = run_args.iter().map(String::as_str).collect();
    run_status(
        repo_root,
        GateKind::Dst,
        cargo_program,
        &run_arg_refs,
        &[("CARGO_TARGET_DIR", target_env.clone())],
    )?;

    let report_args = [
        "llvm-cov",
        "report",
        "--json",
        "--summary-only",
        "--ignore-filename-regex",
        r"(crates/symbiote-sim/|apps/|tests/|\.tools/)",
    ];
    let output = NullStdinCommand::new(cargo_program, GateKind::Coverage)
        .current_dir(repo_root)
        .env("CARGO_TARGET_DIR", &target_env)
        .args(report_args)
        .run_output("failed to spawn `cargo llvm-cov report`")?;
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !output.status.success() {
        eprint!("{stderr}");
        return Err(format!("`cargo llvm-cov report` exited with {}", output.status));
    }
    let stdout = String::from_utf8(output.stdout).map_err(|err| {
        format!("`cargo llvm-cov report` emitted non-UTF-8 JSON on stdout: {err}")
    })?;

    let rows = aggregate_dst_coverage_by_crate(&stdout)?;
    let rendered = format_dst_coverage_table(&rows)?;
    out.write_all(rendered.as_bytes())
        .map_err(|err| format!("failed to write DST coverage report: {err}"))?;
    Ok(())
}

#[cfg(test)]
#[expect(
    clippy::disallowed_methods,
    reason = "unit tests spawn local /bin/sh helper scripts to write executable fixtures"
)]
#[path = "../tests/unit/dst_cov.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/dst_cov.rs"]
mod proptests;
