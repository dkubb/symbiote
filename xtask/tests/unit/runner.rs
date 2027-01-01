use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::ExitStatus;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use super::{
    CargoDiagnosticClass, ChildProcess, GateStepOutcome, ISOLATED_LIB_CHECK_FEATURES,
    NullStdinCommand, UNIFIED_CHECK_FEATURES, collect_isolated_manifest_features,
    collect_manifest_feature_flags, discover_isolated_lib_feature_checks,
    discover_isolated_schemars_test_packages, discover_unified_check_features,
    extract_cargo_compiler_diagnostics, extract_cargo_rendered_messages, format_timeout,
    has_library_crates, plan_test_invocations, read_manifest_file, resolve_rti_mutants_bin,
    rti_env_vars, run_cargo_check_status, run_check, run_check_with, run_deny, run_doc_build,
    run_docs, run_fmt_check, run_fmt_check_with, run_gate_status, run_isolated_check,
    run_isolated_check_with, run_lint, run_lint_with, run_rti, run_rti_with, run_status,
    run_status_with_timeout, run_test, run_test_with, wait_child_with_timeout_inner,
};
use crate::domain::{GATE_REJECTED_EXIT_CODE, GateKind};

static RUNNER_TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

struct RunnerTempDir {
    path: PathBuf,
}

impl RunnerTempDir {
    fn new(label: &str) -> Result<Self, String> {
        let id = RUNNER_TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir()
            .join(format!("symbiote-xtask-runner-{label}-{}-{id}", std::process::id()));
        fs::create_dir_all(&path).map_err(|e| e.to_string())?;
        Ok(Self { path })
    }

    fn write(&self, rel: &str, content: &str) -> Result<PathBuf, String> {
        let target = self.path.join(rel);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        fs::write(&target, content).map_err(|e| e.to_string())?;
        Ok(target)
    }
}

impl Drop for RunnerTempDir {
    fn drop(&mut self) {
        drop(fs::remove_dir_all(&self.path));
    }
}

type EnvPair<'a> = (&'a str, String);

