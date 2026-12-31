use std::collections::{BTreeSet, VecDeque};
use std::path::Path;
use std::time::Duration;

use super::{
    CommandOutput, CommandRunner, MergePrArgs, ObservedPrePushRefs, PR_VIEW_JSON_FIELDS,
    PullRequestSnapshot, StatusCheck, SystemCommandRunner, build_bound_push_args,
    encode_branch_path_segment, evaluate_pr_readiness, format_outcome, parse_args,
    parse_commit_sha_lines, parse_github_repo_slug_from_url, parse_merge_parents_lines,
    parse_pr_snapshot, parse_pre_push_ls_remote, parse_required_checks_from_branch_rules,
    redact_remote_url, redact_urls_in_text, run, run_and_print, run_checked_with_timeout,
    run_with_runner, validate_ancestor_commit_checks, verify_pr_url_matches_repo,
    verify_remote_matches_gh_repo,
};
use crate::domain::{
    FullGitSha, GitBranchName, GitRemoteName, PrMergeStateStatus, PrMergeableState,
    PrReviewDecision, PrState, PullRequestNumber,
};

const REMOTE_URL: &str = "https://github.com/dkubb/symbiote.git\n";
const GIT_FETCH_MAIN: &[&str] = &["fetch", "--no-tags", "origin", "refs/heads/main"];
const GIT_FETCH_PR12: &[&str] = &["fetch", "--no-tags", "origin", "refs/pull/12/head"];
const GIT_FETCH_STREAM_A: &[&str] =
    &["fetch", "--no-tags", "origin", "refs/heads/dkubb/add/stream-a"];
const GIT_FETCH_PR15: &[&str] = &["fetch", "--no-tags", "origin", "refs/pull/15/head"];
const GIT_FETCH_PRUNE_ORIGIN: &[&str] = &["fetch", "--prune", "origin"];
const GIT_LS_REMOTE_PR12: &[&str] = &[
    "ls-remote",
    "origin",
    "refs/heads/main",
    "refs/pull/12/head",
    "refs/heads/dkubb/add/xtask-merge-pr",
];
const GIT_LS_REMOTE_PR15: &[&str] = &[
    "ls-remote",
    "origin",
    "refs/heads/dkubb/add/stream-a",
    "refs/pull/15/head",
    "refs/heads/dkubb/add/stream-b",
];
const BASE_SHA: &str = "2ec9668744b4bf438746a3c399f34a9eb2d31e05";
const HEAD_SHA: &str = "86db1300b8af1ab07b340fb9cff47d4a8563e1d1";
const OTHER_SHA: &str = "1111111111111111111111111111111111111111";
const FEATURE_SHA: &str = "2222222222222222222222222222222222222222";
const RANGE_BASE_HEAD: &str =
    "2ec9668744b4bf438746a3c399f34a9eb2d31e05..86db1300b8af1ab07b340fb9cff47d4a8563e1d1";
const BASE_CHECK_RUNS_API: &str =
    "repos/dkubb/symbiote/commits/2ec9668744b4bf438746a3c399f34a9eb2d31e05/check-runs";
const BASE_STATUS_API: &str =
    "repos/dkubb/symbiote/commits/2ec9668744b4bf438746a3c399f34a9eb2d31e05/status";
const FEATURE_CHECK_RUNS_API: &str =
    "repos/dkubb/symbiote/commits/2222222222222222222222222222222222222222/check-runs";
const FEATURE_STATUS_API: &str =
    "repos/dkubb/symbiote/commits/2222222222222222222222222222222222222222/status";
const EMPTY_CHECK_RUNS_JSON: &str = r#"{"check_runs":[]}"#;
const EMPTY_STATUS_JSON: &str = r#"{"statuses":[]}"#;
const PASSING_CHECK_RUNS_JSON: &str =
    r#"{"check_runs":[{"name":"CI Gate","status":"completed","conclusion":"success"}]}"#;
const PASSING_STATUS_JSON: &str =
    r#"{"statuses":[{"context":"Supply-Chain Gate","state":"success"}]}"#;
const GIT_REV_LIST_MERGES: &[&str] =
    &["--no-replace-objects", "rev-list", "--merges", "--parents", RANGE_BASE_HEAD];
const GIT_REV_LIST_RANGE: &[&str] = &["--no-replace-objects", "rev-list", RANGE_BASE_HEAD];
const GH_REPO_VIEW: &[&str] =
    &["repo", "view", "--json", "nameWithOwner", "--jq", ".nameWithOwner"];
const GH_BASE_CHECK_RUNS: &[&str] = &["api", "--hostname", "github.com", BASE_CHECK_RUNS_API];
const GH_BASE_STATUS: &[&str] = &["api", "--hostname", "github.com", BASE_STATUS_API];

fn s(raw: &[&str]) -> Vec<String> {
    raw.iter().map(|item| (*item).to_owned()).collect()
}

fn ok_out(stdout: &str) -> CommandOutput {
    CommandOutput { status_code: Some(0), stdout: stdout.to_owned(), stderr: String::new() }
}

fn porcelain_ff(base_refspec: &str) -> CommandOutput {
    ok_out(&format!("To origin\n \t{base_refspec}\t2ec9668..86db130\nDone\n"))
}

fn err_out(code: i32, stdout: &str, stderr: &str) -> CommandOutput {
    CommandOutput { status_code: Some(code), stdout: stdout.to_owned(), stderr: stderr.to_owned() }
}

struct MockRunner {
    responses: VecDeque<(String, Vec<String>, CommandOutput)>,
    recorded: Vec<(String, Vec<String>)>,
}

impl MockRunner {
    fn new(steps: Vec<(&str, &[&str], CommandOutput)>) -> Self {
        let responses =
            steps.into_iter().map(|(prog, args, out)| (prog.to_owned(), s(args), out)).collect();
        Self { responses, recorded: Vec::new() }
    }

    fn assert_drained(&self) {
        assert!(
            self.responses.is_empty(),
            "unconsumed mock commands remaining: {:?}",
            self.responses
        );
    }
}

impl CommandRunner for MockRunner {
    fn run(&mut self, program: &str, args: &[&str], _cwd: &Path) -> Result<CommandOutput, String> {
        let actual_args = s(args);
        self.recorded.push((program.to_owned(), actual_args.clone()));
        let Some((expected_prog, expected_args, output)) = self.responses.pop_front() else {
            return Err(format!("unexpected command `{program} {}`", actual_args.join(" ")));
        };
        assert_eq!(program, expected_prog, "unexpected command program");
        assert_eq!(actual_args, expected_args, "unexpected command args for `{program}`");
        Ok(output)
    }

    fn run_with_timeout(
        &mut self,
        program: &str,
        args: &[&str],
        cwd: &Path,
        _timeout: Duration,
    ) -> Result<CommandOutput, String> {
        self.run(program, args, cwd)
    }
}

fn valid_pr_json(
    number: u32,
    base: &str,
    head: &str,
    head_oid: &str,
    review_decision: &str,
) -> String {
    valid_pr_json_with_cross_repo(number, base, head, head_oid, review_decision, false)
}

fn valid_pr_json_with_cross_repo(
    number: u32,
    base: &str,
    head: &str,
    head_oid: &str,
    review_decision: &str,
    is_cross_repository: bool,
) -> String {
    format!(
        r#"{{
            "number": {number},
            "url": "https://github.com/dkubb/symbiote/pull/{number}",
            "state": "OPEN",
            "isDraft": false,
            "isCrossRepository": {is_cross_repository},
            "baseRefName": "{base}",
            "headRefName": "{head}",
            "headRefOid": "{head_oid}",
            "mergeable": "MERGEABLE",
            "mergeStateStatus": "CLEAN",
            "reviewDecision": "{review_decision}",
            "statusCheckRollup": [
                {{
                    "__typename": "CheckRun",
                    "name": "CI Gate",
                    "status": "COMPLETED",
                    "conclusion": "SUCCESS"
                }},
                {{
                    "__typename": "CheckRun",
                    "name": "Coverage Gate",
                    "status": "COMPLETED",
                    "conclusion": "SUCCESS"
                }},
                {{
                    "__typename": "StatusContext",
                    "context": "Supply-Chain Gate",
                    "state": "SUCCESS"
                }}
            ]
        }}"#
    )
}

fn rules_json_for_main() -> &'static str {
    r#"[
        { "type": "deletion" },
        { "type": "non_fast_forward" },
        { "type": "required_status_checks", "parameters": null },
        {
            "type": "required_status_checks",
            "parameters": {
                "required_status_checks": [
                    { "context": "CI Gate" },
                    { "context": "Coverage Gate" },
                    { "context": "Supply-Chain Gate" },
                    { "context": "   " }
                ]
            }
        }
    ]"#
}

fn make_snapshot() -> Result<PullRequestSnapshot, String> {
    Ok(PullRequestSnapshot {
        number: PullRequestNumber::from_u32(12).ok_or("PR 12")?,
        url: "https://github.com/dkubb/symbiote/pull/12".to_owned(),
        state: PrState::Open,
        is_draft: false,
        is_cross_repository: false,
        base_ref_name: GitBranchName::try_new("main".to_owned()).map_err(|e| e.to_string())?,
        head_ref_name: GitBranchName::try_new("dkubb/add/xtask-merge-pr".to_owned())
            .map_err(|e| e.to_string())?,
        head_ref_oid: FullGitSha::try_new(HEAD_SHA.to_owned()).map_err(|e| e.to_string())?,
        mergeable: PrMergeableState::Mergeable,
        merge_state_status: PrMergeStateStatus::Clean,
        review_decision: None,
        status_checks: vec![
            StatusCheck::CheckRun {
                name: "CI Gate".to_owned(),
                status: "COMPLETED".to_owned(),
                conclusion: "SUCCESS".to_owned(),
            },
            StatusCheck::StatusContext {
                context: "Supply-Chain Gate".to_owned(),
                state: "SUCCESS".to_owned(),
            },
        ],
    })
}

#[test]
fn parse_args_accepts_valid_flags_and_rejects_invalid_inputs() -> Result<(), String> {
    let basic = parse_args(&s(&["12"]))?;
    assert_eq!(
        basic,
        MergePrArgs {
            pr_number: PullRequestNumber::from_u32(12).ok_or("12")?,
            expected_base: None,
            remote: GitRemoteName::try_new("origin".to_owned()).map_err(|e| e.to_string())?,
            dry_run: false,
        }
    );

    let full = parse_args(&s(&[
        "--dry-run",
        "--base",
        "dkubb/add/stream-a",
        "--remote",
        "upstream",
        "42",
    ]))?;
    assert_eq!(full.pr_number.as_u32(), 42);
    assert_eq!(full.expected_base.as_ref().map(GitBranchName::as_str), Some("dkubb/add/stream-a"));
    assert_eq!(full.remote.as_str(), "upstream");
    assert!(full.dry_run);

    let equals_form = parse_args(&s(&["7", "--base=main", "--remote=origin"]))?;
    assert_eq!(equals_form.pr_number.as_u32(), 7);
    assert_eq!(equals_form.expected_base.as_ref().map(GitBranchName::as_str), Some("main"));
    assert_eq!(equals_form.remote.as_str(), "origin");
    assert!(!equals_form.dry_run);

    for bad in [
        s(&[]),
        s(&["0"]),
        s(&["abc"]),
        s(&["12", "13"]),
        s(&["--unknown", "12"]),
        s(&["12", "--base"]),
        s(&["12", "--base", "main", "--base=other"]),
        s(&["12", "--base", "-bad"]),
        s(&["12", "--remote"]),
        s(&["12", "--remote", "origin", "--remote", "upstream"]),
        s(&["12", "--remote", "origin", "--remote=upstream"]),
        s(&["12", "--remote", "bad/remote"]),
    ] {
        assert!(parse_args(&bad).is_err(), "expected args `{bad:?}` to fail");
    }
    Ok(())
}

#[test]
fn parse_pr_snapshot_and_branch_rules_validate_all_fields() -> Result<(), String> {
    let parsed = parse_pr_snapshot(&valid_pr_json(
        12,
        "main",
        "dkubb/add/xtask-merge-pr",
        HEAD_SHA,
        "APPROVED",
    ))?;
    assert_eq!(parsed.number.as_u32(), 12);
    assert_eq!(parsed.review_decision, Some(PrReviewDecision::Approved));
    assert_eq!(parsed.status_checks.len(), 3);

    let parsed_no_review = parse_pr_snapshot(&valid_pr_json(
        12,
        "dkubb/add/stream-a",
        "dkubb/add/stream-b",
        HEAD_SHA,
        "",
    ))?;
    assert_eq!(parsed_no_review.review_decision, None);
    assert_eq!(
        encode_branch_path_segment(&parsed_no_review.base_ref_name),
        "dkubb%2Fadd%2Fstream-a"
    );

    let required = parse_required_checks_from_branch_rules(rules_json_for_main())?;
    assert_eq!(
        required,
        BTreeSet::from([
            "CI Gate".to_owned(),
            "Coverage Gate".to_owned(),
            "Supply-Chain Gate".to_owned(),
        ])
    );
    assert!(parse_required_checks_from_branch_rules("[]")?.is_empty());
    assert!(parse_required_checks_from_branch_rules("not json").is_err());

    let invalid_cases = [
        "not json".to_owned(),
        valid_pr_json(0, "main", "dkubb/add/x", HEAD_SHA, ""),
        valid_pr_json(12, "main", "dkubb/add/x", HEAD_SHA, "")
            .replace("https://github.com/dkubb/symbiote/pull/12", "   "),
        valid_pr_json(12, "main", "dkubb/add/x", HEAD_SHA, "").replace("\"OPEN\"", "\"BOGUS\""),
        valid_pr_json(12, "-bad", "dkubb/add/x", HEAD_SHA, ""),
        valid_pr_json(12, "main", "bad..head", HEAD_SHA, ""),
        valid_pr_json(12, "main", "dkubb/add/x", "short", ""),
        valid_pr_json(12, "main", "dkubb/add/x", HEAD_SHA, "")
            .replace("\"MERGEABLE\"", "\"MAYBE\""),
        valid_pr_json(12, "main", "dkubb/add/x", HEAD_SHA, "").replace("\"CLEAN\"", "\"MYSTERY\""),
        valid_pr_json(12, "main", "dkubb/add/x", HEAD_SHA, "COMMENTED"),
        valid_pr_json(12, "main", "dkubb/add/x", HEAD_SHA, "").replace("\"CI Gate\"", "\"   \""),
        valid_pr_json(12, "main", "dkubb/add/x", HEAD_SHA, "")
            .replace("\"Supply-Chain Gate\"", "\"\""),
        valid_pr_json(12, "main", "dkubb/add/x", HEAD_SHA, "")
            .replace("\"CheckRun\"", "\"UnknownType\""),
    ];
    for case in &invalid_cases {
        assert!(parse_pr_snapshot(case).is_err(), "expected invalid snapshot JSON to fail: {case}");
    }
    Ok(())
}

