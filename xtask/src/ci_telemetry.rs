//! Structured CI step-timing, `JUnit` XML, and coverage-summary telemetry exporter.
//!
//! Opt-in via [`CI_TELEMETRY_DIR_ENV`] (`SYMBIOTE_CI_TELEMETRY_DIR`). When unset
//! or empty, commands perform zero telemetry I/O so local developer workflows
//! remain untouched. When enabled (for example in `.github/workflows/ci.yml`),
//! `cargo xtask ci`, `cargo xtask coverage`, and `cargo xtask deny` record
//! per-step and per-crate durations, archive per-invocation nextest `JUnit` XML
//! and coverage JSON summaries before subsequent runs overwrite them, and
//! atomically emit a versioned `ci-step-timings.json` (`format_version: 1`)
//! even when a gate step fails.

use std::collections::BTreeSet;
use std::env;
use std::ffi::OsStr;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::{Map, Value};

use crate::domain::GateKind;
use crate::runner::NullStdinCommand;

/// Environment variable activating structured CI telemetry export into a directory.
pub(crate) const CI_TELEMETRY_DIR_ENV: &str = "SYMBIOTE_CI_TELEMETRY_DIR";

/// Schema version for `ci-step-timings.json`.
pub(crate) const CI_STEP_TIMINGS_FORMAT_VERSION: u32 = 1;

/// Filename written inside `SYMBIOTE_CI_TELEMETRY_DIR`.
pub(crate) const CI_STEP_TIMINGS_FILE_NAME: &str = "ci-step-timings.json";

/// Maximum UTF-8 byte length stored for a failed step's inline error summary.
const MAX_ERROR_SUMMARY_BYTES: usize = 512;

/// Outcome of a recorded CI command or step.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum CiStepOutcome {
    /// Step or command succeeded.
    Passed,
    /// Step or command returned an error.
    Failed,
}

impl CiStepOutcome {
    #[must_use]
    const fn as_str(self) -> &'static str {
        match self {
            Self::Passed => "passed",
            Self::Failed => "failed",
        }
    }
}

/// Optional CI workflow/job metadata captured from standard GitHub Actions variables.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub(crate) struct WorkflowMetadata {
    /// Repository slug (`GITHUB_REPOSITORY`, e.g. `dkubb/symbiote`).
    pub(crate) repository: Option<String>,
    /// Workflow name (`GITHUB_WORKFLOW`).
    pub(crate) workflow: Option<String>,
    /// Job identifier (`GITHUB_JOB`).
    pub(crate) job: Option<String>,
    /// Workflow run identifier (`GITHUB_RUN_ID`).
    pub(crate) run_id: Option<String>,
    /// Workflow run attempt (`GITHUB_RUN_ATTEMPT`).
    pub(crate) run_attempt: Option<String>,
    /// Branch or tag short name (`GITHUB_REF_NAME`).
    pub(crate) ref_name: Option<String>,
    /// Trigger event name (`GITHUB_EVENT_NAME`).
    pub(crate) event_name: Option<String>,
    /// Runner operating system (`RUNNER_OS`).
    pub(crate) runner_os: Option<String>,
    /// Runner CPU architecture (`RUNNER_ARCH`).
    pub(crate) runner_arch: Option<String>,
}

fn insert_optional_string(map: &mut Map<String, Value>, key: &str, value: Option<&str>) {
    if let Some(val) = value {
        map.insert(key.to_owned(), Value::String(val.to_owned()));
    }
}

impl WorkflowMetadata {
    /// Collect GitHub Actions metadata from the current process environment.
    #[must_use]
    pub(crate) fn from_env() -> Self {
        Self::from_lookup(|key| env::var(key).ok())
    }

    /// Collect GitHub Actions metadata from an injected lookup function.
    #[must_use]
    pub(crate) fn from_lookup<F>(mut lookup: F) -> Self
    where
        F: FnMut(&str) -> Option<String>,
    {
        let mut get = |key: &str| non_empty_trimmed(lookup(key));
        Self {
            repository: get("GITHUB_REPOSITORY"),
            workflow: get("GITHUB_WORKFLOW"),
            job: get("GITHUB_JOB"),
            run_id: get("GITHUB_RUN_ID"),
            run_attempt: get("GITHUB_RUN_ATTEMPT"),
            ref_name: get("GITHUB_REF_NAME"),
            event_name: get("GITHUB_EVENT_NAME"),
            runner_os: get("RUNNER_OS"),
            runner_arch: get("RUNNER_ARCH"),
        }
    }

