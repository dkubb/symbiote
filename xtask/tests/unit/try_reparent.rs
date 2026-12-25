use std::collections::{BTreeSet, VecDeque};
use std::path::Path;

use crate::domain::{FullGitSha, GitBranchName, ReparentTargetKind, TaskId, WhatIfCiState};
use crate::merge_pr::{CommandOutput, CommandRunner};

use super::{
    WhatIfCheckVerdict, derive_what_if_ref, evaluate_what_if_check_runs, format_outcome,
    parse_args, run_and_print, run_with_runner,
};

const SHA_GP: &str = "1111111111111111111111111111111111111111";
const SHA_FORK: &str = "2222222222222222222222222222222222222222";
const SHA_P1: &str = "3333333333333333333333333333333333333333";
const SHA_P2: &str = "4444444444444444444444444444444444444444";
const SHA_PARENT: &str = "5555555555555555555555555555555555555555";
const SHA_BRANCH: &str = "6666666666666666666666666666666666666666";
const SHA_NEW_1: &str = "7777777777777777777777777777777777777777";
const SHA_NEW_2: &str = "8888888888888888888888888888888888888888";

const RULES_JSON: &str = r#"[{"type":"required_status_checks","parameters":{"required_status_checks":[{"context":"CI Gate"},{"context":"Coverage Gate"}]}}]"#;
const CHECKS_GREEN_JSON: &str = r#"{"check_runs":[{"name":"CI Gate","status":"completed","conclusion":"success"},{"name":"Coverage Gate","status":"completed","conclusion":"success"}]}"#;
const CHECKS_EMPTY_JSON: &str = r#"{"check_runs":[]}"#;
const CHECKS_PENDING_JSON: &str =
    r#"{"check_runs":[{"name":"CI Gate","status":"in_progress","conclusion":null}]}"#;
const CHECKS_MISSING_ONE_JSON: &str =
    r#"{"check_runs":[{"name":"CI Gate","status":"completed","conclusion":"success"}]}"#;
const CHECKS_FAILED_JSON: &str =
    r#"{"check_runs":[{"name":"CI Gate","status":"completed","conclusion":"failure"}]}"#;

struct MockStep {
    program: &'static str,
    args: Vec<String>,
    result: Result<CommandOutput, String>,
}

struct MockRunner {
    steps: VecDeque<MockStep>,
    recorded: Vec<(String, Vec<String>)>,
}

impl MockRunner {
    fn new(steps: Vec<MockStep>) -> Self {
        Self { steps: VecDeque::from(steps), recorded: Vec::new() }
    }

    fn assert_drained(&self) {
        assert!(self.steps.is_empty(), "unconsumed mock command(s): {}", self.steps.len());
    }
}

impl CommandRunner for MockRunner {
    fn run(&mut self, program: &str, args: &[&str], _cwd: &Path) -> Result<CommandOutput, String> {
        let owned_args: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
        self.recorded.push((program.to_owned(), owned_args.clone()));
        let Some(step) = self.steps.pop_front() else {
            return Err(format!("unexpected command `{program} {}`", owned_args.join(" ")));
        };
        assert_eq!(
            (program, owned_args.as_slice()),
            (step.program, step.args.as_slice()),
            "command mismatch"
        );
        step.result
    }
}

fn ok_step(program: &'static str, args: &[&str], stdout: &str) -> MockStep {
    MockStep {
        program,
        args: args.iter().map(|s| (*s).to_owned()).collect(),
        result: Ok(CommandOutput {
            status_code: Some(0),
            stdout: stdout.to_owned(),
            stderr: String::new(),
        }),
    }
}

fn fail_step(program: &'static str, args: &[&str], stderr: &str) -> MockStep {
    MockStep {
        program,
        args: args.iter().map(|s| (*s).to_owned()).collect(),
        result: Ok(CommandOutput {
            status_code: Some(1),
            stdout: String::new(),
            stderr: stderr.to_owned(),
        }),
    }
}

fn args_vec(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| (*s).to_owned()).collect()
}

#[test]
fn parses_valid_and_invalid_cli_arguments() {
    let parsed = parse_args(&args_vec(&[
        "dkubb/add/child",
        "--onto",
        "main",
        "--parent=dkubb/add/parent",
        "--remote=upstream",
        "--task",
        "T-CHILD",
        "--dep=T-PARENT",
        "--collapse",
        "--bisect-parent-prefix",
    ]));
    assert!(parsed.is_ok());
    if let Ok(cfg) = parsed {
        assert_eq!(cfg.branch.as_str(), "dkubb/add/child");
        assert_eq!(cfg.grandparent.as_str(), "main");
        assert_eq!(cfg.parent.as_ref().map(GitBranchName::as_str), Some("dkubb/add/parent"));
        assert_eq!(cfg.remote.as_str(), "upstream");
        assert!(cfg.push_what_if);
        assert!(cfg.collapse);
        assert!(cfg.bisect_parent_prefix);
        assert_eq!(
            cfg.task_edge.as_ref().map(|(t, d)| (t.as_str(), d.as_str())),
            Some(("T-CHILD", "T-PARENT"))
        );
        assert!(TaskId::try_new("T-CHILD".to_owned()).is_ok());
    }

    let alt_forms = parse_args(&args_vec(&[
        "dkubb/add/child",
        "--onto=main",
        "--parent",
        "dkubb/add/parent",
        "--remote",
        "origin",
        "--task=T-CHILD",
        "--dep",
        "T-PARENT",
        "--push-what-if",
        "--collapse",
    ]));
    assert!(alt_forms.is_ok());

    let bad_cases = [
        args_vec(&[]),
        args_vec(&["dkubb/add/child"]),
        args_vec(&["--onto", "main"]),
        args_vec(&["--bad-flag"]),
        args_vec(&["dkubb/add/child", "--onto"]),
        args_vec(&["dkubb/add/child", "--onto", "main", "--parent"]),
        args_vec(&["dkubb/add/child", "--onto", "main", "--remote"]),
        args_vec(&["dkubb/add/child", "--onto", "main", "--task"]),
        args_vec(&["dkubb/add/child", "--onto", "main", "--dep"]),
        args_vec(&["dkubb/add/child", "--onto", "main", "--onto", "dev"]),
        args_vec(&["dkubb/add/child", "second-branch", "--onto", "main"]),
        args_vec(&["bad branch", "--onto", "main"]),
        args_vec(&["dkubb/add/child", "--onto", "bad branch"]),
        args_vec(&["main", "--onto", "main"]),
        args_vec(&["dkubb/add/child", "--onto", "main", "--parent", "bad branch"]),
        args_vec(&["dkubb/add/child", "--onto", "main", "--parent", "main"]),
        args_vec(&["dkubb/add/child", "--onto", "main", "--parent", "dkubb/add/child"]),
        args_vec(&["dkubb/add/child", "--onto", "main", "--remote", "-bad"]),
        args_vec(&["dkubb/add/child", "--onto", "main", "--task", "T-CHILD"]),
        args_vec(&["dkubb/add/child", "--onto", "main", "--dep", "T-PARENT"]),
        args_vec(&["dkubb/add/child", "--onto", "main", "--task", "T-CHILD", "--dep", "T-PARENT"]),
        args_vec(&[
            "dkubb/add/child",
            "--onto",
            "main",
            "--collapse",
            "--task",
            "bad id",
            "--dep",
            "T-PARENT",
        ]),
        args_vec(&[
            "dkubb/add/child",
            "--onto",
            "main",
            "--collapse",
            "--task",
            "T-CHILD",
            "--dep",
            "bad id",
        ]),
        args_vec(&[
            "dkubb/add/child",
            "--onto",
            "main",
            "--collapse",
            "--task",
            "T-SAME",
            "--dep",
            "T-SAME",
        ]),
    ];
    for case in bad_cases {
        assert!(parse_args(&case).is_err(), "expected error for args: {case:?}");
    }
}

#[test]
fn derives_what_if_refs_and_evaluates_check_runs() {
    let normal = GitBranchName::try_new("dkubb/add/Feature_One.v2".to_owned());
    assert!(normal.is_ok());
    if let Ok(branch) = normal {
        let derived = derive_what_if_ref(&branch);
        assert_eq!(
            derived.as_ref().map(GitBranchName::as_str),
            Ok("dkubb/try/reparent-feature-one-v2")
        );
    }

    let punctuation_only = GitBranchName::try_new("dkubb/add/---".to_owned());
    assert!(punctuation_only.is_ok());
    if let Ok(branch) = punctuation_only {
        let derived = derive_what_if_ref(&branch);
        assert_eq!(derived.as_ref().map(GitBranchName::as_str), Ok("dkubb/try/reparent-branch"));
    }

    let trailing_sep = GitBranchName::try_new("dkubb/add/slug__".to_owned());
    assert!(trailing_sep.is_ok());
    if let Ok(branch) = trailing_sep {
        let derived = derive_what_if_ref(&branch);
        assert_eq!(derived.as_ref().map(GitBranchName::as_str), Ok("dkubb/try/reparent-slug"));
    }

    let overlong = GitBranchName::try_new("a".repeat(250));
    assert!(overlong.is_ok());
    if let Ok(branch) = overlong {
        assert!(derive_what_if_ref(&branch).is_err());
    }

    let required = BTreeSet::from(["CI Gate".to_owned(), "Coverage Gate".to_owned()]);
    assert_eq!(
        evaluate_what_if_check_runs(CHECKS_EMPTY_JSON, &required),
        Ok(WhatIfCheckVerdict::Empty)
    );
    assert_eq!(
        evaluate_what_if_check_runs(CHECKS_GREEN_JSON, &required),
        Ok(WhatIfCheckVerdict::Passed)
    );
    assert_eq!(
        evaluate_what_if_check_runs(CHECKS_PENDING_JSON, &required),
        Ok(WhatIfCheckVerdict::Pending(vec!["CI Gate (in_progress)".to_owned()]))
    );
    assert_eq!(
        evaluate_what_if_check_runs(CHECKS_MISSING_ONE_JSON, &required),
        Ok(WhatIfCheckVerdict::Pending(vec!["Coverage Gate".to_owned()]))
    );
    assert!(matches!(
        evaluate_what_if_check_runs(CHECKS_FAILED_JSON, &required),
        Ok(WhatIfCheckVerdict::Failed(_))
    ));
    assert!(evaluate_what_if_check_runs("not-json", &required).is_err());
}

