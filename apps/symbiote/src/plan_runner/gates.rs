//! Immutable external verification gate specification, authority checks,
//! and bounded failure-feedback formatting for `sym run-plan`.

use core::fmt::Write as _;
use core::num::NonZeroU8;
use std::collections::BTreeMap;
use std::io::Read as _;
use std::path::{Component, Path, PathBuf};

use symbiote_adapter_cli::{CliTimeoutSecs, CommandArgs, ProcessExit, ProgramName, WorkingDir};
use symbiote_kernel::ArtifactDigest;
use symbiote_plan::{MaxTaskTries, TaskAttempt, TaskId};

use crate::session::AppError;
use crate::status::{OpenReadOnlyRegularError, open_readonly_regular_file};

verin::verus! {
    /// Maximum external gate commands permitted per `PlanTask` (`16`).
    pub const MAX_GATE_COMMANDS: usize = 16;

    /// Maximum byte length of an external `--gate-spec` JSON file (`256 KiB`).
    pub const MAX_GATE_SPEC_BYTES: usize = 262_144;

    /// Maximum UTF-8 byte length of one gate failure feedback `Context` item (`4_096`).
    pub const MAX_GATE_FEEDBACK_BYTES: usize = 4_096;

    /// Maximum UTF-8 byte length of a single stdout or stderr excerpt inside gate feedback (`1_536`).
    pub const MAX_GATE_EXCERPT_BYTES: usize = 1_536;

    /// Bounded format version discriminator for external `--gate-spec` JSON files (`1..=1`).
    ///
    /// Backed by [`NonZeroU8`] so `0` is unrepresentable in layout and
    /// `Option<GateSpecFormatVersion>` carries zero size overhead.
    #[verin::domain(1..=1)]
    #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
    pub struct GateSpecFormatVersion(NonZeroU8);

    impl GateSpecFormatVersion {
        /// Return the underlying format version number (`1`).
        #[inline]
        #[must_use]
        pub const fn as_u8(self) -> (out: u8)
            ensures
                out == self@,
                out == 1,
        {
            self.as_inner().get()
        }
    }

    /// Compute the bounded prefix byte cap for truncating gate command output (`<= max_bytes`).
    #[inline]
    #[must_use]
    pub const fn bounded_excerpt_limit(len: usize, max_bytes: usize) -> (out: usize)
        ensures
            out <= len,
            out <= max_bytes,
            (len <= max_bytes) ==> out == len,
            (len > max_bytes) ==> out == max_bytes,
    {
        if len <= max_bytes { len } else { max_bytes }
    }
}

const _: () = assert!(
    core::mem::size_of::<Option<GateSpecFormatVersion>>()
        == core::mem::size_of::<GateSpecFormatVersion>()
);
const _: () = assert!(core::mem::size_of::<GateSpecFormatVersion>() == core::mem::size_of::<u8>());

impl GateSpecFormatVersion {
    /// Current external gate specification format version (`1`).
    pub const CURRENT: Self = Self::const_new::<1>();
}

/// Validated non-empty path to an external `--gate-spec` manifest file (`1..=4096` printable bytes).
#[verin::domain(normalize(trim_ascii), bytes(1..=4096), printable_line)]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct GateSpecPath(String);

/// Validated non-empty `--gate-cmd` command line (`1..=4096` printable bytes).
#[verin::domain(normalize(trim_ascii), bytes(1..=4096), printable_line)]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct GateCommandLine(String);

/// One immutable external verification gate command executed directly by Symbiote.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GateCommandSpec {
    /// Executable program name or absolute path outside provider-writable directories.
    pub program: ProgramName,
    /// Ordered command arguments passed directly to `program` with zero shell expansion.
    #[serde(default)]
    pub args: CommandArgs,
    /// Optional per-command timeout ceiling in seconds (`CliTimeoutSecs::DEFAULT` when omitted).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<CliTimeoutSecs>,
    /// Require a nonzero exit before the first work attempt.
    #[serde(default, skip_serializing_if = "core::ops::Not::not")]
    pub fails_before_work: bool,
}