fn fail_on_call_runner(
    fail_on_call: Option<usize>,
) -> impl FnMut(&Path, GateKind, &str, &[&str], &[EnvPair<'_>]) -> Result<(), String> {
    let mut count = 0usize;
    move |_root: &Path, _gate: GateKind, prog: &str, args: &[&str], envs: &[(&str, String)]| {
        count += 1;
        if fail_on_call == Some(count) {
            return Err(format!("injected failure on call #{count} (`{prog}`)"));
        }
        let _ = (args, envs);
        Ok(())
    }
}

#[test]
fn resolves_rti_mutants_bin_from_override_and_sibling_profiles() -> Result<(), String> {
    let dir = RunnerTempDir::new("rti-bin")?;
    let repo = dir.path.join("symbiote");
    fs::create_dir_all(&repo).map_err(|e| e.to_string())?;

    // Explicit non-empty override wins immediately.
    assert_eq!(
        resolve_rti_mutants_bin(&repo, Some("/custom/cargo-verus-mutants".to_owned())),
        Some("/custom/cargo-verus-mutants".to_owned())
    );

    // Root path without parent returns None.
    assert_eq!(resolve_rti_mutants_bin(Path::new("/"), None), None);

    // Blank override falls through to sibling discovery (none present yet).
    assert_eq!(resolve_rti_mutants_bin(&repo, Some("   ".to_owned())), None);

    // Debug sibling found when release is absent.
    let debug_bin = dir.write("verus-mutants/target/debug/cargo-verus-mutants", "")?;
    assert_eq!(
        resolve_rti_mutants_bin(&repo, None),
        Some(debug_bin.to_string_lossy().into_owned())
    );

    // Release sibling takes precedence over debug.
    let release_bin = dir.write("verus-mutants/target/release/cargo-verus-mutants", "")?;
    assert_eq!(
        resolve_rti_mutants_bin(&repo, None),
        Some(release_bin.to_string_lossy().into_owned())
    );

    // `rti_env_vars` always includes PROPTEST_DISABLE_FAILURE_PERSISTENCE and RTI_COVERAGE_TOOLCHAIN.
    let envs = rti_env_vars(&repo);
    assert!(envs.iter().any(|(k, _)| *k == "PROPTEST_DISABLE_FAILURE_PERSISTENCE"));
    assert!(envs.iter().any(|(k, _)| *k == "RTI_COVERAGE_TOOLCHAIN"));
    Ok(())
}

#[test]
fn run_status_and_public_wrappers_handle_spawn_and_exit_errors() -> Result<(), String> {
    let dir = RunnerTempDir::new("status")?;
    let spawn_err = run_status(
        &dir.path,
        GateKind::LocalHelper,
        "/nonexistent/symbiote-missing-program",
        &["--help"],
        &[("TEST_ENV", "1".to_owned())],
    );
    assert!(spawn_err.as_ref().is_err_and(|m| m.contains("failed to spawn")));

    // Nonexistent working directory fails spawn cleanly without executing real tools.
    let missing = Path::new("/nonexistent/symbiote-runner-missing-cwd");
    assert!(run_check(missing).is_err());
    // Library discovery is skipped when the directory is absent, so nothing is spawned.
    assert_eq!(run_isolated_check(missing), Ok(()));
    assert!(run_fmt_check(missing).is_err());
    assert!(run_lint(missing).is_err());
    assert!(run_test(missing).is_err());
    assert!(run_docs(missing).is_err());
    assert!(run_doc_build(missing).is_err());
    assert!(run_deny(missing).is_err());
    assert!(run_rti(missing, false, &[]).is_err());

    // `run_gate_status` distinguishes Passed (0), Rejected (matching exit code), and Err (other/signal).
    let dir = RunnerTempDir::new("gate-status")?;
    assert_eq!(
        run_gate_status(&dir.path, GateKind::LocalHelper, "/bin/sh", &["-c", "exit 0"], &[], 1),
        Ok(GateStepOutcome::Passed)
    );
    assert_eq!(
        run_gate_status(&dir.path, GateKind::LocalHelper, "/bin/sh", &["-c", "exit 1"], &[], 1),
        Ok(GateStepOutcome::Rejected)
    );
    assert!(
        run_gate_status(&dir.path, GateKind::LocalHelper, "/bin/sh", &["-c", "exit 127"], &[], 1)
            .is_err()
    );
    assert!(
        run_gate_status(
            &dir.path,
            GateKind::LocalHelper,
            "/bin/sh",
            &["-c", "kill -TERM $$"],
            &[],
            1
        )
        .is_err()
    );
    assert_eq!(GateStepOutcome::Passed.into_exit_code(), std::process::ExitCode::SUCCESS);
    assert_eq!(
        GateStepOutcome::Rejected.into_exit_code(),
        std::process::ExitCode::from(GATE_REJECTED_EXIT_CODE)
    );
    Ok(())
}

#[test]
fn extract_cargo_compiler_diagnostics_classifies_toolchain_fatal_and_spans() {
    let err_json = r#"{"reason":"compiler-message","message":{"level":"error","message":"mismatched types","code":{"code":"E0308"},"spans":[{"file_name":"src/lib.rs","line_start":12}],"rendered":"error[E0308]: mismatch\n"}}"#;
    let warn_json = r#"{"reason":"compiler-message","message":{"level":"warning","message":"unused","spans":[{"file_name":"src/lib.rs","line_start":3}],"rendered":"warn\n"}}"#;
    let non_compiler_err_json = r#"{"reason":"build-script-executed","message":{"level":"error","spans":[{"file_name":"src/lib.rs","line_start":1}],"rendered":"ignored\n"}}"#;
    let no_msg_json = r#"{"reason":"build-finished","success":false}"#;
    let missing_rendered_json = r#"{"reason":"compiler-message","message":{"level":"error","spans":[{"file_name":"src/lib.rs","line_start":4}]}}"#;
    let sysroot_err_json = r#"{"reason":"compiler-message","message":{"level":"error","message":"can't find crate for `std`","code":{"code":"E0463"},"spans":[{"file_name":"src/lib.rs","line_start":1}],"rendered":"sysroot\n"}}"#;
    let e0514_err_json = r#"{"reason":"compiler-message","message":{"level":"error","message":"found crate `serde` compiled by an incompatible version of rustc","code":{"code":"E0514"},"spans":[{"file_name":"src/lib.rs","line_start":2}],"rendered":"e0514-meta\n"}}"#;
    let e0786_err_json = r#"{"reason":"compiler-message","message":{"level":"error","message":"found invalid metadata files for crate `x`","code":{"code":"E0786"},"spans":[{"file_name":"src/lib.rs","line_start":2}],"rendered":"e0786-meta\n"}}"#;
    let user_e0463_json = r#"{"reason":"compiler-message","message":{"level":"error","message":"can't find crate for `missing_dep`","code":{"code":"E0463"},"spans":[{"file_name":"src/lib.rs","line_start":5}],"rendered":"missing_dep\n"}}"#;
    let null_span_json = r#"{"reason":"compiler-message","message":{"level":"error","message":"bad null span","spans":[null],"rendered":"null-span\n"}}"#;
    let empty_obj_span_json = r#"{"reason":"compiler-message","message":{"level":"error","message":"empty span","spans":[{}],"rendered":"empty-span\n"}}"#;
    let blank_file_span_json = r#"{"reason":"compiler-message","message":{"level":"error","message":"blank file","spans":[{"file_name":"   ","line_start":7}],"rendered":"blank-file\n"}}"#;
    let zero_line_span_json = r#"{"reason":"compiler-message","message":{"level":"error","message":"zero line","spans":[{"file_name":"src/lib.rs","line_start":0}],"rendered":"zero-line\n"}}"#;
    let linker_err_json = r#"{"reason":"compiler-message","message":{"level":"error","message":"linking with `cc` failed","spans":[],"rendered":"link\n"}}"#;
    let disk_full_json = r#"{"reason":"compiler-message","message":{"level":"error","message":"No space left on device","spans":[],"rendered":"disk\n"}}"#;
    assert_eq!(
        extract_cargo_compiler_diagnostics(
            format!("not-json\n{no_msg_json}\n{non_compiler_err_json}\n{warn_json}\n{err_json}\n{missing_rendered_json}\n{sysroot_err_json}\n{e0514_err_json}\n{e0786_err_json}\n{user_e0463_json}\n{null_span_json}\n{empty_obj_span_json}\n{blank_file_span_json}\n{zero_line_span_json}\n{linker_err_json}\n{disk_full_json}\n").as_bytes()
        ),
        vec![
            (CargoDiagnosticClass::SourceError, "error[E0308]: mismatch\n".to_owned()),
            (CargoDiagnosticClass::SourceError, String::new()),
            (CargoDiagnosticClass::ToolchainFatal, "sysroot\n".to_owned()),
            (CargoDiagnosticClass::ToolchainFatal, "e0514-meta\n".to_owned()),
            (CargoDiagnosticClass::ToolchainFatal, "e0786-meta\n".to_owned()),
            (CargoDiagnosticClass::SourceError, "missing_dep\n".to_owned()),
            (CargoDiagnosticClass::Unattributed, "null-span\n".to_owned()),
            (CargoDiagnosticClass::Unattributed, "empty-span\n".to_owned()),
            (CargoDiagnosticClass::Unattributed, "blank-file\n".to_owned()),
            (CargoDiagnosticClass::Unattributed, "zero-line\n".to_owned()),
            (CargoDiagnosticClass::Unattributed, "link\n".to_owned()),
            (CargoDiagnosticClass::Unattributed, "disk\n".to_owned()),
        ]
    );
    assert_eq!(
        extract_cargo_rendered_messages(
            format!("not-json\n{no_msg_json}\n{warn_json}\n{missing_rendered_json}\n").as_bytes()
        ),
        vec!["warn\n".to_owned()]
    );
}

const CHECK_ERR_JSON: &str = r#"{"reason":"compiler-message","message":{"level":"error","message":"mismatched types","code":{"code":"E0308"},"spans":[{"file_name":"src/lib.rs","line_start":12}],"rendered":"error[E0308]: mismatch\n"}}"#;
const CHECK_WARN_JSON: &str = r#"{"reason":"compiler-message","message":{"level":"warning","message":"unused","spans":[{"file_name":"src/lib.rs","line_start":3}],"rendered":"warn\n"}}"#;

type CheckCase<'a> = (&'a str, Vec<(&'a str, String)>, Option<GateStepOutcome>, Vec<&'a str>);

fn assert_cargo_check_cases(dir: &Path, cases: &[CheckCase<'_>]) -> Result<(), String> {
    for (script, envs, expect, expected_err_substrings) in cases {
        let res =
            run_cargo_check_status(dir, GateKind::LocalHelper, "/bin/sh", &["-c", script], envs);
        if let Some(expected) = expect {
            assert_eq!(res, Ok(*expected), "script={script}");
        } else {
            let err =
                res.err().ok_or_else(|| format!("expected Infrastructure Err for {script}"))?;
            let (_, after_status) = err
                .split_once("exited with")
                .ok_or_else(|| format!("infrastructure error missing exit status: {err}"))?;
            for needle in expected_err_substrings {
                assert!(
                    after_status.contains(needle),
                    "expected `{needle}` after status in `{err}`"
                );
            }
        }
    }
    Ok(())
}

#[test]
fn run_cargo_check_status_requires_affirmative_compiler_error_json() -> Result<(), String> {
    let dir = RunnerTempDir::new("cargo-check-json")?;
    let linker_err_json = r#"{"reason":"compiler-message","message":{"level":"error","message":"linking with `cc` failed","spans":[],"rendered":"link\n"}}"#;
    let disk_full_json = r#"{"reason":"compiler-message","message":{"level":"error","message":"No space left on device","spans":[],"rendered":"disk\n"}}"#;
    assert_cargo_check_cases(
        &dir.path,
        &[
            (
                "printf '%s\\n' \"$PAYLOAD\"; echo 'Finished' >&2; exit 0",
                vec![("TEST_CHECK_ENV", "1".to_owned()), ("PAYLOAD", CHECK_WARN_JSON.to_owned())],
                Some(GateStepOutcome::Passed),
                vec![],
            ),
            ("exit 0", vec![], Some(GateStepOutcome::Passed), vec![]),
            (
                "printf '%s\\n' \"$PAYLOAD\"; exit 101",
                vec![("PAYLOAD", format!("{CHECK_ERR_JSON}\n{linker_err_json}"))],
                Some(GateStepOutcome::Rejected),
                vec![],
            ),
            (
                "printf '%s\\n' \"$PAYLOAD\"; exit 101",
                vec![("PAYLOAD", linker_err_json.to_owned())],
                None,
                vec!["link"],
            ),
            (
                "printf '%s\\n' \"$PAYLOAD\"; exit 101",
                vec![("PAYLOAD", disk_full_json.to_owned())],
                None,
                vec!["disk"],
            ),
            (
                "echo 'error: could not execute process rustc' >&2; exit 101",
                vec![],
                None,
                vec!["could not execute process rustc"],
            ),
            (
                "printf '%s\\n' \"$PAYLOAD\"; exit 101",
                vec![("PAYLOAD", CHECK_WARN_JSON.to_owned())],
                None,
                vec![],
            ),
            (
                "printf '%s\\n' \"$PAYLOAD\"; exit 1",
                vec![("PAYLOAD", CHECK_ERR_JSON.to_owned())],
                None,
                vec!["error[E0308]: mismatch"],
            ),
        ],
    )?;
    assert!(
        run_cargo_check_status(
            &dir.path,
            GateKind::LocalHelper,
            "/nonexistent/symbiote-missing-cargo",
            &[],
            &[]
        )
        .is_err()
    );
    Ok(())
}

#[test]
fn run_cargo_check_status_gives_toolchain_fatal_and_invalid_spans_infra_precedence()
-> Result<(), String> {
    let dir = RunnerTempDir::new("cargo-check-toolchain")?;
    let sysroot_err_json = r#"{"reason":"compiler-message","message":{"level":"error","message":"can't find crate for `std`","code":{"code":"E0463"},"spans":[{"file_name":"src/lib.rs","line_start":1}],"rendered":"sysroot\n"}}"#;
    let e0514_err_json = r#"{"reason":"compiler-message","message":{"level":"error","message":"found crate `serde` compiled by an incompatible version of rustc","code":{"code":"E0514"},"spans":[{"file_name":"src/lib.rs","line_start":2}],"rendered":"e0514-meta\n"}}"#;
    let e0786_err_json = r#"{"reason":"compiler-message","message":{"level":"error","message":"found invalid metadata files for crate `x`","code":{"code":"E0786"},"spans":[{"file_name":"src/lib.rs","line_start":2}],"rendered":"e0786-meta\n"}}"#;
    let null_span_json = r#"{"reason":"compiler-message","message":{"level":"error","message":"bad null span","spans":[null],"rendered":"null-span\n"}}"#;
    let empty_obj_span_json = r#"{"reason":"compiler-message","message":{"level":"error","message":"empty span","spans":[{}],"rendered":"empty-span\n"}}"#;
    let blank_file_span_json = r#"{"reason":"compiler-message","message":{"level":"error","message":"blank file","spans":[{"file_name":"   ","line_start":7}],"rendered":"blank-file\n"}}"#;
    let zero_line_span_json = r#"{"reason":"compiler-message","message":{"level":"error","message":"zero line","spans":[{"file_name":"src/lib.rs","line_start":0}],"rendered":"zero-line\n"}}"#;
    assert_cargo_check_cases(
        &dir.path,
        &[
            (
                "printf '%s\\n' \"$PAYLOAD\"; exit 101",
                vec![("PAYLOAD", format!("{sysroot_err_json}\n{CHECK_ERR_JSON}"))],
                None,
                vec!["sysroot", "error[E0308]: mismatch"],
            ),
            (
                "printf '%s\\n' \"$PAYLOAD\"; echo 'cargo abort' >&2; exit 101",
                vec![("PAYLOAD", format!("{e0514_err_json}\n{CHECK_ERR_JSON}"))],
                None,
                vec!["cargo abort", "e0514-meta", "error[E0308]: mismatch"],
            ),
            (
                "printf '%s\\n' \"$PAYLOAD\"; exit 101",
                vec![("PAYLOAD", format!("{e0786_err_json}\n{CHECK_ERR_JSON}"))],
                None,
                vec!["e0786-meta"],
            ),
            (
                "printf '%s\\n' \"$PAYLOAD\"; exit 101",
                vec![(
                    "PAYLOAD",
                    format!(
                        "{null_span_json}\n{empty_obj_span_json}\n{blank_file_span_json}\n{zero_line_span_json}"
                    ),
                )],
                None,
                vec!["null-span", "empty-span", "blank-file", "zero-line"],
            ),
        ],
    )
}

#[test]
fn forwards_fast_without_coverage_or_mutation() {
    let args = ["--fast".to_owned(), "HEAD".to_owned()];
    assert_eq!(
        run_rti_with(Path::new("."), false, &args, "rti", &[], &mut |_, _, _, actual, _| {
            assert_eq!(actual, ["--fast", "HEAD"]);
            Ok(GateStepOutcome::Passed)
        }),
        Ok(GateStepOutcome::Passed)
    );
}

#[test]
fn run_rti_fmt_check_lint_and_test_with_record_and_propagate_failures() -> Result<(), String> {
    let dir = RunnerTempDir::new("with-runners")?;
    dir.write(
        "crates/alpha/Cargo.toml",
        "[package]\nname = \"alpha\"\n[features]\nserde = []\nschemars = []\n",
    )?;
    dir.write("crates/alpha/src/lib.rs", "")?;
    dir.write("crates/alpha/tests/schema_tests.rs", "")?;

    // `run_rti_with` with and without `--all-functions`.
    let mut rti_seen: Vec<Vec<String>> = Vec::new();
    assert_eq!(
        run_rti_with(
            &dir.path,
            false,
            &["--extra".to_owned()],
            "rti-bin",
            &[("K", "V".to_owned())],
            &mut |_, gate, prog, args, envs| {
                assert_eq!(gate, GateKind::Mutation);
                assert_eq!(prog, "rti-bin");
                assert_eq!(envs, &[("K", "V".to_owned())]);
                rti_seen.push(args.iter().map(|s| (*s).to_owned()).collect());
                Ok(GateStepOutcome::Passed)
            },
        ),
        Ok(GateStepOutcome::Passed)
    );
    assert_eq!(
        run_rti_with(&dir.path, true, &[], "rti-bin", &[], &mut |_, gate, _, args, _| {
            assert_eq!(gate, GateKind::Mutation);
            rti_seen.push(args.iter().map(|s| (*s).to_owned()).collect());
            Ok(GateStepOutcome::Rejected)
        }),
        Ok(GateStepOutcome::Rejected)
    );
    assert_eq!(
        rti_seen,
        vec![
            vec!["--coverage".to_owned(), "--mutate".to_owned(), "--extra".to_owned()],
            vec!["--coverage".to_owned(), "--mutate".to_owned(), "--all-functions".to_owned()],
        ]
    );

    // `run_fmt_check_with` ok + fail at steps 1 and 2.
    assert_eq!(run_fmt_check_with(&dir.path, &mut fail_on_call_runner(None)), Ok(()));
    assert!(run_fmt_check_with(&dir.path, &mut fail_on_call_runner(Some(1))).is_err());
    assert!(run_fmt_check_with(&dir.path, &mut fail_on_call_runner(Some(2))).is_err());

    // `run_check_with` on empty repo (no features) and populated repo (with features + isolated libs).
    let gate_runner = |fail_at: Option<usize>, reject_at: Option<usize>| {
        let mut count = 0usize;
        move |_root: &Path,
              _gate: GateKind,
              _prog: &str,
              _args: &[&str],
              _envs: &[(&str, String)]| {
            count += 1;
            if fail_at == Some(count) {
                Err(format!("forced failure at step {count}"))
            } else if reject_at == Some(count) {
                Ok(GateStepOutcome::Rejected)
            } else {
                Ok(GateStepOutcome::Passed)
            }
        }
    };
    let empty = RunnerTempDir::new("empty-check")?;
    assert_eq!(
        run_check_with(&empty.path, &mut gate_runner(None, None)),
        Ok(GateStepOutcome::Passed)
    );
    assert_eq!(
        run_check_with(&dir.path, &mut gate_runner(None, None)),
        Ok(GateStepOutcome::Passed)
    );
    for step in 1..=5 {
        assert!(run_check_with(&dir.path, &mut gate_runner(Some(step), None)).is_err());
        assert_eq!(
            run_check_with(&dir.path, &mut gate_runner(None, Some(step))),
            Ok(GateStepOutcome::Rejected)
        );
    }

    // `run_isolated_check_with` type-checks one feature at a time and nothing else.
    let mut isolated = Vec::new();
    assert_eq!(
        run_isolated_check_with(&dir.path, &mut |_, gate, _, args, _| {
            assert_eq!(gate, GateKind::Check);
            isolated.push(args.join(" "));
            Ok(())
        }),
        Ok(())
    );
    assert_ne!(isolated, Vec::<String>::new());
    assert!(isolated.iter().all(|cmd| cmd.contains("--lib --no-default-features --features")));
    assert!(run_isolated_check_with(&dir.path, &mut fail_on_call_runner(Some(1))).is_err());

    // `run_lint_with` ok + failure.
    assert_eq!(run_lint_with(&dir.path, &mut fail_on_call_runner(None)), Ok(()));
    assert!(run_lint_with(&dir.path, &mut fail_on_call_runner(Some(1))).is_err());

    // `run_test_with` ok + failure.
    assert_eq!(run_test_with(&dir.path, &mut fail_on_call_runner(None)), Ok(()));
    assert!(run_test_with(&dir.path, &mut fail_on_call_runner(Some(1))).is_err());

    // `has_library_crates` true vs false and `plan_test_invocations` with libs + no unified features.
    assert!(has_library_crates(&dir.path));
    assert!(!has_library_crates(&empty.path));
    let docs_only = plan_test_invocations(&[], &[], true);
    assert!(docs_only.iter().any(|cmd| cmd == &["test", "--workspace", "--doc"]));
    assert!(!docs_only.iter().any(|cmd| cmd.iter().any(|arg| arg == "--features")));

    Ok(())
}

#[test]
fn run_test_with_telemetry_enforces_junit_profile_contracts() -> Result<(), String> {
    let dir = RunnerTempDir::new("test-telemetry-junit")?;
    dir.write("crates/alpha/Cargo.toml", "[package]\nname = \"alpha\"\n[features]\nserde = []\n")?;
    dir.write("crates/alpha/src/lib.rs", "pub fn alpha() {}\n")?;

    let telem_out = dir.path.join("telem-out");
    let fixed_junit =
        crate::ci_telemetry::nextest_junit_path(&dir.path, false, Some(OsStr::new("ci")));
    fs::create_dir_all(&fixed_junit)
        .map_err(|err| format!("failed to create junit blocker dir: {err}"))?;
    let mut rec = crate::ci_telemetry::CiTelemetryRecorder::start_with(
        &dir.path,
        "ci",
        Some(&telem_out),
        |_| Ok(("1".repeat(40), "2".repeat(40))),
        crate::ci_telemetry::WorkflowMetadata::default,
    )?;
    assert!(
        super::run_test_with_telemetry(
            &dir.path,
            &mut fail_on_call_runner(None),
            &mut rec,
            Some(OsStr::new("ci")),
        )
        .is_err()
    );
    drop(fs::remove_dir(&fixed_junit));
    // Under `ci`, passing without producing `junit.xml` fails closed; under `default`, it succeeds.
    assert!(
        super::run_test_with_telemetry(
            &dir.path,
            &mut fail_on_call_runner(None),
            &mut rec,
            Some(OsStr::new("ci")),
        )
        .is_err()
    );
    assert_eq!(
        super::run_test_with_telemetry(
            &dir.path,
            &mut fail_on_call_runner(None),
            &mut rec,
            Some(OsStr::new("default")),
        ),
        Ok(())
    );
    Ok(())
}

#[test]
fn discovery_helpers_cover_skip_parse_missing_name_and_io_error_paths() -> Result<(), String> {
    let dir = RunnerTempDir::new("discover-errors")?;
    // Empty workspace returns empty vectors cleanly.
    assert_eq!(discover_unified_check_features(&dir.path), Ok(Vec::new()));
    assert_eq!(discover_isolated_lib_feature_checks(&dir.path), Ok(Vec::new()));
    assert_eq!(discover_isolated_schemars_test_packages(&dir.path), Ok(Vec::new()));

    // Non-manifest directory and bin-only crate are skipped cleanly.
    dir.write("crates/no-manifest/README.md", "hi")?;
    dir.write(
        "crates/bin-only/Cargo.toml",
        "[package]\nname = \"bin-only\"\n[features]\nserde = []\n",
    )?;
    dir.write("crates/bin-only/src/main.rs", "fn main() {}\n")?;
    assert_eq!(discover_isolated_lib_feature_checks(&dir.path), Ok(Vec::new()));
    assert_eq!(discover_isolated_schemars_test_packages(&dir.path), Ok(Vec::new()));
    assert_eq!(discover_unified_check_features(&dir.path), Ok(vec!["bin-only/serde".to_owned()]));

    // Invalid TOML triggers error in `collect_*` and in `run_check_with` / `run_lint_with` / `run_test_with`.
    assert!(collect_isolated_manifest_features("[bad", ISOLATED_LIB_CHECK_FEATURES).is_err());
    assert!(collect_manifest_feature_flags("[bad", UNIFIED_CHECK_FEATURES).is_err());
    assert!(read_manifest_file(&dir.path.join("missing/Cargo.toml")).is_err());

    // Bad schema manifest (invalid TOML and missing package name).
    let bad_schema = RunnerTempDir::new("bad-schema")?;
    bad_schema.write("crates/broken/Cargo.toml", "[bad")?;
    bad_schema.write("crates/broken/tests/schema_tests.rs", "")?;
    assert!(discover_isolated_schemars_test_packages(&bad_schema.path).is_err());
    assert!(
        run_check_with(&bad_schema.path, &mut |_, _, _, _, _| Ok(GateStepOutcome::Passed)).is_err()
    );
    assert!(run_lint_with(&bad_schema.path, &mut fail_on_call_runner(None)).is_err());
    assert!(run_test_with(&bad_schema.path, &mut fail_on_call_runner(None)).is_err());

    // Valid unified feature discovery, then failing `discover_isolated_lib_feature_checks`
    // (unnamed lib crate with serde) and failing `discover_isolated_schemars_test_packages`.
    let unnamed_schema = RunnerTempDir::new("unnamed-schema")?;
    unnamed_schema.write("crates/unnamed/Cargo.toml", "[features]\nschemars = []\n")?;
    unnamed_schema.write("crates/unnamed/tests/schema_tests.rs", "")?;
    assert!(
        discover_isolated_schemars_test_packages(&unnamed_schema.path)
            .as_ref()
            .is_err_and(|m| m.contains("missing package name"))
    );

    // Valid unified features (no unified feature on unnamed crate), failing isolated schemars in `run_test_with`:
    // Notice `schemars` IS in `UNIFIED_CHECK_FEATURES`, so give the crate a non-schemars feature?
    // Actually `discover_unified_check_features` fails on missing package name too!
    // To hit `discover_isolated_schemars_test_packages(...)?` in `run_test_with` AND
    // `discover_isolated_lib_feature_checks(...)?` in `run_check_with`, use a crate with valid
    // `Cargo.toml` for unified check and unreadable dir/manifest or invalid schema_tests manifest.
    let bad_lib = RunnerTempDir::new("bad-lib-iso")?;
    bad_lib.write("crates/broken-lib/Cargo.toml", "[bad")?;
    bad_lib.write("crates/broken-lib/src/lib.rs", "")?;
    assert!(discover_isolated_lib_feature_checks(&bad_lib.path).is_err());
    assert!(run_isolated_check(&bad_lib.path).is_err());
    // `run_test_with`: crate without schema_tests skips schemars discovery and fails unified check.
    assert!(run_test_with(&bad_lib.path, &mut fail_on_call_runner(None)).is_err());

    // `run_check_with`: unified check succeeds on step 2, then mutating the fixture causes
    // `discover_isolated_lib_feature_checks` to fail.
    let race_check = RunnerTempDir::new("race-check")?;
    race_check.write(
        "crates/alpha/Cargo.toml",
        "[package]\nname = \"alpha\"\n[features]\nserde = []\n",
    )?;
    race_check.write("crates/alpha/src/lib.rs", "")?;
    let mut step_count = 0usize;
    let iso_err = run_check_with(&race_check.path, &mut |root, gate, _, _, _| {
        assert_eq!(gate, GateKind::Check);
        step_count += 1;
        if step_count == 2 {
            fs::write(root.join("crates/alpha/Cargo.toml"), "[bad").map_err(|e| e.to_string())?;
        }
        Ok(GateStepOutcome::Passed)
    });
    assert!(iso_err.is_err());

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;

        let unreadable = RunnerTempDir::new("unreadable-crates")?;
        let manifest =
            unreadable.write("crates/demo/Cargo.toml", "[package]\nname = \"demo\"\n")?;
        unreadable.write("crates/demo/src/lib.rs", "")?;
        unreadable.write("crates/demo/tests/schema_tests.rs", "")?;
        fs::set_permissions(&manifest, fs::Permissions::from_mode(0o000))
            .map_err(|e| e.to_string())?;
        let r1 = discover_unified_check_features(&unreadable.path);
        let r2 = discover_isolated_lib_feature_checks(&unreadable.path);
        let r3 = discover_isolated_schemars_test_packages(&unreadable.path);
        fs::set_permissions(&manifest, fs::Permissions::from_mode(0o644))
            .map_err(|e| e.to_string())?;
        assert!(r1.as_ref().is_err_and(|m| m.contains("failed to read")));
        assert!(r2.as_ref().is_err_and(|m| m.contains("failed to read")));
        assert!(r3.as_ref().is_err_and(|m| m.contains("failed to read")));

        let crates_dir = unreadable.path.join("crates");
        fs::set_permissions(&crates_dir, fs::Permissions::from_mode(0o000))
            .map_err(|e| e.to_string())?;
        let d1 = discover_unified_check_features(&unreadable.path);
        let d2 = discover_isolated_lib_feature_checks(&unreadable.path);
        let d3 = discover_isolated_schemars_test_packages(&unreadable.path);
        fs::set_permissions(&crates_dir, fs::Permissions::from_mode(0o755))
            .map_err(|e| e.to_string())?;
        assert!(d1.as_ref().is_err_and(|m| m.contains("failed to read")));
        assert!(d2.as_ref().is_err_and(|m| m.contains("failed to read")));
        assert!(d3.as_ref().is_err_and(|m| m.contains("failed to read")));
    }

    Ok(())
}

/// Return the body of every `not(...)`, `cfg!(...)`, or ignoring `cfg_attr(...)` that
/// mentions one of `features`, because each can drop or change a test when it is on.
fn feature_off_dependencies(source: &str, features: &[&str]) -> Vec<String> {
    let compact: String = source.chars().filter(|ch| !ch.is_whitespace()).collect();
    let mut found = Vec::new();
    for opener in ["not(", "cfg!(", "cfg_attr("] {
        for (start, open) in compact.match_indices(opener) {
            let body = &compact[start + open.len()..];
            let mut depth = 1usize;
            let end = body.find(|ch: char| {
                match ch {
                    '(' => depth += 1,
                    ')' => depth -= 1,
                    _ => {}
                }
                depth == 0
            });
            let inner = &body[..end.unwrap_or(body.len())];
            let names_feature =
                features.iter().any(|name| inner.contains(&format!("feature=\"{name}\"")));
            if names_feature && (opener != "cfg_attr(" || inner.contains(",ignore")) {
                found.push(inner.to_owned());
            }
        }
    }
    found
}

fn collect_rust_sources(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), String> {
    for entry in fs::read_dir(dir).map_err(|e| e.to_string())? {
        let path = entry.map_err(|e| e.to_string())?.path();
        if path.is_dir() {
            collect_rust_sources(&path, out)?;
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            out.push(path);
        }
    }
    Ok(())
}

#[test]
fn no_code_or_test_depends_on_a_unified_feature_being_off() -> Result<(), String> {
    // `plan_test_invocations` runs the workspace tests once, with the unified features on.
    // That is only complete while no code or test is compiled solely when one of them is off.
    for dependent in [
        "#[cfg(all(test, not(\n feature = \"serde\")))]",
        "#[cfg(not(any(unix, feature = \"serde\")))]",
        "if cfg!(feature = \"serde\") { 1 } else { 2 }",
        "#[cfg_attr(feature = \"serde\", ignore)]",
    ] {
        assert_ne!(feature_off_dependencies(dependent, &["serde"]), Vec::<String>::new());
    }
    for independent in [
        "#[cfg(all(not(unix), feature = \"serde\"))]",
        "#[cfg_attr(feature = \"serde\", derive(Clone))]",
        "#[cfg(not(feature = \"sim\"))]",
    ] {
        assert_eq!(feature_off_dependencies(independent, &["serde"]), Vec::<String>::new());
    }

    let root = crate::resolve_repo_root()?;
    let mut sources = Vec::new();
    collect_rust_sources(&root.join("crates"), &mut sources)?;
    collect_rust_sources(&root.join("apps"), &mut sources)?;
    assert_ne!(sources, Vec::<PathBuf>::new());
    for path in sources {
        let source = fs::read_to_string(&path).map_err(|e| e.to_string())?;
        assert_eq!(
            feature_off_dependencies(&source, UNIFIED_CHECK_FEATURES),
            Vec::<String>::new(),
            "{} has code or a test that the unified test build would skip",
            path.display()
        );
    }
    Ok(())
}

struct FailingChildProcess {
    killed: bool,
}

impl ChildProcess for FailingChildProcess {
    fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        Err(io::Error::other("simulated try_wait failure"))
    }

    fn kill_and_reap(&mut self) -> Result<(), String> {
        self.killed = true;
        Err("descendants may still be running".to_owned())
    }
}

