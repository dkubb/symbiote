//! Checks for a checkpoint, a publishable change or a branch before push.

mod diff;
mod judge;

use std::collections::BTreeSet;
use std::env;
#[cfg(not(test))]
use std::env::temp_dir as log_dir;
use std::ffi::OsString;
use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Output;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::domain::{GateKind, GitBaseRef};
use crate::runner::{self, NullStdinCommand};
use crate::verify_checks;
use diff::Changes;
#[cfg(test)]
use test_support::log_dir;

#[verin::closed_set]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Level {
    #[verin(wire = "provisional")]
    Provisional,
    #[verin(wire = "publishable")]
    Publishable,
    #[verin(wire = "pre-push")]
    PrePush,
}

#[derive(Debug, PartialEq, Eq)]
struct Options {
    base: Option<GitBaseRef>,
    level: Level,
    allow_should_panic: bool,
}

fn parse(args: &[String]) -> Result<Options, String> {
    let mut base = None;
    let mut level = None;
    let mut allow_should_panic = false;
    let mut args = args.iter().map(String::as_str);
    while let Some(arg) = args.next() {
        let (flag, inline) = arg.split_once('=').map_or((arg, None), |(k, v)| (k, Some(v)));
        let mut value =
            || inline.or_else(|| args.next()).ok_or_else(|| format!("missing value for {flag}"));
        match flag {
            "--base" if base.is_none() => {
                base = Some(
                    GitBaseRef::try_new(value()?.to_owned())
                        .map_err(|err| format!("invalid --base: {err}"))?,
                );
            }
            "--level" if level.is_none() => {
                level = Some(
                    Level::parse(value()?)
                        .map_err(|_| "expected --level provisional, publishable or pre-push")?,
                );
            }
            "--allow-should-panic" if inline.is_none() && !allow_should_panic => {
                allow_should_panic = true;
            }
            _ => return Err(format!("unknown or duplicate gate option {arg}")),
        }
    }
    Ok(Options { base, level: level.unwrap_or(Level::Publishable), allow_should_panic })
}

#[verin::closed_set]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Check {
    #[verin(wire = "fmt-check")]
    Format,
    #[verin(wire = "verify")]
    Verify,
    #[verin(wire = "docs")]
    Docs,
    #[verin(wire = "lint")]
    Lint,
    #[verin(wire = "nextest")]
    Nextest,
    #[verin(wire = "verus")]
    Verus,
    #[verin(wire = "rti")]
    Rti,
    #[verin(wire = "rti --fast")]
    Fast,
    #[verin(wire = "ci")]
    Ci,
    #[verin(wire = "coverage --fixed")]
    FixedCoverage,
    #[verin(wire = "coverage --property")]
    PropertyCoverage,
    #[verin(wire = "deny")]
    Deny,
}

fn rust_path(path: &str) -> bool {
    Path::new(path).extension().is_some_and(|ext| ext == "rs")
}

struct Plan {
    checks: Vec<Check>,
    packages: BTreeSet<PathBuf>,
}

fn package_dir(file: &Path) -> PathBuf {
    let depth = if file.starts_with("xtask") {
        1
    } else if file.starts_with("crates") || file.starts_with("apps") {
        2
    } else {
        // A root manifest or lockfile belongs to the whole workspace.
        0
    };
    file.iter().take(depth).collect()
}

// Forbidden additions are checked while reading the diff, before any subprocess gate.
fn plan(level: Level, changes: &Changes) -> Plan {
    let mut packages = BTreeSet::new();
    if level == Level::PrePush {
        return Plan {
            checks: vec![Check::Ci, Check::FixedCoverage, Check::PropertyCoverage, Check::Deny],
            packages,
        };
    }
    let mut markdown = false;
    for path in &changes.paths {
        markdown |= Path::new(path).extension().is_some_and(|ext| {
            ext.eq_ignore_ascii_case("md") || ext.eq_ignore_ascii_case("markdown")
        });
        let file = Path::new(path);
        if rust_path(path) || file.ends_with("Cargo.toml") || file.ends_with("Cargo.lock") {
            packages.insert(package_dir(file));
        }
    }
    let mut checks = vec![Check::Format];
    if level == Level::Publishable {
        checks.push(Check::Verify);
        if markdown {
            checks.push(Check::Docs);
        }
        if !packages.is_empty() {
            checks.extend([Check::Lint, Check::Nextest]);
            if changes.proofs {
                checks.push(Check::Verus);
            }
            checks.push(Check::Rti);
        }
    } else if !packages.is_empty() {
        checks.push(if changes.dirty { Check::Nextest } else { Check::Fast });
    }
    Plan { checks, packages }
}

