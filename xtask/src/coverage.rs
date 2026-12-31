//! Gate-honest LLVM-cov coverage runner and JSON summary evaluator for `cargo xtask coverage`.

use std::env;
use std::ffi::{OsStr, OsString};
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::ci_telemetry::{
    CiTelemetryRecorder, combine_primary_and_telemetry, is_junit_enabled_profile,
    nextest_junit_path,
};
use crate::domain::GateKind;
pub use crate::domain::{
    AxisCounts, CoverageAxis, CoverageFloor, CoverageMode, CoverageSlackCap, CoverageSuite,
    CoverageSuiteSelection, CoverageToolchain, CoverageTotals,
};
use crate::runner::NullStdinCommand;

/// Default pinned nightly toolchain supporting `cargo llvm-cov --branch`.
pub const DEFAULT_COVERAGE_TOOLCHAIN: &str = "nightly-2026-12-09";

/// Environment variable overriding the coverage toolchain for `cargo xtask coverage`.
pub const COVERAGE_TOOLCHAIN_ENV: &str = "LLVM_COV_TOOLCHAIN";

/// Environment variable pinning the RNG seed during `--property` coverage measurement.
pub const PROPTEST_RNG_SEED_ENV: &str = "PROPTEST_RNG_SEED";

/// Checked-in 4-axis workspace coverage regression floor ratcheted to zero
/// missed regions, functions, lines, and branches across both Linux and
/// non-Linux hosts (`T-TEST-COVERAGE-100-BURNDOWN`).
pub const WORKSPACE_COVERAGE_FLOOR: CoverageFloor = CoverageFloor::from_limits(0, 0, 0, 0);

/// Checked-in 4-axis standalone `xtask` coverage regression floor ratcheted to
/// zero missed regions, functions, lines, and branches
/// (`T-TEST-COVERAGE-100-BURNDOWN`).
pub const XTASK_COVERAGE_FLOOR: CoverageFloor = CoverageFloor::from_limits(0, 0, 0, 0);

/// Checked-in 4-axis workspace `--property` (`PROPTEST_RNG_SEED=0`) coverage
/// regression floor ratcheted to zero missed regions, functions, lines, and
/// branches across all 13 workspace crates on both Linux and non-Linux hosts
/// (`T-TEST-PROPERTY-COVERAGE-100-BURNDOWN`).
pub const WORKSPACE_PROPERTY_COVERAGE_FLOOR: CoverageFloor = CoverageFloor::from_limits(0, 0, 0, 0);

/// Checked-in 4-axis standalone `xtask` `--property` (`PROPTEST_RNG_SEED=0`)
/// coverage regression floor ratcheted to zero missed regions, functions,
/// lines, and branches across all 39 standalone `xtask` source files
/// (`T-TEST-PROPERTY-COVERAGE-100-BURNDOWN`).
pub const XTASK_PROPERTY_COVERAGE_FLOOR: CoverageFloor = CoverageFloor::from_limits(0, 0, 0, 0);

/// Maximum allowed slack below [`WORKSPACE_COVERAGE_FLOOR`] before
/// `cargo xtask coverage --floor` fails and requires ratcheting the floor down.
///
/// Sized above run-to-run proptest and process-timing variance (~6 regions,
/// ~4 branches) while ensuring meaningful improvements ratchet the floor down.
pub const WORKSPACE_COVERAGE_SLACK_CAP: CoverageSlackCap =
    CoverageSlackCap::from_limits(20, 6, 20, 8);

/// Maximum allowed slack below [`XTASK_COVERAGE_FLOOR`] before
/// `cargo xtask coverage --floor` fails and requires ratcheting the floor down.
///
/// Current baseline slack (`3375/310/2480/1210` vs `3368/305/2472/1202`) is
/// `7/5/8/8`, which passes comfortably inside `30/12/30/20`.
pub const XTASK_COVERAGE_SLACK_CAP: CoverageSlackCap =
    CoverageSlackCap::from_limits(30, 12, 30, 20);

/// Maximum allowed slack below [`WORKSPACE_PROPERTY_COVERAGE_FLOOR`] before
/// `cargo xtask coverage --property --floor` requires ratcheting the floor down.
pub const WORKSPACE_PROPERTY_COVERAGE_SLACK_CAP: CoverageSlackCap =
    CoverageSlackCap::from_limits(60, 20, 60, 25);

/// Maximum allowed slack below [`XTASK_PROPERTY_COVERAGE_FLOOR`] before
/// `cargo xtask coverage --property --floor` requires ratcheting the floor down.
pub const XTASK_PROPERTY_COVERAGE_SLACK_CAP: CoverageSlackCap =
    CoverageSlackCap::from_limits(60, 20, 60, 25);

const fn workspace_floor_for_suite(
    suite: CoverageSuite,
) -> (&'static str, CoverageFloor, CoverageSlackCap) {
    match suite {
        CoverageSuite::Combined | CoverageSuite::Fixed => {
            ("WORKSPACE_COVERAGE_FLOOR", WORKSPACE_COVERAGE_FLOOR, WORKSPACE_COVERAGE_SLACK_CAP)
        }
        CoverageSuite::Property => (
            "WORKSPACE_PROPERTY_COVERAGE_FLOOR",
            WORKSPACE_PROPERTY_COVERAGE_FLOOR,
            WORKSPACE_PROPERTY_COVERAGE_SLACK_CAP,
        ),
    }
}

