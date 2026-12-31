#![expect(
    clippy::disallowed_methods,
    reason = "tests exercise real OS clocks, threads, or subprocess fixtures"
)]

use std::process::Command;

#[test]
fn xtask_binary_prints_usage_when_invoked_without_arguments() -> Result<(), String> {
    let output = Command::new(env!("CARGO_BIN_EXE_xtask"))
        .output()
        .map_err(|err| format!("failed to run xtask binary: {err}"))?;
    assert!(!output.status.success(), "expected `xtask` with no args to exit non-zero");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("Usage: cargo xtask <command>"), "unexpected stderr: {stderr}");
    assert!(stderr.contains("verify [--check <NAME>]"), "missing verify usage: {stderr}");
    assert!(
        stderr.contains("gate [--base <REV>] [--level provisional|publishable|pre-push]"),
        "missing gate usage: {stderr}"
    );
    assert!(stderr.contains("ci-fail-fast --run-id <ID>"), "missing ci-fail-fast usage: {stderr}");
    Ok(())
}

#[test]
fn xtask_binary_supports_verify_check_and_refuses_unknown_or_stray_args() -> Result<(), String> {
    let ok_out = Command::new(env!("CARGO_BIN_EXE_xtask"))
        .args(["verify", "--check", "check_no_python"])
        .output()
        .map_err(|err| format!("failed to run xtask verify --check: {err}"))?;
    assert!(
        ok_out.status.success(),
        "expected single verify check to pass: stderr={}",
        String::from_utf8_lossy(&ok_out.stderr)
    );
    let stdout = String::from_utf8_lossy(&ok_out.stdout);
    assert!(stdout.contains("verify: passed check_no_python"), "unexpected stdout: {stdout}");

    let bad_check = Command::new(env!("CARGO_BIN_EXE_xtask"))
        .args(["verify", "--check", "no-such-check"])
        .output()
        .map_err(|err| format!("failed to run xtask verify unknown check: {err}"))?;
    assert!(!bad_check.status.success());
    let bad_check_stderr = String::from_utf8_lossy(&bad_check.stderr);
    assert!(
        bad_check_stderr.contains("no-such-check") && bad_check_stderr.contains("check_no_python"),
        "unexpected stderr: {bad_check_stderr}"
    );

    let bad_extra = Command::new(env!("CARGO_BIN_EXE_xtask"))
        .args(["check", "--unexpected"])
        .output()
        .map_err(|err| format!("failed to run xtask check extra arg: {err}"))?;
    assert!(!bad_extra.status.success());
    let bad_extra_stderr = String::from_utf8_lossy(&bad_extra.stderr);
    assert!(
        bad_extra_stderr.contains("does not accept extra arguments")
            && bad_extra_stderr.contains("--unexpected"),
        "unexpected stderr: {bad_extra_stderr}"
    );
    Ok(())
}

#[cfg(unix)]
fn lockfile(name: &str, version: &str) -> String {
    format!("version = 4\n\n[[package]]\nname = '{name}'\nversion = '{version}'\n")
}

#[cfg(unix)]
fn write_stale_package(dir: &std::path::Path, name: &str) -> std::io::Result<()> {
    use std::fs;

    fs::create_dir_all(dir.join("src"))?;
    fs::write(dir.join("Cargo.toml"), format!("[package]\nname = '{name}'\nversion = '0.1.0'\n"))?;
    fs::write(dir.join("Cargo.lock"), lockfile(name, "0.0.0"))?;
    fs::write(dir.join("src/lib.rs"), "pub fn old() {}\n")
}

/// Commands of xtask replay saved failures of property tests, as when started
/// by hand; other commands do not. A stand-in for cargo checks its own call and
/// tells what the first command of `ci` received.
#[cfg(unix)]
fn check_replay(mut xtask: Command, tools: &std::path::Path) -> std::io::Result<()> {
    use std::fs;
    use std::os::unix::fs::PermissionsExt as _;

    fs::create_dir(tools)?;
    let cargo = tools.join("cargo");
    fs::write(
        &cargo,
        r#"#!/bin/sh
[ "$1" = metadata ] && exec test "$PROPTEST_DISABLE_FAILURE_PERSISTENCE" = 1
echo "error: persistence ${PROPTEST_DISABLE_FAILURE_PERSISTENCE-unchanged}" >&2
exit 1
"#,
    )?;
    fs::set_permissions(&cargo, fs::Permissions::from_mode(0o755))?;
    let path = std::env::var("PATH").unwrap_or_default();

    let out = xtask
        .args(["gate", "--level=pre-push", "--base=HEAD"])
        .env("PATH", format!("{}:{path}", tools.display()))
        .output()?;

    let error = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success());
    assert!(error.contains("ci: error: persistence unchanged"), "{error}");
    Ok(())
}

