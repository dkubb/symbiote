use std::ffi::OsStr;
use std::fs;
use std::io;
use std::path::Path;
use std::process::ExitStatus;
use std::time::Duration;

use proptest::prelude::*;

use super::{
    CargoDiagnosticClass, ChildProcess, GateStepOutcome, ISOLATED_LIB_CHECK_FEATURES,
    NullStdinCommand, UNIFIED_CHECK_FEATURES, collect_isolated_manifest_features,
    collect_manifest_feature_flags, discover_isolated_lib_feature_checks,
    discover_isolated_schemars_test_packages, discover_package_dirs,
    discover_unified_check_features, extract_cargo_compiler_diagnostics,
    extract_cargo_rendered_messages, format_timeout, has_library_crates, has_manifest_feature,
    parse_manifest_table, parse_package_name, plan_lint_invocations, plan_test_invocations,
    resolve_rti_mutants_bin, rti_env_vars, rti_env_vars_with, run_cargo_check_status, run_check,
    run_check_with, run_deny, run_deny_with, run_doc_build, run_docs, run_fmt_check,
    run_fmt_check_with, run_gate_status, run_isolated_check, run_isolated_check_with, run_lint,
    run_lint_with, run_rti, run_rti_with, run_status, run_status_with_timeout, run_test,
    run_test_with, table_has_verus_verify, wait_child_with_timeout_inner,
};
use crate::coverage::DEFAULT_COVERAGE_TOOLCHAIN;
use crate::domain::{GATE_REJECTED_EXIT_CODE, GateKind};

struct PropFailingChild {
    killed: bool,
}