    #[must_use]
    fn to_json_value(&self) -> Value {
        let mut map = Map::new();
        insert_optional_string(&mut map, "repository", self.repository.as_deref());
        insert_optional_string(&mut map, "workflow", self.workflow.as_deref());
        insert_optional_string(&mut map, "job", self.job.as_deref());
        insert_optional_string(&mut map, "run_id", self.run_id.as_deref());
        insert_optional_string(&mut map, "run_attempt", self.run_attempt.as_deref());
        insert_optional_string(&mut map, "ref_name", self.ref_name.as_deref());
        insert_optional_string(&mut map, "event_name", self.event_name.as_deref());
        insert_optional_string(&mut map, "runner_os", self.runner_os.as_deref());
        insert_optional_string(&mut map, "runner_arch", self.runner_arch.as_deref());
        Value::Object(map)
    }
}

/// Duration and outcome of one top-level CI step or per-crate/per-suite substep.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub(crate) struct CiStepTiming {
    /// Stable step identifier (for example `verus` or `verus:symbiote-kernel:verus`).
    pub(crate) name: String,
    /// Enclosing top-level step name when this entry is a substep.
    pub(crate) parent: Option<String>,
    /// Target crate name when this entry measures a single crate.
    pub(crate) crate_name: Option<String>,
    /// Wall-clock duration in milliseconds.
    pub(crate) duration_ms: u64,
    /// Step outcome (`passed` or `failed`).
    pub(crate) outcome: CiStepOutcome,
    /// Concise error summary when `outcome == CiStepOutcome::Failed`.
    pub(crate) error: Option<String>,
}

impl CiStepTiming {
    #[must_use]
    fn to_json_value(&self) -> Value {
        let mut map = Map::new();
        map.insert("name".to_owned(), Value::String(self.name.clone()));
        insert_optional_string(&mut map, "parent", self.parent.as_deref());
        insert_optional_string(&mut map, "crate_name", self.crate_name.as_deref());
        map.insert("duration_ms".to_owned(), Value::from(self.duration_ms));
        map.insert("outcome".to_owned(), Value::String(self.outcome.as_str().to_owned()));
        insert_optional_string(&mut map, "error", self.error.as_deref());
        Value::Object(map)
    }
}

/// Versioned root JSON document written to `ci-step-timings.json`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub(crate) struct CiStepTimingsReport {
    /// Schema version (`1`).
    pub(crate) format_version: u32,
    /// `cargo xtask` command name (`ci`, `coverage`, or `deny`).
    pub(crate) command: String,
    /// Full 40-character hexadecimal `HEAD` commit SHA.
    pub(crate) commit_sha: String,
    /// Full 40-character hexadecimal `HEAD^{tree}` object hash.
    pub(crate) tree_hash: String,
    /// CI workflow and runner metadata.
    pub(crate) workflow: WorkflowMetadata,
    /// Overall command outcome (`passed` or `failed`).
    pub(crate) outcome: CiStepOutcome,
    /// Exit code (`0` for `passed`, `1` for `failed`).
    pub(crate) exit_code: u8,
    /// Total wall-clock duration of the command in milliseconds.
    pub(crate) total_duration_ms: u64,
    /// Ordered step and per-crate/per-suite timing entries.
    pub(crate) steps: Vec<CiStepTiming>,
    /// Relative paths of auxiliary files archived alongside this report.
    #[serde(default)]
    pub(crate) artifacts: Vec<String>,
}

