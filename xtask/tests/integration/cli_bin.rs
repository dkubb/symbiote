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
    assert!(
        stderr.contains("verify [--check <NAME> | --write-ensures]"),
        "missing verify usage: {stderr}"
    );
    assert!(
        stderr.contains("gate [--base <REV>] [--level provisional|publishable|pre-push]"),
        "missing gate usage: {stderr}"
    );
    for expected in [
        "pr create --title <TITLE>",
        "--intent-file <PATH>",
        "--design-file <PATH>",
        "--dependencies-file <PATH>",
        "--acceptance-file <PATH>",
        "--remote <REMOTE>",
        "pr edit <PR>",
        "pr merge <PR>",
        "pr merge --show-line",
        "pr merge --prepare",
    ] {
        assert!(stderr.contains(expected), "missing `{expected}` in usage: {stderr}");
    }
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

static CLI_TEMP_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
const MAX_CLI_TEMP_ATTEMPTS: usize = 64;

struct OwnedTempDir {
    path: std::path::PathBuf,
}

impl OwnedTempDir {
    fn new(label: &str) -> Result<Self, String> {
        Self::new_in(&std::env::temp_dir(), label)
    }

    fn new_in(base: &std::path::Path, label: &str) -> Result<Self, String> {
        let base = std::fs::canonicalize(base).map_err(|err| {
            format!("failed to canonicalize temp base `{}`: {err}", base.display())
        })?;
        let pid = std::process::id();
        for _ in 0..MAX_CLI_TEMP_ATTEMPTS {
            let id = CLI_TEMP_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let path = base.join(format!("symbiote-xtask-cli-{label}-{pid}-{id}"));
            match std::fs::create_dir(&path) {
                Ok(()) => return Ok(Self { path }),
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(err) => {
                    return Err(format!("failed to create temp dir `{}`: {err}", path.display()));
                }
            }
        }
        Err(format!(
            "failed to create exclusive temp dir under `{}` after {MAX_CLI_TEMP_ATTEMPTS} attempts",
            base.display()
        ))
    }
}

impl Drop for OwnedTempDir {
    fn drop(&mut self) {
        drop(std::fs::remove_dir_all(&self.path));
    }
}

/// Runs the built `xtask` as `cargo xtask` does in another checkout that shares the build
/// directory. That checkout breaks the rule against Python. Placing the fixture beneath a
/// `target` subdirectory prevents `check_no_python` from scanning it even if `TMPDIR` lies
/// inside the repository checkout.
fn check_other_checkout() -> std::io::Result<std::process::Output> {
    let temp = OwnedTempDir::new("other-checkout").map_err(std::io::Error::other)?;
    let dir = temp.path.join("target/other-checkout");
    std::fs::create_dir_all(dir.join("xtask"))?;
    std::fs::write(dir.join("broken.py"), "print()\n")?;
    Command::new(env!("CARGO_BIN_EXE_xtask"))
        .args(["verify", "--check", "check_no_python"])
        .env("CARGO_MANIFEST_DIR", dir.join("xtask"))
        .current_dir(&dir)
        .output()
}

/// Cargo does not build `xtask` again for another checkout with the same build directory. The
/// binary must refuse to run with actionable guidance naming both checkouts.
#[test]
fn checks_do_not_pass_for_another_checkout() {
    let output = check_other_checkout();
    assert!(output.is_ok(), "setup: {output:?}");
    if let Ok(output) = output {
        assert!(!output.status.success(), "xtask passed a checkout that it did not look at");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("CARGO_TARGET_DIR")
                && stderr.contains("cargo clean --manifest-path xtask/Cargo.toml -p xtask"),
            "expected actionable mismatch guidance, got: {stderr}"
        );
    }
}