impl GateCommandSpec {
    /// Parse a validated [`GateCommandLine`] by ASCII whitespace into a direct
    /// `(program, args)` [`GateCommandSpec`] without shell evaluation.
    ///
    /// # Errors
    ///
    /// Returns [`AppError::InvalidConfig`] when the command line has zero tokens
    /// or violates [`ProgramName`] or [`CommandArgs`] bounds.
    pub fn parse_command_line(line: &GateCommandLine) -> Result<Self, AppError> {
        let mut tokens = line.as_str().split_ascii_whitespace();
        let raw_program = tokens.next().unwrap_or(line.as_str());
        let program = ProgramName::try_new(raw_program.to_owned()).map_err(|err| {
            AppError::InvalidConfig {
                field: "gate_cmd",
                detail: format!("invalid gate program `{raw_program}`: {err}"),
            }
        })?;
        let raw_args: Vec<String> = tokens.map(ToOwned::to_owned).collect();
        let args = CommandArgs::try_new(raw_args).map_err(|err| AppError::InvalidConfig {
            field: "gate_cmd",
            detail: format!("invalid gate arguments: {err}"),
        })?;
        Ok(Self { program, args, timeout_secs: None, fails_before_work: false })
    }

    /// Render a concise display label combining `program` and `args`.
    #[must_use]
    pub fn display_command(&self) -> String {
        if self.args.as_slice().is_empty() {
            self.program.as_str().to_owned()
        } else {
            format!("{} {}", self.program.as_str(), self.args.as_slice().join(" "))
        }
    }
}

/// Source of immutable external verification gate definitions supplied to `run-plan`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GateSpecSource {
    /// One or more direct `--gate-cmd` command lines (`1..=MAX_GATE_COMMANDS`).
    Commands(Vec<GateCommandLine>),
    /// External versioned JSON manifest loaded from `--gate-spec <PATH>`.
    ManifestFile(GateSpecPath),
}

/// Validated CLI configuration enabling bounded work-gates-feedback loops on `run-plan`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GateCliConfig {
    /// External gate definition source (`--gate-cmd` or `--gate-spec`).
    pub source: GateSpecSource,
    /// Bounded static retry limit per `PlanTask` (`1..=8`, default `3`).
    pub max_tries: MaxTaskTries,
}

/// Persisted canonical gate-loop policy embedded in `plan_bindings.json` and
/// verified for exact structural and cryptographic parity on `--resume`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PersistedGateLoopConfig {
    pub(crate) max_tries: MaxTaskTries,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) gate_spec_digest: Option<ArtifactDigest>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) default_gates: Vec<GateCommandSpec>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) task_gates: BTreeMap<TaskId, Vec<GateCommandSpec>>,
}

#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct RawGateManifest {
    format_version: GateSpecFormatVersion,
    #[serde(default)]
    gates: Vec<GateCommandSpec>,
    #[serde(default)]
    task_gates: BTreeMap<TaskId, Vec<GateCommandSpec>>,
}

/// Fully validated, authority-checked external gate policy bound to a compiled plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ResolvedGatePolicy {
    persisted: PersistedGateLoopConfig,
}

impl ResolvedGatePolicy {
    /// Borrow the persisted canonical configuration stored in `plan_bindings.json`.
    #[inline]
    #[must_use]
    pub(crate) const fn persisted(&self) -> &PersistedGateLoopConfig {
        &self.persisted
    }

    /// Return the ordered immutable external gate commands for `task_id`.
    #[must_use]
    pub(crate) fn commands_for_task(&self, task_id: &TaskId) -> &[GateCommandSpec] {
        self.persisted
            .task_gates
            .get(task_id)
            .map_or(self.persisted.default_gates.as_slice(), Vec::as_slice)
    }

    pub(super) fn trials_for_task(
        &self,
        task_id: &TaskId,
    ) -> impl Iterator<Item = &GateCommandSpec> {
        self.commands_for_task(task_id).iter().filter(|command| command.fails_before_work)
    }