#[test]
fn evaluate_pr_readiness_enforces_every_fail_closed_guard() -> Result<(), String> {
    let base = make_snapshot()?;
    let req = BTreeSet::from(["CI Gate".to_owned(), "Supply-Chain Gate".to_owned()]);
    let main_branch = GitBranchName::try_new("main".to_owned()).map_err(|e| e.to_string())?;
    let other_branch = GitBranchName::try_new("release".to_owned()).map_err(|e| e.to_string())?;

    assert_eq!(evaluate_pr_readiness(&base, Some(&main_branch), &req)?, 2);

    let mut with_hooks_and_approved = base.clone();
    with_hooks_and_approved.merge_state_status = PrMergeStateStatus::HasHooks;
    with_hooks_and_approved.review_decision = Some(PrReviewDecision::Approved);
    assert_eq!(evaluate_pr_readiness(&with_hooks_and_approved, None, &req)?, 2);

    assert!(evaluate_pr_readiness(&base, Some(&other_branch), &req).is_err());

    let mut closed = base.clone();
    closed.state = PrState::Closed;
    assert!(evaluate_pr_readiness(&closed, None, &req).is_err());

    let mut draft = base.clone();
    draft.is_draft = true;
    assert!(evaluate_pr_readiness(&draft, None, &req).is_err());

    let mut same_branch_same_repo = base.clone();
    same_branch_same_repo.head_ref_name = main_branch.clone();
    assert!(evaluate_pr_readiness(&same_branch_same_repo, None, &req).is_err());

    let mut same_branch_fork = same_branch_same_repo;
    same_branch_fork.is_cross_repository = true;
    assert_eq!(evaluate_pr_readiness(&same_branch_fork, Some(&main_branch), &req)?, 2);

    let mut conflicting = base.clone();
    conflicting.mergeable = PrMergeableState::Conflicting;
    assert!(evaluate_pr_readiness(&conflicting, None, &req).is_err());

    let mut review_required = base.clone();
    review_required.review_decision = Some(PrReviewDecision::ReviewRequired);
    assert!(evaluate_pr_readiness(&review_required, None, &req).is_err());

    let mut behind = base.clone();
    behind.merge_state_status = PrMergeStateStatus::Behind;
    assert!(evaluate_pr_readiness(&behind, None, &req).is_err());

    let mut no_checks = base.clone();
    no_checks.status_checks.clear();
    assert!(evaluate_pr_readiness(&no_checks, None, &req).is_err());

    let mut in_progress = base.clone();
    in_progress.status_checks[0] = StatusCheck::CheckRun {
        name: "CI Gate".to_owned(),
        status: "IN_PROGRESS".to_owned(),
        conclusion: String::new(),
    };
    assert!(evaluate_pr_readiness(&in_progress, None, &req).is_err());

    let mut failed_check = base.clone();
    failed_check.status_checks[0] = StatusCheck::CheckRun {
        name: "CI Gate".to_owned(),
        status: "COMPLETED".to_owned(),
        conclusion: "FAILURE".to_owned(),
    };
    assert!(evaluate_pr_readiness(&failed_check, None, &req).is_err());

    let mut pending_ctx = base.clone();
    pending_ctx.status_checks[1] = StatusCheck::StatusContext {
        context: "Supply-Chain Gate".to_owned(),
        state: "PENDING".to_owned(),
    };
    assert!(evaluate_pr_readiness(&pending_ctx, None, &req).is_err());

    let extra_req = BTreeSet::from(["CI Gate".to_owned(), "Missing Gate".to_owned()]);
    let err = evaluate_pr_readiness(&base, None, &extra_req)
        .err()
        .ok_or("missing required check must fail")?;
    assert!(err.contains("Missing Gate"));
    Ok(())
}

#[test]
fn evaluate_pr_readiness_ignores_fail_fast_helpers_and_rejects_skipped_gates() -> Result<(), String>
{
    let base = make_snapshot()?;
    let req = BTreeSet::from(["CI Gate".to_owned(), "Supply-Chain Gate".to_owned()]);
    let main_branch = GitBranchName::try_new("main".to_owned()).map_err(|e| e.to_string())?;

    // Green PR with skipped fail-fast helper checks passes and counts only actual passing checks.
    let mut with_skipped_helpers = base.clone();
    with_skipped_helpers.status_checks.push(StatusCheck::CheckRun {
        name: "Fail-Fast Cancel (CI Gate)".to_owned(),
        status: "COMPLETED".to_owned(),
        conclusion: "SKIPPED".to_owned(),
    });
    assert_eq!(evaluate_pr_readiness(&with_skipped_helpers, Some(&main_branch), &req)?, 2);

    // A PR with ONLY skipped or passing fail-fast helpers and zero passing gates must fail closed.
    let mut only_skipped_helpers = base.clone();
    only_skipped_helpers.status_checks = vec![StatusCheck::CheckRun {
        name: "Fail-Fast Cancel (CI Gate)".to_owned(),
        status: "COMPLETED".to_owned(),
        conclusion: "SKIPPED".to_owned(),
    }];
    assert!(evaluate_pr_readiness(&only_skipped_helpers, None, &BTreeSet::new()).is_err());

    let mut only_passing_helper = base.clone();
    only_passing_helper.status_checks = vec![StatusCheck::CheckRun {
        name: "Fail-Fast Cancel (CI Gate)".to_owned(),
        status: "COMPLETED".to_owned(),
        conclusion: "SUCCESS".to_owned(),
    }];
    assert!(evaluate_pr_readiness(&only_passing_helper, None, &BTreeSet::new()).is_err());

    // A passing fail-fast helper alongside passing gates is ignored and never increments passed_count.
    let mut with_passing_helper = base.clone();
    with_passing_helper.status_checks.push(StatusCheck::CheckRun {
        name: "Fail-Fast Cancel (CI Gate)".to_owned(),
        status: "COMPLETED".to_owned(),
        conclusion: "SUCCESS".to_owned(),
    });
    assert_eq!(evaluate_pr_readiness(&with_passing_helper, Some(&main_branch), &req)?, 2);

    // Any non-helper SKIPPED check without a co-occurring pass (including lone Merge Conflict Gate) must fail closed.
    let mut skipped_gate = base.clone();
    skipped_gate.status_checks.push(StatusCheck::CheckRun {
        name: "Other Gate".to_owned(),
        status: "COMPLETED".to_owned(),
        conclusion: "SKIPPED".to_owned(),
    });
    assert!(evaluate_pr_readiness(&skipped_gate, None, &req).is_err());

    let mut skipped_merge_conflict = base.clone();
    skipped_merge_conflict.status_checks.push(StatusCheck::CheckRun {
        name: "Merge Conflict Gate".to_owned(),
        status: "COMPLETED".to_owned(),
        conclusion: "SKIPPED".to_owned(),
    });
    assert!(evaluate_pr_readiness(&skipped_merge_conflict, None, &req).is_err());

    // A passing legacy StatusContext named "Merge Conflict Gate" MUST NOT satisfy
    // a COMPLETED/SKIPPED Merge Conflict Gate CheckRun.
    let mut legacy_context_mc = skipped_merge_conflict.clone();
    legacy_context_mc.status_checks.push(StatusCheck::StatusContext {
        context: "Merge Conflict Gate".to_owned(),
        state: "SUCCESS".to_owned(),
    });
    assert!(evaluate_pr_readiness(&legacy_context_mc, None, &req).is_err());

    // Co-occurring SKIPPED + SUCCESS for Merge Conflict Gate (e.g. after try-reparent --collapse)
    // is accepted even when Merge Conflict Gate is required, while VerificationGate SKIPPED + SUCCESS stays rejected.
    let mut collapsed_merge_conflict = skipped_merge_conflict;
    collapsed_merge_conflict.status_checks.push(StatusCheck::CheckRun {
        name: "Merge Conflict Gate".to_owned(),
        status: "COMPLETED".to_owned(),
        conclusion: "SUCCESS".to_owned(),
    });
    let mut req_with_mc = req.clone();
    req_with_mc.insert("Merge Conflict Gate".to_owned());
    assert_eq!(
        evaluate_pr_readiness(&collapsed_merge_conflict, Some(&main_branch), &req_with_mc)?,
        3
    );

    let mut skipped_ci_with_pass = base;
    skipped_ci_with_pass.status_checks.push(StatusCheck::CheckRun {
        name: "CI Gate".to_owned(),
        status: "COMPLETED".to_owned(),
        conclusion: "SKIPPED".to_owned(),
    });
    assert!(evaluate_pr_readiness(&skipped_ci_with_pass, None, &req).is_err());

    // A fail-fast helper that is explicitly required must fail closed even on SUCCESS or SKIPPED.
    let helper_req = BTreeSet::from(["Fail-Fast Cancel (CI Gate)".to_owned()]);
    assert!(evaluate_pr_readiness(&with_skipped_helpers, None, &helper_req).is_err());
    assert!(evaluate_pr_readiness(&with_passing_helper, None, &helper_req).is_err());
    Ok(())
}

#[test]
fn validate_ancestor_checks_accepts_cooccurring_or_superseded_merge_conflict_skipped()
-> Result<(), String> {
    let anc_sha = FullGitSha::try_new(BASE_SHA.to_owned()).map_err(|e| e.to_string())?;
    let descendant_passing =
        BTreeSet::from(["Merge Conflict Gate".to_owned(), "CI Gate".to_owned()]);

    // Skipped fail-fast helpers are accepted on ancestors.
    assert_eq!(
        validate_ancestor_commit_checks(
            &anc_sha,
            r#"{"check_runs":[{"name":"CI Gate","status":"completed","conclusion":"success"},{"name":"Fail-Fast Cancel (CI Gate)","status":"completed","conclusion":"skipped"}]}"#,
            EMPTY_STATUS_JSON,
            None,
        )?,
        2
    );
    // Co-occurring SKIPPED + SUCCESS Merge Conflict Gate on an ancestor (collapsed what-if SHA) is accepted.
    assert_eq!(
        validate_ancestor_commit_checks(
            &anc_sha,
            r#"{"check_runs":[{"name":"Merge Conflict Gate","status":"completed","conclusion":"skipped"},{"name":"Merge Conflict Gate","status":"completed","conclusion":"success"}]}"#,
            EMPTY_STATUS_JSON,
            None,
        )?,
        2
    );
    // Merge Conflict Gate SKIPPED superseded by a passing descendant is accepted on an ancestor.
    assert_eq!(
        validate_ancestor_commit_checks(
            &anc_sha,
            r#"{"check_runs":[{"name":"Merge Conflict Gate","status":"completed","conclusion":"skipped"}]}"#,
            EMPTY_STATUS_JSON,
            Some(&descendant_passing),
        )?,
        1
    );
    // Lone unsuperseded Merge Conflict Gate SKIPPED without a co-occurring CheckRun pass fails closed,
    // even when a passing legacy StatusContext with the same name exists on the commit.
    assert!(
        validate_ancestor_commit_checks(
            &anc_sha,
            r#"{"check_runs":[{"name":"Merge Conflict Gate","status":"completed","conclusion":"skipped"}]}"#,
            r#"{"statuses":[{"context":"Merge Conflict Gate","state":"success"}]}"#,
            None,
        )
        .is_err()
    );
    // Standard VerificationGate SKIPPED always fails closed even with a co-occurring pass or descendant.
    assert!(
        validate_ancestor_commit_checks(
            &anc_sha,
            r#"{"check_runs":[{"name":"CI Gate","status":"completed","conclusion":"skipped"},{"name":"CI Gate","status":"completed","conclusion":"success"}]}"#,
            EMPTY_STATUS_JSON,
            Some(&descendant_passing),
        )
        .is_err()
    );
    assert!(
        validate_ancestor_commit_checks(
            &anc_sha,
            r#"{"check_runs":[{"name":"Other Gate","status":"completed","conclusion":"skipped"}]}"#,
            EMPTY_STATUS_JSON,
            None,
        )
        .is_err()
    );
    Ok(())
}

#[test]
fn run_with_runner_executes_exact_sha_ff_push_and_syncs_clean_base() -> Result<(), String> {
    let pr_json = valid_pr_json(12, "main", "dkubb/add/xtask-merge-pr", HEAD_SHA, "");
    let base_lease = format!("--force-with-lease=refs/heads/main:{BASE_SHA}");
    let head_lease = format!("--force-with-lease=refs/heads/dkubb/add/xtask-merge-pr:{HEAD_SHA}");
    let base_refspec = format!("{HEAD_SHA}^{{commit}}:refs/heads/main");
    let head_refspec = format!("{HEAD_SHA}^{{commit}}:refs/heads/dkubb/add/xtask-merge-pr");
    let mut runner = MockRunner::new(vec![
        ("gh", &["pr", "view", "12", "--json", PR_VIEW_JSON_FIELDS], ok_out(&pr_json)),
        (
            "gh",
            &["repo", "view", "--json", "nameWithOwner", "--jq", ".nameWithOwner"],
            ok_out("dkubb/symbiote\n"),
        ),
        ("git", &["remote", "get-url", "--all", "origin"], ok_out(REMOTE_URL)),
        ("git", &["remote", "get-url", "--push", "--all", "origin"], ok_out(REMOTE_URL)),
        (
            "gh",
            &["api", "--hostname", "github.com", "repos/dkubb/symbiote/rules/branches/main"],
            ok_out(rules_json_for_main()),
        ),
        ("git", GIT_FETCH_MAIN, ok_out("")),
        ("git", &["rev-parse", "FETCH_HEAD"], ok_out(&format!("{BASE_SHA}\n"))),
        ("git", GIT_FETCH_PR12, ok_out("")),
        ("git", &["rev-parse", "FETCH_HEAD"], ok_out(&format!("{HEAD_SHA}\n"))),
        (
            "git",
            &["--no-replace-objects", "merge-base", "--is-ancestor", BASE_SHA, HEAD_SHA],
            ok_out(""),
        ),
        ("git", GIT_REV_LIST_MERGES, ok_out("")),
        ("git", GIT_REV_LIST_RANGE, ok_out(&format!("{HEAD_SHA}\n"))),
        ("gh", GH_BASE_CHECK_RUNS, ok_out(PASSING_CHECK_RUNS_JSON)),
        ("gh", GH_BASE_STATUS, ok_out(PASSING_STATUS_JSON)),
        (
            "git",
            GIT_LS_REMOTE_PR12,
            ok_out(&format!(
                "{BASE_SHA}\trefs/heads/main\n{HEAD_SHA}\trefs/pull/12/head\n{HEAD_SHA}\trefs/heads/dkubb/add/xtask-merge-pr\n"
            )),
        ),
        (
            "git",
            &[
                "push",
                "--porcelain",
                "--atomic",
                "--no-follow-tags",
                &base_lease,
                &head_lease,
                "origin",
                &base_refspec,
                &head_refspec,
            ],
            porcelain_ff(&base_refspec),
        ),
        ("git", GIT_FETCH_PRUNE_ORIGIN, ok_out("")),
        ("git", &["symbolic-ref", "--quiet", "--short", "HEAD"], ok_out("main\n")),
        ("git", &["status", "--porcelain"], ok_out("")),
        ("git", &["merge", "--ff-only", HEAD_SHA], ok_out("")),
    ]);

    let outcome = run_with_runner(Path::new("."), &s(&["12", "--base", "main"]), &mut runner)?;
    runner.assert_drained();
    assert!(!outcome.dry_run);
    assert!(outcome.local_branch_fast_forwarded);
    assert_eq!(outcome.passed_checks, 3);
    assert_eq!(outcome.required_checks, 3);
    let rendered = format_outcome(&outcome);
    assert!(rendered.contains("fast-forwarded PR #12"));
    assert!(rendered.contains("fast-forwarded local `main`"));
    Ok(())
}