/// Even when another checkout contains `.git` and `xtask/Cargo.toml` and passes `check_no_python`,
/// invoking an `xtask` binary compiled from a different checkout via `CARGO_MANIFEST_DIR` must
/// refuse fail-closed. Invoking the binary directly without `CARGO_MANIFEST_DIR` checks the
/// caller's marked checkout root (catching defects there), and invoking via a symlink to the
/// compiled manifest directory or from a subdirectory of the compiled checkout succeeds.
#[cfg(unix)]
#[test]
fn xtask_binary_refuses_mismatched_checkout_with_markers_and_accepts_symlink_or_unset_env()
-> Result<(), String> {
    let live_manifest_dir = live_repo_root()?.join("xtask");
    let base = OwnedTempDir::new("checkout-guard")?;
    let other_checkout = base.path.join("other-checkout");
    std::fs::create_dir_all(other_checkout.join("xtask"))
        .map_err(|err| format!("failed to create other checkout: {err}"))?;
    std::fs::write(other_checkout.join(".git"), "gitdir: /tmp/fake\n")
        .map_err(|err| format!("failed to write .git marker: {err}"))?;
    std::fs::write(other_checkout.join("xtask/Cargo.toml"), "[package]\nname = \"xtask\"\n")
        .map_err(|err| format!("failed to write xtask manifest: {err}"))?;

    // Place `bad.py` under a `target` subdirectory so `hygiene.rs` skips it if
    // `TMPDIR` points inside the live repository checkout.
    let dirty_checkout = base.path.join("target/dirty-checkout");
    std::fs::create_dir_all(&dirty_checkout)
        .map_err(|err| format!("failed to create dirty checkout: {err}"))?;
    std::fs::write(dirty_checkout.join(".git"), "gitdir: /tmp/fake-dirty\n")
        .map_err(|err| format!("failed to write dirty .git marker: {err}"))?;
    std::fs::write(dirty_checkout.join("bad.py"), "print(1)\n")
        .map_err(|err| format!("failed to write bad.py: {err}"))?;

    let mismatch = Command::new(env!("CARGO_BIN_EXE_xtask"))
        .args(["verify", "--check", "check_no_python"])
        .env("CARGO_MANIFEST_DIR", other_checkout.join("xtask"))
        .current_dir(&other_checkout)
        .output()
        .map_err(|err| format!("failed to run mismatched xtask: {err}"))?;

    let unset_dirty = Command::new(env!("CARGO_BIN_EXE_xtask"))
        .args(["verify", "--check", "check_no_python"])
        .env_remove("CARGO_MANIFEST_DIR")
        .current_dir(&dirty_checkout)
        .output()
        .map_err(|err| format!("failed to run xtask in dirty checkout: {err}"))?;

    // Place the manifest symlink under a `target` subdirectory so `check_no_python`
    // never traverses into it even if `TMPDIR` lies inside the live checkout.
    let symlink_manifest = base.path.join("target/same-xtask-symlink");
    std::os::unix::fs::symlink(&live_manifest_dir, &symlink_manifest)
        .map_err(|err| format!("failed to create manifest symlink: {err}"))?;
    let symlink_ok = Command::new(env!("CARGO_BIN_EXE_xtask"))
        .args(["verify", "--check", "check_no_python"])
        .env("CARGO_MANIFEST_DIR", &symlink_manifest)
        .output()
        .map_err(|err| format!("failed to run symlinked xtask: {err}"))?;

    let unset_inside_ok = Command::new(env!("CARGO_BIN_EXE_xtask"))
        .args(["verify", "--check", "check_no_python"])
        .env_remove("CARGO_MANIFEST_DIR")
        .current_dir(&live_manifest_dir)
        .output()
        .map_err(|err| format!("failed to run xtask inside compiled checkout: {err}"))?;

    assert!(
        !mismatch.status.success(),
        "expected mismatched checkout with .git markers to refuse fail-closed"
    );
    let mismatch_stderr = String::from_utf8_lossy(&mismatch.stderr);
    assert!(
        mismatch_stderr.contains("other-checkout")
            && mismatch_stderr.contains("CARGO_TARGET_DIR")
            && mismatch_stderr.contains("cargo clean --manifest-path xtask/Cargo.toml -p xtask"),
        "unexpected mismatch stderr: {mismatch_stderr}"
    );
    assert!(
        !unset_dirty.status.success(),
        "expected unset CARGO_MANIFEST_DIR in marked fixture with bad.py to fail"
    );
    let dirty_stderr = String::from_utf8_lossy(&unset_dirty.stderr);
    assert!(
        dirty_stderr.contains("bad.py"),
        "expected diagnostic to name fixture bad.py (proving cwd was checked), got: {dirty_stderr}"
    );
    assert!(
        symlink_ok.status.success(),
        "expected symlinked same manifest dir to pass: stderr={}",
        String::from_utf8_lossy(&symlink_ok.stderr)
    );
    assert!(
        unset_inside_ok.status.success(),
        "expected direct invocation inside compiled checkout without CARGO_MANIFEST_DIR to pass: stderr={}",
        String::from_utf8_lossy(&unset_inside_ok.stderr)
    );
    Ok(())
}

/// Invoking `xtask` from another checkout's subdirectory must refuse fail-closed
/// for both unset and matching `CARGO_MANIFEST_DIR`.
#[cfg(unix)]
#[test]
fn xtask_binary_refuses_other_checkout_subdir_for_unset_and_matching_manifest_dir()
-> Result<(), String> {
    let live_manifest_dir = live_repo_root()?.join("xtask");
    let base = OwnedTempDir::new("other-subdir-guard")?;
    let other_checkout = base.path.join("other-checkout");
    let other_subdir = other_checkout.join("crates");
    std::fs::create_dir_all(&other_subdir)
        .map_err(|err| format!("failed to create other checkout subdir: {err}"))?;
    std::fs::write(other_checkout.join(".git"), "gitdir: /tmp/fake\n")
        .map_err(|err| format!("failed to write .git marker: {err}"))?;

    let outside_subdir = Command::new(env!("CARGO_BIN_EXE_xtask"))
        .args(["verify", "--check", "check_no_python"])
        .env_remove("CARGO_MANIFEST_DIR")
        .current_dir(&other_subdir)
        .output()
        .map_err(|err| format!("failed to run xtask in outside subdir: {err}"))?;
    assert!(
        !outside_subdir.status.success(),
        "expected unset CARGO_MANIFEST_DIR inside another checkout's subdir to refuse fail-closed"
    );
    let outside_stderr = String::from_utf8_lossy(&outside_subdir.stderr);
    assert!(
        outside_stderr.contains("inside another checkout rather than at its root")
            && outside_stderr.contains("other-checkout")
            && outside_stderr.contains("Change into the target checkout root"),
        "unexpected outside subdir stderr: {outside_stderr}"
    );

    let matching_outside_subdir = Command::new(env!("CARGO_BIN_EXE_xtask"))
        .args(["verify", "--check", "check_no_python"])
        .env("CARGO_MANIFEST_DIR", &live_manifest_dir)
        .current_dir(&other_subdir)
        .output()
        .map_err(|err| format!("failed to run matching xtask in outside subdir: {err}"))?;
    assert!(
        !matching_outside_subdir.status.success(),
        "expected matching CARGO_MANIFEST_DIR inside another checkout's subdir to refuse fail-closed"
    );
    let matching_outside_stderr = String::from_utf8_lossy(&matching_outside_subdir.stderr);
    assert!(
        matching_outside_stderr.contains("inside another checkout rather than at its root")
            && matching_outside_stderr.contains("other-checkout")
            && matching_outside_stderr.contains("Change into the target checkout root"),
        "unexpected matching outside subdir stderr: {matching_outside_stderr}"
    );
    Ok(())
}

