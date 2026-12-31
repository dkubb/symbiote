use super::{
    BASE_CHECK_RUNS_API, BASE_SHA, BASE_STATUS_API, EMPTY_STATUS_JSON, FEATURE_CHECK_RUNS_API,
    FEATURE_SHA, FEATURE_STATUS_API, GIT_REV_LIST_FIRST_PARENT_BASE,
    GIT_REV_LIST_FIRST_PARENT_RANGE, HEAD_SHA, MockRunner, MockStep, PASSING_CHECK_RUNS_JSON,
    PASSING_STATUS_JSON, Path, RANGE_BASE_HEAD, err_out, merge_ff_prefix, ok_out, run_with_runner,
    s, valid_pr_json,
};

/// Asks for a merge of `[base, feature head]`, whose own checks passed, if the checks of the
/// feature head are `feature_checks`.
fn is_accepted_with(feature_checks: &str) -> bool {
    let pr = valid_pr_json(12, "main", "dkubb/add/feature", HEAD_SHA, "");
    let view = ["pr", "view", "12", "--json", super::super::PR_VIEW_JSON_FIELDS];
    let parents = format!("{HEAD_SHA} {BASE_SHA} {FEATURE_SHA}\n");
    let commits = format!("{HEAD_SHA}\n{FEATURE_SHA}\n");
    let mut steps = merge_ff_prefix(&pr, &view);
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
        ("git", &["--no-replace-objects", "rev-list", RANGE_BASE_HEAD], ok_out(&commits)),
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
            ok_out(EMPTY_STATUS_JSON),
        ),
    ];
    steps.extend(tail);
    run_with_runner(Path::new("."), &s(&["12", "--dry-run"]), &mut MockRunner::new(steps)).is_ok()
}

/// The feature must work by itself, not only together with the base. So a merge commit needs a
/// feature head whose own checks passed.
///
/// Known flaw: `T-BUG-MERGE-PR-ACCEPTS-UNTESTED-FEATURE`. Remove `should_panic` with the fix.
#[test]
#[should_panic(expected = "accepted a feature head that CI did not pass")]
fn refuses_a_merge_commit_whose_feature_head_did_not_pass() {
    assert!(is_accepted_with(PASSING_CHECK_RUNS_JSON), "setup: both heads passed");
    let cancelled = is_accepted_with(
        r#"{"check_runs":[{"name":"CI Gate","status":"completed","conclusion":"cancelled"}]}"#,
    );
    let never_built = is_accepted_with(r#"{"check_runs":[]}"#);
    assert!(
        !cancelled && !never_built,
        "accepted a feature head that CI did not pass: cancelled {cancelled}, never built {never_built}"
    );
}
