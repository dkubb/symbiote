use std::path::{Path, PathBuf};

use super::test_support::{COMPLETE, FAST, changes, output, read_log, repository};
use super::{
    Check, Level, Options, cargo_commands, diff, execute, failure, invoke, parse, plan,
    rti_fallback, run,
};
use crate::domain::GateKind;
use crate::verus_runner::checkout_verus_dir;

#[test]
fn defaults_to_publishable_and_rejects_ambiguous_options() {
    assert_eq!(
        parse(&[]),
        Ok(Options { base: None, level: Level::Publishable, allow_should_panic: false })
    );
    for args in [
        vec!["--base"],
        vec!["--level=ci"],
        vec!["--unknown"],
        vec!["--base=-p"],
        vec!["--level", "publishable", "--level=provisional"],
        vec!["--allow-should-panic", "--allow-should-panic"],
        vec!["--base=HEAD", "--base=HEAD"],
    ] {
        assert!(parse(&args.into_iter().map(str::to_owned).collect::<Vec<_>>()).is_err());
    }
}

#[test]
fn rejects_a_tracked_file_changed_by_the_last_check() -> Result<(), String> {
    super::test_support::check_final_tree("Cargo.toml")
}

#[test]
fn rejects_a_commit_made_during_the_checks() -> Result<(), String> {
    super::test_support::check_moved_head("fixup! Add a note")
}

#[test]
fn refuses_dirty_paths_before_listing_all_unfinished_commits() -> Result<(), String> {
    super::test_support::check_pre_push_refusals("sample")
}

#[test]
fn runs_each_branch_check_once_and_leaves_review_open() -> Result<(), String> {
    super::test_support::check_pre_push_commands("sample", 1)
}

#[test]
fn chooses_only_the_checks_for_the_level_and_changed_files() {
    let docs = changes(&["a.md", "other"], true, false);
    let mixed = changes(
        &["a.markdown", "apps/b/src/main.rs", "crates/a/Cargo.toml", "xtask/Cargo.lock"],
        false,
        true,
    );
    assert_eq!(plan(Level::Publishable, &docs).checks, [Check::Format, Check::Verify, Check::Docs]);
    assert_eq!(plan(Level::Provisional, &docs).checks, [Check::Format]);
    let actual = plan(Level::Publishable, &mixed);
    assert_eq!(
        actual.checks,
        [
            Check::Format,
            Check::Verify,
            Check::Docs,
            Check::Lint,
            Check::Nextest,
            Check::Verus,
            Check::Rti
        ]
    );
    assert_eq!(actual.packages, ["apps/b", "crates/a", "xtask"].map(PathBuf::from).into());
    assert_eq!(plan(Level::Provisional, &mixed).checks, [Check::Format, Check::Fast]);
    let dirty = changes(&["xtask/src/main.rs"], true, false);
    assert_eq!(plan(Level::Provisional, &dirty).checks, [Check::Format, Check::Nextest]);
    assert_eq!(
        plan(Level::Publishable, &dirty).checks,
        [Check::Format, Check::Verify, Check::Lint, Check::Nextest, Check::Rti]
    );
}

#[test]
fn reads_committed_staged_unstaged_and_new_files_without_touching_the_index() -> Result<(), String>
{
    let dir = repository()?;
    let git = |args: &[&str]| diff::git(&dir.path, args);
    dir.write("change.md", "document")?;
    git(&["add", "change.md"])?;
    git(&["commit", "-qm", "Fixture change"])?;
    let committed = diff::inspect(&dir.path, &parse(&[])?)?;
    assert!(!committed.dirty);
    assert_eq!(committed.paths, ["change.md".to_owned()].into());
    dir.write("crates/a/src/lib.rs", "#[ignore]\nfn old() {}\nfn new() {}\n")?;
    dir.write("staged.rs", "#[verin::domain]\nstruct Id(u32);\n")?;
    git(&["add", "staged.rs"])?;
    dir.write("new file.rs", "// unsafe\nconst X: &str = \"#[allow(dead_code)]\";\n")?;
    let before = git(&["status", "--porcelain"])?;

    let current = diff::inspect(&dir.path, &parse(&["--base".into(), "HEAD".into()])?)?;

    assert_eq!(
        current.paths,
        ["crates/a/src/lib.rs", "staged.rs", "new file.rs"].map(str::to_owned).into()
    );
    assert!(current.dirty && current.proofs);
    assert_eq!(git(&["status", "--porcelain"])?, before);
    Ok(())
}