const fn xtask_floor_for_suite(
    suite: CoverageSuite,
) -> (&'static str, CoverageFloor, CoverageSlackCap) {
    match suite {
        CoverageSuite::Combined | CoverageSuite::Fixed => {
            ("XTASK_COVERAGE_FLOOR", XTASK_COVERAGE_FLOOR, XTASK_COVERAGE_SLACK_CAP)
        }
        CoverageSuite::Property => (
            "XTASK_PROPERTY_COVERAGE_FLOOR",
            XTASK_PROPERTY_COVERAGE_FLOOR,
            XTASK_PROPERTY_COVERAGE_SLACK_CAP,
        ),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CoverageConfig {
    mode: CoverageMode,
    suite: CoverageSuiteSelection,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CoverageCleanMode {
    Full,
    ProfrawOnly,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CommandSpec {
    program: OsString,
    pub(crate) args: Vec<OsString>,
    pub(crate) envs: Vec<(OsString, OsString)>,
}

pub(crate) fn table_declares_property_test_binary(table: &toml::Table) -> bool {
    table.get("test").and_then(toml::Value::as_array).is_some_and(|tests| {
        tests.iter().any(|entry| {
            entry.as_table().and_then(|tbl| tbl.get("name")).and_then(toml::Value::as_str)
                == Some("property")
        })
    })
}

fn manifest_declares_property_test_binary(manifest_path: &Path) -> Result<bool, String> {
    let table = crate::verify_checks::read_manifest_table(manifest_path)?;
    Ok(table_declares_property_test_binary(&table))
}

fn workspace_has_property_test_binary(repo_root: &Path) -> Result<bool, String> {
    let root_manifest = repo_root.join("Cargo.toml");
    let root_table = crate::verify_checks::read_manifest_table(&root_manifest)?;
    let mut found = table_declares_property_test_binary(&root_table);
    if root_table.get("workspace").is_some() || !found {
        for member_manifest in
            crate::verify_checks::discover_workspace_member_manifests(repo_root, &root_table)?
        {
            if manifest_declares_property_test_binary(&member_manifest)? {
                found = true;
            }
        }
    }
    Ok(found)
}

fn apply_suite_to_test_spec(
    args: &mut Vec<OsString>,
    envs: &mut Vec<(OsString, OsString)>,
    suite: CoverageSuite,
    has_property_binary: bool,
) {
    let filter = if has_property_binary {
        suite.nextest_filter_expr()
    } else {
        suite.legacy_nextest_filter_expr()
    };
    if let Some(filter) = filter {
        args.push(OsString::from("-E"));
        args.push(OsString::from(filter));
    }
    if let Some(seed) = suite.proptest_rng_seed() {
        envs.push((OsString::from(PROPTEST_RNG_SEED_ENV), OsString::from(seed)));
    }
}

fn build_command_specs_with(
    cargo_program: &OsStr,
    toolchain: &str,
    suite: CoverageSuite,
    clean_mode: CoverageCleanMode,
    has_property_binary: bool,
    extra_envs: &[(OsString, OsString)],
) -> (CommandSpec, CommandSpec, CommandSpec) {
    let mut envs = vec![(OsString::from("RUSTUP_TOOLCHAIN"), OsString::from(toolchain))];
    envs.extend(extra_envs.iter().cloned());
    let clean_args = match clean_mode {
        CoverageCleanMode::Full => {
            vec![OsString::from("llvm-cov"), OsString::from("clean"), OsString::from("--workspace")]
        }
        CoverageCleanMode::ProfrawOnly => vec![
            OsString::from("llvm-cov"),
            OsString::from("clean"),
            OsString::from("--profraw-only"),
        ],
    };
    let clean =
        CommandSpec { program: cargo_program.to_os_string(), args: clean_args, envs: envs.clone() };
    let mut test_args = vec![
        OsString::from("llvm-cov"),
        OsString::from("nextest"),
        OsString::from("--workspace"),
        OsString::from("--all-targets"),
        OsString::from("--branch"),
        OsString::from("--no-report"),
    ];
    let mut test_envs = envs.clone();
    apply_suite_to_test_spec(&mut test_args, &mut test_envs, suite, has_property_binary);
    let test_run =
        CommandSpec { program: cargo_program.to_os_string(), args: test_args, envs: test_envs };
    let report = CommandSpec {
        program: cargo_program.to_os_string(),
        args: vec![
            OsString::from("llvm-cov"),
            OsString::from("report"),
            OsString::from("--json"),
            OsString::from("--summary-only"),
        ],
        envs,
    };
    (clean, test_run, report)
}

fn build_xtask_command_specs_with(
    cargo_program: &OsStr,
    toolchain: &str,
    suite: CoverageSuite,
    clean_mode: CoverageCleanMode,
    has_property_binary: bool,
    extra_envs: &[(OsString, OsString)],
) -> (CommandSpec, CommandSpec, CommandSpec) {
    let mut envs = vec![(OsString::from("RUSTUP_TOOLCHAIN"), OsString::from(toolchain))];
    envs.extend(extra_envs.iter().cloned());
    let mut clean_args = vec![
        OsString::from("llvm-cov"),
        OsString::from("clean"),
        OsString::from("--manifest-path"),
        OsString::from("xtask/Cargo.toml"),
    ];
    if clean_mode == CoverageCleanMode::ProfrawOnly {
        clean_args.push(OsString::from("--profraw-only"));
    }
    let clean =
        CommandSpec { program: cargo_program.to_os_string(), args: clean_args, envs: envs.clone() };
    let mut test_args = vec![
        OsString::from("llvm-cov"),
        OsString::from("nextest"),
        OsString::from("--manifest-path"),
        OsString::from("xtask/Cargo.toml"),
        OsString::from("--config-file"),
        OsString::from("xtask/.config/nextest.toml"),
        OsString::from("--all-targets"),
        OsString::from("--branch"),
        OsString::from("--no-report"),
    ];
    let mut test_envs = envs.clone();
    apply_suite_to_test_spec(&mut test_args, &mut test_envs, suite, has_property_binary);
    let test_run =
        CommandSpec { program: cargo_program.to_os_string(), args: test_args, envs: test_envs };
    let report = CommandSpec {
        program: cargo_program.to_os_string(),
        args: vec![
            OsString::from("llvm-cov"),
            OsString::from("report"),
            OsString::from("--manifest-path"),
            OsString::from("xtask/Cargo.toml"),
            OsString::from("--json"),
            OsString::from("--summary-only"),
        ],
        envs,
    };
    (clean, test_run, report)
}

/// Keep the suite, seed and clean step identical to CI. The gate also needs
/// the per-function records to locate misses in a file's summary.
pub(crate) fn gate_commands(
    toolchain: &CoverageToolchain,
    suite: CoverageSuite,
    xtask: bool,
    packages: &[String],
    property_binary: bool,
) -> [CommandSpec; 3] {
    let build = if xtask { build_xtask_command_specs_with } else { build_command_specs_with };
    let (clean, mut test, mut report) = build(
        OsStr::new("cargo"),
        toolchain.as_str(),
        suite,
        CoverageCleanMode::Full,
        property_binary,
        &[],
    );
    if let Some(index) = test.args.iter().position(|arg| arg == "--workspace") {
        test.args.splice(index..=index, packages.iter().map(OsString::from));
        test.envs.extend([
            ("CARGO_UNSTABLE_FEATURE_UNIFICATION".into(), "true".into()),
            ("CARGO_RESOLVER_FEATURE_UNIFICATION".into(), "workspace".into()),
        ]);
    }
    report.args.retain(|arg| arg != "--summary-only");
    [clean, test, report]
}

fn format_command_spec(spec: &CommandSpec) -> String {
    let rendered_args: Vec<String> =
        spec.args.iter().map(|arg| arg.to_string_lossy().into_owned()).collect();
    format!("{} {}", spec.program.to_string_lossy(), rendered_args.join(" "))
}

fn run_command_spec(repo_root: &Path, spec: &CommandSpec) -> Result<(), String> {
    let mut command = NullStdinCommand::new(&spec.program, GateKind::Coverage)
        .current_dir(repo_root)
        .args(&spec.args);
    for (k, v) in &spec.envs {
        command = command.env(k, v);
    }
    let status =
        command.run_status(&format!("failed to spawn `{}`", spec.program.to_string_lossy()))?;
    if !status.success() {
        return Err(format!("`{}` exited with {status}", format_command_spec(spec)));
    }
    Ok(())
}

fn decode_report_stdout(stdout: Vec<u8>) -> Result<String, String> {
    String::from_utf8(stdout)
        .map_err(|err| format!("`cargo llvm-cov report` emitted non-UTF-8 JSON on stdout: {err}"))
}

fn run_command_stdout(repo_root: &Path, spec: &CommandSpec) -> Result<String, String> {
    let mut command = NullStdinCommand::new(&spec.program, GateKind::Coverage)
        .current_dir(repo_root)
        .args(&spec.args);
    for (k, v) in &spec.envs {
        command = command.env(k, v);
    }
    let output =
        command.run_output(&format!("failed to spawn `{}`", spec.program.to_string_lossy()))?;
    if !output.stderr.is_empty() {
        eprint!("{}", String::from_utf8_lossy(&output.stderr));
    }
    if !output.status.success() {
        return Err(format!("`{}` exited with {}", format_command_spec(spec), output.status));
    }
    decode_report_stdout(output.stdout)
}

/// Run `cargo xtask coverage` with stale `.profraw` cleanup, nightly `--branch`
/// instrumentation, optional per-suite isolation (`--suite <combined|fixed|property|both>`,
/// `--fixed`, `--property`, `--combined`, `--both`), and strict 4-axis zero-miss gating by default.
///
/// In `--suite both` / `--both` mode, each target (workspace and standalone `xtask`)
/// performs a full `llvm-cov clean` before the fixed suite and clears only `.profraw`
/// files (`llvm-cov clean --profraw-only`) before the property suite so compiled
/// instrumented artifacts are reused across both runs.
///
/// Set `LLVM_COV_TOOLCHAIN` to override the default pinned nightly toolchain.
/// Pass `--floor` to enforce the checked-in [`WORKSPACE_COVERAGE_FLOOR`]
/// regression limits, or `--report-only` / `--allow-below` to print the 4-axis
/// summary without failing on missed counts (vacuous zero-instrumented axes
/// still fail loudly in all modes).
///
/// # Errors
///
/// Returns an error if CLI flags or `LLVM_COV_TOOLCHAIN` are invalid,
/// `cargo llvm-cov` fails, the JSON summary cannot be parsed, any axis reports
/// zero instrumented items (including zero branches), any axis exceeds
/// [`WORKSPACE_COVERAGE_FLOOR`] in `--floor` mode, or any axis has missed
/// coverage in strict mode.
#[cfg(test)]
pub fn run(repo_root: &Path, extra_args: &[String]) -> Result<(), String> {
    run_recorded(repo_root, extra_args, &mut CiTelemetryRecorder::disabled())
}

pub(crate) fn run_recorded(
    repo_root: &Path,
    extra_args: &[String],
    telemetry: &mut CiTelemetryRecorder,
) -> Result<(), String> {
    let env_override = env::var_os(COVERAGE_TOOLCHAIN_ENV);
    let mut stdout = std::io::stdout();
    run_with_cargo_and_telemetry(
        repo_root,
        extra_args,
        env_override.as_deref(),
        OsStr::new("cargo"),
        &[],
        &mut stdout,
        telemetry,
    )
}

#[derive(Debug, Deserialize)]
struct CargoMetadataTargetDto {
    target_directory: String,
    workspace_root: String,
}

const SHARED_TARGET_OVERRIDE_ENVS: &[&str] = &[
    "CARGO_LLVM_COV_TARGET_DIR",
    "CARGO_LLVM_COV_BUILD_DIR",
    "CARGO_TARGET_DIR",
    "CARGO_BUILD_TARGET_DIR",
    "CARGO_BUILD_BUILD_DIR",
];

fn lookup_env_override(extra_envs: &[(OsString, OsString)], key: &str) -> Option<OsString> {
    extra_envs
        .iter()
        .rev()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.clone())
        .or_else(|| env::var_os(key))
}

fn has_shared_target_override(extra_envs: &[(OsString, OsString)]) -> bool {
    SHARED_TARGET_OVERRIDE_ENVS
        .iter()
        .any(|key| lookup_env_override(extra_envs, key).is_some_and(|v| !v.is_empty()))
}

fn parse_profdata_path_from_metadata(
    repo_root: &Path,
    metadata_json: &str,
    llvm_cov_target_dir: Option<&OsStr>,
) -> Result<PathBuf, String> {
    let meta: CargoMetadataTargetDto = serde_json::from_str(metadata_json)
        .map_err(|err| format!("failed to parse `cargo metadata` JSON: {err}"))?;
    let ws_name =
        Path::new(&meta.workspace_root).file_name().and_then(OsStr::to_str).ok_or_else(|| {
            format!(
                "cannot derive llvm-cov profile name from workspace root `{}`",
                meta.workspace_root
            )
        })?;
    let cov_dir = match llvm_cov_target_dir.filter(|v| !v.is_empty()) {
        Some(dir) => {
            let path = PathBuf::from(dir);
            if path.is_relative() { repo_root.join(path) } else { path }
        }
        None => PathBuf::from(&meta.target_directory).join("llvm-cov-target"),
    };
    Ok(cov_dir.join(format!("{ws_name}.profdata")))
}

fn resolve_target_profdata_path(
    repo_root: &Path,
    cargo_program: &OsStr,
    toolchain: &str,
    extra_envs: &[(OsString, OsString)],
    xtask: bool,
) -> Result<PathBuf, String> {
    let mut args = vec![
        OsString::from("metadata"),
        OsString::from("--no-deps"),
        OsString::from("--format-version"),
        OsString::from("1"),
    ];
    if xtask {
        args.push(OsString::from("--manifest-path"));
        args.push(OsString::from("xtask/Cargo.toml"));
    }
    let mut envs = vec![(OsString::from("RUSTUP_TOOLCHAIN"), OsString::from(toolchain))];
    envs.extend(extra_envs.iter().cloned());
    let spec = CommandSpec { program: cargo_program.to_os_string(), args, envs };
    let stdout = run_command_stdout(repo_root, &spec)?;
    parse_profdata_path_from_metadata(
        repo_root,
        &stdout,
        lookup_env_override(extra_envs, "CARGO_LLVM_COV_TARGET_DIR").as_deref(),
    )
}

fn remove_stale_profdata_file(path: &Path) -> Result<(), String> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(format!("failed to remove stale `{}`: {err}", path.display())),
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal helper bundling target coverage execution parameters without an extra one-off struct"
)]
fn run_target_suites(
    repo_root: &Path,
    config: CoverageConfig,
    toolchain: &CoverageToolchain,
    cargo_program: &OsStr,
    extra_envs: &[(OsString, OsString)],
    xtask: bool,
    has_property_binary: bool,
    out: &mut dyn std::io::Write,
    telemetry: &mut CiTelemetryRecorder,
) -> Result<Result<(), String>, String> {
    let (scope_label, title, write_err_label, crate_name) = if xtask {
        ("xtask", "XTASK COVERAGE SUMMARY", "failed to write xtask coverage report", Some("xtask"))
    } else {
        ("workspace", "WORKSPACE COVERAGE SUMMARY", "failed to write coverage report", None)
    };

    for (idx, &suite) in config.suite.suites().iter().enumerate() {
        let step_name = format!("coverage:{scope_label}:{}", suite.as_str());
        let junit_slug = format!("coverage-{scope_label}-{}", suite.as_str());
        let nextest_profile = lookup_env_override(extra_envs, "NEXTEST_PROFILE");
        let junit_path = nextest_junit_path(repo_root, xtask, nextest_profile.as_deref());
        let junit_expected = is_junit_enabled_profile(nextest_profile.as_deref());
        let mut gate_failure: Option<String> = None;
        let step_result = telemetry.record_step(step_name, Some("coverage"), crate_name, |rec| {
            // Perform a full clean before the first suite so stale artifacts cannot
            // skew totals; clear only `.profraw` and this workspace's merged
            // `.profdata` before subsequent suites in `--suite both` so compiled
            // instrumented binaries are reused without allowing `llvm-cov report`
            // to fall back to the previous suite's `.profdata`.
            let clean_mode =
                if idx == 0 { CoverageCleanMode::Full } else { CoverageCleanMode::ProfrawOnly };
            if clean_mode == CoverageCleanMode::ProfrawOnly {
                let profdata_path = resolve_target_profdata_path(
                    repo_root,
                    cargo_program,
                    toolchain.as_str(),
                    extra_envs,
                    xtask,
                )?;
                remove_stale_profdata_file(&profdata_path)?;
            }
            let (clean_spec, test_spec, report_spec) = if xtask {
                build_xtask_command_specs_with(
                    cargo_program,
                    toolchain.as_str(),
                    suite,
                    clean_mode,
                    has_property_binary,
                    extra_envs,
                )
            } else {
                build_command_specs_with(
                    cargo_program,
                    toolchain.as_str(),
                    suite,
                    clean_mode,
                    has_property_binary,
                    extra_envs,
                )
            };
            run_command_spec(repo_root, &clean_spec)?;
            rec.prepare_junit_source(&junit_path)?;
            let test_result = run_command_spec(repo_root, &test_spec);
            let require_junit = junit_expected && test_result.is_ok();
            let junit_archive = rec.archive_junit_xml(&junit_path, &junit_slug, require_junit);
            if test_result.is_err() {
                return combine_primary_and_telemetry(test_result, junit_archive);
            }

            let json = run_command_stdout(repo_root, &report_spec)?;
            let summary_archive = rec.archive_coverage_summary(scope_label, suite.as_str(), &json);
            let (totals, uncovered) = parse_llvm_cov_report(&json)?;
            let (floor_name, floor, slack) =
                if xtask { xtask_floor_for_suite(suite) } else { workspace_floor_for_suite(suite) };
            let report_text = append_uncovered_files(
                format_report_for(title, floor_name, totals, suite, config.mode, toolchain, floor),
                &uncovered,
            );
            out.write_all(report_text.as_bytes())
                .map_err(|err| format!("{write_err_label}: {err}"))?;
            // Stop remaining suites for this target on gate failure so subsequent
            // suites never overwrite the failing suite's `.profraw` files, while
            // ensuring telemetry archival failures never hide a real coverage miss.
            let gate_result =
                evaluate_gate_for(scope_label, floor_name, totals, config.mode, floor, slack);
            if let Err(err) = &gate_result {
                gate_failure = Some(err.clone());
            }
            combine_primary_and_telemetry(gate_result, junit_archive.and(summary_archive))
        });
        if let Err(err) = step_result {
            if let Some(gate_err) = gate_failure {
                return Ok(Err(gate_err));
            }
            return Err(err);
        }
    }
    Ok(Ok(()))
}

#[cfg(test)]
fn run_with_cargo(
    repo_root: &Path,
    extra_args: &[String],
    toolchain_override: Option<&OsStr>,
    cargo_program: &OsStr,
    extra_envs: &[(OsString, OsString)],
    out: &mut dyn std::io::Write,
) -> Result<(), String> {
    run_with_cargo_and_telemetry(
        repo_root,
        extra_args,
        toolchain_override,
        cargo_program,
        extra_envs,
        out,
        &mut CiTelemetryRecorder::disabled(),
    )
}

fn run_with_cargo_and_telemetry(
    repo_root: &Path,
    extra_args: &[String],
    toolchain_override: Option<&OsStr>,
    cargo_program: &OsStr,
    extra_envs: &[(OsString, OsString)],
    out: &mut dyn std::io::Write,
    telemetry: &mut CiTelemetryRecorder,
) -> Result<(), String> {
    let config = parse_args(extra_args)?;
    let toolchain = resolve_coverage_toolchain(toolchain_override)?;
    let ws_has_property_binary = workspace_has_property_test_binary(repo_root)?;

    let workspace_gate = run_target_suites(
        repo_root,
        config,
        &toolchain,
        cargo_program,
        extra_envs,
        false,
        ws_has_property_binary,
        out,
        telemetry,
    )?;

    let xtask_manifest = repo_root.join("xtask/Cargo.toml");
    // Skip standalone `xtask` cleanup when workspace already failed under a shared
    // target/build override so `xtask` never deletes the workspace's retained profiles.
    let xtask_result = if xtask_manifest.is_file()
        && !(workspace_gate.is_err() && has_shared_target_override(extra_envs))
    {
        manifest_declares_property_test_binary(&xtask_manifest).and_then(
            |xtask_has_property_binary| {
                run_target_suites(
                    repo_root,
                    config,
                    &toolchain,
                    cargo_program,
                    extra_envs,
                    true,
                    xtask_has_property_binary,
                    out,
                    telemetry,
                )
            },
        )
    } else {
        Ok(Ok(()))
    };

    workspace_gate?;
    xtask_result?
}

pub(crate) fn resolve_coverage_toolchain(
    override_value: Option<&OsStr>,
) -> Result<CoverageToolchain, String> {
    resolve_coverage_toolchain_with(override_value, DEFAULT_COVERAGE_TOOLCHAIN)
}

fn resolve_coverage_toolchain_with(
    override_value: Option<&OsStr>,
    default_toolchain: &str,
) -> Result<CoverageToolchain, String> {
    match override_value {
        None => CoverageToolchain::try_new(default_toolchain.to_owned())
            .map_err(|err| format!("invalid default toolchain `{default_toolchain}`: {err}")),
        Some(raw_os) => {
            let raw = raw_os.to_str().ok_or_else(|| {
                format!(
                    "invalid `{COVERAGE_TOOLCHAIN_ENV}` value: expected valid UTF-8 toolchain identifier"
                )
            })?;
            CoverageToolchain::try_new(raw.to_owned()).map_err(|err| {
                format!(
                    "invalid `{COVERAGE_TOOLCHAIN_ENV}` value `{raw}`: expected non-empty toolchain identifier ({err})"
                )
            })
        }
    }
}

fn set_once<T>(slot: &mut Option<T>, value: T, label: &str) -> Result<(), String> {
    if slot.is_some() {
        return Err(format!("duplicate {label} flag"));
    }
    *slot = Some(value);
    Ok(())
}

fn parse_suite_value(raw: &str) -> Result<CoverageSuiteSelection, String> {
    CoverageSuiteSelection::parse(raw).map_err(|_| {
        format!(
            "unsupported coverage suite `{raw}`; expected `combined`, `fixed`, `property`, or `both`"
        )
    })
}

fn parse_args(extra_args: &[String]) -> Result<CoverageConfig, String> {
    let mut mode: Option<CoverageMode> = None;
    let mut suite: Option<CoverageSuiteSelection> = None;
    let mut idx = 0usize;

    while idx < extra_args.len() {
        let arg = extra_args[idx].as_str();
        match arg {
            "--floor" => set_once(&mut mode, CoverageMode::Floor, "coverage mode")?,
            "--report-only" | "--allow-below" => {
                set_once(&mut mode, CoverageMode::ReportOnly, "coverage mode")?;
            }
            "--combined" => {
                set_once(&mut suite, CoverageSuiteSelection::Combined, "coverage suite")?;
            }
            "--fixed" => set_once(&mut suite, CoverageSuiteSelection::Fixed, "coverage suite")?,
            "--property" => {
                set_once(&mut suite, CoverageSuiteSelection::Property, "coverage suite")?;
            }
            "--both" => set_once(&mut suite, CoverageSuiteSelection::Both, "coverage suite")?,
            "--suite" => {
                let raw = extra_args.get(idx + 1).ok_or_else(|| {
                    "option `--suite` requires a value (`combined`, `fixed`, `property`, or `both`)"
                        .to_owned()
                })?;
                let parsed = parse_suite_value(raw)?;
                set_once(&mut suite, parsed, "coverage suite")?;
                idx += 1;
            }
            _ => {
                if let Some(raw) = arg.strip_prefix("--suite=") {
                    let parsed = parse_suite_value(raw)?;
                    set_once(&mut suite, parsed, "coverage suite")?;
                } else {
                    return Err(format!(
                        "unsupported coverage arguments: `{}`; expected optional mode (`--floor`, `--report-only`, `--allow-below`) and optional suite (`--suite <combined|fixed|property|both>`, `--fixed`, `--property`, `--combined`, `--both`)",
                        extra_args.join(" ")
                    ));
                }
            }
        }
        idx += 1;
    }

    Ok(CoverageConfig {
        mode: mode.unwrap_or(CoverageMode::Strict),
        suite: suite.unwrap_or(CoverageSuiteSelection::Combined),
    })
}

fn evaluate_gate_for(
    scope_label: &str,
    floor_const_name: &str,
    totals: CoverageTotals,
    mode: CoverageMode,
    floor: CoverageFloor,
    slack_cap: CoverageSlackCap,
) -> Result<(), String> {
    if !totals.is_non_vacuous() {
        let mut vacuous = Vec::new();
        for &kind in CoverageAxis::members() {
            if !totals.axis(kind).is_non_vacuous() {
                vacuous.push(format!("{}: 0 instrumented", kind.as_str()));
            }
        }
        return Err(format!(
            "{scope_label} coverage gate failed: vacuous zero-count axis detected ({}); ensure a nightly toolchain supporting `--branch` is active via `{COVERAGE_TOOLCHAIN_ENV}`",
            vacuous.join(", ")
        ));
    }

    match mode {
        CoverageMode::ReportOnly => Ok(()),
        CoverageMode::Floor => {
            if !floor.passes_floor(totals) {
                let mut regressed = Vec::new();
                for &kind in CoverageAxis::members() {
                    let axis = totals.axis(kind);
                    if floor.exceeds(kind, axis) {
                        regressed.push(format!(
                            "{}: {} missed > floor {} ({}/{})",
                            kind.as_str(),
                            axis.missed_count(),
                            floor.axis_limit(kind),
                            axis.covered_count(),
                            axis.total_count(),
                        ));
                    }
                }
                return Err(format!(
                    "{scope_label} coverage floor gate failed (ratchet `{floor_const_name}` down when missed counts drop below the floor; pass `--report-only` for inspection): {}",
                    regressed.join(", ")
                ));
            }
            if slack_cap.within_slack(floor, totals) {
                return Ok(());
            }
            let mut excess_slack = Vec::new();
            for &kind in CoverageAxis::members() {
                let axis = totals.axis(kind);
                if slack_cap.exceeds_slack(floor, kind, axis) {
                    let limit = floor.axis_limit(kind);
                    let missed = axis.missed_count();
                    let slack = limit.saturating_sub(missed);
                    excess_slack.push(format!(
                        "{}: {} missed is {} below floor {} (max slack {})",
                        kind.as_str(),
                        missed,
                        slack,
                        limit,
                        slack_cap.axis_cap(kind),
                    ));
                }
            }
            Err(format!(
                "{scope_label} coverage floor slack cap exceeded: tighten `{floor_const_name}` in `xtask/src/coverage.rs` to lock in the coverage improvement (measured missed: regions={}, functions={}, lines={}, branches={}): {}",
                totals.axis(CoverageAxis::Regions).missed_count(),
                totals.axis(CoverageAxis::Functions).missed_count(),
                totals.axis(CoverageAxis::Lines).missed_count(),
                totals.axis(CoverageAxis::Branches).missed_count(),
                excess_slack.join(", ")
            ))
        }
        CoverageMode::Strict => {
            if totals.passes_strict() {
                return Ok(());
            }
            let mut failed = Vec::new();
            for &kind in CoverageAxis::members() {
                let axis = totals.axis(kind);
                if axis.has_misses() {
                    failed.push(format!(
                        "{}: {} missed ({}/{})",
                        kind.as_str(),
                        axis.missed_count(),
                        axis.covered_count(),
                        axis.total_count()
                    ));
                }
            }
            Err(format!(
                "{scope_label} coverage gate failed (pass `--floor` for regression gating or `--report-only` for baseline inspection): {}",
                failed.join(", ")
            ))
        }
    }
}

fn format_report_for(
    title: &str,
    floor_const_name: &str,
    totals: CoverageTotals,
    suite: CoverageSuite,
    mode: CoverageMode,
    toolchain: &CoverageToolchain,
    floor: CoverageFloor,
) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "=== {title} (suite={}, mode={}, toolchain={}) ===",
        suite.as_str(),
        mode.as_str(),
        toolchain.as_str()
    );
    if mode == CoverageMode::Floor {
        let _ = writeln!(
            out,
            "{:<12} {:>10} {:>10} {:>10} {:>12} {:>16}",
            "Axis", "Total", "Covered", "Missed", "Floor", "Cover"
        );
        let _ = writeln!(out, "{}", "-".repeat(75));
        for &kind in CoverageAxis::members() {
            let axis = totals.axis(kind);
            let limit = format!("<= {}", floor.axis_limit(kind));
            let _ = writeln!(
                out,
                "{:<12} {:>10} {:>10} {:>10} {:>12} {:>16}",
                kind.display_name(),
                axis.total_count(),
                axis.covered_count(),
                axis.missed_count(),
                limit,
                axis.format_pct(),
            );
        }
        if floor.can_ratchet(totals) {
            let _ = writeln!(
                out,
                "note: missed counts dropped below floor (regions={}, functions={}, lines={}, branches={}); ratchet `{floor_const_name}` down in `xtask/src/coverage.rs`.",
                totals.axis(CoverageAxis::Regions).missed_count(),
                totals.axis(CoverageAxis::Functions).missed_count(),
                totals.axis(CoverageAxis::Lines).missed_count(),
                totals.axis(CoverageAxis::Branches).missed_count(),
            );
        }
        return out;
    }
    let _ = writeln!(
        out,
        "{:<12} {:>10} {:>10} {:>10} {:>16}",
        "Axis", "Total", "Covered", "Missed", "Cover"
    );
    let _ = writeln!(out, "{}", "-".repeat(62));
    for &kind in CoverageAxis::members() {
        let axis = totals.axis(kind);
        let _ = writeln!(
            out,
            "{:<12} {:>10} {:>10} {:>10} {:>16}",
            kind.display_name(),
            axis.total_count(),
            axis.covered_count(),
            axis.missed_count(),
            axis.format_pct(),
        );
    }
    out
}

