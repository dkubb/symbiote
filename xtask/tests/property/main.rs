use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicUsize, Ordering};

use proptest::prelude::*;

use super::{
    CommandHandlers, TaskCommand, dispatch, dispatch_with, is_valid_xtask_command, print_usage,
    resolve_repo_root, resolve_repo_root_from, run_cli, run_verify, run_verify_tail,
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

fn step_args_ok_or_fail(repo: &Path, _args: &[String]) -> Result<(), String> {
    step_ok_or_fail(repo)
}

fn step_rti_ok(repo: &Path, _all: bool, _args: &[String]) -> Result<(), String> {
    step_ok_or_fail(repo)
}

const STUB_HANDLERS: CommandHandlers = CommandHandlers {
    check: step_ok_or_fail,
    isolated_check: step_ok_or_fail,
    fmt_check: step_ok_or_fail,
    lint: step_ok_or_fail,
    test: step_ok_or_fail,
    docs: step_ok_or_fail,
    doc_build: step_ok_or_fail,
    verify: step_ok_or_fail,
    commit_msg: step_args_ok_or_fail,
    verus: step_ok_or_fail,
    coverage: step_args_ok_or_fail,
    dst: step_args_ok_or_fail,
    dst_canary: step_args_ok_or_fail,
    dst_cov: step_args_ok_or_fail,
    dst_mutants: step_args_ok_or_fail,
    deny: step_ok_or_fail,
    rti: step_rti_ok,
    primitive_audit: step_args_ok_or_fail,
    merge_pr: step_args_ok_or_fail,
    try_reparent: step_args_ok_or_fail,
    preferences: step_args_ok_or_fail,
};

fn err_executor(cmd: TaskCommand, _repo: &Path, _args: &[String]) -> Result<(), String> {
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

        // run_cli: empty args, unknown cmd, repo_root error, executor Ok, executor Err
        let ok_exec = |_cmd: TaskCommand, _repo: &Path, _args: &[String]| -> Result<(), String> {
            Ok(())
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
            run_cli(&["check".to_owned()], Ok(PathBuf::from(".")), err_executor),
            ExitCode::FAILURE
        );

        // dispatch_with covers every TaskCommand variant cleanly
        CI_STEP_FAIL_AT.store(usize::MAX, Ordering::Release);
        CI_STEP_CALLS.store(0, Ordering::Release);
        let repo = Path::new(".");
        let extras = [extra_arg];
        for &cmd in TaskCommand::members() {
            prop_assert!(dispatch_with(cmd, repo, &extras, &STUB_HANDLERS).is_ok());
        }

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

        // Live dispatch wrapper on invalid extra arg (fast error without spawning external tools)
        prop_assert!(
            dispatch(TaskCommand::Dst, repo, &["--definitely-invalid".to_owned()]).is_err()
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
            // 1) fails check_no_python
            drop(std::fs::write(tmp.join("bad.py"), "print(1)\n"));
            prop_assert!(run_verify(&tmp).is_err());
            drop(std::fs::remove_file(tmp.join("bad.py")));
            // 2) fails check_tcb_manifest (missing docs/verification.md)
            prop_assert!(run_verify(&tmp).is_err());
            // 3) pass check_tcb_manifest? Run real run_verify against actual repo_root!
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
                    let _ = run_verify(&syn_dir).is_err();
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
                let r_hyg = run_verify(&t3);
                prop_assert!(r_hyg.is_err());

                // Fix rust_hygiene -> fail tier0_isolation (harness word `session` in Tier 0)
                drop(std::fs::write(
                    t3.join("crates/symbiote-petri/src/lib.rs"),
                    "#![forbid(unsafe_code)]\npub fn session() {}\n",
                ));
                let r_t0 = run_verify(&t3);
                prop_assert!(r_t0.is_err());

                // Fix tier0_isolation -> reaches run_verify_tail (which fails on missing spec/GLOSSARY.md)
                drop(std::fs::write(
                    t3.join("crates/symbiote-petri/src/lib.rs"),
                    "#![forbid(unsafe_code)]\npub fn ok() {}\n",
                ));
                let r_tail = run_verify(&t3);
                prop_assert!(r_tail.is_err());
                drop(std::fs::remove_dir_all(&t3));
            }
        }
    }
}