#[test]
fn rejects_only_added_rust_violations_and_allows_only_the_repro_exception() -> Result<(), String> {
    let dir = repository()?;
    for (source, rule) in [
        ("#![allow(dead_code)]", "allow"),
        ("#[cfg_attr(test, ignore)]", "ignore"),
        ("#[coverage (off)]", "coverage(off)"),
        ("unsafe fn f() {}", "unsafe"),
        ("#[should_panic(expected = \"oops\")]", "should_panic"),
    ] {
        dir.write(
            "crates/a/src/lib.rs",
            &format!("#[ignore]\nfn old() {{}}\n{source}\nfn f() {{}}\n"),
        )?;
        let err = run(&dir.path, &[]).unwrap_err();
        assert!(read_log(&err).contains(&format!("crates/a/src/lib.rs:3 adds {rule}")));
        let repro = parse(&["--allow-should-panic".into()])?;
        assert_eq!(diff::inspect(&dir.path, &repro).is_ok(), rule == "should_panic");
    }
    dir.write("new.rs", "#[ignore]\nfn f() {}")?;
    let err = run(&dir.path, &["--allow-should-panic".into()]).unwrap_err();
    assert!(read_log(&err).contains("new.rs:1 adds ignore"));
    Ok(())
}

#[test]
fn limits_clippy_and_nextest_to_changed_packages_with_xtask_separate() -> Result<(), String> {
    let dir = repository()?;
    let mixed =
        changes(&["crates/a/src/a.rs", "crates/a/src/b.rs", "xtask/src/main.rs"], false, true);
    let mut calls = Vec::new();
    let passed = execute(&dir.path, &mixed, Level::Publishable, &mut |_, program, args, _| {
        calls.push(format!("{program} {}", args.join(" ")));
        Ok(output(0, if args == ["verus"] { "verus floor: alpha" } else { COMPLETE }))
    })?;
    assert_eq!(
        passed,
        [
            "forbidden additions passed",
            "fmt-check passed",
            "verify passed",
            "lint passed",
            "nextest passed",
            "verus passed",
            "rti passed"
        ]
    );
    assert_eq!(
        &calls[..8],
        [
            "xtask fmt-check",
            "xtask verify",
            "cargo clippy --locked -p alpha --all-targets -- -D warnings",
            "cargo clippy --locked -p alpha --all-targets --features alpha/serde -- -D warnings",
            "cargo clippy --locked --manifest-path xtask/Cargo.toml --all-targets -- -D warnings",
            "cargo nextest run --locked -p alpha --all-targets --features alpha/serde",
            "cargo nextest run --locked --manifest-path xtask/Cargo.toml --config-file .config/nextest.toml",
            "xtask verus",
        ]
    );
    assert_eq!(
        calls[8],
        format!("rti --coverage --mutate --jobs 4 --fail-fast --json {}..", mixed.base.as_str())
    );
    let all = plan(Level::Publishable, &changes(&["Cargo.toml"], true, false));
    let commands = cargo_commands(&dir.path, &all.packages, false)?;
    assert_eq!(commands.len(), 1);
    assert!(commands[0].join(" ").contains("-p beta -p alpha"));
    Ok(())
}