fn cargo_commands(
    root: &Path,
    packages: &BTreeSet<PathBuf>,
    lint: bool,
) -> Result<Vec<Vec<String>>, String> {
    let mut commands = Vec::new();
    let mut workspace = Vec::new();
    let mut features = Vec::new();
    let all = packages.contains(Path::new(""));
    if packages.iter().any(|path| path != Path::new("xtask")) {
        let table = verify_checks::read_manifest_table(&root.join("Cargo.toml"))?;
        let manifests = verify_checks::discover_workspace_member_manifests(root, &table)?;
        for dir in packages {
            if !dir.as_os_str().is_empty()
                && dir != Path::new("xtask")
                && !manifests.contains(&root.join(dir).join("Cargo.toml"))
                && root.join(dir).exists()
            {
                return Err(format!("no workspace package owns {}", dir.display()));
            }
        }
        for manifest in manifests {
            if all || packages.iter().any(|dir| root.join(dir).join("Cargo.toml") == manifest) {
                let table = verify_checks::read_manifest_table(&manifest)?;
                let name = runner::table_package_name(&table)
                    .ok_or_else(|| format!("missing package name in {}", manifest.display()))?;
                for feature in runner::UNIFIED_CHECK_FEATURES {
                    if runner::table_has_feature(&table, feature) {
                        features.push(format!("{name}/{feature}"));
                    }
                }
                workspace.extend(["-p".to_owned(), name]);
            }
        }
        if workspace.is_empty() {
            return Err("no workspace package owns the changed Rust paths".to_owned());
        }
    }
    let invocations = if lint {
        runner::plan_lint_invocations(&features)
    } else {
        runner::plan_test_invocations(&features, &[], false)
    };
    for mut args in invocations {
        if let Some(pos) = args.iter().position(|arg| arg == "--workspace") {
            if workspace.is_empty() {
                continue;
            }
            args.splice(pos..=pos, workspace.iter().cloned());
        } else if !packages.contains(Path::new("xtask")) {
            continue;
        }
        args.insert(if lint { 1 } else { 2 }, "--locked".to_owned());
        commands.push(args);
    }
    Ok(commands)
}

fn invoke(
    root: &Path,
    kind: GateKind,
    program: &str,
    args: &[&str],
    envs: &[(OsString, OsString)],
    xtask: fn() -> std::io::Result<PathBuf>,
) -> Result<Output, String> {
    // Reuse this executable even if the worker has edited the xtask sources.
    let executable = match program {
        "xtask" => xtask().map_err(|err| format!("cannot locate xtask: {err}"))?,
        "rti" => PathBuf::from(runner::rti_bin()),
        _ => PathBuf::from(program),
    };
    let mut command = NullStdinCommand::new(executable, kind)
        .current_dir(root)
        .args(args)
        .env_remove("CARGO_TARGET_DIR")
        // Color codes would hide the line that says what failed.
        .env("CARGO_TERM_COLOR", "never")
        .env("NO_COLOR", "1");
    // Commands of xtask also replay saved failures, as when started by hand.
    if program != "xtask" {
        command = command.env("PROPTEST_DISABLE_FAILURE_PERSISTENCE", "1");
    }
    for (key, value) in envs {
        command = command.env(key, value);
    }
    if program == "rti" {
        for (key, value) in runner::rti_env_vars(root) {
            command = command.env(key, value);
        }
    }
    // Commands of xtask look for Verus themselves, as when started by hand.
    if program != "xtask"
        && matches!(kind, GateKind::Mutation | GateKind::Verus)
        && let Some(dir) = crate::verus_runner::checkout_verus_dir(root)
    {
        let path = env::var_os("PATH").unwrap_or_default();
        let path = env::join_paths(std::iter::once(dir.clone()).chain(env::split_paths(&path)))
            .map_err(|err| format!("cannot add Verus to PATH: {err}"))?;
        command = command
            .env("VERUS_BIN_DIR", &dir)
            .env("VERUS_Z3_PATH", dir.join("z3"))
            .env("PATH", path);
    }
    command.run_output(&format!("cannot run {program}"))
}

