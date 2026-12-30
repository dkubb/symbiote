//! Subprocess runner and workspace Cargo / docs / deny / RTI command drivers.

use std::env;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use crate::coverage;
use crate::domain::GateKind;

type StatusRunner<'a> =
    &'a mut dyn FnMut(&Path, GateKind, &str, &[&str], &[(&str, String)]) -> Result<(), String>;

const DEFAULT_POLL_INTERVAL: Duration = Duration::from_millis(10);

trait ChildProcess {
    fn try_wait(&mut self) -> io::Result<Option<ExitStatus>>;
    fn kill_and_reap(&mut self);
}

impl ChildProcess for Child {
    fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        Self::try_wait(self)
    }

    fn kill_and_reap(&mut self) {
        drop(self.kill());
        drop(self.wait());
    }
}

fn format_timeout(timeout: Duration) -> String {
    if timeout.subsec_nanos() == 0 {
        format!("{}s", timeout.as_secs())
    } else {
        format!("{}ms", timeout.as_millis())
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "centralized xtask subprocess timeout waiter uses wall-clock Instant and short poll sleep"
)]
fn wait_child_with_timeout_inner(
    child: &mut dyn ChildProcess,
    program_label: &str,
    timeout: Duration,
    poll_interval: Duration,
) -> Result<ExitStatus, String> {
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status),
            Ok(None) => {
                let now = Instant::now();
                if now >= deadline {
                    child.kill_and_reap();
                    return Err(format!(
                        "`{program_label}` did not end within {} and was terminated",
                        format_timeout(timeout)
                    ));
                }
                let remaining = deadline.saturating_duration_since(now);
                thread::sleep(remaining.min(poll_interval));
            }
            Err(err) => {
                child.kill_and_reap();
                return Err(format!("failed while waiting for `{program_label}`: {err}"));
            }
        }
    }
}

fn drain_optional_pipe<R: Read + Send + 'static>(pipe: Option<R>) -> thread::JoinHandle<Vec<u8>> {
    thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut reader) = pipe {
            drop(reader.read_to_end(&mut buf));
        }
        buf
    })
}

fn join_or_empty(result: thread::Result<Vec<u8>>) -> Vec<u8> {
    result.unwrap_or_default()
}

/// Centralized subprocess builder that unconditionally gives no input
/// (`Stdio::null()`) and enforces a bounded [`GateKind`] wall-clock timeout.
pub(crate) struct NullStdinCommand {
    program: OsString,
    args: Vec<OsString>,
    cwd: Option<PathBuf>,
    envs: Vec<(OsString, Option<OsString>)>,
    gate: GateKind,
    suppress_stdio: bool,
}

impl NullStdinCommand {
    /// Start a new subprocess command bound to `gate`'s timeout policy.
    #[must_use]
    pub(crate) fn new(program: impl AsRef<OsStr>, gate: GateKind) -> Self {
        Self {
            program: program.as_ref().to_os_string(),
            args: Vec::new(),
            cwd: None,
            envs: Vec::new(),
            gate,
            suppress_stdio: false,
        }
    }

    /// Set the working directory for the subprocess.
    #[must_use]
    pub(crate) fn current_dir(mut self, dir: &Path) -> Self {
        self.cwd = Some(dir.to_path_buf());
        self
    }

    /// Append a single command-line argument.
    #[must_use]
    pub(crate) fn arg(mut self, arg: impl AsRef<OsStr>) -> Self {
        self.args.push(arg.as_ref().to_os_string());
        self
    }

