use super::{
    BASE_CHECK_RUNS_API, BASE_SHA, BASE_STATUS_API, EMPTY_CHECK_RUNS_JSON, EMPTY_STATUS_JSON,
    FEATURE_CHECK_RUNS_API, FEATURE_SHA, FEATURE_STATUS_API, GH_RULES_MAIN,
    GIT_REV_LIST_FIRST_PARENT_BASE, GIT_REV_LIST_FIRST_PARENT_RANGE, HEAD_SHA, MockRunner,
    MockStep, OTHER_SHA, PASSING_CHECK_RUNS_JSON, PASSING_STATUS_JSON, Path, RANGE_BASE_HEAD,
    err_out, merge_ff_prefix, ok_out, run_with_runner, s, valid_pr_json,
};
use crate::merge_pr::MergePrOutcome;

const REQUIRED_CI: &str = r#"[{"type":"required_status_checks","parameters":{"required_status_checks":[{"context":"CI Gate"}]}}]"#;

fn merge_with_feature_checks(
    rules: &str,
    feature_checks: &str,
    feature_status: &str,
    commits: &str,
) -> Result<MergePrOutcome, String> {
    merge_in_order(rules, feature_checks, feature_status, commits, false)
}

fn merge_listing_the_sibling_first(
    rules: &str,
    feature_checks: &str,
    commits: &str,
) -> Result<MergePrOutcome, String> {
    merge_in_order(rules, feature_checks, EMPTY_STATUS_JSON, commits, true)
}

fn merge_in_order(
    rules: &str,
    feature_checks: &str,
    feature_status: &str,
    commits: &str,
    sibling_first: bool,
) -> Result<MergePrOutcome, String> {
    let pr = valid_pr_json(12, "main", "dkubb/add/feature", HEAD_SHA, "");
    let view = ["pr", "view", "12", "--json", super::super::PR_VIEW_JSON_FIELDS];
    let parents = format!("{HEAD_SHA} {BASE_SHA} {FEATURE_SHA}\n");
    let other_runs = format!("repos/dkubb/symbiote/commits/{OTHER_SHA}/check-runs?per_page=100");
    let other_status = format!("repos/dkubb/symbiote/commits/{OTHER_SHA}/status?per_page=100");
    let other_runs_args = ["api", "--paginate", "--hostname", "github.com", &other_runs];
    let other_status_args = ["api", "--paginate", "--hostname", "github.com", &other_status];
    let mut steps = merge_ff_prefix(&pr, &view);
    steps[4] = ("gh", GH_RULES_MAIN, ok_out(rules));
    let tail: Vec<MockStep<'_>> = vec![
        (
            "git",
            &["--no-replace-objects", "rev-list", "--merges", "--parents", RANGE_BASE_HEAD],
            ok_out(&parents),
        ),
        ("git", GIT_REV_LIST_FIRST_PARENT_BASE, ok_out(&format!("{BASE_SHA}\n"))),
        (
            "git",
            GIT_REV_LIST_FIRST_PARENT_RANGE,
            ok_out(&format!("{HEAD_SHA} {BASE_SHA} {FEATURE_SHA}\n")),
        ),
        (
            "git",
            &["--no-replace-objects", "merge-base", "--is-ancestor", BASE_SHA, FEATURE_SHA],
            err_out(1, "", ""),
        ),
        (
            "git",
            &["--no-replace-objects", "merge-base", "--is-ancestor", FEATURE_SHA, BASE_SHA],
            err_out(1, "", ""),
        ),
        ("git", &["--no-replace-objects", "rev-list", RANGE_BASE_HEAD], ok_out(commits)),
        (
            "gh",
            &["api", "--paginate", "--hostname", "github.com", BASE_CHECK_RUNS_API],
            ok_out(PASSING_CHECK_RUNS_JSON),
        ),
        (
            "gh",
            &["api", "--paginate", "--hostname", "github.com", BASE_STATUS_API],
            ok_out(PASSING_STATUS_JSON),
        ),
        (
            "gh",
            &["api", "--paginate", "--hostname", "github.com", FEATURE_CHECK_RUNS_API],
            ok_out(feature_checks),
        ),
        (
            "gh",
            &["api", "--paginate", "--hostname", "github.com", FEATURE_STATUS_API],
            ok_out(feature_status),
        ),
        ("gh", &other_runs_args, ok_out(EMPTY_CHECK_RUNS_JSON)),
        ("gh", &other_status_args, ok_out(EMPTY_STATUS_JSON)),
    ];
    steps.extend(tail);
    if sibling_first {
        // The last four calls read the feature head and then the sibling.
        let calls = steps.len() - 4;
        steps[calls..].rotate_left(2);
    }
    run_with_runner(Path::new("."), &s(&["12", "--dry-run"]), &mut MockRunner::new(steps))
}

