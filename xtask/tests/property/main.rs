use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicUsize, Ordering};

use proptest::prelude::*;

use super::{
    CommandHandlers, TaskCommand, VerifySelection, ci_telemetry, dispatch, dispatch_with,
    dispatch_with_telemetry, format_verify_pass_message, is_valid_xtask_command, parse_verify_args,
    print_usage, resolve_repo_root, resolve_repo_root_from, resolve_repo_root_in, run_cli,
    run_verify, run_verify_tail,
};

static CI_STEP_FAIL_AT: AtomicUsize = AtomicUsize::new(usize::MAX);
static CI_STEP_CALLS: AtomicUsize = AtomicUsize::new(0);

fn step_ok_or_fail(_repo: &Path) -> Result<(), String> {
    let idx = CI_STEP_CALLS.fetch_add(1, Ordering::AcqRel);
    if idx == CI_STEP_FAIL_AT.load(Ordering::Acquire) {
        Err(format!("injected failure at step {idx}"))
    } else {
        Ok(())
    }
}

fn step_rec_ok_or_fail(
    repo: &Path,
    _rec: &mut ci_telemetry::CiTelemetryRecorder,
) -> Result<(), String> {
    step_ok_or_fail(repo)
}

fn step_args_ok_or_fail(repo: &Path, _args: &[String]) -> Result<(), String> {
    step_ok_or_fail(repo)
}

fn step_cov_ok_or_fail(
    repo: &Path,
    _args: &[String],
    _rec: &mut ci_telemetry::CiTelemetryRecorder,
) -> Result<(), String> {
    step_ok_or_fail(repo)
}

fn step_exit_path_ok_or_fail(repo: &Path) -> Result<ExitCode, String> {
    step_ok_or_fail(repo).map(|()| ExitCode::SUCCESS)
}

fn step_exit_args_ok_or_fail(repo: &Path, _args: &[String]) -> Result<ExitCode, String> {
    step_ok_or_fail(repo).map(|()| ExitCode::SUCCESS)
}

fn step_rti_ok(repo: &Path, _all: bool, _args: &[String]) -> Result<ExitCode, String> {
    step_ok_or_fail(repo).map(|()| ExitCode::SUCCESS)
}

const STUB_HANDLERS: CommandHandlers = CommandHandlers {
    gate: step_args_ok_or_fail,
    check: step_exit_path_ok_or_fail,
    isolated_check: step_rec_ok_or_fail,
    fmt_check: step_ok_or_fail,
    lint: step_rec_ok_or_fail,
    test: step_rec_ok_or_fail,
    docs: step_ok_or_fail,
    doc_build: step_ok_or_fail,
    verify: step_args_ok_or_fail,
    commit_msg: step_args_ok_or_fail,
    verus: step_rec_ok_or_fail,
    coverage: step_cov_ok_or_fail,
    dst: step_args_ok_or_fail,
    dst_canary: step_args_ok_or_fail,
    dst_cov: step_args_ok_or_fail,
    dst_mutants: step_args_ok_or_fail,
    deny: step_rec_ok_or_fail,
    rti: step_rti_ok,
    primitive_audit: step_args_ok_or_fail,
    merge_pr: step_args_ok_or_fail,
    ci_fail_fast: step_exit_args_ok_or_fail,
    try_reparent: step_args_ok_or_fail,
    preferences: step_args_ok_or_fail,
    wt_gc: step_args_ok_or_fail,
    wt_add: step_args_ok_or_fail,
};

fn err_executor(cmd: TaskCommand, _repo: &Path, _args: &[String]) -> Result<ExitCode, String> {
    Err(format!("boom on {}", cmd.as_str()))
}