#[test]
fn tries_grandparent_head_first_and_runs_local_stage2() {
    let wt = Path::new("/tmp/wt-try-1");
    let mut runner = MockRunner::new(vec![
        ok_step(
            "gh",
            &["pr", "view", "dkubb/add/child", "--json", "baseRefName", "--jq", ".baseRefName"],
            "dkubb/add/parent\n",
        ),
        ok_step("git", &["rev-parse", "--verify", "origin/main"], SHA_GP),
        fail_step("git", &["rev-parse", "--verify", "dkubb/add/parent"], "not local"),
        ok_step("git", &["rev-parse", "--verify", "origin/dkubb/add/parent"], SHA_PARENT),
        ok_step("git", &["rev-parse", "--verify", "dkubb/add/child"], SHA_BRANCH),
        ok_step("git", &["merge-base", SHA_PARENT, SHA_GP], SHA_FORK),
        ok_step(
            "git",
            &["rev-list", "--reverse", &format!("{SHA_PARENT}..{SHA_BRANCH}")],
            &format!("{SHA_NEW_1}\n{SHA_NEW_2}\n"),
        ),
        ok_step("git", &["worktree", "add", "--detach", "/tmp/wt-try-1", SHA_GP], ""),
        ok_step("git", &["cherry-pick", &format!("{SHA_PARENT}..{SHA_BRANCH}")], ""),
        ok_step("git", &["rev-parse", "HEAD"], SHA_NEW_2),
        ok_step("cargo", &["xtask", "check"], ""),
        ok_step("cargo", &["xtask", "test"], ""),
        ok_step("git", &["worktree", "remove", "--force", "/tmp/wt-try-1"], ""),
    ]);

    let result = run_and_print(
        Path::new("/repo"),
        &args_vec(&["dkubb/add/child", "--onto", "main"]),
        wt,
        "dag-chart",
        &mut runner,
    );
    assert_eq!(result, Ok(()));
    runner.assert_drained();

    // Direct entry error path exercises `super::run` and `next_temp_worktree_path`.
    assert!(super::run(Path::new("."), &args_vec(&["--bad-flag"])).is_err());
    let mut empty_runner = MockRunner::new(vec![]);
    assert!(
        run_and_print(
            Path::new("/repo"),
            &args_vec(&["--bad-flag"]),
            wt,
            "dag-chart",
            &mut empty_runner
        )
        .is_err()
    );
    assert_eq!(super::resolve_dag_chart_bin(Some("/custom/dag-chart")), "/custom/dag-chart");
    assert_eq!(super::resolve_dag_chart_bin(None), "dag-chart");
}

#[test]
fn falls_back_to_fork_point_on_grandparent_conflict_and_dispatches_what_if_ci() {
    let wt = Path::new("/tmp/wt-try-2");
    let mut runner = MockRunner::new(vec![
        ok_step("git", &["rev-parse", "--verify", "origin/main"], SHA_GP),
        ok_step("git", &["rev-parse", "--verify", "dkubb/add/parent"], SHA_PARENT),
        ok_step("git", &["rev-parse", "--verify", "dkubb/add/child"], SHA_BRANCH),
        ok_step("git", &["merge-base", SHA_PARENT, SHA_GP], SHA_FORK),
        ok_step(
            "git",
            &["rev-list", "--reverse", &format!("{SHA_PARENT}..{SHA_BRANCH}")],
            SHA_NEW_1,
        ),
        // Grandparent HEAD conflicts -> abort + remove worktree.
        ok_step("git", &["worktree", "add", "--detach", "/tmp/wt-try-2", SHA_GP], ""),
        fail_step("git", &["cherry-pick", &format!("{SHA_PARENT}..{SHA_BRANCH}")], "CONFLICT"),
        ok_step("git", &["cherry-pick", "--abort"], ""),
        ok_step("git", &["worktree", "remove", "--force", "/tmp/wt-try-2"], ""),
        // Fallback to fork point succeeds.
        ok_step("git", &["worktree", "add", "--detach", "/tmp/wt-try-2", SHA_FORK], ""),
        ok_step("git", &["cherry-pick", &format!("{SHA_PARENT}..{SHA_BRANCH}")], ""),
        ok_step("git", &["rev-parse", "HEAD"], SHA_NEW_1),
        ok_step("cargo", &["xtask", "check"], ""),
        ok_step("cargo", &["xtask", "test"], ""),
        // Push what-if CI.
        ok_step(
            "gh",
            &["repo", "view", "--json", "nameWithOwner", "--jq", ".nameWithOwner"],
            "dkubb/symbiote\n",
        ),
        ok_step("gh", &["api", "repos/dkubb/symbiote/rules/branches/main"], RULES_JSON),
        ok_step(
            "gh",
            &["api", &format!("repos/dkubb/symbiote/commits/{SHA_NEW_1}/check-runs")],
            CHECKS_EMPTY_JSON,
        ),
        ok_step(
            "git",
            &[
                "push",
                "--force",
                "origin",
                &format!("{SHA_NEW_1}:refs/heads/dkubb/try/reparent-child"),
            ],
            "",
        ),
        ok_step("gh", &["workflow", "run", "ci.yml", "--ref", "dkubb/try/reparent-child"], ""),
        ok_step("git", &["worktree", "remove", "--force", "/tmp/wt-try-2"], ""),
    ]);

    let outcome = run_with_runner(
        Path::new("/repo"),
        &args_vec(&[
            "dkubb/add/child",
            "--onto",
            "main",
            "--parent",
            "dkubb/add/parent",
            "--push-what-if",
        ]),
        wt,
        "dag-chart",
        &mut runner,
    );
    assert!(outcome.is_ok());
    if let Ok(out) = outcome {
        assert_eq!(out.target_kind, ReparentTargetKind::ForkPoint);
        assert_eq!(out.target_sha.as_str(), SHA_FORK);
        assert_eq!(out.what_if_ci, WhatIfCiState::Dispatched);
        assert!(!out.collapsed);
        assert!(format_outcome(&out).contains("fork-point"));
    }
    runner.assert_drained();
}