#[test]
fn falls_back_for_dirty_or_unowned_changes_and_runs_fast_for_owned_changes() -> Result<(), String> {
    for (dirty, code, report, expected) in [
        (true, 0, "", "nextest (rti --fast fallback: uncommitted changes) passed"),
        (
            false,
            2,
            r#"{"status":"incomplete","error":"changed test module f has no public owner"}"#,
            "nextest (rti --fast fallback: RTI could not select tests) passed",
        ),
        (
            false,
            0,
            r#"{"status":"passed","scope":[]}"#,
            "nextest (rti --fast fallback: RTI skipped Rust changes) passed",
        ),
        (false, 0, FAST, "rti --fast passed"),
    ] {
        let mut calls = Vec::new();
        let diff = changes(&["xtask/src/main.rs"], dirty, false);
        let passed =
            execute(Path::new("."), &diff, Level::Provisional, &mut |_, program, args, _| {
                calls.push(program.to_owned());
                if program == "rti" {
                    assert!(args.contains(&"--fast"));
                    assert!(!args.contains(&"--coverage") && !args.contains(&"--mutate"));
                    return Ok(output(code, report));
                }
                Ok(output(0, ""))
            })?;
        assert_eq!(passed, ["forbidden additions passed", "fmt-check passed", expected]);
        assert_eq!(calls.contains(&"rti".to_owned()), !dirty);
        assert_eq!(calls.contains(&"cargo".to_owned()), expected.starts_with("nextest"));
    }
    Ok(())
}