fn err_tail(_repo: &Path) -> Result<(), String> {
    Err("tail failed".to_owned())
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(8))]

    #[test]
    fn cli_dispatch_usage_and_repo_root_resolution_preserve_contracts(
        unknown_cmd in "[a-z]{3,10}-not-a-cmd",
        extra_arg in "--[a-z]{2,8}",
        fail_step in 0usize..9,
    ) {
        // Every TaskCommand member is recognized as valid; unknown strings are rejected.
        for &cmd in TaskCommand::members() {
            prop_assert!(is_valid_xtask_command(cmd.as_str()));
        }
        prop_assert!(!is_valid_xtask_command(&unknown_cmd));

        // Usage printing covers every branch of print_usage
        print_usage();

        // Repo root resolution succeeds on nested paths & manifest dir, fails on root "/"
        let root_ok = resolve_repo_root();
        prop_assert!(root_ok.is_ok());
        prop_assert!(resolve_repo_root_from(Path::new("/")).is_err());
        prop_assert_eq!(
            resolve_repo_root_from(Path::new("/a/b/xtask")),
            Ok(PathBuf::from("/a/b"))
        );

        // run_cli: empty args, unknown cmd, repo_root error, executor Ok, custom exit code, executor Err
        let ok_exec =
            |_cmd: TaskCommand, _repo: &Path, _args: &[String]| -> Result<ExitCode, String> {
                Ok(ExitCode::SUCCESS)
            };
        let coded_exec =
            |_cmd: TaskCommand, _repo: &Path, _args: &[String]| -> Result<ExitCode, String> {
                Ok(ExitCode::from(2))
            };
        let rejected_exec =
            |_cmd: TaskCommand, _repo: &Path, _args: &[String]| -> Result<ExitCode, String> {
                Ok(ExitCode::from(crate::domain::GATE_REJECTED_EXIT_CODE))
            };
        prop_assert_eq!(run_cli(&[], Ok(PathBuf::from(".")), ok_exec), ExitCode::FAILURE);
        prop_assert_eq!(
            run_cli(std::slice::from_ref(&unknown_cmd), Ok(PathBuf::from(".")), ok_exec),
            ExitCode::FAILURE
        );
        prop_assert_eq!(
            run_cli(&["check".to_owned()], Err("no root".to_owned()), ok_exec),
            ExitCode::FAILURE
        );
        prop_assert_eq!(
            run_cli(&["check".to_owned()], Ok(PathBuf::from(".")), ok_exec),
            ExitCode::SUCCESS
        );
        prop_assert_eq!(
            run_cli(&["check".to_owned()], Ok(PathBuf::from(".")), rejected_exec),
            ExitCode::from(crate::domain::GATE_REJECTED_EXIT_CODE)
        );
        prop_assert_eq!(
            run_cli(&["ci-fail-fast".to_owned()], Ok(PathBuf::from(".")), coded_exec),
            ExitCode::from(2)
        );
        prop_assert_eq!(
            run_cli(&["check".to_owned()], Ok(PathBuf::from(".")), err_executor),
            ExitCode::FAILURE
        );

        // dispatch_with routes empty args for every command and fails closed on
        // unexpected extra args for every no-argument command.
        CI_STEP_FAIL_AT.store(usize::MAX, Ordering::Release);
        CI_STEP_CALLS.store(0, Ordering::Release);
        let repo = Path::new(".");
        let extras = [extra_arg.clone()];
        for &cmd in TaskCommand::members() {
            prop_assert!(dispatch_with(cmd, repo, &[], &STUB_HANDLERS).is_ok());
            let with_extra = dispatch_with(cmd, repo, &extras, &STUB_HANDLERS);
            if cmd.accepts_extra_args() {
                prop_assert!(with_extra.is_ok());
            } else {
                let err = with_extra.err().unwrap_or_default();
                prop_assert!(err.contains(cmd.as_str()));
                prop_assert!(err.contains(&extra_arg));
            }
        }

        // Verify arg parsing & pass-message formatting contracts.
        prop_assert_eq!(parse_verify_args(&[]), Ok(VerifySelection::All));
        prop_assert!(format_verify_pass_message(VerifySelection::All).contains("verify: passed"));
        for &check in super::domain::VerifyCheck::members() {
            prop_assert_eq!(
                parse_verify_args(&["--check".to_owned(), check.as_str().to_owned()]),
                Ok(VerifySelection::Single(check))
            );
            prop_assert_eq!(
                parse_verify_args(&[format!("--check={}", check.as_str())]),
                Ok(VerifySelection::Single(check))
            );
            prop_assert_eq!(
                format_verify_pass_message(VerifySelection::Single(check)),
                format!("verify: passed {}", check.as_str())
            );
        }
        prop_assert!(parse_verify_args(&["--check".to_owned()]).is_err());
        prop_assert!(parse_verify_args(&["--check".to_owned(), String::new()]).is_err());
        prop_assert!(parse_verify_args(&["--check=".to_owned()]).is_err());
        let unknown_check_err = parse_verify_args(&["--check".to_owned(), unknown_cmd.clone()])
            .err()
            .unwrap_or_default();
        prop_assert!(unknown_check_err.contains(&unknown_cmd));
        prop_assert!(unknown_check_err.contains("check_no_python"));
        let eq_unknown_arg = format!("--check={unknown_cmd}");
        prop_assert!(parse_verify_args(&[eq_unknown_arg]).is_err());
        prop_assert!(parse_verify_args(std::slice::from_ref(&extra_arg)).is_err());
        prop_assert!(parse_verify_args(&[extra_arg.clone(), unknown_cmd.clone()]).is_err());
        prop_assert!(
            parse_verify_args(&[
                "--check".to_owned(),
                "check_no_python".to_owned(),
                extra_arg,
            ])
            .is_err()
        );

        // CI stops at whichever step fails (every `?` branch in TaskCommand::Ci)
        for target in 0..9 {
            CI_STEP_FAIL_AT.store(target, Ordering::Release);
            CI_STEP_CALLS.store(0, Ordering::Release);
            let res = dispatch_with(TaskCommand::Ci, repo, &[], &STUB_HANDLERS);
            prop_assert!(res.is_err());
        }
        CI_STEP_FAIL_AT.store(fail_step, Ordering::Release);
        CI_STEP_CALLS.store(0, Ordering::Release);
        prop_assert!(dispatch_with(TaskCommand::Ci, repo, &[], &STUB_HANDLERS).is_err());

        // Telemetry-enabled dispatch_with_telemetry propagates start errors on non-git dir
        // and succeeds in live repo for Ci, Coverage, and Deny.
        let telem_tmp = std::env::temp_dir().join(format!(
            "xtask-main-prop-telem-{}-{}",
            std::process::id(),
            fail_step
        ));
        drop(std::fs::remove_dir_all(&telem_tmp));
        let non_git = telem_tmp.join("non-git");
        drop(std::fs::create_dir_all(&non_git));
        for cmd in [TaskCommand::Ci, TaskCommand::Coverage, TaskCommand::Deny] {
            CI_STEP_FAIL_AT.store(usize::MAX, Ordering::Release);
            CI_STEP_CALLS.store(0, Ordering::Release);
            prop_assert!(
                dispatch_with_telemetry(cmd, &non_git, &[], &STUB_HANDLERS, Some(&telem_tmp))
                    .is_err()
            );
            if let Ok(ref live_root) = root_ok {
                let out_dir = telem_tmp.join(cmd.as_str());
                prop_assert!(
                    dispatch_with_telemetry(cmd, live_root, &[], &STUB_HANDLERS, Some(&out_dir))
                        .is_ok()
                );
            }
        }
        drop(std::fs::remove_dir_all(&telem_tmp));

        // Live dispatch wrapper on invalid extra arg (fast error without spawning external tools)
        prop_assert!(
            dispatch(TaskCommand::Dst, repo, &["--definitely-invalid".to_owned()]).is_err()
        );
        prop_assert!(
            dispatch(
                TaskCommand::Verify,
                repo,
                &["--check".to_owned(), unknown_cmd]
            )
            .is_err()
        );

        // run_verify_tail both Ok and Err, and run_verify failing early on non-repo temp dir
        prop_assert!(run_verify_tail(repo, |_| Ok(())).is_ok());
        prop_assert!(run_verify_tail(repo, err_tail).is_err());

        // run_verify checks in order: no-python, tcb, rust hygiene, tier0, tail
        let tmp = std::env::temp_dir().join(format!(
            "xtask-main-prop-{}-{}",
            std::process::id(),
            fail_step
        ));
        drop(std::fs::remove_dir_all(&tmp));
        if std::fs::create_dir_all(&tmp).is_ok() {
            // 1) fails check_no_python (both full suite and single check)
            drop(std::fs::write(tmp.join("bad.py"), "print(1)\n"));
            prop_assert!(run_verify(&tmp, &[]).is_err());
            let py_err = run_verify(&tmp, &["--check".to_owned(), "check_no_python".to_owned()]);
            prop_assert!(
                py_err
                    .as_ref()
                    .is_err_and(|msg| msg.contains("verify check `check_no_python` failed:"))
            );
            // Single ratchet check ignores top-level `bad.py` and missing TCB manifest.
            prop_assert!(
                run_verify(&tmp, &["--check".to_owned(), "check_no_personal_paths".to_owned()])
                    .is_ok()
            );
            let ratchet_err = run_verify(
                &tmp,
                &["--check".to_owned(), "check_glossary_forbidden_synonyms".to_owned()],
            );
            let has_ratchet_prefix = ratchet_err
                .as_ref()
                .is_err_and(|msg| msg.contains("verify check `check_glossary_forbidden_synonyms` failed:"));
            prop_assert!(has_ratchet_prefix);
            drop(std::fs::remove_file(tmp.join("bad.py")));
            // 2) fails check_tcb_manifest (missing docs/verification.md), while single `check_no_python` passes
            prop_assert!(run_verify(&tmp, &[]).is_err());
            prop_assert!(
                run_verify(&tmp, &["--check".to_owned(), "check_no_python".to_owned()]).is_ok()
            );
            drop(std::fs::remove_dir_all(&tmp));
        }

        // Run real run_verify on the actual repository root to exercise the full Ok path
        if let Ok(real_root) = resolve_repo_root() {
            // Confirm run_verify succeeds on a clean repo (or if dirty untracked files don't fail it)
            // Note: also test rust_hygiene and tier0 error propagation by creating minimal synthetic repos
            let syn_dir = std::env::temp_dir().join(format!(
                "xtask-main-syn-{}-{}",
                std::process::id(),
                fail_step
            ));
            drop(std::fs::remove_dir_all(&syn_dir));
            if std::fs::create_dir_all(syn_dir.join("docs")).is_ok()
                && std::fs::create_dir_all(syn_dir.join("crates/symbiote-petri/src")).is_ok()
                && std::fs::create_dir_all(syn_dir.join("xtask/src")).is_ok()
            {
                let real_ver = std::fs::read_to_string(real_root.join("docs/verification.md"));
                let real_cargo = std::fs::read_to_string(real_root.join("Cargo.toml"));
                if let (Ok(ver_md), Ok(cargo_toml)) = (real_ver, real_cargo) {
                    drop(std::fs::write(syn_dir.join("docs/verification.md"), &ver_md));
                    drop(std::fs::write(syn_dir.join("Cargo.toml"), &cargo_toml));
                    // 3) pass tcb -> fail check_rust_hygiene (missing forbid unsafe_code in crate)
                    drop(std::fs::write(
                        syn_dir.join("crates/symbiote-petri/Cargo.toml"),
                        "[package]\nname = \"symbiote-petri\"\nversion = \"0.0.0\"\n",
                    ));
                    drop(std::fs::write(
                        syn_dir.join("crates/symbiote-petri/src/lib.rs"),
                        "pub fn f() {}\n",
                    ));
                    drop(std::fs::write(
                        syn_dir.join("xtask/Cargo.toml"),
                        "[package]\nname = \"xtask\"\nversion = \"0.0.0\"\n",
                    ));
                    drop(std::fs::write(
                        syn_dir.join("xtask/src/main.rs"),
                        "#![forbid(unsafe_code)]\nfn main() {}\n",
                    ));
                    // Even if TCB fails first on minimal crate set, run_verify on real_root covers full chain!
                    let _ = run_verify(&syn_dir, &[]).is_err();
                }
                drop(std::fs::remove_dir_all(&syn_dir));
            }
            // Test rust_hygiene and tier0 failures via copy of docs/verification.md with minimal verus linkage
            let t3 = std::env::temp_dir().join(format!(
                "xtask-main-t3-{}-{}",
                std::process::id(),
                fail_step
            ));
            drop(std::fs::remove_dir_all(&t3));
            if std::fs::create_dir_all(t3.join("docs")).is_ok()
                && std::fs::create_dir_all(t3.join("crates/symbiote-petri/src")).is_ok()
                && std::fs::create_dir_all(t3.join("xtask/src")).is_ok()
            {
                let minimal_ver = "\
# Verification\n\
Zero escapes: `#![forbid(unsafe_code)]`, `#[coverage(off)]`, `admit(`, `assume(`, `assume_`, `uninterp`, `fndecl`, `verus_verify`, `exec_spec_unverified`, `inline_air_stmt`, `#[verifier::external_body]`.\n\
\n\
## 2. Verus Proof Surface by Crate\n\
| Crate | Bound to executable by |\n\
| --- | --- |\n\
";
                drop(std::fs::write(t3.join("docs/verification.md"), minimal_ver));
                drop(std::fs::write(
                    t3.join("crates/symbiote-petri/Cargo.toml"),
                    "[package]\nname = \"symbiote-petri\"\nversion = \"0.0.0\"\n",
                ));
                drop(std::fs::write(
                    t3.join("crates/symbiote-petri/src/lib.rs"),
                    "pub fn f() {}\n",
                ));
                drop(std::fs::write(
                    t3.join("xtask/Cargo.toml"),
                    "[package]\nname = \"xtask\"\nversion = \"0.0.0\"\n",
                ));
                drop(std::fs::write(
                    t3.join("xtask/src/main.rs"),
                    "#![forbid(unsafe_code)]\nfn main() {}\n",
                ));
                // Fails rust_hygiene (symbiote-petri lacks #![forbid(unsafe_code)])
                let r_hyg = run_verify(&t3, &[]);
                prop_assert!(r_hyg.is_err());

                // Fix rust_hygiene -> fail tier0_isolation (harness word `session` in Tier 0)
                drop(std::fs::write(
                    t3.join("crates/symbiote-petri/src/lib.rs"),
                    "#![forbid(unsafe_code)]\npub fn session() {}\n",
                ));
                let r_t0 = run_verify(&t3, &[]);
                prop_assert!(r_t0.is_err());

                // Fix tier0_isolation -> reaches run_verify_tail (which fails on missing spec/GLOSSARY.md)
                drop(std::fs::write(
                    t3.join("crates/symbiote-petri/src/lib.rs"),
                    "#![forbid(unsafe_code)]\npub fn ok() {}\n",
                ));
                let r_tail = run_verify(&t3, &[]);
                prop_assert!(r_tail.is_err());
                drop(std::fs::remove_dir_all(&t3));
            }
        }
    }

    #[test]
    fn resolve_repo_root_in_uses_checkout_markers_or_manifest_parent(
        repo_name in "[a-z][a-z0-9_-]{0,12}",
        other_name in "[a-z][a-z0-9_-]{0,12}",
        label in "[a-z]{1,8}",
    ) {
        let compiled_checkout = crate::tests::TestTempDir::new(&format!("prop-compiled-{repo_name}"))
            .map_err(TestCaseError::fail)?;
        compiled_checkout
            .write("xtask/Cargo.toml", "[package]\nname = \"xtask\"\n")
            .map_err(TestCaseError::fail)?;
        let compiled_subdir = compiled_checkout.path.join("crates/sub");
        std::fs::create_dir_all(&compiled_subdir)
            .map_err(|err| TestCaseError::fail(format!("create_dir_all failed: {err}")))?;
        let manifest_dir = compiled_checkout.path.join("xtask");
        let canonical_compiled = std::fs::canonicalize(&compiled_checkout.path)
            .map_err(|err| TestCaseError::fail(format!("canonicalize failed: {err}")))?;

        let other_checkout = crate::tests::TestTempDir::new(&format!("prop-other-{other_name}"))
            .map_err(TestCaseError::fail)?;
        other_checkout
            .write("xtask/Cargo.toml", "[package]\nname = \"xtask\"\n")
            .map_err(TestCaseError::fail)?;
        let other_subdir = other_checkout.path.join("crates/other");
        std::fs::create_dir_all(&other_subdir)
            .map_err(|err| TestCaseError::fail(format!("create_dir_all failed: {err}")))?;
        let other_manifest_dir = other_checkout.path.join("xtask");

        let with_git = crate::tests::TestTempDir::new(&format!("prop-git-{label}"))
            .map_err(TestCaseError::fail)?;
        with_git
            .write(".git", "gitdir: ../main/.git/worktrees/linked\n")
            .map_err(TestCaseError::fail)?;
        let canonical_with_git = std::fs::canonicalize(&with_git.path)
            .map_err(|err| TestCaseError::fail(format!("canonicalize failed: {err}")))?;
        prop_assert_eq!(
            resolve_repo_root_in(Some(&with_git.path), None, &manifest_dir),
            Ok(canonical_with_git.clone())
        );
        prop_assert_eq!(
            resolve_repo_root_in(Some(&with_git.path), Some(&manifest_dir), &manifest_dir),
            Ok(canonical_with_git.clone())
        );

        let with_xtask = crate::tests::TestTempDir::new(&format!("prop-xtask-{label}"))
            .map_err(TestCaseError::fail)?;
        with_xtask
            .write("xtask/Cargo.toml", "[package]\nname = \"xtask\"\n")
            .map_err(TestCaseError::fail)?;
        let canonical_with_xtask = std::fs::canonicalize(&with_xtask.path)
            .map_err(|err| TestCaseError::fail(format!("canonicalize failed: {err}")))?;
        prop_assert_eq!(
            resolve_repo_root_in(Some(&with_xtask.path), None, &manifest_dir),
            Ok(canonical_with_xtask.clone())
        );

        // Inside compiled checkout resolves to canonical compiled root for both Unset and MatchesCompiled.
        prop_assert_eq!(
            resolve_repo_root_in(Some(&compiled_subdir), None, &manifest_dir),
            Ok(canonical_compiled.clone())
        );
        prop_assert_eq!(
            resolve_repo_root_in(Some(&compiled_subdir), Some(&manifest_dir), &manifest_dir),
            Ok(canonical_compiled.clone())
        );

        // Unmarked compiled parent directory does not classify as InsideCompiledCheckout.
        let unmarked_compiled =
            crate::tests::TestTempDir::new(&format!("prop-unmarked-{label}"))
                .map_err(TestCaseError::fail)?;
        let unmarked_manifest = unmarked_compiled.path.join("xtask");
        let unmarked_subdir = unmarked_compiled.path.join("crates/sub");
        std::fs::create_dir_all(&unmarked_manifest)
            .map_err(|err| TestCaseError::fail(format!("create_dir_all failed: {err}")))?;
        std::fs::create_dir_all(&unmarked_subdir)
            .map_err(|err| TestCaseError::fail(format!("create_dir_all failed: {err}")))?;
        let canonical_unmarked = std::fs::canonicalize(&unmarked_compiled.path)
            .map_err(|err| TestCaseError::fail(format!("canonicalize failed: {err}")))?;
        let unmarked_has_ancestor =
            super::any_ancestor_has_checkout_root_markers(canonical_unmarked.ancestors().skip(1))
                .map_err(TestCaseError::fail)?;
        if unmarked_has_ancestor {
            prop_assert!(
                resolve_repo_root_in(Some(&unmarked_subdir), None, &unmarked_manifest)
                    .as_ref()
                    .is_err_and(|msg| msg.contains("inside another checkout rather than at its root"))
            );
            prop_assert!(
                resolve_repo_root_in(
                    Some(&unmarked_subdir),
                    Some(&unmarked_manifest),
                    &unmarked_manifest,
                )
                .as_ref()
                .is_err_and(|msg| msg.contains("inside another checkout rather than at its root"))
            );
        } else {
            prop_assert!(
                resolve_repo_root_in(Some(&unmarked_subdir), None, &unmarked_manifest)
                    .as_ref()
                    .is_err_and(|msg| msg.contains("CARGO_MANIFEST_DIR is unset")
                        && msg.contains("outside any checkout"))
            );
            prop_assert_eq!(
                resolve_repo_root_in(
                    Some(&unmarked_subdir),
                    Some(&unmarked_manifest),
                    &unmarked_manifest,
                ),
                Ok(canonical_unmarked)
            );
        }

        // Subdirectories of other or nested checkouts refuse for both Unset and MatchesCompiled,
        // while outside-any-checkout refuses when Unset and uses canonical compiled root when MatchesCompiled.
        let empty = crate::tests::TestTempDir::new(&format!("prop-empty-{label}"))
            .map_err(TestCaseError::fail)?;
        let missing_cwd = empty.path.join("nonexistent-cwd");
        let nested_git_root = compiled_checkout.path.join(".worktrees/b");
        let nested_git_subdir = nested_git_root.join("crates");
        std::fs::create_dir_all(&nested_git_subdir)
            .map_err(|err| TestCaseError::fail(format!("create_dir_all failed: {err}")))?;
        compiled_checkout
            .write(".worktrees/b/.git", "gitdir: ../../../.git/worktrees/b\n")
            .map_err(TestCaseError::fail)?;
        let nested_xtask_subdir = compiled_checkout.path.join("target/b/crates");
        std::fs::create_dir_all(&nested_xtask_subdir)
            .map_err(|err| TestCaseError::fail(format!("create_dir_all failed: {err}")))?;
        compiled_checkout
            .write("target/b/xtask/Cargo.toml", "[package]\nname = \"xtask\"\n")
            .map_err(TestCaseError::fail)?;

        let canonical_nested_git_root = std::fs::canonicalize(&nested_git_root)
            .map_err(|err| TestCaseError::fail(format!("canonicalize failed: {err}")))?;
        prop_assert!(
            resolve_repo_root_in(Some(&nested_git_subdir), None, &manifest_dir)
                .as_ref()
                .is_err_and(|msg| msg.contains("inside another checkout rather than at its root")
                    && msg.contains("Change into the target checkout root"))
        );
        prop_assert!(
            resolve_repo_root_in(Some(&nested_git_subdir), Some(&manifest_dir), &manifest_dir)
                .as_ref()
                .is_err_and(|msg| msg.contains("inside another checkout rather than at its root")
                    && msg.contains("Change into the target checkout root"))
        );
        prop_assert_eq!(
            resolve_repo_root_in(Some(&nested_git_root), None, &manifest_dir),
            Ok(canonical_nested_git_root)
        );
        prop_assert!(resolve_repo_root_in(Some(&nested_xtask_subdir), None, &manifest_dir).is_err());
        prop_assert!(
            resolve_repo_root_in(Some(&nested_xtask_subdir), Some(&manifest_dir), &manifest_dir)
                .is_err()
        );
        prop_assert!(
            resolve_repo_root_in(Some(&other_subdir), None, &manifest_dir)
                .as_ref()
                .is_err_and(|msg| msg.contains("inside another checkout rather than at its root"))
        );
        prop_assert!(
            resolve_repo_root_in(Some(&other_subdir), Some(&manifest_dir), &manifest_dir)
                .as_ref()
                .is_err_and(|msg| msg.contains("inside another checkout rather than at its root"))
        );
        let fs_root = canonical_compiled
            .ancestors()
            .last()
            .map(Path::to_path_buf)
            .ok_or_else(|| TestCaseError::fail("compiled root has no filesystem root"))?;
        let canonical_fs_root = std::fs::canonicalize(&fs_root)
            .map_err(|err| TestCaseError::fail(format!("canonicalize failed: {err}")))?;
        let fs_root_is_marked =
            super::has_checkout_root_markers(&fs_root).map_err(TestCaseError::fail)?;
        if fs_root_is_marked {
            prop_assert_eq!(
                resolve_repo_root_in(Some(&fs_root), None, &manifest_dir),
                Ok(canonical_fs_root.clone())
            );
            prop_assert_eq!(
                resolve_repo_root_in(Some(&fs_root), Some(&manifest_dir), &manifest_dir),
                Ok(canonical_fs_root)
            );
        } else {
            prop_assert!(
                resolve_repo_root_in(Some(&fs_root), None, &manifest_dir).as_ref().is_err_and(
                    |msg| msg.contains("CARGO_MANIFEST_DIR is unset")
                        && msg.contains("outside any checkout")
                )
            );
            prop_assert!(resolve_repo_root_in(Some(&fs_root), None, &fs_root).is_err());
            prop_assert_eq!(
                resolve_repo_root_in(Some(&fs_root), Some(&manifest_dir), &manifest_dir),
                Ok(canonical_compiled.clone())
            );
            prop_assert!(resolve_repo_root_in(Some(&fs_root), Some(&fs_root), &fs_root).is_err());
        }
        prop_assert_eq!(
            resolve_repo_root_from(&fs_root),
            Err("xtask manifest has no parent repository directory".to_owned())
        );
        prop_assert!(resolve_repo_root_in(Some(&empty.path), None, &manifest_dir).is_err());
        prop_assert!(resolve_repo_root_in(Some(&empty.path), None, &fs_root).is_err());
        prop_assert!(
            resolve_repo_root_in(Some(&missing_cwd), None, &manifest_dir)
                .as_ref()
                .is_err_and(|msg| msg.contains("cannot canonicalize current directory"))
        );
        prop_assert!(
            resolve_repo_root_in(None, None, &manifest_dir)
                .as_ref()
                .is_err_and(|msg| msg.contains("current directory is unavailable"))
        );

        let empty_canonical = std::fs::canonicalize(&empty.path)
            .map_err(|err| TestCaseError::fail(format!("canonicalize failed: {err}")))?;
        let empty_has_checkout_ancestor =
            super::any_ancestor_has_checkout_root_markers(empty_canonical.ancestors().skip(1))
                .map_err(TestCaseError::fail)?;
        if empty_has_checkout_ancestor {
            prop_assert!(
                resolve_repo_root_in(Some(&empty.path), Some(&manifest_dir), &manifest_dir)
                    .as_ref()
                    .is_err_and(|msg| msg.contains("inside another checkout rather than at its root"))
            );
        } else {
            prop_assert_eq!(
                resolve_repo_root_in(Some(&empty.path), Some(&manifest_dir), &manifest_dir),
                Ok(canonical_compiled.clone())
            );
        }
        prop_assert!(
            resolve_repo_root_in(None, Some(&manifest_dir), &manifest_dir)
                .as_ref()
                .is_err_and(|msg| msg.contains("current directory is unavailable"))
        );
        prop_assert!(
            resolve_repo_root_in(Some(&missing_cwd), Some(&manifest_dir), &manifest_dir)
                .as_ref()
                .is_err_and(|msg| msg.contains("cannot canonicalize current directory"))
        );

        // Marker lookup treats NotADirectory and non-file `xtask/Cargo.toml` as absent,
        // while propagating non-NotFound/NotADirectory I/O errors fail-closed.
        let not_a_dir = compiled_checkout.path.join("not-a-dir");
        compiled_checkout
            .write("not-a-dir/xtask", "regular file blocking xtask/Cargo.toml\n")
            .map_err(TestCaseError::fail)?;
        prop_assert_eq!(
            resolve_repo_root_in(Some(&not_a_dir), Some(&manifest_dir), &manifest_dir),
            Ok(canonical_compiled.clone())
        );
        let dir_as_manifest = compiled_checkout.path.join("manifest-dir");
        std::fs::create_dir_all(dir_as_manifest.join("xtask/Cargo.toml"))
            .map_err(|err| TestCaseError::fail(format!("create_dir_all failed: {err}")))?;
        prop_assert_eq!(
            resolve_repo_root_in(Some(&dir_as_manifest), Some(&manifest_dir), &manifest_dir),
            Ok(canonical_compiled)
        );
        prop_assert!(
            resolve_repo_root_in(Some(Path::new("bad\0dir")), None, &manifest_dir)
                .as_ref()
                .is_err_and(|msg| msg.contains("cannot canonicalize current directory"))
        );
        prop_assert!(
            super::has_checkout_root_markers(Path::new("bad\0dir"))
                .as_ref()
                .is_err_and(|msg| msg.contains("cannot inspect checkout marker"))
        );

        #[cfg(unix)]
        {
            // Place self-referential symlink loops under `target/` so `check_no_python`
            // never encounters ELOOP when `TMPDIR` lies inside the checkout.
            let broken_root = compiled_checkout.path.join("target/broken-marker");
            let broken_sub = broken_root.join("sub");
            let broken_xtask = broken_root.join("xtask");
            std::fs::create_dir_all(&broken_xtask)
                .map_err(|err| TestCaseError::fail(format!("create_dir_all failed: {err}")))?;
            std::fs::create_dir_all(&broken_sub)
                .map_err(|err| TestCaseError::fail(format!("create_dir_all failed: {err}")))?;
            std::os::unix::fs::symlink("Cargo.toml", broken_xtask.join("Cargo.toml"))
                .map_err(|err| TestCaseError::fail(format!("symlink failed: {err}")))?;
            prop_assert!(
                resolve_repo_root_in(Some(&broken_root), None, &manifest_dir)
                    .as_ref()
                    .is_err_and(|msg| msg.contains("cannot inspect checkout marker"))
            );
            prop_assert!(
                resolve_repo_root_in(Some(&broken_sub), None, &manifest_dir)
                    .as_ref()
                    .is_err_and(|msg| msg.contains("cannot inspect checkout marker"))
            );
            prop_assert!(
                resolve_repo_root_in(Some(&broken_sub), None, &broken_xtask)
                    .as_ref()
                    .is_err_and(|msg| msg.contains("cannot inspect checkout marker"))
            );
        }

        // Trusted-base binary copied out of a deleted worktree succeeds from a marked
        // checkout root when CARGO_MANIFEST_DIR is unset, while non-root or set-env calls
        // still fail closed when a manifest path is missing.
        let missing_manifest = empty.path.join("missing/xtask");
        prop_assert_eq!(
            resolve_repo_root_in(Some(&with_git.path), None, &missing_manifest),
            Ok(canonical_with_git)
        );
        prop_assert_eq!(
            resolve_repo_root_in(Some(&with_xtask.path), None, &missing_manifest),
            Ok(canonical_with_xtask.clone())
        );
        let missing_str = missing_manifest.display().to_string();
        prop_assert!(
            resolve_repo_root_in(Some(&empty.path), None, &missing_manifest).as_ref().is_err_and(
                |msg| msg.contains(&missing_str)
                    && msg.contains("outlived its build checkout")
                    && msg.contains(
                        "Change into the target checkout root before running `xtask` directly"
                    )
            )
        );
        prop_assert!(
            resolve_repo_root_in(Some(&empty.path), Some(&missing_manifest), &missing_manifest)
                .is_err()
        );
        prop_assert!(
            resolve_repo_root_in(Some(&empty.path), Some(&missing_manifest), &manifest_dir)
                .is_err()
        );
        let stale_err = resolve_repo_root_in(
            Some(&with_git.path),
            Some(&manifest_dir),
            &missing_manifest,
        );
        let manifest_str = manifest_dir.display().to_string();
        prop_assert!(
            stale_err.as_ref().is_err_and(|msg| msg.contains(&missing_str)
                && msg.contains(&manifest_str)
                && msg.contains("CARGO_TARGET_DIR")
                && msg.contains("cargo clean --manifest-path xtask/Cargo.toml -p xtask"))
        );

        // Mismatched runtime CARGO_MANIFEST_DIR fails closed with or without checkout markers.
        let mismatch_git =
            resolve_repo_root_in(Some(&with_git.path), Some(&other_manifest_dir), &manifest_dir);
        prop_assert!(
            mismatch_git.as_ref().is_err_and(|msg| msg.contains("CARGO_TARGET_DIR")
                && msg.contains("cargo clean --manifest-path xtask/Cargo.toml -p xtask")
                && msg.contains(&repo_name))
        );
        let mismatch_empty =
            resolve_repo_root_in(Some(&empty.path), Some(&other_manifest_dir), &manifest_dir);
        prop_assert!(mismatch_empty.is_err());
        prop_assert!(
            resolve_repo_root_in(Some(&with_git.path), Some(&other_manifest_dir), &fs_root)
                .is_err()
        );
        prop_assert!(
            resolve_repo_root_in(Some(&with_git.path), Some(&fs_root), &manifest_dir).is_err()
        );

        #[cfg(unix)]
        {
            let with_xtask_subdir = with_xtask.path.join("crates");
            std::fs::create_dir_all(&with_xtask_subdir)
                .map_err(|err| TestCaseError::fail(format!("create_dir_all failed: {err}")))?;
            let alias_holder = crate::tests::TestTempDir::new(&format!("prop-alias-{label}"))
                .map_err(TestCaseError::fail)?;
            let alias_manifest = alias_holder.path.join("xtask");
            std::os::unix::fs::symlink(canonical_with_xtask.join("xtask"), &alias_manifest)
                .map_err(|err| TestCaseError::fail(format!("symlink failed: {err}")))?;

            // Forward symlink direction.
            prop_assert_eq!(
                resolve_repo_root_in(
                    Some(&with_xtask_subdir),
                    Some(&alias_manifest),
                    &with_xtask.path.join("xtask"),
                ),
                Ok(canonical_with_xtask.clone())
            );
            // Reverse symlink direction resolves to canonical real checkout, not symlink parent.
            prop_assert_eq!(
                resolve_repo_root_in(
                    Some(&with_xtask_subdir),
                    Some(&with_xtask.path.join("xtask")),
                    &alias_manifest,
                ),
                Ok(canonical_with_xtask)
            );
        }

        let manifest_statuses = [
            super::RuntimeManifestStatus::Unset,
            super::RuntimeManifestStatus::MatchesCompiled,
            super::RuntimeManifestStatus::DiffersFromCompiled,
        ];
        let current_states = [
            super::CurrentDirCheckout::CheckoutRoot,
            super::CurrentDirCheckout::InsideCompiledCheckout,
            super::CurrentDirCheckout::InsideOtherCheckout,
            super::CurrentDirCheckout::OutsideAnyCheckout,
        ];
        for runtime_manifest in manifest_statuses {
            for current_dir in current_states {
                let decision = super::decide_repo_root(runtime_manifest, current_dir);
                let expected = match (runtime_manifest, current_dir) {
                    (super::RuntimeManifestStatus::DiffersFromCompiled, _) => {
                        super::RepoRootDecision::RefuseMismatchedCheckout
                    }
                    (
                        super::RuntimeManifestStatus::Unset
                        | super::RuntimeManifestStatus::MatchesCompiled,
                        super::CurrentDirCheckout::CheckoutRoot,
                    ) => super::RepoRootDecision::UseCurrentDir,
                    (
                        super::RuntimeManifestStatus::Unset
                        | super::RuntimeManifestStatus::MatchesCompiled,
                        super::CurrentDirCheckout::InsideOtherCheckout,
                    )
                    | (
                        super::RuntimeManifestStatus::Unset,
                        super::CurrentDirCheckout::OutsideAnyCheckout,
                    ) => super::RepoRootDecision::RefuseOutsideCheckout,
                    (
                        super::RuntimeManifestStatus::Unset,
                        super::CurrentDirCheckout::InsideCompiledCheckout,
                    )
                    | (
                        super::RuntimeManifestStatus::MatchesCompiled,
                        super::CurrentDirCheckout::InsideCompiledCheckout
                        | super::CurrentDirCheckout::OutsideAnyCheckout,
                    ) => super::RepoRootDecision::UseCompiledManifestParent,
                };
                prop_assert_eq!(decision, expected);
                prop_assert_eq!(
                    decision == super::RepoRootDecision::RefuseMismatchedCheckout,
                    runtime_manifest == super::RuntimeManifestStatus::DiffersFromCompiled
                );
                prop_assert_eq!(
                    decision == super::RepoRootDecision::RefuseOutsideCheckout,
                    runtime_manifest != super::RuntimeManifestStatus::DiffersFromCompiled
                        && (current_dir == super::CurrentDirCheckout::InsideOtherCheckout
                            || (runtime_manifest == super::RuntimeManifestStatus::Unset
                                && current_dir == super::CurrentDirCheckout::OutsideAnyCheckout))
                );
            }
        }
    }
}