fn append_uncovered_files(mut report: String, uncovered: &[String]) -> String {
    if !uncovered.is_empty() {
        report.push_str("Uncovered files:\n");
        for line in uncovered {
            report.push_str(line);
            report.push('\n');
        }
    }
    report
}

#[derive(Debug, Deserialize)]
struct LlvmCovExportDto {
    data: Vec<LlvmCovDataDto>,
}

#[derive(Debug, Deserialize)]
struct LlvmCovDataDto {
    #[serde(default)]
    files: Vec<LlvmCovFileDto>,
    totals: LlvmCovTotalsDto,
}

#[derive(Debug, Deserialize)]
pub(crate) struct LlvmCovFileDto {
    pub(crate) filename: String,
    summary: LlvmCovFileSummaryDto,
}

impl LlvmCovFileDto {
    pub(crate) fn misses(&self) -> [u64; 4] {
        let s = &self.summary;
        [s.regions.missed(), s.functions.missed(), s.lines.missed(), s.branches.missed()]
    }
}

#[derive(Debug, Deserialize)]
struct LlvmCovFileSummaryDto {
    regions: LlvmCovFileAxisDto,
    functions: LlvmCovFileAxisDto,
    lines: LlvmCovFileAxisDto,
    branches: LlvmCovFileAxisDto,
}