    /// Append multiple command-line arguments.
    #[must_use]
    pub(crate) fn args<I, S>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        for arg in args {
            self.args.push(arg.as_ref().to_os_string());
        }
        self
    }

    /// Set an environment variable for the subprocess.
    #[must_use]
    pub(crate) fn env(mut self, key: impl AsRef<OsStr>, value: impl AsRef<OsStr>) -> Self {
        self.envs.push((key.as_ref().to_os_string(), Some(value.as_ref().to_os_string())));
        self
    }

    /// Remove a variable inherited from the caller for this child only.
    #[must_use]
    pub(crate) fn env_remove(mut self, key: &str) -> Self {
        self.envs.push((key.into(), None));
        self
    }

    /// Redirect stdout and stderr to [`Stdio::null`] instead of inheriting them.
    #[must_use]
    pub(crate) fn suppress_stdio(mut self) -> Self {
        self.suppress_stdio = true;
        self
    }

    #[must_use]
    fn display_label(&self) -> String {
        let program = self.program.to_string_lossy();
        if self.args.is_empty() {
            program.into_owned()
        } else {
            let args: Vec<String> =
                self.args.iter().map(|arg| arg.to_string_lossy().into_owned()).collect();
            format!("{program} {}", args.join(" "))
        }
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "centralized xtask subprocess boundary forcing Stdio::null() stdin and bounded timeouts"
    )]
    fn build_command(&self) -> Command {
        let mut command = Command::new(&self.program);
        command.args(&self.args).stdin(Stdio::null());
        if let Some(dir) = &self.cwd {
            command.current_dir(dir);
        }
        // Git hooks can export repository paths that override the child's working directory.
        // Clear those paths before applying any explicit environment overrides.
        for key in [
            "GIT_ALTERNATE_OBJECT_DIRECTORIES",
            "GIT_COMMON_DIR",
            "GIT_CONFIG",
            "GIT_DIR",
            "GIT_GRAFT_FILE",
            "GIT_IMPLICIT_WORK_TREE",
            "GIT_INDEX_FILE",
            "GIT_OBJECT_DIRECTORY",
            "GIT_QUARANTINE_PATH",
            "GIT_REFERENCE_BACKEND",
            "GIT_SHALLOW_FILE",
            "GIT_WORK_TREE",
        ] {
            command.env_remove(key);
        }
        for (key, value) in &self.envs {
            if let Some(value) = value {
                command.env(key, value);
            } else {
                command.env_remove(key);
            }
        }
        command
    }

    /// Spawn the command with `Stdio::null()` stdin, wait up to `gate.timeout()`,
    /// and return its [`ExitStatus`].
    pub(crate) fn run_status(self, spawn_context: &str) -> Result<ExitStatus, String> {
        let timeout = self.gate.timeout().as_duration();
        self.run_status_with_timeout(spawn_context, timeout)
    }

    /// Spawn the command with `Stdio::null()` stdin, wait up to `timeout`,
    /// killing and reaping the child if it exceeds `timeout`.
    pub(crate) fn run_status_with_timeout(
        self,
        spawn_context: &str,
        timeout: Duration,
    ) -> Result<ExitStatus, String> {
        let label = self.display_label();
        let mut command = self.build_command();
        if self.suppress_stdio {
            command.stdout(Stdio::null()).stderr(Stdio::null());
        }
        let mut child = command.spawn().map_err(|err| format!("{spawn_context}: {err}"))?;
        wait_child_with_timeout_inner(&mut child, &label, timeout, DEFAULT_POLL_INTERVAL)
    }

    /// Spawn the command with `Stdio::null()` stdin and piped stdout/stderr,
    /// wait up to `gate.timeout()`, and return its captured [`Output`].
    pub(crate) fn run_output(self, spawn_context: &str) -> Result<Output, String> {
        let timeout = self.gate.timeout().as_duration();
        self.run_output_with_timeout(spawn_context, timeout)
    }

    /// Spawn the command with `Stdio::null()` stdin and piped stdout/stderr,
    /// wait up to `timeout`, killing and reaping the child if it exceeds `timeout`.
    pub(crate) fn run_output_with_timeout(
        self,
        spawn_context: &str,
        timeout: Duration,
    ) -> Result<Output, String> {
        let label = self.display_label();
        let mut command = self.build_command();
        command.stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = command.spawn().map_err(|err| format!("{spawn_context}: {err}"))?;
        let stdout_handle = drain_optional_pipe(child.stdout.take());
        let stderr_handle = drain_optional_pipe(child.stderr.take());
        let status =
            wait_child_with_timeout_inner(&mut child, &label, timeout, DEFAULT_POLL_INTERVAL)?;
        let stdout = join_or_empty(stdout_handle.join());
        let stderr = join_or_empty(stderr_handle.join());
        Ok(Output { status, stdout, stderr })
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

pub(crate) fn rti_env_vars_with(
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

pub(crate) fn rti_env_vars(repo_root: &Path) -> Vec<(&'static str, String)> {
    let toolchain_override = env::var("RTI_COVERAGE_TOOLCHAIN").ok();
    let mutants_bin = resolve_rti_mutants_bin(repo_root, env::var("RTI_MUTANTS").ok());
    rti_env_vars_with(toolchain_override, mutants_bin)
}

pub(crate) fn rti_bin() -> String {
    env::var("RTI_BIN").unwrap_or_else(|_| "rti".to_owned())
}

pub(crate) fn run_rti(
    repo_root: &Path,
    all_functions: bool,
    extra_args: &[String],
) -> Result<(), String> {
    let rti_bin = rti_bin();
    let envs = rti_env_vars(repo_root);
    run_rti_with(repo_root, all_functions, extra_args, &rti_bin, &envs, &mut run_status)
}

fn run_rti_with(
    repo_root: &Path,
    all_functions: bool,
    extra_args: &[String],
    rti_bin: &str,
    envs: &[(&str, String)],
    runner: StatusRunner<'_>,
) -> Result<(), String> {
    let extra: Vec<_> = extra_args.iter().map(String::as_str).collect();
    let args = rti_args(all_functions, &extra);
    runner(repo_root, GateKind::Mutation, rti_bin, &args, envs)
}

pub(crate) fn rti_args<'a>(all_functions: bool, extra: &[&'a str]) -> Vec<&'a str> {
    let mut args = Vec::new();
    if !extra.contains(&"--fast") {
        args.extend(["--coverage", "--mutate"]);
    }
    if all_functions {
        args.push("--all-functions");
    }
    args.extend_from_slice(extra);
    args
}