impl ChildProcess for PropFailingChild {
    fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        Err(io::Error::other("prop try_wait error"))
    }

    fn kill_and_reap(&mut self) -> Result<(), String> {
        self.killed = true;
        Err("descendants may still be running".to_owned())
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(6))]

    #[test]
    fn discovers_descendants_for_varied_root_pids(root in 1u32..100_000) {
        super::timeout_support::check_process_scans(root);
    }

    #[test]
    fn stops_reading_after_capture_is_dropped(byte in any::<u8>()) {
        super::timeout_support::check_reader_errors(byte);
    }

    #[test]
    fn preserves_explicit_git_repository_locations(git_dir in "[a-zA-Z0-9 _/-]{1,32}") {
        let command = NullStdinCommand::new("git", GateKind::LocalHelper)
            .env("GIT_DIR", &git_dir)
            .env("GIT_PAGER", "cat")
            .env_remove("GIT_PAGER")
            .build_command();
        prop_assert_eq!(
            command.get_envs().find(|(key, _)| *key == "GIT_DIR"),
            Some((OsStr::new("GIT_DIR"), Some(OsStr::new(&git_dir))))
        );
        prop_assert_eq!(
            command.get_envs().find(|(key, _)| *key == "GIT_PAGER"),
            Some((OsStr::new("GIT_PAGER"), None))
        );
        prop_assert_eq!(
            command.get_envs().find(|(key, _)| *key == "GIT_INDEX_FILE"),
            Some((OsStr::new("GIT_INDEX_FILE"), None))
        );
    }

    #[test]
    fn preserves_the_fast_flag_and_selection_without_heavy_phases(jobs in 1..128u8) {
        let args = ["--jobs".to_owned(), jobs.to_string(), "--fast".to_owned()];
        let mut seen = Vec::new();
        run_rti_with(Path::new("."), false, &args, "rti", &[], &mut |_, _, _, actual, _| {
            seen.extend(actual.iter().map(ToString::to_string));
            Ok(GateStepOutcome::Passed)
        }).map_err(TestCaseError::fail)?;
        prop_assert_eq!(seen, args);
    }

    #[test]
    fn manifest_discovery_planning_and_runner_wrappers_preserve_all_invariants(
        pkg_slug in "[a-z][a-z0-9_]{1,8}",
        all_funcs in any::<bool>(),
        has_libs in any::<bool>(),
        fail_at in 0usize..6,
    ) {
        let tmp = std::env::temp_dir().join(format!(
            "xtask-runner-prop-{}-{pkg_slug}",
            std::process::id()
        ));
        drop(fs::remove_dir_all(&tmp));
        let repo = tmp.join("repo");
        prop_assert!(fs::create_dir_all(&repo).is_ok());

        // resolve_rti_mutants_bin: explicit override, empty override, sibling release/debug bins, missing parent ("/")
        prop_assert_eq!(
            resolve_rti_mutants_bin(&repo, Some("/custom/mut".to_owned())),
            Some("/custom/mut".to_owned())
        );
        prop_assert_eq!(resolve_rti_mutants_bin(Path::new("/"), None), None);
        prop_assert_eq!(resolve_rti_mutants_bin(&repo, Some("   ".to_owned())), None);
        let debug_bin = tmp.join("verus-mutants/target/debug/cargo-verus-mutants");
        if let Some(p) = debug_bin.parent() {
            prop_assert!(fs::create_dir_all(p).is_ok());
        }
        prop_assert!(fs::write(&debug_bin, b"").is_ok());
        prop_assert_eq!(
            resolve_rti_mutants_bin(&repo, None),
            Some(debug_bin.to_string_lossy().into_owned())
        );
        let rel_bin = tmp.join("verus-mutants/target/release/cargo-verus-mutants");
        if let Some(p) = rel_bin.parent() {
            prop_assert!(fs::create_dir_all(p).is_ok());
        }
        prop_assert!(fs::write(&rel_bin, b"").is_ok());
        prop_assert_eq!(
            resolve_rti_mutants_bin(&repo, None),
            Some(rel_bin.to_string_lossy().into_owned())
        );

        // rti_env_vars_with & rti_env_vars
        let def_envs = rti_env_vars_with(Some(" ".to_owned()), Some(" ".to_owned()));
        prop_assert!(def_envs.iter().any(|(k, v)| *k == "RTI_COVERAGE_TOOLCHAIN" && v == DEFAULT_COVERAGE_TOOLCHAIN));
        prop_assert!(!def_envs.iter().any(|(k, _)| *k == "RTI_MUTANTS"));
        let custom_envs = rti_env_vars_with(Some("nightly-custom".to_owned()), Some("/bin/m".to_owned()));
        prop_assert!(custom_envs.iter().any(|(k, v)| *k == "RTI_MUTANTS" && v == "/bin/m"));
        let live_envs = rti_env_vars(&repo);
        prop_assert!(live_envs.iter().any(|(k, _)| *k == "PROPTEST_DISABLE_FAILURE_PERSISTENCE"));

        // run_rti_with (both all_functions=false & true)
        let mut rti_seen = Vec::new();
        let rti_res = run_rti_with(
            &repo,
            all_funcs,
            &["--extra".to_owned()],
            "rti",
            &custom_envs,
            &mut |_r, gate, prog, args, _e| {
                rti_seen.push((gate, prog.to_owned(), args.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>()));
                Ok(GateStepOutcome::Passed)
            },
        );
        prop_assert_eq!(rti_res, Ok(GateStepOutcome::Passed));
        prop_assert_eq!(rti_seen[0].0, GateKind::Mutation);
        prop_assert_eq!(rti_seen[0].2.iter().any(|a| a == "--all-functions"), all_funcs);

        // run_gate_status: Passed (0), Rejected (matching code), Infrastructure (other code or signal)
        prop_assert_eq!(
            run_gate_status(&repo, GateKind::LocalHelper, "/bin/sh", &["-c", "exit 0"], &[], 1),
            Ok(GateStepOutcome::Passed)
        );
        prop_assert_eq!(
            run_gate_status(&repo, GateKind::LocalHelper, "/bin/sh", &["-c", "exit 1"], &[], 1),
            Ok(GateStepOutcome::Rejected)
        );
        prop_assert!(
            run_gate_status(&repo, GateKind::LocalHelper, "/bin/sh", &["-c", "exit 127"], &[], 1)
                .is_err()
        );
        prop_assert!(
            run_gate_status(
                &repo,
                GateKind::LocalHelper,
                "/bin/sh",
                &["-c", "kill -TERM $$"],
                &[],
                1
            )
            .is_err()
        );
        prop_assert_eq!(GateStepOutcome::Passed.into_exit_code(), std::process::ExitCode::SUCCESS);
        prop_assert_eq!(
            GateStepOutcome::Rejected.into_exit_code(),
            std::process::ExitCode::from(GATE_REJECTED_EXIT_CODE)
        );
        // run_cargo_check_status: affirmative validated-span source error JSON required, ToolchainFatal wins
        let err_json = r#"{"reason":"compiler-message","message":{"level":"error","message":"mismatched types","code":{"code":"E0308"},"spans":[{"file_name":"src/lib.rs","line_start":12}],"rendered":"err\n"}}"#;
        let warn_json = r#"{"reason":"compiler-message","message":{"level":"warning","message":"unused","spans":[{"file_name":"src/lib.rs","line_start":3}],"rendered":"warn\n"}}"#;
        let non_compiler_err_json = r#"{"reason":"build-script-executed","message":{"level":"error","spans":[{"file_name":"src/lib.rs","line_start":1}],"rendered":"ignored\n"}}"#;
        let build_json = r#"{"reason":"build-finished","success":false}"#;
        let bare_err_json = r#"{"reason":"compiler-message","message":{"level":"error","spans":[{"file_name":"src/lib.rs","line_start":4}]}}"#;
        let sysroot_err_json = r#"{"reason":"compiler-message","message":{"level":"error","message":"can't find crate for `core`","code":{"code":"E0463"},"spans":[{"file_name":"src/lib.rs","line_start":1}],"rendered":"sysroot\n"}}"#;
        let e0514_err_json = r#"{"reason":"compiler-message","message":{"level":"error","message":"incompatible metadata","code":{"code":"E0514"},"spans":[{"file_name":"src/lib.rs","line_start":2}],"rendered":"e0514-meta\n"}}"#;
        let e0786_err_json = r#"{"reason":"compiler-message","message":{"level":"error","message":"invalid metadata","code":{"code":"E0786"},"spans":[{"file_name":"src/lib.rs","line_start":2}],"rendered":"e0786-meta\n"}}"#;
        let user_e0463_json = r#"{"reason":"compiler-message","message":{"level":"error","message":"can't find crate for `other_crate`","code":{"code":"E0463"},"spans":[{"file_name":"src/lib.rs","line_start":5}],"rendered":"other\n"}}"#;
        let null_span_json = r#"{"reason":"compiler-message","message":{"level":"error","message":"null span","spans":[null],"rendered":"null-span\n"}}"#;
        let empty_obj_span_json = r#"{"reason":"compiler-message","message":{"level":"error","message":"empty obj","spans":[{}],"rendered":"empty-obj\n"}}"#;
        let blank_file_span_json = r#"{"reason":"compiler-message","message":{"level":"error","message":"blank file","spans":[{"file_name":" ","line_start":2}],"rendered":"blank-file\n"}}"#;
        let zero_line_span_json = r#"{"reason":"compiler-message","message":{"level":"error","message":"zero line","spans":[{"file_name":"src/lib.rs","line_start":0}],"rendered":"zero-line\n"}}"#;
        let linker_err_json = r#"{"reason":"compiler-message","message":{"level":"error","message":"linking with `cc` failed","spans":[],"rendered":"link\n"}}"#;
        let disk_full_json = r#"{"reason":"compiler-message","message":{"level":"error","message":"No space left on device","spans":[],"rendered":"disk\n"}}"#;
        prop_assert_eq!(
            extract_cargo_compiler_diagnostics(
                format!("junk\n{build_json}\n{non_compiler_err_json}\n{warn_json}\n{err_json}\n{bare_err_json}\n{sysroot_err_json}\n{e0514_err_json}\n{e0786_err_json}\n{user_e0463_json}\n{null_span_json}\n{empty_obj_span_json}\n{blank_file_span_json}\n{zero_line_span_json}\n{linker_err_json}\n{disk_full_json}\n").as_bytes()
            ),
            vec![
                (CargoDiagnosticClass::SourceError, "err\n".to_owned()),
                (CargoDiagnosticClass::SourceError, String::new()),
                (CargoDiagnosticClass::ToolchainFatal, "sysroot\n".to_owned()),
                (CargoDiagnosticClass::ToolchainFatal, "e0514-meta\n".to_owned()),
                (CargoDiagnosticClass::ToolchainFatal, "e0786-meta\n".to_owned()),
                (CargoDiagnosticClass::SourceError, "other\n".to_owned()),
                (CargoDiagnosticClass::Unattributed, "null-span\n".to_owned()),
                (CargoDiagnosticClass::Unattributed, "empty-obj\n".to_owned()),
                (CargoDiagnosticClass::Unattributed, "blank-file\n".to_owned()),
                (CargoDiagnosticClass::Unattributed, "zero-line\n".to_owned()),
                (CargoDiagnosticClass::Unattributed, "link\n".to_owned()),
                (CargoDiagnosticClass::Unattributed, "disk\n".to_owned()),
            ]
        );
        prop_assert_eq!(
            extract_cargo_rendered_messages(
                format!("junk\n{build_json}\n{warn_json}\n{bare_err_json}\n").as_bytes()
            ),
            vec!["warn\n".to_owned()]
        );
        prop_assert_eq!(
            run_cargo_check_status(
                &repo,
                GateKind::LocalHelper,
                "/bin/sh",
                &["-c", &format!("printf '%s\\n' '{warn_json}'; echo 'Finished' >&2; exit 0")],
                &[("CHECK_ENV", "1".to_owned())],
            ),
            Ok(GateStepOutcome::Passed)
        );
        prop_assert_eq!(
            run_cargo_check_status(
                &repo,
                GateKind::LocalHelper,
                "/bin/sh",
                &["-c", "exit 0"],
                &[],
            ),
            Ok(GateStepOutcome::Passed)
        );
        prop_assert_eq!(
            run_cargo_check_status(
                &repo,
                GateKind::LocalHelper,
                "/bin/sh",
                &["-c", &format!("printf '%s\\n' '{err_json}' '{linker_err_json}'; exit 101")],
                &[],
            ),
            Ok(GateStepOutcome::Rejected)
        );
        for (script, payload, needle) in [
            ("printf '%s\\n' \"$PAYLOAD\"; exit 101", format!("{sysroot_err_json}\n{err_json}"), "sysroot"),
            (
                "printf '%s\\n' \"$PAYLOAD\"; echo 'abort stderr' >&2; exit 101",
                format!("{e0514_err_json}\n{err_json}"),
                "e0514-meta",
            ),
            ("printf '%s\\n' \"$PAYLOAD\"; exit 101", format!("{e0786_err_json}\n{err_json}"), "e0786-meta"),
            (
                "printf '%s\\n' \"$PAYLOAD\"; exit 101",
                format!("{null_span_json}\n{empty_obj_span_json}\n{blank_file_span_json}\n{zero_line_span_json}"),
                "zero-line",
            ),
            ("printf '%s\\n' \"$PAYLOAD\"; exit 101", linker_err_json.to_owned(), "link"),
            ("printf '%s\\n' \"$PAYLOAD\"; exit 101", disk_full_json.to_owned(), "disk"),
        ] {
            let env_res = run_cargo_check_status(
                &repo,
                GateKind::LocalHelper,
                "/bin/sh",
                &["-c", script],
                &[("PAYLOAD", payload)],
            );
            let has_needle = env_res.as_ref().is_err_and(|e| {
                e.split_once("exited with").is_some_and(|(_, tail)| tail.contains(needle))
            });
            prop_assert!(has_needle);
        }
        let no_diag = run_cargo_check_status(
            &repo,
            GateKind::LocalHelper,
            "/bin/sh",
            &["-c", "echo 'rustc missing' >&2; exit 101"],
            &[],
        );
        let no_diag_has_msg = no_diag.as_ref().is_err_and(|e| {
            e.split_once("exited with").is_some_and(|(_, tail)| tail.contains("rustc missing"))
        });
        prop_assert!(no_diag_has_msg);
        let warn_only = run_cargo_check_status(
            &repo,
            GateKind::LocalHelper,
            "/bin/sh",
            &["-c", &format!("printf '%s\\n' '{warn_json}'; exit 101")],
            &[],
        );
        prop_assert!(warn_only.is_err());
        let wrong_code = run_cargo_check_status(
            &repo,
            GateKind::LocalHelper,
            "/bin/sh",
            &["-c", &format!("printf '%s\\n' '{err_json}'; exit 1")],
            &[],
        );
        let wrong_code_has_err = wrong_code.as_ref().is_err_and(|e| {
            e.split_once("exited with").is_some_and(|(_, tail)| tail.contains("err"))
        });
        prop_assert!(wrong_code_has_err);
        prop_assert!(
            run_cargo_check_status(
                &repo,
                GateKind::LocalHelper,
                "/nonexistent/symbiote-missing-cargo",
                &[],
                &[],
            )
            .is_err()
        );

        // run_status: Ok, non-zero exit, spawn failure, timeout kill/reap, and NullStdinCommand paths
        prop_assert!(run_status(&repo, GateKind::LocalHelper, "true", &[], &[("K", "V".to_owned())]).is_ok());
        prop_assert!(run_status(&repo, GateKind::LocalHelper, "false", &["arg"], &[]).is_err());
        prop_assert!(run_status(&repo, GateKind::LocalHelper, "/nonexistent/symbiote-missing-bin", &[], &[]).is_err());
        prop_assert_eq!(format_timeout(Duration::from_secs(3)), "3s");
        prop_assert_eq!(format_timeout(Duration::from_millis(25)), "25ms");
        let mut failing_child = PropFailingChild { killed: false };
        let wait_error = wait_child_with_timeout_inner(
            &mut failing_child,
            &pkg_slug,
            Duration::from_secs(1),
            Duration::from_millis(5),
        );
        prop_assert!(wait_error.is_err_and(|err| err.ends_with("\ndescendants may still be running")));
        prop_assert!(failing_child.killed);
        let null_status = NullStdinCommand::new("true", GateKind::LocalHelper)
            .current_dir(&repo)
            .suppress_stdio()
            .run_status("failed to spawn `true`");
        prop_assert!(null_status.is_ok_and(|s| s.success()));
        let null_out = NullStdinCommand::new("sh", GateKind::LocalHelper)
            .current_dir(&repo)
            .args(["-c", "if read -r line; then echo got; else echo eof; fi"])
            .run_output("failed to spawn `sh`");
        prop_assert!(null_out.as_ref().is_ok_and(|o| o.status.success() && String::from_utf8_lossy(&o.stdout).trim() == "eof"));
        let status_to = run_status_with_timeout(&repo, "sh", &["-c", "exec sleep 10"], &[], Duration::from_millis(30));
        prop_assert!(status_to.as_ref().is_err_and(|m| m.contains("did not end within")));
        let output_to = NullStdinCommand::new("sh", GateKind::LocalHelper)
            .current_dir(&repo)
            .args(["-c", "exec sleep 10"])
            .run_output_with_timeout("failed to spawn `sh`", Duration::from_millis(30));
        prop_assert!(output_to.as_ref().is_err_and(|m| m.contains("did not end within")));

        // Empty repo (no crates/, no apps/)
        prop_assert_eq!(discover_package_dirs(&repo), Ok(Vec::new()));
        prop_assert!(!has_library_crates(&repo));

        // Build synthetic workspace with crates & apps covering every manifest/feature/schema branch
        let c1 = repo.join("crates/c1");
        let c2 = repo.join("crates/c2");
        let c_no_lib = repo.join("crates/c_no_lib");
        let a1 = repo.join("apps/a1");
        prop_assert!(fs::create_dir_all(c1.join("src")).is_ok());
        prop_assert!(fs::create_dir_all(c1.join("tests/integration")).is_ok());
        prop_assert!(fs::create_dir_all(c2.join("src")).is_ok());
        prop_assert!(fs::create_dir_all(c2.join("tests")).is_ok());
        prop_assert!(fs::create_dir_all(&c_no_lib).is_ok());
        prop_assert!(fs::create_dir_all(a1.join("src")).is_ok());

        prop_assert!(fs::write(c1.join("src/lib.rs"), "").is_ok());
        prop_assert!(fs::write(c1.join("tests/integration/schema_tests.rs"), "").is_ok());
        prop_assert!(fs::write(
            c1.join("Cargo.toml"),
            "[package]\nname = \"c1\"\n[package.metadata.verus]\nverify = true\n[features]\nserde = []\nschemars = []\nproptest = []\n",
        ).is_ok());
        prop_assert!(fs::write(c2.join("src/lib.rs"), "").is_ok());
        prop_assert!(fs::write(c2.join("tests/schema_tests.rs"), "").is_ok());
        prop_assert!(fs::write(c2.join("Cargo.toml"), "[package]\nname = \"c2\"\n").is_ok());
        prop_assert!(fs::write(a1.join("src/main.rs"), "").is_ok());
        prop_assert!(fs::write(a1.join("Cargo.toml"), "[package]\nname = \"a1\"\n[features]\nrouting = []\n").is_ok());

        prop_assert!(has_library_crates(&repo));
        let iso_checks = discover_isolated_lib_feature_checks(&repo);
        prop_assert!(iso_checks.is_ok());
        let sch_pkgs = discover_isolated_schemars_test_packages(&repo);
        prop_assert_eq!(sch_pkgs, Ok(vec!["c1".to_owned()]));
        let uni_feats = discover_unified_check_features(&repo);
        prop_assert!(uni_feats.is_ok());

        // Manifest helpers: parse_manifest_table, table_has_verus_verify, has_manifest_feature, parse_package_name, missing name errors
        prop_assert!(parse_manifest_table("invalid = [").is_err());
        prop_assert!(!has_manifest_feature("invalid = [", "serde"));
        prop_assert!(has_manifest_feature("[features]\nserde = []\n", "serde"));
        prop_assert_eq!(parse_package_name("[package]\nname = \"x\"\n"), Some("x".to_owned()));
        prop_assert_eq!(parse_package_name("[package]\nname = \"\"\n"), None);
        prop_assert_eq!(parse_package_name("invalid = ["), None);
        if let Ok(t) = parse_manifest_table("[package]\nname = \"c1\"\n[package.metadata.verus]\nverify = true\n") {
            prop_assert!(table_has_verus_verify(&t));
        }
        if let Ok(t) = parse_manifest_table("[package]\nname = \"c2\"\n") {
            prop_assert!(!table_has_verus_verify(&t));
        }
        prop_assert!(collect_isolated_manifest_features("[features]\nserde = []\n", ISOLATED_LIB_CHECK_FEATURES).is_err());
        prop_assert!(collect_manifest_feature_flags("[features]\nserde = []\n", UNIFIED_CHECK_FEATURES).is_err());
        prop_assert_eq!(collect_isolated_manifest_features("[package]\nname = \"x\"\n", ISOLATED_LIB_CHECK_FEATURES), Ok(Vec::new()));
        prop_assert_eq!(collect_manifest_feature_flags("[package]\nname = \"x\"\n", UNIFIED_CHECK_FEATURES), Ok(Vec::new()));

        // Plan helpers (empty & non-empty features, with & without libs)
        prop_assert_eq!(plan_lint_invocations(&[]).len(), 2);
        prop_assert_eq!(plan_lint_invocations(&["c1/serde".to_owned()]).len(), 3);
        let t_empty = plan_test_invocations(&[], &[], has_libs);
        prop_assert_eq!(t_empty.len(), if has_libs { 3 } else { 2 });
        let t_full = plan_test_invocations(&["c1/serde".to_owned()], &["c1".to_owned()], has_libs);
        prop_assert_eq!(t_full.len(), if has_libs { 4 } else { 3 });

        // Driver *_with functions: Ok + every step failure/rejection branch
        prop_assert_eq!(
            run_check_with(&repo, &mut |_, _, _, _, _| Ok(GateStepOutcome::Passed)),
            Ok(GateStepOutcome::Passed)
        );
        prop_assert!(run_isolated_check_with(&repo, &mut |_, _, _, _, _| Ok(())).is_ok());
        prop_assert!(run_fmt_check_with(&repo, &mut |_, _, _, _, _| Ok(())).is_ok());
        prop_assert!(run_lint_with(&repo, &mut |_, _, _, _, _| Ok(())).is_ok());
        prop_assert!(run_test_with(&repo, &mut |_, _, _, _, _| Ok(())).is_ok());
        let telem_out = tmp.join("telem-out");
        let fixed_junit =
            crate::ci_telemetry::nextest_junit_path(&repo, false, Some(std::ffi::OsStr::new("ci")));
        prop_assert!(fs::create_dir_all(&fixed_junit).is_ok());
        if let Ok(mut rec) = crate::ci_telemetry::CiTelemetryRecorder::start_with(
            &repo,
            "ci",
            Some(&telem_out),
            |_| Ok(("1".repeat(40), "2".repeat(40))),
            crate::ci_telemetry::WorkflowMetadata::default,
        ) {
            prop_assert!(
                super::run_test_with_telemetry(
                    &repo,
                    &mut |_, _, _, _, _| Ok(()),
                    &mut rec,
                    Some(std::ffi::OsStr::new("ci")),
                )
                .is_err()
            );
            drop(fs::remove_dir(&fixed_junit));
            prop_assert!(
                super::run_test_with_telemetry(
                    &repo,
                    &mut |_, _, _, _, _| Ok(()),
                    &mut rec,
                    Some(std::ffi::OsStr::new("ci")),
                )
                .is_err()
            );
            prop_assert!(
                super::run_test_with_telemetry(
                    &repo,
                    &mut |_, _, _, _, _| Ok(()),
                    &mut rec,
                    Some(std::ffi::OsStr::new("default")),
                )
                .is_ok()
            );
        }
        prop_assert!(run_deny_with(&repo, |_, _, _, _, _| Ok(())).is_ok());

        for stop in 0..=4 {
            let mut n = 0usize;
            drop(run_check_with(&repo, &mut |_, _, _, _, _| {
                let cur = n;
                n += 1;
                if cur == stop { Err("fail".to_owned()) } else { Ok(GateStepOutcome::Passed) }
            }));
            let mut nr = 0usize;
            let rej = run_check_with(&repo, &mut |_, _, _, _, _| {
                let cur = nr;
                nr += 1;
                if cur == stop {
                    Ok(GateStepOutcome::Rejected)
                } else {
                    Ok(GateStepOutcome::Passed)
                }
            });
            if stop < 4 {
                prop_assert_eq!(rej, Ok(GateStepOutcome::Rejected));
            }
            let mut n2 = 0usize;
            drop(run_fmt_check_with(&repo, &mut |_, _, _, _, _| {
                let cur = n2;
                n2 += 1;
                if cur == stop { Err("fail".to_owned()) } else { Ok(()) }
            }));
            let mut n3 = 0usize;
            drop(run_lint_with(&repo, &mut |_, _, _, _, _| {
                let cur = n3;
                n3 += 1;
                if cur == stop { Err("fail".to_owned()) } else { Ok(()) }
            }));
            let mut n4 = 0usize;
            drop(run_test_with(&repo, &mut |_, _, _, _, _| {
                let cur = n4;
                n4 += 1;
                if cur == stop { Err("fail".to_owned()) } else { Ok(()) }
            }));
            let mut n5 = 0usize;
            drop(run_deny_with(&repo, |_, _, _, _, _| {
                let cur = n5;
                n5 += 1;
                if cur == stop { Err("fail".to_owned()) } else { Ok(()) }
            }));
        }
        prop_assert!(run_isolated_check_with(&repo, &mut |_, _, _, _, _| Err("iso".to_owned())).is_err());

        // run_check_with on empty repo (unified_features.is_empty() branch!)
        let empty_repo = tmp.join("empty_repo");
        prop_assert!(fs::create_dir_all(&empty_repo).is_ok());
        prop_assert_eq!(
            run_check_with(&empty_repo, &mut |_, _, _, _, _| Ok(GateStepOutcome::Passed)),
            Ok(GateStepOutcome::Passed)
        );

        // Discovery error branches: corrupt Cargo.toml in isolated/schemars/unified & unreadable dir
        let bad_repo = tmp.join("bad_repo");
        prop_assert!(fs::create_dir_all(bad_repo.join("crates/bad/src")).is_ok());
        prop_assert!(fs::create_dir_all(bad_repo.join("crates/bad/tests")).is_ok());
        prop_assert!(fs::write(bad_repo.join("crates/bad/src/lib.rs"), "").is_ok());
        prop_assert!(fs::write(bad_repo.join("crates/bad/tests/schema_tests.rs"), "").is_ok());
        prop_assert!(fs::write(bad_repo.join("crates/bad/Cargo.toml"), "not valid = [").is_ok());
        prop_assert!(discover_isolated_lib_feature_checks(&bad_repo).is_err());
        prop_assert!(discover_isolated_schemars_test_packages(&bad_repo).is_err());
        prop_assert!(discover_unified_check_features(&bad_repo).is_err());
        prop_assert!(
            run_check_with(&bad_repo, &mut |_, _, _, _, _| Ok(GateStepOutcome::Passed)).is_err()
        );
        // Mutating Cargo.toml after unified check hits `discover_isolated_lib_feature_checks(...)?` in `run_check_with`
        let race_repo = tmp.join("race_check_repo");
        prop_assert!(fs::create_dir_all(race_repo.join("crates/alpha/src")).is_ok());
        prop_assert!(fs::write(race_repo.join("crates/alpha/src/lib.rs"), "").is_ok());
        prop_assert!(
            fs::write(
                race_repo.join("crates/alpha/Cargo.toml"),
                "[package]\nname = \"alpha\"\n[features]\nserde = []\n",
            )
            .is_ok()
        );
        let mut race_steps = 0usize;
        let race_res = run_check_with(&race_repo, &mut |root, _, _, _, _| {
            race_steps += 1;
            if race_steps == 2 {
                fs::write(root.join("crates/alpha/Cargo.toml"), "[bad")
                    .map_err(|e| e.to_string())?;
            }
            Ok(GateStepOutcome::Passed)
        });
        prop_assert!(race_res.is_err());
        prop_assert!(run_isolated_check_with(&bad_repo, &mut |_, _, _, _, _| Ok(())).is_err());
        prop_assert!(run_lint_with(&bad_repo, &mut |_, _, _, _, _| Ok(())).is_err());
        prop_assert!(run_test_with(&bad_repo, &mut |_, _, _, _, _| Ok(())).is_err());
        // Valid TOML with schemars feature but missing package name -> error in discover_isolated_schemars_test_packages
        prop_assert!(fs::write(bad_repo.join("crates/bad/Cargo.toml"), "[features]\nschemars = []\n").is_ok());
        prop_assert!(discover_isolated_schemars_test_packages(&bad_repo).is_err());
        // Valid schemars package but bad unified check
        prop_assert!(fs::write(bad_repo.join("crates/bad/Cargo.toml"), "[package]\nname = \"b\"\n").is_ok());
        prop_assert!(fs::create_dir_all(bad_repo.join("apps/bad2")).is_ok());
        prop_assert!(fs::write(bad_repo.join("apps/bad2/Cargo.toml"), "bad = [").is_ok());
        prop_assert!(run_test_with(&bad_repo, &mut |_, _, _, _, _| Ok(())).is_err());
        // Unreadable Cargo.toml -> read_manifest_file error + unreadable crates/ dir -> discover_package_dirs error
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let unrd_toml = bad_repo.join("crates/bad/Cargo.toml");
            drop(fs::set_permissions(&unrd_toml, fs::Permissions::from_mode(0o000)));
            let r_iso = discover_isolated_lib_feature_checks(&bad_repo);
            let r_sch = discover_isolated_schemars_test_packages(&bad_repo);
            let r_uni = discover_unified_check_features(&bad_repo);
            drop(fs::set_permissions(&unrd_toml, fs::Permissions::from_mode(0o600)));
            prop_assert!(r_iso.is_err());
            prop_assert!(r_sch.is_err());
            prop_assert!(r_uni.is_err());

            let unrd_crates = tmp.join("unrd_repo/crates");
            prop_assert!(fs::create_dir_all(&unrd_crates).is_ok());
            drop(fs::set_permissions(&unrd_crates, fs::Permissions::from_mode(0o000)));
            let r_dir = discover_package_dirs(tmp.join("unrd_repo").as_path());
            let r_iso2 = discover_isolated_lib_feature_checks(tmp.join("unrd_repo").as_path());
            let r_sch2 = discover_isolated_schemars_test_packages(tmp.join("unrd_repo").as_path());
            let r_uni2 = discover_unified_check_features(tmp.join("unrd_repo").as_path());
            drop(fs::set_permissions(&unrd_crates, fs::Permissions::from_mode(0o700)));
            prop_assert!(r_dir.is_err());
            prop_assert!(r_iso2.is_err());
            prop_assert!(r_sch2.is_err());
            prop_assert!(r_uni2.is_err());
        }

        // Top-level thin wrappers fail cleanly on invalid/missing repos (no cargo builds triggered!)
        let missing_repo = tmp.join(format!("does_not_exist_{fail_at}"));
        let iso_bad = tmp.join("iso_bad_repo");
        prop_assert!(fs::create_dir_all(iso_bad.join("crates/broken/src")).is_ok());
        prop_assert!(fs::write(iso_bad.join("crates/broken/src/lib.rs"), "").is_ok());
        prop_assert!(fs::write(iso_bad.join("crates/broken/Cargo.toml"), "invalid = [").is_ok());
        prop_assert!(run_check(&missing_repo).is_err());
        prop_assert!(run_isolated_check(&iso_bad).is_err());
        prop_assert!(run_fmt_check(&missing_repo).is_err());
        prop_assert!(run_lint(&bad_repo).is_err());
        prop_assert!(run_test(&bad_repo).is_err());
        prop_assert!(run_docs(&missing_repo).is_err());
        prop_assert!(run_doc_build(&missing_repo).is_err());
        prop_assert!(run_deny(&missing_repo).is_err());
        prop_assert!(run_rti(&missing_repo, false, &[]).is_err());

        drop(fs::remove_dir_all(&tmp));
    }
}

#[test]
fn kills_children_and_grandchildren_on_timeout() -> Result<(), String> {
    super::timeout_support::check_tree_timeout()
}

#[test]
fn caps_output_drain_and_preserves_both_timeout_tails() -> Result<(), String> {
    super::timeout_support::check_output_limits("property")
}

#[test]
fn captures_large_output_from_reopened_pipes() -> Result<(), String> {
    super::timeout_support::check_large_output()
}