    /// Load, parse, bound-check, and authority-validate `config` against every
    /// compiled task in `task_ids` and every provider-accessible directory in `protected_dirs`.
    ///
    /// # Errors
    ///
    /// Returns [`AppError`] when loading `--gate-spec` fails, JSON schema or bounds
    /// fail, any compiled task lacks at least one gate command, or any gate spec
    /// file, executable, or path argument resides inside a protected working directory.
    pub(crate) fn resolve(
        config: &GateCliConfig,
        task_ids: &[TaskId],
        protected_dirs: &[WorkingDir],
    ) -> Result<Self, AppError> {
        let protected_paths = canonical_protected_paths(protected_dirs);
        let persisted = match &config.source {
            GateSpecSource::Commands(lines) => {
                if lines.is_empty() || lines.len() > MAX_GATE_COMMANDS {
                    return Err(AppError::InvalidConfig {
                        field: "gate_cmd",
                        detail: format!(
                            "gate command count {} must be in 1..={MAX_GATE_COMMANDS}",
                            lines.len()
                        ),
                    });
                }
                let mut commands = Vec::with_capacity(lines.len());
                for line in lines {
                    let spec = GateCommandSpec::parse_command_line(line)?;
                    validate_immutable_gate_command(&spec, &protected_paths)?;
                    commands.push(spec);
                }
                PersistedGateLoopConfig {
                    max_tries: config.max_tries,
                    gate_spec_digest: None,
                    default_gates: commands,
                    task_gates: BTreeMap::new(),
                }
            }
            GateSpecSource::ManifestFile(spec_path) => {
                resolve_manifest_file(spec_path, config.max_tries, task_ids, &protected_paths)?
            }
        };
        Ok(Self { persisted })
    }
}

fn lexical_absolute_with(path: &Path, abs_fn: fn(&Path) -> std::io::Result<PathBuf>) -> PathBuf {
    match abs_fn(path) {
        Ok(abs) => abs,
        Err(_) => path.to_path_buf(),
    }
}

fn lexical_absolute(path: &Path) -> PathBuf {
    lexical_absolute_with(path, |p| std::path::absolute(p))
}

fn canonical_protected_paths(dirs: &[WorkingDir]) -> Vec<PathBuf> {
    let mut out = Vec::with_capacity(dirs.len() * 2);
    for dir in dirs {
        let raw = Path::new(dir.as_str());
        out.push(lexical_absolute(raw));
        if let Ok(canon) = std::fs::canonicalize(raw)
            && !out.iter().any(|existing| existing == &canon)
        {
            out.push(canon);
        }
    }
    out
}

fn path_resides_within(candidate: &Path, protected_dirs: &[PathBuf]) -> Option<PathBuf> {
    protected_dirs.iter().find(|dir| candidate.starts_with(dir.as_path())).cloned()
}

fn validate_path_outside_protected(
    field: &'static str,
    label: &str,
    path: &Path,
    protected_dirs: &[PathBuf],
) -> Result<(), AppError> {
    if path.components().any(|comp| matches!(comp, Component::ParentDir)) {
        return Err(AppError::InvalidConfig {
            field,
            detail: format!(
                "{label} `{}` must not contain parent-directory traversal `..`",
                path.display()
            ),
        });
    }
    let lexical_abs = lexical_absolute(path);
    if let Some(dir) = path_resides_within(&lexical_abs, protected_dirs) {
        return Err(AppError::InvalidConfig {
            field,
            detail: format!(
                "{label} `{}` must reside outside provider working directory `{}`",
                path.display(),
                dir.display()
            ),
        });
    }
    if let Ok(canon) = std::fs::canonicalize(path)
        && let Some(dir) = path_resides_within(&canon, protected_dirs)
    {
        return Err(AppError::InvalidConfig {
            field,
            detail: format!(
                "{label} `{}` resolves to `{}` inside provider working directory `{}`",
                path.display(),
                canon.display(),
                dir.display()
            ),
        });
    }
    Ok(())
}

