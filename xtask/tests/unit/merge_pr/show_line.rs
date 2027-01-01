use std::collections::BTreeSet;
use std::path::Path;

use serde_json::json;

use super::{BASE_SHA, FEATURE_SHA, HEAD_SHA, OTHER_SHA, SIBLING_SHA, run_and_print, s};
use crate::domain::GitBranchName;
use crate::merge_line::BuildState;
use crate::merge_pr::line_fixture::{GREEN, LineScript, NO_STATUS, OBJECTS, RULES, output, pull};
use crate::merge_pr::test_runner::TestRunner;
use crate::merge_pr::{LineCommit, parse_remote, show_merge_line, summarize_line_build};

fn report(script: &mut LineScript) -> Result<String, String> {
    let base = GitBranchName::try_new("main".to_owned()).map_err(|err| err.to_string())?;
    show_merge_line(&mut TestRunner(script), Path::new("."), &base, &parse_remote(None)?)
}

fn read_green_line() -> LineScript {
    let mut script = LineScript::new();
    script.scan(BASE_SHA, &[pull(12, HEAD_SHA, false)], RULES);
    script.fetch(&[BASE_SHA, HEAD_SHA], 0);
    script.inspect(
        BASE_SHA,
        HEAD_SHA,
        &format!("{BASE_SHA} {FEATURE_SHA}\0Merge feature-12 onto main\x007\0T-APP\n"),
    );
    script.contains(BASE_SHA, FEATURE_SHA, 1);
    script.checks(FEATURE_SHA, GREEN, r#"{"state":"success","statuses":[]}"#);
    script.checks(HEAD_SHA, GREEN, r#"{"state":"pending","total_count":0,"statuses":[]}"#);
    script.base(BASE_SHA);
    script
}

#[test]
fn reports_a_green_current_merge_without_trial_merging_or_pushing() -> Result<(), String> {
    let mut script = read_green_line();
    let text = report(&mut script)?;
    assert_eq!(
        text,
        format!(
            "Base main at {BASE_SHA}\n\nIn line\n  7. PR #12 — feature {FEATURE_SHA} (passed), merge {HEAD_SHA} (passed)\n\nCould join\n  No ready PRs with a passed feature build.\n\nCannot join yet\n  No other ready PRs.\n\nNext steps\n  Fast-forward main to {HEAD_SHA} from PR #12.\n"
        ),
    );
    assert!(script.finished());
    assert_eq!(script.scratch, None);

    let mut script = read_green_line();
    run_and_print(
        Path::new("."),
        &s(&["--show-line", "--base=main", "--remote", "origin"]),
        &mut script,
    )?;
    assert!(script.finished());
    Ok(())
}

#[test]
fn shows_line_on_main_by_default() -> Result<(), String> {
    let mut script = read_green_line();
    run_and_print(Path::new("."), &s(&["--show-line"]), &mut script)?;
    assert!(script.finished());
    Ok(())
}

#[test]
fn equal_places_use_pr_number_in_the_report_and_steps() -> Result<(), String> {
    let first = (12, HEAD_SHA, BASE_SHA);
    let second = (13, OTHER_SHA, HEAD_SHA);
    for order in [[first, second], [second, first]] {
        let mut script = LineScript::new();
        let rows = order.map(|(number, head, _)| pull(number, head, false));
        script.scan(BASE_SHA, &rows, RULES);
        script.fetch(&[BASE_SHA, HEAD_SHA, OTHER_SHA], 0);
        for (number, head, parent) in order {
            script.inspect(
                BASE_SHA,
                head,
                &format!("{parent} {FEATURE_SHA}\0Merge feature-{number} onto main\x007\0T-APP"),
            );
            script.contains(BASE_SHA, FEATURE_SHA, 1);
            script.checks(FEATURE_SHA, GREEN, NO_STATUS);
            script.checks(head, GREEN, NO_STATUS);
        }
        script.base(BASE_SHA);
        let text = report(&mut script)?;
        let queued: Vec<_> = text.lines().filter(|line| line.starts_with("  7. ")).collect();
        assert_eq!(
            queued,
            [
                format!("  7. PR #12 — feature {FEATURE_SHA} (passed), merge {HEAD_SHA} (passed)"),
                format!("  7. PR #13 — feature {FEATURE_SHA} (passed), merge {OTHER_SHA} (passed)"),
            ],
        );
        let (_, steps) = text.split_once("\nNext steps\n").ok_or("missing next steps")?;
        assert_eq!(
            steps,
            format!(
                "  Fast-forward main to {HEAD_SHA} from PR #12.\n  Fast-forward main to {OTHER_SHA} from PR #13.\n"
            ),
        );
        assert!(script.finished());
    }
    Ok(())
}

#[test]
fn reads_neither_forks_nor_repeat_rows_and_skips_checks_for_landed_prs_and_unqueued_drafts()
-> Result<(), String> {
    let mut fork = pull(1, "not a SHA", false);
    fork["head"]["repo"]["full_name"] = json!("another/symbiote");
    let mut deleted = fork.clone();
    deleted["head"]["repo"] = serde_json::Value::Null;
    let mut closed = pull(4, OTHER_SHA, false);
    closed["state"] = json!("closed");
    let mut retargeted = pull(5, OTHER_SHA, false);
    retargeted["base"]["ref"] = json!("other");
    let mut script = LineScript::new();
    script.scan(
        BASE_SHA,
        &[
            fork,
            deleted,
            pull(2, HEAD_SHA, false),
            pull(2, "invalid duplicate", false),
            pull(3, OTHER_SHA, true),
            closed,
            retargeted,
        ],
        RULES,
    );
    script.fetch(&[BASE_SHA, HEAD_SHA, OTHER_SHA], 0);
    script.contains(BASE_SHA, HEAD_SHA, 0);
    for _ in 0..3 {
        script.inspect(BASE_SHA, OTHER_SHA, "\0Feature\0\0");
    }
    script.base(BASE_SHA);
    let text = report(&mut script)?;
    assert!(text.contains("No other ready PRs.\n\nNext steps\n  No steps."));
    assert!(script.finished());
    Ok(())
}

#[test]
fn retries_the_whole_scan_after_a_fetch_failure_and_a_moving_base() -> Result<(), String> {
    let mut script = LineScript::new();
    script.scan(BASE_SHA, &[pull(12, HEAD_SHA, false)], RULES);
    script.fetch(&[BASE_SHA, HEAD_SHA], 128);
    script.scan(BASE_SHA, &[], RULES);
    script.base(OTHER_SHA);
    script.scan(OTHER_SHA, &[], RULES);
    script.base(OTHER_SHA);
    assert!(report(&mut script)?.contains(&format!("Base main at {OTHER_SHA}")));
    assert!(script.finished());
    Ok(())
}

#[test]
fn reports_instability_after_three_scans_and_absent_required_checks_immediately() {
    for moved in [false, true] {
        let mut script = LineScript::new();
        for _ in 0..3 {
            if moved {
                script.scan(BASE_SHA, &[], RULES);
                script.base(OTHER_SHA);
            } else {
                script.scan(BASE_SHA, &[pull(12, HEAD_SHA, false)], RULES);
                script.fetch(&[BASE_SHA, HEAD_SHA], 128);
            }
        }
        assert!(report(&mut script).is_err_and(|message| {
            message.contains("after 3 attempts")
                && message.contains(if moved { "moved" } else { "could not fetch" })
        }));
        assert!(script.finished());
    }
    let mut script = LineScript::new();
    script.scan(BASE_SHA, &[], "[]");
    assert!(
        report(&mut script).is_err_and(|message| message.contains("no required status checks"))
    );
    assert!(script.finished());
}

fn entrants(objects: &str) -> LineScript {
    let mut script = LineScript::new();
    script.scan(BASE_SHA, &[pull(13, OTHER_SHA, false), pull(12, HEAD_SHA, false)], RULES);
    script.fetch(&[BASE_SHA, OTHER_SHA, HEAD_SHA], 0);
    for sha in [OTHER_SHA, HEAD_SHA] {
        script.inspect(BASE_SHA, sha, "\0Feature\0\0");
        script.checks(sha, GREEN, NO_STATUS);
    }
    script.base(BASE_SHA);
    script.objects(objects);
    script
}

#[test]
fn tests_later_entrants_on_the_combined_tree_and_discards_all_trial_objects() -> Result<(), String>
{
    let mut script = entrants(OBJECTS);
    script.tree(BASE_SHA, HEAD_SHA, output(0, &format!("{FEATURE_SHA}\0")));
    script.commit(BASE_SHA, HEAD_SHA, FEATURE_SHA, output(0, SIBLING_SHA));
    script.tree(SIBLING_SHA, OTHER_SHA, output(1, &format!("{FEATURE_SHA}\0file\0\0")));
    let text = report(&mut script)?;
    assert!(text.contains("Join PR #12 on main."));
    assert!(text.contains("PR #13 cannot join the line because it does not merge cleanly."));
    assert!(script.scratch.is_some());
    assert!(script.finished());
    Ok(())
}

#[test]
fn cleans_scratch_objects_after_git_errors() {
    for bad_commit in [false, true] {
        let mut script = entrants(OBJECTS);
        if bad_commit {
            script.tree(BASE_SHA, HEAD_SHA, output(0, &format!("{FEATURE_SHA}\0")));
            script.commit(BASE_SHA, HEAD_SHA, FEATURE_SHA, output(128, ""));
        } else {
            script.tree(BASE_SHA, HEAD_SHA, output(128, ""));
        }
        assert!(report(&mut script).is_err());
        assert!(script.scratch.is_some());
        assert!(script.finished());
    }
}

#[test]
fn retries_the_whole_scan_when_check_pages_are_incomplete() {
    for (runs, statuses) in [
        (r#"{"total_count":1,"check_runs":[]}"#, NO_STATUS),
        (GREEN, r#"{"total_count":1,"statuses":[]}"#),
    ] {
        let mut script = LineScript::new();
        script.scan(BASE_SHA, &[pull(12, HEAD_SHA, false)], RULES);
        script.fetch(&[BASE_SHA, HEAD_SHA], 0);
        script.inspect(BASE_SHA, HEAD_SHA, "\0Feature\0\0");
        script.checks(HEAD_SHA, runs, statuses);
        script.scan(BASE_SHA, &[], RULES);
        script.base(BASE_SHA);
        assert!(report(&mut script).is_ok_and(|text| text.contains("No steps.")));
        assert!(script.finished());
    }
}

#[test]
fn classifies_each_run_and_keeps_the_worst_result_in_either_order() -> Result<(), String> {
    let required = BTreeSet::from(["a".to_owned(), "b".to_owned()]);
    let old = json!({"id":1,"name":"a","status":"completed","conclusion":"success"});
    let helper = json!({"id":3,"name":" Fail-Fast Cancel (CI Gate) ","status":"completed","conclusion":"skipped"});
    for (status, conclusion, expected) in [
        ("completed", "success", BuildState::Passed),
        ("completed", "cancelled", BuildState::Cancelled),
        ("in_progress", "", BuildState::Running),
        ("completed", "skipped", BuildState::Cancelled),
        ("completed", "", BuildState::Missing),
        ("completed", "failure", BuildState::Failed),
        ("completed", "timed_out", BuildState::Failed),
        ("completed", "action_required", BuildState::Failed),
        ("completed", "startup_failure", BuildState::Failed),
        ("completed", "stale", BuildState::Failed),
        ("completed", "neutral", BuildState::Failed),
    ] {
        let additional = json!({"id":2,"name":" a ","status":status,"conclusion":conclusion});
        for first in [true, false] {
            let mut ordering = vec![additional.clone(), old.clone()];
            if !first {
                ordering.reverse();
            }
            ordering.push(helper.clone());
            let runs: Vec<_> =
                serde_json::from_value(json!(ordering)).map_err(|err| err.to_string())?;
            let statuses: Vec<_> =
                serde_json::from_value(json!([{"context":" b ","state":" SUCCESS "}]))
                    .map_err(|err| err.to_string())?;
            assert_eq!(
                summarize_line_build(&required, &runs, &statuses, LineCommit::Merge),
                expected
            );
        }
    }
    Ok(())
}

#[test]
fn optional_failures_block_and_all_required_contexts_must_pass() -> Result<(), String> {
    let required = BTreeSet::from(["a".to_owned()]);
    for (context, state, expected) in [
        ("a", "success", BuildState::Passed),
        ("b", "success", BuildState::Missing),
        ("optional", "error", BuildState::Failed),
        ("optional", "failure", BuildState::Failed),
        ("optional", "expected", BuildState::Missing),
        ("optional", "pending", BuildState::Running),
        ("a", "unknown", BuildState::Missing),
        ("Fail-Fast Cancel (CI Gate)", "error", BuildState::Failed),
        ("Fail-Fast Cancel (CI Gate)", "success", BuildState::Missing),
    ] {
        let statuses: Vec<_> = serde_json::from_value(json!([{"context":context,"state":state}]))
            .map_err(|err| err.to_string())?;
        assert_eq!(
            summarize_line_build(&required, &[], &statuses, LineCommit::FeatureHead),
            expected
        );
    }
    let runs: Vec<_> = serde_json::from_value(json!([
        {"name":"a","status":"completed","conclusion":"success"},
        {"name":"optional","status":"completed","conclusion":"failure"}
    ]))
    .map_err(|err| err.to_string())?;
    assert_eq!(
        summarize_line_build(&required, &runs, &[], LineCommit::FeatureHead),
        BuildState::Failed
    );
    Ok(())
}

#[test]
fn restacks_on_the_kept_merge_and_reports_each_removal_reason() -> Result<(), String> {
    let base = BASE_SHA;
    let kept = HEAD_SHA;
    let mut script = LineScript::new();
    let numbers = [12, 13, 14, 15, 16, 17];
    let heads = [
        kept,
        OTHER_SHA,
        FEATURE_SHA,
        SIBLING_SHA,
        "5555555555555555555555555555555555555555",
        "6666666666666666666666666666666666666666",
    ];
    let feature = "7777777777777777777777777777777777777777";
    let scratch = "8888888888888888888888888888888888888888";
    let failed = r#"{"check_runs":[{"name":"extra","status":"completed","conclusion":"failure"}]}"#;
    let rows: Vec<_> =
        numbers.into_iter().zip(heads).map(|(pr, head)| pull(pr, head, pr == 14)).collect();
    script.scan(base, &rows, RULES);
    script.fetch(&[&[base], heads.as_slice()].concat(), 0);
    for (idx, head) in heads.into_iter().enumerate() {
        let parent = match idx {
            0 | 2 | 3 | 5 => base,
            1 => kept,
            _ => heads[2],
        };
        let place = idx + 1;
        let number = numbers[idx];
        script.inspect(
            base,
            head,
            &format!("{parent} {feature}\0Merge feature-{number} onto main\0{place}\0T-APP"),
        );
        script.contains(base, feature, 1);
        script.checks(feature, if idx == 3 { failed } else { GREEN }, NO_STATUS);
        script.checks(head, if idx == 1 { failed } else { GREEN }, NO_STATUS);
    }
    script.base(base);
    script.objects(OBJECTS);
    script.tree(kept, feature, output(0, &format!("{feature}\0")));
    script.commit(kept, feature, feature, output(0, scratch));
    script.tree(scratch, feature, output(1, &format!("{feature}\0\0split directory")));
    let text = report(&mut script)?;
    for message in [
        "Take PR #13 out of line because its build failed.",
        "Take PR #14 out of line because it is not ready.",
        "Take PR #15 out of line because its feature build failed, was cancelled or was skipped.",
        "Restack PR #16 on PR #12.",
        "Take PR #17 out of line because it does not merge cleanly.",
    ] {
        assert!(text.contains(message), "{text}");
    }
    assert!(script.finished());
    Ok(())
}

#[test]
fn rejects_bad_options_and_reports_broken_trial_output() {
    for args in [
        &["--show-line", "--dry-run"][..],
        &["--show-line", "12"],
        &["--show-line", "--remote"],
        &["--show-line", "--remote=-invalid"],
        &["--show-line", "--base=main", "--base", "main"],
    ] {
        let mut script = LineScript::default();
        assert!(run_and_print(Path::new("."), &s(args), &mut script).is_err());
        assert!(script.finished());
    }
    for (objects, tree, commit) in [
        ("relative", None, None),
        ("/tmp/first\n/tmp/second", None, None),
        (OBJECTS, Some(output(1, "not a conflict tree")), None),
        (OBJECTS, Some(output(0, "not a tree")), None),
        (OBJECTS, Some(output(0, &format!("{FEATURE_SHA}\0"))), Some(output(0, "not a commit"))),
    ] {
        let mut script = entrants(objects);
        if let Some(tree) = tree {
            script.tree(BASE_SHA, HEAD_SHA, tree);
        }
        if let Some(commit) = commit {
            script.commit(BASE_SHA, HEAD_SHA, FEATURE_SHA, commit);
        }
        assert!(report(&mut script).is_err());
        assert!(script.finished());
    }
}

#[test]
fn recognizes_only_canonical_two_parent_prepared_merges() -> Result<(), String> {
    let head = super::super::parse_fetched_sha(HEAD_SHA, "fixture")?;
    for (parents, subject, tasks, expected) in [
        (BASE_SHA.to_owned(), "Merge feature onto main", "T-APP", HEAD_SHA),
        (
            format!("{BASE_SHA} {FEATURE_SHA} {OTHER_SHA}"),
            "Merge feature onto main",
            "T-APP",
            HEAD_SHA,
        ),
        (format!("{BASE_SHA} {FEATURE_SHA}"), "Merge feature onto ", "T-APP", HEAD_SHA),
        (format!("{BASE_SHA} {FEATURE_SHA}"), "Merge feature onto main.", "T-APP", HEAD_SHA),
        (format!("{BASE_SHA} {FEATURE_SHA}"), "Merge feature onto other branch", "T-APP", HEAD_SHA),
        (format!("{BASE_SHA} {FEATURE_SHA}"), "Merge feature onto main", "", HEAD_SHA),
        (
            format!("{BASE_SHA} {FEATURE_SHA}"),
            "Merge feature onto main",
            "T-APP\ninvalid task",
            HEAD_SHA,
        ),
        (
            format!("{BASE_SHA} {FEATURE_SHA}"),
            "Merge feature onto main",
            "T-APP\nT-OTHER\n",
            FEATURE_SHA,
        ),
    ] {
        let raw = format!("{parents}\0{subject}\0\0{tasks}");
        let (feature, queued) = super::super::parse_line_head(&raw, &head, "feature", "main")?;
        assert_eq!(feature.as_str(), expected);
        assert!(queued.is_none());
    }
    assert!(super::super::parse_line_head("malformed", &head, "feature", "main").is_err());
    Ok(())
}

#[test]
fn shows_line_for_a_named_remote_and_encoded_base() -> Result<(), String> {
    let mut script = LineScript::default();
    script.shallow("false");
    script.add(
        "git",
        &["remote", "get-url", "--all", "upstream"],
        output(0, "https://github.com/dkubb/symbiote.git"),
    );
    let branch = output(0, &json!({"commit": {"sha": BASE_SHA}}).to_string());
    script.gh("repos/dkubb/symbiote/branches/release%2Fnext", false, branch.clone());
    script.gh(
        "repos/dkubb/symbiote/pulls?state=open&base=release%2Fnext&per_page=100",
        true,
        output(0, "[]"),
    );
    script.gh(
        "repos/dkubb/symbiote/rules/branches/release%2Fnext?per_page=100",
        true,
        output(0, RULES),
    );
    script.gh("repos/dkubb/symbiote/branches/release%2Fnext", false, branch);
    run_and_print(
        Path::new("."),
        &s(&["--show-line", "--remote=upstream", "--base", "release/next"]),
        &mut script,
    )?;
    assert!(script.finished());
    Ok(())
}

#[test]
fn reports_read_failures_at_each_stage() {
    use crate::merge_pr::line_fixture::{FAULTS, broken_scan};

    for (fault, (label, _, _)) in FAULTS.iter().enumerate() {
        let mut script = broken_scan(fault, 12);
        let args = s(&["--show-line"]);
        let error = run_and_print(Path::new("."), &args, &mut script).err().unwrap_or_default();
        assert!(!error.is_empty(), "{label} should fail");
        assert!(!error.contains("after 3 attempts"), "{label} was tried again: {error}");
        if label.ends_with("JSON") {
            assert!(error.contains("failed to parse"), "{label}: {error}");
        }
        assert!(script.finished(), "{label} left commands or scratch objects");
    }
}

#[test]
fn reports_waiting_for_a_queued_build_with_no_result() -> Result<(), String> {
    let mut script = LineScript::new();
    script.scan(BASE_SHA, &[pull(12, HEAD_SHA, false)], RULES);
    script.fetch(&[BASE_SHA, HEAD_SHA], 0);
    script.inspect(
        BASE_SHA,
        HEAD_SHA,
        &format!("{BASE_SHA} {FEATURE_SHA}\0Merge feature-12 onto main\x001\0T-APP"),
    );
    script.contains(BASE_SHA, FEATURE_SHA, 1);
    script.checks(FEATURE_SHA, GREEN, NO_STATUS);
    script.checks(HEAD_SHA, r#"{"check_runs":[]}"#, NO_STATUS);
    script.base(BASE_SHA);
    let text = report(&mut script)?;
    assert!(text.contains("Wait on PR #12."));
    assert!(script.finished());
    Ok(())
}

#[cfg(unix)]
#[test]
fn reports_scratch_filesystem_errors() -> Result<(), String> {
    use crate::merge_pr::line_fixture::{SCRATCH_ERRORS, scratch_error};

    for (fault, expected) in SCRATCH_ERRORS.iter().enumerate() {
        let message = scratch_error(fault, 12)?;
        assert!(message.contains(expected), "{message}");
    }
    Ok(())
}

#[test]
fn readiness_requires_an_open_non_draft_pull_targeting_the_base() -> Result<(), String> {
    use crate::merge_pr::{RawLinePull, line_pull_is_ready};

    let base = GitBranchName::try_new("main".to_owned()).map_err(|err| err.to_string())?;
    for (state, draft, branch, expected) in [
        ("open", false, "main", true),
        ("closed", false, "main", false),
        ("open", true, "main", false),
        ("open", false, "release", false),
    ] {
        let mut row = pull(12, HEAD_SHA, draft);
        row["state"] = json!(state);
        row["base"]["ref"] = json!(branch);
        let row: RawLinePull = serde_json::from_value(row).map_err(|err| err.to_string())?;
        assert_eq!(line_pull_is_ready(&row, &base), expected);
    }
    Ok(())
}

#[test]
fn rejects_a_shallow_repository_before_the_remote_lookup() {
    use crate::merge_pr::line_fixture::broken_scan;

    let mut shallow = broken_scan(1, 12);
    assert!(report(&mut shallow).is_err_and(|err| err.contains("shallow clone")));
    assert!(shallow.finished());
}

#[test]
fn names_the_remote_and_base_repository_when_they_differ() {
    use crate::merge_pr::line_fixture::broken_scan;

    let mut foreign = broken_scan(10, 12);
    assert!(
        report(&mut foreign)
            .is_err_and(|err| { err.contains("foreign/repo") && err.contains("dkubb/symbiote") })
    );
    assert!(foreign.finished());
}

#[test]
fn same_checks_gate_the_line_and_the_merge() -> Result<(), String> {
    use super::make_snapshot;
    use crate::merge_pr::{
        StatusCheck, evaluate_pr_readiness, parse_fetched_sha, validate_ancestor_commit_checks,
    };

    let commit = parse_fetched_sha(HEAD_SHA, "test head")?;
    let required = BTreeSet::from(["CI Gate".to_owned()]);
    for (name, status, conclusion, expected) in [
        ("optional", "completed", "success", BuildState::Passed),
        ("optional", "completed", "future", BuildState::Missing),
        ("optional", "completed", "skipped", BuildState::Cancelled),
        ("optional", "completed", "cancelled", BuildState::Cancelled),
        ("optional", "queued", "", BuildState::Running),
        ("optional", "unrecognized", "success", BuildState::Missing),
        ("optional", "completed", "failure", BuildState::Failed),
        ("Fail-Fast Cancel (CI Gate)", "completed", "failure", BuildState::Failed),
    ] {
        let runs = json!([
            {"id":1,"name":"CI Gate","status":"completed","conclusion":"success"},
            {"id":2,"name":name,"status":status,"conclusion":conclusion},
        ]);
        let mut pr = make_snapshot()?;
        pr.status_checks = vec![
            StatusCheck::CheckRun {
                name: "CI Gate".to_owned(),
                status: "COMPLETED".to_owned(),
                conclusion: "SUCCESS".to_owned(),
            },
            StatusCheck::CheckRun {
                name: name.to_owned(),
                status: status.to_ascii_uppercase(),
                conclusion: conclusion.to_ascii_uppercase(),
            },
        ];
        let parsed: Vec<_> = serde_json::from_value(runs.clone()).map_err(|err| err.to_string())?;
        let actual = summarize_line_build(&required, &parsed, &[], LineCommit::Merge);
        assert_eq!(
            summarize_line_build(&required, &parsed, &[], LineCommit::FeatureHead),
            expected
        );
        assert_eq!(actual, expected);
        assert_eq!(
            evaluate_pr_readiness(&pr, None, &required).is_ok(),
            actual == BuildState::Passed
        );
        assert_eq!(
            validate_ancestor_commit_checks(
                &commit,
                &json!({"check_runs":runs}).to_string(),
                NO_STATUS,
                Some(&required)
            )
            .is_ok(),
            actual == BuildState::Passed
        );
    }
    let incomplete = r#"{"state":"pending","total_count":1,"statuses":[]}"#;
    assert!(
        validate_ancestor_commit_checks(&commit, GREEN, incomplete, Some(&required)).is_err_and(
            |err| err.contains("combined GitHub commit status") && err.contains("pending")
        )
    );
    let incomplete = r#"{"state":"success","total_count":1,"statuses":[]}"#;
    assert!(validate_ancestor_commit_checks(&commit, GREEN, incomplete, Some(&required)).is_ok());
    let helper_status =
        r#"{"statuses":[{"context":"Fail-Fast Cancel (CI Gate)","state":"success"}]}"#;
    assert_eq!(
        validate_ancestor_commit_checks(&commit, r#"{"check_runs":[]}"#, helper_status, None)?,
        crate::merge_pr::AncestorCheckOutcome::NoPassingGate,
    );
    let mut pr = make_snapshot()?;
    pr.status_checks.push(StatusCheck::StatusContext {
        context: "Fail-Fast Cancel (CI Gate)".to_owned(),
        state: "ERROR".to_owned(),
    });
    assert!(
        evaluate_pr_readiness(&pr, None, &required)
            .is_err_and(|err| err.contains("Fail-Fast Cancel (CI Gate)") && err.contains("ERROR"))
    );
    Ok(())
}

#[test]
fn checks_the_pr_head_when_its_second_parent_has_landed() -> Result<(), String> {
    let mut script = LineScript::new();
    script.scan(BASE_SHA, &[pull(12, HEAD_SHA, false)], RULES);
    script.fetch(&[BASE_SHA, HEAD_SHA], 0);
    script.inspect(
        BASE_SHA,
        HEAD_SHA,
        &format!("{BASE_SHA} {FEATURE_SHA}\0Merge feature-12 onto main\x001\0T-APP"),
    );
    script.contains(BASE_SHA, FEATURE_SHA, 0);
    script.checks(HEAD_SHA, r#"{"check_runs":[]}"#, NO_STATUS);
    script.base(BASE_SHA);
    assert!(report(&mut script)?.contains("No PRs in line."));
    assert!(script.finished());
    Ok(())
}

#[test]
fn earlier_rejections_still_count_and_running_precedes_cancelled() -> Result<(), String> {
    let required = BTreeSet::from(["a".to_owned()]);
    for (rows, expected) in [
        (
            json!([
                [1, "a", "completed", "cancelled"],
                [2, "a", "completed", "success"],
                [3, "a", "completed", "skipped"],
            ]),
            BuildState::Cancelled,
        ),
        (
            json!([
                [1, "a", "completed", "cancelled"],
                [2, "a", "in_progress", ""],
                [3, "b", "completed", "cancelled"],
            ]),
            BuildState::Running,
        ),
    ] {
        let rows: Vec<_> = rows
            .as_array()
            .ok_or("expected rows")?
            .iter()
            .map(|row| json!({"id":row[0],"name":row[1],"status":row[2],"conclusion":row[3]}))
            .collect();
        let runs: Vec<_> = serde_json::from_value(json!(rows)).map_err(|err| err.to_string())?;
        assert_eq!(summarize_line_build(&required, &runs, &[], LineCommit::Merge), expected);
    }
    Ok(())
}

#[test]
fn applies_skipped_and_helper_decisions_per_commit_kind() -> Result<(), String> {
    let helper = "Fail-Fast Cancel (CI Gate)";
    let pr_only = "Merge Conflict Gate";
    for (name, conclusion, same_name_pass, required_name, merge, feature) in [
        (pr_only, "skipped", false, "CI Gate", BuildState::Cancelled, BuildState::Passed),
        (pr_only, "skipped", true, pr_only, BuildState::Passed, BuildState::Passed),
        (helper, "skipped", false, "CI Gate", BuildState::Passed, BuildState::Passed),
        (helper, "skipped", false, helper, BuildState::Cancelled, BuildState::Missing),
        (helper, "success", false, helper, BuildState::Missing, BuildState::Missing),
    ] {
        let mut rows = vec![
            json!({"name":"CI Gate","status":"completed","conclusion":"success"}),
            json!({"name":name,"status":"completed","conclusion":conclusion}),
        ];
        if same_name_pass {
            rows.push(json!({"name":name,"status":"completed","conclusion":"success"}));
        }
        let runs: Vec<_> = serde_json::from_value(json!(rows)).map_err(|err| err.to_string())?;
        let required = BTreeSet::from([required_name.to_owned()]);
        assert_eq!(summarize_line_build(&required, &runs, &[], LineCommit::Merge), merge);
        assert_eq!(summarize_line_build(&required, &runs, &[], LineCommit::FeatureHead), feature);
    }
    Ok(())
}

#[test]
fn reports_cancelled_merge_when_combined_status_is_clear() -> Result<(), String> {
    let mut script = LineScript::new();
    script.scan(BASE_SHA, &[pull(12, HEAD_SHA, false)], RULES);
    script.fetch(&[BASE_SHA, HEAD_SHA], 0);
    script.inspect(
        BASE_SHA,
        HEAD_SHA,
        &format!("{BASE_SHA} {FEATURE_SHA}\0Merge feature-12 onto main\x001\0T-APP"),
    );
    script.contains(BASE_SHA, FEATURE_SHA, 1);
    let green_status = r#"{"state":"success","total_count":1,"statuses":[{"context":"optional","state":"success"}]}"#;
    script.checks(FEATURE_SHA, GREEN, green_status);
    let cancelled =
        r#"{"check_runs":[{"name":"CI Gate","status":"completed","conclusion":"cancelled"}]}"#;
    script.checks(HEAD_SHA, cancelled, NO_STATUS);
    script.base(BASE_SHA);
    assert!(
        report(&mut script)?
            .contains("Take PR #12 out of line because its build was cancelled or skipped.")
    );
    assert!(script.finished());
    Ok(())
}

#[test]
fn reports_disconnected_trial_as_a_conflict() -> Result<(), String> {
    let mut script = entrants(OBJECTS);
    script.common_history(BASE_SHA, HEAD_SHA, 1);
    script.common_history(BASE_SHA, OTHER_SHA, 1);
    let text = report(&mut script)?;
    assert!(text.contains("PR #12 cannot join the line because it does not merge cleanly."));
    assert!(text.contains("PR #13 cannot join the line because it does not merge cleanly."));
    assert!(script.finished());
    Ok(())
}

#[test]
fn shows_each_result_of_a_check_run() -> Result<(), String> {
    use crate::merge_pr::line_fixture::{RUN_STATES, optional_run_state};

    for (status, conclusion, expected) in RUN_STATES {
        for kind in [LineCommit::Merge, LineCommit::FeatureHead] {
            assert_eq!(
                optional_run_state(status, conclusion, kind)?,
                expected,
                "{status} {conclusion}"
            );
        }
    }
    Ok(())
}

#[test]
fn shows_ready_prs_that_cannot_join_yet_with_their_build() -> Result<(), String> {
    let run = |status: &str, conclusion: &str| {
        json!({"check_runs":[{"name":"CI Gate","status":status,"conclusion":conclusion}]})
            .to_string()
    };
    for (runs, build) in [
        (run("in_progress", ""), "running"),
        (run("completed", "failure"), "failed"),
        (run("completed", "cancelled"), "cancelled or skipped"),
        (run("completed", "skipped"), "cancelled or skipped"),
        (r#"{"check_runs":[]}"#.to_owned(), "no complete result"),
    ] {
        let mut script = LineScript::new();
        script.scan(BASE_SHA, &[pull(13, OTHER_SHA, false), pull(12, HEAD_SHA, false)], RULES);
        script.fetch(&[BASE_SHA, OTHER_SHA, HEAD_SHA], 0);
        for sha in [OTHER_SHA, HEAD_SHA] {
            script.inspect(BASE_SHA, sha, "\0Feature\0\0");
            script.checks(sha, &runs, NO_STATUS);
        }
        script.base(BASE_SHA);
        let text = report(&mut script)?;
        let expected = format!(
            "\nCannot join yet\n  PR #12 — feature {HEAD_SHA} ({build})\n  PR #13 — feature {OTHER_SHA} ({build})\n\nNext steps\n  No steps.\n"
        );
        assert!(text.ends_with(&expected), "{text}");
        assert!(script.finished());
    }
    Ok(())
}

#[test]
fn checks_without_a_name_never_pass() -> Result<(), String> {
    let required = BTreeSet::from(["CI Gate".to_owned()]);
    let green = json!({"name":"CI Gate","status":"completed","conclusion":"success"});
    for name in ["", "  "] {
        let runs: Vec<_> = serde_json::from_value(
            json!([green, {"name":name,"status":"completed","conclusion":"success"}]),
        )
        .map_err(|err| err.to_string())?;
        let statuses: Vec<_> = serde_json::from_value(json!([{"context":name,"state":"success"}]))
            .map_err(|err| err.to_string())?;
        for kind in [LineCommit::Merge, LineCommit::FeatureHead] {
            let build = |runs, statuses| summarize_line_build(&required, runs, statuses, kind);
            assert_eq!(build(&runs[..1], &[]), BuildState::Passed);
            assert_eq!(build(&runs, &[]), BuildState::Missing);
            assert_eq!(build(&runs[..1], &statuses), BuildState::Missing);
        }
    }
    Ok(())
}