#[test]
fn run_with_runner_supports_dry_run_on_stacked_base() -> Result<(), String> {
    let pr_json = valid_pr_json(15, "dkubb/add/stream-a", "dkubb/add/stream-b", HEAD_SHA, "");
    let mut dry_runner = MockRunner::new(vec![
        ("gh", &["pr", "view", "15", "--json", PR_VIEW_JSON_FIELDS], ok_out(&pr_json)),
        (
            "gh",
            &["repo", "view", "--json", "nameWithOwner", "--jq", ".nameWithOwner"],
            ok_out("dkubb/symbiote\n"),
        ),
        ("git", &["remote", "get-url", "--all", "origin"], ok_out(REMOTE_URL)),
        ("git", &["remote", "get-url", "--push", "--all", "origin"], ok_out(REMOTE_URL)),
        (
            "gh",
            &[
                "api",
                "--hostname",
                "github.com",
                "repos/dkubb/symbiote/rules/branches/dkubb%2Fadd%2Fstream-a",
            ],
            ok_out("[]"),
        ),
        ("git", GIT_FETCH_STREAM_A, ok_out("")),
        ("git", &["rev-parse", "FETCH_HEAD"], ok_out(BASE_SHA)),
        ("git", GIT_FETCH_PR15, ok_out("")),
        ("git", &["rev-parse", "FETCH_HEAD"], ok_out(HEAD_SHA)),
        (
            "git",
            &["--no-replace-objects", "merge-base", "--is-ancestor", BASE_SHA, HEAD_SHA],
            ok_out(""),
        ),
        ("git", GIT_REV_LIST_MERGES, ok_out("")),
        ("git", GIT_REV_LIST_RANGE, ok_out(&format!("{HEAD_SHA}\n"))),
        ("gh", GH_BASE_CHECK_RUNS, ok_out(EMPTY_CHECK_RUNS_JSON)),
        ("gh", GH_BASE_STATUS, ok_out(EMPTY_STATUS_JSON)),
    ]);

    let dry_outcome = run_with_runner(
        Path::new("."),
        &s(&["15", "--base=dkubb/add/stream-a", "--dry-run"]),
        &mut dry_runner,
    )?;
    dry_runner.assert_drained();
    assert!(dry_outcome.dry_run);
    assert!(!dry_outcome.local_branch_fast_forwarded);
    let dry_text = format_outcome(&dry_outcome);
    assert!(dry_text.contains("merge-pr (dry-run)"));
    assert!(dry_text.contains(&format!(
        "git push --porcelain --atomic --no-follow-tags --force-with-lease=refs/heads/dkubb/add/stream-a:{BASE_SHA} --force-with-lease=refs/heads/dkubb/add/stream-b:{HEAD_SHA} origin {HEAD_SHA}^{{commit}}:refs/heads/dkubb/add/stream-a {HEAD_SHA}^{{commit}}:refs/heads/dkubb/add/stream-b"
    )));
    Ok(())
}

#[test]
fn run_with_runner_leaves_other_local_branch_unchanged() -> Result<(), String> {
    let pr_json = valid_pr_json(15, "dkubb/add/stream-a", "dkubb/add/stream-b", HEAD_SHA, "");
    let base_lease = format!("--force-with-lease=refs/heads/dkubb/add/stream-a:{BASE_SHA}");
    let head_lease = format!("--force-with-lease=refs/heads/dkubb/add/stream-b:{HEAD_SHA}");
    let base_refspec = format!("{HEAD_SHA}^{{commit}}:refs/heads/dkubb/add/stream-a");
    let head_refspec = format!("{HEAD_SHA}^{{commit}}:refs/heads/dkubb/add/stream-b");
    let mut other_branch_runner = MockRunner::new(vec![
        ("gh", &["pr", "view", "15", "--json", PR_VIEW_JSON_FIELDS], ok_out(&pr_json)),
        (
            "gh",
            &["repo", "view", "--json", "nameWithOwner", "--jq", ".nameWithOwner"],
            ok_out("dkubb/symbiote\n"),
        ),
        ("git", &["remote", "get-url", "--all", "origin"], ok_out(REMOTE_URL)),
        ("git", &["remote", "get-url", "--push", "--all", "origin"], ok_out(REMOTE_URL)),
        (
            "gh",
            &[
                "api",
                "--hostname",
                "github.com",
                "repos/dkubb/symbiote/rules/branches/dkubb%2Fadd%2Fstream-a",
            ],
            ok_out("[]"),
        ),
        ("git", GIT_FETCH_STREAM_A, ok_out("")),
        ("git", &["rev-parse", "FETCH_HEAD"], ok_out(BASE_SHA)),
        ("git", GIT_FETCH_PR15, ok_out("")),
        ("git", &["rev-parse", "FETCH_HEAD"], ok_out(HEAD_SHA)),
        (
            "git",
            &["--no-replace-objects", "merge-base", "--is-ancestor", BASE_SHA, HEAD_SHA],
            ok_out(""),
        ),
        ("git", GIT_REV_LIST_MERGES, ok_out("")),
        ("git", GIT_REV_LIST_RANGE, ok_out(&format!("{HEAD_SHA}\n"))),
        ("gh", GH_BASE_CHECK_RUNS, ok_out(EMPTY_CHECK_RUNS_JSON)),
        ("gh", GH_BASE_STATUS, ok_out(EMPTY_STATUS_JSON)),
        (
            "git",
            GIT_LS_REMOTE_PR15,
            ok_out(&format!(
                "{HEAD_SHA}\trefs/pull/15/head\n{BASE_SHA}\trefs/heads/dkubb/add/stream-a\n{HEAD_SHA}\trefs/heads/dkubb/add/stream-b\n"
            )),
        ),
        (
            "git",
            &[
                "push",
                "--porcelain",
                "--atomic",
                "--no-follow-tags",
                &base_lease,
                &head_lease,
                "origin",
                &base_refspec,
                &head_refspec,
            ],
            porcelain_ff(&base_refspec),
        ),
        ("git", GIT_FETCH_PRUNE_ORIGIN, ok_out("")),
        ("git", &["symbolic-ref", "--quiet", "--short", "HEAD"], ok_out("main\n")),
    ]);
    let other_outcome = run_with_runner(Path::new("."), &s(&["15"]), &mut other_branch_runner)?;
    other_branch_runner.assert_drained();
    assert!(!other_outcome.local_branch_fast_forwarded);
    assert!(format_outcome(&other_outcome).contains("left local checkout unchanged"));
    Ok(())
}

#[test]
fn run_with_runner_leaves_dirty_local_checkout_unchanged() -> Result<(), String> {
    let pr_json = valid_pr_json(15, "dkubb/add/stream-a", "dkubb/add/stream-b", HEAD_SHA, "");
    let base_lease = format!("--force-with-lease=refs/heads/dkubb/add/stream-a:{BASE_SHA}");
    let head_lease = format!("--force-with-lease=refs/heads/dkubb/add/stream-b:{HEAD_SHA}");
    let base_refspec = format!("{HEAD_SHA}^{{commit}}:refs/heads/dkubb/add/stream-a");
    let head_refspec = format!("{HEAD_SHA}^{{commit}}:refs/heads/dkubb/add/stream-b");
    let mut dirty_runner = MockRunner::new(vec![
        ("gh", &["pr", "view", "15", "--json", PR_VIEW_JSON_FIELDS], ok_out(&pr_json)),
        (
            "gh",
            &["repo", "view", "--json", "nameWithOwner", "--jq", ".nameWithOwner"],
            ok_out("dkubb/symbiote\n"),
        ),
        ("git", &["remote", "get-url", "--all", "origin"], ok_out(REMOTE_URL)),
        ("git", &["remote", "get-url", "--push", "--all", "origin"], ok_out(REMOTE_URL)),
        (
            "gh",
            &[
                "api",
                "--hostname",
                "github.com",
                "repos/dkubb/symbiote/rules/branches/dkubb%2Fadd%2Fstream-a",
            ],
            ok_out("[]"),
        ),
        ("git", GIT_FETCH_STREAM_A, ok_out("")),
        ("git", &["rev-parse", "FETCH_HEAD"], ok_out(BASE_SHA)),
        ("git", GIT_FETCH_PR15, ok_out("")),
        ("git", &["rev-parse", "FETCH_HEAD"], ok_out(HEAD_SHA)),
        (
            "git",
            &["--no-replace-objects", "merge-base", "--is-ancestor", BASE_SHA, HEAD_SHA],
            ok_out(""),
        ),
        ("git", GIT_REV_LIST_MERGES, ok_out("")),
        ("git", GIT_REV_LIST_RANGE, ok_out(&format!("{HEAD_SHA}\n"))),
        ("gh", GH_BASE_CHECK_RUNS, ok_out(EMPTY_CHECK_RUNS_JSON)),
        ("gh", GH_BASE_STATUS, ok_out(EMPTY_STATUS_JSON)),
        (
            "git",
            GIT_LS_REMOTE_PR15,
            ok_out(&format!(
                "{HEAD_SHA}\trefs/pull/15/head\n{BASE_SHA}\trefs/heads/dkubb/add/stream-a\n{HEAD_SHA}\trefs/heads/dkubb/add/stream-b\n"
            )),
        ),
        (
            "git",
            &[
                "push",
                "--porcelain",
                "--atomic",
                "--no-follow-tags",
                &base_lease,
                &head_lease,
                "origin",
                &base_refspec,
                &head_refspec,
            ],
            porcelain_ff(&base_refspec),
        ),
        ("git", GIT_FETCH_PRUNE_ORIGIN, ok_out("")),
        ("git", &["symbolic-ref", "--quiet", "--short", "HEAD"], ok_out("dkubb/add/stream-a\n")),
        ("git", &["status", "--porcelain"], ok_out(" M plan.yaml\n")),
    ]);
    let dirty_outcome = run_with_runner(Path::new("."), &s(&["15"]), &mut dirty_runner)?;
    dirty_runner.assert_drained();
    assert!(!dirty_outcome.local_branch_fast_forwarded);
    Ok(())
}

#[test]
fn run_with_runner_rejects_gh_and_slug_failures() -> Result<(), String> {
    let pr_json = valid_pr_json(12, "main", "dkubb/add/xtask-merge-pr", HEAD_SHA, "");
    let pr_view_args: &[&str] = &["pr", "view", "12", "--json", PR_VIEW_JSON_FIELDS];

    let mut gh_stderr_fail = MockRunner::new(vec![("gh", pr_view_args, err_out(1, "", "boom"))]);
    assert!(run_with_runner(Path::new("."), &s(&["12"]), &mut gh_stderr_fail).is_err());

    let mut gh_stdout_fail =
        MockRunner::new(vec![("gh", pr_view_args, err_out(1, "stdout err", ""))]);
    let stdout_err = run_with_runner(Path::new("."), &s(&["12"]), &mut gh_stdout_fail)
        .err()
        .ok_or("stdout fallback failure")?;
    assert!(stdout_err.contains("stdout err"));

    let wrong_num_json = valid_pr_json(99, "main", "dkubb/add/xtask-merge-pr", HEAD_SHA, "");
    let mut mismatch_runner = MockRunner::new(vec![("gh", pr_view_args, ok_out(&wrong_num_json))]);
    assert!(run_with_runner(Path::new("."), &s(&["12"]), &mut mismatch_runner).is_err());

    for bad_slug in ["no-slash", "/repo", "owner/", "a/b/c", "owner/repo extra"] {
        let mut slug_runner = MockRunner::new(vec![
            ("gh", pr_view_args, ok_out(&pr_json)),
            (
                "gh",
                &["repo", "view", "--json", "nameWithOwner", "--jq", ".nameWithOwner"],
                ok_out(bad_slug),
            ),
        ]);
        assert!(
            run_with_runner(Path::new("."), &s(&["12"]), &mut slug_runner).is_err(),
            "expected slug `{bad_slug}` to fail"
        );
    }
    Ok(())
}