/// Run the already-built binary in a different repository. The RTI fixture
/// validates the environment and arguments it actually receives.
#[cfg(unix)]
fn check_gate(package: &str) -> std::io::Result<()> {
    use std::fs;
    use std::os::unix::fs::PermissionsExt as _;

    let temp = std::env::temp_dir().join(format!("gate-cli-{}-{package}", std::process::id()));
    fs::create_dir(&temp)?;
    let dir = temp.join("repo");
    write_stale_package(&dir, package)?;
    write_stale_package(&dir.join("xtask"), "xtask")?;
    fs::write(dir.join("rust-toolchain.toml"), include_str!("../../../rust-toolchain.toml"))?;
    fs::create_dir_all(dir.join(".tools/verus-x86-linux"))?;
    fs::write(dir.join(".tools/verus-x86-linux/cargo-verus"), "")?;
    let rti = dir.join("rti");
    fs::write(
        &rti,
        r#"#!/bin/sh
set -eu
test -z "${CARGO_TARGET_DIR+x}"
test "$PROPTEST_DISABLE_FAILURE_PERSISTENCE" = 1
test "$CARGO_TERM_COLOR" = never
test "$NO_COLOR" = 1
test "${PATH%%:*}" = "$VERUS_BIN_DIR"
test -f "$VERUS_BIN_DIR/cargo-verus"
test "$VERUS_Z3_PATH" = "$VERUS_BIN_DIR/z3"
test "$*" = "--jobs 4 --fail-fast --json $(git rev-parse HEAD^).. --fast"
echo "$REPORT"
"#,
    )?;
    fs::set_permissions(&rti, fs::Permissions::from_mode(0o755))?;
    let git = |args: &[&str]| -> std::io::Result<()> {
        let out = Command::new("git")
            .current_dir(&dir)
            .args([
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.org",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .output()?;
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        Ok(())
    };
    git(&["init", "-q"])?;
    git(&["add", "."])?;
    git(&["commit", "-qm", "Fixture base"])?;

    let xtask = || {
        let mut command = Command::new(env!("CARGO_BIN_EXE_xtask"));
        command
            .current_dir(&dir)
            .env("TMPDIR", &temp)
            .env("CARGO_TERM_COLOR", "always")
            .env_remove("PROPTEST_DISABLE_FAILURE_PERSISTENCE");
        command
    };
    for (path, name) in [("Cargo.lock", package), ("xtask/Cargo.lock", "xtask")] {
        let failed = xtask().args(["gate", "--level=pre-push", "--base=HEAD"]).output()?;

        assert_gate_failure(&failed, &format!("{path}: error:"))?;
        assert_eq!(failed.stdout, b"gate level: pre-push\n");
        git(&["diff", "--exit-code", "HEAD"])?;
        fs::write(dir.join(path), lockfile(name, "0.1.0"))?;
        git(&["commit", "-qam", "Update lockfile"])?;
    }

    check_replay(xtask(), &temp.join("bin"))?;

    fs::write(dir.join("src/lib.rs"), "pub fn new() {}\n")?;
    git(&["commit", "-qam", "Fixture change"])?;
    let mut gate = xtask();
    gate.args(["gate", "--level", "provisional", "--base", "HEAD^"])
        .env_remove("RUSTUP_TOOLCHAIN")
        .env("CARGO_TARGET_DIR", dir.join("unwanted"))
        .env("RTI_BIN", &rti)
        .env("REPORT", r#"{"status":"passed","scope":[{"file":"src/lib.rs","function":"new"}],"tests":{"passed":true,"unit_tests":1,"property_tests":1}}"#);
    let output = gate.output()?;

    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "gate level: provisional\nforbidden additions passed\nfmt-check passed\nrti --fast passed\n"
    );
    assert!(!dir.join("unwanted").exists());
    git(&["diff", "--exit-code", "HEAD"])?;
    // A successful process exit alone cannot certify an incomplete RTI run.
    gate.env("REPORT", r#"{"status":"incomplete","error":"watch failed"}"#);
    assert_gate_failure(&gate.output()?, "rti --fast: incomplete watch failed")?;
    for (argument, reason) in [
        ("--level=unknown", "arguments: expected --level provisional, publishable or pre-push"),
        ("--base=missing", "diff"),
    ] {
        let failed = xtask().args(["gate", argument]).output()?;
        assert_gate_failure(&failed, reason)?;
    }
    gate.env("RTI_BIN", dir.join("missing-rti"));
    assert_gate_failure(&gate.output()?, "cannot run rti")?;

    // Deleting the manifest must not redirect a trusted gate to its build tree.
    git(&["branch", "fixture-base"])?;
    fs::remove_file(dir.join("xtask/Cargo.toml"))?;
    fs::write(dir.join("src/lib.rs"), "unsafe fn forbidden() {}\n")?;
    let out = xtask().args(["gate", "--base", "fixture-base"]).output()?;
    assert_gate_failure(&out, "src/lib.rs:1 adds unsafe")?;
    fs::remove_dir_all(temp)?;
    Ok(())
}

#[cfg(unix)]
fn assert_gate_failure(out: &std::process::Output, reason: &str) -> std::io::Result<()> {
    assert!(!out.status.success());
    assert!(out.stdout.len() + out.stderr.len() <= 1_400);
    assert!(!String::from_utf8_lossy(&out.stdout).contains("passed"));
    let error = String::from_utf8_lossy(&out.stderr);
    assert!(error.contains(reason), "{error}");
    std::fs::remove_file(error.trim().rsplit_once("full output: ").unwrap().1)
}

#[cfg(unix)]
#[test]
fn xtask_binary_runs_the_gate_in_the_callers_worktree() -> std::io::Result<()> {
    check_gate("fixture")
}

mod proptests {
    use std::process::Command;

    use proptest::prelude::*;

    #[cfg(unix)]
    proptest! {
        #![proptest_config(ProptestConfig::with_cases(2))]

        #[test]
        fn xtask_binary_keeps_the_gate_independent_of_the_callers_build_directory(package in "pkg[a-z]{1,10}") {
            super::check_gate(&package).map_err(|err| TestCaseError::fail(err.to_string()))?;
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(4))]

        #[test]
        fn xtask_binary_rejects_empty_and_unknown_commands_with_usage(
            bad_cmd in "[a-z]{3,10}-unknown-[0-9]{1,4}",
        ) {
            let empty_out = Command::new(env!("CARGO_BIN_EXE_xtask")).output();
            prop_assert!(empty_out.is_ok());
            if let Ok(out) = empty_out {
                prop_assert!(!out.status.success());
                let stderr = String::from_utf8_lossy(&out.stderr);
                prop_assert!(stderr.contains("Usage: cargo xtask <command>"));
            }

            let bad_out = Command::new(env!("CARGO_BIN_EXE_xtask")).arg(&bad_cmd).output();
            prop_assert!(bad_out.is_ok());
            if let Ok(out) = bad_out {
                prop_assert!(!out.status.success());
                let stderr = String::from_utf8_lossy(&out.stderr);
                prop_assert!(stderr.contains("unknown xtask command"));
                prop_assert!(stderr.contains(&bad_cmd));
            }
        }
    }
}

/// `mado check` reads its input when that is not a terminal. So it must get empty input
/// (`Stdio::null()`) rather than the input of `xtask`, which may stay open when an agent or
/// service starts it.
#[cfg(unix)]
#[test]
fn docs_does_not_give_its_input_to_the_linter() -> Result<(), String> {
    use std::io::Write as _;
    use std::os::unix::fs::PermissionsExt as _;

    let dir = std::env::temp_dir().join(format!("xtask-docs-input-{}", std::process::id()));
    std::fs::create_dir_all(&dir).map_err(|err| format!("failed to create temp dir: {err}"))?;
    let linter = dir.join("mado");
    let script =
        "#!/bin/sh\nif read -r line; then echo \"got $line\"; else echo 'got nothing'; fi\n";
    std::fs::write(&linter, script).map_err(|err| format!("failed to write fake mado: {err}"))?;
    std::fs::set_permissions(&linter, std::fs::Permissions::from_mode(0o755))
        .map_err(|err| format!("failed to chmod fake mado: {err}"))?;
    let path = std::env::var("PATH").map_err(|err| format!("missing PATH: {err}"))?;
    let mut child = Command::new(env!("CARGO_BIN_EXE_xtask"))
        .arg("docs")
        .env("PATH", format!("{}:{path}", dir.display()))
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .map_err(|err| format!("failed to spawn xtask docs: {err}"))?;
    // With `Stdio::null()`, nobody reads this pipe so writing can fail with EPIPE.
    drop(child.stdin.take().map(|mut input| input.write_all(b"input\n")));
    let output = child.wait_with_output().map_err(|err| format!("xtask docs failed: {err}"))?;
    drop(std::fs::remove_dir_all(&dir));
    let told = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success() && told.contains("got "), "the linter did not run: {told}");
    assert!(told.contains("got nothing"), "the linter got the input of xtask");
    Ok(())
}

/// Real `mado check` still checks files and fails `cargo xtask docs` on a Markdown lint error
/// both when `xtask` receives empty input (`/dev/null`) and when `xtask` receives an open pipe
/// that nobody closes.
#[cfg(unix)]
#[test]
fn docs_fails_on_real_markdown_lint_error_with_empty_and_open_input() -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt as _;

    let path = std::env::var("PATH").map_err(|err| format!("missing PATH: {err}"))?;
    let real_mado = std::env::split_paths(&path)
        .map(|entry| entry.join("mado"))
        .find(|candidate| candidate.is_file())
        .ok_or_else(|| format!("real `mado` binary not found on PATH (`{path}`)"))?;

    let dir = std::env::temp_dir().join(format!("xtask-docs-real-mado-{}", std::process::id()));
    let bad_docs_dir = dir.join("bad_docs");
    std::fs::create_dir_all(&bad_docs_dir)
        .map_err(|err| format!("failed to create temp docs dir: {err}"))?;
    std::fs::write(bad_docs_dir.join("broken.md"), "# Heading\n\n### Skipped level\n")
        .map_err(|err| format!("failed to write broken markdown: {err}"))?;

    let shim = dir.join("mado");
    let script =
        format!("#!/bin/sh\nexec '{}' check '{}'\n", real_mado.display(), bad_docs_dir.display());
    std::fs::write(&shim, script).map_err(|err| format!("failed to write mado shim: {err}"))?;
    std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755))
        .map_err(|err| format!("failed to chmod mado shim: {err}"))?;
    let shim_path = format!("{}:{path}", dir.display());

    // 1. Empty stdin (`/dev/null` via `Stdio::null()`).
    let null_out = Command::new(env!("CARGO_BIN_EXE_xtask"))
        .arg("docs")
        .env("PATH", &shim_path)
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|err| format!("failed to run xtask docs with null stdin: {err}"))?;
    assert!(!null_out.status.success(), "expected real mado lint error to fail xtask docs");
    let null_combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&null_out.stdout),
        String::from_utf8_lossy(&null_out.stderr)
    );
    assert!(null_combined.contains("MD001"), "expected MD001 lint error, got: {null_combined}");

    // 2. Open piped stdin kept open until after `xtask docs` exits.
    let mut piped_child = Command::new(env!("CARGO_BIN_EXE_xtask"))
        .arg("docs")
        .env("PATH", &shim_path)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|err| format!("failed to spawn xtask docs with open pipe: {err}"))?;
    let keep_stdin_open = piped_child.stdin.take();
    let piped_out = piped_child
        .wait_with_output()
        .map_err(|err| format!("xtask docs with open pipe failed: {err}"))?;
    drop(keep_stdin_open);
    drop(std::fs::remove_dir_all(&dir));

    assert!(
        !piped_out.status.success(),
        "expected real mado lint error to fail xtask docs even with open stdin pipe"
    );
    let piped_combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&piped_out.stdout),
        String::from_utf8_lossy(&piped_out.stderr)
    );
    assert!(piped_combined.contains("MD001"), "expected MD001 lint error, got: {piped_combined}");
    Ok(())
}