#[test]
fn bisects_unmerged_parent_prefix_and_collapses_after_green_ci_and_rti() {
    let wt = Path::new("/tmp/wt-try-3");
    let mut runner = MockRunner::new(vec![
        ok_step("git", &["rev-parse", "--verify", "origin/main"], SHA_GP),
        ok_step("git", &["rev-parse", "--verify", "dkubb/add/parent"], SHA_PARENT),
        ok_step("git", &["rev-parse", "--verify", "dkubb/add/child"], SHA_BRANCH),
        ok_step("git", &["merge-base", SHA_PARENT, SHA_GP], SHA_GP),
        ok_step(
            "git",
            &["rev-list", "--reverse", &format!("{SHA_PARENT}..{SHA_BRANCH}")],
            &format!("{SHA_NEW_1}\n{SHA_NEW_2}\n"),
        ),
        // Grandparent HEAD applies but local check fails -> triggers bisect.
        ok_step("git", &["worktree", "add", "--detach", "/tmp/wt-try-3", SHA_GP], ""),
        ok_step("git", &["cherry-pick", &format!("{SHA_PARENT}..{SHA_BRANCH}")], ""),
        ok_step("git", &["rev-parse", "HEAD"], SHA_NEW_2),
        fail_step("cargo", &["xtask", "check"], "missing parent symbol"),
        ok_step("git", &["worktree", "remove", "--force", "/tmp/wt-try-3"], ""),
        // Bisect unmerged parent commits [SHA_P1, SHA_P2]: mid=1 (SHA_P2) passes, mid=0 (SHA_P1) conflicts -> best = SHA_P2.
        ok_step(
            "git",
            &["rev-list", "--reverse", &format!("{SHA_GP}..{SHA_PARENT}")],
            &format!("{SHA_P1}\n{SHA_P2}\n"),
        ),
        ok_step("git", &["worktree", "add", "--detach", "/tmp/wt-try-3", SHA_P2], ""),
        ok_step("git", &["cherry-pick", &format!("{SHA_PARENT}..{SHA_BRANCH}")], ""),
        ok_step("git", &["rev-parse", "HEAD"], SHA_NEW_2),
        ok_step("cargo", &["xtask", "check"], ""),
        ok_step("git", &["worktree", "remove", "--force", "/tmp/wt-try-3"], ""),
        ok_step("git", &["worktree", "add", "--detach", "/tmp/wt-try-3", SHA_P1], ""),
        fail_step("git", &["cherry-pick", &format!("{SHA_PARENT}..{SHA_BRANCH}")], "CONFLICT"),
        ok_step("git", &["cherry-pick", "--abort"], ""),
        ok_step("git", &["worktree", "remove", "--force", "/tmp/wt-try-3"], ""),
        // Final replay on SHA_P2 + Stage 2 test.
        ok_step("git", &["worktree", "add", "--detach", "/tmp/wt-try-3", SHA_P2], ""),
        ok_step("git", &["cherry-pick", &format!("{SHA_PARENT}..{SHA_BRANCH}")], ""),
        ok_step("git", &["rev-parse", "HEAD"], SHA_NEW_2),
        ok_step("cargo", &["xtask", "test"], ""),
        // Stage 2 hosted what-if CI already green.
        ok_step(
            "gh",
            &["repo", "view", "--json", "nameWithOwner", "--jq", ".nameWithOwner"],
            "dkubb/symbiote\n",
        ),
        ok_step("gh", &["api", "repos/dkubb/symbiote/rules/branches/main"], RULES_JSON),
        ok_step(
            "gh",
            &["api", &format!("repos/dkubb/symbiote/commits/{SHA_NEW_2}/check-runs")],
            CHECKS_GREEN_JSON,
        ),
        // Stage 3 per-commit RTI on SHA_NEW_1 and SHA_NEW_2.
        ok_step(
            "git",
            &["rev-list", "--reverse", &format!("{SHA_P2}..{SHA_NEW_2}")],
            &format!("{SHA_NEW_1}\n{SHA_NEW_2}\n"),
        ),
        ok_step("git", &["checkout", "--detach", SHA_NEW_1], ""),
        ok_step("cargo", &["xtask", "rti"], ""),
        ok_step("git", &["checkout", "--detach", SHA_NEW_2], ""),
        ok_step("cargo", &["xtask", "rti"], ""),
        // Collapse: CAS update-ref + dag-chart dependency remove + delete temp ref.
        ok_step("git", &["update-ref", "refs/heads/dkubb/add/child", SHA_NEW_2, SHA_BRANCH], ""),
        ok_step(
            "dag-chart",
            &["--file", "plan.yaml", "dependency", "remove", "T-CHILD", "T-PARENT"],
            "",
        ),
        ok_step("git", &["push", "origin", ":refs/heads/dkubb/try/reparent-child"], ""),
        ok_step("git", &["worktree", "remove", "--force", "/tmp/wt-try-3"], ""),
    ]);

    let outcome = run_with_runner(
        Path::new("/repo"),
        &args_vec(&[
            "dkubb/add/child",
            "--onto",
            "main",
            "--parent",
            "dkubb/add/parent",
            "--task",
            "T-CHILD",
            "--dep",
            "T-PARENT",
            "--collapse",
            "--bisect-parent-prefix",
        ]),
        wt,
        "dag-chart",
        &mut runner,
    );
    assert!(outcome.is_ok());
    if let Ok(out) = outcome {
        assert_eq!(out.target_kind, ReparentTargetKind::ParentPrefix);
        assert_eq!(out.target_sha.as_str(), SHA_P2);
        assert_eq!(out.what_if_ci, WhatIfCiState::Passed);
        assert_eq!(out.rti_commits_verified, 2);
        assert!(out.collapsed);
        let summary = format_outcome(&out);
        assert!(summary.contains("collapsed `dkubb/add/child`"));
        assert!(summary.contains("T-CHILD -> T-PARENT"));
    }
    runner.assert_drained();
}

#[test]
fn rejects_stage2_ci_failure_and_stage3_rti_failure_with_temp_ref_cleanup() {
    let wt = Path::new("/tmp/wt-try-fail");

    // 1. Stage 2 what-if CI failed -> deletes temp ref, skips Stage 3 RTI.
    let mut runner_ci_fail = MockRunner::new(vec![
        ok_step("git", &["rev-parse", "--verify", "origin/main"], SHA_GP),
        ok_step("git", &["rev-parse", "--verify", "dkubb/add/parent"], SHA_PARENT),
        ok_step("git", &["rev-parse", "--verify", "dkubb/add/child"], SHA_BRANCH),
        ok_step("git", &["merge-base", SHA_PARENT, SHA_GP], SHA_GP),
        ok_step(
            "git",
            &["rev-list", "--reverse", &format!("{SHA_PARENT}..{SHA_BRANCH}")],
            SHA_NEW_1,
        ),
        ok_step("git", &["worktree", "add", "--detach", "/tmp/wt-try-fail", SHA_GP], ""),
        ok_step("git", &["cherry-pick", &format!("{SHA_PARENT}..{SHA_BRANCH}")], ""),
        ok_step("git", &["rev-parse", "HEAD"], SHA_NEW_1),
        ok_step("cargo", &["xtask", "check"], ""),
        ok_step("cargo", &["xtask", "test"], ""),
        ok_step(
            "gh",
            &["repo", "view", "--json", "nameWithOwner", "--jq", ".nameWithOwner"],
            "dkubb/symbiote\n",
        ),
        ok_step("gh", &["api", "repos/dkubb/symbiote/rules/branches/main"], RULES_JSON),
        ok_step(
            "gh",
            &["api", &format!("repos/dkubb/symbiote/commits/{SHA_NEW_1}/check-runs")],
            CHECKS_FAILED_JSON,
        ),
        ok_step("git", &["push", "origin", ":refs/heads/dkubb/try/reparent-child"], ""),
        ok_step("git", &["worktree", "remove", "--force", "/tmp/wt-try-fail"], ""),
    ]);
    let err = run_with_runner(
        Path::new("/repo"),
        &args_vec(&[
            "dkubb/add/child",
            "--onto",
            "main",
            "--parent",
            "dkubb/add/parent",
            "--collapse",
        ]),
        wt,
        "dag-chart",
        &mut runner_ci_fail,
    );
    assert!(err.is_err());
    runner_ci_fail.assert_drained();

    // 2. Stage 3 RTI failed -> deletes temp ref and leaves branch untouched.
    let mut runner_rti_fail = MockRunner::new(vec![
        ok_step("git", &["rev-parse", "--verify", "origin/main"], SHA_GP),
        ok_step("git", &["rev-parse", "--verify", "dkubb/add/parent"], SHA_PARENT),
        ok_step("git", &["rev-parse", "--verify", "dkubb/add/child"], SHA_BRANCH),
        ok_step("git", &["merge-base", SHA_PARENT, SHA_GP], SHA_GP),
        ok_step(
            "git",
            &["rev-list", "--reverse", &format!("{SHA_PARENT}..{SHA_BRANCH}")],
            SHA_NEW_1,
        ),
        ok_step("git", &["worktree", "add", "--detach", "/tmp/wt-try-fail", SHA_GP], ""),
        ok_step("git", &["cherry-pick", &format!("{SHA_PARENT}..{SHA_BRANCH}")], ""),
        ok_step("git", &["rev-parse", "HEAD"], SHA_NEW_1),
        ok_step("cargo", &["xtask", "check"], ""),
        ok_step("cargo", &["xtask", "test"], ""),
        ok_step(
            "gh",
            &["repo", "view", "--json", "nameWithOwner", "--jq", ".nameWithOwner"],
            "dkubb/symbiote\n",
        ),
        ok_step("gh", &["api", "repos/dkubb/symbiote/rules/branches/main"], RULES_JSON),
        ok_step(
            "gh",
            &["api", &format!("repos/dkubb/symbiote/commits/{SHA_NEW_1}/check-runs")],
            CHECKS_GREEN_JSON,
        ),
        ok_step("git", &["rev-list", "--reverse", &format!("{SHA_GP}..{SHA_NEW_1}")], SHA_NEW_1),
        ok_step("git", &["checkout", "--detach", SHA_NEW_1], ""),
        fail_step("cargo", &["xtask", "rti"], "mutant survived"),
        ok_step("git", &["push", "origin", ":refs/heads/dkubb/try/reparent-child"], ""),
        ok_step("git", &["worktree", "remove", "--force", "/tmp/wt-try-fail"], ""),
    ]);
    let err = run_with_runner(
        Path::new("/repo"),
        &args_vec(&[
            "dkubb/add/child",
            "--onto",
            "main",
            "--parent",
            "dkubb/add/parent",
            "--collapse",
        ]),
        wt,
        "dag-chart",
        &mut runner_rti_fail,
    );
    assert!(err.is_err());
    runner_rti_fail.assert_drained();
}

