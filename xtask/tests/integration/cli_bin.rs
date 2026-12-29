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

mod proptests {
    use std::process::Command;

    use proptest::prelude::*;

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