#[derive(Debug, Clone, Copy, Deserialize)]
struct LlvmCovFileAxisDto {
    count: u64,
    covered: u64,
    notcovered: Option<u64>,
}

impl LlvmCovFileAxisDto {
    fn missed(self) -> u64 {
        self.notcovered.unwrap_or_else(|| self.count.saturating_sub(self.covered))
    }
}

#[derive(Debug, Deserialize)]
struct LlvmCovTotalsDto {
    regions: LlvmCovAxisDto,
    functions: LlvmCovAxisDto,
    lines: LlvmCovAxisDto,
    branches: LlvmCovAxisDto,
}

#[derive(Debug, Clone, Copy, Deserialize)]
pub(crate) struct LlvmCovAxisDto {
    count: u64,
    covered: u64,
    notcovered: Option<u64>,
}

pub(crate) fn parse_axis_dto(
    raw: LlvmCovAxisDto,
    axis: CoverageAxis,
) -> Result<AxisCounts, String> {
    let key = axis.as_str();
    match raw.notcovered {
        Some(notcovered) => {
            AxisCounts::try_new(raw.count, raw.covered, notcovered).map_err(|err| {
                format!(
                    "invalid `{key}` totals (count={}, covered={}, notcovered={notcovered}): {err}",
                    raw.count, raw.covered,
                )
            })
        }
        None => AxisCounts::from_count_and_covered(raw.count, raw.covered).ok_or_else(|| {
            format!(
                "invalid `{key}` totals: covered ({}) exceeds count ({})",
                raw.covered, raw.count
            )
        }),
    }
}