#[test]
fn run_with_runner_rejects_sha_drift_noop_and_non_ff() -> Result<(), String> {
    let pr_json = valid_pr_json(12, "main", "dkubb/add/xtask-merge-pr", HEAD_SHA, "");
    let pr_view_args: &[&str] = &["pr", "view", "12", "--json", PR_VIEW_JSON_FIELDS];
    let prefix: Vec<MockStep<'_>> = vec![
        ("gh", pr_view_args, ok_out(&pr_json)),
        ("gh", GH_REPO_VIEW, ok_out("dkubb/symbiote")),
        ("git", &["remote", "get-url", "--all", "origin"], ok_out(REMOTE_URL)),
        ("git", &["remote", "get-url", "--push", "--all", "origin"], ok_out(REMOTE_URL)),
        (
            "gh",
            &["api", "--hostname", "github.com", "repos/dkubb/symbiote/rules/branches/main"],
            ok_out("[]"),
        ),
    ];

    let mut bad_sha_steps = prefix.clone();
    bad_sha_steps.extend([
        ("git", GIT_FETCH_MAIN, ok_out("")),
        ("git", &["rev-parse", "FETCH_HEAD"], ok_out("not-a-sha")),
    ]);
    let mut bad_sha_runner = MockRunner::new(bad_sha_steps);
    assert!(run_with_runner(Path::new("."), &s(&["12"]), &mut bad_sha_runner).is_err());

    let mut drift_steps = prefix.clone();
    drift_steps.extend([
        ("git", GIT_FETCH_MAIN, ok_out("")),
        ("git", &["rev-parse", "FETCH_HEAD"], ok_out(BASE_SHA)),
        ("git", GIT_FETCH_PR12, ok_out("")),
        ("git", &["rev-parse", "FETCH_HEAD"], ok_out(OTHER_SHA)),
    ]);
    let mut drift_runner = MockRunner::new(drift_steps);
    let drift_err = run_with_runner(Path::new("."), &s(&["12"]), &mut drift_runner)
        .err()
        .ok_or("drift must fail")?;
    assert!(drift_err.contains("head moved"));

    let mut noop_steps = prefix.clone();
    noop_steps.extend([
        ("git", GIT_FETCH_MAIN, ok_out("")),
        ("git", &["rev-parse", "FETCH_HEAD"], ok_out(HEAD_SHA)),
        ("git", GIT_FETCH_PR12, ok_out("")),
        ("git", &["rev-parse", "FETCH_HEAD"], ok_out(HEAD_SHA)),
    ]);
    let mut noop_runner = MockRunner::new(noop_steps);
    assert!(run_with_runner(Path::new("."), &s(&["12"]), &mut noop_runner).is_err());

    for (code, expected_substr) in [(1, "not a fast-forward descendant"), (128, "merge-base")] {
        let mut ff_steps = prefix.clone();
        ff_steps.extend([
            ("git", GIT_FETCH_MAIN, ok_out("")),
            ("git", &["rev-parse", "FETCH_HEAD"], ok_out(BASE_SHA)),
            ("git", GIT_FETCH_PR12, ok_out("")),
            ("git", &["rev-parse", "FETCH_HEAD"], ok_out(HEAD_SHA)),
            (
                "git",
                &["--no-replace-objects", "merge-base", "--is-ancestor", BASE_SHA, HEAD_SHA],
                err_out(code, "", "fatal"),
            ),
        ]);
        let mut ff_runner = MockRunner::new(ff_steps);
        let err = run_with_runner(Path::new("."), &s(&["12"]), &mut ff_runner)
            .err()
            .ok_or("non-ff must fail")?;
        assert!(err.contains(expected_substr), "unexpected err: {err}");
    }
    Ok(())
}

#[test]
fn system_command_runner_executes_real_command_and_reports_spawn_errors() -> Result<(), String> {
    let mut runner = SystemCommandRunner::new(crate::domain::GateKind::NetworkHelper);
    let out = runner.run("git", &["--version"], Path::new("."))?;
    assert!(out.success());
    assert!(out.stdout.contains("git version"));
    let bounded =
        runner.run_with_timeout("git", &["--version"], Path::new("."), Duration::from_secs(5))?;
    assert!(bounded.success());
    let bounded_out = run_checked_with_timeout(
        &mut runner,
        "git",
        &["--version"],
        Path::new("."),
        Duration::from_secs(5),
    )?;
    assert!(bounded_out.contains("git version"));

    #[cfg(unix)]
    {
        let env_out = runner.run("env", &[], Path::new("."))?;
        assert!(env_out.success());
        assert!(
            !env_out.stdout.lines().any(|line| line.starts_with("CARGO_TARGET_DIR=")),
            "SystemCommandRunner must strip inherited CARGO_TARGET_DIR"
        );
    }

    let err = runner
        .run("symbiote-definitely-nonexistent-binary-xyz", &[], Path::new("."))
        .err()
        .ok_or("nonexistent binary should fail")?;
    assert!(err.contains("failed to spawn"));
    let bounded_err = run_checked_with_timeout(
        &mut runner,
        "symbiote-definitely-nonexistent-binary-xyz",
        &[],
        Path::new("."),
        Duration::from_secs(5),
    )
    .err()
    .ok_or("nonexistent binary with timeout should fail")?;
    assert!(bounded_err.contains("failed to spawn"));
    let timeout_err = runner
        .run_with_timeout(
            "/bin/sh",
            &[
                "-c",
                "printf 'stdout %s\\n' \"$1\"; printf 'stderr %s\\n' \"$2\" >&2; exec /bin/sleep 60",
                "sh",
                "https://x-access-token:ghp_stdout111@github.com/dkubb/symbiote.git?tok=q1",
                "https://github_pat_stderr222@github.com/dkubb/symbiote.git#frag2",
            ],
            Path::new("."),
            Duration::from_secs(5),
        )
        .err()
        .ok_or("timed-out runner command must fail")?;
    assert!(timeout_err.contains("time limit reached"), "unexpected timeout err: {timeout_err}");
    let (label_and_stdout, stderr_section) =
        timeout_err.split_once("\nstderr:\n").ok_or("missing stderr section in timeout error")?;
    let (_, stdout_section) = label_and_stdout
        .split_once("\nstdout:\n")
        .ok_or("missing stdout section in timeout error")?;
    assert!(
        stdout_section.contains("stdout https://<redacted>@github.com/dkubb/symbiote.git"),
        "expected redacted stdout line in: {stdout_section}"
    );
    assert!(
        stderr_section.contains("stderr https://<redacted>@github.com/dkubb/symbiote.git"),
        "expected redacted stderr line in: {stderr_section}"
    );
    assert!(
        !timeout_err.contains("ghp_stdout111"),
        "timeout error leaked stdout secret: {timeout_err}"
    );
    assert!(
        !timeout_err.contains("github_pat_stderr222"),
        "timeout error leaked stderr secret: {timeout_err}"
    );
    assert!(!timeout_err.contains("tok=q1"), "timeout error leaked query secret: {timeout_err}");
    assert!(!timeout_err.contains("frag2"), "timeout error leaked fragment secret: {timeout_err}");
    assert!(run(Path::new("."), &s(&[])).is_err());
    Ok(())
}

#[test]
fn run_with_runner_propagates_all_pipeline_and_sync_errors() {
    let pr_json = valid_pr_json(12, "main", "dkubb/add/xtask-merge-pr", HEAD_SHA, "");
    let pr_view_args: &[&str] = &["pr", "view", "12", "--json", PR_VIEW_JSON_FIELDS];

    // Bad args + spawn error (empty MockRunner returns Err).
    let mut empty = MockRunner::new(vec![]);
    assert!(run_and_print(Path::new("."), &s(&[]), &mut empty).is_err());
    assert!(run_with_runner(Path::new("."), &s(&["12"]), &mut empty).is_err());

    // Invalid PR JSON, repo view error, remote URL mismatches, api error, invalid rules JSON, readiness fail.
    let early_cases: Vec<Vec<(&str, &[&str], CommandOutput)>> = vec![
        vec![("gh", pr_view_args, ok_out("not-json"))],
        vec![
            ("gh", pr_view_args, ok_out(&pr_json)),
            ("gh", GH_REPO_VIEW, err_out(1, "", "gh repo fail")),
        ],
        vec![
            ("gh", pr_view_args, ok_out(&pr_json)),
            ("gh", GH_REPO_VIEW, ok_out("other/symbiote")),
        ],
        vec![
            ("gh", pr_view_args, ok_out(&pr_json)),
            ("gh", GH_REPO_VIEW, ok_out("dkubb/symbiote")),
            ("git", &["remote", "get-url", "--all", "origin"], err_out(1, "", "no remote")),
        ],
        vec![
            ("gh", pr_view_args, ok_out(&pr_json)),
            ("gh", GH_REPO_VIEW, ok_out("dkubb/symbiote")),
            ("git", &["remote", "get-url", "--all", "origin"], ok_out(REMOTE_URL)),
            (
                "git",
                &["remote", "get-url", "--push", "--all", "origin"],
                ok_out("https://github.com/other/symbiote.git\n"),
            ),
        ],
        vec![
            ("gh", pr_view_args, ok_out(&pr_json)),
            ("gh", GH_REPO_VIEW, ok_out("dkubb/symbiote")),
            ("git", &["remote", "get-url", "--all", "origin"], ok_out(REMOTE_URL)),
            ("git", &["remote", "get-url", "--push", "--all", "origin"], ok_out(REMOTE_URL)),
            (
                "gh",
                &["api", "--hostname", "github.com", "repos/dkubb/symbiote/rules/branches/main"],
                err_out(1, "", "api fail"),
            ),
        ],
        vec![
            ("gh", pr_view_args, ok_out(&pr_json)),
            ("gh", GH_REPO_VIEW, ok_out("dkubb/symbiote")),
            ("git", &["remote", "get-url", "--all", "origin"], ok_out(REMOTE_URL)),
            ("git", &["remote", "get-url", "--push", "--all", "origin"], ok_out(REMOTE_URL)),
            (
                "gh",
                &["api", "--hostname", "github.com", "repos/dkubb/symbiote/rules/branches/main"],
                ok_out("bad-json"),
            ),
        ],
        vec![
            ("gh", pr_view_args, ok_out(&pr_json)),
            ("gh", GH_REPO_VIEW, ok_out("dkubb/symbiote")),
            ("git", &["remote", "get-url", "--all", "origin"], ok_out(REMOTE_URL)),
            ("git", &["remote", "get-url", "--push", "--all", "origin"], ok_out(REMOTE_URL)),
            (
                "gh",
                &["api", "--hostname", "github.com", "repos/dkubb/symbiote/rules/branches/main"],
                ok_out(
                    r#"[{"type":"required_status_checks","parameters":{"required_status_checks":[{"context":"Unmet"}]}}]"#,
                ),
            ),
        ],
    ];
    for steps in early_cases {
        let mut runner = MockRunner::new(steps);
        assert!(run_with_runner(Path::new("."), &s(&["12"]), &mut runner).is_err());
    }
}

type MockStep<'a> = (&'a str, &'a [&'a str], CommandOutput);

#[test]
fn run_with_runner_propagates_fetch_errors() {
    let pr_json = valid_pr_json(12, "main", "dkubb/add/xtask-merge-pr", HEAD_SHA, "");
    let pr_view_args: &[&str] = &["pr", "view", "12", "--json", PR_VIEW_JSON_FIELDS];
    let prefix: Vec<MockStep<'_>> = vec![
        ("gh", pr_view_args, ok_out(&pr_json)),
        (
            "gh",
            &["repo", "view", "--json", "nameWithOwner", "--jq", ".nameWithOwner"],
            ok_out("dkubb/symbiote"),
        ),
        ("git", &["remote", "get-url", "--all", "origin"], ok_out(REMOTE_URL)),
        ("git", &["remote", "get-url", "--push", "--all", "origin"], ok_out(REMOTE_URL)),
        (
            "gh",
            &["api", "--hostname", "github.com", "repos/dkubb/symbiote/rules/branches/main"],
            ok_out("[]"),
        ),
    ];
    let base_fetched: Vec<MockStep<'_>> = vec![
        ("git", GIT_FETCH_MAIN, ok_out("")),
        ("git", &["rev-parse", "FETCH_HEAD"], ok_out(BASE_SHA)),
    ];
    let both_fetched: Vec<MockStep<'_>> = vec![
        ("git", GIT_FETCH_MAIN, ok_out("")),
        ("git", &["rev-parse", "FETCH_HEAD"], ok_out(BASE_SHA)),
        ("git", GIT_FETCH_PR12, ok_out("")),
        ("git", &["rev-parse", "FETCH_HEAD"], ok_out(HEAD_SHA)),
    ];
    let chains: Vec<(Vec<MockStep<'_>>, Vec<MockStep<'_>>)> = vec![
        (vec![], vec![("git", GIT_FETCH_MAIN, err_out(1, "", "f1"))]),
        (
            vec![("git", GIT_FETCH_MAIN, ok_out(""))],
            vec![("git", &["rev-parse", "FETCH_HEAD"], err_out(1, "", "rp1"))],
        ),
        (base_fetched.clone(), vec![("git", GIT_FETCH_PR12, err_out(1, "", "f2"))]),
        (
            base_fetched.clone(),
            vec![
                ("git", GIT_FETCH_PR12, ok_out("")),
                ("git", &["rev-parse", "FETCH_HEAD"], err_out(1, "", "rp2")),
            ],
        ),
        (
            base_fetched,
            vec![
                ("git", GIT_FETCH_PR12, ok_out("")),
                ("git", &["rev-parse", "FETCH_HEAD"], ok_out("bad-head-sha")),
            ],
        ),
        (both_fetched, vec![]),
    ];
    for (mid, tail) in chains {
        let mut steps = prefix.clone();
        steps.extend(mid);
        steps.extend(tail);
        let mut runner = MockRunner::new(steps);
        assert!(run_with_runner(Path::new("."), &s(&["12"]), &mut runner).is_err());
    }
}

#[test]
fn run_with_runner_propagates_push_error() -> Result<(), String> {
    let pr_json = valid_pr_json(12, "main", "dkubb/add/xtask-merge-pr", HEAD_SHA, "");
    let pr_view_args: &[&str] = &["pr", "view", "12", "--json", PR_VIEW_JSON_FIELDS];
    let base_lease = format!("--force-with-lease=refs/heads/main:{BASE_SHA}");
    let head_lease = format!("--force-with-lease=refs/heads/dkubb/add/xtask-merge-pr:{HEAD_SHA}");
    let base_refspec = format!("{HEAD_SHA}^{{commit}}:refs/heads/main");
    let head_refspec = format!("{HEAD_SHA}^{{commit}}:refs/heads/dkubb/add/xtask-merge-pr");
    let push_args = [
        "push",
        "--porcelain",
        "--atomic",
        "--no-follow-tags",
        base_lease.as_str(),
        head_lease.as_str(),
        "origin",
        base_refspec.as_str(),
        head_refspec.as_str(),
    ];
    let ls_ok = format!(
        "{BASE_SHA}\trefs/heads/main\n{HEAD_SHA}\trefs/pull/12/head\n{HEAD_SHA}\trefs/heads/dkubb/add/xtask-merge-pr\n"
    );
    let pat_stderr = "fatal: could not read Password for 'https://github_pat_secret999@github.com': terminal prompts disabled";
    for (push_resp, expected_needles) in [
        (None, vec!["unexpected command", "push"]),
        (Some(err_out(1, "", "rejected")), vec!["failed: rejected"]),
        (Some(err_out(1, "", pat_stderr)), vec!["https://<redacted>@github.com"]),
        (Some(err_out(1, "!\tref\t[rejected] (stale info)", "")), vec!["[rejected] (stale info)"]),
        (
            Some(err_out(1, "!\tref\t[rejected] (stale info)", "atomic push failed")),
            vec!["atomic push failed", "[rejected] (stale info)"],
        ),
        (
            Some(ok_out(&format!("To origin\n=\t{base_refspec}\t[up to date]\nDone\n"))),
            vec!["did not fast-forward"],
        ),
    ] {
        let mut push_fail_steps = merge_ff_prefix(&pr_json, pr_view_args);
        push_fail_steps.extend([
            ("git", GIT_REV_LIST_MERGES, ok_out("")),
            ("git", GIT_REV_LIST_RANGE, ok_out(HEAD_SHA)),
            ("gh", GH_BASE_CHECK_RUNS, ok_out(EMPTY_CHECK_RUNS_JSON)),
            ("gh", GH_BASE_STATUS, ok_out(EMPTY_STATUS_JSON)),
            ("git", GIT_LS_REMOTE_PR12, ok_out(&ls_ok)),
        ]);
        if let Some(resp) = push_resp {
            push_fail_steps.push(("git", &push_args[..], resp));
        }
        let mut push_fail_runner = MockRunner::new(push_fail_steps);
        let err = run_with_runner(Path::new("."), &s(&["12"]), &mut push_fail_runner)
            .err()
            .ok_or("push failure must be rejected")?;
        push_fail_runner.assert_drained();
        for needle in expected_needles {
            assert!(err.contains(needle), "expected `{needle}` in push error: {err}");
        }
        assert!(!err.contains("github_pat_secret999"), "push error leaked PAT: {err}");
        let (last_prog, last_args) =
            push_fail_runner.recorded.last().ok_or("expected recorded push command")?;
        assert_eq!(last_prog, "git");
        assert!(
            last_args.iter().any(|arg| arg == "push"),
            "last command must be `git push`, got: {last_args:?}"
        );
    }
    Ok(())
}