/// Runs the built `xtask` as `cargo xtask` does in another checkout that shares the build
/// directory. That checkout breaks the rule against Python.
fn check_other_checkout() -> std::io::Result<std::process::Output> {
    let dir = std::env::temp_dir().join(format!("xtask-other-checkout-{}", std::process::id()));
    std::fs::create_dir_all(dir.join("xtask"))?;
    std::fs::write(dir.join("broken.py"), "print()\n")?;
    let output = Command::new(env!("CARGO_BIN_EXE_xtask"))
        .args(["verify", "--check", "check_no_python"])
        .env("CARGO_MANIFEST_DIR", dir.join("xtask"))
        .current_dir(&dir)
        .output();
    drop(std::fs::remove_dir_all(&dir));
    output
}

/// Cargo does not build `xtask` again for another checkout with the same build directory. The
/// checks must then look at that checkout or refuse to run.
///
/// Known flaw: `T-BUG-XTASK-CHECKS-OTHER-CHECKOUT`. Remove `should_panic` with the fix.
#[test]
#[should_panic(expected = "xtask passed a checkout that it did not look at")]
fn checks_do_not_pass_for_another_checkout() {
    let output = check_other_checkout();
    assert!(output.is_ok(), "setup: {output:?}");
    assert!(
        output.is_ok_and(|output| !output.status.success()),
        "xtask passed a checkout that it did not look at"
    );
}

/// Every build and verification job in `.github/workflows/ci.yml` must wait for the
/// fast pre-build `merge-conflict` and `preflight` gates so conflicting or unnormalized
/// pull requests fail immediately before heavy runners start.
#[test]
fn ci_workflow_jobs_need_merge_conflict_gate() -> Result<(), String> {
    use std::path::Path;

    use yaml_rust2::{Yaml, YamlLoader};

    const MERGE_CONFLICT_JOB: &str = "merge-conflict";
    const PREFLIGHT_JOB: &str = "preflight";
    const FAST_GATE_JOBS: &[&str] = &[MERGE_CONFLICT_JOB, PREFLIGHT_JOB];
    const REQUIRED_DOWNSTREAM_JOBS: &[&str] = &["ci", "deny", "coverage"];
    const EXPECTED_CI_IF: &str = "always() && !cancelled()";
    const EXPECTED_CI_FAIL_FAST_IF: &str = "needs.preflight.result != 'success' || (needs.merge-conflict.result != 'success' && !(github.event_name == 'workflow_dispatch' && needs.merge-conflict.result == 'skipped'))";
    const EXPECTED_SKIP_ON_PREFLIGHT_IF: &str = "always() && !cancelled() && needs.preflight.result == 'success' && (needs.merge-conflict.result == 'success' || (github.event_name == 'workflow_dispatch' && needs.merge-conflict.result == 'skipped'))";

    let ci_path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .ok_or_else(|| "xtask manifest has no parent repository directory".to_owned())?
        .join(".github/workflows/ci.yml");
    let content = std::fs::read_to_string(&ci_path)
        .map_err(|err| format!("failed to read `{}`: {err}", ci_path.display()))?;
    let docs = YamlLoader::load_from_str(&content)
        .map_err(|err| format!("failed to parse `{}`: {err}", ci_path.display()))?;
    let [Yaml::Hash(root)] = docs.as_slice() else {
        return Err(format!("expected a single YAML mapping in `{}`", ci_path.display()));
    };
    let Some(Yaml::Hash(jobs)) = root.get(&Yaml::String("jobs".to_owned())) else {
        return Err(format!("missing `jobs` mapping in `{}`", ci_path.display()));
    };

    let first_job = jobs
        .iter()
        .next()
        .and_then(|(key, _)| key.as_str())
        .ok_or_else(|| format!("empty `jobs` mapping in `{}`", ci_path.display()))?;
    assert_eq!(
        first_job, MERGE_CONFLICT_JOB,
        "expected `{MERGE_CONFLICT_JOB}` to be the first job in ci.yml"
    );

    let needs_key = Yaml::String("needs".to_owned());
    let if_key = Yaml::String("if".to_owned());
    let steps_key = Yaml::String("steps".to_owned());
    let mut seen_gates = Vec::new();
    let mut seen_downstream = Vec::new();
    for (job_key, job_val) in jobs {
        let Some(job_id) = job_key.as_str() else {
            return Err("ci.yml contains a non-string job key".to_owned());
        };
        let Yaml::Hash(job_map) = job_val else {
            return Err(format!("ci.yml job `{job_id}` must be a YAML mapping"));
        };
        if FAST_GATE_JOBS.contains(&job_id) {
            assert!(
                job_map.get(&needs_key).is_none(),
                "ci.yml gate job `{job_id}` must not depend on other jobs"
            );
            seen_gates.push(job_id);
            continue;
        }
        seen_downstream.push(job_id);
        for &gate_job in FAST_GATE_JOBS {
            let needs_gate = match job_map.get(&needs_key) {
                Some(Yaml::String(dep)) => dep == gate_job,
                Some(Yaml::Array(deps)) => deps.iter().any(|dep| dep.as_str() == Some(gate_job)),
                _ => false,
            };
            assert!(needs_gate, "ci.yml job `{job_id}` must list `{gate_job}` in `needs`");
        }
        let cond = job_map.get(&if_key).and_then(Yaml::as_str).unwrap_or("");
        if job_id == "ci" {
            // `ci` is a required branch-rule check: it runs a 1-second fail-closed first step
            // when preflight or merge-conflict fails so GitHub marks it red instead of skipped.
            assert_eq!(
                cond, EXPECTED_CI_IF,
                "ci.yml job `ci` must run on pre-build gate failure to fail closed"
            );
            let first_step_if = job_map
                .get(&steps_key)
                .and_then(Yaml::as_vec)
                .and_then(|steps| steps.first())
                .and_then(Yaml::as_hash)
                .and_then(|step| step.get(&if_key))
                .and_then(Yaml::as_str)
                .unwrap_or("");
            assert_eq!(
                first_step_if, EXPECTED_CI_FAIL_FAST_IF,
                "ci.yml job `ci` first step must fail closed when preflight or merge-conflict fails"
            );
        } else if CLOSED_WATCHER_JOB_IDS.contains(&job_id) {
            // Post-failure watcher jobs carry dedicated failure triggers verified in
            // `ci_workflow_and_nextest_enforce_fail_fast_and_least_privilege_permissions`.
        } else {
            assert_eq!(
                cond, EXPECTED_SKIP_ON_PREFLIGHT_IF,
                "ci.yml job `{job_id}` must skip when preflight fails and allow workflow_dispatch merge-conflict skip"
            );
        }
    }
    assert_eq!(seen_gates, FAST_GATE_JOBS, "expected ci.yml to declare both fast gate jobs");
    for &required_job in REQUIRED_DOWNSTREAM_JOBS {
        assert!(
            seen_downstream.contains(&required_job),
            "expected ci.yml to declare downstream job `{required_job}`"
        );
    }
    Ok(())
}