impl CiStepTimingsReport {
    #[must_use]
    fn to_json_value(&self) -> Value {
        let mut map = Map::new();
        map.insert("format_version".to_owned(), Value::from(self.format_version));
        map.insert("command".to_owned(), Value::String(self.command.clone()));
        map.insert("commit_sha".to_owned(), Value::String(self.commit_sha.clone()));
        map.insert("tree_hash".to_owned(), Value::String(self.tree_hash.clone()));
        map.insert("workflow".to_owned(), self.workflow.to_json_value());
        map.insert("outcome".to_owned(), Value::String(self.outcome.as_str().to_owned()));
        map.insert("exit_code".to_owned(), Value::from(self.exit_code));
        map.insert("total_duration_ms".to_owned(), Value::from(self.total_duration_ms));
        map.insert(
            "steps".to_owned(),
            Value::Array(self.steps.iter().map(CiStepTiming::to_json_value).collect()),
        );
        if !self.artifacts.is_empty() {
            map.insert(
                "artifacts".to_owned(),
                Value::Array(self.artifacts.iter().cloned().map(Value::String).collect()),
            );
        }
        Value::Object(map)
    }

    /// Render the report as canonical pretty-printed JSON with a trailing newline.
    #[must_use]
    pub(crate) fn to_pretty_json(&self) -> String {
        format!("{:#}\n", self.to_json_value())
    }
}

/// In-memory and opt-in disk recorder for CI step timings and archived artifacts.
pub(crate) struct CiTelemetryRecorder {
    output_dir: Option<PathBuf>,
    command: String,
    commit_sha: String,
    tree_hash: String,
    workflow: WorkflowMetadata,
    started_at: Instant,
    steps: Vec<CiStepTiming>,
    artifacts: BTreeSet<String>,
}

#[expect(
    clippy::disallowed_methods,
    reason = "CI telemetry recorder measures wall-clock step durations with monotonic Instant::now"
)]
fn now_instant() -> Instant {
    Instant::now()
}

fn non_empty_trimmed(raw: Option<String>) -> Option<String> {
    raw.and_then(|value| {
        let trimmed = value.trim();
        if trimmed.is_empty() { None } else { Some(trimmed.to_owned()) }
    })
}

/// Parse an optional raw environment value into an enabled telemetry directory path.
#[must_use]
pub(crate) fn parse_telemetry_dir(raw: Option<&OsStr>) -> Option<PathBuf> {
    raw.filter(|value| !value.to_string_lossy().trim().is_empty()).map(PathBuf::from)
}

/// Read [`CI_TELEMETRY_DIR_ENV`] from the current process environment.
#[must_use]
pub(crate) fn telemetry_dir_from_env() -> Option<PathBuf> {
    parse_telemetry_dir(env::var_os(CI_TELEMETRY_DIR_ENV).as_deref())
}

fn is_valid_git_oid(value: &str) -> bool {
    (value.len() == 40 || value.len() == 64) && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// Parse the two-line stdout of `git rev-parse HEAD HEAD^{tree}`.
pub(crate) fn parse_git_identities(stdout: &[u8]) -> Result<(String, String), String> {
    let text = String::from_utf8(stdout.to_vec())
        .map_err(|err| format!("`git rev-parse HEAD HEAD^{{tree}}` emitted non-UTF-8: {err}"))?;
    let mut lines = text.lines().map(str::trim).filter(|line| !line.is_empty());
    let commit_sha = lines
        .next()
        .ok_or_else(|| "`git rev-parse HEAD HEAD^{tree}` returned empty output".to_owned())?;
    let tree_hash = lines
        .next()
        .ok_or_else(|| "`git rev-parse HEAD HEAD^{tree}` omitted tree hash".to_owned())?;
    if lines.next().is_some() {
        return Err("`git rev-parse HEAD HEAD^{tree}` returned unexpected extra lines".to_owned());
    }
    if !is_valid_git_oid(commit_sha) || !is_valid_git_oid(tree_hash) {
        return Err(format!(
            "`git rev-parse HEAD HEAD^{{tree}}` returned invalid object IDs (`{commit_sha}`, `{tree_hash}`)"
        ));
    }
    Ok((commit_sha.to_owned(), tree_hash.to_owned()))
}

/// Resolve `(commit_sha, tree_hash)` atomically via a single `git rev-parse` call.
pub(crate) fn resolve_git_identities(repo_root: &Path) -> Result<(String, String), String> {
    let output = NullStdinCommand::new("git", GateKind::LocalHelper)
        .current_dir(repo_root)
        .args(["rev-parse", "HEAD", "HEAD^{tree}"])
        .run_output("failed to spawn `git rev-parse` for CI telemetry")?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "`git rev-parse HEAD HEAD^{{tree}}` exited with {}: {}",
            output.status,
            stderr.trim()
        ));
    }
    parse_git_identities(&output.stdout)
}