#[test]
fn refuses_incomplete_superseded_and_failed_rti_even_with_a_zero_exit() {
    for (code, report) in [
        (0, r#"{"status":"incomplete"}"#),
        (0, r#"{"status":"superseded"}"#),
        (1, r#"{"status":"failed"}"#),
        (2, r#"{"status":"passed"}"#),
        (0, "not a report"),
        (0, "{}"),
    ] {
        for fast in [true, false] {
            let err = rti_fallback(&output(code, report), fast).unwrap_err();
            assert!(err.contains(report));
        }
    }
    let skipped = r#"{"status":"passed","scope":[{}],"skipped":[{"path":"other.md"},{"path":"xtask/src/main.rs"}]}"#;
    assert_eq!(
        rti_fallback(&output(0, skipped), true),
        Ok(super::RtiVerdict::Fallback("RTI skipped Rust changes"))
    );
}

#[test]
fn stops_on_first_failure_and_keeps_the_full_diagnostic_outside_the_checkout() {
    let diff = changes(&["a.md", "xtask/src/main.rs"], false, false);
    let mut calls = Vec::new();

    let err = execute(Path::new("."), &diff, Level::Publishable, &mut |kind, _, args, _| {
        calls.push((kind, args.join(" ")));
        if args == ["docs"] {
            return Ok(output(1, "log\nerror: broken link\nmore\n"));
        }
        Ok(output(0, ""))
    })
    .unwrap_err();

    assert!(err.starts_with("docs: error: broken link\nrerun: cargo xtask docs\nfull output: "));
    assert!(read_log(&err).ends_with("log\nerror: broken link\nmore\n"));
    assert_eq!(
        calls,
        [
            (GateKind::FmtCheck, "fmt-check".to_owned()),
            (GateKind::Check, "verify".to_owned()),
            (GateKind::Docs, "docs".to_owned()),
        ]
    );
    let text = "🦀".repeat(900);
    let msg = failure("lint", &text);
    assert!(msg.len() + 60 <= 1400);
    assert_eq!(read_log(&msg), text);
}

#[test]
fn prefers_the_worktree_verus_but_finds_the_main_checkout_and_removes_the_callers_target()
-> Result<(), String> {
    let dir = repository()?;
    diff::git(&dir.path, &["worktree", "add", "--detach", "linked", "HEAD"])?;
    let linked = dir.path.join("linked");
    assert_eq!(checkout_verus_dir(&linked), None);
    let main = ".tools/verus-x86-linux";
    dir.write(&format!("{main}/cargo-verus"), "")?;
    assert_eq!(checkout_verus_dir(&linked), Some(dir.path.join(main).canonicalize().unwrap()));
    dir.write("linked/.tools/verus-arm64-macos/cargo-verus", "")?;
    let out = invoke(&linked, GateKind::Verus, "env", &[], &[], std::env::current_exe)?;
    let vars = String::from_utf8_lossy(&out.stdout);
    let own = linked.join(".tools/verus-arm64-macos");
    assert_eq!(checkout_verus_dir(&linked), Some(own));
    assert!(!vars.lines().any(|line| line.starts_with("CARGO_TARGET_DIR=")));
    Ok(())
}

/// Git walks commits by date, so older dates on newer commits can mislead it.
#[test]
fn accepts_an_ancestor_with_a_later_date_than_its_descendants() -> Result<(), String> {
    let dir = repository()?;
    let git = |args: &[&str]| diff::git(&dir.path, args).map(|out| out.trim().to_owned());
    let (tree, base) = (git(&["rev-parse", "HEAD^{tree}"])?, git(&["rev-parse", "HEAD"])?);
    let mut head = base.clone();
    for day in 1..=8 {
        let who = format!("Gate fixture <fixture@example.org> {day}00000 +0000");
        let text = format!("tree {tree}\nparent {head}\nauthor {who}\ncommitter {who}\n\nNext\n");
        dir.write("commit", &text)?;
        head = git(&["hash-object", "-t", "commit", "-w", "commit"])?;
    }
    git(&["reset", "-q", "--soft", &head])?;
    let options = parse(&[format!("--base={base}")])?;
    assert_eq!(diff::inspect(&dir.path, &options)?.base.as_str(), base);
    Ok(())
}

#[test]
fn rejects_a_divergent_base_at_every_level() -> Result<(), String> {
    super::test_support::check_non_ancestor("other")
}

#[test]
fn leaves_the_choice_of_verus_to_xtask() -> Result<(), String> {
    super::test_support::check_verus_settings("/opt/chosen")
}

#[test]
fn reports_invalid_inputs_without_claiming_a_pass() -> Result<(), String> {
    super::test_support::check_inputs("sample")
}

#[test]
fn stops_before_checks_when_change_discovery_fails() -> Result<(), String> {
    super::test_support::check_discovery_failures("lib")
}

#[test]
fn names_the_failing_rust_check_and_stops() {
    let diff = changes(&["xtask/src/main.rs"], false, false);
    for (failure_index, label) in [(3, "lint"), (4, "nextest"), (5, "rti")] {
        let mut calls = 0;
        let error = execute(Path::new("."), &diff, Level::Publishable, &mut |_, _, _, _| {
            calls += 1;
            if calls == failure_index { Err("stopped".into()) } else { Ok(output(0, "")) }
        })
        .unwrap_err();
        assert!(error.starts_with(label));
        assert_eq!(calls, failure_index);
        assert_eq!(read_log(&error), "stopped");
    }
}

#[test]
fn rejects_new_uses_when_the_identifier_line_is_unchanged() -> Result<(), String> {
    let dir = repository()?;
    let path = "crates/a/src/space file.rs";
    let source = "#[coverage(\n    on\n)]\nfn a() {}\n#[allow(\n    dead_code,\n)]\nfn b() {}\n/*\nunsafe fn c() {}\n*/\n";
    dir.write(path, source)?;
    diff::git(&dir.path, &["add", path])?;
    diff::git(&dir.path, &["commit", "-qm", "Fixture attributes"])?;
    let options = parse(&["--base=HEAD".into()])?;
    for (after, reason) in [
        (source.replace("on", "off"), "1 adds coverage(off)"),
        (source.replace("dead_code", "unused"), "5 adds allow"),
        (source.replace("/*\n", "").replace("*/\n", ""), "9 adds unsafe"),
    ] {
        dir.write(path, &after)?;

        let result = diff::inspect(&dir.path, &options);

        assert_eq!(result.err(), Some(format!("{path}:{reason}")));
    }
    Ok(())
}

#[test]
fn rejects_moving_an_exemption_to_a_different_test() -> Result<(), String> {
    let dir = repository()?;
    let path = "crates/a/src/lib.rs";
    dir.write(path, "#[ignore]\nfn new() {}\nfn old() {}\n")?;

    let result = diff::inspect(&dir.path, &parse(&[])?);

    assert_eq!(result.err(), Some(format!("{path}:1 adds ignore")));
    Ok(())
}

/// What the gate says about `after` when `before` is the committed text.
fn scan_change(before: &str, after: &str) -> Result<Option<String>, String> {
    let dir = repository()?;
    let path = "crates/a/src/lib.rs";
    dir.write(path, before)?;
    diff::git(&dir.path, &["commit", "-qam", "Fixture text"])?;
    dir.write(path, after)?;
    Ok(diff::inspect(&dir.path, &parse(&["--base=HEAD".into()])?).err())
}

/// The next commit holds the staged text, not the text in the working tree.
#[test]
#[should_panic(expected = "the staged unsafe function")]
fn sees_a_staged_change_that_the_working_tree_takes_back() {
    let dir = repository().unwrap();
    let path = "crates/a/src/lib.rs";
    dir.write(path, "unsafe fn new() {}\n").unwrap();
    diff::git(&dir.path, &["add", path]).unwrap();
    dir.write(path, "#[ignore]\nfn old() {}\n").unwrap();

    let result = diff::inspect(&dir.path, &parse(&["--base=HEAD".into()]).unwrap());

    assert!(result.is_err(), "the staged unsafe function");
}

/// `core::cfg_attr` and `cfg_attr` are the same attribute.
#[test]
#[should_panic(expected = "an attribute with a path")]
fn sees_a_forbidden_attribute_behind_a_path() {
    let result = scan_change("fn f() {}\n", "#[core::cfg_attr(all(), ignore)]\nfn f() {}\n");

    assert_eq!(
        result,
        Ok(Some("crates/a/src/lib.rs:1 adds ignore".into())),
        "an attribute with a path"
    );
}

/// The attribute stays on its line, but another function gets it.
#[test]
#[should_panic(expected = "the new owner")]
fn sees_an_exemption_that_moves_to_a_new_function_of_the_crate() {
    let before = "#[ignore]\npub(crate) fn old() {}\n";
    let after = "#[ignore]\npub(crate) fn new() {}\npub(crate) fn old() {}\n";

    let result = scan_change(before, after);

    assert_eq!(result, Ok(Some("crates/a/src/lib.rs:1 adds ignore".into())), "the new owner");
}

/// `stringify!` makes text. It is no use of `unsafe`.
#[test]
#[should_panic(expected = "only text")]
fn accepts_forbidden_words_that_become_text() {
    let result = scan_change("", "const S: &str = stringify!(unsafe fn f() {});\n");

    assert_eq!(result, Ok(None), "only text");
}

/// RTI skips the standalone xtask package. The other package does not vouch for it.
#[test]
#[should_panic(expected = "xtask was not measured")]
fn does_not_pass_rust_that_rti_skipped_beside_other_rust() {
    let mut report: serde_json::Value = serde_json::from_str(COMPLETE).unwrap();
    report["skipped"] = serde_json::json!([
        {"path": "xtask/src/main.rs", "reason": "standalone package"}
    ]);

    let result = rti_fallback(&output(0, &report.to_string()), false);

    assert_ne!(result, Ok(super::RtiVerdict::Passed), "xtask was not measured");
}

#[test]
fn rejects_raw_attributes_and_checks_committed_renames_and_large_diffs() -> Result<(), String> {
    let dir = repository()?;
    let git = |args: &[&str]| diff::git(&dir.path, args);
    let path = "crates/a/src/moved file.rs";
    git(&["mv", "crates/a/src/lib.rs", path])?;
    git(&["commit", "-qm", "Move ignored test"])?;
    let moved = diff::inspect(&dir.path, &parse(&[])?);
    assert_eq!(moved.err(), Some(format!("{path}:1 adds ignore")));

    dir.write(path, &format!("// {}\n#[r#ignore]\nfn f() {{}}\n", "x".repeat(512 * 1024)))?;
    let result = diff::inspect(&dir.path, &parse(&["--base=HEAD".into()])?);

    assert_eq!(result.err(), Some(format!("{path}:2 adds ignore")));
    Ok(())
}

#[test]
fn accepts_attribute_arguments_comments_and_documentation() -> Result<(), String> {
    let dir = repository()?;
    dir.write("notes.md", "# unsafe\n\n`#[ignore]`\n")?;
    dir.write(
        "new file.rs",
        "// unsafe\n#[cfg(ignore)]\nfn f() { let _ = r#\"#[allow(x)]\"#; }\n",
    )?;

    let result = diff::inspect(&dir.path, &parse(&[])?)?;

    assert_eq!(result.paths, ["new file.rs", "notes.md"].map(str::to_owned).into());
    assert!(!result.proofs);
    Ok(())
}

#[test]
fn detects_spaced_proofs_and_ignores_verus_mentions_in_comments() -> Result<(), String> {
    let dir = repository()?;
    for (source, expected) in [
        ("verin::verus \n ! { proof fn check() {} }", true),
        ("# [verifier::proof] fn check() {}", true),
        ("// verus! {}\nconst S: &str = \"#[verifier\";", false),
    ] {
        dir.write("new.rs", source)?;

        let result = diff::inspect(&dir.path, &parse(&[])?)?;

        assert_eq!(result.proofs, expected, "{source}");
    }
    Ok(())
}

#[test]
fn rejects_partly_unowned_packages_even_when_another_manifest_matches() -> Result<(), String> {
    let dir = repository()?;
    dir.write("crates/unknown/src/lib.rs", "fn f() {}")?;
    dir.write("crates/a/Cargo.toml", "[package]\nname='alpha'\nversion='0.2.0'\n")?;
    let changes = diff::inspect(&dir.path, &parse(&[])?)?;
    let packages = plan(Level::Publishable, &changes).packages;

    let result = cargo_commands(&dir.path, &packages, false);

    assert_eq!(result, Err("no workspace package owns crates/unknown".into()));
    Ok(())
}

#[test]
fn requires_tests_coverage_and_mutation_evidence_for_the_selected_scope() {
    for body in [
        r#"{"status":"passed"}"#,
        r#"{"status":"passed","scope":[]}"#,
        FAST,
        r#"{"status":"passed","scope":[{}],"error":"watch failed"}"#,
    ] {
        assert!(rti_fallback(&output(0, body), false).is_err(), "{body}");
    }
    for body in [
        r#"{"status":"passed","scope":[{}],"tests":{"passed":false}}"#,
        r#"{"status":"passed","scope":[{}],"tests":{"passed":true,"unit_tests":0,"property_tests":0}}"#,
    ] {
        assert!(rti_fallback(&output(0, body), true).is_err(), "{body}");
    }
    let unrelated = output(2, r#"{"status":"incomplete","error":"cannot watch uncommitted file"}"#);
    assert!(rti_fallback(&unrelated, true).is_err());
}

#[test]
fn surfaces_late_format_diagnostics_in_the_first_line() {
    let body = format!(
        "xtask `fmt-check` failed: exit status: 1\n{}\nDiff in crates/a/src/lib.rs:42:\n-fn f(){{}}\n",
        "noise\n".repeat(500)
    );

    let message = failure("fmt-check", &body);

    assert_eq!(message.lines().next(), Some("fmt-check: Diff in crates/a/src/lib.rs:42:"));
    assert_eq!(read_log(&message), body);
}

#[test]
fn requires_a_result_for_each_selected_function() {
    super::test_support::check_rti_evidence("other");
}

#[test]
fn distinguishes_skipped_checks_from_successful_checks() -> Result<(), String> {
    super::test_support::check_proof_and_test_reports("xtask/src/main.rs")
}

#[test]
fn checks_both_packages_for_a_deleted_proof_and_manifest_only_change() -> Result<(), String> {
    let dir = repository()?;
    dir.write("crates/a/src/proof.rs", "verin::verus ! {}\n")?;
    diff::git(&dir.path, &["add", "."])?;
    diff::git(&dir.path, &["commit", "-qm", "Fixture proof"])?;
    std::fs::remove_file(dir.path.join("crates/a/src/proof.rs")).unwrap();
    dir.write("apps/b/Cargo.toml", "[package]\nname='beta'\nversion='0.1.1'\n")?;

    let changes = diff::inspect(&dir.path, &parse(&["--base=HEAD".into()])?)?;

    assert!(changes.proofs);
    let plan = plan(Level::Publishable, &changes);
    assert!(plan.checks.contains(&Check::Verus));
    assert_eq!(plan.packages, ["apps/b", "crates/a"].map(PathBuf::from).into());
    Ok(())
}

#[test]
fn checks_both_workspaces_only_when_rti_cannot_judge() -> Result<(), String> {
    super::judge_cases::check_routing("sample")
}

#[test]
fn names_the_suite_and_source_location_even_when_segments_are_covered() -> Result<(), String> {
    super::judge_cases::check_gaps(43)
}

#[test]
fn requires_evidence_for_every_listed_mutation() -> Result<(), String> {
    super::judge_cases::check_mutations(12)
}