pub(crate) fn run_status(
    repo_root: &Path,
    gate: GateKind,
    program: &str,
    args: &[&str],
    envs: &[(&str, String)],
) -> Result<(), String> {
    run_status_with_timeout(repo_root, program, args, envs, gate.timeout().as_duration())
}

pub(crate) fn run_status_with_timeout(
    repo_root: &Path,
    program: &str,
    args: &[&str],
    envs: &[(&str, String)],
    timeout: Duration,
) -> Result<(), String> {
    let mut command =
        NullStdinCommand::new(program, GateKind::LocalHelper).current_dir(repo_root).args(args);
    for (k, v) in envs {
        command = command.env(k, v);
    }
    let status =
        command.run_status_with_timeout(&format!("failed to spawn `{program}`"), timeout)?;
    if !status.success() {
        return Err(format!("`{program} {}` exited with {status}", args.join(" ")));
    }
    Ok(())
}

pub(crate) const UNIFIED_CHECK_FEATURES: &[&str] = &["proptest", "serde", "schemars", "routing"];
pub(crate) const ISOLATED_LIB_CHECK_FEATURES: &[&str] = &["serde", "schemars", "routing"];

pub(crate) fn run_check(repo_root: &Path) -> Result<(), String> {
    run_check_with(repo_root, &mut run_status)
}

fn run_check_with(repo_root: &Path, runner: StatusRunner<'_>) -> Result<(), String> {
    runner(repo_root, GateKind::Check, "cargo", &["check", "--workspace", "--all-targets"], &[])?;
    let unified_features = discover_unified_check_features(repo_root)?;
    if !unified_features.is_empty() {
        let joined = unified_features.join(",");
        runner(
            repo_root,
            GateKind::Check,
            "cargo",
            &["check", "--workspace", "--all-targets", "--features", &joined],
            &[],
        )?;
    }
    run_isolated_check_with(repo_root, runner)?;
    runner(
        repo_root,
        GateKind::Check,
        "cargo",
        &["check", "--manifest-path", "xtask/Cargo.toml", "--all-targets"],
        &[],
    )
}

/// Type-check each library with one optional feature at a time.
///
/// `cargo xtask ci` runs only this part of `check`: `lint` already type-checks
/// the default, unified, and `xtask` builds, and Clippy cannot reuse the
/// workspace artifacts that `cargo check` produces.
pub(crate) fn run_isolated_check(repo_root: &Path) -> Result<(), String> {
    run_isolated_check_with(repo_root, &mut run_status)
}

fn run_isolated_check_with(repo_root: &Path, runner: StatusRunner<'_>) -> Result<(), String> {
    for (package, feature) in discover_isolated_lib_feature_checks(repo_root)? {
        runner(
            repo_root,
            GateKind::Check,
            "cargo",
            &["check", "-p", &package, "--lib", "--no-default-features", "--features", feature],
            &[],
        )?;
    }
    Ok(())
}

pub(crate) fn discover_package_dirs(repo_root: &Path) -> Result<Vec<PathBuf>, String> {
    let mut dirs = Vec::new();
    for root in ["crates", "apps"] {
        let dir = repo_root.join(root);
        if !dir.is_dir() {
            continue;
        }
        for entry in crate::read_dir_entries(&dir)? {
            dirs.push(entry.path());
        }
    }
    Ok(dirs)
}

fn read_manifest_file(manifest_path: &Path) -> Result<String, String> {
    fs::read_to_string(manifest_path)
        .map_err(|err| format!("failed to read `{}`: {err}", manifest_path.display()))
}

