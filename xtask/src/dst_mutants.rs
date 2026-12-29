//! Opt-in diff-scoped DST mutation audit runner (`cargo xtask dst-mutants`).
//!
//! Runs `cargo mutants --in-diff` strictly against `crates/symbiote-sim`'s
//! `sim_scenarios` integration test target in an isolated target directory
//! (`target/dst-mutants`) with a Verus-bounded per-mutant timeout so product
//! code executed without oracle assertions is surfaced without invalidating
//! the main Cargo build cache.
//!
//! This command is strictly opt-in / periodic and is NEVER wired into
//! `cargo xtask ci`.

use std::ffi::{OsStr, OsString};
use std::fs::{self, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::domain::{
    DstMutantsMode, GateKind, GitBaseRef, MAX_MUTANT_TIMEOUT_SECS, MIN_MUTANT_TIMEOUT_SECS,
    MutantTimeoutSecs, MutantsPathFilter,
};
use crate::runner::NullStdinCommand;

/// Subdirectory under `<repo_root>/target/` isolating `dst-mutants` build
/// artifacts, temporary diff files, and `mutants.out/` logs from the main
/// workspace Cargo build cache.
pub(crate) const ISOLATED_TARGET_SUBDIR: &str = "dst-mutants";

/// Fixed Cargo package providing the DST oracle suite.
pub(crate) const DST_TEST_PACKAGE: &str = "symbiote-sim";

/// Fixed integration test target inside [`DST_TEST_PACKAGE`].
pub(crate) const DST_TEST_TARGET: &str = "sim_scenarios";

/// Ordered fallback list of Git base revisions probed when `--base` is omitted.
pub(crate) const DEFAULT_DIFF_BASE_CANDIDATES: &[&str] = &["origin/main", "HEAD~1", "HEAD"];

const MAX_TEMP_DIFF_ATTEMPTS: usize = 64;
static TEMP_DIFF_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, PartialEq, Eq)]
enum DiffBaseSelection {
    Auto,
    Explicit(GitBaseRef),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct DstMutantsConfig {
    base: DiffBaseSelection,
    files: Vec<MutantsPathFilter>,
    timeout: MutantTimeoutSecs,
    mode: DstMutantsMode,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CommandSpec {
    program: OsString,
    args: Vec<OsString>,
    envs: Vec<(OsString, OsString)>,
}

pub(crate) struct TempDiffFile {
    path: PathBuf,
}

impl TempDiffFile {
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDiffFile {
    fn drop(&mut self) {
        drop(fs::remove_file(&self.path));
    }
}

/// Run `cargo xtask dst-mutants` against `repo_root`.
///
/// # Errors
///
/// Returns an error if CLI flags are invalid, a default diff base cannot be
/// resolved, `git diff` fails, the temporary diff file cannot be written, or
/// `cargo mutants` fails (including surviving mutants or per-mutant timeouts).
pub(crate) fn run(repo_root: &Path, extra_args: &[String]) -> Result<(), String> {
    let mut stdout = io::stdout();
    run_with_programs(
        repo_root,
        extra_args,
        OsStr::new("git"),
        OsStr::new("cargo"),
        &[],
        &mut stdout,
    )
}

fn run_with_programs(
    repo_root: &Path,
    extra_args: &[String],
    git_program: &OsStr,
    cargo_program: &OsStr,
    extra_envs: &[(OsString, OsString)],
    out: &mut dyn io::Write,
) -> Result<(), String> {
    let config = parse_args(extra_args)?;
    let base_ref = resolve_diff_base(repo_root, git_program, &config.base, extra_envs)?;
    let diff_bytes = capture_git_diff(repo_root, git_program, &base_ref, extra_envs)?;

    if diff_bytes.is_empty() {
        writeln!(
            out,
            "dst-mutants: empty diff against `{base_ref}` (mode={}); no mutants to process",
            config.mode.as_str(),
        )
        .map_err(|err| format!("failed to write dst-mutants summary: {err}"))?;
        return Ok(());
    }

    let isolated_dir = repo_root.join("target").join(ISOLATED_TARGET_SUBDIR);
    let diff_file = write_temp_diff_file(&isolated_dir, &diff_bytes)?;

    writeln!(
        out,
        "dst-mutants: mode={}, base={}, timeout={}s, target_dir={}",
        config.mode.as_str(),
        base_ref,
        config.timeout.as_u16(),
        isolated_dir.display(),
    )
    .map_err(|err| format!("failed to write dst-mutants header: {err}"))?;

    let spec = build_mutants_command_spec(
        cargo_program,
        &isolated_dir,
        diff_file.path(),
        &config,
        extra_envs,
    );
    run_mutants_command_spec(repo_root, &spec, &isolated_dir)
}

fn parse_base_ref(raw: &str) -> Result<GitBaseRef, String> {
    GitBaseRef::try_new(raw.to_owned())
        .map_err(|err| format!("invalid `--base` revision `{raw}`: {err}"))
}

fn parse_file_filter(raw: &str) -> Result<MutantsPathFilter, String> {
    MutantsPathFilter::try_new(raw.to_owned())
        .map_err(|err| format!("invalid `--file` filter `{raw}`: {err}"))
}

fn parse_timeout_secs(raw: &str) -> Result<MutantTimeoutSecs, String> {
    let trimmed = raw.trim();
    let parsed = trimmed.parse::<u16>().map_err(|err| {
        format!(
            "invalid `--timeout` value `{raw}`: expected integer seconds in {MIN_MUTANT_TIMEOUT_SECS}..={MAX_MUTANT_TIMEOUT_SECS} ({err})"
        )
    })?;
    MutantTimeoutSecs::from_u16(parsed).ok_or_else(|| {
        format!(
            "out-of-range `--timeout` value `{parsed}`: expected seconds in {MIN_MUTANT_TIMEOUT_SECS}..={MAX_MUTANT_TIMEOUT_SECS}"
        )
    })
}

fn parse_args(extra_args: &[String]) -> Result<DstMutantsConfig, String> {
    let mut base = DiffBaseSelection::Auto;
    let mut files = Vec::new();
    let mut timeout: Option<MutantTimeoutSecs> = None;
    let mut mode = DstMutantsMode::Run;

    let mut iter = extra_args.iter();
    while let Some(arg) = iter.next() {
        if let Some(raw_base) = arg.strip_prefix("--base=") {
            if matches!(base, DiffBaseSelection::Explicit(_)) {
                return Err(
                    "duplicate `--base` option; specify `--base <REV>` at most once".to_owned()
                );
            }
            base = DiffBaseSelection::Explicit(parse_base_ref(raw_base)?);
        } else if arg == "--base" {
            if matches!(base, DiffBaseSelection::Explicit(_)) {
                return Err(
                    "duplicate `--base` option; specify `--base <REV>` at most once".to_owned()
                );
            }
            let Some(raw_base) = iter.next() else {
                return Err("option `--base` requires a Git revision argument".to_owned());
            };
            base = DiffBaseSelection::Explicit(parse_base_ref(raw_base)?);
        } else if let Some(raw_file) = arg.strip_prefix("--file=") {
            files.push(parse_file_filter(raw_file)?);
        } else if arg == "--file" {
            let Some(raw_file) = iter.next() else {
                return Err("option `--file` requires a path or glob filter".to_owned());
            };
            files.push(parse_file_filter(raw_file)?);
        } else if let Some(raw_timeout) = arg.strip_prefix("--timeout=") {
            if timeout.is_some() {
                return Err(
                    "duplicate `--timeout` option; specify `--timeout <SECS>` at most once"
                        .to_owned(),
                );
            }
            timeout = Some(parse_timeout_secs(raw_timeout)?);
        } else if arg == "--timeout" {
            if timeout.is_some() {
                return Err(
                    "duplicate `--timeout` option; specify `--timeout <SECS>` at most once"
                        .to_owned(),
                );
            }
            let Some(raw_timeout) = iter.next() else {
                return Err("option `--timeout` requires an integer seconds value".to_owned());
            };
            timeout = Some(parse_timeout_secs(raw_timeout)?);
        } else if arg == "--list" {
            mode = DstMutantsMode::List;
        } else {
            return Err(format!(
                "unsupported dst-mutants argument `{arg}`; expected `[--base <REV>] [--file <PATH>]... [--timeout <SECS>] [--list]`"
            ));
        }
    }

    Ok(DstMutantsConfig {
        base,
        files,
        timeout: timeout.unwrap_or_else(MutantTimeoutSecs::default_timeout),
        mode,
    })
}

fn resolve_diff_base(
    repo_root: &Path,
    git_program: &OsStr,
    selection: &DiffBaseSelection,
    extra_envs: &[(OsString, OsString)],
) -> Result<GitBaseRef, String> {
    if let DiffBaseSelection::Explicit(rev) = selection {
        return Ok(rev.clone());
    }

    for &candidate in DEFAULT_DIFF_BASE_CANDIDATES {
        let mut command = NullStdinCommand::new(git_program, GateKind::LocalHelper)
            .current_dir(repo_root)
            .args(["rev-parse", "--verify", "--quiet", candidate])
            .suppress_stdio();
        for (k, v) in extra_envs {
            command = command.env(k, v);
        }
        let status = command.run_status(&format!(
            "failed to spawn `{}` while resolving default diff base `{candidate}`",
            git_program.to_string_lossy()
        ))?;
        if status.success() {
            return parse_base_ref(candidate);
        }
    }

    Err(format!(
        "could not resolve a default Git diff base ({}); pass `--base <REV>` explicitly",
        DEFAULT_DIFF_BASE_CANDIDATES.join(", ")
    ))
}

fn capture_git_diff(
    repo_root: &Path,
    git_program: &OsStr,
    base_ref: &GitBaseRef,
    extra_envs: &[(OsString, OsString)],
) -> Result<Vec<u8>, String> {
    let mut command = NullStdinCommand::new(git_program, GateKind::LocalHelper)
        .current_dir(repo_root)
        .args(["diff", "--no-ext-diff", "--no-color", "--unified=3", base_ref.as_str()]);
    for (k, v) in extra_envs {
        command = command.env(k, v);
    }
    let output = command.run_output(&format!(
        "failed to spawn `{}` for `git diff {}`",
        git_program.to_string_lossy(),
        base_ref.as_str()
    ))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let detail = stderr.trim();
        return Err(format!(
            "`git diff {}` exited with {}{}",
            base_ref.as_str(),
            output.status,
            if detail.is_empty() { String::new() } else { format!(": {detail}") }
        ));
    }
    Ok(output.stdout)
}

fn write_diff_bytes(
    writer: &mut dyn io::Write,
    diff_bytes: &[u8],
    path: &Path,
) -> Result<(), String> {
    writer
        .write_all(diff_bytes)
        .map_err(|err| format!("failed to write temporary diff `{}`: {err}", path.display()))
}

pub(crate) fn write_temp_diff_file(
    isolated_dir: &Path,
    diff_bytes: &[u8],
) -> Result<TempDiffFile, String> {
    write_temp_diff_file_with(
        isolated_dir,
        diff_bytes,
        &TEMP_DIFF_COUNTER,
        MAX_TEMP_DIFF_ATTEMPTS,
        write_diff_bytes,
    )
}

fn write_temp_diff_file_with(
    isolated_dir: &Path,
    diff_bytes: &[u8],
    counter: &AtomicU64,
    max_attempts: usize,
    write_fn: fn(&mut dyn io::Write, &[u8], &Path) -> Result<(), String>,
) -> Result<TempDiffFile, String> {
    fs::create_dir_all(isolated_dir).map_err(|err| {
        format!("failed to create isolated dst-mutants dir `{}`: {err}", isolated_dir.display())
    })?;
    let pid = std::process::id();
    for _ in 0..max_attempts {
        let seq = counter.fetch_add(1, Ordering::Relaxed);
        let candidate = isolated_dir.join(format!("in-diff-{pid}-{seq}.patch"));
        match OpenOptions::new().write(true).create_new(true).open(&candidate) {
            Ok(mut file) => {
                let temp = TempDiffFile { path: candidate };
                write_fn(&mut file, diff_bytes, temp.path())?;
                return Ok(temp);
            }
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
            Err(err) => {
                return Err(format!(
                    "failed to create temporary diff `{}`: {err}",
                    candidate.display()
                ));
            }
        }
    }
    Err(format!(
        "exhausted temporary diff file candidates under `{}` after {max_attempts} attempts",
        isolated_dir.display()
    ))
}

fn build_mutants_command_spec(
    cargo_program: &OsStr,
    isolated_dir: &Path,
    diff_path: &Path,
    config: &DstMutantsConfig,
    extra_envs: &[(OsString, OsString)],
) -> CommandSpec {
    let mut args = vec![
        OsString::from("mutants"),
        OsString::from("--in-diff"),
        diff_path.as_os_str().to_os_string(),
        OsString::from("--test-package"),
        OsString::from(DST_TEST_PACKAGE),
        OsString::from("--test-tool"),
        OsString::from("nextest"),
        OsString::from("--cargo-test-arg=--test"),
        OsString::from(format!("--cargo-test-arg={DST_TEST_TARGET}")),
        OsString::from("--cap-lints"),
        OsString::from("true"),
        OsString::from("--copy-target"),
        OsString::from("false"),
        OsString::from("--timeout"),
        OsString::from(config.timeout.as_u16().to_string()),
        OsString::from("--output"),
        isolated_dir.as_os_str().to_os_string(),
    ];
    for filter in &config.files {
        args.push(OsString::from("--file"));
        args.push(OsString::from(filter.as_str()));
    }
    if config.mode.is_list_only() {
        args.push(OsString::from("--list"));
    }

    let mut envs = vec![
        (OsString::from("CARGO_TARGET_DIR"), isolated_dir.as_os_str().to_os_string()),
        (OsString::from("PROPTEST_DISABLE_FAILURE_PERSISTENCE"), OsString::from("1")),
    ];
    envs.extend(extra_envs.iter().cloned());

    CommandSpec { program: cargo_program.to_os_string(), args, envs }
}

fn format_command_spec(spec: &CommandSpec) -> String {
    let rendered_args: Vec<String> =
        spec.args.iter().map(|arg| arg.to_string_lossy().into_owned()).collect();
    format!("{} {}", spec.program.to_string_lossy(), rendered_args.join(" "))
}

fn run_mutants_command_spec(
    repo_root: &Path,
    spec: &CommandSpec,
    isolated_dir: &Path,
) -> Result<(), String> {
    let mut command = NullStdinCommand::new(&spec.program, GateKind::Mutation)
        .current_dir(repo_root)
        .args(&spec.args);
    for (k, v) in &spec.envs {
        command = command.env(k, v);
    }
    let status =
        command.run_status(&format!("failed to spawn `{}`", spec.program.to_string_lossy()))?;
    if status.success() {
        return Ok(());
    }
    let mutants_out = isolated_dir.join("mutants.out");
    match status.code() {
        Some(2) => Err(format!(
            "dst-mutants found surviving mutants under `{DST_TEST_PACKAGE} --test {DST_TEST_TARGET}` ({status}); inspect `{}`",
            mutants_out.display()
        )),
        Some(3) => Err(format!(
            "dst-mutants hit per-mutant timeout under `{DST_TEST_PACKAGE} --test {DST_TEST_TARGET}` ({status}); inspect `{}` or raise `--timeout`",
            mutants_out.display()
        )),
        _ => Err(format!("`{}` exited with {status}", format_command_spec(spec))),
    }
}

#[cfg(test)]
#[expect(
    clippy::disallowed_methods,
    reason = "unit tests spawn local /bin/sh helper scripts to write executable fixtures"
)]
#[path = "../tests/unit/dst_mutants.rs"]
mod tests;

#[cfg(test)]
#[expect(
    clippy::disallowed_methods,
    reason = "property tests initialize disposable local git repositories"
)]
#[path = "../tests/property/dst_mutants.rs"]
mod proptests;