#[test]
fn run_with_runner_propagates_sync_errors_and_handles_detached_head() -> Result<(), String> {
    let pr_json = valid_pr_json(12, "main", "dkubb/add/xtask-merge-pr", HEAD_SHA, "");
    let pr_view_args: &[&str] = &["pr", "view", "12", "--json", PR_VIEW_JSON_FIELDS];
    let base_lease = format!("--force-with-lease=refs/heads/main:{BASE_SHA}");
    let head_lease = format!("--force-with-lease=refs/heads/dkubb/add/xtask-merge-pr:{HEAD_SHA}");
    let base_refspec = format!("{HEAD_SHA}^{{commit}}:refs/heads/main");
    let head_refspec = format!("{HEAD_SHA}^{{commit}}:refs/heads/dkubb/add/xtask-merge-pr");
    let push_args = [
        "push",
        "--porcelain",
        "--atomic",
        "--no-follow-tags",
        base_lease.as_str(),
        head_lease.as_str(),
        "origin",
        base_refspec.as_str(),
        head_refspec.as_str(),
    ];
    let pushed_prefix: Vec<MockStep<'_>> = vec![
        ("gh", pr_view_args, ok_out(&pr_json)),
        (
            "gh",
            &["repo", "view", "--json", "nameWithOwner", "--jq", ".nameWithOwner"],
            ok_out("dkubb/symbiote"),
        ),
        ("git", &["remote", "get-url", "--all", "origin"], ok_out(REMOTE_URL)),
        ("git", &["remote", "get-url", "--push", "--all", "origin"], ok_out(REMOTE_URL)),
        (
            "gh",
            &["api", "--hostname", "github.com", "repos/dkubb/symbiote/rules/branches/main"],
            ok_out("[]"),
        ),
        ("git", GIT_FETCH_MAIN, ok_out("")),
        ("git", &["rev-parse", "FETCH_HEAD"], ok_out(BASE_SHA)),
        ("git", GIT_FETCH_PR12, ok_out("")),
        ("git", &["rev-parse", "FETCH_HEAD"], ok_out(HEAD_SHA)),
        (
            "git",
            &["--no-replace-objects", "merge-base", "--is-ancestor", BASE_SHA, HEAD_SHA],
            ok_out(""),
        ),
        ("git", GIT_REV_LIST_MERGES, ok_out("")),
        ("git", GIT_REV_LIST_RANGE, ok_out(HEAD_SHA)),
        ("gh", GH_BASE_CHECK_RUNS, ok_out(EMPTY_CHECK_RUNS_JSON)),
        ("gh", GH_BASE_STATUS, ok_out(EMPTY_STATUS_JSON)),
        (
            "git",
            GIT_LS_REMOTE_PR12,
            ok_out(&format!(
                "{BASE_SHA}\trefs/heads/main\n{HEAD_SHA}\trefs/pull/12/head\n{HEAD_SHA}\trefs/heads/dkubb/add/xtask-merge-pr\n"
            )),
        ),
        ("git", &push_args, porcelain_ff(&base_refspec)),
    ];

    let sync_fail_tails: Vec<Vec<MockStep<'_>>> = vec![
        vec![("git", GIT_FETCH_PRUNE_ORIGIN, err_out(1, "", "prune"))],
        vec![("git", GIT_FETCH_PRUNE_ORIGIN, ok_out(""))],
        vec![
            ("git", GIT_FETCH_PRUNE_ORIGIN, ok_out("")),
            ("git", &["symbolic-ref", "--quiet", "--short", "HEAD"], ok_out("main\n")),
            ("git", &["status", "--porcelain"], err_out(1, "", "status")),
        ],
        vec![
            ("git", GIT_FETCH_PRUNE_ORIGIN, ok_out("")),
            ("git", &["symbolic-ref", "--quiet", "--short", "HEAD"], ok_out("main\n")),
            ("git", &["status", "--porcelain"], ok_out("")),
            ("git", &["merge", "--ff-only", HEAD_SHA], err_out(1, "", "ff")),
        ],
    ];
    for tail in sync_fail_tails {
        let mut steps = pushed_prefix.clone();
        steps.extend(tail);
        let mut runner = MockRunner::new(steps);
        assert!(run_with_runner(Path::new("."), &s(&["12"]), &mut runner).is_err());
    }

    let mut detached_steps = pushed_prefix;
    detached_steps.push(("git", GIT_FETCH_PRUNE_ORIGIN, ok_out("")));
    detached_steps.push((
        "git",
        &["symbolic-ref", "--quiet", "--short", "HEAD"],
        err_out(1, "", ""),
    ));
    let mut detached_runner = MockRunner::new(detached_steps);
    run_and_print(Path::new("."), &s(&["12"]), &mut detached_runner)?;
    detached_runner.assert_drained();
    Ok(())
}

#[test]
fn parsers_for_merge_parents_commit_lines_ls_remote_and_ancestor_checks_enforce_bounds()
-> Result<(), String> {
    let base_sha = FullGitSha::try_new(BASE_SHA.to_owned()).map_err(|e| e.to_string())?;
    let head_sha = FullGitSha::try_new(HEAD_SHA.to_owned()).map_err(|e| e.to_string())?;
    let feat_sha = FullGitSha::try_new(FEATURE_SHA.to_owned()).map_err(|e| e.to_string())?;

    let merges =
        parse_merge_parents_lines(&format!("\n  \n{HEAD_SHA} {BASE_SHA} {FEATURE_SHA}\n"))?;
    assert_eq!(merges, vec![(head_sha.clone(), vec![base_sha.clone(), feat_sha.clone()])]);
    assert!(parse_merge_parents_lines("").is_ok_and(|v| v.is_empty()));
    assert!(parse_merge_parents_lines("bad-sha").is_err());
    assert!(parse_merge_parents_lines(&format!("{HEAD_SHA} bad-parent")).is_err());
    assert!(parse_merge_parents_lines(&format!("{HEAD_SHA} {BASE_SHA}")).is_err());

    let commits = parse_commit_sha_lines(&format!("\n{HEAD_SHA}\n  \n{FEATURE_SHA}\n"))?;
    assert_eq!(commits, vec![head_sha, feat_sha]);
    assert!(parse_commit_sha_lines("bad").is_err());

    assert_eq!(
        validate_ancestor_commit_checks(&base_sha, EMPTY_CHECK_RUNS_JSON, EMPTY_STATUS_JSON, None)?,
        0
    );
    assert_eq!(
        validate_ancestor_commit_checks(
            &base_sha,
            PASSING_CHECK_RUNS_JSON,
            PASSING_STATUS_JSON,
            None,
        )?,
        2
    );
    Ok(())
}

#[test]
fn parse_pre_push_ls_remote_skips_unrelated_refs_and_rejects_malformed_lines() -> Result<(), String>
{
    let base_sha = FullGitSha::try_new(BASE_SHA.to_owned()).map_err(|e| e.to_string())?;
    let head_sha = FullGitSha::try_new(HEAD_SHA.to_owned()).map_err(|e| e.to_string())?;
    let pr_branch_ref = "refs/heads/dkubb/add/xtask-merge-pr";
    assert_eq!(
        parse_pre_push_ls_remote(
            &format!(
                "{BASE_SHA}\trefs/heads/main\r\n{HEAD_SHA}\trefs/pull/12/head\n{HEAD_SHA}\t{pr_branch_ref}\n{OTHER_SHA}\trefs/heads/topic/refs/heads/main\n{HEAD_SHA}\trefs/pull/12/head^{{}}\n"
            ),
            "refs/heads/main",
            "refs/pull/12/head",
            Some(pr_branch_ref),
        )?,
        ObservedPrePushRefs {
            base: Some(base_sha.clone()),
            pr_head: Some(head_sha.clone()),
            pr_branch: Some(head_sha.clone()),
        }
    );
    assert_eq!(
        parse_pre_push_ls_remote(
            &format!(
                "{}\trefs/pull/12/head\n{}\trefs/heads/main\n",
                HEAD_SHA.to_ascii_uppercase(),
                BASE_SHA.to_ascii_uppercase(),
            ),
            "refs/heads/main",
            "refs/pull/12/head",
            None,
        )?,
        ObservedPrePushRefs {
            base: Some(base_sha.clone()),
            pr_head: Some(head_sha.clone()),
            pr_branch: None,
        }
    );
    assert_eq!(
        parse_pre_push_ls_remote("", "refs/heads/main", "refs/pull/12/head", None)?,
        ObservedPrePushRefs { base: None, pr_head: None, pr_branch: None }
    );
    assert_eq!(
        parse_pre_push_ls_remote(
            &format!("{BASE_SHA}\trefs/heads/main\n{OTHER_SHA}\trefs/heads/main-backup\n"),
            "refs/heads/main",
            "refs/pull/12/head",
            None,
        )?,
        ObservedPrePushRefs { base: Some(base_sha.clone()), pr_head: None, pr_branch: None }
    );
    assert_eq!(
        parse_pre_push_ls_remote(
            &format!("{HEAD_SHA}\trefs/pull/12/head\n"),
            "refs/heads/main",
            "refs/pull/12/head",
            Some(pr_branch_ref),
        )?,
        ObservedPrePushRefs { base: None, pr_head: Some(head_sha.clone()), pr_branch: None }
    );
    let long_valid_ref = format!("refs/heads/{}/refs/heads/main", "a".repeat(4300));
    assert_eq!(
        parse_pre_push_ls_remote(
            &format!(
                "{BASE_SHA}\trefs/heads/main\r\n{HEAD_SHA}\trefs/pull/12/head\n{HEAD_SHA}\t{pr_branch_ref}\n{OTHER_SHA}\trefs/heads/é/refs/heads/main\n{OTHER_SHA}\trefs/heads/x\u{0085}/refs/heads/main\n{OTHER_SHA}\t{long_valid_ref}\n"
            ),
            "refs/heads/main",
            "refs/pull/12/head",
            Some(pr_branch_ref),
        )?,
        ObservedPrePushRefs {
            base: Some(base_sha),
            pr_head: Some(head_sha.clone()),
            pr_branch: Some(head_sha),
        }
    );
    Ok(())
}

#[test]
fn parse_pre_push_ls_remote_rejects_malformed_lines_and_invalid_refnames() {
    let pr_branch_ref = "refs/heads/dkubb/add/xtask-merge-pr";
    for malformed in [
        "\n".to_owned(),
        "   \n".to_owned(),
        format!("{BASE_SHA}\n"),
        format!("{BASE_SHA}\t\n"),
        format!("{BASE_SHA} refs/heads/main\n"),
        format!("{BASE_SHA}\t\trefs/heads/main\n"),
        format!(" {BASE_SHA}\trefs/heads/main\n"),
        format!("{BASE_SHA} \trefs/heads/main\n"),
        format!("{BASE_SHA}\t refs/heads/main\n"),
        format!("{BASE_SHA}\trefs/heads/main \n"),
        format!("{BASE_SHA}\trefs/heads/main  \r\n"),
        format!("{BASE_SHA}\trefs/heads/main\textra\n"),
        format!("{BASE_SHA}\t@\n"),
        format!("{BASE_SHA}\t/refs/heads/main\n"),
        format!("{BASE_SHA}\trefs/heads/main/\n"),
        format!("{BASE_SHA}\trefs/heads/main.\n"),
        format!("{BASE_SHA}\trefs/heads//main\n"),
        format!("{BASE_SHA}\trefs/heads/invalid..branch/refs/heads/main\n"),
        format!("{BASE_SHA}\trefs/heads/a@{{0}}\n"),
        format!("{BASE_SHA}\trefs/heads/a\x07b\n"),
        format!("{BASE_SHA}\trefs/heads/a~1\n"),
        format!("{BASE_SHA}\trefs/heads/a^1\n"),
        format!("{BASE_SHA}\trefs/heads/a:b\n"),
        format!("{BASE_SHA}\trefs/heads/a?b\n"),
        format!("{BASE_SHA}\trefs/heads/a*b\n"),
        format!("{BASE_SHA}\trefs/heads/a[b\n"),
        format!("{BASE_SHA}\trefs/heads/a\\b\n"),
        format!("{BASE_SHA}\trefs/heads/.hidden\n"),
        format!("{BASE_SHA}\trefs/heads/main.lock\n"),
        "bad-sha\trefs/heads/main\n".to_owned(),
        format!("{BASE_SHA}\trefs/heads/main\nbad-sha\trefs/pull/12/head\n"),
        format!("{BASE_SHA}\trefs/heads/main\nbad-sha\trefs/heads/topic/refs/heads/main\n"),
        format!("{BASE_SHA}\trefs/heads/main\n{OTHER_SHA}\trefs/heads/main\n"),
        format!("{HEAD_SHA}\trefs/pull/12/head\n{OTHER_SHA}\trefs/pull/12/head\n"),
        format!("{HEAD_SHA}\t{pr_branch_ref}\n{OTHER_SHA}\t{pr_branch_ref}\n"),
    ] {
        assert!(
            parse_pre_push_ls_remote(
                &malformed,
                "refs/heads/main",
                "refs/pull/12/head",
                Some(pr_branch_ref),
            )
            .is_err(),
            "expected malformed ls-remote output to fail: {malformed:?}"
        );
    }
}