#[test]
fn refuses_a_merge_commit_whose_feature_head_did_not_pass() -> Result<(), String> {
    let commits = format!("{HEAD_SHA}\n{FEATURE_SHA}\n{OTHER_SHA}\n");
    let merge =
        |checks: &str| merge_with_feature_checks(REQUIRED_CI, checks, EMPTY_STATUS_JSON, &commits);
    let outcome = merge(PASSING_CHECK_RUNS_JSON)?;
    assert_eq!(outcome.ancestor_summary.checked, 3);
    assert_eq!(outcome.ancestor_summary.green, 2);
    assert_eq!(outcome.ancestor_summary.zero_check, 1);

    for (checks, detail) in [
        (EMPTY_CHECK_RUNS_JSON.to_owned(), "missing"),
        (PASSING_CHECK_RUNS_JSON.replace("CI Gate", "Coverage Gate"), "missing"),
        (PASSING_CHECK_RUNS_JSON.replace("success", "skipped"), "skipped"),
        (PASSING_CHECK_RUNS_JSON.replace("completed", "in_progress"), "in_progress"),
        (PASSING_CHECK_RUNS_JSON.replace("success", "cancelled"), "cancelled"),
        (PASSING_CHECK_RUNS_JSON.replace("success", "failure"), "failure"),
    ] {
        let err = merge(&checks).err().ok_or("feature head must pass its required check")?;
        for expected in [FEATURE_SHA, "CI Gate", detail] {
            assert!(err.contains(expected), "{err}");
        }
    }
    Ok(())
}

#[test]
fn accepts_a_feature_head_with_a_passing_required_commit_status() -> Result<(), String> {
    let commits = format!("{HEAD_SHA}\n{FEATURE_SHA}\n{OTHER_SHA}\n");
    let status = r#"{"statuses":[{"context":"CI Gate","state":"success"}]}"#;
    let outcome = merge_with_feature_checks(REQUIRED_CI, EMPTY_CHECK_RUNS_JSON, status, &commits)?;
    assert_eq!(outcome.ancestor_summary.green, 2);
    Ok(())
}

/// `T-BUG-MERGE-PR-IGNORES-SOURCE-OF-CHECKS`: the branch rules require the
/// check from GitHub Actions (app 15368), but only its name is compared.
#[test]
fn accepts_a_feature_head_whose_required_check_comes_from_another_app() {
    let commits = format!("{HEAD_SHA}\n{FEATURE_SHA}\n{OTHER_SHA}\n");
    let rules = r#"[{"type":"required_status_checks","parameters":{"required_status_checks":[{"context":"CI Gate","integration_id":15368}]}}]"#;
    let check = |app: u32, conclusion: &str| {
        format!(
            r#"{{"total_count":1,"check_runs":[{{"id":7,"name":"CI Gate","status":"completed","conclusion":"{conclusion}","app":{{"id":{app}}}}}]}}"#
        )
    };
    let merge = |checks: &str, status: &str| {
        merge_with_feature_checks(rules, checks, status, &commits)
            .map(|outcome| outcome.ancestor_summary.green)
    };

    // The required app passed: accepted. It failed: refused.
    assert_eq!(merge(&check(15_368, "success"), EMPTY_STATUS_JSON), Ok(2));
    assert!(merge(&check(15_368, "failure"), EMPTY_STATUS_JSON).is_err());

    // Another app, or a commit status, passed under the same name: accepted too.
    assert_eq!(merge(&check(42, "success"), EMPTY_STATUS_JSON), Ok(2));
    let status = r#"{"statuses":[{"context":"CI Gate","state":"success"}]}"#;
    assert_eq!(merge(EMPTY_CHECK_RUNS_JSON, status), Ok(2));
}