#[test]
fn handles_collapse_without_edge_and_cas_or_dag_chart_failures() {
    let wt = Path::new("/tmp/wt-try-fail");

    // 3. Collapse succeeds without --task/--dep, and handles CAS / dag-chart failure paths.
    let mut runner_collapse_no_edge = MockRunner::new(vec![
        ok_step("git", &["rev-parse", "--verify", "origin/main"], SHA_GP),
        ok_step("git", &["rev-parse", "--verify", "dkubb/add/parent"], SHA_PARENT),
        ok_step("git", &["rev-parse", "--verify", "dkubb/add/child"], SHA_BRANCH),
        ok_step("git", &["merge-base", SHA_PARENT, SHA_GP], SHA_GP),
        ok_step(
            "git",
            &["rev-list", "--reverse", &format!("{SHA_PARENT}..{SHA_BRANCH}")],
            SHA_NEW_1,
        ),
        ok_step("git", &["worktree", "add", "--detach", "/tmp/wt-try-fail", SHA_GP], ""),
        ok_step("git", &["cherry-pick", &format!("{SHA_PARENT}..{SHA_BRANCH}")], ""),
        ok_step("git", &["rev-parse", "HEAD"], SHA_NEW_1),
        ok_step("cargo", &["xtask", "check"], ""),
        ok_step("cargo", &["xtask", "test"], ""),
        ok_step(
            "gh",
            &["repo", "view", "--json", "nameWithOwner", "--jq", ".nameWithOwner"],
            "dkubb/symbiote\n",
        ),
        ok_step("gh", &["api", "repos/dkubb/symbiote/rules/branches/main"], RULES_JSON),
        ok_step(
            "gh",
            &["api", &format!("repos/dkubb/symbiote/commits/{SHA_NEW_1}/check-runs")],
            CHECKS_GREEN_JSON,
        ),
        ok_step("git", &["rev-list", "--reverse", &format!("{SHA_GP}..{SHA_NEW_1}")], SHA_NEW_1),
        ok_step("git", &["checkout", "--detach", SHA_NEW_1], ""),
        ok_step("cargo", &["xtask", "rti"], ""),
        ok_step("git", &["update-ref", "refs/heads/dkubb/add/child", SHA_NEW_1, SHA_BRANCH], ""),
        ok_step("git", &["push", "origin", ":refs/heads/dkubb/try/reparent-child"], ""),
        ok_step("git", &["worktree", "remove", "--force", "/tmp/wt-try-fail"], ""),
    ]);
    let ok_no_edge = run_with_runner(
        Path::new("/repo"),
        &args_vec(&[
            "dkubb/add/child",
            "--onto",
            "main",
            "--parent",
            "dkubb/add/parent",
            "--collapse",
        ]),
        wt,
        "dag-chart",
        &mut runner_collapse_no_edge,
    );
    assert!(ok_no_edge.is_ok());
    runner_collapse_no_edge.assert_drained();
}

#[test]
fn cleans_up_temp_ref_when_cas_or_dag_chart_remove_fails() {
    let wt = Path::new("/tmp/wt-try-fail");

    // 4. CAS update-ref failure and dag-chart failure both clean up temp ref.
    let mut runner_cas_fail = MockRunner::new(vec![
        ok_step("git", &["rev-parse", "--verify", "origin/main"], SHA_GP),
        ok_step("git", &["rev-parse", "--verify", "dkubb/add/parent"], SHA_PARENT),
        ok_step("git", &["rev-parse", "--verify", "dkubb/add/child"], SHA_BRANCH),
        ok_step("git", &["merge-base", SHA_PARENT, SHA_GP], SHA_GP),
        ok_step(
            "git",
            &["rev-list", "--reverse", &format!("{SHA_PARENT}..{SHA_BRANCH}")],
            SHA_NEW_1,
        ),
        ok_step("git", &["worktree", "add", "--detach", "/tmp/wt-try-fail", SHA_GP], ""),
        ok_step("git", &["cherry-pick", &format!("{SHA_PARENT}..{SHA_BRANCH}")], ""),
        ok_step("git", &["rev-parse", "HEAD"], SHA_NEW_1),
        ok_step("cargo", &["xtask", "check"], ""),
        ok_step("cargo", &["xtask", "test"], ""),
        ok_step(
            "gh",
            &["repo", "view", "--json", "nameWithOwner", "--jq", ".nameWithOwner"],
            "dkubb/symbiote\n",
        ),
        ok_step("gh", &["api", "repos/dkubb/symbiote/rules/branches/main"], RULES_JSON),
        ok_step(
            "gh",
            &["api", &format!("repos/dkubb/symbiote/commits/{SHA_NEW_1}/check-runs")],
            CHECKS_GREEN_JSON,
        ),
        ok_step("git", &["rev-list", "--reverse", &format!("{SHA_GP}..{SHA_NEW_1}")], SHA_NEW_1),
        ok_step("git", &["checkout", "--detach", SHA_NEW_1], ""),
        ok_step("cargo", &["xtask", "rti"], ""),
        fail_step(
            "git",
            &["update-ref", "refs/heads/dkubb/add/child", SHA_NEW_1, SHA_BRANCH],
            "moved",
        ),
        ok_step("git", &["push", "origin", ":refs/heads/dkubb/try/reparent-child"], ""),
        ok_step("git", &["worktree", "remove", "--force", "/tmp/wt-try-fail"], ""),
    ]);
    assert!(
        run_with_runner(
            Path::new("/repo"),
            &args_vec(&[
                "dkubb/add/child",
                "--onto",
                "main",
                "--parent",
                "dkubb/add/parent",
                "--collapse"
            ]),
            wt,
            "dag-chart",
            &mut runner_cas_fail,
        )
        .is_err()
    );
    runner_cas_fail.assert_drained();
}

#[test]
fn cleans_up_temp_ref_when_dag_chart_dependency_remove_fails() {
    let wt = Path::new("/tmp/wt-try-fail");

    let mut runner_dag_fail = MockRunner::new(vec![
        ok_step("git", &["rev-parse", "--verify", "origin/main"], SHA_GP),
        ok_step("git", &["rev-parse", "--verify", "dkubb/add/parent"], SHA_PARENT),
        ok_step("git", &["rev-parse", "--verify", "dkubb/add/child"], SHA_BRANCH),
        ok_step("git", &["merge-base", SHA_PARENT, SHA_GP], SHA_GP),
        ok_step(
            "git",
            &["rev-list", "--reverse", &format!("{SHA_PARENT}..{SHA_BRANCH}")],
            SHA_NEW_1,
        ),
        ok_step("git", &["worktree", "add", "--detach", "/tmp/wt-try-fail", SHA_GP], ""),
        ok_step("git", &["cherry-pick", &format!("{SHA_PARENT}..{SHA_BRANCH}")], ""),
        ok_step("git", &["rev-parse", "HEAD"], SHA_NEW_1),
        ok_step("cargo", &["xtask", "check"], ""),
        ok_step("cargo", &["xtask", "test"], ""),
        ok_step(
            "gh",
            &["repo", "view", "--json", "nameWithOwner", "--jq", ".nameWithOwner"],
            "dkubb/symbiote\n",
        ),
        ok_step("gh", &["api", "repos/dkubb/symbiote/rules/branches/main"], RULES_JSON),
        ok_step(
            "gh",
            &["api", &format!("repos/dkubb/symbiote/commits/{SHA_NEW_1}/check-runs")],
            CHECKS_GREEN_JSON,
        ),
        ok_step("git", &["rev-list", "--reverse", &format!("{SHA_GP}..{SHA_NEW_1}")], SHA_NEW_1),
        ok_step("git", &["checkout", "--detach", SHA_NEW_1], ""),
        ok_step("cargo", &["xtask", "rti"], ""),
        ok_step("git", &["update-ref", "refs/heads/dkubb/add/child", SHA_NEW_1, SHA_BRANCH], ""),
        fail_step(
            "dag-chart",
            &["--file", "plan.yaml", "dependency", "remove", "T-CHILD", "T-PARENT"],
            "missing edge",
        ),
        ok_step("git", &["push", "origin", ":refs/heads/dkubb/try/reparent-child"], ""),
        ok_step("git", &["worktree", "remove", "--force", "/tmp/wt-try-fail"], ""),
    ]);
    assert!(
        run_with_runner(
            Path::new("/repo"),
            &args_vec(&[
                "dkubb/add/child",
                "--onto",
                "main",
                "--parent",
                "dkubb/add/parent",
                "--task",
                "T-CHILD",
                "--dep",
                "T-PARENT",
                "--collapse",
            ]),
            wt,
            "dag-chart",
            &mut runner_dag_fail,
        )
        .is_err()
    );
    runner_dag_fail.assert_drained();
}