/// Convert a [`Duration`] to milliseconds, saturating at `u64::MAX`.
#[must_use]
pub(crate) fn duration_to_ms(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

/// Trim and bound an error string to [`MAX_ERROR_SUMMARY_BYTES`] on a UTF-8 boundary.
#[must_use]
pub(crate) fn summarize_error(err: &str) -> String {
    let trimmed = err.trim();
    if trimmed.len() <= MAX_ERROR_SUMMARY_BYTES {
        return trimmed.to_owned();
    }
    let prefix = &trimmed[..trimmed.floor_char_boundary(MAX_ERROR_SUMMARY_BYTES)];
    format!("{prefix}...")
}

/// Sanitize a step/crate slug into a safe ASCII filename stem for archived telemetry files.
#[must_use]
pub(crate) fn sanitize_artifact_slug(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for byte in raw.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_') {
            out.push(char::from(byte));
        } else {
            out.push('-');
        }
    }
    out
}

/// Return the effective nextest profile name, defaulting to `"default"`.
///
/// Rejects empty values and values containing path separators or `..` so
/// [`nextest_junit_path`] can never escape `<manifest_root>/target/nextest/`.
#[must_use]
pub(crate) fn effective_nextest_profile(nextest_profile: Option<&OsStr>) -> &str {
    nextest_profile
        .and_then(OsStr::to_str)
        .map(str::trim)
        .filter(|value| {
            !value.is_empty()
                && !value.contains('/')
                && !value.contains('\\')
                && *value != "."
                && *value != ".."
        })
        .unwrap_or("default")
}

/// Return `true` when the active nextest profile configures `[profile.<name>.junit]`.
#[must_use]
pub(crate) fn is_junit_enabled_profile(nextest_profile: Option<&OsStr>) -> bool {
    effective_nextest_profile(nextest_profile) == "ci"
}

/// Resolve the path where `cargo-nextest` writes `junit.xml` for a given manifest root
/// and profile.
///
/// `cargo-nextest` stores `junit.xml` under `<manifest_root>/target/nextest/<profile>/`
/// regardless of `CARGO_TARGET_DIR` or `CARGO_LLVM_COV_TARGET_DIR`.
#[must_use]
pub(crate) fn nextest_junit_path(
    repo_root: &Path,
    xtask: bool,
    nextest_profile: Option<&OsStr>,
) -> PathBuf {
    let profile = effective_nextest_profile(nextest_profile);
    let base_target = if xtask { repo_root.join("xtask/target") } else { repo_root.join("target") };
    base_target.join("nextest").join(profile).join("junit.xml")
}

/// Preserve a primary gate failure while failing closed on telemetry errors after a pass.
pub(crate) fn combine_primary_and_telemetry(
    primary: Result<(), String>,
    telemetry: Result<(), String>,
) -> Result<(), String> {
    match (primary, telemetry) {
        (Err(primary_err), Ok(())) => Err(primary_err),
        (Err(primary_err), Err(telemetry_err)) => {
            eprintln!("warning: CI telemetry error after gate failure: {telemetry_err}");
            Err(primary_err)
        }
        (Ok(()), telemetry_res) => telemetry_res,
    }
}

fn write_atomic_file(dir: &Path, file_name: &str, bytes: &[u8]) -> Result<(), String> {
    fs::create_dir_all(dir).map_err(|err| {
        format!("failed to create CI telemetry directory `{}`: {err}", dir.display())
    })?;
    let dest = dir.join(file_name);
    let tmp_path = dir.join(format!("{file_name}.tmp.{}", std::process::id()));
    fs::write(&tmp_path, bytes).map_err(|err| {
        drop(fs::remove_file(&tmp_path));
        format!("failed to write temporary CI telemetry file `{}`: {err}", tmp_path.display())
    })?;
    fs::rename(&tmp_path, &dest).map_err(|err| {
        drop(fs::remove_file(&tmp_path));
        format!(
            "failed to rename temporary CI telemetry file `{}` to `{}`: {err}",
            tmp_path.display(),
            dest.display()
        )
    })
}