#[test]
fn removes_inherited_git_repository_locations_from_subprocesses() {
    let command = NullStdinCommand::new("sh", GateKind::LocalHelper).build_command();
    let expected = [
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
        crate::ci_telemetry::CI_TELEMETRY_DIR_ENV,
    ];
    assert_eq!(
        command.get_envs().collect::<BTreeMap<_, _>>(),
        BTreeMap::from(expected.map(|key| (OsStr::new(key), None)))
    );

    let command = NullStdinCommand::new("git", GateKind::LocalHelper)
        .env("GIT_DIR", "explicit.git")
        .build_command();
    assert_eq!(
        command.get_envs().find(|(key, _)| *key == "GIT_DIR"),
        Some((OsStr::new("GIT_DIR"), Some(OsStr::new("explicit.git"))))
    );
}

#[test]
fn timeout_and_null_stdin_command_kill_hanging_subprocesses_and_handle_errors() -> Result<(), String>
{
    assert_eq!(format_timeout(Duration::from_secs(60)), "60s");
    assert_eq!(format_timeout(Duration::from_millis(50)), "50ms");

    let mut failing_child = FailingChildProcess { killed: false };
    let wait_err = wait_child_with_timeout_inner(
        &mut failing_child,
        "fake-gate",
        Duration::from_secs(1),
        Duration::from_millis(5),
    );
    assert!(failing_child.killed, "wait error must kill and reap child");
    assert!(wait_err.as_ref().is_err_and(|m| m.contains("failed while waiting for `fake-gate`")
        && m.contains("simulated try_wait failure")
        && m.ends_with("\ndescendants may still be running")));

    let dir = RunnerTempDir::new("timeout-and-stdin")?;

    // Fast status and output invocations succeed with Stdio::null() stdin.
    let status = NullStdinCommand::new("true", GateKind::LocalHelper)
        .current_dir(&dir.path)
        .suppress_stdio()
        .run_status("failed to spawn `true`")?;
    assert!(status.success());

    let out = NullStdinCommand::new("sh", GateKind::LocalHelper)
        .current_dir(&dir.path)
        .args(["-c", "if read -r line; then echo \"got:$line\"; else echo 'eof'; fi"])
        .run_output("failed to spawn `sh`")?;
    assert!(out.status.success());
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "eof");

    // Hanging status subprocess is killed & reaped and error names the program.
    #[cfg(unix)]
    {
        let pid_file = dir.path.join("hanging-child.pid");
        let status_timeout_err = run_status_with_timeout(
            &dir.path,
            "sh",
            &["-c", "printf '%s' \"$$\" > \"$1\"; exec sleep 10", "_", &pid_file.to_string_lossy()],
            &[],
            Duration::from_millis(1500),
        );
        assert!(
            status_timeout_err.as_ref().is_err_and(
                |m| m.contains("exec sleep 10") && m.contains("did not end within 1500ms")
            ),
            "unexpected status timeout error: {status_timeout_err:?}"
        );
        let pid = fs::read_to_string(&pid_file).map_err(|e| e.to_string())?;
        let pid_trimmed = pid.trim();
        assert!(!pid_trimmed.is_empty(), "expected hanging child to record its PID before timeout");
        let still_alive = NullStdinCommand::new("kill", GateKind::LocalHelper)
            .args(["-0", pid_trimmed])
            .suppress_stdio()
            .run_status("failed to probe timed-out child PID")?;
        assert!(
            !still_alive.success(),
            "timed-out child process {pid_trimmed} must be killed and reaped"
        );
    }

    // Hanging captured-output subprocess is killed & reaped and error names the program.
    let output_timeout_err = NullStdinCommand::new("sh", GateKind::LocalHelper)
        .current_dir(&dir.path)
        .args(["-c", "exec sleep 10"])
        .run_output_with_timeout("failed to spawn `sh`", Duration::from_millis(40));
    assert!(
        output_timeout_err.as_ref().is_err_and(
            |m| m.contains("sh -c exec sleep 10") && m.contains("did not end within 40ms")
        ),
        "unexpected output timeout error: {output_timeout_err:?}"
    );

    // Real `mado` via `run_docs` still catches Markdown lint errors with empty stdin,
    // and passes on clean Markdown files.
    let bad_md_dir = RunnerTempDir::new("mado-bad-md")?;
    bad_md_dir.write("bad.md", "# Heading\n\n### Skipped level\n")?;
    let bad_docs = run_docs(&bad_md_dir.path);
    assert!(
        bad_docs.as_ref().is_err_and(|m| m.contains("mado check .")),
        "expected real mado check to fail on MD001 with empty stdin, got: {bad_docs:?}"
    );

    let ok_md_dir = RunnerTempDir::new("mado-ok-md")?;
    ok_md_dir.write("good.md", "# Heading\n\nClean paragraph.\n")?;
    assert_eq!(run_docs(&ok_md_dir.path), Ok(()));
    Ok(())
}