fn read_gate_spec_bytes(reader: &mut dyn std::io::Read, path: &Path) -> Result<Vec<u8>, AppError> {
    let limit = u64::try_from(MAX_GATE_SPEC_BYTES).unwrap_or(u64::MAX).saturating_add(1);
    let mut bytes = Vec::new();
    let _ = reader.take(limit).read_to_end(&mut bytes).map_err(|err| AppError::Io {
        operation: "read gate spec file",
        detail: format!("`{}`: {err}", path.display()),
    })?;
    if bytes.len() > MAX_GATE_SPEC_BYTES {
        return Err(AppError::InvalidConfig {
            field: "gate_spec",
            detail: format!("gate spec file exceeds maximum {MAX_GATE_SPEC_BYTES} bytes"),
        });
    }
    Ok(bytes)
}

fn digest_gate_spec_with(
    bytes: &[u8],
    path: &Path,
    digester: fn(&[u8]) -> Result<ArtifactDigest, symbiote_kernel::ArtifactDigestError>,
) -> Result<ArtifactDigest, AppError> {
    digester(bytes).map_err(|err| AppError::InvalidConfig {
        field: "gate_spec",
        detail: format!("failed to digest gate spec `{}`: {err}", path.display()),
    })
}

fn resolve_manifest_file(
    spec_path: &GateSpecPath,
    max_tries: MaxTaskTries,
    task_ids: &[TaskId],
    protected_dirs: &[PathBuf],
) -> Result<PersistedGateLoopConfig, AppError> {
    resolve_manifest_file_with(
        spec_path,
        max_tries,
        task_ids,
        protected_dirs,
        ArtifactDigest::sha256_from_bytes,
    )
}

fn resolve_manifest_file_with(
    spec_path: &GateSpecPath,
    max_tries: MaxTaskTries,
    task_ids: &[TaskId],
    protected_dirs: &[PathBuf],
    digester: fn(&[u8]) -> Result<ArtifactDigest, symbiote_kernel::ArtifactDigestError>,
) -> Result<PersistedGateLoopConfig, AppError> {
    let path = Path::new(spec_path.as_str());
    validate_path_outside_protected("gate_spec", "gate spec file", path, protected_dirs)?;
    let mut file = match open_readonly_regular_file(path) {
        Ok(file) => file,
        Err(OpenReadOnlyRegularError::NotFound) => {
            return Err(AppError::InvalidConfig {
                field: "gate_spec",
                detail: format!("gate spec file `{}` does not exist", path.display()),
            });
        }
        Err(OpenReadOnlyRegularError::NonRegular) => {
            return Err(AppError::InvalidConfig {
                field: "gate_spec",
                detail: format!("gate spec path `{}` is not a regular file", path.display()),
            });
        }
        Err(OpenReadOnlyRegularError::DanglingSymlink(err) | OpenReadOnlyRegularError::Io(err)) => {
            return Err(AppError::Io {
                operation: "open gate spec file",
                detail: format!("`{}`: {err}", path.display()),
            });
        }
    };
    let bytes = read_gate_spec_bytes(&mut file, path)?;
    let manifest: RawGateManifest =
        serde_json::from_slice(&bytes).map_err(|err| AppError::InvalidConfig {
            field: "gate_spec",
            detail: format!("invalid gate spec `{}`: {err}", path.display()),
        })?;
    let _version = manifest.format_version.as_u8();
    if manifest.gates.len() > MAX_GATE_COMMANDS {
        return Err(AppError::InvalidConfig {
            field: "gate_spec",
            detail: format!(
                "default gate command count {} exceeds maximum {MAX_GATE_COMMANDS}",
                manifest.gates.len()
            ),
        });
    }
    for cmd in &manifest.gates {
        validate_immutable_gate_command(cmd, protected_dirs)?;
    }
    for (task_id, cmds) in &manifest.task_gates {
        if cmds.is_empty() || cmds.len() > MAX_GATE_COMMANDS {
            return Err(AppError::InvalidConfig {
                field: "gate_spec",
                detail: format!(
                    "task `{}` gate command count {} must be in 1..={MAX_GATE_COMMANDS}",
                    task_id.as_str(),
                    cmds.len()
                ),
            });
        }
        for cmd in cmds {
            validate_immutable_gate_command(cmd, protected_dirs)?;
        }
    }
    for task_id in task_ids {
        let effective = manifest.task_gates.get(task_id).map_or(&manifest.gates, |cmds| cmds);
        if effective.is_empty() {
            return Err(AppError::InvalidConfig {
                field: "gate_spec",
                detail: format!(
                    "compiled task `{}` has zero configured external gate commands",
                    task_id.as_str()
                ),
            });
        }
    }
    let digest = digest_gate_spec_with(&bytes, path, digester)?;
    Ok(PersistedGateLoopConfig {
        max_tries,
        gate_spec_digest: Some(digest),
        default_gates: manifest.gates,
        task_gates: manifest.task_gates,
    })
}