/// Invoking `xtask` from a subdirectory inside a nested worktree beneath the
/// compiled checkout must refuse fail-closed for both unset and matching
/// `CARGO_MANIFEST_DIR` instead of silently checking the outer compiled checkout.
#[cfg(unix)]
#[test]
fn xtask_binary_refuses_nested_worktree_subdir_when_manifest_dir_unset() -> Result<(), String> {
    let compiled_root = live_repo_root()?;
    let target_dir = compiled_root.join("target");
    std::fs::create_dir_all(&target_dir)
        .map_err(|err| format!("failed to ensure target dir for nested fixture: {err}"))?;
    let nested_base = OwnedTempDir::new_in(&target_dir, "nested-worktree")?;
    let nested_worktree = nested_base.path.join(".worktrees/b");
    let nested_subdir = nested_worktree.join("crates");
    std::fs::create_dir_all(&nested_subdir)
        .map_err(|err| format!("failed to create nested worktree subdir: {err}"))?;
    std::fs::write(nested_worktree.join(".git"), "gitdir: /tmp/fake-nested\n")
        .map_err(|err| format!("failed to write nested .git marker: {err}"))?;

    let nested_subdir_out = Command::new(env!("CARGO_BIN_EXE_xtask"))
        .args(["verify", "--check", "check_no_python"])
        .env_remove("CARGO_MANIFEST_DIR")
        .current_dir(&nested_subdir)
        .output()
        .map_err(|err| format!("failed to run xtask in nested worktree subdir: {err}"))?;

    assert!(
        !nested_subdir_out.status.success(),
        "expected unset CARGO_MANIFEST_DIR inside a nested worktree subdir to refuse fail-closed"
    );
    let nested_stderr = String::from_utf8_lossy(&nested_subdir_out.stderr);
    assert!(
        nested_stderr.contains("inside another checkout rather than at its root")
            && nested_stderr.contains(".worktrees/b/crates")
            && nested_stderr.contains("Change into the target checkout root"),
        "unexpected nested worktree subdir stderr: {nested_stderr}"
    );

    let nested_matching_out = Command::new(env!("CARGO_BIN_EXE_xtask"))
        .args(["verify", "--check", "check_no_python"])
        .env("CARGO_MANIFEST_DIR", compiled_root.join("xtask"))
        .current_dir(&nested_subdir)
        .output()
        .map_err(|err| format!("failed to run matching xtask in nested worktree subdir: {err}"))?;

    assert!(
        !nested_matching_out.status.success(),
        "expected matching CARGO_MANIFEST_DIR inside a nested worktree subdir to refuse fail-closed"
    );
    let nested_matching_stderr = String::from_utf8_lossy(&nested_matching_out.stderr);
    assert!(
        nested_matching_stderr.contains("inside another checkout rather than at its root")
            && nested_matching_stderr.contains(".worktrees/b/crates")
            && nested_matching_stderr.contains("Change into the target checkout root"),
        "unexpected matching nested worktree subdir stderr: {nested_matching_stderr}"
    );
    Ok(())
}

fn check_absent_marker(path: &std::path::Path, err: &std::io::Error) -> Result<(), String> {
    if matches!(err.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) {
        Ok(())
    } else {
        Err(format!("cannot inspect checkout marker `{}`: {err}", path.display()))
    }
}

fn has_checkout_root_markers(dir: &std::path::Path) -> Result<bool, String> {
    let git_path = dir.join(".git");
    match std::fs::symlink_metadata(&git_path) {
        Ok(_) => return Ok(true),
        Err(err) => check_absent_marker(&git_path, &err)?,
    }
    let manifest_path = dir.join("xtask/Cargo.toml");
    match std::fs::metadata(&manifest_path) {
        Ok(meta) => Ok(meta.is_file()),
        Err(err) => {
            check_absent_marker(&manifest_path, &err)?;
            Ok(false)
        }
    }
}