#[cfg(unix)]
fn extract_ci_preflight_script() -> Result<String, String> {
    use std::path::Path;

    use yaml_rust2::{Yaml, YamlLoader};

    let ci_path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .ok_or_else(|| "xtask manifest has no parent repository directory".to_owned())?
        .join(".github/workflows/ci.yml");
    let content = std::fs::read_to_string(&ci_path)
        .map_err(|err| format!("failed to read `{}`: {err}", ci_path.display()))?;
    let docs = YamlLoader::load_from_str(&content)
        .map_err(|err| format!("failed to parse `{}`: {err}", ci_path.display()))?;
    let [Yaml::Hash(root)] = docs.as_slice() else {
        return Err("expected single YAML mapping in ci.yml".to_owned());
    };
    root.get(&Yaml::String("jobs".to_owned()))
        .and_then(Yaml::as_hash)
        .and_then(|jobs| jobs.get(&Yaml::String("preflight".to_owned())))
        .and_then(Yaml::as_hash)
        .and_then(|job| job.get(&Yaml::String("steps".to_owned())))
        .and_then(Yaml::as_vec)
        .and_then(|steps| {
            steps.iter().find_map(|step| {
                step.as_hash()
                    .and_then(|map| map.get(&Yaml::String("run".to_owned())))
                    .and_then(Yaml::as_str)
            })
        })
        .map(str::to_owned)
        .ok_or_else(|| "missing `run` step in ci.yml `preflight` job".to_owned())
}

#[cfg(unix)]
fn clear_caller_git_env(cmd: &mut Command) {
    for key in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_COMMON_DIR",
        "GIT_INDEX_FILE",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_PREFIX",
    ] {
        cmd.env_remove(key);
    }
}

