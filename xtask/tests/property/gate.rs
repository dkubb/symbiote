use std::path::{Path, PathBuf};

use proptest::prelude::*;

use super::test_support::{COMPLETE, FAST, changes, output, read_log, repository};
use super::{
    Check, Level, cargo_commands, diff, execute, failure, invoke, parse, plan, rti_fallback, run,
};
use crate::domain::GateKind;

proptest! {
    #[test]
    fn selects_the_minimum_checks_for_every_combination(
        docs in any::<bool>(), rust in any::<bool>(), proof in any::<bool>(),
        dirty in any::<bool>(), standalone in any::<bool>(), suffix in "[a-z]{1,9}"
    ) {
        let mut paths = vec!["ordinary.txt"];
        let name = format!("crates/{suffix}/src/lib.rs");
        if docs { paths.push("docs/notes.md"); }
        if rust { paths.extend([name.as_str(); 2]); }
        if standalone { paths.push("xtask/Cargo.lock"); }
        let diff = changes(&paths, dirty, proof);
        let mut expected = vec![Check::Format, Check::Verify];
        let mut provisional = vec![Check::Format];
        if docs { expected.push(Check::Docs); }
        if rust || standalone {
            expected.extend([Check::Lint, Check::Nextest]);
            if proof { expected.push(Check::Verus); }
            expected.push(Check::Rti);
            provisional.push(if dirty { Check::Nextest } else { Check::Fast });
        }
        let actual = plan(Level::Publishable, &diff);
        prop_assert_eq!(actual.checks, expected);
        prop_assert_eq!(plan(Level::Provisional, &diff).checks, provisional);
        prop_assert_eq!(actual.packages.len(), usize::from(rust) + usize::from(standalone));
        prop_assert_eq!(actual.packages.contains(&PathBuf::from(format!("crates/{suffix}"))), rust);
        prop_assert_eq!(actual.packages.contains(Path::new("xtask")), standalone);
    }

    #[test]
    fn parses_levels_with_exactly_one_revision(base in "[A-Za-z0-9_]{1,36}", inline in any::<bool>()) {
        let mut args = if inline { vec![format!("--base={base}")] } else { vec!["--base".to_owned(), base.clone()] };
        args.extend(["--level=provisional".to_owned(), "--allow-should-panic".to_owned()]);
        let options = parse(&args).map_err(TestCaseError::fail)?;
        prop_assert_eq!(options.level, Level::Provisional);
        prop_assert!(options.allow_should_panic);
        prop_assert_eq!(options.base.as_ref().map(crate::domain::GitBaseRef::as_str), Some(base.as_str()));
        args.push("--base=other".to_owned());
        prop_assert!(parse(&args).is_err());
    }

    #[test]
    fn retries_only_incomplete_publishable_runs_and_passes_only_complete_reports(
        status in prop::sample::select(vec!["passed", "survived", "failed", "superseded", "incomplete"]),
        code in 0..=2i32
    ) {
        let report = COMPLETE.replace(":\"passed\"", &format!(":\"{status}\""));
        let result = rti_fallback(&output(code, &report), false);
        let verdict = result.ok();
        prop_assert_eq!(verdict == Some(super::RtiVerdict::Passed), code == 0 && status == "passed");
        prop_assert_eq!(verdict == Some(super::RtiVerdict::Incomplete), code == 2 && status == "incomplete");
    }

    #[test]
    fn refuses_passed_rti_reports_with_errors_missing_scope_or_empty_unjustified_scope(
        err_msg in "[a-z]{3,16}",
        doc_name in "[a-z]{1,10}",
        fast in any::<bool>(),
    ) {
        let with_error =
            serde_json::json!({"status": "passed", "scope": [{}], "error": err_msg}).to_string();
        let error_res = rti_fallback(&output(0, &with_error), fast);
        prop_assert!(error_res.as_ref().is_err_and(|msg| msg.contains(&err_msg)));

        let missing_scope = r#"{"status":"passed"}"#;
        let scope_err = rti_fallback(&output(0, missing_scope), fast);
        prop_assert!(scope_err.as_ref().is_err_and(|msg| msg.contains("missing RTI scope")));

        let empty_unjustified = serde_json::json!({
            "status": "passed",
            "scope": [],
            "skipped": [{"path": format!("{doc_name}.md")}]
        })
        .to_string();
        let publishable_empty = rti_fallback(&output(0, &empty_unjustified), false);
        prop_assert!(
            publishable_empty.as_ref().is_err_and(|msg| msg.contains("RTI selected no work"))
        );
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(6))]

    #[test]
    fn keeps_utf8_reasons_bounded_and_the_log_complete(characters in "[a-z界🦀]{1,40}", count in 1..150usize) {
        let body = format!("error: {}", characters.repeat(count));
        let message = failure("lint", &body);
        prop_assert!(message.starts_with("lint: "));
        prop_assert!(message.len() + 60 <= 1400);
        prop_assert_eq!(read_log(&message), body);
    }

    #[test]
    fn stops_at_the_first_failed_command_for_every_check(slug in "[a-z]{1,6}") {
        let diff = changes(&["xtask/src/main.rs", "README.md"], false, true);
        let labels = ["fmt-check", "verify", "docs", "lint", "nextest", "verus", "rti"];
        for (failure_index, label) in labels.iter().enumerate() {
            let mut calls = 0;
            let error = execute(Path::new("."), &diff, Level::Publishable, &mut |_, _, args, _| {
                calls += 1;
                if calls == failure_index + 1 { Err(slug.clone()) } else { Ok(output(0, if args == ["verus"] { "verus floor: xtask" } else { "" })) }
            }).unwrap_err();
            prop_assert!(error.starts_with(label));
            prop_assert_eq!(calls, failure_index + 1);
            prop_assert_eq!(read_log(&error), slug.as_str());
        }
    }

    #[test]
    fn stops_on_nonzero_xtask_check_exit_and_surfaces_diagnostic(
        code in 1..=3i32,
        detail in "[a-z0-9][a-z0-9 -]{1,20}[a-z0-9]",
    ) {
        let diff = changes(&["README.md", "xtask/src/main.rs"], false, true);
        let body = format!("noise\nerror: {detail}\ntrailer\n");
        for (failing_label, expected_kind, expected_calls) in [
            ("fmt-check", GateKind::FmtCheck, 1usize),
            ("verify", GateKind::Check, 2),
            ("docs", GateKind::Docs, 3),
            ("verus", GateKind::Verus, 6),
        ] {
            let mut calls = 0usize;
            let result = execute(Path::new("."), &diff, Level::Publishable, &mut |kind, _, args, _| {
                calls += 1;
                if args == [failing_label] {
                    assert_eq!(kind, expected_kind);
                    return Ok(output(code, &body));
                }
                Ok(output(0, if args == ["verus"] { "verus floor: xtask" } else { COMPLETE }))
            });
            let Err(err) = result else {
                return Err(TestCaseError::fail(format!(
                    "expected `{failing_label}` to fail with exit code {code}"
                )));
            };
            let expected_prefix = format!("{failing_label}: error: {detail}\n");
            prop_assert_eq!(calls, expected_calls);
            prop_assert!(err.starts_with(&expected_prefix));
            prop_assert!(read_log(&err).ends_with(&body));
        }
    }

    #[test]
    fn reports_fast_selection_gaps_and_keeps_failed_tests_red(
        owner in "[a-z_]{3,14}", code in 0..=2i32
    ) {
        let missing = format!("changed test module {owner} has no public owner");
        let report = serde_json::json!({"status":"incomplete","error":missing}).to_string();
        let diff = changes(&["xtask/src/main.rs"], false, false);
        for (body, fallback) in [
            (report.as_str(), true),
            (r#"{"status":"passed","scope":[]}"#, true),
            (r#"{"status":"passed","scope":[{}],"skipped":[{"path":"skipped.rs"}]}"#, true),
            (FAST, false),
        ] {
            let mut nextest = false;
            let lines = execute(Path::new("."), &diff, Level::Provisional, &mut |_, program, args, _| {
                if program == "rti" {
                    assert!(args.contains(&"--fast"));
                    assert!(!args.contains(&"--coverage") && !args.contains(&"--mutate"));
                    return Ok(output(if body == report { 2 } else { 0 }, body));
                }
                nextest |= args.starts_with(&["nextest", "run"]);
                Ok(output(0, ""))
            }).map_err(TestCaseError::fail)?;
            prop_assert_eq!(nextest, fallback);
            prop_assert_eq!(lines.last().unwrap().contains("fallback"), fallback);
        }
        prop_assert!(rti_fallback(&output(code, &owner), true).is_err());
    }

    #[test]
    fn checks_real_diff_lines_with_new_and_tracked_files(name in "[a-z]{1,8}") {
        let dir = repository().map_err(TestCaseError::fail)?;
        let file = "crates/a/src/lib.rs";
        let prefix = format!("#[ignore]\nfn old() {{}}\n// {name}\n");
        dir.write(file, &prefix).map_err(TestCaseError::fail)?;
        let options = parse(&[]).unwrap();
        let old = diff::inspect(&dir.path, &options).map_err(TestCaseError::fail)?;
        prop_assert!(old.dirty && !old.proofs);
        let mut calls = Vec::new();
        let lines = execute(&dir.path, &old, Level::Provisional, &mut |_, _, args, _| {
            calls.push(args.join(" "));
            Ok(output(0, ""))
        }).map_err(TestCaseError::fail)?;
        prop_assert!(calls[1].contains("-p alpha"));
        prop_assert!(!calls[1].contains("beta"));
        prop_assert!(lines.last().unwrap().contains("uncommitted"));
        dir.write("new.rs", "#[verin::closed_set]\nenum E { A }").unwrap();
        let opts = parse(&["--base=HEAD".into()]).unwrap();
        let diff = diff::inspect(&dir.path, &opts).map_err(TestCaseError::fail)?;
        prop_assert!(diff.proofs);
        let mut invocations = Vec::new();
        execute(&dir.path, &diff, Level::Publishable, &mut |_, program, args, _| {
            invocations.push(format!("{program} {}", args.join(" ")));
            Ok(output(0, if args == ["verus"] { "verus floor: alpha" } else { COMPLETE }))
        }).map_err(TestCaseError::fail)?;
        prop_assert!(invocations.last().unwrap().contains("--coverage --mutate"));
        for rule in ["#[ignore]", "#[should_panic]", "#![allow(x)]", "#[coverage(off)]", "unsafe"] {
            dir.write(file, &format!("{prefix}{rule}\nfn {name}() {{}}")).unwrap();
            let error = run(&dir.path, &[]).unwrap_err();
            prop_assert!(read_log(&error).contains(":4 adds"));
        }
        dir.write(".tools/verus-x86-linux/cargo-verus", "").unwrap();
        let env = invoke(&dir.path, GateKind::Verus, "env", &[], &[], std::env::current_exe).map_err(TestCaseError::fail)?;
        let vars = String::from_utf8_lossy(&env.stdout);
        let tools = dir.path.join(".tools/verus-x86-linux");
        prop_assert_eq!(crate::verus_runner::checkout_verus_dir(&dir.path), Some(tools));
        prop_assert_eq!(crate::verus_runner::checkout_verus_dir(&dir.path.join("missing")), None);
        prop_assert!(!vars.lines().any(|line| line.starts_with("CARGO_TARGET_DIR=")));
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(3))]

    #[test]
    fn rejects_divergent_bases_before_any_checks(branch in "other_[a-z]{1,12}") {
        super::test_support::check_non_ancestor(&branch).map_err(TestCaseError::fail)?;
    }

    #[test]
    fn leaves_the_choice_of_verus_to_xtask(chosen in "/[a-z]{1,12}/verus") {
        super::test_support::check_verus_settings(&chosen).map_err(TestCaseError::fail)?;
    }

    #[test]
    fn rejects_files_left_by_the_last_check(path in "new_[a-z]{1,12}") {
        super::test_support::check_final_tree(&path).map_err(TestCaseError::fail)?;
    }

    #[test]
    fn rejects_commits_made_during_the_checks(subject in "Add [a-z]{1,12}") {
        super::test_support::check_moved_head(&subject).map_err(TestCaseError::fail)?;
    }

    #[test]
    fn identifies_uncommitted_files_and_unfinished_subjects(name in "note_[a-z]{1,12}") {
        super::test_support::check_pre_push_refusals(&name).map_err(TestCaseError::fail)?;
    }

    #[test]
    fn stops_at_the_failed_branch_check(name in "[a-z]{1,12}", code in 1..=255i32) {
        super::test_support::check_pre_push_commands(&name, code).map_err(TestCaseError::fail)?;
    }

    #[test]
    fn keeps_invalid_inputs_separate_from_test_failures(name in "case_[a-z0-9]{1,12}") {
        super::test_support::check_inputs(&name).map_err(TestCaseError::fail)?;
        super::test_support::check_discovery_failures(&name).map_err(TestCaseError::fail)?;
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(3))]

    #[test]
    fn refuses_incomplete_proof_and_function_evidence(name in "other_[a-z]{1,12}") {
        super::test_support::check_rti_evidence(&name);
        super::test_support::check_skipped_rti(&name);
        super::test_support::check_proof_and_test_reports(&format!("xtask/src/{name}.rs"))
            .map_err(TestCaseError::fail)?;
    }

    #[test]
    fn detects_new_exemptions_across_unchanged_lines(name in "other_[a-z]{1,12}") {
        let dir = repository().map_err(TestCaseError::fail)?;
        let file = "crates/a/src/lib.rs";
        dir.write(file, &format!("// {name}\n#[ignore]\nfn old() {{}}\n")).unwrap();
        let options = parse(&[]).unwrap();
        prop_assert!(diff::inspect(&dir.path, &options).is_ok());
        dir.write(file, &format!("#[ignore]\nfn {name}() {{}}\nfn old() {{}}\n")).unwrap();
        prop_assert_eq!(diff::inspect(&dir.path, &options).err(), Some(format!("{file}:1 adds ignore")));
        for attr in ["#[r#ignore]", "#[cfg_attr(test, cfg_attr(unix, ignore))]", "#[unsafe(no_mangle)]"] {
            dir.write(file, &format!("{attr}\nfn {name}() {{}}\n")).unwrap();
            prop_assert!(diff::inspect(&dir.path, &options).is_err());
        }
        dir.write(file, &format!("#[cfg(ignore)] fn {name}() {{}}\nverus ! {{}}")).unwrap();
        prop_assert!(diff::inspect(&dir.path, &options).unwrap().proofs);
    }

    #[test]
    fn plans_mixed_workspace_and_xtask_commands_and_rejects_unowned_dirs(
        unowned in "unowned_[a-z]{1,8}",
        lint in any::<bool>(),
    ) {
        let dir = repository().map_err(TestCaseError::fail)?;
        let mixed = changes(&["crates/a/src/lib.rs", "xtask/src/main.rs"], false, false);
        let mixed_packages = plan(Level::Publishable, &mixed).packages;
        let commands =
            cargo_commands(&dir.path, &mixed_packages, lint).map_err(TestCaseError::fail)?;
        let rendered: Vec<String> = commands.iter().map(|args| args.join(" ")).collect();
        prop_assert!(rendered.iter().any(|cmd| cmd.contains("-p alpha")));
        prop_assert!(rendered.iter().any(|cmd| cmd.contains("--manifest-path xtask/Cargo.toml")));

        let unowned_dir = format!("crates/{unowned}");
        dir.write(&format!("{unowned_dir}/src/lib.rs"), "pub fn helper() {}\n")
            .map_err(TestCaseError::fail)?;
        dir.write("crates/a/Cargo.toml", "[package]\nname='alpha'\nversion='0.2.0'\n")
            .map_err(TestCaseError::fail)?;
        let options = parse(&[]).map_err(TestCaseError::fail)?;
        let inspected = diff::inspect(&dir.path, &options).map_err(TestCaseError::fail)?;
        let packages = plan(Level::Publishable, &inspected).packages;
        let err = cargo_commands(&dir.path, &packages, lint);
        prop_assert_eq!(err, Err(format!("no workspace package owns {unowned_dir}")));
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(3))]

    #[test]
    fn scopes_coverage_and_mutation_to_each_workspace(name in "check_[a-z]{1,12}") {
        super::judge_cases::check_routing(&name).map_err(TestCaseError::fail)?;
    }

    #[test]
    fn stops_before_mutation_when_inputs_are_unavailable(name in "pkg_[a-z]{1,12}") {
        super::judge_cases::check_coverage_inputs(&name).map_err(TestCaseError::fail)?;
        super::judge_cases::check_patch_and_copy(&name).map_err(TestCaseError::fail)?;
        super::judge_cases::check_unmeasured(&name).map_err(TestCaseError::fail)?;
    }

    #[test]
    fn preserves_existing_files_and_reports_mutation_failures(
        detail in "[a-z ]{1,40}", code in 1..=255i32
    ) {
        super::judge_cases::check_trial_collision(&detail).map_err(TestCaseError::fail)?;
        super::judge_cases::check_mutant_commands(&detail, code).map_err(TestCaseError::fail)?;
    }

    #[test]
    fn locates_uncovered_lines_and_survivors(line in 10..=100_000u64) {
        super::judge_cases::check_gaps(line).map_err(TestCaseError::fail)?;
        super::judge_cases::check_mutations(line).map_err(TestCaseError::fail)?;
    }
}