fn transcript(output: &Output) -> String {
    format!(
        "{}\n{}\n{}",
        output.status,
        String::from_utf8_lossy(&output.stderr),
        String::from_utf8_lossy(&output.stdout)
    )
}

fn checked(output: &Output) -> Result<(), String> {
    if output.status.success() { Ok(()) } else { Err(transcript(output)) }
}

#[derive(Debug, PartialEq, Eq)]
enum RtiVerdict {
    Passed,
    NoFunctions,
    Incomplete,
    Fallback(&'static str),
}

// A fast run can legitimately select no tests, including for standalone xtask.
// Fast runs only retry selection gaps. A failing or superseded run stays red.
fn rti_fallback(output: &Output, fast: bool) -> Result<RtiVerdict, String> {
    let report: serde_json::Value = serde_json::from_slice(&output.stdout)
        .map_err(|err| format!("invalid RTI report: {err}\n{}", transcript(output)))?;
    let status = report["status"].as_str().unwrap_or("missing status");
    let error = report["error"].as_str().unwrap_or_default();
    if status == "incomplete" && output.status.code() == Some(2) {
        if !fast {
            return Ok(RtiVerdict::Incomplete);
        }
        if error == "no selected functions or declarations"
            || (error.starts_with("changed test module ") && error.contains(" has no public owner"))
        {
            return Ok(RtiVerdict::Fallback("RTI could not select tests"));
        }
    }
    if !output.status.success() || status != "passed" || !report["error"].is_null() {
        return Err(format!("{status} {error}\n{}", transcript(output)));
    }
    rti_evidence(&report, fast).map_err(|reason| format!("{reason}\n{}", transcript(output)))
}

fn rti_evidence(report: &serde_json::Value, fast: bool) -> Result<RtiVerdict, &'static str> {
    let scope = report["scope"].as_array().ok_or("missing RTI scope")?;
    let skipped = report["skipped"].as_array().map_or(&[][..], Vec::as_slice);
    let skipped_rust = skipped.iter().any(|row| {
        row["path"]
            .as_str()
            .is_some_and(|path| rust_path(path) || Path::new(path).ends_with("Cargo.toml"))
    });
    if fast && (scope.is_empty() || skipped_rust) {
        return Ok(RtiVerdict::Fallback("RTI skipped Rust changes"));
    }
    if scope.is_empty() {
        // Foundation checks alone can verify declarations.
        if report["foundation_checks"].as_array().is_some_and(|rows| !rows.is_empty())
            || (skipped_rust && skipped.iter().all(|row| row["reason"].is_string()))
        {
            return Ok(if skipped_rust { RtiVerdict::Incomplete } else { RtiVerdict::NoFunctions });
        }
        return Err("RTI selected no work");
    }
    if fast {
        let tests = &report["tests"];
        if tests["passed"] != true
            || tests["unit_tests"].as_u64().unwrap_or_default() == 0
            || tests["property_tests"].as_u64().unwrap_or_default() == 0
        {
            return Err("incomplete RTI test results");
        }
        return Ok(RtiVerdict::Passed);
    }
    let coverage = report["coverage"].as_array().ok_or("missing RTI coverage")?;
    let mutants = report["mutants"].as_array().ok_or("missing RTI mutation results")?;
    let zero = report["zero_mutant_functions"].as_array().map_or(&[][..], Vec::as_slice);
    if coverage.iter().any(|row| row["passed"] != true)
        || mutants.iter().any(|row| row["closed"] != true)
    {
        return Err("RTI reported failed coverage or an open mutant");
    }
    for owner in scope {
        let matches = |row: &serde_json::Value| {
            row["file"] == owner["file"] && row["function"] == owner["function"]
        };
        if !owner["file"].is_string()
            || !owner["function"].is_string()
            || !coverage.iter().any(matches)
            || !mutants.iter().chain(zero).any(matches)
        {
            return Err("incomplete RTI coverage or mutation results");
        }
    }
    Ok(if skipped_rust { RtiVerdict::Incomplete } else { RtiVerdict::Passed })
}

type CheckRunner<'a> =
    &'a mut dyn FnMut(GateKind, &str, &[&str], &[(OsString, OsString)]) -> Result<Output, String>;