/// Planted-defect canary executing the exact `preflight` bash script from
/// `.github/workflows/ci.yml` against valid and invalid commits.
#[cfg(unix)]
#[test]
fn ci_preflight_script_rejects_bad_commits_and_accepts_valid_commits() -> Result<(), String> {
    use std::fs;

    let script = extract_ci_preflight_script()?;
    let dir =
        std::env::temp_dir().join(format!("symbiote-preflight-canary-{}", std::process::id()));
    drop(fs::remove_dir_all(&dir));
    fs::create_dir_all(&dir).map_err(|err| format!("mkdir failed: {err}"))?;

    let git = |args: &[&str]| -> Result<String, String> {
        let mut cmd = Command::new("git");
        clear_caller_git_env(&mut cmd);
        let out = cmd
            .current_dir(&dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .args([
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.org",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .output()
            .map_err(|err| format!("git {args:?} failed: {err}"))?;
        if !out.status.success() {
            return Err(format!(
                "git {args:?} exited {}: {}",
                out.status,
                String::from_utf8_lossy(&out.stderr)
            ));
        }
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
    };

    git(&["init", "-q"])?;
    git(&["commit", "--allow-empty", "-qm", "Baseline"])?;
    let base_sha = git(&["rev-parse", "HEAD"])?;

    let run_preflight = |msg: &str| -> Result<(bool, String), String> {
        git(&["reset", "--hard", "-q", &base_sha])?;
        git(&["commit", "--allow-empty", "--cleanup=verbatim", "-qm", msg])?;
        let mut cmd = Command::new("/bin/bash");
        clear_caller_git_env(&mut cmd);
        let out = cmd
            .current_dir(&dir)
            .env("LC_ALL", "C")
            .env("PREFLIGHT_BASE_SHA", &base_sha)
            .args([
                "--noprofile",
                "--norc",
                "-o",
                "errexit",
                "-o",
                "errtrace",
                "-o",
                "nounset",
                "-o",
                "pipefail",
                "-c",
                &script,
            ])
            .output()
            .map_err(|err| format!("bash preflight failed to spawn: {err}"))?;
        Ok((out.status.success(), String::from_utf8_lossy(&out.stderr).into_owned()))
    };

    let result = (|| -> Result<(), String> {
        let (ok, stderr) =
            run_preflight("Add valid atomic change\n\nTask: T-EFF-CI-XTASK-FAST-GATES\n")?;
        assert!(ok, "preflight rejected valid commit: {stderr}");
        for bad_msg in [
            "[WIP] draft\n\nTask: T-ONE\n",
            "fixup! Add valid change\n\nTask: T-ONE\n",
            "fixup!Add valid change\n\nTask: T-ONE\n",
            "Update parser\n\nTask: T-ONE\n",
            "Add valid change\n\nTask: bogus value with spaces\n",
            "\x0bAdd valid change\n\nTask: T-ONE\n",
            "Add valid change\n\nTask: \x0bT-ONE\n",
            "\u{00a0}Add valid change\n\nTask: T-ONE\n",
            "Add valid change\n\u{00a0}\nTask: T-ONE\n",
            "Add valid change\n",
        ] {
            let (passed, stderr) = run_preflight(bad_msg)?;
            assert!(
                !passed,
                "preflight must reject invalid commit message: {bad_msg:?} (stderr={stderr})"
            );
        }
        Ok(())
    })();
    drop(fs::remove_dir_all(&dir));
    result
}

const CLOSED_BUILD_JOB_IDS: [&str; 5] = ["merge-conflict", "preflight", "ci", "deny", "coverage"];
const CLOSED_WATCHER_JOBS: [(&str, &str, &str); 3] = [
    ("fail-fast-ci", "Fail-Fast Cancel (CI Gate)", "ci"),
    ("fail-fast-deny", "Fail-Fast Cancel (Supply-Chain Gate)", "deny"),
    ("fail-fast-coverage", "Fail-Fast Cancel (Coverage Gate)", "coverage"),
];
const CLOSED_WATCHER_JOB_IDS: [&str; 3] = ["fail-fast-ci", "fail-fast-deny", "fail-fast-coverage"];

fn extract_permission_map(
    perms: &yaml_rust2::yaml::Hash,
) -> Result<std::collections::BTreeMap<String, String>, String> {
    let mut map = std::collections::BTreeMap::new();
    for (k, v) in perms {
        let key = k.as_str().ok_or_else(|| "non-string permission key in ci.yml".to_owned())?;
        let val = v.as_str().ok_or_else(|| format!("non-string permission value for `{key}`"))?;
        map.insert(key.to_owned(), val.to_owned());
    }
    Ok(map)
}

fn assert_fail_fast_watcher_job<'a>(
    jobs: &'a yaml_rust2::yaml::Hash,
    watcher_id: &str,
    expected_name: &str,
    gate_id: &str,
) -> Result<&'a str, String> {
    use std::collections::BTreeMap;
    use yaml_rust2::Yaml;

    let Some(Yaml::Hash(job_map)) = jobs.get(&Yaml::String(watcher_id.to_owned())) else {
        return Err(format!("missing watcher job `{watcher_id}` in ci.yml"));
    };
    assert_eq!(
        job_map.get(&Yaml::String("name".to_owned())).and_then(Yaml::as_str),
        Some(expected_name),
        "watcher `{watcher_id}` display name must match `FailFastHelperCheck`"
    );
    let needs_list: Vec<&str> = match job_map.get(&Yaml::String("needs".to_owned())) {
        Some(Yaml::Array(arr)) => arr.iter().filter_map(Yaml::as_str).collect(),
        _ => Vec::new(),
    };
    assert_eq!(needs_list, vec!["merge-conflict", "preflight", gate_id]);
    let expected_if = if watcher_id == "fail-fast-ci" {
        "always() && !cancelled() && (needs.merge-conflict.result == 'success' || needs.merge-conflict.result == 'skipped') && (needs.preflight.result == 'failure' || needs.ci.result == 'failure') && (github.event_name != 'pull_request' || github.event.pull_request.head.repo.full_name == github.repository)".to_owned()
    } else {
        format!(
            "always() && !cancelled() && needs.{gate_id}.result == 'failure' && (github.event_name != 'pull_request' || github.event.pull_request.head.repo.full_name == github.repository)"
        )
    };
    assert_eq!(
        job_map.get(&Yaml::String("if".to_owned())).and_then(Yaml::as_str),
        Some(expected_if.as_str()),
        "watcher `{watcher_id}` must match expected failure trigger"
    );
    let Some(Yaml::Hash(perms)) = job_map.get(&Yaml::String("permissions".to_owned())) else {
        return Err(format!("watcher `{watcher_id}` must declare explicit `permissions`"));
    };
    assert_eq!(
        extract_permission_map(perms)?,
        BTreeMap::from([
            ("actions".to_owned(), "write".to_owned()),
            ("contents".to_owned(), "read".to_owned()),
        ]),
        "watcher `{watcher_id}` must declare exact least-privilege permissions"
    );
    assert_eq!(
        job_map.get(&Yaml::String("timeout-minutes".to_owned())).and_then(Yaml::as_i64),
        Some(8)
    );

    let Some(Yaml::Array(steps)) = job_map.get(&Yaml::String("steps".to_owned())) else {
        return Err(format!("watcher `{watcher_id}` must declare `steps`"));
    };
    for step in steps {
        let Some(step_map) = step.as_hash() else {
            return Err(format!("watcher `{watcher_id}` contains non-mapping step"));
        };
        let uses = step_map
            .get(&Yaml::String("uses".to_owned()))
            .and_then(Yaml::as_str)
            .unwrap_or_default();
        assert!(
            !uses.contains("rust-cache") && !uses.contains("actions/cache"),
            "watcher `{watcher_id}` must not restore caches (`{uses}`)"
        );
    }
    let checkout_ref = steps
        .first()
        .and_then(Yaml::as_hash)
        .and_then(|s| s.get(&Yaml::String("with".to_owned())))
        .and_then(Yaml::as_hash)
        .and_then(|w| w.get(&Yaml::String("ref".to_owned())))
        .and_then(Yaml::as_str);
    assert_eq!(checkout_ref, Some("main"), "watcher `{watcher_id}` must check out trusted `main`");

    let Some(Yaml::Hash(last_step)) = steps.last() else {
        return Err(format!("watcher `{watcher_id}` must have a final fail-fast step"));
    };
    let Some(Yaml::Hash(step_env)) = last_step.get(&Yaml::String("env".to_owned())) else {
        return Err(format!("watcher `{watcher_id}` final step must declare `env`"));
    };
    assert_eq!(
        step_env.get(&Yaml::String("GH_TOKEN".to_owned())).and_then(Yaml::as_str),
        Some("${{ secrets.GITHUB_TOKEN }}")
    );
    assert_eq!(
        step_env.get(&Yaml::String("FAILED_SHA".to_owned())).and_then(Yaml::as_str),
        Some("${{ github.event.pull_request.head.sha || github.sha }}")
    );
    let run_script =
        last_step.get(&Yaml::String("run".to_owned())).and_then(Yaml::as_str).unwrap_or_default();
    for required_fragment in [
        "timeout -k 10 180 cargo build --locked --manifest-path xtask/Cargo.toml",
        "cargo xtask ci-fail-fast",
        r#"--repo "${GITHUB_REPOSITORY}""#,
        r#"--run-id "${GITHUB_RUN_ID}""#,
        r#"--sha "${FAILED_SHA}""#,
        "--workflow ci.yml",
        "rc != 0 && rc != 2",
        r#"timeout -k 10 30 gh run cancel "${GITHUB_RUN_ID}" --repo "${GITHUB_REPOSITORY}""#,
    ] {
        assert!(
            run_script.contains(required_fragment),
            "watcher `{watcher_id}` script missing `{required_fragment}`"
        );
    }
    Ok(run_script)
}

/// `.config/nextest.toml` and `.github/workflows/ci.yml` must enforce fail-fast across
/// nextest, sibling CI jobs, and dependent commit builds with strictly read-only build
/// jobs and isolated trusted cache-free post-failure cancellation watchers.
#[test]
fn ci_workflow_and_nextest_enforce_fail_fast_and_least_privilege_permissions() -> Result<(), String>
{
    use std::collections::{BTreeMap, BTreeSet};
    use std::path::Path;

    use yaml_rust2::{Yaml, YamlLoader};

    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .ok_or_else(|| "xtask manifest has no parent repository directory".to_owned())?;

    let nextest_raw = std::fs::read_to_string(repo_root.join(".config/nextest.toml"))
        .map_err(|err| format!("failed to read `.config/nextest.toml`: {err}"))?;
    let nextest_doc: toml::Table = nextest_raw
        .parse()
        .map_err(|err| format!("failed to parse `.config/nextest.toml`: {err}"))?;
    let profile = nextest_doc.get("profile").and_then(toml::Value::as_table);
    let ci_fail_fast = profile
        .and_then(|p| p.get("ci"))
        .and_then(toml::Value::as_table)
        .and_then(|ci| ci.get("fail-fast"))
        .and_then(toml::Value::as_bool);
    let dst_fail_fast = profile
        .and_then(|p| p.get("dst"))
        .and_then(toml::Value::as_table)
        .and_then(|dst| dst.get("fail-fast"))
        .and_then(toml::Value::as_bool);
    assert_eq!(ci_fail_fast, Some(true), "expected `[profile.ci] fail-fast = true`");
    assert_eq!(dst_fail_fast, Some(false), "expected `[profile.dst] fail-fast = false`");

    let ci_path = repo_root.join(".github/workflows/ci.yml");
    let content = std::fs::read_to_string(&ci_path)
        .map_err(|err| format!("failed to read `{}`: {err}", ci_path.display()))?;
    let docs = YamlLoader::load_from_str(&content)
        .map_err(|err| format!("failed to parse `{}`: {err}", ci_path.display()))?;
    let [Yaml::Hash(root)] = docs.as_slice() else {
        return Err(format!("expected a single YAML mapping in `{}`", ci_path.display()));
    };

    let expected_read_only = BTreeMap::from([("contents".to_owned(), "read".to_owned())]);
    let Some(Yaml::Hash(top_perms)) = root.get(&Yaml::String("permissions".to_owned())) else {
        return Err("missing top-level `permissions` in ci.yml".to_owned());
    };
    let top_perm_map = extract_permission_map(top_perms)?;
    assert_eq!(
        top_perm_map, expected_read_only,
        "top-level workflow permissions must be exactly `{{ contents: read }}`"
    );

    let Some(Yaml::Hash(jobs)) = root.get(&Yaml::String("jobs".to_owned())) else {
        return Err("missing `jobs` mapping in ci.yml".to_owned());
    };
    let actual_job_ids: BTreeSet<&str> = jobs
        .keys()
        .map(|k| k.as_str().ok_or_else(|| "non-string job id in ci.yml".to_owned()))
        .collect::<Result<_, _>>()?;
    let expected_job_ids: BTreeSet<&str> =
        CLOSED_BUILD_JOB_IDS.into_iter().chain(CLOSED_WATCHER_JOB_IDS).collect();
    assert_eq!(jobs.len(), 8, "ci.yml must declare exactly 8 closed jobs");
    assert_eq!(actual_job_ids, expected_job_ids, "ci.yml job set drifted from closed allowlist");

    for job_id in CLOSED_BUILD_JOB_IDS {
        let Some(Yaml::Hash(job_map)) = jobs.get(&Yaml::String(job_id.to_owned())) else {
            return Err(format!("missing build job `{job_id}` in ci.yml"));
        };
        let effective_perms = match job_map.get(&Yaml::String("permissions".to_owned())) {
            None => top_perm_map.clone(),
            Some(Yaml::Hash(perms)) => extract_permission_map(perms)?,
            Some(other) => {
                return Err(format!(
                    "build job `{job_id}` declared non-mapping permissions `{other:?}`"
                ));
            }
        };
        assert_eq!(
            effective_perms, expected_read_only,
            "build job `{job_id}` must have exact permissions `{{ contents: read }}`"
        );
        let Some(Yaml::Array(steps)) = job_map.get(&Yaml::String("steps".to_owned())) else {
            return Err(format!("build job `{job_id}` must declare `steps`"));
        };
        for step in steps {
            let run_script = step
                .as_hash()
                .and_then(|m| m.get(&Yaml::String("run".to_owned())))
                .and_then(Yaml::as_str)
                .unwrap_or_default();
            assert!(
                !run_script.contains("ci-fail-fast") && !run_script.contains("gh run cancel"),
                "build job `{job_id}` must not invoke inline cancellation"
            );
        }
    }

    let mut watcher_scripts = Vec::new();
    for (watcher_id, expected_name, gate_id) in CLOSED_WATCHER_JOBS {
        let script = assert_fail_fast_watcher_job(jobs, watcher_id, expected_name, gate_id)?;
        watcher_scripts.push(script);
    }
    assert_eq!(
        watcher_scripts[0], watcher_scripts[1],
        "fail-fast-ci and fail-fast-deny scripts must be identical"
    );
    assert_eq!(
        watcher_scripts[0], watcher_scripts[2],
        "fail-fast-ci and fail-fast-coverage scripts must be identical"
    );
    Ok(())
}

#[cfg(unix)]
fn write_ci_fail_fast_stubs(
    dir: &std::path::Path,
) -> Result<(std::path::PathBuf, std::path::PathBuf), String> {
    use std::fs;
    use std::os::unix::fs::PermissionsExt as _;

    drop(fs::remove_dir_all(dir));
    let bin_dir = dir.join("bin");
    fs::create_dir_all(&bin_dir).map_err(|err| format!("mkdir bin: {err}"))?;
    fs::create_dir_all(dir.join("xtask")).map_err(|err| format!("mkdir xtask: {err}"))?;
    fs::write(dir.join("xtask/Cargo.toml"), "[package]\nname = 'xtask'\nversion = '0.1.0'\n")
        .map_err(|err| format!("write manifest: {err}"))?;

    let timeout_stub = bin_dir.join("timeout");
    fs::write(
        &timeout_stub,
        r#"#!/bin/sh
set -eu
grace=""
if [ "${1:-}" = "-k" ]; then
    grace="$2"
    shift 2
fi
secs="$1"
shift
printf 'timeout|%s|%s|%s\n' "${grace}" "${secs}" "$*" >> "${STUB_LOG}"
exec "$@"
"#,
    )
    .map_err(|err| format!("write timeout stub: {err}"))?;
    fs::set_permissions(&timeout_stub, fs::Permissions::from_mode(0o755))
        .map_err(|err| format!("chmod timeout stub: {err}"))?;

    let cargo_stub = bin_dir.join("cargo");
    fs::write(
        &cargo_stub,
        r#"#!/bin/sh
set -eu
printf 'cargo|%s|%s|%s\n' "${GH_TOKEN:-}" "${FAILED_SHA:-}" "$*" >> "${STUB_LOG}"
if [ "${1:-}" = "build" ] && [ "${FAIL_BUILD:-0}" = "1" ]; then
    exit 1
fi
if [ "${1:-}" = "xtask" ] && [ "${XTASK_EXIT:-0}" != "0" ]; then
    exit "${XTASK_EXIT}"
fi
exit 0
"#,
    )
    .map_err(|err| format!("write cargo stub: {err}"))?;
    fs::set_permissions(&cargo_stub, fs::Permissions::from_mode(0o755))
        .map_err(|err| format!("chmod cargo stub: {err}"))?;

    let gh_stub = bin_dir.join("gh");
    fs::write(
        &gh_stub,
        r#"#!/bin/sh
set -eu
printf 'gh|%s|%s|%s\n' "${GH_TOKEN:-}" "${FAILED_SHA:-}" "$*" >> "${STUB_LOG}"
case "$*" in
    "api --paginate --slurp repos/dkubb/symbiote/actions/workflows/ci.yml/runs?status=in_progress&per_page=100")
        printf '[{"total_count":2,"workflow_runs":[{"id":4242,"head_sha":"1111111111111111111111111111111111111111","status":"in_progress"},{"id":4243,"head_sha":"2222222222222222222222222222222222222222","status":"in_progress"}]}]\n'
        ;;
    "api --paginate --slurp repos/dkubb/symbiote/actions/workflows/ci.yml/runs?status="*)
        printf '[{"total_count":0,"workflow_runs":[]}]\n'
        ;;
    "api repos/dkubb/symbiote/compare/1111111111111111111111111111111111111111...2222222222222222222222222222222222222222")
        if [ "${FAIL_COMPARE:-0}" = "1" ]; then
            printf 'HTTP 404: Not Found\n' >&2
            exit 1
        fi
        printf '{"status":"ahead"}\n'
        ;;
    "api --paginate --slurp repos/dkubb/symbiote/actions/runs/4242/jobs?per_page=100")
        if [ "${FAIL_JOBS:-0}" = "1" ]; then
            printf 'HTTP 503: jobs unavailable\n' >&2
            exit 1
        fi
        if [ "${ONLY_HELPERS_ACTIVE:-0}" = "1" ]; then
            printf '[{"total_count":3,"jobs":[{"id":1,"name":"CI Gate","status":"completed"},{"id":2,"name":"Fail-Fast Cancel (CI Gate)","status":"in_progress"},{"id":3,"name":"Fail-Fast Cancel (Supply-Chain Gate)","status":"in_progress"}]}]\n'
        else
            printf '[{"total_count":2,"jobs":[{"id":1,"name":"Fail-Fast Cancel (CI Gate)","status":"in_progress"},{"id":2,"name":"Coverage Gate","status":"queued"}]}]\n'
        fi
        ;;