pub(crate) fn discover_isolated_lib_feature_checks(
    repo_root: &Path,
) -> Result<Vec<(String, &'static str)>, String> {
    let mut checks = Vec::new();
    for pkg_dir in discover_package_dirs(repo_root)? {
        let manifest_path = pkg_dir.join("Cargo.toml");
        if !manifest_path.is_file() || !pkg_dir.join("src/lib.rs").is_file() {
            continue;
        }
        let content = read_manifest_file(&manifest_path)?;
        checks.extend(collect_isolated_manifest_features(&content, ISOLATED_LIB_CHECK_FEATURES)?);
    }
    checks.sort();
    Ok(checks)
}

pub(crate) fn discover_isolated_schemars_test_packages(
    repo_root: &Path,
) -> Result<Vec<String>, String> {
    let mut packages = Vec::new();
    for pkg_dir in discover_package_dirs(repo_root)? {
        let manifest_path = pkg_dir.join("Cargo.toml");
        let has_schema_tests = pkg_dir.join("tests/integration/schema_tests.rs").is_file()
            || pkg_dir.join("tests/schema_tests.rs").is_file();
        if !manifest_path.is_file() || !has_schema_tests {
            continue;
        }
        let content = read_manifest_file(&manifest_path)?;
        let table = parse_manifest_table(&content)
            .map_err(|err| format!("failed to parse `{}`: {err}", manifest_path.display()))?;
        if table_has_feature(&table, "schemars") {
            let name = table_package_name(&table)
                .ok_or_else(|| format!("missing package name in `{}`", manifest_path.display()))?;
            packages.push(name);
        }
    }
    packages.sort();
    Ok(packages)
}