fn xtask_check(check: Check, run: CheckRunner<'_>) -> Result<(), String> {
    let kind = match check {
        Check::Format => GateKind::FmtCheck,
        Check::Docs => GateKind::Docs,
        Check::Verus => GateKind::Verus,
        // Four hours leave room for the limits of six coverage steps (clean,
        // test, report for the workspace and xtask). A usual `ci` ends within
        // one hour; here the limit only ends a hang.
        Check::Ci | Check::FixedCoverage | Check::PropertyCoverage => GateKind::Mutation,
        // The outer xtask must outlast both sequential cargo deny audits.
        // GateKind::Deny bounds each manifest separately.
        _ => GateKind::Check,
    };
    let args: Vec<_> = check.as_str().split_ascii_whitespace().collect();
    let out = run(kind, "xtask", &args, &[])?;
    checked(&out)?;
    if matches!(check, Check::Verus | Check::Ci)
        && !String::from_utf8_lossy(&out.stdout).lines().any(|s| s.starts_with("verus floor:"))
    {
        return Err(format!("no Verus results\n{}", transcript(&out)));
    }
    Ok(())
}

fn execute(
    root: &Path,
    changes: &Changes,
    level: Level,
    run: CheckRunner<'_>,
) -> Result<Vec<String>, String> {
    const OPEN: &str = "open: plan.yaml, Lean, two-tier cross-model review, per-commit RTI, \
                        CI (merge conflicts with latest base, online actions.lock, Linux)";
    let plan = plan(level, changes);
    let pre_push = level == Level::PrePush;
    let mut passed = vec!["forbidden additions passed".to_owned()];
    if pre_push {
        passed.push("commit subjects passed".into());
    }
    for check in plan.checks {
        let label = check.as_str();
        let fallback = match check {
            Check::Rti | Check::Fast => {
                let range = format!("{}..", changes.base.as_str());
                let mut extra = vec!["--jobs", "4", "--fail-fast", "--json", &range];
                if check == Check::Fast {
                    extra.push("--fast");
                }
                let fallback =
                    run(GateKind::Mutation, "rti", &runner::rti_args(false, &extra), &[])
                        .and_then(|out| rti_fallback(&out, check == Check::Fast))
                        .map_err(|err| {
                            let command = format!("cargo xtask rti {}", extra.join(" "));
                            failure_with(label, &err, Some(&command))
                        })?;
                match fallback {
                    RtiVerdict::Incomplete => {
                        let toolchain = env::var_os(crate::coverage::COVERAGE_TOOLCHAIN_ENV);
                        passed.push(judge::run(root, changes, run, toolchain.as_deref())?);
                        continue;
                    }
                    RtiVerdict::Passed => {
                        passed.push(format!("{label} passed"));
                        continue;
                    }
                    RtiVerdict::NoFunctions => {
                        passed
                            .push("rti: no functions selected for coverage or mutation".to_owned());
                        continue;
                    }
                    RtiVerdict::Fallback(reason) => Some(reason),
                }
            }
            Check::Nextest if level == Level::Provisional => Some("uncommitted changes"),
            Check::Lint | Check::Nextest => None,
            _ => {
                xtask_check(check, run).map_err(|err| {
                    if pre_push {
                        println!("{}\n{OPEN}", passed.join("\n"));
                    }
                    failure_with(label, &err, Some(&format!("cargo xtask {label}")))
                })?;
                passed.push(format!("{label} passed"));
                continue;
            }
        };
        let lint = check == Check::Lint;
        let kind = if lint { GateKind::Lint } else { GateKind::Test };
        let label = if lint { "lint" } else { "nextest" };
        let detail =
            fallback.map_or_else(String::new, |why| format!(" (rti --fast fallback: {why})"));
        let label = format!("{label}{detail}");
        for args in
            cargo_commands(root, &plan.packages, lint).map_err(|err| failure(&label, &err))?
        {
            let args: Vec<_> = args.iter().map(String::as_str).collect();
            run(kind, "cargo", &args, &[]).and_then(|out| checked(&out)).map_err(|err| {
                failure_with(&label, &err, Some(&format!("cargo {}", args.join(" "))))
            })?;
        }
        passed.push(format!("{label} passed"));
    }
    if pre_push {
        passed.push(OPEN.into());
    }
    Ok(passed)
}

fn failure(check: &str, full: &str) -> String {
    failure_with(check, full, None)
}

fn failure_with(check: &str, full: &str, command: Option<&str>) -> String {
    static SERIAL: AtomicU64 = AtomicU64::new(0);
    let id = SERIAL.fetch_add(1, Ordering::Relaxed);
    let path = log_dir().join(format!("symbiote-gate-{}-{id}.log", std::process::id()));
    failure_at(check, full, command, &path)
}