fn remove_if_exists_file(path: &Path) -> Result<(), String> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => {
            Err(format!("failed to clean stale CI telemetry file `{}`: {err}", path.display()))
        }
    }
}

fn is_owned_artifact_rel_path(rel: &str) -> bool {
    let Some((dir, file)) = rel.split_once('/') else {
        return false;
    };
    matches!(dir, "junit" | "coverage")
        && !file.is_empty()
        && !file.contains('/')
        && !file.contains('\\')
        && file != "."
        && file != ".."
}

fn clean_previous_recorded_artifacts(dir: &Path) -> Result<(), String> {
    let report_path = dir.join(CI_STEP_TIMINGS_FILE_NAME);
    let raw = match fs::read_to_string(&report_path) {
        Ok(raw) => raw,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => {
            return Err(format!(
                "failed to read previous CI telemetry report `{}`: {err}",
                report_path.display()
            ));
        }
    };
    if let Ok(prev) = serde_json::from_str::<CiStepTimingsReport>(&raw) {
        for rel in prev.artifacts {
            if is_owned_artifact_rel_path(&rel) {
                remove_if_exists_file(&dir.join(&rel))?;
            }
        }
    }
    remove_if_exists_file(&report_path)
}

impl CiTelemetryRecorder {
    /// Create a disabled recorder that performs zero filesystem or git I/O.
    #[must_use]
    pub(crate) fn disabled() -> Self {
        Self {
            output_dir: None,
            command: String::new(),
            commit_sha: String::new(),
            tree_hash: String::new(),
            workflow: WorkflowMetadata::default(),
            started_at: now_instant(),
            steps: Vec::new(),
            artifacts: BTreeSet::new(),
        }
    }

    /// Create an enabled or disabled recorder depending on `telemetry_dir`.
    pub(crate) fn start(
        repo_root: &Path,
        command: &str,
        telemetry_dir: Option<&Path>,
    ) -> Result<Self, String> {
        Self::start_with(
            repo_root,
            command,
            telemetry_dir,
            resolve_git_identities,
            WorkflowMetadata::from_env,
        )
    }

    pub(crate) fn start_with(
        repo_root: &Path,
        command: &str,
        telemetry_dir: Option<&Path>,
        git_resolver: fn(&Path) -> Result<(String, String), String>,
        workflow_loader: fn() -> WorkflowMetadata,
    ) -> Result<Self, String> {
        let Some(dir) = telemetry_dir else {
            return Ok(Self::disabled());
        };
        let (commit_sha, tree_hash) = git_resolver(repo_root)?;
        fs::create_dir_all(dir).map_err(|err| {
            format!("failed to create CI telemetry directory `{}`: {err}", dir.display())
        })?;
        // Remove only artifacts recorded by an earlier `ci-step-timings.json`
        // so reusing a directory clears stale outputs without touching unrelated files.
        clean_previous_recorded_artifacts(dir)?;
        Ok(Self {
            output_dir: Some(dir.to_path_buf()),
            command: command.to_owned(),
            commit_sha,
            tree_hash,
            workflow: workflow_loader(),
            started_at: now_instant(),
            steps: Vec::new(),
            artifacts: BTreeSet::new(),
        })
    }

    /// Execute `action`, measuring its duration and recording its outcome in
    /// natural hierarchical order (enclosing step immediately before its substeps).
    pub(crate) fn record_step<T>(
        &mut self,
        name: impl Into<String>,
        parent: Option<&str>,
        crate_name: Option<&str>,
        action: impl FnOnce(&mut Self) -> Result<T, String>,
    ) -> Result<T, String> {
        let idx = self.steps.len();
        let started = now_instant();
        let result = action(self);
        let duration_ms = duration_to_ms(started.elapsed());
        let (outcome, error) = match &result {
            Ok(_) => (CiStepOutcome::Passed, None),
            Err(err) => (CiStepOutcome::Failed, Some(summarize_error(err))),
        };
        self.steps.insert(
            idx,
            CiStepTiming {
                name: name.into(),
                parent: parent.map(str::to_owned),
                crate_name: crate_name.map(str::to_owned),
                duration_ms,
                outcome,
                error,
            },
        );
        result
    }

