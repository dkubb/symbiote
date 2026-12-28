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

/// `mado check` reads its input when that is not a terminal. So it waits forever when `xtask` has
/// an input that nobody closes, as it does when an agent or a service starts it.
///
/// Known flaw: `T-BUG-XTASK-DOCS-WAITS-FOR-INPUT`. Remove `should_panic` with the fix.
#[cfg(unix)]
#[test]
#[should_panic(expected = "the linter got the input of xtask")]
fn docs_does_not_give_its_input_to_the_linter() {
    use std::io::Write as _;
    use std::os::unix::fs::PermissionsExt as _;

    let dir = std::env::temp_dir().join(format!("xtask-docs-input-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("a directory");
    let linter = dir.join("mado");
    let script =
        "#!/bin/sh\nif read -r line; then echo \"got $line\"; else echo 'got nothing'; fi\n";
    std::fs::write(&linter, script).expect("a linter");
    std::fs::set_permissions(&linter, std::fs::Permissions::from_mode(0o755)).expect("a mode");
    let path = std::env::var("PATH").expect("a path");
    let mut child = Command::new(env!("CARGO_BIN_EXE_xtask"))
        .arg("docs")
        .env("PATH", format!("{}:{path}", dir.display()))
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .expect("xtask starts");
    // With the fix nobody reads this, so that the write can fail.
    drop(child.stdin.take().map(|mut input| input.write_all(b"input\n")));
    let output = child.wait_with_output().expect("xtask ends");
    drop(std::fs::remove_dir_all(&dir));
    let told = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success() && told.contains("got "), "the linter did not run: {told}");
    assert!(told.contains("got nothing"), "the linter got the input of xtask");
}
