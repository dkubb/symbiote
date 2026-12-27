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