    /// Remove any stale `junit.xml` at `junit_path` before starting a nextest run
    /// so a compile failure cannot cause archival of an earlier step's `JUnit` XML.
    pub(crate) fn prepare_junit_source(&self, junit_path: &Path) -> Result<(), String> {
        if self.output_dir.is_none() {
            return Ok(());
        }
        match fs::remove_file(junit_path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(format!(
                "failed to remove stale nextest JUnit XML `{}`: {err}",
                junit_path.display()
            )),
        }
    }

    /// Archive `junit_path` into `<telemetry_dir>/junit/<slug>.xml` when present.
    ///
    /// When `require_present` is `true` (for example after a passing nextest run
    /// under a `JUnit`-enabled profile), a missing `junit_path` fails closed.
    pub(crate) fn archive_junit_xml(
        &mut self,
        junit_path: &Path,
        slug: &str,
        require_present: bool,
    ) -> Result<(), String> {
        let Some(output_dir) = &self.output_dir else {
            return Ok(());
        };
        let bytes = match fs::read(junit_path) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == io::ErrorKind::NotFound && !require_present => return Ok(()),
            Err(err) => {
                return Err(format!(
                    "failed to read nextest JUnit XML `{}`: {err}",
                    junit_path.display()
                ));
            }
        };
        let file_name = format!("{}.xml", sanitize_artifact_slug(slug));
        write_atomic_file(&output_dir.join("junit"), &file_name, &bytes)?;
        self.artifacts.insert(format!("junit/{file_name}"));
        Ok(())
    }

    /// Archive an `llvm-cov` JSON summary into `<telemetry_dir>/coverage/<scope>-<suite>-summary.json`.
    pub(crate) fn archive_coverage_summary(
        &mut self,
        scope: &str,
        suite: &str,
        json: &str,
    ) -> Result<(), String> {
        let Some(output_dir) = &self.output_dir else {
            return Ok(());
        };
        let file_name = format!(
            "{}-{}-summary.json",
            sanitize_artifact_slug(scope),
            sanitize_artifact_slug(suite),
        );
        write_atomic_file(&output_dir.join("coverage"), &file_name, json.as_bytes())?;
        self.artifacts.insert(format!("coverage/{file_name}"));
        Ok(())
    }

    /// Build the serializable [`CiStepTimingsReport`] from recorded state.
    #[must_use]
    pub(crate) fn build_report(
        &self,
        command_result: &Result<(), String>,
        total_duration_ms: u64,
    ) -> CiStepTimingsReport {
        let (outcome, exit_code) = match command_result {
            Ok(()) => (CiStepOutcome::Passed, 0),
            Err(_) => (CiStepOutcome::Failed, 1),
        };
        CiStepTimingsReport {
            format_version: CI_STEP_TIMINGS_FORMAT_VERSION,
            command: self.command.clone(),
            commit_sha: self.commit_sha.clone(),
            tree_hash: self.tree_hash.clone(),
            workflow: self.workflow.clone(),
            outcome,
            exit_code,
            total_duration_ms,
            steps: self.steps.clone(),
            artifacts: self.artifacts.iter().cloned().collect(),
        }
    }

    /// Finalize telemetry, atomically writing `ci-step-timings.json` when enabled.
    pub(crate) fn finish(self, command_result: Result<(), String>) -> Result<(), String> {
        let Some(output_dir) = self.output_dir.clone() else {
            return command_result;
        };
        let report = self.build_report(&command_result, duration_to_ms(self.started_at.elapsed()));
        let json = report.to_pretty_json();
        let write_result =
            write_atomic_file(&output_dir, CI_STEP_TIMINGS_FILE_NAME, json.as_bytes());
        combine_primary_and_telemetry(command_result, write_result)
    }
}

#[cfg(test)]
#[path = "../tests/unit/ci_telemetry.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/ci_telemetry.rs"]
mod proptests;