#[test]
fn rejects_parent_inference_empty_range_conflict_and_local_stage2_failures() {
    let wt = Path::new("/tmp/wt-try-edges");

    // Failed PR parent inference & invalid inferred parent name.
    let mut r_no_pr = MockRunner::new(vec![fail_step(
        "gh",
        &["pr", "view", "dkubb/add/child", "--json", "baseRefName", "--jq", ".baseRefName"],
        "no pr",
    )]);
    assert!(
        run_with_runner(
            Path::new("/repo"),
            &args_vec(&["dkubb/add/child", "--onto", "main"]),
            wt,
            "dag-chart",
            &mut r_no_pr
        )
        .is_err()
    );

    let mut r_bad_pr = MockRunner::new(vec![ok_step(
        "gh",
        &["pr", "view", "dkubb/add/child", "--json", "baseRefName", "--jq", ".baseRefName"],
        "bad branch name",
    )]);
    assert!(
        run_with_runner(
            Path::new("/repo"),
            &args_vec(&["dkubb/add/child", "--onto", "main"]),
            wt,
            "dag-chart",
            &mut r_bad_pr
        )
        .is_err()
    );

    // Empty branch range beyond parent.
    let mut r_empty = MockRunner::new(vec![
        ok_step("git", &["rev-parse", "--verify", "origin/main"], SHA_GP),
        ok_step("git", &["rev-parse", "--verify", "dkubb/add/parent"], SHA_PARENT),
        ok_step("git", &["rev-parse", "--verify", "dkubb/add/child"], SHA_BRANCH),
        ok_step("git", &["merge-base", SHA_PARENT, SHA_GP], SHA_GP),
        ok_step("git", &["rev-list", "--reverse", &format!("{SHA_PARENT}..{SHA_BRANCH}")], ""),
    ]);
    assert!(
        run_with_runner(
            Path::new("/repo"),
            &args_vec(&["dkubb/add/child", "--onto", "main", "--parent", "dkubb/add/parent"]),
            wt,
            "dag-chart",
            &mut r_empty,
        )
        .is_err()
    );

    // Stage 1 conflict with no bisect.
    let mut r_conflict = MockRunner::new(vec![
        ok_step("git", &["rev-parse", "--verify", "origin/main"], SHA_GP),
        ok_step("git", &["rev-parse", "--verify", "dkubb/add/parent"], SHA_PARENT),
        ok_step("git", &["rev-parse", "--verify", "dkubb/add/child"], SHA_BRANCH),
        ok_step("git", &["merge-base", SHA_PARENT, SHA_GP], SHA_GP),
        ok_step(
            "git",
            &["rev-list", "--reverse", &format!("{SHA_PARENT}..{SHA_BRANCH}")],
            SHA_NEW_1,
        ),
        ok_step("git", &["worktree", "add", "--detach", "/tmp/wt-try-edges", SHA_GP], ""),
        fail_step("git", &["cherry-pick", &format!("{SHA_PARENT}..{SHA_BRANCH}")], "CONFLICT"),
        ok_step("git", &["cherry-pick", "--abort"], ""),
        ok_step("git", &["worktree", "remove", "--force", "/tmp/wt-try-edges"], ""),
    ]);
    assert!(
        run_with_runner(
            Path::new("/repo"),
            &args_vec(&["dkubb/add/child", "--onto", "main", "--parent", "dkubb/add/parent"]),
            wt,
            "dag-chart",
            &mut r_conflict,
        )
        .is_err()
    );
}

#[test]
fn rejects_local_stage2_check_and_test_failures() {
    let wt = Path::new("/tmp/wt-try-edges");

    let mut r_check_fail = MockRunner::new(vec![
        ok_step("git", &["rev-parse", "--verify", "origin/main"], SHA_GP),
        ok_step("git", &["rev-parse", "--verify", "dkubb/add/parent"], SHA_PARENT),
        ok_step("git", &["rev-parse", "--verify", "dkubb/add/child"], SHA_BRANCH),
        ok_step("git", &["merge-base", SHA_PARENT, SHA_GP], SHA_GP),
        ok_step(
            "git",
            &["rev-list", "--reverse", &format!("{SHA_PARENT}..{SHA_BRANCH}")],
            SHA_NEW_1,
        ),
        ok_step("git", &["worktree", "add", "--detach", "/tmp/wt-try-edges", SHA_GP], ""),
        ok_step("git", &["cherry-pick", &format!("{SHA_PARENT}..{SHA_BRANCH}")], ""),
        ok_step("git", &["rev-parse", "HEAD"], SHA_NEW_1),
        fail_step("cargo", &["xtask", "check"], "compile err"),
        ok_step("git", &["worktree", "remove", "--force", "/tmp/wt-try-edges"], ""),
    ]);
    assert!(
        run_with_runner(
            Path::new("/repo"),
            &args_vec(&["dkubb/add/child", "--onto", "main", "--parent", "dkubb/add/parent"]),
            wt,
            "dag-chart",
            &mut r_check_fail,
        )
        .is_err()
    );

    let mut r_test_fail = MockRunner::new(vec![
        ok_step("git", &["rev-parse", "--verify", "origin/main"], SHA_GP),
        ok_step("git", &["rev-parse", "--verify", "dkubb/add/parent"], SHA_PARENT),
        ok_step("git", &["rev-parse", "--verify", "dkubb/add/child"], SHA_BRANCH),
        ok_step("git", &["merge-base", SHA_PARENT, SHA_GP], SHA_GP),
        ok_step(
            "git",
            &["rev-list", "--reverse", &format!("{SHA_PARENT}..{SHA_BRANCH}")],
            SHA_NEW_1,
        ),
        ok_step("git", &["worktree", "add", "--detach", "/tmp/wt-try-edges", SHA_GP], ""),
        ok_step("git", &["cherry-pick", &format!("{SHA_PARENT}..{SHA_BRANCH}")], ""),
        ok_step("git", &["rev-parse", "HEAD"], SHA_NEW_1),
        ok_step("cargo", &["xtask", "check"], ""),
        fail_step("cargo", &["xtask", "test"], "test err"),
        ok_step("git", &["worktree", "remove", "--force", "/tmp/wt-try-edges"], ""),
    ]);
    assert!(
        run_with_runner(
            Path::new("/repo"),
            &args_vec(&["dkubb/add/child", "--onto", "main", "--parent", "dkubb/add/parent"]),
            wt,
            "dag-chart",
            &mut r_test_fail,
        )
        .is_err()
    );
}

#[test]
fn gates_collapse_and_push_what_if_on_empty_or_pending_ci() {
    let wt = Path::new("/tmp/wt-try-edges");

    for (flags, checks_json, expect_ok) in [
        (
            vec!["dkubb/add/child", "--onto", "main", "--parent", "dkubb/add/parent", "--collapse"],
            CHECKS_EMPTY_JSON,
            false,
        ),
        (
            vec!["dkubb/add/child", "--onto", "main", "--parent", "dkubb/add/parent", "--collapse"],
            CHECKS_PENDING_JSON,
            false,
        ),
        (
            vec![
                "dkubb/add/child",
                "--onto",
                "main",
                "--parent",
                "dkubb/add/parent",
                "--push-what-if",
            ],
            CHECKS_PENDING_JSON,
            true,
        ),
    ] {
        let mut steps = vec![
            ok_step("git", &["rev-parse", "--verify", "origin/main"], SHA_GP),
            ok_step("git", &["rev-parse", "--verify", "dkubb/add/parent"], SHA_PARENT),
            ok_step("git", &["rev-parse", "--verify", "dkubb/add/child"], SHA_BRANCH),
            ok_step("git", &["merge-base", SHA_PARENT, SHA_GP], SHA_GP),
            ok_step(
                "git",
                &["rev-list", "--reverse", &format!("{SHA_PARENT}..{SHA_BRANCH}")],
                SHA_NEW_1,
            ),
            ok_step("git", &["worktree", "add", "--detach", "/tmp/wt-try-edges", SHA_GP], ""),
            ok_step("git", &["cherry-pick", &format!("{SHA_PARENT}..{SHA_BRANCH}")], ""),
            ok_step("git", &["rev-parse", "HEAD"], SHA_NEW_1),
            ok_step("cargo", &["xtask", "check"], ""),
            ok_step("cargo", &["xtask", "test"], ""),
            ok_step(
                "gh",
                &["repo", "view", "--json", "nameWithOwner", "--jq", ".nameWithOwner"],
                "dkubb/symbiote\n",
            ),
            ok_step("gh", &["api", "repos/dkubb/symbiote/rules/branches/main"], RULES_JSON),
            ok_step(
                "gh",
                &["api", &format!("repos/dkubb/symbiote/commits/{SHA_NEW_1}/check-runs")],
                checks_json,
            ),
        ];
        if !expect_ok {
            steps.push(ok_step(
                "git",
                &["push", "origin", ":refs/heads/dkubb/try/reparent-child"],
                "",
            ));
        }
        steps.push(ok_step("git", &["worktree", "remove", "--force", "/tmp/wt-try-edges"], ""));
        let mut r = MockRunner::new(steps);
        let res = run_with_runner(Path::new("/repo"), &args_vec(&flags), wt, "dag-chart", &mut r);
        assert_eq!(res.is_ok(), expect_ok);
        r.assert_drained();
    }
}