#[test]
fn build_bound_push_args_covers_same_repo_and_fork_prs() -> Result<(), String> {
    let base_sha = FullGitSha::try_new(BASE_SHA.to_owned()).map_err(|e| e.to_string())?;
    let head_sha = FullGitSha::try_new(HEAD_SHA.to_owned()).map_err(|e| e.to_string())?;
    let remote = GitRemoteName::try_new("origin".to_owned()).map_err(|e| e.to_string())?;
    let base_br = GitBranchName::try_new("main".to_owned()).map_err(|e| e.to_string())?;
    let head_br =
        GitBranchName::try_new("dkubb/add/xtask-merge-pr".to_owned()).map_err(|e| e.to_string())?;
    let same_repo_push =
        build_bound_push_args(remote.as_str(), &base_br, &base_sha, &head_br, &head_sha, false);
    assert_eq!(
        same_repo_push,
        vec![
            "push".to_owned(),
            "--porcelain".to_owned(),
            "--atomic".to_owned(),
            "--no-follow-tags".to_owned(),
            format!("--force-with-lease=refs/heads/main:{BASE_SHA}"),
            format!("--force-with-lease=refs/heads/dkubb/add/xtask-merge-pr:{HEAD_SHA}"),
            "origin".to_owned(),
            format!("{HEAD_SHA}^{{commit}}:refs/heads/main"),
            format!("{HEAD_SHA}^{{commit}}:refs/heads/dkubb/add/xtask-merge-pr"),
        ]
    );
    let fork_push =
        build_bound_push_args(remote.as_str(), &base_br, &base_sha, &head_br, &head_sha, true);
    assert_eq!(
        fork_push,
        vec![
            "push".to_owned(),
            "--porcelain".to_owned(),
            "--no-follow-tags".to_owned(),
            format!("--force-with-lease=refs/heads/main:{BASE_SHA}"),
            "origin".to_owned(),
            format!("{HEAD_SHA}^{{commit}}:refs/heads/main"),
        ]
    );
    Ok(())
}

#[test]
fn pr_url_and_remote_url_slug_parsing_redact_secrets() -> Result<(), String> {
    for (raw, expected) in [
        (
            "https://x-access-token:ghp_secret123@github.com/dkubb/symbiote.git",
            "https://<redacted>@github.com/dkubb/symbiote.git",
        ),
        (
            "https://user:abc/ghp_secret123@github.com/dkubb/symbiote.git?private_token=tok2#frag",
            "https://<redacted>@github.com/dkubb/symbiote.git",
        ),
        (
            "https://github.com/dkubb/symbiote.git?private_token=ghp_secret123",
            "https://github.com/dkubb/symbiote.git",
        ),
        (
            "https://github.com/dkubb/symbiote.git?contact=dev@example.org&token=ghp_secret123",
            "https://<redacted>",
        ),
        ("https://user:ghp_secret123?x@github.com/dkubb/symbiote.git", "https://<redacted>"),
        ("https://user:ghp_secret123#x@github.com/dkubb/symbiote.git", "https://<redacted>"),
        (
            "https://user:ghp_secret123@github.com/dkubb/symbiote.git?contact=dev@example.org&token=marker",
            "https://<redacted>@github.com/dkubb/symbiote.git",
        ),
        ("https://github.com/dkubb/symbiote.git", "https://github.com/dkubb/symbiote.git"),
        (
            "remote.origin.url=https://user:ghp_secret123@github.com/dkubb/symbiote.git?tok=x",
            "remote.origin.url=https://<redacted>@github.com/dkubb/symbiote.git",
        ),
        ("git@github.com:dkubb/symbiote.git", "git@github.com:dkubb/symbiote.git"),
    ] {
        assert_eq!(redact_remote_url(raw), expected);
    }
    let long_signed_url = format!(
        "see https://github.com/dkubb/symbiote.git?pad={}&sig=ghp_secret123",
        "a".repeat(2500)
    );
    assert_eq!(redact_urls_in_text(&long_signed_url), "see https://github.com/dkubb/symbiote.git");
    assert_eq!(
        redact_urls_in_text(
            "fatal: could not read Password for 'https://github_pat_secret999@github.com': terminal prompts disabled\nsee https://user:ghp_secret123@github.com/dkubb/symbiote.git?tok=x#frag"
        ),
        "fatal: could not read Password for 'https://<redacted>@github.com': terminal prompts disabled\nsee https://<redacted>@github.com/dkubb/symbiote.git"
    );

    let snap = make_snapshot()?;
    verify_pr_url_matches_repo(&snap, "dkubb/symbiote")?;
    verify_pr_url_matches_repo(&snap, "DKUBB/SYMBIOTE")?;
    assert!(verify_pr_url_matches_repo(&snap, "other/symbiote").is_err());

    let fine_grained_pat_url =
        format!("https://github_pat_{}@github.com/dkubb/symbiote.git", "A".repeat(82));
    for good_url in [
        "https://github.com/dkubb/symbiote.git",
        "https://github.com/dkubb/symbiote",
        "https://github.com/DKUBB/SYMBIOTE.git/",
        "http://github.com/dkubb/symbiote.git",
        "git@github.com:dkubb/symbiote.git",
        "ssh://git@github.com/dkubb/symbiote.git",
        "ssh://git@github.com:22/dkubb/symbiote.git",
        "ssh://git@ssh.github.com:443/dkubb/symbiote.git",
        "https://x-access-token@github.com/dkubb/symbiote.git",
        "https://x-access-token:ghp_secret123@github.com/dkubb/symbiote.git",
        fine_grained_pat_url.as_str(),
    ] {
        assert_eq!(parse_github_repo_slug_from_url(good_url)?, "dkubb/symbiote");
    }
    for bad_url in [
        "/tmp/local/repo.git",
        "https://gitlab.com/dkubb/symbiote.git",
        "https://x-access-token:ghp_secret123@gitlab.com/dkubb/symbiote.git",
        "https://user:abc/ghp_secret123@github.com/dkubb/symbiote.git",
        "https://evil.example:443?@github.com/dkubb/symbiote.git",
        "https://evil.example:443#@github.com/dkubb/symbiote.git",
        "https://ssh.github.com:443/dkubb/symbiote.git",
        "ssh://git@ssh.github.com:22/dkubb/symbiote.git",
        "git@gitlab.com:dkubb/symbiote.git",
        "https://github.com/dkubb/.git",
        "https://github.com/dkubb/symbiote/extra.git",
        "git://github.com/dkubb/symbiote.git",
    ] {
        let err = parse_github_repo_slug_from_url(bad_url)
            .err()
            .ok_or_else(|| format!("expected remote URL `{bad_url}` to fail"))?;
        assert!(!err.contains("ghp_secret123"), "error leaked secret: {err}");
    }
    Ok(())
}

#[test]
fn remote_url_verification_enforces_single_url_and_redacts_secrets() -> Result<(), String> {
    let remote = GitRemoteName::try_new("origin".to_owned()).map_err(|e| e.to_string())?;
    let mut matching_remote = MockRunner::new(vec![
        ("git", &["remote", "get-url", "--all", "origin"], ok_out(REMOTE_URL)),
        ("git", &["remote", "get-url", "--push", "--all", "origin"], ok_out(REMOTE_URL)),
    ]);
    verify_remote_matches_gh_repo(&mut matching_remote, Path::new("."), &remote, "dkubb/symbiote")?;
    matching_remote.assert_drained();

    for (fetch_out, push_out, needle) in [
        (ok_out(""), ok_out(REMOTE_URL), "exactly one fetch URL"),
        (ok_out(" \n"), ok_out(REMOTE_URL), "leading or trailing whitespace"),
        (
            ok_out("https://github.com/dkubb/symbiote.git\r\r\n"),
            ok_out(REMOTE_URL),
            "leading or trailing whitespace",
        ),
        (
            ok_out("https://github.com/dkubb/symbiote.git\n \n"),
            ok_out(REMOTE_URL),
            "exactly one fetch URL",
        ),
        (
            ok_out("https://github.com/dkubb/symbiote.git\nhttps://github.com/dkubb/other.git\n"),
            ok_out(REMOTE_URL),
            "exactly one fetch URL",
        ),
        (ok_out(REMOTE_URL), ok_out(""), "exactly one push URL"),
        (ok_out(REMOTE_URL), ok_out(" \n"), "leading or trailing whitespace"),
        (
            ok_out(REMOTE_URL),
            ok_out("https://github.com/dkubb/symbiote.git\n \n"),
            "exactly one push URL",
        ),
        (
            ok_out("https://user:ghp_secret123@github.com/dkubb/symbiote.git\n"),
            ok_out("https://user:ghp_other456@github.com/other/symbiote.git\n"),
            "differs from push URL",
        ),
        (
            ok_out("/tmp/local.git\n"),
            ok_out("/tmp/local.git\n"),
            "does not point to a supported `github.com` repository",
        ),
        (
            ok_out("https://github.com/other/symbiote.git\n"),
            ok_out("https://github.com/other/symbiote.git\n"),
            "does not match GitHub repository",
        ),
        (ok_out(REMOTE_URL), err_out(1, "", "no pushurl"), "get-url --push"),
    ] {
        let mut bad_remote = MockRunner::new(vec![
            ("git", &["remote", "get-url", "--all", "origin"], fetch_out),
            ("git", &["remote", "get-url", "--push", "--all", "origin"], push_out),
        ]);
        let err = verify_remote_matches_gh_repo(
            &mut bad_remote,
            Path::new("."),
            &remote,
            "dkubb/symbiote",
        )
        .err()
        .ok_or("mismatched remote URL must fail")?;
        assert!(err.contains(needle), "unexpected error: {err}");
        assert!(!err.contains("ghp_secret123"), "error leaked fetch secret: {err}");
        assert!(!err.contains("ghp_other456"), "error leaked push secret: {err}");
    }
    Ok(())
}

#[test]
fn validate_ancestor_commit_checks_distinguishes_superseded_cancelled_from_failures()
-> Result<(), String> {
    let base_sha = FullGitSha::try_new(BASE_SHA.to_owned()).map_err(|e| e.to_string())?;
    let superseded_checks: BTreeSet<String> = ["CI Gate".to_owned()].into_iter().collect();
    // Cancelled run accepted ONLY when superseded by a later commit that passed that check.
    assert_eq!(
        validate_ancestor_commit_checks(
            &base_sha,
            r#"{"check_runs":[{"name":"CI Gate","status":"completed","conclusion":"cancelled"}]}"#,
            EMPTY_STATUS_JSON,
            Some(&superseded_checks),
        )?,
        1
    );
    // Cancelled run rejected when not superseded (e.g., on origin/<base>) or check not passed on descendant.
    assert!(
        validate_ancestor_commit_checks(
            &base_sha,
            r#"{"check_runs":[{"name":"CI Gate","status":"completed","conclusion":"cancelled"}]}"#,
            EMPTY_STATUS_JSON,
            None,
        )
        .is_err()
    );
    assert!(
        validate_ancestor_commit_checks(
            &base_sha,
            r#"{"check_runs":[{"name":"Other Gate","status":"completed","conclusion":"cancelled"}]}"#,
            EMPTY_STATUS_JSON,
            Some(&superseded_checks),
        )
        .is_err()
    );
    // Mixed cancelled + real failure MUST still block even when superseded checks passed.
    assert!(
        validate_ancestor_commit_checks(
            &base_sha,
            r#"{"check_runs":[{"name":"CI Gate","status":"completed","conclusion":"cancelled"},{"name":"Coverage Gate","status":"completed","conclusion":"failure"}]}"#,
            EMPTY_STATUS_JSON,
            Some(&superseded_checks),
        )
        .is_err()
    );
    assert!(validate_ancestor_commit_checks(&base_sha, "bad", EMPTY_STATUS_JSON, None).is_err());
    assert!(
        validate_ancestor_commit_checks(&base_sha, EMPTY_CHECK_RUNS_JSON, "bad", None).is_err()
    );
    assert!(
        validate_ancestor_commit_checks(
            &base_sha,
            r#"{"check_runs":[{"name":"CI Gate","status":"in_progress","conclusion":null}]}"#,
            EMPTY_STATUS_JSON,
            Some(&superseded_checks),
        )
        .is_err()
    );
    assert!(
        validate_ancestor_commit_checks(
            &base_sha,
            r#"{"check_runs":[{"name":"CI Gate","status":"completed","conclusion":"failure"}]}"#,
            EMPTY_STATUS_JSON,
            Some(&superseded_checks),
        )
        .is_err()
    );
    assert!(
        validate_ancestor_commit_checks(
            &base_sha,
            EMPTY_CHECK_RUNS_JSON,
            r#"{"statuses":[{"context":"Supply-Chain Gate","state":"pending"}]}"#,
            Some(&superseded_checks),
        )
        .is_err()
    );
    Ok(())
}

fn merge_ff_prefix<'a>(pr_json: &'a str, pr_view_args: &'a [&'a str]) -> Vec<MockStep<'a>> {
    vec![
        ("gh", pr_view_args, ok_out(pr_json)),
        (
            "gh",
            &["repo", "view", "--json", "nameWithOwner", "--jq", ".nameWithOwner"],
            ok_out("dkubb/symbiote"),
        ),
        ("git", &["remote", "get-url", "--all", "origin"], ok_out(REMOTE_URL)),
        ("git", &["remote", "get-url", "--push", "--all", "origin"], ok_out(REMOTE_URL)),
        (
            "gh",
            &["api", "--hostname", "github.com", "repos/dkubb/symbiote/rules/branches/main"],
            ok_out("[]"),
        ),
        ("git", GIT_FETCH_MAIN, ok_out("")),
        ("git", &["rev-parse", "FETCH_HEAD"], ok_out(BASE_SHA)),
        ("git", GIT_FETCH_PR12, ok_out("")),
        ("git", &["rev-parse", "FETCH_HEAD"], ok_out(HEAD_SHA)),
        (
            "git",
            &["--no-replace-objects", "merge-base", "--is-ancestor", BASE_SHA, HEAD_SHA],
            ok_out(""),
        ),
    ]
}