fn failure_at(check: &str, full: &str, command: Option<&str>, path: &Path) -> String {
    let log = match File::create_new(path).and_then(|mut file| file.write_all(full.as_bytes())) {
        Ok(()) => format!("full output: {}", path.display()),
        Err(err) => format!("cannot save output: {err}"),
    };
    // Only the runner itself, or an inner xtask, reports a limit. A failed test can print the words.
    let timeout = full.lines().enumerate().find_map(|(index, line)| {
        line.find(runner::TIMEOUT_PREFIX)
            .filter(|&start| (index == 0 && start == 0) || line.starts_with("xtask `"))
            .map(|start| &line[start..])
    });
    let reason = timeout
        .or_else(|| {
            full.lines().find(|line| {
                let line = line.trim_start();
                line.starts_with("error")
                    || line.starts_with("FAIL")
                    || line.starts_with("fatal:")
                    || line.starts_with("Diff in ")
            })
        })
        .or_else(|| full.lines().find(|line| line.starts_with("xtask `")))
        .unwrap_or_else(|| full.trim());
    // Package names come from the changed manifests. Only suggest plain shell words.
    let repeat = match command {
        Some(cmd)
            if cmd.len() <= 512
                && cmd.bytes().all(|b| b.is_ascii_alphanumeric() || b" -_.,/".contains(&b)) =>
        {
            format!("rerun: {cmd}")
        }
        _ => format!("failed check: {check}"),
    };
    let log = if log.len() > 500 { "see docs/verification.md" } else { &log };
    let mut message = format!("{check}: {reason}");
    // A hidden gate of sym shows only the start of each stream. Keep the whole
    // message, with the level and the CLI prefix, below 1,400 bytes.
    message
        .truncate(message.floor_char_boundary(1100_usize.saturating_sub(repeat.len() + log.len())));
    format!("{message}\n{repeat}\n{log}")
}

pub(crate) fn run(root: &Path, args: &[String]) -> Result<(), String> {
    let result = run_with(root, args, &mut |kind, program, args, envs| {
        invoke(root, kind, program, args, envs, env::current_exe)
    })?;
    println!("{}", result.join("\n"));
    Ok(())
}

fn run_with(root: &Path, args: &[String], run: CheckRunner<'_>) -> Result<Vec<String>, String> {
    let options = parse(args).map_err(|err| failure("arguments", &err))?;
    println!("gate level: {}", options.level.as_str());
    let judged = if options.level == Level::PrePush {
        // Read HEAD first here and last at the end, so that a commit made
        // while Git looks at the files counts as moved.
        let judged = diff::head(root).and_then(|head| diff::check_clean(root).map(|()| head));
        Some(judged.map_err(|err| failure("working tree", &err))?)
    } else {
        None
    };
    let changes =
        diff::inspect(root, &options).map_err(|err| failure("forbidden additions / diff", &err))?;
    if options.level == Level::PrePush {
        diff::check_commits(root, &changes.base).map_err(|err| failure("commit subjects", &err))?;
        for (manifest, lock) in
            [("Cargo.toml", "Cargo.lock"), ("xtask/Cargo.toml", "xtask/Cargo.lock")]
        {
            let args =
                ["metadata", "--locked", "--format-version", "1", "--manifest-path", manifest];
            run(GateKind::LocalHelper, "cargo", &args, &[]).and_then(|out| checked(&out)).map_err(
                |err| failure_with(lock, &err, Some(&format!("cargo {}", args.join(" ")))),
            )?;
        }
    }
    let mut passed = execute(root, &changes, options.level, run)?;
    if let Some(judged) = judged {
        // The checks take long enough for someone to commit in the meantime.
        let head = diff::check_clean(root)
            .and_then(|()| diff::head(root))
            .map_err(|err| failure("working tree", &err))?;
        if head != judged {
            let moved = format!("HEAD moved from {judged} to {head}");
            return Err(failure("commits", &moved));
        }
        passed.insert(0, "working tree clean".into());
    }
    Ok(passed)
}

#[cfg(test)]
#[path = "../tests/unit/gate/support.rs"]
mod test_support;

#[cfg(test)]
use judge::judge_cases;

#[cfg(test)]
#[path = "../tests/unit/gate.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/gate.rs"]
mod proptests;