#[test]
fn rejects_bisect_empty_range_and_no_passing_prefix() {
    let wt = Path::new("/tmp/wt-try-edges");

    let mut r_bisect_empty = MockRunner::new(vec![
        ok_step("git", &["rev-parse", "--verify", "origin/main"], SHA_GP),
        ok_step("git", &["rev-parse", "--verify", "dkubb/add/parent"], SHA_PARENT),
        ok_step("git", &["rev-parse", "--verify", "dkubb/add/child"], SHA_BRANCH),
        ok_step("git", &["merge-base", SHA_PARENT, SHA_GP], SHA_GP),
        ok_step(
            "git",
            &["rev-list", "--reverse", &format!("{SHA_PARENT}..{SHA_BRANCH}")],
            SHA_NEW_1,
        ),
        ok_step("git", &["worktree", "add", "--detach", "/tmp/wt-try-edges", SHA_GP], ""),
        fail_step("git", &["cherry-pick", &format!("{SHA_PARENT}..{SHA_BRANCH}")], "CONFLICT"),
        ok_step("git", &["cherry-pick", "--abort"], ""),
        ok_step("git", &["worktree", "remove", "--force", "/tmp/wt-try-edges"], ""),
        ok_step("git", &["rev-list", "--reverse", &format!("{SHA_GP}..{SHA_PARENT}")], ""),
    ]);
    assert!(
        run_with_runner(
            Path::new("/repo"),
            &args_vec(&[
                "dkubb/add/child",
                "--onto",
                "main",
                "--parent",
                "dkubb/add/parent",
                "--bisect-parent-prefix"
            ]),
            wt,
            "dag-chart",
            &mut r_bisect_empty,
        )
        .is_err()
    );

    let mut r_bisect_none = MockRunner::new(vec![
        ok_step("git", &["rev-parse", "--verify", "origin/main"], SHA_GP),
        ok_step("git", &["rev-parse", "--verify", "dkubb/add/parent"], SHA_PARENT),
        ok_step("git", &["rev-parse", "--verify", "dkubb/add/child"], SHA_BRANCH),
        ok_step("git", &["merge-base", SHA_PARENT, SHA_GP], SHA_GP),
        ok_step(
            "git",
            &["rev-list", "--reverse", &format!("{SHA_PARENT}..{SHA_BRANCH}")],
            SHA_NEW_1,
        ),
        ok_step("git", &["worktree", "add", "--detach", "/tmp/wt-try-edges", SHA_GP], ""),
        fail_step("git", &["cherry-pick", &format!("{SHA_PARENT}..{SHA_BRANCH}")], "CONFLICT"),
        ok_step("git", &["cherry-pick", "--abort"], ""),
        ok_step("git", &["worktree", "remove", "--force", "/tmp/wt-try-edges"], ""),
        ok_step("git", &["rev-list", "--reverse", &format!("{SHA_GP}..{SHA_PARENT}")], SHA_P1),
        ok_step("git", &["worktree", "add", "--detach", "/tmp/wt-try-edges", SHA_P1], ""),
        ok_step("git", &["cherry-pick", &format!("{SHA_PARENT}..{SHA_BRANCH}")], ""),
        ok_step("git", &["rev-parse", "HEAD"], SHA_NEW_1),
        fail_step("cargo", &["xtask", "check"], "still fails"),
        ok_step("git", &["worktree", "remove", "--force", "/tmp/wt-try-edges"], ""),
    ]);
    assert!(
        run_with_runner(
            Path::new("/repo"),
            &args_vec(&[
                "dkubb/add/child",
                "--onto",
                "main",
                "--parent",
                "dkubb/add/parent",
                "--bisect-parent-prefix"
            ]),
            wt,
            "dag-chart",
            &mut r_bisect_none,
        )
        .is_err()
    );
}

#[test]
fn rejects_bisect_selected_prefix_test_or_replay_failures() {
    let wt = Path::new("/tmp/wt-try-edges");

    let mut r_bisect_test_fail = MockRunner::new(vec![
        ok_step("git", &["rev-parse", "--verify", "origin/main"], SHA_GP),
        ok_step("git", &["rev-parse", "--verify", "dkubb/add/parent"], SHA_PARENT),
        ok_step("git", &["rev-parse", "--verify", "dkubb/add/child"], SHA_BRANCH),
        ok_step("git", &["merge-base", SHA_PARENT, SHA_GP], SHA_GP),
        ok_step(
            "git",
            &["rev-list", "--reverse", &format!("{SHA_PARENT}..{SHA_BRANCH}")],
            SHA_NEW_1,
        ),
        ok_step("git", &["worktree", "add", "--detach", "/tmp/wt-try-edges", SHA_GP], ""),
        fail_step("git", &["cherry-pick", &format!("{SHA_PARENT}..{SHA_BRANCH}")], "CONFLICT"),
        ok_step("git", &["cherry-pick", "--abort"], ""),
        ok_step("git", &["worktree", "remove", "--force", "/tmp/wt-try-edges"], ""),
        ok_step("git", &["rev-list", "--reverse", &format!("{SHA_GP}..{SHA_PARENT}")], SHA_P1),
        ok_step("git", &["worktree", "add", "--detach", "/tmp/wt-try-edges", SHA_P1], ""),
        ok_step("git", &["cherry-pick", &format!("{SHA_PARENT}..{SHA_BRANCH}")], ""),
        ok_step("git", &["rev-parse", "HEAD"], SHA_NEW_1),
        ok_step("cargo", &["xtask", "check"], ""),
        ok_step("git", &["worktree", "remove", "--force", "/tmp/wt-try-edges"], ""),
        ok_step("git", &["worktree", "add", "--detach", "/tmp/wt-try-edges", SHA_P1], ""),
        ok_step("git", &["cherry-pick", &format!("{SHA_PARENT}..{SHA_BRANCH}")], ""),
        ok_step("git", &["rev-parse", "HEAD"], SHA_NEW_1),
        fail_step("cargo", &["xtask", "test"], "test fail on prefix"),
        ok_step("git", &["worktree", "remove", "--force", "/tmp/wt-try-edges"], ""),
    ]);
    assert!(
        run_with_runner(
            Path::new("/repo"),
            &args_vec(&[
                "dkubb/add/child",
                "--onto",
                "main",
                "--parent",
                "dkubb/add/parent",
                "--bisect-parent-prefix"
            ]),
            wt,
            "dag-chart",
            &mut r_bisect_test_fail,
        )
        .is_err()
    );

    // Bisect second replay conflict guard.
    let mut r_bisect_replay_conflict = MockRunner::new(vec![
        ok_step("git", &["rev-parse", "--verify", "origin/main"], SHA_GP),
        ok_step("git", &["rev-parse", "--verify", "dkubb/add/parent"], SHA_PARENT),
        ok_step("git", &["rev-parse", "--verify", "dkubb/add/child"], SHA_BRANCH),
        ok_step("git", &["merge-base", SHA_PARENT, SHA_GP], SHA_GP),
        ok_step(
            "git",
            &["rev-list", "--reverse", &format!("{SHA_PARENT}..{SHA_BRANCH}")],
            SHA_NEW_1,
        ),
        ok_step("git", &["worktree", "add", "--detach", "/tmp/wt-try-edges", SHA_GP], ""),
        fail_step("git", &["cherry-pick", &format!("{SHA_PARENT}..{SHA_BRANCH}")], "CONFLICT"),
        ok_step("git", &["cherry-pick", "--abort"], ""),
        ok_step("git", &["worktree", "remove", "--force", "/tmp/wt-try-edges"], ""),
        ok_step("git", &["rev-list", "--reverse", &format!("{SHA_GP}..{SHA_PARENT}")], SHA_P1),
        ok_step("git", &["worktree", "add", "--detach", "/tmp/wt-try-edges", SHA_P1], ""),
        ok_step("git", &["cherry-pick", &format!("{SHA_PARENT}..{SHA_BRANCH}")], ""),
        ok_step("git", &["rev-parse", "HEAD"], SHA_NEW_1),
        ok_step("cargo", &["xtask", "check"], ""),
        ok_step("git", &["worktree", "remove", "--force", "/tmp/wt-try-edges"], ""),
        ok_step("git", &["worktree", "add", "--detach", "/tmp/wt-try-edges", SHA_P1], ""),
        fail_step("git", &["cherry-pick", &format!("{SHA_PARENT}..{SHA_BRANCH}")], "CONFLICT"),
        ok_step("git", &["cherry-pick", "--abort"], ""),
        ok_step("git", &["worktree", "remove", "--force", "/tmp/wt-try-edges"], ""),
    ]);
    assert!(
        run_with_runner(
            Path::new("/repo"),
            &args_vec(&[
                "dkubb/add/child",
                "--onto",
                "main",
                "--parent",
                "dkubb/add/parent",
                "--bisect-parent-prefix"
            ]),
            wt,
            "dag-chart",
            &mut r_bisect_replay_conflict,
        )
        .is_err()
    );

    // Silence unused FullGitSha warning if only used via strings above.
    assert!(FullGitSha::try_new(SHA_GP.to_owned()).is_ok());
}

fn err_step(program: &'static str, args: &[&str], msg: &str) -> MockStep {
    MockStep {
        program,
        args: args.iter().map(|s| (*s).to_owned()).collect(),
        result: Err(msg.to_owned()),
    }
}

fn git_resolve_prefix() -> Vec<MockStep> {
    vec![
        ok_step("git", &["rev-parse", "--verify", "origin/main"], SHA_GP),
        ok_step("git", &["rev-parse", "--verify", "dkubb/add/parent"], SHA_PARENT),
        ok_step("git", &["rev-parse", "--verify", "dkubb/add/child"], SHA_BRANCH),
        ok_step("git", &["merge-base", SHA_PARENT, SHA_GP], SHA_GP),
        ok_step(
            "git",
            &["rev-list", "--reverse", &format!("{SHA_PARENT}..{SHA_BRANCH}")],
            SHA_NEW_1,
        ),
    ]
}