fn any_ancestor_has_checkout_root_markers<'a>(
    ancestors: impl Iterator<Item = &'a std::path::Path>,
) -> Result<bool, String> {
    for ancestor in ancestors {
        if has_checkout_root_markers(ancestor)? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn verify_manifest_dir_in(
    compiled_dir: &std::path::Path,
    runtime_dir: Option<&std::path::Path>,
    current_dir: Option<&std::path::Path>,
) -> Result<std::path::PathBuf, String> {
    let compiled = std::fs::canonicalize(compiled_dir).map_err(|err| {
        format!(
            "cannot canonicalize compiled manifest directory `{}`: {err}",
            compiled_dir.display()
        )
    })?;
    let compiled_root = compiled
        .parent()
        .map(std::path::Path::to_path_buf)
        .ok_or_else(|| "xtask manifest has no parent repository directory".to_owned())?;
    if let Some(runtime_raw) = runtime_dir {
        let runtime = std::fs::canonicalize(runtime_raw).map_err(|err| {
            format!(
                "cannot canonicalize runtime CARGO_MANIFEST_DIR `{}`: {err}",
                runtime_raw.display()
            )
        })?;
        if runtime != compiled {
            return Err(format!(
                "test binary was built for manifest `{}`, not `{}`. Use a separate CARGO_TARGET_DIR per checkout or force a rebuild with `cargo clean --manifest-path xtask/Cargo.toml -p xtask`.",
                compiled.display(),
                runtime.display(),
            ));
        }
    }
    let current_dir = current_dir.ok_or_else(|| {
        "current directory is unavailable. Change into the target checkout before running tests."
            .to_owned()
    })?;
    let canonical_dir = std::fs::canonicalize(current_dir).map_err(|err| {
        format!("cannot canonicalize current directory `{}`: {err}", current_dir.display())
    })?;
    if canonical_dir != compiled_root {
        if has_checkout_root_markers(&canonical_dir)? {
            return Err(format!(
                "test binary was built for checkout `{}` (manifest `{}`), and current directory `{}` is another checkout root. Change into the target checkout before running tests, use a separate CARGO_TARGET_DIR per checkout, or force a rebuild with `cargo clean --manifest-path xtask/Cargo.toml -p xtask`.",
                compiled_root.display(),
                compiled.display(),
                current_dir.display(),
            ));
        }
        let marked_compiled_root = if has_checkout_root_markers(&compiled_root)? {
            Some(compiled_root.as_path())
        } else {
            None
        };
        let inside_other_checkout = any_ancestor_has_checkout_root_markers(
            canonical_dir
                .ancestors()
                .take_while(|ancestor| marked_compiled_root != Some(*ancestor))
                .skip(1),
        )?;
        if inside_other_checkout {
            return Err(format!(
                "test binary was built for checkout `{}` (manifest `{}`), and current directory `{}` is inside another checkout rather than at its root. Change into the target checkout before running tests, use a separate CARGO_TARGET_DIR per checkout, or force a rebuild with `cargo clean --manifest-path xtask/Cargo.toml -p xtask`.",
                compiled_root.display(),
                compiled.display(),
                current_dir.display(),
            ));
        }
        let inside_compiled =
            marked_compiled_root.is_some_and(|root| canonical_dir.starts_with(root));
        if runtime_dir.is_none() && !inside_compiled {
            return Err(format!(
                "test binary was built for checkout `{}` (manifest `{}`), and CARGO_MANIFEST_DIR is unset while current directory `{}` is outside any checkout. Change into the target checkout before running tests, use a separate CARGO_TARGET_DIR per checkout, or force a rebuild with `cargo clean --manifest-path xtask/Cargo.toml -p xtask`.",
                compiled_root.display(),
                compiled.display(),
                current_dir.display(),
            ));
        }
    }
    Ok(compiled)
}

fn live_repo_root() -> Result<std::path::PathBuf, String> {
    let runtime = std::env::var_os("CARGO_MANIFEST_DIR").map(std::path::PathBuf::from);
    let cwd = std::env::current_dir().ok();
    let compiled = verify_manifest_dir_in(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")),
        runtime.as_deref(),
        cwd.as_deref(),
    )?;
    compiled
        .parent()
        .map(std::path::Path::to_path_buf)
        .ok_or_else(|| "xtask manifest has no parent repository directory".to_owned())
}

#[test]
fn cli_bin_manifest_dir_guard_refuses_mismatched_runtime_and_other_or_nested_checkout()
-> Result<(), String> {
    let temp = OwnedTempDir::new("cli-manifest-guard")?;
    let fixture_root = temp.path.join("target");
    let compiled_root = fixture_root.join("checkout-a");
    let compiled_manifest = compiled_root.join("xtask");
    let compiled_subdir = compiled_root.join("crates");
    let nested_root = compiled_root.join(".worktrees/b");
    let nested_subdir = nested_root.join("crates");
    let other_dir = fixture_root.join("checkout-b");
    let other_manifest = other_dir.join("xtask");
    let other_subdir = other_dir.join("crates");
    for dir in
        [&compiled_manifest, &compiled_subdir, &nested_subdir, &other_manifest, &other_subdir]
    {
        std::fs::create_dir_all(dir).map_err(|err| err.to_string())?;
    }
    for (file, body) in [
        (compiled_root.join(".git"), "gitdir: /tmp/fake-a\n"),
        (nested_root.join(".git"), "gitdir: ../../../.git/worktrees/b\n"),
        (other_dir.join(".git"), "gitdir: /tmp/fake-b\n"),
        (compiled_subdir.join("xtask"), "not a dir\n"),
    ] {
        std::fs::write(file, body).map_err(|err| err.to_string())?;
    }

    let canonical_manifest =
        std::fs::canonicalize(&compiled_manifest).map_err(|err| err.to_string())?;
    let fs_root = canonical_manifest.ancestors().last().ok_or("no filesystem root")?;
    for cwd in [&compiled_root, &compiled_subdir] {
        for rt in [Some(compiled_manifest.as_path()), None] {
            assert_eq!(
                verify_manifest_dir_in(&compiled_manifest, rt, Some(cwd)),
                Ok(canonical_manifest.clone())
            );
        }
    }
    if !has_checkout_root_markers(fs_root)? {
        assert_eq!(
            verify_manifest_dir_in(&compiled_manifest, Some(&compiled_manifest), Some(fs_root)),
            Ok(canonical_manifest.clone())
        );
        let err = verify_manifest_dir_in(&compiled_manifest, None, Some(fs_root))
            .err()
            .ok_or("expected unset outside checkout to refuse")?;
        assert!(
            err.contains("CARGO_MANIFEST_DIR is unset") && err.contains("outside any checkout")
        );
    }

    let mismatch = verify_manifest_dir_in(&compiled_manifest, Some(&other_manifest), None)
        .err()
        .ok_or("expected mismatched runtime manifest to refuse")?;
    assert!(
        mismatch.contains("CARGO_TARGET_DIR")
            && mismatch.contains("cargo clean --manifest-path xtask/Cargo.toml -p xtask")
    );

    for (bad_cwd, expected) in [
        (&other_dir, "another checkout root"),
        (&nested_root, "another checkout root"),
        (&other_subdir, "inside another checkout rather than at its root"),
        (&nested_subdir, "inside another checkout rather than at its root"),
    ] {
        for rt in [Some(compiled_manifest.as_path()), None] {
            let err = verify_manifest_dir_in(&compiled_manifest, rt, Some(bad_cwd))
                .err()
                .ok_or("expected foreign or nested checkout to refuse")?;
            assert!(err.contains(expected), "unexpected error: {err}");
        }
    }
    let missing_dir = fixture_root.join("missing-cwd");
    for (rt, cwd) in [
        (Some(compiled_manifest.as_path()), None),
        (Some(compiled_manifest.as_path()), Some(missing_dir.as_path())),
        (None, None),
    ] {
        assert!(verify_manifest_dir_in(&compiled_manifest, rt, cwd).is_err());
    }

    #[cfg(unix)]
    {
        let broken_subdir = compiled_root.join("broken/sub");
        std::fs::create_dir_all(compiled_root.join("broken/xtask"))
            .map_err(|err| err.to_string())?;
        std::fs::create_dir_all(&broken_subdir).map_err(|err| err.to_string())?;
        std::os::unix::fs::symlink("Cargo.toml", compiled_root.join("broken/xtask/Cargo.toml"))
            .map_err(|err| err.to_string())?;
        let marker_err = verify_manifest_dir_in(&compiled_manifest, None, Some(&broken_subdir))
            .err()
            .ok_or("expected marker I/O error to refuse fail-closed")?;
        assert!(marker_err.contains("cannot inspect checkout marker"));
    }

    Ok(())
}

/// Every build and verification job in `.github/workflows/ci.yml` must wait for the
/// fast pre-build `merge-conflict` and `preflight` gates so conflicting or unnormalized
/// pull requests fail immediately before heavy runners start.
#[test]
fn ci_workflow_jobs_need_merge_conflict_gate() -> Result<(), String> {
    use yaml_rust2::{Yaml, YamlLoader};

    const MERGE_CONFLICT_JOB: &str = "merge-conflict";
    const PREFLIGHT_JOB: &str = "preflight";
    const FAST_GATE_JOBS: &[&str] = &[MERGE_CONFLICT_JOB, PREFLIGHT_JOB];
    const REQUIRED_DOWNSTREAM_JOBS: &[&str] = &["ci", "deny", "coverage"];
    const EXPECTED_CI_IF: &str = "always() && !cancelled()";
    const EXPECTED_CI_FAIL_FAST_IF: &str = "needs.preflight.result != 'success' || (needs.merge-conflict.result != 'success' && !(github.event_name == 'workflow_dispatch' && needs.merge-conflict.result == 'skipped'))";
    const EXPECTED_SKIP_ON_PREFLIGHT_IF: &str = "always() && !cancelled() && needs.preflight.result == 'success' && (needs.merge-conflict.result == 'success' || (github.event_name == 'workflow_dispatch' && needs.merge-conflict.result == 'skipped'))";

    let ci_path = live_repo_root()?.join(".github/workflows/ci.yml");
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
    use yaml_rust2::{Yaml, YamlLoader};

    let ci_path = live_repo_root()?.join(".github/workflows/ci.yml");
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

    use yaml_rust2::{Yaml, YamlLoader};

    let repo_root = live_repo_root()?;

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

fn ci_jobs() -> Result<yaml_rust2::yaml::Hash, String> {
    use yaml_rust2::{Yaml, YamlLoader};

    let ci = live_repo_root()?.join(".github/workflows/ci.yml");
    let text = std::fs::read_to_string(&ci).map_err(|err| format!("read ci.yml: {err}"))?;
    let docs = YamlLoader::load_from_str(&text).map_err(|err| format!("parse ci.yml: {err}"))?;
    docs.into_iter()
        .next()
        .and_then(Yaml::into_hash)
        .and_then(|mut workflow| workflow.remove(&Yaml::String("jobs".to_owned())))
        .and_then(Yaml::into_hash)
        .filter(|jobs| !jobs.is_empty())
        .ok_or_else(|| "ci.yml must define a non-empty `jobs` mapping".to_owned())
}

/// Counts the gate/build checkouts in the CI workflow (excluding the exact 3
/// closed trusted base-branch cancellation watchers), and how many name the
/// head commit of the PR.
fn checkouts_in_ci() -> Result<(usize, usize), String> {
    use yaml_rust2::Yaml;

    let mut all = 0usize;
    let mut named = 0usize;
    for (job_key, job_val) in ci_jobs()? {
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
            let expected = if job_id == "merge-conflict" {
                "${{ github.event.pull_request.head.sha }}"
            } else {
                "${{ github.event.pull_request.head.sha || github.sha }}"
            };
            if checkout_ref == expected {
                named += 1;
            }
        }
    }
    Ok((all, named))
}

/// Every gate/build checkout must explicitly name the pull request head.
/// Trusted `main` fail-fast watchers are exempt.
#[test]
fn ci_tests_the_head_commit_of_a_pull_request() {
    let checkouts = checkouts_in_ci();
    assert!(matches!(checkouts, Ok((5, _))), "setup: {checkouts:?}");
    assert!(
        checkouts.is_ok_and(|(all, named)| all == named),
        "CI does not name the commit that it tests"
    );
}

#[test]
fn ci_jobs_have_bounded_timeouts() -> Result<(), String> {
    let jobs = ci_jobs()?;
    let unbounded: Vec<_> = jobs
        .iter()
        .filter(|(_, job)| {
            !job["timeout-minutes"].as_i64().is_some_and(|minutes| (1..=60).contains(&minutes))
        })
        .map(|(id, _)| id.as_str())
        .collect();
    assert!(unbounded.is_empty(), "jobs without `timeout-minutes` from 1 to 60: {unbounded:?}");
    Ok(())
}

/// GitHub cancels a job at its limit, but a step at its limit fails. Only a
/// failure starts the fail-fast watchers, and it leaves time to upload the
/// telemetry.
#[test]
fn ci_gate_steps_end_before_their_job() -> Result<(), String> {
    use yaml_rust2::Yaml;

    let jobs = ci_jobs()?;
    for id in ["ci", "deny", "coverage"] {
        let job =
            jobs.get(&Yaml::String(id.to_owned())).ok_or_else(|| format!("missing job `{id}`"))?;
        let command = format!("cargo xtask {id}");
        let step = job["steps"]
            .as_vec()
            .into_iter()
            .flatten()
            .find(|step| step["run"].as_str().is_some_and(|run| run.starts_with(&command)))
            .ok_or_else(|| format!("job `{id}` must run `{command}`"))?;
        let limits = (step["timeout-minutes"].as_i64(), job["timeout-minutes"].as_i64());
        assert!(
            matches!(limits, (Some(step), Some(job)) if 0 < step && step < job),
            "`{command}` needs a shorter `timeout-minutes` than its job: {limits:?}"
        );
    }
    Ok(())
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

fn assert_ci_job_upload_step(
    steps: &[yaml_rust2::Yaml],
    job_id: &str,
    expected_dir: &str,
) -> Result<(), String> {
    use yaml_rust2::Yaml;

    let upload_step = steps
        .iter()
        .filter_map(Yaml::as_hash)
        .find(|s| {
            s.get(&Yaml::String("name".to_owned())).and_then(Yaml::as_str)
                == Some("Upload CI telemetry artifact")
        })
        .ok_or_else(|| format!("missing `Upload CI telemetry artifact` step in `{job_id}`"))?;
    assert_eq!(
        upload_step.get(&Yaml::String("if".to_owned())).and_then(Yaml::as_str),
        Some("always()"),
        "job `{job_id}` upload step must run with `if: always()`"
    );
    let uses = upload_step
        .get(&Yaml::String("uses".to_owned()))
        .and_then(Yaml::as_str)
        .unwrap_or_default();
    assert!(
        uses.starts_with("actions/upload-artifact@v"),
        "job `{job_id}` upload step must pin `actions/upload-artifact` to an explicit version tag"
    );
    let with_map = upload_step
        .get(&Yaml::String("with".to_owned()))
        .and_then(Yaml::as_hash)
        .ok_or_else(|| format!("missing `with` block on upload step in `{job_id}`"))?;
    assert_eq!(
        with_map.get(&Yaml::String("name".to_owned())).and_then(Yaml::as_str),
        Some(expected_dir)
    );
    assert_eq!(
        with_map.get(&Yaml::String("compression-level".to_owned())).and_then(Yaml::as_i64),
        Some(0),
        "job `{job_id}` upload step must set `compression-level: 0` to avoid double compression"
    );
    let retention = with_map.get(&Yaml::String("retention-days".to_owned())).and_then(Yaml::as_i64);
    assert!(
        retention.is_some_and(|days| (1..=14).contains(&days)),
        "job `{job_id}` upload step must set a short staging `retention-days` (got {retention:?})"
    );
    Ok(())
}

fn assert_ci_job_telemetry_steps(
    jobs: &yaml_rust2::yaml::Hash,
    job_id: &str,
) -> Result<(), String> {
    use yaml_rust2::Yaml;

    let Some(Yaml::Hash(job)) = jobs.get(&Yaml::String(job_id.to_owned())) else {
        return Err(format!("missing `{job_id}` job in ci.yml"));
    };
    if let Some(Yaml::Hash(job_env)) = job.get(&Yaml::String("env".to_owned())) {
        for (k, v) in job_env {
            let val = v.as_str().unwrap_or_default();
            assert!(
                !val.contains("runner."),
                "job `{job_id}` env key `{k:?}` must not reference `runner.*` context (GitHub rejects it at parse time)"
            );
        }
    }

    let Some(Yaml::Array(steps)) = job.get(&Yaml::String("steps".to_owned())) else {
        return Err(format!("missing `steps` in job `{job_id}`"));
    };
    let expected_dir = format!("ci-telemetry-{job_id}");
    let xtask_step = steps
        .iter()
        .filter_map(Yaml::as_hash)
        .find(|s| {
            s.get(&Yaml::String("run".to_owned()))
                .and_then(Yaml::as_str)
                .is_some_and(|r| r.contains(&format!("cargo xtask {job_id}")))
        })
        .ok_or_else(|| format!("missing `cargo xtask {job_id}` step in `{job_id}`"))?;
    let xtask_env = xtask_step
        .get(&Yaml::String("env".to_owned()))
        .and_then(Yaml::as_hash)
        .and_then(|e| e.get(&Yaml::String("SYMBIOTE_CI_TELEMETRY_DIR".to_owned())))
        .and_then(Yaml::as_str);
    assert!(
        xtask_env.is_some_and(|v| v.contains(&expected_dir)),
        "job `{job_id}` xtask step must set `SYMBIOTE_CI_TELEMETRY_DIR` in step-level env"
    );

    let package_step = steps
        .iter()
        .filter_map(Yaml::as_hash)
        .find(|s| {
            s.get(&Yaml::String("name".to_owned())).and_then(Yaml::as_str)
                == Some("Package CI telemetry bundle")
        })
        .ok_or_else(|| format!("missing `Package CI telemetry bundle` step in `{job_id}`"))?;
    assert_eq!(
        package_step.get(&Yaml::String("if".to_owned())).and_then(Yaml::as_str),
        Some("always()"),
        "job `{job_id}` packaging step must run with `if: always()`"
    );
    let package_env = package_step
        .get(&Yaml::String("env".to_owned()))
        .and_then(Yaml::as_hash)
        .and_then(|e| e.get(&Yaml::String("SYMBIOTE_CI_TELEMETRY_DIR".to_owned())))
        .and_then(Yaml::as_str);
    assert!(
        package_env.is_some_and(|v| v.contains(&expected_dir)),
        "job `{job_id}` packaging step must set `SYMBIOTE_CI_TELEMETRY_DIR` in step-level env"
    );
    let package_run = package_step
        .get(&Yaml::String("run".to_owned()))
        .and_then(Yaml::as_str)
        .unwrap_or_default();
    assert!(
        package_run.contains("zstd")
            && package_run.contains(".tar.zst.tmp")
            && package_run.contains("mv -f")
            && package_run.contains(&format!("ci-telemetry-{job_id}.tar.zst")),
        "job `{job_id}` packaging step must atomically stage and rename a Zstd `.tar.zst` bundle"
    );

    assert_ci_job_upload_step(steps, job_id, &expected_dir)
}

fn assert_nextest_ci_junit_config(
    path: &std::path::Path,
    min_overrides: usize,
) -> Result<(), String> {
    let raw = std::fs::read_to_string(path)
        .map_err(|err| format!("failed to read `{}`: {err}", path.display()))?;
    let doc: toml::Table =
        raw.parse().map_err(|err| format!("failed to parse `{}`: {err}", path.display()))?;
    let ci_profile = doc
        .get("profile")
        .and_then(toml::Value::as_table)
        .and_then(|p| p.get("ci"))
        .and_then(toml::Value::as_table)
        .ok_or_else(|| format!("missing `[profile.ci]` in `{}`", path.display()))?;
    assert_eq!(
        ci_profile.get("fail-fast").and_then(toml::Value::as_bool),
        Some(true),
        "expected `[profile.ci] fail-fast = true` in `{}`",
        path.display()
    );
    let junit = ci_profile
        .get("junit")
        .and_then(toml::Value::as_table)
        .ok_or_else(|| format!("missing `[profile.ci.junit]` in `{}`", path.display()))?;
    assert_eq!(junit.get("path").and_then(toml::Value::as_str), Some("junit.xml"));
    assert_eq!(junit.get("store-success-output").and_then(toml::Value::as_bool), Some(false));
    assert_eq!(junit.get("store-failure-output").and_then(toml::Value::as_bool), Some(true));
    let overrides = ci_profile
        .get("overrides")
        .and_then(toml::Value::as_array)
        .ok_or_else(|| format!("missing `[[profile.ci.overrides]]` in `{}`", path.display()))?;
    assert!(
        overrides.len() >= min_overrides,
        "expected at least {min_overrides} `[profile.ci.overrides]` entries in `{}`",
        path.display()
    );
    Ok(())
}

/// `.config/nextest.toml`, `xtask/.config/nextest.toml`, and `.github/workflows/ci.yml`
/// must configure `JUnit` timing export, per-suite slow overrides, and `if: always()`
/// atomic Zstd-compressed artifact upload (`compression-level: 0`, short retention) on
/// `ci`, `deny`, and `coverage` without referencing `runner.*` in job-level `env`.
#[test]
fn ci_workflow_and_nextest_export_zstd_telemetry_artifacts() -> Result<(), String> {
    use yaml_rust2::{Yaml, YamlLoader};

    let repo_root = live_repo_root()?;
    assert_nextest_ci_junit_config(&repo_root.join(".config/nextest.toml"), 3)?;
    assert_nextest_ci_junit_config(&repo_root.join("xtask/.config/nextest.toml"), 2)?;

    let ci_path = repo_root.join(".github/workflows/ci.yml");
    let content = std::fs::read_to_string(&ci_path)
        .map_err(|err| format!("failed to read `{}`: {err}", ci_path.display()))?;
    let docs = YamlLoader::load_from_str(&content)
        .map_err(|err| format!("failed to parse `{}`: {err}", ci_path.display()))?;
    let [Yaml::Hash(root)] = docs.as_slice() else {
        return Err(format!("expected a single YAML mapping in `{}`", ci_path.display()));
    };
    if let Some(Yaml::Hash(top_env)) = root.get(&Yaml::String("env".to_owned())) {
        for (k, v) in top_env {
            let val = v.as_str().unwrap_or_default();
            assert!(
                !val.contains("runner."),
                "workflow env key `{k:?}` must not reference `runner.*` context"
            );
        }
    }
    let Some(Yaml::Hash(jobs)) = root.get(&Yaml::String("jobs".to_owned())) else {
        return Err("missing `jobs` mapping in ci.yml".to_owned());
    };

    for job_id in ["ci", "deny", "coverage"] {
        assert_ci_job_telemetry_steps(jobs, job_id)?;
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn check_and_rti_distinguish_candidate_rejection_from_infrastructure() -> std::io::Result<()> {
    use std::fs;
    use std::os::unix::fs::PermissionsExt as _;

    let temp = std::env::temp_dir().join(format!("xtask-gate-exit-{}", std::process::id()));
    if temp.exists() {
        fs::remove_dir_all(&temp)?;
    }
    let dir = temp.join("repo");
    fs::create_dir_all(dir.join("src"))?;
    fs::create_dir_all(dir.join("xtask/src"))?;
    fs::write(
        dir.join("Cargo.toml"),
        "[package]\nname = \"gate_fixture\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[workspace]\nexclude = [\"xtask\"]\n",
    )?;
    fs::write(dir.join("src/lib.rs"), "pub fn ok() -> u32 { 1 }\n")?;
    fs::write(
        dir.join("xtask/Cargo.toml"),
        "[package]\nname = \"xtask\"\nversion = \"0.0.0\"\nedition = \"2024\"\n",
    )?;
    fs::write(dir.join("xtask/src/main.rs"), "fn main() {}\n")?;
    let fake_rti = temp.join("fake-rti.sh");
    fs::write(
        &fake_rti,
        "#!/bin/sh\nif [ \"${FAKE_RTI_SIGNAL:-0}\" = \"1\" ]; then\n  kill -9 $$\nfi\nexit \"${FAKE_RTI_CODE:-0}\"\n",
    )?;
    fs::set_permissions(&fake_rti, fs::Permissions::from_mode(0o755))?;

    let target_dir = temp.join("target");
    let run_xtask =
        |args: &[&str], envs: &[(&str, &str)]| -> std::io::Result<std::process::Output> {
            let mut cmd = Command::new(env!("CARGO_BIN_EXE_xtask"));
            cmd.current_dir(&dir)
                .args(args)
                .env("CARGO_TARGET_DIR", &target_dir)
                .env("RTI_BIN", &fake_rti);
            for (k, v) in envs {
                cmd.env(k, v);
            }
            cmd.output()
        };

    // Real `xtask rti` exit-code contract: raw 0 -> 0, raw 1 -> 3 (rejected), raw 2 -> 1 (invalid/infra), signal -> 1.
    assert_eq!(run_xtask(&["rti"], &[("FAKE_RTI_CODE", "0")])?.status.code(), Some(0));
    assert_eq!(run_xtask(&["rti"], &[("FAKE_RTI_CODE", "1")])?.status.code(), Some(3));
    assert_eq!(run_xtask(&["rti"], &[("FAKE_RTI_CODE", "2")])?.status.code(), Some(1));
    assert_eq!(run_xtask(&["rti"], &[("FAKE_RTI_SIGNAL", "1")])?.status.code(), Some(1));

    // Real `xtask check`: warning-producing crate exits 0 and forwards rendered warning on stderr.
    fs::write(dir.join("src/lib.rs"), "pub fn warn_me() -> u32 { let unused_var = 1u32; 1 }\n")?;
    let warn_ok = run_xtask(&["check"], &[])?;
    assert_eq!(
        warn_ok.status.code(),
        Some(0),
        "warning-only check must exit 0, stderr={}",
        String::from_utf8_lossy(&warn_ok.stderr)
    );
    let warn_stderr = String::from_utf8_lossy(&warn_ok.stderr);
    assert!(
        warn_stderr.contains("unused_var"),
        "exit-0 check must preserve rendered warnings on stderr, got: {warn_stderr}"
    );

    // Real `xtask check`: broken RUSTC exits 101 without compiler JSON -> 1 (infra).
    let broken_rustc = run_xtask(&["check"], &[("RUSTC", "/dev/null/rustc")])?;
    assert_eq!(
        broken_rustc.status.code(),
        Some(1),
        "broken RUSTC must report infra exit 1, stderr={}",
        String::from_utf8_lossy(&broken_rustc.stderr)
    );
    // Real `xtask check`: genuine compiler error emits compiler-message JSON on exit 101 -> 3 (rejected).
    fs::write(dir.join("src/lib.rs"), "pub fn broken() -> u32 { \"nope\" }\n")?;
    let compile_err = run_xtask(&["check"], &[])?;
    assert_eq!(
        compile_err.status.code(),
        Some(3),
        "compiler error must report rejected exit 3, stderr={}",
        String::from_utf8_lossy(&compile_err.stderr)
    );

    fs::remove_dir_all(&temp)?;
    Ok(())
}

#[cfg(unix)]
#[test]
fn try_reparent_pins_github_com_repo_even_with_conflicting_ambient_gh_host() -> std::io::Result<()>
{
    use std::fs;
    use std::os::unix::fs::PermissionsExt as _;

    let temp = std::env::temp_dir().join(format!("xtask-gh-host-pin-{}", std::process::id()));
    if temp.exists() {
        fs::remove_dir_all(&temp)?;
    }
    let repo = temp.join("repo");
    let bin_dir = temp.join("bin");
    fs::create_dir_all(&repo)?;
    fs::create_dir_all(&bin_dir)?;
    let mut init_cmd = Command::new("git");
    clear_caller_git_env(&mut init_cmd);
    let init = init_cmd
        .current_dir(&repo)
        .args(["init", "-q", "-b", "main"])
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_ALLOW_PROTOCOL", "file")
        .status()?;
    assert!(init.success());
    let mut add_remote_cmd = Command::new("git");
    clear_caller_git_env(&mut add_remote_cmd);
    let add_remote = add_remote_cmd
        .current_dir(&repo)
        .args(["remote", "add", "origin", "https://github.com/dkubb/symbiote.git"])
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_ALLOW_PROTOCOL", "file")
        .status()?;
    assert!(add_remote.success());

    let fake_gh = bin_dir.join("gh");
    fs::write(
        &fake_gh,
        "#!/bin/sh\nif [ \"$1\" = \"repo\" ] && [ \"$2\" = \"view\" ]; then\n  printf 'dkubb/symbiote\\n'\n  exit 0\nfi\nif [ \"$1\" = \"pr\" ] && [ \"$2\" = \"view\" ]; then\n  case \"$*\" in\n    *\"--repo github.com/dkubb/symbiote\"*) echo \"GH_HOST_PINNED_OK:$GH_HOST\" >&2; exit 1 ;;\n    *) echo \"MISSING_HOST_QUALIFIED_REPO:$*\" >&2; exit 2 ;;\n  esac\nfi\necho \"UNEXPECTED_GH:$*\" >&2\nexit 3\n",
    )?;
    fs::set_permissions(&fake_gh, fs::Permissions::from_mode(0o755))?;
    let path_env = format!("{}:{}", bin_dir.display(), std::env::var("PATH").unwrap_or_default());

    let mut out_cmd = Command::new(env!("CARGO_BIN_EXE_xtask"));
    clear_caller_git_env(&mut out_cmd);
    let out = out_cmd
        .current_dir(&repo)
        .args(["try-reparent", "dkubb/add/child", "--onto", "main", "--push-what-if"])
        .env("PATH", &path_env)
        .env("GH_HOST", "enterprise.example.test")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_ALLOW_PROTOCOL", "file")
        .output()?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("GH_HOST_PINNED_OK:enterprise.example.test"),
        "expected host-qualified --repo github.com/dkubb/symbiote under conflicting GH_HOST, stderr={stderr}"
    );

    fs::remove_dir_all(&temp)?;
    Ok(())
}