fn validate_immutable_gate_command(
    spec: &GateCommandSpec,
    protected_dirs: &[PathBuf],
) -> Result<(), AppError> {
    let prog = spec.program.as_str();
    if prog.starts_with('.') || prog.contains('/') || prog.contains('\\') {
        let prog_path = Path::new(prog);
        if !prog_path.is_absolute() {
            return Err(AppError::InvalidConfig {
                field: "gate_cmd",
                detail: format!(
                    "gate executable `{prog}` must be a bare PATH program name or an absolute path outside provider working directories"
                ),
            });
        }
        validate_path_outside_protected("gate_cmd", "gate executable", prog_path, protected_dirs)?;
    }
    for arg in spec.args.as_slice() {
        let candidate = arg.split_once('=').map_or(arg.as_str(), |(_, rhs)| rhs);
        if candidate == "."
            || candidate == ".."
            || candidate.starts_with("./")
            || candidate.starts_with("../")
            || candidate.starts_with(".\\")
            || candidate.starts_with("..\\")
            || candidate.starts_with("~/")
            || candidate == "~"
        {
            return Err(AppError::InvalidConfig {
                field: "gate_cmd",
                detail: format!(
                    "gate argument `{arg}` uses a relative or home-expanded path that may reference provider-writable files"
                ),
            });
        }
        if candidate.starts_with('/') {
            validate_path_outside_protected(
                "gate_cmd",
                "gate argument path",
                Path::new(candidate),
                protected_dirs,
            )?;
        }
    }
    Ok(())
}

/// Validate a persisted [`PersistedGateLoopConfig`] loaded from `plan_bindings.json`.
///
/// # Errors
///
/// Returns [`AppError::InvalidConfig`] when any gate list exceeds bounds or
/// violates command invariants.
pub(crate) fn validate_persisted_gate_loop_config(
    config: &PersistedGateLoopConfig,
) -> Result<(), AppError> {
    if config.default_gates.len() > MAX_GATE_COMMANDS {
        return Err(AppError::InvalidConfig {
            field: "gate_loop",
            detail: format!(
                "persisted default gate count {} exceeds maximum {MAX_GATE_COMMANDS}",
                config.default_gates.len()
            ),
        });
    }
    if config.default_gates.is_empty() && config.task_gates.is_empty() {
        return Err(AppError::InvalidConfig {
            field: "gate_loop",
            detail: "persisted gate_loop config must declare at least one gate command".to_owned(),
        });
    }
    for (task_id, cmds) in &config.task_gates {
        if cmds.is_empty() || cmds.len() > MAX_GATE_COMMANDS {
            return Err(AppError::InvalidConfig {
                field: "gate_loop",
                detail: format!(
                    "persisted task `{}` gate count {} must be in 1..={MAX_GATE_COMMANDS}",
                    task_id.as_str(),
                    cmds.len()
                ),
            });
        }
    }
    Ok(())
}