fn local_stage2_prefix(wt_str: &'static str) -> Vec<MockStep> {
    let mut steps = git_resolve_prefix();
    steps.extend([
        ok_step("git", &["worktree", "add", "--detach", wt_str, SHA_GP], ""),
        ok_step("git", &["cherry-pick", &format!("{SHA_PARENT}..{SHA_BRANCH}")], ""),
        ok_step("git", &["rev-parse", "HEAD"], SHA_NEW_1),
        ok_step("cargo", &["xtask", "check"], ""),
        ok_step("cargo", &["xtask", "test"], ""),
    ]);
    steps
}

#[test]
fn propagates_git_ref_resolution_errors_fail_closed() {
    let wt = Path::new("/tmp/wt-try-err");
    let base_args =
        args_vec(&["dkubb/add/child", "--onto", "main", "--parent", "dkubb/add/parent"]);

    let mut r_same_parent = MockRunner::new(vec![ok_step(
        "gh",
        &["pr", "view", "dkubb/add/child", "--json", "baseRefName", "--jq", ".baseRefName"],
        "main\n",
    )]);
    assert!(
        run_with_runner(
            Path::new("/repo"),
            &args_vec(&["dkubb/add/child", "--onto", "main"]),
            wt,
            "dag-chart",
            &mut r_same_parent,
        )
        .is_err()
    );

    let err_cases: Vec<Vec<MockStep>> = vec![
        vec![fail_step("git", &["rev-parse", "--verify", "origin/main"], "no gp")],
        vec![
            ok_step("git", &["rev-parse", "--verify", "origin/main"], SHA_GP),
            fail_step("git", &["rev-parse", "--verify", "dkubb/add/parent"], "no local"),
            fail_step("git", &["rev-parse", "--verify", "origin/dkubb/add/parent"], "no remote"),
        ],
        vec![
            ok_step("git", &["rev-parse", "--verify", "origin/main"], SHA_GP),
            ok_step("git", &["rev-parse", "--verify", "dkubb/add/parent"], SHA_PARENT),
            fail_step("git", &["rev-parse", "--verify", "dkubb/add/child"], "no branch"),
        ],
        vec![
            ok_step("git", &["rev-parse", "--verify", "origin/main"], SHA_GP),
            ok_step("git", &["rev-parse", "--verify", "dkubb/add/parent"], SHA_PARENT),
            ok_step("git", &["rev-parse", "--verify", "dkubb/add/child"], SHA_BRANCH),
            fail_step("git", &["merge-base", SHA_PARENT, SHA_GP], "no base"),
        ],
        vec![
            ok_step("git", &["rev-parse", "--verify", "origin/main"], SHA_GP),
            ok_step("git", &["rev-parse", "--verify", "dkubb/add/parent"], SHA_PARENT),
            ok_step("git", &["rev-parse", "--verify", "dkubb/add/child"], SHA_BRANCH),
            ok_step("git", &["merge-base", SHA_PARENT, SHA_GP], "not-a-sha"),
        ],
        vec![
            ok_step("git", &["rev-parse", "--verify", "origin/main"], SHA_GP),
            ok_step("git", &["rev-parse", "--verify", "dkubb/add/parent"], SHA_PARENT),
            ok_step("git", &["rev-parse", "--verify", "dkubb/add/child"], SHA_BRANCH),
            ok_step("git", &["merge-base", SHA_PARENT, SHA_GP], SHA_GP),
            fail_step(
                "git",
                &["rev-list", "--reverse", &format!("{SHA_PARENT}..{SHA_BRANCH}")],
                "x",
            ),
        ],
        vec![
            ok_step("git", &["rev-parse", "--verify", "origin/main"], SHA_GP),
            ok_step("git", &["rev-parse", "--verify", "dkubb/add/parent"], SHA_PARENT),
            ok_step("git", &["rev-parse", "--verify", "dkubb/add/child"], SHA_BRANCH),
            ok_step("git", &["merge-base", SHA_PARENT, SHA_GP], SHA_GP),
            ok_step("git", &["rev-list", "--reverse", &format!("{SHA_PARENT}..{SHA_BRANCH}")], "x"),
        ],
    ];
    for steps in err_cases {
        let mut r = MockRunner::new(steps);
        assert!(run_with_runner(Path::new("/repo"), &base_args, wt, "dag-chart", &mut r).is_err());
        r.assert_drained();
    }
}

#[test]
fn propagates_stage1_replay_command_errors_fail_closed() {
    let wt = Path::new("/tmp/wt-try-err");
    let base_args =
        args_vec(&["dkubb/add/child", "--onto", "main", "--parent", "dkubb/add/parent"]);

    let tails: Vec<Vec<MockStep>> = vec![
        vec![fail_step("git", &["worktree", "add", "--detach", "/tmp/wt-try-err", SHA_GP], "wt")],
        vec![
            ok_step("git", &["worktree", "add", "--detach", "/tmp/wt-try-err", SHA_GP], ""),
            err_step("git", &["cherry-pick", &format!("{SHA_PARENT}..{SHA_BRANCH}")], "spawn err"),
        ],
        vec![
            ok_step("git", &["worktree", "add", "--detach", "/tmp/wt-try-err", SHA_GP], ""),
            ok_step("git", &["cherry-pick", &format!("{SHA_PARENT}..{SHA_BRANCH}")], ""),
            fail_step("git", &["rev-parse", "HEAD"], "head err"),
        ],
        vec![
            ok_step("git", &["worktree", "add", "--detach", "/tmp/wt-try-err", SHA_GP], ""),
            ok_step("git", &["cherry-pick", &format!("{SHA_PARENT}..{SHA_BRANCH}")], ""),
            ok_step("git", &["rev-parse", "HEAD"], "bad-head-sha"),
        ],
    ];
    for tail in tails {
        let mut steps = git_resolve_prefix();
        steps.extend(tail);
        let mut r = MockRunner::new(steps);
        assert!(run_with_runner(Path::new("/repo"), &base_args, wt, "dag-chart", &mut r).is_err());
        r.assert_drained();
    }
}

#[test]
fn propagates_bisect_command_errors_and_overlong_what_if_ref() {
    let wt = Path::new("/tmp/wt-try-err2");
    let bisect_args = args_vec(&[
        "dkubb/add/child",
        "--onto",
        "main",
        "--parent",
        "dkubb/add/parent",
        "--bisect-parent-prefix",
    ]);
    let conflict_prefix = || {
        let mut steps = git_resolve_prefix();
        steps.extend([
            ok_step("git", &["worktree", "add", "--detach", "/tmp/wt-try-err2", SHA_GP], ""),
            fail_step("git", &["cherry-pick", &format!("{SHA_PARENT}..{SHA_BRANCH}")], "CONFLICT"),
            ok_step("git", &["cherry-pick", "--abort"], ""),
            ok_step("git", &["worktree", "remove", "--force", "/tmp/wt-try-err2"], ""),
        ]);
        steps
    };
    let bisect_tails: Vec<Vec<MockStep>> = vec![
        vec![fail_step("git", &["rev-list", "--reverse", &format!("{SHA_GP}..{SHA_PARENT}")], "e")],
        vec![ok_step("git", &["rev-list", "--reverse", &format!("{SHA_GP}..{SHA_PARENT}")], "bad")],
        vec![
            ok_step("git", &["rev-list", "--reverse", &format!("{SHA_GP}..{SHA_PARENT}")], SHA_P1),
            fail_step("git", &["worktree", "add", "--detach", "/tmp/wt-try-err2", SHA_P1], "wt"),
        ],
        vec![
            ok_step("git", &["rev-list", "--reverse", &format!("{SHA_GP}..{SHA_PARENT}")], SHA_P1),
            ok_step("git", &["worktree", "add", "--detach", "/tmp/wt-try-err2", SHA_P1], ""),
            ok_step("git", &["cherry-pick", &format!("{SHA_PARENT}..{SHA_BRANCH}")], ""),
            ok_step("git", &["rev-parse", "HEAD"], SHA_NEW_1),
            ok_step("cargo", &["xtask", "check"], ""),
            ok_step("git", &["worktree", "remove", "--force", "/tmp/wt-try-err2"], ""),
            fail_step("git", &["worktree", "add", "--detach", "/tmp/wt-try-err2", SHA_P1], "wt2"),
        ],
    ];
    for tail in bisect_tails {
        let mut steps = conflict_prefix();
        steps.extend(tail);
        let mut r = MockRunner::new(steps);
        assert!(
            run_with_runner(Path::new("/repo"), &bisect_args, wt, "dag-chart", &mut r).is_err()
        );
        r.assert_drained();
    }

    let long_branch = "a".repeat(250);
    let mut r_long = MockRunner::new(vec![
        ok_step("git", &["rev-parse", "--verify", "origin/main"], SHA_GP),
        ok_step("git", &["rev-parse", "--verify", "dkubb/add/parent"], SHA_PARENT),
        ok_step("git", &["rev-parse", "--verify", &long_branch], SHA_BRANCH),
        ok_step("git", &["merge-base", SHA_PARENT, SHA_GP], SHA_GP),
        ok_step(
            "git",
            &["rev-list", "--reverse", &format!("{SHA_PARENT}..{SHA_BRANCH}")],
            SHA_NEW_1,
        ),
        ok_step("git", &["worktree", "add", "--detach", "/tmp/wt-try-err2", SHA_GP], ""),
        ok_step("git", &["cherry-pick", &format!("{SHA_PARENT}..{SHA_BRANCH}")], ""),
        ok_step("git", &["rev-parse", "HEAD"], SHA_NEW_1),
        ok_step("cargo", &["xtask", "check"], ""),
        ok_step("cargo", &["xtask", "test"], ""),
        ok_step("git", &["worktree", "remove", "--force", "/tmp/wt-try-err2"], ""),
    ]);
    assert!(
        run_with_runner(
            Path::new("/repo"),
            &args_vec(&[
                &long_branch,
                "--onto",
                "main",
                "--parent",
                "dkubb/add/parent",
                "--push-what-if",
            ]),
            wt,
            "dag-chart",
            &mut r_long,
        )
        .is_err()
    );
    r_long.assert_drained();
}