pub(crate) fn collect_isolated_manifest_features(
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

pub(crate) fn discover_unified_check_features(repo_root: &Path) -> Result<Vec<String>, String> {
    let mut flags = Vec::new();
    for pkg_dir in discover_package_dirs(repo_root)? {
        let manifest_path = pkg_dir.join("Cargo.toml");
        if !manifest_path.is_file() {
            continue;
        }
        let content = read_manifest_file(&manifest_path)?;
        flags.extend(collect_manifest_feature_flags(&content, UNIFIED_CHECK_FEATURES)?);
    }
    flags.sort();
    Ok(flags)
}

pub(crate) fn collect_manifest_feature_flags(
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

pub(crate) fn run_fmt_check(repo_root: &Path) -> Result<(), String> {
    run_fmt_check_with(repo_root, &mut run_status)
}

fn run_fmt_check_with(repo_root: &Path, runner: StatusRunner<'_>) -> Result<(), String> {
    runner(repo_root, GateKind::FmtCheck, "cargo", &["fmt", "--all", "--", "--check"], &[])?;
    runner(
        repo_root,
        GateKind::FmtCheck,
        "cargo",
        &["fmt", "--manifest-path", "xtask/Cargo.toml", "--", "--check"],
        &[],
    )
}

pub(crate) fn plan_lint_invocations(unified_features: &[String]) -> Vec<Vec<String>> {
    let mut commands = vec![vec![
        "clippy".to_owned(),
        "--workspace".to_owned(),
        "--all-targets".to_owned(),
        "--".to_owned(),
        "-D".to_owned(),
        "warnings".to_owned(),
    ]];
    if !unified_features.is_empty() {
        let joined = unified_features.join(",");
        commands.push(vec![
            "clippy".to_owned(),
            "--workspace".to_owned(),
            "--all-targets".to_owned(),
            "--features".to_owned(),
            joined,
            "--".to_owned(),
            "-D".to_owned(),
            "warnings".to_owned(),
        ]);
    }
    commands.push(vec![
        "clippy".to_owned(),
        "--manifest-path".to_owned(),
        "xtask/Cargo.toml".to_owned(),
        "--all-targets".to_owned(),
        "--".to_owned(),
        "-D".to_owned(),
        "warnings".to_owned(),
    ]);
    commands
}

pub(crate) fn run_lint(repo_root: &Path) -> Result<(), String> {
    run_lint_with(repo_root, &mut run_status)
}

fn run_lint_with(repo_root: &Path, runner: StatusRunner<'_>) -> Result<(), String> {
    let unified_features = discover_unified_check_features(repo_root)?;
    for args in plan_lint_invocations(&unified_features) {
        let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
        runner(repo_root, GateKind::Lint, "cargo", &arg_refs, &[])?;
    }
    Ok(())
}

fn has_library_crates(repo_root: &Path) -> bool {
    let crates_dir = repo_root.join("crates");
    fs::read_dir(&crates_dir).is_ok_and(|entries| {
        entries.flatten().any(|entry| entry.path().join("src/lib.rs").is_file())
    })
}

/// Plan the test commands with one workspace test pass and one doctest pass.
///
/// The unified features are added to the default ones, and no code or test
/// depends on one being off, so the unified pass contains every default-feature
/// test. `lint` still type-checks the default-feature build, and `coverage` still
/// runs its tests except doctests. Schema tests also run with only `schemars`.
pub(crate) fn plan_test_invocations(
    unified_features: &[String],
    isolated_schemars_packages: &[String],
    has_libs: bool,
) -> Vec<Vec<String>> {
    let feature_args = if unified_features.is_empty() {
        Vec::new()
    } else {
        vec!["--features".to_owned(), unified_features.join(",")]
    };
    let mut workspace_tests = vec![
        "nextest".to_owned(),
        "run".to_owned(),
        "--workspace".to_owned(),
        "--all-targets".to_owned(),
    ];
    workspace_tests.extend(feature_args.iter().cloned());
    let mut commands = vec![workspace_tests];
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
        let mut doctests = vec!["test".to_owned(), "--workspace".to_owned(), "--doc".to_owned()];
        doctests.extend(feature_args);
        commands.push(doctests);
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

pub(crate) fn run_test(repo_root: &Path) -> Result<(), String> {
    run_test_with(repo_root, &mut run_status)
}

fn run_test_with(repo_root: &Path, runner: StatusRunner<'_>) -> Result<(), String> {
    let isolated_schemars = discover_isolated_schemars_test_packages(repo_root)?;
    let unified_features = discover_unified_check_features(repo_root)?;
    let has_libs = has_library_crates(repo_root);
    for args in plan_test_invocations(&unified_features, &isolated_schemars, has_libs) {
        let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
        runner(repo_root, GateKind::Test, "cargo", &arg_refs, &[])?;
    }
    Ok(())
}

pub(crate) fn run_docs(repo_root: &Path) -> Result<(), String> {
    run_status(repo_root, GateKind::Docs, "mado", &["check", "."], &[])
}

pub(crate) fn run_doc_build(repo_root: &Path) -> Result<(), String> {
    run_status(
        repo_root,
        GateKind::DocBuild,
        "cargo",
        &["doc", "--no-deps", "--workspace"],
        &[("RUSTDOCFLAGS", "-D warnings".to_owned())],
    )
}

const DENY_INVOCATIONS: &[&[&str]] = &[
    &["deny", "check"],
    &["deny", "--manifest-path", "xtask/Cargo.toml", "--config", ".cargo/deny.toml", "check"],
];

pub(crate) fn run_deny(repo_root: &Path) -> Result<(), String> {
    run_deny_with_dyn(repo_root, &mut run_status)
}

#[cfg(test)]
pub(crate) fn run_deny_with<F>(repo_root: &Path, mut runner: F) -> Result<(), String>
where
    F: FnMut(&Path, GateKind, &str, &[&str], &[(&str, String)]) -> Result<(), String>,
{
    run_deny_with_dyn(repo_root, &mut runner)
}

fn run_deny_with_dyn(repo_root: &Path, runner: StatusRunner<'_>) -> Result<(), String> {
    for args in DENY_INVOCATIONS {
        runner(repo_root, GateKind::Deny, "cargo", args, &[])?;
    }
    Ok(())
}

pub(crate) fn parse_manifest_table(cargo_toml: &str) -> Result<toml::Table, String> {
    toml::from_str(cargo_toml).map_err(|err| format!("invalid Cargo.toml: {err}"))
}

pub(crate) fn table_package_name(table: &toml::Table) -> Option<String> {
    table
        .get("package")
        .and_then(toml::Value::as_table)
        .and_then(|pkg| pkg.get("name"))
        .and_then(toml::Value::as_str)
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
}

pub(crate) fn table_has_feature(table: &toml::Table, feature_name: &str) -> bool {
    table
        .get("features")
        .and_then(toml::Value::as_table)
        .is_some_and(|features| features.contains_key(feature_name))
}

pub(crate) fn table_has_verus_verify(table: &toml::Table) -> bool {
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

#[cfg(test)]
pub(crate) fn has_manifest_feature(cargo_toml: &str, feature_name: &str) -> bool {
    parse_manifest_table(cargo_toml).is_ok_and(|table| table_has_feature(&table, feature_name))
}

#[cfg(test)]
pub(crate) fn parse_package_name(cargo_toml: &str) -> Option<String> {
    parse_manifest_table(cargo_toml).ok().and_then(|table| table_package_name(&table))
}

#[cfg(test)]
#[path = "../tests/unit/runner.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/runner.rs"]
mod proptests;