#[test]
fn discovers_and_signals_descendants_until_the_tree_stabilizes() {
    super::timeout_support::check_process_scans(100);
}

#[test]
fn kills_children_and_grandchildren_on_timeout() -> Result<(), String> {
    super::timeout_support::check_tree_timeout()
}

#[test]
fn caps_output_drain_and_preserves_both_timeout_tails() -> Result<(), String> {
    super::timeout_support::check_output_limits("fixed")
}

#[test]
fn captures_large_output_from_reopened_pipes() -> Result<(), String> {
    super::timeout_support::check_large_output()
}

#[test]
fn stops_reading_on_io_error_or_after_capture_is_dropped() {
    super::timeout_support::check_reader_errors(b'x');
}

#[test]
fn output_tail_redacts_urls_before_truncating_large_buffers() {
    let mut raw =
        "stdout https://x-access-token:ghp_stdout111@github.com/dkubb/symbiote.git?tok=q1\n"
            .repeat(1024);
    raw.push_str("1234567890123456789012345");
    // Verify the raw 64 KiB cut lands inside the userinfo (after `https://`, before the secret),
    // so truncating before redacting would leak `ghp_stdout111`.
    let raw_cut = &raw[raw.len() - super::OUTPUT_TAIL_BYTES..];
    assert!(
        raw_cut.starts_with("ccess-token:ghp_stdout111@"),
        "expected raw 64 KiB cut inside userinfo after `://`, got: {:?}",
        &raw_cut[..32]
    );
    let tail = super::output_tail(raw.as_bytes());
    assert!(tail.len() <= super::OUTPUT_TAIL_BYTES);
    assert!(tail.contains("https://<redacted>@github.com/dkubb/symbiote.git"));
    assert!(!tail.contains("ghp_stdout111"), "output_tail leaked secret across 64 KiB boundary");
    assert!(!tail.contains("tok=q1"), "output_tail leaked query secret across 64 KiB boundary");
    assert!(tail.ends_with("1234567890123456789012345"));
}