#[test]
fn run_with_runner_enforces_minimal_dag_merge_topology() -> Result<(), String> {
    let pr_json = valid_pr_json(12, "main", "dkubb/add/xtask-merge-pr", HEAD_SHA, "");
    let pr_view_args: &[&str] = &["pr", "view", "12", "--json", PR_VIEW_JSON_FIELDS];
    let ff_prefix = merge_ff_prefix(&pr_json, pr_view_args);

    // 1. Valid non-redundant merge commit HEAD [BASE_SHA, FEATURE_SHA] passes dry-run.
    let mut valid_merge_steps = ff_prefix.clone();
    let valid_tail: Vec<MockStep<'_>> = vec![
        ("git", GIT_REV_LIST_MERGES, ok_out(&format!("{HEAD_SHA} {BASE_SHA} {FEATURE_SHA}\n"))),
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
        ("git", GIT_REV_LIST_RANGE, ok_out(&format!("{HEAD_SHA}\n{FEATURE_SHA}\n"))),
        ("gh", GH_BASE_CHECK_RUNS, ok_out(PASSING_CHECK_RUNS_JSON)),
        ("gh", GH_BASE_STATUS, ok_out(PASSING_STATUS_JSON)),
        (
            "gh",
            &["api", "--hostname", "github.com", FEATURE_CHECK_RUNS_API],
            ok_out(PASSING_CHECK_RUNS_JSON),
        ),
        ("gh", &["api", "--hostname", "github.com", FEATURE_STATUS_API], ok_out(EMPTY_STATUS_JSON)),
    ];
    valid_merge_steps.extend(valid_tail);
    let mut valid_merge_runner = MockRunner::new(valid_merge_steps);
    let outcome =
        run_with_runner(Path::new("."), &s(&["12", "--dry-run"]), &mut valid_merge_runner)?;
    valid_merge_runner.assert_drained();
    assert!(outcome.dry_run);

    // 2. Valid non-HEAD interior merge commit does not require parent_1 == BASE_SHA.
    let mut interior_merge_steps = ff_prefix.clone();
    let interior_tail: Vec<MockStep<'_>> = vec![
        ("git", GIT_REV_LIST_MERGES, ok_out(&format!("{FEATURE_SHA} {OTHER_SHA} {BASE_SHA}\n"))),
        (
            "git",
            &["--no-replace-objects", "merge-base", "--is-ancestor", OTHER_SHA, BASE_SHA],
            err_out(1, "", ""),
        ),
        (
            "git",
            &["--no-replace-objects", "merge-base", "--is-ancestor", BASE_SHA, OTHER_SHA],
            err_out(1, "", ""),
        ),
        ("git", GIT_REV_LIST_RANGE, ok_out(&format!("{HEAD_SHA}\n"))),
        ("gh", GH_BASE_CHECK_RUNS, ok_out(EMPTY_CHECK_RUNS_JSON)),
        ("gh", GH_BASE_STATUS, ok_out(EMPTY_STATUS_JSON)),
    ];
    interior_merge_steps.extend(interior_tail);
    let mut interior_runner = MockRunner::new(interior_merge_steps);
    drop(run_with_runner(Path::new("."), &s(&["12", "--dry-run"]), &mut interior_runner)?);
    interior_runner.assert_drained();

    // 3. Rejects redundant merge commit (parent_1 ancestor of parent_2).
    let mut redundant_steps = ff_prefix.clone();
    let redundant_tail: Vec<MockStep<'_>> = vec![
        ("git", GIT_REV_LIST_MERGES, ok_out(&format!("{HEAD_SHA} {BASE_SHA} {FEATURE_SHA}\n"))),
        (
            "git",
            &["--no-replace-objects", "merge-base", "--is-ancestor", BASE_SHA, FEATURE_SHA],
            ok_out(""),
        ),
    ];
    redundant_steps.extend(redundant_tail);
    let mut redundant_runner = MockRunner::new(redundant_steps);
    let err = run_with_runner(Path::new("."), &s(&["12", "--dry-run"]), &mut redundant_runner)
        .err()
        .ok_or("redundant merge must fail")?;
    assert!(err.contains("redundant merge commit"));

    // 4. Rejects reversed foxtrot merge HEAD ([FEATURE_SHA, BASE_SHA]).
    let mut foxtrot_steps = ff_prefix;
    let foxtrot_tail: Vec<MockStep<'_>> = vec![
        ("git", GIT_REV_LIST_MERGES, ok_out(&format!("{HEAD_SHA} {FEATURE_SHA} {BASE_SHA}\n"))),
        (
            "git",
            &["--no-replace-objects", "merge-base", "--is-ancestor", FEATURE_SHA, BASE_SHA],
            err_out(1, "", ""),
        ),
        (
            "git",
            &["--no-replace-objects", "merge-base", "--is-ancestor", BASE_SHA, FEATURE_SHA],
            err_out(1, "", ""),
        ),
    ];
    foxtrot_steps.extend(foxtrot_tail);
    let mut foxtrot_runner = MockRunner::new(foxtrot_steps);
    let err = run_with_runner(Path::new("."), &s(&["12", "--dry-run"]), &mut foxtrot_runner)
        .err()
        .ok_or("foxtrot merge must fail")?;
    assert!(err.contains("first parent"));
    Ok(())
}

#[test]
fn run_with_runner_enforces_ancestor_ci_unchanged_base_and_error_paths() -> Result<(), String> {
    let pr_json = valid_pr_json(12, "main", "dkubb/add/xtask-merge-pr", HEAD_SHA, "");
    let pr_view_args: &[&str] = &["pr", "view", "12", "--json", PR_VIEW_JSON_FIELDS];
    let ff_prefix = merge_ff_prefix(&pr_json, pr_view_args);

    // 1. Accepts superseded cancelled ancestor inside base..HEAD when HEAD passed all required checks.
    let mut cancelled_superseded = ff_prefix.clone();
    let cancelled_superseded_tail: Vec<MockStep<'_>> = vec![
        ("git", GIT_REV_LIST_MERGES, ok_out("")),
        ("git", GIT_REV_LIST_RANGE, ok_out(&format!("{HEAD_SHA}\n{FEATURE_SHA}\n"))),
        ("gh", GH_BASE_CHECK_RUNS, ok_out(PASSING_CHECK_RUNS_JSON)),
        ("gh", GH_BASE_STATUS, ok_out(EMPTY_STATUS_JSON)),
        (
            "gh",
            &["api", "--hostname", "github.com", FEATURE_CHECK_RUNS_API],
            ok_out(
                r#"{"check_runs":[{"name":"CI Gate","status":"completed","conclusion":"cancelled"}]}"#,
            ),
        ),
        ("gh", &["api", "--hostname", "github.com", FEATURE_STATUS_API], ok_out(EMPTY_STATUS_JSON)),
    ];
    cancelled_superseded.extend(cancelled_superseded_tail);
    let mut cancelled_superseded_runner = MockRunner::new(cancelled_superseded);
    let outcome = run_with_runner(
        Path::new("."),
        &s(&["12", "--dry-run"]),
        &mut cancelled_superseded_runner,
    )?;
    cancelled_superseded_runner.assert_drained();
    assert!(outcome.dry_run);

    // 2. Rejects cancelled check run on origin/<base> itself (never superseded by PR head).
    let mut cancelled_base = ff_prefix.clone();
    let cancelled_base_tail: Vec<MockStep<'_>> = vec![
        ("git", GIT_REV_LIST_MERGES, ok_out("")),
        ("git", GIT_REV_LIST_RANGE, ok_out(HEAD_SHA)),
        (
            "gh",
            GH_BASE_CHECK_RUNS,
            ok_out(
                r#"{"check_runs":[{"name":"CI Gate","status":"completed","conclusion":"cancelled"}]}"#,
            ),
        ),
        ("gh", GH_BASE_STATUS, ok_out(EMPTY_STATUS_JSON)),
    ];
    cancelled_base.extend(cancelled_base_tail);
    let mut cancelled_base_runner = MockRunner::new(cancelled_base);
    let err = run_with_runner(Path::new("."), &s(&["12", "--dry-run"]), &mut cancelled_base_runner)
        .err()
        .ok_or("cancelled base build must fail")?;
    assert!(err.contains("cancelled"));

    // 3. Rejects still-running ancestor build on FEATURE_SHA.
    let mut running_ancestor = ff_prefix;
    let running_tail: Vec<MockStep<'_>> = vec![
        ("git", GIT_REV_LIST_MERGES, ok_out("")),
        ("git", GIT_REV_LIST_RANGE, ok_out(&format!("{HEAD_SHA}\n{FEATURE_SHA}\n"))),
        ("gh", GH_BASE_CHECK_RUNS, ok_out(EMPTY_CHECK_RUNS_JSON)),
        ("gh", GH_BASE_STATUS, ok_out(EMPTY_STATUS_JSON)),
        (
            "gh",
            &["api", "--hostname", "github.com", FEATURE_CHECK_RUNS_API],
            ok_out(
                r#"{"check_runs":[{"name":"CI Gate","status":"in_progress","conclusion":null}]}"#,
            ),
        ),
        ("gh", &["api", "--hostname", "github.com", FEATURE_STATUS_API], ok_out(EMPTY_STATUS_JSON)),
    ];
    running_ancestor.extend(running_tail);
    let mut running_ancestor_runner = MockRunner::new(running_ancestor);
    let err =
        run_with_runner(Path::new("."), &s(&["12", "--dry-run"]), &mut running_ancestor_runner)
            .err()
            .ok_or("still-running ancestor build must fail")?;
    assert!(err.contains("in_progress"));
    Ok(())
}

#[test]
fn run_with_runner_rejects_legacy_status_context_superseding_ancestor_check_run()
-> Result<(), String> {
    let pr_view_args: &[&str] = &["pr", "view", "12", "--json", PR_VIEW_JSON_FIELDS];
    let legacy_mc_head_pr = format!(
        r#"{{
            "number": 12,
            "url": "https://github.com/dkubb/symbiote/pull/12",
            "state": "OPEN",
            "isDraft": false,
            "isCrossRepository": false,
            "baseRefName": "main",
            "headRefName": "dkubb/add/xtask-merge-pr",
            "headRefOid": "{HEAD_SHA}",
            "mergeable": "MERGEABLE",
            "mergeStateStatus": "CLEAN",
            "reviewDecision": "",
            "statusCheckRollup": [
                {{"__typename": "CheckRun", "name": "CI Gate", "status": "COMPLETED", "conclusion": "SUCCESS"}},
                {{"__typename": "StatusContext", "context": "Merge Conflict Gate", "state": "SUCCESS"}}
            ]
        }}"#
    );
    let mut legacy_mc_steps = merge_ff_prefix(&legacy_mc_head_pr, pr_view_args);
    let legacy_tail: Vec<MockStep<'_>> = vec![
        ("git", GIT_REV_LIST_MERGES, ok_out("")),
        ("git", GIT_REV_LIST_RANGE, ok_out(&format!("{HEAD_SHA}\n{FEATURE_SHA}\n"))),
        ("gh", GH_BASE_CHECK_RUNS, ok_out(EMPTY_CHECK_RUNS_JSON)),
        ("gh", GH_BASE_STATUS, ok_out(EMPTY_STATUS_JSON)),
        (
            "gh",
            &["api", "--hostname", "github.com", FEATURE_CHECK_RUNS_API],
            ok_out(
                r#"{"check_runs":[{"name":"Merge Conflict Gate","status":"completed","conclusion":"skipped"}]}"#,
            ),
        ),
        ("gh", &["api", "--hostname", "github.com", FEATURE_STATUS_API], ok_out(EMPTY_STATUS_JSON)),
    ];
    legacy_mc_steps.extend(legacy_tail);
    let mut legacy_mc_runner = MockRunner::new(legacy_mc_steps);
    let legacy_err =
        run_with_runner(Path::new("."), &s(&["12", "--dry-run"]), &mut legacy_mc_runner)
            .err()
            .ok_or("legacy StatusContext must not supersede ancestor CheckRun")?;
    legacy_mc_runner.assert_drained();
    assert!(legacy_err.contains("ancestor commit"));
    assert!(legacy_err.contains("Merge Conflict Gate"));
    Ok(())
}

#[test]
fn run_with_runner_rejects_failed_ancestor_and_base_drift() -> Result<(), String> {
    let pr_json = valid_pr_json(12, "main", "dkubb/add/xtask-merge-pr", HEAD_SHA, "");
    let pr_view_args: &[&str] = &["pr", "view", "12", "--json", PR_VIEW_JSON_FIELDS];
    let ff_prefix = merge_ff_prefix(&pr_json, pr_view_args);

    // 4. Rejects failing ancestor build on FEATURE_SHA even when HEAD passed.
    let mut failing_ancestor = ff_prefix.clone();
    let failing_tail: Vec<MockStep<'_>> = vec![
        ("git", GIT_REV_LIST_MERGES, ok_out("")),
        ("git", GIT_REV_LIST_RANGE, ok_out(&format!("{HEAD_SHA}\n{FEATURE_SHA}\n"))),
        ("gh", GH_BASE_CHECK_RUNS, ok_out(EMPTY_CHECK_RUNS_JSON)),
        ("gh", GH_BASE_STATUS, ok_out(EMPTY_STATUS_JSON)),
        (
            "gh",
            &["api", "--hostname", "github.com", FEATURE_CHECK_RUNS_API],
            ok_out(
                r#"{"check_runs":[{"name":"CI Gate","status":"completed","conclusion":"failure"}]}"#,
            ),
        ),
        ("gh", &["api", "--hostname", "github.com", FEATURE_STATUS_API], ok_out(EMPTY_STATUS_JSON)),
    ];
    failing_ancestor.extend(failing_tail);
    let mut failing_ancestor_runner = MockRunner::new(failing_ancestor);
    let err =
        run_with_runner(Path::new("."), &s(&["12", "--dry-run"]), &mut failing_ancestor_runner)
            .err()
            .ok_or("failing ancestor build must fail")?;
    assert!(err.contains("all ancestor builds must pass"));

    // 5. Rejects remote base branch drift right before push.
    let mut base_moved_steps = ff_prefix;
    let moved_tail: Vec<MockStep<'_>> = vec![
        ("git", GIT_REV_LIST_MERGES, ok_out("")),
        ("git", GIT_REV_LIST_RANGE, ok_out(HEAD_SHA)),
        ("gh", GH_BASE_CHECK_RUNS, ok_out(EMPTY_CHECK_RUNS_JSON)),
        ("gh", GH_BASE_STATUS, ok_out(EMPTY_STATUS_JSON)),
        (
            "git",
            GIT_LS_REMOTE_PR12,
            ok_out(&format!(
                "{OTHER_SHA}\trefs/heads/main\n{HEAD_SHA}\trefs/pull/12/head\n{HEAD_SHA}\trefs/heads/dkubb/add/xtask-merge-pr\n"
            )),
        ),
    ];
    base_moved_steps.extend(moved_tail);
    let mut base_moved_runner = MockRunner::new(base_moved_steps);
    let err = run_with_runner(Path::new("."), &s(&["12"]), &mut base_moved_runner)
        .err()
        .ok_or("base drift before push must fail")?;
    assert!(err.contains("PR #12 base"));
    assert!(err.contains("moved from"));
    assert!(err.contains(BASE_SHA));
    assert!(err.contains(OTHER_SHA));
    assert!(err.contains("before you push."));
    Ok(())
}