#[test]
fn propagates_stage2_github_api_errors() {
    let wt = Path::new("/tmp/wt-try-err3");
    let push_args = args_vec(&[
        "dkubb/add/child",
        "--onto",
        "main",
        "--parent",
        "dkubb/add/parent",
        "--push-what-if",
    ]);
    let nwo_ok = ok_step(
        "gh",
        &["repo", "view", "--json", "nameWithOwner", "--jq", ".nameWithOwner"],
        "dkubb/symbiote",
    );
    let rules_ok = ok_step("gh", &["api", "repos/dkubb/symbiote/rules/branches/main"], RULES_JSON);
    let checks_ep = format!("repos/dkubb/symbiote/commits/{SHA_NEW_1}/check-runs");
    let gh_tails: Vec<Vec<MockStep>> = vec![
        vec![fail_step(
            "gh",
            &["repo", "view", "--json", "nameWithOwner", "--jq", ".nameWithOwner"],
            "e",
        )],
        vec![ok_step(
            "gh",
            &["repo", "view", "--json", "nameWithOwner", "--jq", ".nameWithOwner"],
            "bad",
        )],
        vec![
            ok_step(
                "gh",
                &["repo", "view", "--json", "nameWithOwner", "--jq", ".nameWithOwner"],
                "dkubb/symbiote",
            ),
            fail_step("gh", &["api", "repos/dkubb/symbiote/rules/branches/main"], "rules err"),
        ],
        vec![
            ok_step(
                "gh",
                &["repo", "view", "--json", "nameWithOwner", "--jq", ".nameWithOwner"],
                "dkubb/symbiote",
            ),
            ok_step("gh", &["api", "repos/dkubb/symbiote/rules/branches/main"], "not-json"),
        ],
        vec![
            ok_step(
                "gh",
                &["repo", "view", "--json", "nameWithOwner", "--jq", ".nameWithOwner"],
                "dkubb/symbiote",
            ),
            ok_step("gh", &["api", "repos/dkubb/symbiote/rules/branches/main"], RULES_JSON),
            fail_step("gh", &["api", &checks_ep], "api err"),
        ],
        vec![nwo_ok, rules_ok, ok_step("gh", &["api", &checks_ep], "bad-json")],
    ];
    for mut tail in gh_tails {
        tail.push(ok_step("git", &["worktree", "remove", "--force", "/tmp/wt-try-err3"], ""));
        let mut steps = local_stage2_prefix("/tmp/wt-try-err3");
        steps.extend(tail);
        let mut r = MockRunner::new(steps);
        assert!(run_with_runner(Path::new("/repo"), &push_args, wt, "dag-chart", &mut r).is_err());
        r.assert_drained();
    }
}

#[test]
fn propagates_stage2_push_and_workflow_dispatch_errors() {
    let wt = Path::new("/tmp/wt-try-err3");
    let push_args = args_vec(&[
        "dkubb/add/child",
        "--onto",
        "main",
        "--parent",
        "dkubb/add/parent",
        "--push-what-if",
    ]);
    let checks_ep = format!("repos/dkubb/symbiote/commits/{SHA_NEW_1}/check-runs");
    let refspec = format!("{SHA_NEW_1}:refs/heads/dkubb/try/reparent-child");
    let tails: Vec<Vec<MockStep>> = vec![
        vec![
            ok_step(
                "gh",
                &["repo", "view", "--json", "nameWithOwner", "--jq", ".nameWithOwner"],
                "dkubb/symbiote",
            ),
            ok_step("gh", &["api", "repos/dkubb/symbiote/rules/branches/main"], RULES_JSON),
            ok_step("gh", &["api", &checks_ep], CHECKS_EMPTY_JSON),
            fail_step("git", &["push", "--force", "origin", &refspec], "push err"),
            ok_step("git", &["worktree", "remove", "--force", "/tmp/wt-try-err3"], ""),
        ],
        vec![
            ok_step(
                "gh",
                &["repo", "view", "--json", "nameWithOwner", "--jq", ".nameWithOwner"],
                "dkubb/symbiote",
            ),
            ok_step("gh", &["api", "repos/dkubb/symbiote/rules/branches/main"], RULES_JSON),
            ok_step("gh", &["api", &checks_ep], CHECKS_EMPTY_JSON),
            ok_step("git", &["push", "--force", "origin", &refspec], ""),
            fail_step(
                "gh",
                &["workflow", "run", "ci.yml", "--ref", "dkubb/try/reparent-child"],
                "err",
            ),
            ok_step("git", &["worktree", "remove", "--force", "/tmp/wt-try-err3"], ""),
        ],
    ];
    for tail in tails {
        let mut steps = local_stage2_prefix("/tmp/wt-try-err3");
        steps.extend(tail);
        let mut r = MockRunner::new(steps);
        assert!(run_with_runner(Path::new("/repo"), &push_args, wt, "dag-chart", &mut r).is_err());
        r.assert_drained();
    }
}

#[test]
fn propagates_stage3_git_and_checkout_errors() {
    let wt = Path::new("/tmp/wt-try-err4");
    let collapse_args = args_vec(&[
        "dkubb/add/child",
        "--onto",
        "main",
        "--parent",
        "dkubb/add/parent",
        "--collapse",
    ]);
    let base_prefix = || {
        vec![
            ok_step("git", &["rev-parse", "--verify", "origin/main"], SHA_GP),
            ok_step("git", &["rev-parse", "--verify", "dkubb/add/parent"], SHA_PARENT),
            ok_step("git", &["rev-parse", "--verify", "dkubb/add/child"], SHA_BRANCH),
            ok_step("git", &["merge-base", SHA_PARENT, SHA_GP], SHA_GP),
            ok_step(
                "git",
                &["rev-list", "--reverse", &format!("{SHA_PARENT}..{SHA_BRANCH}")],
                SHA_NEW_1,
            ),
            ok_step("git", &["worktree", "add", "--detach", "/tmp/wt-try-err4", SHA_GP], ""),
            ok_step("git", &["cherry-pick", &format!("{SHA_PARENT}..{SHA_BRANCH}")], ""),
            ok_step("git", &["rev-parse", "HEAD"], SHA_NEW_1),
            ok_step("cargo", &["xtask", "check"], ""),
            ok_step("cargo", &["xtask", "test"], ""),
            ok_step(
                "gh",
                &["repo", "view", "--json", "nameWithOwner", "--jq", ".nameWithOwner"],
                "dkubb/symbiote",
            ),
            ok_step("gh", &["api", "repos/dkubb/symbiote/rules/branches/main"], RULES_JSON),
            ok_step(
                "gh",
                &["api", &format!("repos/dkubb/symbiote/commits/{SHA_NEW_1}/check-runs")],
                CHECKS_GREEN_JSON,
            ),
        ]
    };
    let tails = vec![
        vec![
            fail_step(
                "git",
                &["rev-list", "--reverse", &format!("{SHA_GP}..{SHA_NEW_1}")],
                "rev err",
            ),
            ok_step("git", &["push", "origin", ":refs/heads/dkubb/try/reparent-child"], ""),
            ok_step("git", &["worktree", "remove", "--force", "/tmp/wt-try-err4"], ""),
        ],
        vec![
            ok_step(
                "git",
                &["rev-list", "--reverse", &format!("{SHA_GP}..{SHA_NEW_1}")],
                "bad-sha",
            ),
            ok_step("git", &["push", "origin", ":refs/heads/dkubb/try/reparent-child"], ""),
            ok_step("git", &["worktree", "remove", "--force", "/tmp/wt-try-err4"], ""),
        ],
        vec![
            ok_step(
                "git",
                &["rev-list", "--reverse", &format!("{SHA_GP}..{SHA_NEW_1}")],
                SHA_NEW_1,
            ),
            fail_step("git", &["checkout", "--detach", SHA_NEW_1], "co err"),
            ok_step("git", &["push", "origin", ":refs/heads/dkubb/try/reparent-child"], ""),
            ok_step("git", &["worktree", "remove", "--force", "/tmp/wt-try-err4"], ""),
        ],
    ];
    for tail in tails {
        let mut steps = base_prefix();
        steps.extend(tail);
        let mut r = MockRunner::new(steps);
        assert!(
            run_with_runner(Path::new("/repo"), &collapse_args, wt, "dag-chart", &mut r).is_err()
        );
        r.assert_drained();
    }
}