fn parse_llvm_cov_report(json: &str) -> Result<(CoverageTotals, Vec<String>), String> {
    let report: LlvmCovExportDto = serde_json::from_str(json)
        .map_err(|err| format!("failed to parse llvm-cov JSON summary: {err}"))?;
    if report.data.is_empty() {
        return Err("llvm-cov JSON summary `data` array is empty".to_owned());
    }

    let mut combined = CoverageTotals::default();
    let mut uncovered = Vec::new();
    for entry in report.data {
        let parsed = CoverageTotals::new(
            parse_axis_dto(entry.totals.regions, CoverageAxis::Regions)?,
            parse_axis_dto(entry.totals.functions, CoverageAxis::Functions)?,
            parse_axis_dto(entry.totals.lines, CoverageAxis::Lines)?,
            parse_axis_dto(entry.totals.branches, CoverageAxis::Branches)?,
        );
        combined = combined
            .checked_add(parsed)
            .ok_or_else(|| "llvm-cov coverage totals overflowed u64".to_owned())?;
        for file in entry.files {
            let [regions, functions, lines, branches] = file.misses();
            if (regions | functions | lines | branches) != 0 {
                uncovered.push(format!(
                    "  {}: regions={regions}, functions={functions}, lines={lines}, branches={branches}",
                    file.filename
                ));
            }
        }
    }
    Ok((combined, uncovered))
}