#[test]
fn requires_a_passing_gate_on_the_feature_head_when_branch_rules_require_none() -> Result<(), String>
{
    let commits = format!("{HEAD_SHA}\n{FEATURE_SHA}\n{OTHER_SHA}\n");
    let merge =
        |checks: &str, status: &str| merge_with_feature_checks("[]", checks, status, &commits);
    assert_eq!(merge(PASSING_CHECK_RUNS_JSON, EMPTY_STATUS_JSON)?.ancestor_summary.green, 2);
    let helper = PASSING_CHECK_RUNS_JSON.replace("CI Gate", "Fail-Fast Cancel (CI Gate)");
    let helper_status =
        r#"{"statuses":[{"context":"Fail-Fast Cancel (CI Gate)","state":"success"}]}"#;
    for (checks, status) in [
        (EMPTY_CHECK_RUNS_JSON, EMPTY_STATUS_JSON),
        (helper.as_str(), EMPTY_STATUS_JSON),
        (EMPTY_CHECK_RUNS_JSON, helper_status),
    ] {
        let err = merge(checks, status).err().ok_or("feature head must pass a gate")?;
        assert!(err.contains(FEATURE_SHA) && err.contains("no passing checks"), "{err}");
    }
    Ok(())
}

#[test]
fn rejects_a_feature_head_missing_from_the_ancestor_list() -> Result<(), String> {
    let err = merge_with_feature_checks(
        REQUIRED_CI,
        PASSING_CHECK_RUNS_JSON,
        EMPTY_STATUS_JSON,
        HEAD_SHA,
    )
    .err()
    .ok_or("feature head must be present in rev-list output")?;
    assert!(err.contains(FEATURE_SHA) && err.contains("did not include feature head"), "{err}");
    Ok(())
}

#[test]
fn needs_each_required_check_on_the_feature_head_wherever_it_is_listed() -> Result<(), String> {
    let rules = REQUIRED_CI.replace(
        r#"{"context":"CI Gate"}"#,
        r#"{"context":"CI Gate"},{"context":"Coverage Gate"}"#,
    );
    let both = r#"{"check_runs":[{"name":"CI Gate","status":"completed","conclusion":"success"},{"name":"Coverage Gate","status":"completed","conclusion":"success"}]}"#;
    let first = PASSING_CHECK_RUNS_JSON.to_owned();
    let second = first.replace("CI Gate", "Coverage Gate");
    let commits = format!("{HEAD_SHA}\n{FEATURE_SHA}\n{OTHER_SHA}\n");
    let merge =
        |checks: &str| merge_with_feature_checks(&rules, checks, EMPTY_STATUS_JSON, &commits);
    assert_eq!(merge(both)?.ancestor_summary.green, 2);
    for (checks, missing) in [
        (first.as_str(), "`Coverage Gate`"),
        (second.as_str(), "`CI Gate`"),
        (EMPTY_CHECK_RUNS_JSON, "`CI Gate`, `Coverage Gate`"),
    ] {
        let err = merge(checks).err().ok_or("each required check is needed")?;
        assert!(err.contains(&format!("required check(s): {missing}.")), "{err}");
        assert!(err.contains("Push this commit alone"), "{err}");
    }

    // The same commit counts as the feature head if another commit is listed first.
    let sibling_first = format!("{HEAD_SHA}\n{OTHER_SHA}\n{FEATURE_SHA}\n");
    for (feature_checks, accepted) in [(both, true), (EMPTY_CHECK_RUNS_JSON, false)] {
        let result = merge_listing_the_sibling_first(&rules, feature_checks, &sibling_first);
        assert_eq!(result.is_ok(), accepted, "{result:?}");
    }
    Ok(())
}