esac
exit 0
"#,
    )
    .map_err(|err| format!("write gh stub: {err}"))?;
    fs::set_permissions(&gh_stub, fs::Permissions::from_mode(0o755))
        .map_err(|err| format!("chmod gh stub: {err}"))?;

    Ok((bin_dir, dir.join("calls.log")))
}

/// Exercise all three fail-fast watcher shell scripts from `.github/workflows/ci.yml`
/// against stubbed `cargo`/`gh` binaries (clean exit 0, Layer-3-only exit 2 without
/// self-cancel override, Layer-2 exit 1 fallback, and build failure fallback).
#[cfg(unix)]
#[test]
fn ci_fail_fast_watcher_script_exercises_exact_args_and_fallbacks() -> Result<(), String> {
    use std::fs;
    use std::path::Path;

    use yaml_rust2::YamlLoader;

    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .ok_or_else(|| "xtask manifest has no parent repository directory".to_owned())?;
    let content = fs::read_to_string(repo_root.join(".github/workflows/ci.yml"))
        .map_err(|err| format!("failed to read ci.yml: {err}"))?;
    let docs = YamlLoader::load_from_str(&content)
        .map_err(|err| format!("failed to parse ci.yml: {err}"))?;

    let dir = std::env::temp_dir().join(format!("xtask-ci-ff-script-{}", std::process::id()));
    let (bin_dir, log_file) = write_ci_fail_fast_stubs(&dir)?;
    let sha = "1111111111111111111111111111111111111111";
    let base_path = std::env::var("PATH").unwrap_or_default();
    let stub_path = format!("{}:{base_path}", bin_dir.display());

    for watcher_id in CLOSED_WATCHER_JOB_IDS {
        let script = docs[0]["jobs"][watcher_id]["steps"]
            .as_vec()
            .and_then(|steps| steps.last())
            .and_then(|s| s["run"].as_str())
            .ok_or_else(|| format!("missing `{watcher_id}` run script in ci.yml"))?;

        let run_script_case = |fail_build: &str, xtask_exit: &str| -> Result<Vec<String>, String> {
            drop(fs::remove_file(&log_file));
            let out = Command::new("bash")
                .args([
                    "--noprofile",
                    "--norc",
                    "-o",
                    "errexit",
                    "-o",
                    "errtrace",
                    "-o",
                    "nounset",
                    "-o",
                    "pipefail",
                    "-c",
                    script,
                ])
                .current_dir(&dir)
                .env("PATH", &stub_path)
                .env("STUB_LOG", &log_file)
                .env("GH_TOKEN", "tok-123")
                .env("FAILED_SHA", sha)
                .env("GITHUB_REPOSITORY", "dkubb/symbiote")
                .env("GITHUB_RUN_ID", "4242")
                .env("FAIL_BUILD", fail_build)
                .env("XTASK_EXIT", xtask_exit)
                .output()
                .map_err(|err| format!("bash run failed for `{watcher_id}`: {err}"))?;
            assert!(
                out.status.success(),
                "watcher `{watcher_id}` failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            let raw = fs::read_to_string(&log_file).map_err(|err| format!("read log: {err}"))?;
            Ok(raw.lines().map(str::to_owned).collect())
        };

        let build_to =
            "timeout|10|180|cargo build --locked --manifest-path xtask/Cargo.toml".to_owned();
        let build_cmd =
            format!("cargo|tok-123|{sha}|build --locked --manifest-path xtask/Cargo.toml");
        let xtask_cmd = format!(
            "cargo|tok-123|{sha}|xtask ci-fail-fast --repo dkubb/symbiote --run-id 4242 --sha {sha} --workflow ci.yml"
        );
        let cancel_to = "timeout|10|30|gh run cancel 4242 --repo dkubb/symbiote".to_owned();
        let cancel_cmd = format!("gh|tok-123|{sha}|run cancel 4242 --repo dkubb/symbiote");

        // Clean exit 0 and Layer-3-only exit 2: no fallback self-cancel.
        assert_eq!(
            run_script_case("0", "0")?,
            vec![build_to.clone(), build_cmd.clone(), xtask_cmd.clone()]
        );
        assert_eq!(
            run_script_case("0", "2")?,
            vec![build_to.clone(), build_cmd.clone(), xtask_cmd.clone()]
        );
        // Build failure: bounded fallback self-cancel runs.
        assert_eq!(
            run_script_case("1", "0")?,
            vec![build_to.clone(), build_cmd.clone(), cancel_to.clone(), cancel_cmd.clone()]
        );
        // Layer 2 / invocation failure (exit 1): bounded fallback self-cancel runs.
        assert_eq!(
            run_script_case("0", "1")?,
            vec![build_to, build_cmd, xtask_cmd, cancel_to, cancel_cmd]
        );
    }

    drop(fs::remove_dir_all(&dir));
    Ok(())
}

/// Exercise the compiled `xtask ci-fail-fast` binary against a stubbed `gh` to
/// confirm Layer-3-first order, paginated forward + reconciliation sweeps,
/// zero mutating calls in `--dry-run`, and exact exit code `2` when
/// `SkipNoActiveSiblings` succeeds alongside a Layer 3 compare error.
#[cfg(unix)]
#[test]
fn ci_fail_fast_binary_dry_run_paginates_without_cancelling() -> Result<(), String> {
    use std::fs;

    let dir = std::env::temp_dir().join(format!("xtask-ci-ff-dryrun-{}", std::process::id()));
    let (bin_dir, log_file) = write_ci_fail_fast_stubs(&dir)?;
    let sha = "1111111111111111111111111111111111111111";
    let base_path = std::env::var("PATH").unwrap_or_default();
    let stub_path = format!("{}:{base_path}", bin_dir.display());

    let bin_out = Command::new(env!("CARGO_BIN_EXE_xtask"))
        .args([
            "ci-fail-fast",
            "--repo",
            "dkubb/symbiote",
            "--run-id",
            "4242",
            "--sha",
            sha,
            "--workflow",
            "ci.yml",
            "--dry-run",
        ])
        .env("PATH", &stub_path)
        .env("STUB_LOG", &log_file)
        .env("GH_TOKEN", "tok-123")
        .env("FAILED_SHA", sha)
        .output()
        .map_err(|err| format!("xtask binary ci-fail-fast failed: {err}"))?;
    assert!(bin_out.status.success(), "{}", String::from_utf8_lossy(&bin_out.stderr));
    let bin_stdout = String::from_utf8_lossy(&bin_out.stdout);
    assert!(bin_stdout.contains(
        "ci-fail-fast (dry-run): repo=dkubb/symbiote workflow=ci.yml run=4242 sha=111111111"
    ));
    assert!(bin_stdout.contains("dependents (would cancel): 4243"));
    assert!(bin_stdout.contains("self-run: would cancel run 4242"));
    let gh_calls = fs::read_to_string(&log_file).map_err(|err| format!("read gh log: {err}"))?;
    assert!(!gh_calls.contains("run cancel"), "dry-run must never cancel runs: {gh_calls}");
    let gh_lines: Vec<&str> = gh_calls.lines().collect();
    assert!(
        gh_lines
            .first()
            .is_some_and(|line| line.contains("actions/workflows/ci.yml/runs?status=requested")),
        "Layer 3 forward sweep must execute before Layer 2 jobs probe: {gh_lines:?}"
    );
    assert!(
        gh_lines.last().is_some_and(|line| line.contains("runs/4242/jobs?per_page=100")),
        "Layer 2 jobs probe must execute last after Layer 3 completes: {gh_lines:?}"
    );
    assert!(gh_calls.contains("--paginate --slurp"));

    // Live run where only concurrent Fail-Fast Cancel watchers are active (SkipNoActiveSiblings)
    // and Layer 3 compare returns 404: exits with code 2 and never calls `gh run cancel`.
    drop(fs::remove_file(&log_file));
    let partial_out = Command::new(env!("CARGO_BIN_EXE_xtask"))
        .args([
            "ci-fail-fast",
            "--repo",
            "dkubb/symbiote",
            "--run-id",
            "4242",
            "--sha",
            sha,
            "--workflow",
            "ci.yml",
        ])
        .env("PATH", &stub_path)
        .env("STUB_LOG", &log_file)
        .env("GH_TOKEN", "tok-123")
        .env("FAILED_SHA", sha)
        .env("ONLY_HELPERS_ACTIVE", "1")
        .env("FAIL_COMPARE", "1")
        .output()
        .map_err(|err| format!("xtask binary ci-fail-fast partial run failed: {err}"))?;
    assert_eq!(partial_out.status.code(), Some(2), "expected exit code 2 for Layer-3-only errors");
    let partial_stdout = String::from_utf8_lossy(&partial_out.stdout);
    assert!(partial_stdout.contains("self-run: skipped (no active sibling jobs)"));
    let partial_calls =
        fs::read_to_string(&log_file).map_err(|err| format!("read partial gh log: {err}"))?;
    assert!(
        !partial_calls.contains("run cancel"),
        "SkipNoActiveSiblings with Layer 3 error must never self-cancel: {partial_calls}"
    );

    drop(fs::remove_dir_all(&dir));
    Ok(())
}

/// Exercise `xtask ci-fail-fast --dry-run` when the Layer 2 jobs probe fails
/// to verify exit code `2`, zero mutating calls, and accurate dry-run stderr
/// wording that never claims Layer 2 self-cancel ran.
#[cfg(unix)]
#[test]
fn ci_fail_fast_binary_dry_run_probe_error_reports_without_claiming_cancel() -> Result<(), String> {
    use std::fs;

    let dir = std::env::temp_dir().join(format!("xtask-ci-ff-dryprobe-{}", std::process::id()));
    let (bin_dir, log_file) = write_ci_fail_fast_stubs(&dir)?;
    let sha = "1111111111111111111111111111111111111111";
    let base_path = std::env::var("PATH").unwrap_or_default();
    let stub_path = format!("{}:{base_path}", bin_dir.display());

    let dry_probe_out = Command::new(env!("CARGO_BIN_EXE_xtask"))
        .args([
            "ci-fail-fast",
            "--repo",
            "dkubb/symbiote",
            "--run-id",
            "4242",
            "--sha",
            sha,
            "--workflow",
            "ci.yml",
            "--dry-run",
        ])
        .env("PATH", &stub_path)
        .env("STUB_LOG", &log_file)
        .env("GH_TOKEN", "tok-123")
        .env("FAILED_SHA", sha)
        .env("FAIL_JOBS", "1")
        .output()
        .map_err(|err| format!("xtask binary ci-fail-fast dry-run probe run failed: {err}"))?;
    assert_eq!(dry_probe_out.status.code(), Some(2));
    let dry_probe_stderr = String::from_utf8_lossy(&dry_probe_out.stderr);
    assert!(
        dry_probe_stderr.contains(
            "dry-run evaluated Layer 2 without cancelling after Layer 2 jobs probe error"
        ),
        "unexpected dry-run probe stderr: {dry_probe_stderr}"
    );
    assert!(
        !dry_probe_stderr.contains("completed Layer 2 self-cancel"),
        "dry-run must not claim Layer 2 self-cancel ran: {dry_probe_stderr}"
    );
    let dry_probe_calls =
        fs::read_to_string(&log_file).map_err(|err| format!("read dry probe gh log: {err}"))?;
    assert!(
        !dry_probe_calls.contains("run cancel"),
        "dry-run probe failure must never cancel runs: {dry_probe_calls}"
    );

    drop(fs::remove_dir_all(&dir));
    Ok(())
}

/// Counts the gate/build checkouts in the CI workflow (excluding the exact 3
/// closed trusted base-branch cancellation watchers), and how many name the
/// head commit of the PR.
fn checkouts_in_ci() -> Result<(usize, usize), String> {
    use yaml_rust2::{Yaml, YamlLoader};

    let ci = concat!(env!("CARGO_MANIFEST_DIR"), "/../.github/workflows/ci.yml");
    let text = std::fs::read_to_string(ci).map_err(|err| format!("read ci.yml: {err}"))?;
    let docs = YamlLoader::load_from_str(&text).map_err(|err| format!("parse ci.yml: {err}"))?;
    let Some(Yaml::Hash(jobs)) =
        docs[0].as_hash().and_then(|r| r.get(&Yaml::String("jobs".to_owned())))
    else {
        return Err("missing `jobs` in ci.yml".to_owned());
    };
    let mut all = 0usize;
    let mut named = 0usize;
    for (job_key, job_val) in jobs {
        let job_id = job_key.as_str().unwrap_or_default();
        if CLOSED_WATCHER_JOB_IDS.contains(&job_id) {
            continue;
        }
        let Some(steps) = job_val
            .as_hash()
            .and_then(|m| m.get(&Yaml::String("steps".to_owned())))
            .and_then(Yaml::as_vec)
        else {
            continue;
        };
        for step in steps {
            let Some(step_map) = step.as_hash() else {
                continue;
            };
            let uses = step_map
                .get(&Yaml::String("uses".to_owned()))
                .and_then(Yaml::as_str)
                .unwrap_or_default();
            if !uses.starts_with("actions/checkout@") {
                continue;
            }
            all += 1;
            let checkout_ref = step_map
                .get(&Yaml::String("with".to_owned()))
                .and_then(Yaml::as_hash)
                .and_then(|w| w.get(&Yaml::String("ref".to_owned())))
                .and_then(Yaml::as_str)
                .unwrap_or_default();
            if checkout_ref.contains("github.event.pull_request.head.sha") {
                named += 1;
            }
        }
    }
    Ok((all, named))
}

/// Reproducer for `T-BUG-CI-TESTS-MERGE-OF-GITHUB`: every gate/build checkout
/// in `.github/workflows/ci.yml` should explicitly name
/// `github.event.pull_request.head.sha` (excluding trusted `main` fail-fast watchers).
#[test]
#[should_panic(expected = "CI does not name the commit that it tests")]
fn ci_tests_the_head_commit_of_a_pull_request() {
    let checkouts = checkouts_in_ci();
    assert!(matches!(checkouts, Ok((4.., _))), "setup: {checkouts:?}");
    assert!(
        checkouts.is_ok_and(|(all, named)| all == named),
        "CI does not name the commit that it tests"
    );
}

#[test]
fn a_stale_lockfile_of_xtask_is_refused() -> std::io::Result<()> {
    use std::fs;

    let dir = std::env::temp_dir().join(format!("gate-alias-{}", std::process::id()));
    fs::create_dir(&dir)?;
    fs::create_dir(dir.join(".cargo"))?;
    fs::create_dir_all(dir.join("xtask/src"))?;
    fs::write(dir.join(".cargo/config.toml"), include_str!("../../../.cargo/config.toml"))?;
    fs::write(dir.join("xtask/Cargo.toml"), "[package]\nname='xtask'\nversion='0.2.0'\n")?;
    fs::write(dir.join("xtask/src/main.rs"), "fn main() {}\n")?;
    let lock = dir.join("xtask/Cargo.lock");
    let before = "version = 4\n[[package]]\nname = 'xtask'\nversion = '0.1.0'\n";
    fs::write(&lock, before)?;

    let out =
        Command::new("cargo").current_dir(&dir).args(["--offline", "xtask", "gate"]).output()?;

    let after = fs::read_to_string(lock)?;
    fs::remove_dir_all(dir)?;
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("--locked"));
    assert_eq!(after, before);
    Ok(())
}