#[cfg(test)]
mod test_support {
    use super::*;

    pub(super) fn build_command_specs(
        toolchain: &str,
        suite: CoverageSuite,
        has_property_binary: bool,
    ) -> (CommandSpec, CommandSpec, CommandSpec) {
        build_command_specs_with(
            OsStr::new("cargo"),
            toolchain,
            suite,
            CoverageCleanMode::Full,
            has_property_binary,
            &[],
        )
    }

    pub(super) fn build_xtask_command_specs(
        toolchain: &str,
        suite: CoverageSuite,
        has_property_binary: bool,
    ) -> (CommandSpec, CommandSpec, CommandSpec) {
        build_xtask_command_specs_with(
            OsStr::new("cargo"),
            toolchain,
            suite,
            CoverageCleanMode::Full,
            has_property_binary,
            &[],
        )
    }

    pub(super) fn evaluate_gate(totals: CoverageTotals, mode: CoverageMode) -> Result<(), String> {
        evaluate_gate_with_floor(totals, mode, WORKSPACE_COVERAGE_FLOOR)
    }

    pub(super) fn evaluate_gate_with_floor(
        totals: CoverageTotals,
        mode: CoverageMode,
        floor: CoverageFloor,
    ) -> Result<(), String> {
        evaluate_gate_with_floor_and_slack(totals, mode, floor, WORKSPACE_COVERAGE_SLACK_CAP)
    }