#[test]
fn run_with_runner_rejects_missing_or_replaced_pre_push_refs() -> Result<(), String> {
    let pr_json = valid_pr_json(12, "main", "dkubb/add/xtask-merge-pr", HEAD_SHA, "");
    let pr_view_args: &[&str] = &["pr", "view", "12", "--json", PR_VIEW_JSON_FIELDS];
    let ff_prefix = merge_ff_prefix(&pr_json, pr_view_args);
    let ls_args: &[&str] = GIT_LS_REMOTE_PR12;

    // 1. Rejects missing remote base ref when only PR head and branch are returned.
    let mut base_missing_steps = ff_prefix.clone();
    let base_missing_tail: Vec<MockStep<'_>> = vec![
        ("git", GIT_REV_LIST_MERGES, ok_out("")),
        ("git", GIT_REV_LIST_RANGE, ok_out(HEAD_SHA)),
        ("gh", GH_BASE_CHECK_RUNS, ok_out(EMPTY_CHECK_RUNS_JSON)),
        ("gh", GH_BASE_STATUS, ok_out(EMPTY_STATUS_JSON)),
        (
            "git",
            ls_args,
            ok_out(&format!(
                "{HEAD_SHA}\trefs/pull/12/head\n{HEAD_SHA}\trefs/heads/dkubb/add/xtask-merge-pr\n"
            )),
        ),
    ];
    base_missing_steps.extend(base_missing_tail);
    let mut base_missing_runner = MockRunner::new(base_missing_steps);
    let err = run_with_runner(Path::new("."), &s(&["12"]), &mut base_missing_runner)
        .err()
        .ok_or("missing base ref before push must fail")?;
    assert!(err.contains("PR #12 base"));
    assert!(err.contains("no ref"));
    assert!(err.contains("refs/heads/main"));

    // 2. Rejects missing PR head ref when only remote base and branch are returned.
    let mut head_missing_steps = ff_prefix.clone();
    let head_missing_tail: Vec<MockStep<'_>> = vec![
        ("git", GIT_REV_LIST_MERGES, ok_out("")),
        ("git", GIT_REV_LIST_RANGE, ok_out(HEAD_SHA)),
        ("gh", GH_BASE_CHECK_RUNS, ok_out(EMPTY_CHECK_RUNS_JSON)),
        ("gh", GH_BASE_STATUS, ok_out(EMPTY_STATUS_JSON)),
        (
            "git",
            ls_args,
            ok_out(&format!(
                "{BASE_SHA}\trefs/heads/main\n{HEAD_SHA}\trefs/heads/dkubb/add/xtask-merge-pr\n"
            )),
        ),
    ];
    head_missing_steps.extend(head_missing_tail);
    let mut head_missing_runner = MockRunner::new(head_missing_steps);
    let err = run_with_runner(Path::new("."), &s(&["12"]), &mut head_missing_runner)
        .err()
        .ok_or("missing PR head ref before push must fail")?;
    assert!(err.contains("no ref"));
    assert!(err.contains("refs/pull/12/head"));

    // 3. Rejects replaced PR head right before push with actionable guidance.
    let mut head_moved_steps = ff_prefix.clone();
    let head_moved_tail: Vec<MockStep<'_>> = vec![
        ("git", GIT_REV_LIST_MERGES, ok_out("")),
        ("git", GIT_REV_LIST_RANGE, ok_out(HEAD_SHA)),
        ("gh", GH_BASE_CHECK_RUNS, ok_out(EMPTY_CHECK_RUNS_JSON)),
        ("gh", GH_BASE_STATUS, ok_out(EMPTY_STATUS_JSON)),
        (
            "git",
            ls_args,
            ok_out(&format!(
                "{BASE_SHA}\trefs/heads/main\n{OTHER_SHA}\trefs/pull/12/head\n{HEAD_SHA}\trefs/heads/dkubb/add/xtask-merge-pr\n"
            )),
        ),
    ];
    head_moved_steps.extend(head_moved_tail);
    let mut head_moved_runner = MockRunner::new(head_moved_steps);
    let err = run_with_runner(Path::new("."), &s(&["12"]), &mut head_moved_runner)
        .err()
        .ok_or("PR head drift before push must fail")?;
    assert!(err.contains("has a new head"));
    assert!(err.contains(OTHER_SHA));
    assert!(err.contains(HEAD_SHA));
    assert!(err.contains(
        "When its checks pass, run `cargo xtask merge-pr 12 --base main --remote origin` again."
    ));
    Ok(())
}

#[test]
fn run_with_runner_enforces_pr_branch_ref_and_fork_base_only_lease() -> Result<(), String> {
    let pr_json = valid_pr_json(12, "main", "dkubb/add/xtask-merge-pr", HEAD_SHA, "");
    let pr_view_args: &[&str] = &["pr", "view", "12", "--json", PR_VIEW_JSON_FIELDS];
    let ff_prefix = merge_ff_prefix(&pr_json, pr_view_args);
    let ls_args: &[&str] = GIT_LS_REMOTE_PR12;

    // 1. Rejects missing same-repository PR branch ref before push (never recreates it).
    let mut branch_missing_steps = ff_prefix.clone();
    let branch_missing_tail: Vec<MockStep<'_>> = vec![
        ("git", GIT_REV_LIST_MERGES, ok_out("")),
        ("git", GIT_REV_LIST_RANGE, ok_out(HEAD_SHA)),
        ("gh", GH_BASE_CHECK_RUNS, ok_out(EMPTY_CHECK_RUNS_JSON)),
        ("gh", GH_BASE_STATUS, ok_out(EMPTY_STATUS_JSON)),
        (
            "git",
            ls_args,
            ok_out(&format!("{BASE_SHA}\trefs/heads/main\n{HEAD_SHA}\trefs/pull/12/head\n")),
        ),
    ];
    branch_missing_steps.extend(branch_missing_tail);
    let mut branch_missing_runner = MockRunner::new(branch_missing_steps);
    let err = run_with_runner(Path::new("."), &s(&["12"]), &mut branch_missing_runner)
        .err()
        .ok_or("missing PR branch ref before push must fail")?;
    assert!(err.contains("PR #12 branch"));
    assert!(err.contains("no ref"));
    assert!(err.contains("refs/heads/dkubb/add/xtask-merge-pr"));

    // 2. Rejects moved same-repository PR branch ref before push.
    let mut branch_moved_steps = ff_prefix;
    let branch_moved_tail: Vec<MockStep<'_>> = vec![
        ("git", GIT_REV_LIST_MERGES, ok_out("")),
        ("git", GIT_REV_LIST_RANGE, ok_out(HEAD_SHA)),
        ("gh", GH_BASE_CHECK_RUNS, ok_out(EMPTY_CHECK_RUNS_JSON)),
        ("gh", GH_BASE_STATUS, ok_out(EMPTY_STATUS_JSON)),
        (
            "git",
            ls_args,
            ok_out(&format!(
                "{BASE_SHA}\trefs/heads/main\n{HEAD_SHA}\trefs/pull/12/head\n{OTHER_SHA}\trefs/heads/dkubb/add/xtask-merge-pr\n"
            )),
        ),
    ];
    branch_moved_steps.extend(branch_moved_tail);
    let mut branch_moved_runner = MockRunner::new(branch_moved_steps);
    let err = run_with_runner(Path::new("."), &s(&["12"]), &mut branch_moved_runner)
        .err()
        .ok_or("moved PR branch ref before push must fail")?;
    assert!(err.contains("PR #12 branch"));
    assert!(err.contains("moved from"));
    assert!(err.contains(OTHER_SHA));

    // 3. Fork PR (isCrossRepository = true) queries only base + refs/pull/12/head and uses base-only lease.
    let fork_pr_json = valid_pr_json_with_cross_repo(12, "main", "main", HEAD_SHA, "", true);
    let base_lease = format!("--force-with-lease=refs/heads/main:{BASE_SHA}");
    let base_refspec = format!("{HEAD_SHA}^{{commit}}:refs/heads/main");
    let fork_push_args = [
        "push",
        "--porcelain",
        "--no-follow-tags",
        base_lease.as_str(),
        "origin",
        base_refspec.as_str(),
    ];
    let mut fork_steps = merge_ff_prefix(&fork_pr_json, pr_view_args);
    let fork_tail: Vec<MockStep<'_>> = vec![
        ("git", GIT_REV_LIST_MERGES, ok_out("")),
        ("git", GIT_REV_LIST_RANGE, ok_out(HEAD_SHA)),
        ("gh", GH_BASE_CHECK_RUNS, ok_out(EMPTY_CHECK_RUNS_JSON)),
        ("gh", GH_BASE_STATUS, ok_out(EMPTY_STATUS_JSON)),
        (
            "git",
            &["ls-remote", "origin", "refs/heads/main", "refs/pull/12/head"],
            ok_out(&format!("{BASE_SHA}\trefs/heads/main\n{HEAD_SHA}\trefs/pull/12/head\n")),
        ),
        ("git", &fork_push_args, porcelain_ff(&base_refspec)),
        ("git", GIT_FETCH_PRUNE_ORIGIN, ok_out("")),
        ("git", &["symbolic-ref", "--quiet", "--short", "HEAD"], err_out(1, "", "")),
    ];
    fork_steps.extend(fork_tail);
    let mut fork_runner = MockRunner::new(fork_steps);
    let fork_outcome = run_with_runner(Path::new("."), &s(&["12"]), &mut fork_runner)?;
    fork_runner.assert_drained();
    assert!(fork_outcome.is_cross_repository);
    Ok(())
}

#[test]
fn run_with_runner_propagates_topology_ancestor_and_ls_remote_errors() {
    let pr_json = valid_pr_json(12, "main", "dkubb/add/xtask-merge-pr", HEAD_SHA, "");
    let pr_view_args: &[&str] = &["pr", "view", "12", "--json", PR_VIEW_JSON_FIELDS];
    let ff_prefix = merge_ff_prefix(&pr_json, pr_view_args);
    let ls_args: &[&str] = GIT_LS_REMOTE_PR12;
    let error_tails: Vec<Vec<MockStep<'_>>> = vec![
        vec![("git", GIT_REV_LIST_MERGES, err_out(1, "", "e"))],
        vec![("git", GIT_REV_LIST_MERGES, ok_out("bad"))],
        vec![
            ("git", GIT_REV_LIST_MERGES, ok_out(&format!("{HEAD_SHA} {BASE_SHA} {FEATURE_SHA}\n"))),
            (
                "git",
                &["--no-replace-objects", "merge-base", "--is-ancestor", BASE_SHA, FEATURE_SHA],
                err_out(128, "", "e"),
            ),
        ],
        vec![
            ("git", GIT_REV_LIST_MERGES, ok_out("")),
            ("git", GIT_REV_LIST_RANGE, err_out(1, "", "rev-list fail")),
        ],
        vec![
            ("git", GIT_REV_LIST_MERGES, ok_out("")),
            ("git", GIT_REV_LIST_RANGE, ok_out("not-a-sha")),
        ],
        vec![
            ("git", GIT_REV_LIST_MERGES, ok_out("")),
            ("git", GIT_REV_LIST_RANGE, ok_out(HEAD_SHA)),
            ("gh", GH_BASE_CHECK_RUNS, err_out(1, "", "runs fail")),
        ],
        vec![
            ("git", GIT_REV_LIST_MERGES, ok_out("")),
            ("git", GIT_REV_LIST_RANGE, ok_out(HEAD_SHA)),
            ("gh", GH_BASE_CHECK_RUNS, ok_out(EMPTY_CHECK_RUNS_JSON)),
            ("gh", GH_BASE_STATUS, err_out(1, "", "status fail")),
        ],
        vec![
            ("git", GIT_REV_LIST_MERGES, ok_out("")),
            ("git", GIT_REV_LIST_RANGE, ok_out(HEAD_SHA)),
            ("gh", GH_BASE_CHECK_RUNS, ok_out(EMPTY_CHECK_RUNS_JSON)),
            ("gh", GH_BASE_STATUS, ok_out(EMPTY_STATUS_JSON)),
            ("git", ls_args, err_out(1, "", "ls fail")),
        ],
        vec![
            ("git", GIT_REV_LIST_MERGES, ok_out("")),
            ("git", GIT_REV_LIST_RANGE, ok_out(HEAD_SHA)),
            ("gh", GH_BASE_CHECK_RUNS, ok_out(EMPTY_CHECK_RUNS_JSON)),
            ("gh", GH_BASE_STATUS, ok_out(EMPTY_STATUS_JSON)),
            ("git", ls_args, ok_out("")),
        ],
        vec![
            ("git", GIT_REV_LIST_MERGES, ok_out("")),
            ("git", GIT_REV_LIST_RANGE, ok_out(HEAD_SHA)),
            ("gh", GH_BASE_CHECK_RUNS, ok_out(EMPTY_CHECK_RUNS_JSON)),
            ("gh", GH_BASE_STATUS, ok_out(EMPTY_STATUS_JSON)),
            ("git", ls_args, ok_out(&format!("{BASE_SHA}\trefs/heads/other\n"))),
        ],
        vec![
            ("git", GIT_REV_LIST_MERGES, ok_out("")),
            ("git", GIT_REV_LIST_RANGE, ok_out(HEAD_SHA)),
            ("gh", GH_BASE_CHECK_RUNS, ok_out(EMPTY_CHECK_RUNS_JSON)),
            ("gh", GH_BASE_STATUS, ok_out(EMPTY_STATUS_JSON)),
            ("git", ls_args, ok_out("not-a-sha\trefs/heads/main\n")),
        ],
    ];
    for tail in error_tails {
        let mut steps = ff_prefix.clone();
        steps.extend(tail);
        let mut runner = MockRunner::new(steps);
        assert!(run_with_runner(Path::new("."), &s(&["12"]), &mut runner).is_err());
    }
}

#[path = "merge_pr/feature_head_ci.rs"]
mod feature_head_ci;
#[path = "merge_pr/moved_pr_head.rs"]
mod moved_pr_head;