fn truncate_utf8_excerpt(raw: &str, max_bytes: usize) -> &str {
    let trimmed = raw.trim();
    let limit = bounded_excerpt_limit(trimmed.len(), max_bytes);
    let cut = trimmed.floor_char_boundary(limit);
    &trimmed[..cut]
}

fn bound_feedback_text(mut text: String) -> String {
    if text.len() > MAX_GATE_FEEDBACK_BYTES {
        let cut = text.floor_char_boundary(MAX_GATE_FEEDBACK_BYTES);
        text.truncate(cut);
    }
    text
}

/// Format a concise `Context` item recording that all external gates passed for `task_id` on `attempt`.
#[must_use]
pub(crate) fn format_gate_pass_context(
    task_id: &TaskId,
    attempt: TaskAttempt,
    command_count: usize,
) -> String {
    format!(
        "gate_passed task={} try={}/{} commands={command_count}",
        task_id.as_str(),
        attempt.try_number().as_u8(),
        attempt.max_tries().as_u8(),
    )
}

/// Format a bounded structured `Context` item carrying gate failure details
/// (command, exit status, stderr excerpt, stdout excerpt) for the next try's `Context`.
#[must_use]
pub(crate) fn format_gate_failure_context(
    task_id: &TaskId,
    attempt: TaskAttempt,
    command: &GateCommandSpec,
    exit: ProcessExit,
    stdout: &str,
    stderr: &str,
) -> String {
    let exit_label = exit
        .exit_code()
        .map_or_else(|| "terminated_by_signal".to_owned(), |code| format!("code_{}", code.as_u8()));
    let mut out = String::new();
    let _ = write!(
        out,
        "gate_failed task={} try={}/{} cmd=`{}` exit={exit_label}",
        task_id.as_str(),
        attempt.try_number().as_u8(),
        attempt.max_tries().as_u8(),
        command.display_command(),
    );
    append_gate_excerpts(out, stdout, stderr)
}

/// Preserve room for both excerpts even when the command line is long.
pub(super) fn format_gate_trial_context(
    task_id: &TaskId,
    command: &GateCommandSpec,
    code: symbiote_adapter_cli::ExitCode,
    stdout: &str,
    stderr: &str,
) -> String {
    let label = command.display_command();
    let out = format!(
        "gate_trial task={} cmd=`{}` exit=code_{}",
        task_id.as_str(),
        truncate_utf8_excerpt(&label, 768),
        code.as_u8(),
    );
    append_gate_excerpts(out, stdout, stderr)
}

fn append_gate_excerpts(mut out: String, stdout: &str, stderr: &str) -> String {
    let stderr_excerpt = truncate_utf8_excerpt(stderr, MAX_GATE_EXCERPT_BYTES);
    if !stderr_excerpt.is_empty() {
        let _ = write!(out, "\nstderr:\n{stderr_excerpt}");
    }
    let stdout_excerpt = truncate_utf8_excerpt(stdout, MAX_GATE_EXCERPT_BYTES);
    if !stdout_excerpt.is_empty() {
        let _ = write!(out, "\nstdout:\n{stdout_excerpt}");
    }
    bound_feedback_text(out)
}

/// Format a bounded structured `Context` item recording a gate command timeout.
#[must_use]
pub(crate) fn format_gate_timeout_context(
    task_id: &TaskId,
    attempt: TaskAttempt,
    command: &GateCommandSpec,
    timeout: CliTimeoutSecs,
) -> String {
    bound_feedback_text(format!(
        "gate_failed task={} try={}/{} exit=timed_out timeout={} cmd=`{}`",
        task_id.as_str(),
        attempt.try_number().as_u8(),
        attempt.max_tries().as_u8(),
        crate::cli::TaskTimeout::from(timeout),
        command.display_command(),
    ))
}

#[cfg(test)]
#[path = "../../tests/unit/gates.rs"]
mod tests;

#[cfg(test)]
#[path = "../../tests/property/gates.rs"]
mod proptests;