    pub(super) fn evaluate_gate_with_floor_and_slack(
        totals: CoverageTotals,
        mode: CoverageMode,
        floor: CoverageFloor,
        slack_cap: CoverageSlackCap,
    ) -> Result<(), String> {
        evaluate_gate_for("workspace", "WORKSPACE_COVERAGE_FLOOR", totals, mode, floor, slack_cap)
    }

    pub(super) fn format_report(
        totals: CoverageTotals,
        suite: CoverageSuite,
        mode: CoverageMode,
        toolchain: &CoverageToolchain,
    ) -> String {
        format_report_with_floor(totals, suite, mode, toolchain, WORKSPACE_COVERAGE_FLOOR)
    }

    pub(super) fn format_report_with_floor(
        totals: CoverageTotals,
        suite: CoverageSuite,
        mode: CoverageMode,
        toolchain: &CoverageToolchain,
        floor: CoverageFloor,
    ) -> String {
        format_report_for(
            "WORKSPACE COVERAGE SUMMARY",
            "WORKSPACE_COVERAGE_FLOOR",
            totals,
            suite,
            mode,
            toolchain,
            floor,
        )
    }

    pub(super) fn parse_llvm_cov_totals(json: &str) -> Result<CoverageTotals, String> {
        parse_llvm_cov_report(json).map(|(totals, _)| totals)
    }
}

#[cfg(test)]
#[expect(
    clippy::disallowed_methods,
    reason = "unit tests spawn local /bin/sh helper scripts to write executable fixtures"
)]
#[path = "../tests/unit/coverage.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/coverage.rs"]
mod proptests;
