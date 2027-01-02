use std::collections::{BTreeSet, VecDeque};
use std::fs;
use std::io;
use std::num::NonZeroU64;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use crate::domain::{
    AttemptProgress, FullGitSha, GateKind, GitBranchName, GitRemoteName, ReparentTargetKind,
    TaskId, WhatIfCiState,
};
use crate::merge_pr::{CommandOutput, CommandRunner, SystemCommandRunner};

use super::{
    BranchRollbackOutcome, CollapsePlan, CompleteCheckRuns, LatestDispatchAttempt, OutcomeStage,
    OwnedTempDir, OwnedTempDirError, PlanEditOutcome, RtiCandidateRange, SOURCE_COMMIT_LOG_FORMAT,
    TaskEdge, TryReparentArgs, TryReparentMode, VerifiedProgress, WhatIfCheckVerdict, WhatIfRef,
    classify_plan_edit_outcome, count_plan_yaml_edge_matches, evaluate_what_if_check_runs,
    find_active_worktree_for_branch, format_outcome, next_deterministic_committer_timestamp,
    parse_args, parse_bisect_start, parse_observed_probe_oid, parse_rebase_head_name,
    parse_rebase_update_refs, parse_source_commit_metadata_lines, parse_unix_timestamp,
    rollback_state_summary, run_and_print, run_with_runner,
};

const SHA_GP: &str = "1111111111111111111111111111111111111111";
const SHA_FORK: &str = "2222222222222222222222222222222222222222";
const SHA_P1: &str = "3333333333333333333333333333333333333333";
const SHA_P2: &str = "4444444444444444444444444444444444444444";
const SHA_PARENT: &str = "5555555555555555555555555555555555555555";
const SHA_BRANCH: &str = "6666666666666666666666666666666666666666";
const SHA_NEW_1: &str = "7777777777777777777777777777777777777777";
const SHA_NEW_2: &str = "8888888888888888888888888888888888888888";
const SHA_OLD_PROBE: &str = "9999999999999999999999999999999999999999";

const RULES_JSON: &str = r#"[{"type":"required_status_checks","parameters":{"required_status_checks":[{"context":"CI Gate"},{"context":"Coverage Gate"}]}}]"#;
const CHECKS_GREEN_JSON: &str = r#"{"total_count":2,"check_runs":[{"id":1,"name":"CI Gate","status":"completed","conclusion":"success","check_suite":{"id":9001}},{"id":2,"name":"Coverage Gate","status":"completed","conclusion":"success","check_suite":{"id":9001}}]}"#;
const CHECKS_EMPTY_JSON: &str = r#"{"total_count":0,"check_runs":[]}"#;
const CHECKS_PENDING_JSON: &str = r#"{"total_count":1,"check_runs":[{"id":1,"name":"CI Gate","status":"in_progress","conclusion":null,"check_suite":{"id":9001}}]}"#;
const CHECKS_MISSING_ONE_JSON: &str = r#"{"total_count":1,"check_runs":[{"id":1,"name":"CI Gate","status":"completed","conclusion":"success","check_suite":{"id":9001}}]}"#;
const CHECKS_FAILED_JSON: &str = r#"{"total_count":1,"check_runs":[{"id":1,"name":"CI Gate","status":"completed","conclusion":"failure","check_suite":{"id":9001}}]}"#;
const WD_RUNS_EMPTY_JSON: &str = r#"[{"total_count":0,"workflow_runs":[]}]"#;

struct MockStep {
    program: &'static str,
    args: Vec<String>,
    expected_cwd: Option<PathBuf>,
    expected_envs: Option<Vec<(String, String)>>,
    write_file: Option<(PathBuf, String)>,
    result: Result<CommandOutput, String>,
}

impl MockStep {
    fn with_cwd(mut self, cwd: &Path) -> Self {
        self.expected_cwd = Some(cwd.to_path_buf());
        self
    }

    fn with_write(mut self, path: PathBuf, content: impl Into<String>) -> Self {
        self.write_file = Some((path, content.into()));
        self
    }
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
    fn run(&mut self, program: &str, args: &[&str], cwd: &Path) -> Result<CommandOutput, String> {
        self.run_with_env(program, args, cwd, &[])
    }

    fn run_with_timeout(
        &mut self,
        program: &str,
        args: &[&str],
        cwd: &Path,
        _timeout: Duration,
    ) -> Result<CommandOutput, String> {
        self.run_with_env(program, args, cwd, &[])
    }

    fn run_with_env(
        &mut self,
        program: &str,
        args: &[&str],
        cwd: &Path,
        envs: &[(&str, &str)],
    ) -> Result<CommandOutput, String> {
        let owned_args: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
        self.recorded.push((program.to_owned(), owned_args.clone()));
        assert!(!self.steps.is_empty(), "unexpected command `{program} {}`", owned_args.join(" "));
        let Some(step) = self.steps.pop_front() else {
            return Err(String::new());
        };
        assert_eq!(program, step.program, "program mismatch");
        assert_eq!(
            owned_args.len(),
            step.args.len(),
            "arg count mismatch for `{program}`: {owned_args:?} vs {:?}",
            step.args
        );
        for (actual, expected) in owned_args.iter().zip(&step.args) {
            if expected == crate::merge_pr::VERIFIED_REMOTE_SLOT {
                assert!(
                    actual.starts_with("__symbiote_verified_") && actual.len() == 52,
                    "expected ephemeral verified remote alias, got `{actual}`"
                );
                let token = format!("symbiote-verified-{}:", &actual[20..]);
                let has_url_key = envs.iter().any(|(_, v)| *v == format!("remote.{actual}.url"));
                let has_push_key =
                    envs.iter().any(|(_, v)| *v == format!("remote.{actual}.pushurl"));
                let has_instead = envs
                    .iter()
                    .any(|(_, v)| *v == "url.https://github.com/dkubb/symbiote.git.insteadOf");
                let has_token = envs.iter().any(|(_, v)| *v == token);
                assert!(
                    has_url_key && has_push_key && has_instead && has_token,
                    "missing verified remote GIT_CONFIG binding for `{actual}`: {envs:?}"
                );
            } else {
                assert_eq!(
                    actual, expected,
                    "arg mismatch for `{program}`: {owned_args:?} vs {:?}",
                    step.args
                );
            }
        }
        if let Some(expected_cwd) = step.expected_cwd {
            assert_eq!(
                cwd,
                expected_cwd.as_path(),
                "cwd mismatch for `{program} {}`",
                owned_args.join(" ")
            );
        }
        if let Some(expected_envs) = step.expected_envs {
            let actual_envs: Vec<(String, String)> =
                envs.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect();
            assert_eq!(actual_envs, expected_envs, "env mismatch for `{program}`");
        }
        if let Some((path, content)) = step.write_file {
            fs::write(&path, content).map_err(|e| format!("mock write {}: {e}", path.display()))?;
        }
        step.result
    }
}

fn mock_step(
    program: &'static str,
    args: &[&str],
    envs: Option<&[(&str, &str)]>,
    status: i32,
    stdout: &str,
    stderr: &str,
) -> MockStep {
    MockStep {
        program,
        args: args.iter().map(|s| (*s).to_owned()).collect(),
        expected_cwd: None,
        expected_envs: envs
            .map(|e| e.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect()),
        write_file: None,
        result: Ok(CommandOutput {
            status_code: Some(status),
            stdout: stdout.to_owned(),
            stderr: stderr.to_owned(),
        }),
    }
}

fn signal_step(program: &'static str, args: &[&str], stderr: &str) -> MockStep {
    MockStep {
        program,
        args: args.iter().map(|s| (*s).to_owned()).collect(),
        expected_cwd: None,
        expected_envs: None,
        write_file: None,
        result: Ok(CommandOutput {
            status_code: None,
            stdout: String::new(),
            stderr: stderr.to_owned(),
        }),
    }
}

fn ok_step(program: &'static str, args: &[&str], stdout: &str) -> MockStep {
    mock_step(program, args, None, 0, stdout, "")
}

fn fail_step(program: &'static str, args: &[&str], stderr: &str) -> MockStep {
    mock_step(program, args, None, 1, "", stderr)
}

fn log_source_step(stdout: &str) -> MockStep {
    ok_step(
        "git",
        &[
            "-c",
            "i18n.commitEncoding=UTF-8",
            "-c",
            "i18n.logOutputEncoding=UTF-8",
            "log",
            "--reverse",
            SOURCE_COMMIT_LOG_FORMAT,
            &format!("{SHA_PARENT}..{SHA_BRANCH}"),
        ],
        stdout,
    )
}

fn source_log_line(sha: &str, ts: u64) -> String {
    format!("{sha}\x1fDev\x1fdev@example.com\x1f{ts}")
}

fn remote_url_step(remote: &str) -> MockStep {
    ok_step("git", &["remote", "get-url", remote], "https://github.com/dkubb/symbiote.git\n")
}

fn owned_wt() -> Result<(OwnedTempDir, String), String> {
    let dir = OwnedTempDir::create_exclusive_in(&std::env::temp_dir())?;
    let wt = dir.worktree_dir().to_string_lossy().into_owned();
    Ok((dir, wt))
}

fn owned_at(path: PathBuf) -> Result<OwnedTempDir, String> {
    OwnedTempDir::create_exclusive_at(path).map_err(|err| format!("{err:?}"))
}

fn fetch_branch_step(remote: &str, branch: &str) -> MockStep {
    let refspec = format!("+refs/heads/{branch}:refs/remotes/{remote}/{branch}");
    ok_step("git", &["fetch", "--no-tags", "--refmap=", remote, &refspec], "")
}

fn verified_fetch_branch_step(remote: &str, branch: &str) -> MockStep {
    let refspec = format!("+refs/heads/{branch}:refs/remotes/{remote}/{branch}");
    ok_step(
        "git",
        &["fetch", "--no-tags", "--refmap=", crate::merge_pr::VERIFIED_REMOTE_SLOT, &refspec],
        "",
    )
}

fn ls_remote_missing_step(remote: &str, branch: &str) -> MockStep {
    let remote_head = format!("refs/heads/{branch}");
    mock_step(
        "git",
        &["ls-remote", "--exit-code", "--heads", remote, &remote_head],
        None,
        2,
        "",
        "",
    )
}

fn verified_ls_remote_missing_step(branch: &str) -> MockStep {
    ls_remote_missing_step(crate::merge_pr::VERIFIED_REMOTE_SLOT, branch)
}

fn ls_remote_exists_step(remote: &str, branch: &str, sha: &str) -> MockStep {
    let remote_head = format!("refs/heads/{branch}");
    ok_step(
        "git",
        &["ls-remote", "--exit-code", "--heads", remote, &remote_head],
        &format!("{sha}\t{remote_head}\n"),
    )
}

fn ref_missing_step(qualified_ref: &str) -> MockStep {
    mock_step("git", &["rev-parse", "--verify", "--quiet", qualified_ref], None, 1, "", "")
}

fn parent_local_only_steps() -> [MockStep; 2] {
    [
        ok_step(
            "git",
            &["rev-parse", "--verify", "--quiet", "refs/heads/dkubb/add/parent"],
            SHA_PARENT,
        ),
        ls_remote_missing_step("origin", "dkubb/add/parent"),
    ]
}

fn verified_parent_local_only_steps() -> [MockStep; 2] {
    [
        ok_step(
            "git",
            &["rev-parse", "--verify", "--quiet", "refs/heads/dkubb/add/parent"],
            SHA_PARENT,
        ),
        verified_ls_remote_missing_step("dkubb/add/parent"),
    ]
}

fn is_ancestor_ok_step() -> MockStep {
    ok_step("git", &["merge-base", "--is-ancestor", SHA_PARENT, SHA_BRANCH], "")
}

fn child_temp_ref() -> String {
    let br = GitBranchName::try_new("dkubb/add/child".to_owned()).ok();
    br.map(|b| WhatIfRef::for_branch(&b)).map_or_default(|r| r.as_str().to_owned())
}

fn delete_probe_step(temp_ref: &str, expected_sha: &str) -> MockStep {
    let lease = format!("--force-with-lease=refs/heads/{temp_ref}:{expected_sha}");
    let refspec = format!(":refs/heads/{temp_ref}");
    ok_step("git", &["push", &lease, crate::merge_pr::VERIFIED_REMOTE_SLOT, &refspec], "")
}

fn ls_remote_probe_step(temp_ref: &str, observed_sha: Option<&str>) -> MockStep {
    let full_ref = format!("refs/heads/{temp_ref}");
    let stdout = observed_sha.map_or_else(String::new, |sha| format!("{sha}\t{full_ref}\n"));
    ok_step(
        "git",
        &["ls-remote", "--heads", crate::merge_pr::VERIFIED_REMOTE_SLOT, &full_ref],
        &stdout,
    )
}

fn push_probe_lease_step(temp_ref: &str, sha: &str, expected_remote_oid: Option<&str>) -> MockStep {
    let lease = match expected_remote_oid {
        Some(oid) => format!("--force-with-lease=refs/heads/{temp_ref}:{oid}"),
        None => format!("--force-with-lease=refs/heads/{temp_ref}:"),
    };
    let refspec = format!("{sha}:refs/heads/{temp_ref}");
    ok_step("git", &["push", &lease, crate::merge_pr::VERIFIED_REMOTE_SLOT, &refspec], "")
}

fn verify_remote_steps() -> [MockStep; 3] {
    [
        ok_step(
            "gh",
            &["repo", "view", "--json", "nameWithOwner", "--jq", ".nameWithOwner"],
            "dkubb/symbiote\n",
        ),
        ok_step(
            "git",
            &["remote", "get-url", "--all", "origin"],
            "https://github.com/dkubb/symbiote.git\n",
        ),
        ok_step(
            "git",
            &["remote", "get-url", "--push", "--all", "origin"],
            "https://github.com/dkubb/symbiote.git\n",
        ),
    ]
}

fn rules_api_step(body: &str) -> MockStep {
    ok_step(
        "gh",
        &[
            "api",
            "--paginate",
            "--hostname",
            "github.com",
            "repos/dkubb/symbiote/rules/branches/main?per_page=100",
        ],
        body,
    )
}

fn checks_api_step(sha: &str, body: &str) -> MockStep {
    let ep = format!("repos/dkubb/symbiote/commits/{sha}/check-runs?per_page=100");
    ok_step("gh", &["api", "--paginate", "--hostname", "github.com", &ep], body)
}

fn wd_runs_empty_step(sha: &str) -> MockStep {
    let ep = format!(
        "repos/dkubb/symbiote/actions/workflows/ci.yml/runs?head_sha={sha}&event=workflow_dispatch&per_page=100"
    );
    ok_step(
        "gh",
        &["api", "--paginate", "--slurp", "--hostname", "github.com", &ep],
        WD_RUNS_EMPTY_JSON,
    )
}

fn wd_runs_ok_step(sha: &str) -> MockStep {
    let ep = format!(
        "repos/dkubb/symbiote/actions/workflows/ci.yml/runs?head_sha={sha}&event=workflow_dispatch&per_page=100"
    );
    let body = format!(
        r#"[{{"total_count":1,"workflow_runs":[{{"id":101,"run_number":1,"run_attempt":1,"event":"workflow_dispatch","head_sha":"{sha}","status":"completed","conclusion":"success","check_suite_id":9001}}]}}]"#
    );
    ok_step("gh", &["api", "--paginate", "--slurp", "--hostname", "github.com", &ep], &body)
}

fn wd_runs_in_progress_step(sha: &str) -> MockStep {
    let ep = format!(
        "repos/dkubb/symbiote/actions/workflows/ci.yml/runs?head_sha={sha}&event=workflow_dispatch&per_page=100"
    );
    let body = format!(
        r#"[{{"total_count":1,"workflow_runs":[{{"id":101,"run_number":1,"run_attempt":1,"event":"workflow_dispatch","head_sha":"{sha}","status":"in_progress","conclusion":null,"check_suite_id":9001}}]}}]"#
    );
    ok_step("gh", &["api", "--paginate", "--slurp", "--hostname", "github.com", &ep], &body)
}

fn wd_runs_failed_step(sha: &str) -> MockStep {
    let ep = format!(
        "repos/dkubb/symbiote/actions/workflows/ci.yml/runs?head_sha={sha}&event=workflow_dispatch&per_page=100"
    );
    let body = format!(
        r#"[{{"total_count":1,"workflow_runs":[{{"id":102,"run_number":2,"run_attempt":1,"event":"workflow_dispatch","head_sha":"{sha}","status":"completed","conclusion":"failure","check_suite_id":9002}}]}}]"#
    );
    ok_step("gh", &["api", "--paginate", "--slurp", "--hostname", "github.com", &ep], &body)
}

fn ls_files_conflict_step() -> MockStep {
    ok_step("git", &["ls-files", "-u"], "100644 deadbeef 1\tfile.rs\n")
}

fn test_sha(raw: &str) -> Result<FullGitSha, String> {
    FullGitSha::try_new(raw.to_owned()).map_err(|err| err.to_string())
}

fn attempt_for(suite_ids: &[u64], progress: AttemptProgress) -> LatestDispatchAttempt {
    let mut nz_ids: BTreeSet<NonZeroU64> =
        suite_ids.iter().copied().filter_map(NonZeroU64::new).collect();
    let Some(latest) = nz_ids.pop_last() else {
        return LatestDispatchAttempt::absent();
    };
    let verified_progress = match progress {
        AttemptProgress::NoDispatch | AttemptProgress::InProgress => VerifiedProgress::InProgress,
        AttemptProgress::CompletedSuccess => VerifiedProgress::Succeeded,
        AttemptProgress::CompletedFailed => VerifiedProgress::Failed {
            detail: "latest workflow_dispatch attempt finished with `cancelled`".to_owned(),
        },
    };
    LatestDispatchAttempt::verified(latest, verified_progress, nz_ids)
}

fn show_ts_step(sha: &str, ts: u64) -> MockStep {
    ok_step(
        "git",
        &[
            "-c",
            "i18n.commitEncoding=UTF-8",
            "-c",
            "i18n.logOutputEncoding=UTF-8",
            "show",
            "-s",
            "--format=%ct",
            sha,
        ],
        &format!("{ts}\n"),
    )
}

fn pick_ok_step(sha: &str, expected_ts: u64) -> MockStep {
    let date = format!("@{expected_ts} +0000");
    mock_step(
        "git",
        &[
            "-c",
            "commit.gpgsign=false",
            "-c",
            "rerere.enabled=false",
            "-c",
            "i18n.commitEncoding=UTF-8",
            "-c",
            "i18n.logOutputEncoding=UTF-8",
            "cherry-pick",
            sha,
        ],
        Some(&[
            ("GIT_COMMITTER_NAME", "Dev"),
            ("GIT_COMMITTER_EMAIL", "dev@example.com"),
            ("GIT_COMMITTER_DATE", &date),
        ]),
        0,
        "",
        "",
    )
}

fn pick_fail_step(sha: &str, expected_ts: u64) -> MockStep {
    let date = format!("@{expected_ts} +0000");
    mock_step(
        "git",
        &[
            "-c",
            "commit.gpgsign=false",
            "-c",
            "rerere.enabled=false",
            "-c",
            "i18n.commitEncoding=UTF-8",
            "-c",
            "i18n.logOutputEncoding=UTF-8",
            "cherry-pick",
            sha,
        ],
        Some(&[
            ("GIT_COMMITTER_NAME", "Dev"),
            ("GIT_COMMITTER_EMAIL", "dev@example.com"),
            ("GIT_COMMITTER_DATE", &date),
        ]),
        1,
        "",
        "CONFLICT",
    )
}

const TS_TARGET: u64 = 1_700_000_000;
const TS_COMMIT_1: u64 = 1_700_000_010;
const TS_COMMIT_2: u64 = 1_700_000_020;

fn reuse_wt_steps(target: &str) -> [MockStep; 2] {
    [
        ok_step("git", &["checkout", "--detach", "--force", target], ""),
        ok_step("git", &["clean", "-fdx", "-e", "/target"], ""),
    ]
}

fn cargo_xtask_ok_step(wt: &str, subcmd: &str) -> MockStep {
    let target_dir = format!("{wt}/target");
    mock_step("cargo", &["xtask", subcmd], Some(&[("CARGO_TARGET_DIR", &target_dir)]), 0, "", "")
        .with_cwd(Path::new(wt))
}

fn cargo_xtask_rti_ok_step(wt: &str, commit: &str) -> MockStep {
    let target_dir = format!("{wt}/target");
    mock_step(
        "cargo",
        &["xtask", "rti", commit],
        Some(&[("CARGO_TARGET_DIR", &target_dir)]),
        0,
        "",
        "",
    )
    .with_cwd(Path::new(wt))
}

fn cargo_xtask_rti_fail_step(wt: &str, commit: &str, stderr: &str) -> MockStep {
    let target_dir = format!("{wt}/target");
    mock_step(
        "cargo",
        &["xtask", "rti", commit],
        Some(&[("CARGO_TARGET_DIR", &target_dir)]),
        3,
        "",
        stderr,
    )
    .with_cwd(Path::new(wt))
}

fn cargo_xtask_rti_infra_step(
    wt: &str,
    commit: &str,
    status_code: Option<i32>,
    stderr: &str,
) -> MockStep {
    let target_dir = format!("{wt}/target");
    MockStep {
        program: "cargo",
        args: vec!["xtask".to_owned(), "rti".to_owned(), commit.to_owned()],
        expected_cwd: Some(PathBuf::from(wt)),
        expected_envs: Some(vec![("CARGO_TARGET_DIR".to_owned(), target_dir)]),
        write_file: None,
        result: Ok(CommandOutput { status_code, stdout: String::new(), stderr: stderr.to_owned() }),
    }
}

fn worktree_list_clean_str() -> &'static str {
    static CLEAN_PORCELAIN: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    CLEAN_PORCELAIN.get_or_init(|| {
        let dir =
            std::env::temp_dir().join(format!("symbiote-mock-clean-wt-{}", std::process::id()));
        drop(fs::create_dir_all(dir.join(".git")));
        format!(
            "worktree {}\nHEAD 1111111111111111111111111111111111111111\nbranch refs/heads/main\n",
            dir.display()
        )
    })
}

fn not_symbolic_ref_step(branch: &str) -> MockStep {
    let full_ref = format!("refs/heads/{branch}");
    mock_step("git", &["symbolic-ref", "--quiet", &full_ref], None, 1, "", "")
}

fn clean_status_step() -> MockStep {
    ok_step("git", &["status", "--porcelain", "--untracked-files=normal"], "")
}

fn dag_chart_version_step() -> MockStep {
    ok_step("dag-chart", &["--version"], "dag-chart 0.1.0\n")
}

fn worktree_list_clean_step() -> MockStep {
    ok_step("git", &["worktree", "list", "--porcelain"], worktree_list_clean_str())
}

fn collapse_args_vec(with_edge: bool) -> Vec<String> {
    if with_edge {
        args_vec(&[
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
        ])
    } else {
        args_vec(&[
            "dkubb/add/child",
            "--onto",
            "main",
            "--parent",
            "dkubb/add/parent",
            "--collapse",
        ])
    }
}

fn collapse_guards_steps(with_edge: bool) -> Vec<MockStep> {
    let mut steps = vec![not_symbolic_ref_step("dkubb/add/child"), worktree_list_clean_step()];
    if with_edge {
        steps.push(clean_status_step());
        steps.push(dag_chart_version_step());
    }
    steps
}

fn cargo_xtask_fail_step(wt: &str, subcmd: &str, stderr: &str) -> MockStep {
    let target_dir = format!("{wt}/target");
    let code = if subcmd == "check" { 3 } else { 1 };
    mock_step(
        "cargo",
        &["xtask", subcmd],
        Some(&[("CARGO_TARGET_DIR", &target_dir)]),
        code,
        "",
        stderr,
    )
    .with_cwd(Path::new(wt))
}

fn cargo_xtask_check_infra_step(wt: &str, status_code: Option<i32>, stderr: &str) -> MockStep {
    let target_dir = format!("{wt}/target");
    MockStep {
        program: "cargo",
        args: vec!["xtask".to_owned(), "check".to_owned()],
        expected_cwd: Some(PathBuf::from(wt)),
        expected_envs: Some(vec![("CARGO_TARGET_DIR".to_owned(), target_dir)]),
        write_file: None,
        result: Ok(CommandOutput { status_code, stdout: String::new(), stderr: stderr.to_owned() }),
    }
}

fn args_vec(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| (*s).to_owned()).collect()
}

#[test]
fn parses_valid_and_invalid_cli_arguments() -> Result<(), String> {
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
    ]))?;
    let expected_edge = TaskEdge::try_new(
        TaskId::try_new("T-CHILD".to_owned()).map_err(|e| e.to_string())?,
        TaskId::try_new("T-PARENT".to_owned()).map_err(|e| e.to_string())?,
    )?;
    assert_eq!(
        parsed,
        TryReparentArgs {
            branch: GitBranchName::try_new("dkubb/add/child".to_owned())
                .map_err(|e| e.to_string())?,
            grandparent: GitBranchName::try_new("main".to_owned()).map_err(|e| e.to_string())?,
            parent: Some(
                GitBranchName::try_new("dkubb/add/parent".to_owned()).map_err(|e| e.to_string())?,
            ),
            remote: GitRemoteName::try_new("upstream".to_owned()).map_err(|e| e.to_string())?,
            mode: TryReparentMode::Collapse { task_edge: Some(expected_edge.clone()) },
            bisect_parent_prefix: true,
        }
    );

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
    ]))?;
    assert_eq!(alt_forms.mode, TryReparentMode::Collapse { task_edge: Some(expected_edge) });
    Ok(())
}

#[test]
fn rejects_invalid_cli_arguments_with_exact_diagnostics() -> Result<(), String> {
    let bad_cases: &[(&[&str], &str)] = &[
        (&[], "missing `<BRANCH>`"),
        (&["dkubb/add/child"], "missing `--onto <GRANDPARENT>`"),
        (&["--onto", "main"], "missing `<BRANCH>`"),
        (&["--bad-flag"], "unsupported try-reparent argument"),
        (&["dkubb/add/child", "--onto"], "`--onto` requires a value"),
        (&["dkubb/add/child", "--onto", "main", "--parent"], "`--parent` requires a value"),
        (&["dkubb/add/child", "--onto", "main", "--remote"], "`--remote` requires a value"),
        (&["dkubb/add/child", "--onto", "main", "--task"], "`--task` requires a value"),
        (&["dkubb/add/child", "--onto", "main", "--dep"], "`--dep` requires a value"),
        (&["dkubb/add/child", "--onto", "main", "--onto", "dev"], "duplicate `--onto`"),
        (&["dkubb/add/child", "second-branch", "--onto", "main"], "duplicate `<BRANCH>`"),
        (&["bad branch", "--onto", "main"], "invalid `<BRANCH>`"),
        (&["dkubb/add/child", "--onto", "bad branch"], "invalid `--onto`"),
        (&["main", "--onto", "main"], "must differ"),
        (&["dkubb/add/child", "--onto", "main", "--parent", "bad branch"], "invalid `--parent`"),
        (&["dkubb/add/child", "--onto", "main", "--parent", "main"], "must differ from both"),
        (
            &["dkubb/add/child", "--onto", "main", "--parent", "dkubb/add/child"],
            "must differ from both",
        ),
        (&["dkubb/add/child", "--onto", "main", "--remote", "-bad"], "invalid `--remote`"),
        (&["dkubb/add/child", "--onto", "main", "--task", "T-CHILD"], "must be provided together"),
        (&["dkubb/add/child", "--onto", "main", "--dep", "T-PARENT"], "must be provided together"),
        (
            &["dkubb/add/child", "--onto", "main", "--task", "T-CHILD", "--dep", "T-PARENT"],
            "require `--collapse`",
        ),
        (
            &[
                "dkubb/add/child",
                "--onto",
                "main",
                "--collapse",
                "--task",
                "bad id",
                "--dep",
                "T-PARENT",
            ],
            "invalid `--task`",
        ),
        (
            &[
                "dkubb/add/child",
                "--onto",
                "main",
                "--collapse",
                "--task",
                "T-CHILD",
                "--dep",
                "bad id",
            ],
            "invalid `--dep`",
        ),
        (
            &[
                "dkubb/add/child",
                "--onto",
                "main",
                "--collapse",
                "--task",
                "T-SAME",
                "--dep",
                "T-SAME",
            ],
            "must differ",
        ),
    ];
    for (case, expect_err) in bad_cases {
        let err = parse_args(&args_vec(case))
            .err()
            .ok_or_else(|| format!("expected error for args: {case:?}"))?;
        assert!(err.contains(expect_err), "case={case:?}, err={err}, expect={expect_err}");
    }
    Ok(())
}

#[test]
fn derives_what_if_refs_and_evaluates_check_runs() -> Result<(), String> {
    let derive_str = |raw: &str| -> Result<String, String> {
        let br = GitBranchName::try_new(raw.to_owned()).map_err(|e| e.to_string())?;
        let what_if = WhatIfRef::for_branch(&br);
        assert!(GitBranchName::try_new(what_if.as_str().to_owned()).is_ok());
        assert!(what_if.as_str().len() <= 256);
        Ok(what_if.as_str().to_owned())
    };
    let child_add = derive_str("dkubb/add/child")?;
    let child_fix = derive_str("dkubb/fix/child")?;
    assert_eq!(child_add, "dkubb/try/reparent-dkubb-add-child-4992f5ba72b0ac3a");
    assert_ne!(child_add, child_fix);
    assert!(child_fix.starts_with("dkubb/try/reparent-dkubb-fix-child-"));
    // Distinct punctuation variants must never collide.
    assert_ne!(derive_str("a/b")?, derive_str("a-b")?);
    assert_ne!(derive_str("a/b")?, derive_str("a_b")?);

    let normal = derive_str("dkubb/add/Feature_One.v2")?;
    assert!(normal.starts_with("dkubb/try/reparent-dkubb-add-feature-one-v2-"));
    let punctuation_only = derive_str("___")?;
    assert!(punctuation_only.starts_with("dkubb/try/reparent-branch-"));
    let leading_sep = derive_str("_a")?;
    assert!(leading_sep.starts_with("dkubb/try/reparent-a-"));
    let repeated_sep = derive_str("a__b")?;
    assert!(repeated_sep.starts_with("dkubb/try/reparent-a-b-"));
    let trailing_sep = derive_str("dkubb/add/slug__")?;
    assert!(trailing_sep.starts_with("dkubb/try/reparent-dkubb-add-slug-"));

    // Long branches (221..=256 bytes, including separator at truncation boundary) stay bounded <= 256 bytes.
    let long_221 = derive_str(&"a".repeat(221))?;
    let long_256 = derive_str(&format!("{}-{}", "a".repeat(219), "b".repeat(36)))?;
    assert_eq!(long_221.len(), 256);
    assert!(long_256.len() <= 256);
    assert_ne!(long_221, long_256);
    Ok(())
}

#[test]
fn evaluates_what_if_check_runs_with_verified_workflow_dispatch_suites() -> Result<(), String> {
    let head = test_sha(SHA_NEW_1)?;
    let required = BTreeSet::from(["CI Gate".to_owned(), "Coverage Gate".to_owned()]);
    let empty_attempt = LatestDispatchAttempt::absent();
    let wd_attempt = attempt_for(&[9001], AttemptProgress::CompletedSuccess);
    assert_eq!(
        evaluate_what_if_check_runs(CHECKS_EMPTY_JSON, &head, &required, &empty_attempt),
        Ok(WhatIfCheckVerdict::Empty)
    );
    // Without a verified workflow_dispatch attempt, unrelated suites always yield Empty.
    for unrelated in
        [CHECKS_GREEN_JSON, CHECKS_PENDING_JSON, CHECKS_MISSING_ONE_JSON, CHECKS_FAILED_JSON]
    {
        assert_eq!(
            evaluate_what_if_check_runs(unrelated, &head, &required, &empty_attempt),
            Ok(WhatIfCheckVerdict::Empty)
        );
    }
    assert_eq!(
        evaluate_what_if_check_runs(CHECKS_GREEN_JSON, &head, &required, &wd_attempt),
        Ok(WhatIfCheckVerdict::Passed)
    );
    assert_eq!(
        evaluate_what_if_check_runs(CHECKS_PENDING_JSON, &head, &required, &wd_attempt),
        Ok(WhatIfCheckVerdict::Pending(vec!["CI Gate (in_progress)".to_owned()]))
    );
    assert_eq!(
        evaluate_what_if_check_runs(
            CHECKS_PENDING_JSON,
            &head,
            &required,
            &attempt_for(&[9001], AttemptProgress::InProgress),
        ),
        Ok(WhatIfCheckVerdict::Pending(vec!["CI Gate (in_progress)".to_owned()]))
    );
    assert_eq!(
        evaluate_what_if_check_runs(CHECKS_MISSING_ONE_JSON, &head, &required, &wd_attempt),
        Ok(WhatIfCheckVerdict::Pending(vec!["Coverage Gate".to_owned()]))
    );
    assert!(matches!(
        evaluate_what_if_check_runs(CHECKS_FAILED_JSON, &head, &required, &wd_attempt),
        Ok(WhatIfCheckVerdict::Failed(_))
    ));
    assert!(matches!(
        evaluate_what_if_check_runs(
            CHECKS_FAILED_JSON,
            &head,
            &required,
            &attempt_for(&[9001], AttemptProgress::CompletedFailed),
        ),
        Ok(WhatIfCheckVerdict::Failed(reason)) if reason.contains("CI Gate")
    ));
    Ok(())
}

#[test]
fn evaluates_full_workflow_dispatch_and_paginated_multi_attempt_suites() -> Result<(), String> {
    let head = test_sha(SHA_NEW_1)?;
    let required = BTreeSet::from(["CI Gate".to_owned(), "Coverage Gate".to_owned()]);
    let wd_attempt = attempt_for(&[9001], AttemptProgress::CompletedSuccess);
    // Complete green workflow_dispatch check set bound to verified check_suite.id 9001.
    let full_workflow_dispatch_req = BTreeSet::from([
        "CI Gate (fmt, check, clippy, test, docs, doc-build, verify, commit-msg, verus)".to_owned(),
        "Supply-Chain Gate (cargo-deny)".to_owned(),
        "Coverage Gate (4-axis nightly llvm-cov)".to_owned(),
    ]);
    assert_eq!(
        evaluate_what_if_check_runs(
            r#"{"total_count":7,"check_runs":[
                {"id":1,"name":"Merge Conflict Gate","status":"completed","conclusion":"skipped","check_suite":{"id":9001}},
                {"id":2,"name":"CI Gate (fmt, check, clippy, test, docs, doc-build, verify, commit-msg, verus)","status":"completed","conclusion":"success","check_suite":{"id":9001}},
                {"id":3,"name":"Supply-Chain Gate (cargo-deny)","status":"completed","conclusion":"success","check_suite":{"id":9001}},
                {"id":4,"name":"Coverage Gate (4-axis nightly llvm-cov)","status":"completed","conclusion":"success","check_suite":{"id":9001}},
                {"id":5,"name":"Fail-Fast Cancel (CI Gate)","status":"completed","conclusion":"skipped","check_suite":{"id":9001}},
                {"id":6,"name":"Fail-Fast Cancel (Supply-Chain Gate)","status":"completed","conclusion":"skipped","check_suite":{"id":9001}},
                {"id":7,"name":"Fail-Fast Cancel (Coverage Gate)","status":"completed","conclusion":"skipped","check_suite":{"id":9001}}
            ]}"#,
            &head,
            &full_workflow_dispatch_req,
            &wd_attempt,
        ),
        Ok(WhatIfCheckVerdict::Passed)
    );
    // Regression: Merge Conflict Gate SKIPPED alone right after dispatch returns Pending(missing).
    assert_eq!(
        evaluate_what_if_check_runs(
            r#"{"total_count":1,"check_runs":[
                {"id":1,"name":"Merge Conflict Gate","status":"completed","conclusion":"skipped","check_suite":{"id":9001}}
            ]}"#,
            &head,
            &required,
            &wd_attempt,
        ),
        Ok(WhatIfCheckVerdict::Pending(vec!["CI Gate".to_owned(), "Coverage Gate".to_owned()]))
    );
    // Paginated completeness + attempt scoping: superseded failed attempt 9001 never poisons green 9002,
    // and incomplete latest attempt 9002 is always Pending even with empty check runs or failed 9001!
    let multi_page = r#"{"total_count":3,"check_runs":[{"id":1,"name":"CI Gate","status":"completed","conclusion":"failure","check_suite":{"id":9001}},{"id":2,"name":"CI Gate","status":"completed","conclusion":"success","check_suite":{"id":9002}}]}
{"total_count":3,"check_runs":[{"id":3,"name":"Coverage Gate","status":"completed","conclusion":"success","check_suite":{"id":9002}}]}"#;
    assert_eq!(
        evaluate_what_if_check_runs(
            multi_page,
            &head,
            &required,
            &attempt_for(&[9001, 9002], AttemptProgress::CompletedSuccess)
        ),
        Ok(WhatIfCheckVerdict::Passed)
    );
    assert_eq!(
        evaluate_what_if_check_runs(
            CHECKS_EMPTY_JSON,
            &head,
            &required,
            &attempt_for(&[9001, 9002], AttemptProgress::InProgress),
        ),
        Ok(WhatIfCheckVerdict::Pending(vec![
            "awaiting latest workflow_dispatch attempt completion".to_owned(),
        ]))
    );
    Ok(())
}

#[test]
fn rejects_cancelled_or_empty_latest_attempt_even_with_unrelated_green_suite() -> Result<(), String>
{
    let head = test_sha(SHA_NEW_1)?;
    let required = BTreeSet::from(["CI Gate".to_owned(), "Coverage Gate".to_owned()]);
    let unrelated_green = r#"{"total_count":3,"check_runs":[{"id":1,"name":"CI Gate","status":"completed","conclusion":"success","check_suite":{"id":7777}},{"id":2,"name":"Coverage Gate","status":"completed","conclusion":"success","check_suite":{"id":7777}},{"id":3,"name":"Zero Suite","status":"completed","conclusion":"success","check_suite":{"id":0}}]}"#;
    assert_eq!(
        evaluate_what_if_check_runs(
            unrelated_green,
            &head,
            &required,
            &attempt_for(&[9002], AttemptProgress::CompletedFailed),
        ),
        Ok(WhatIfCheckVerdict::Failed(
            "latest workflow_dispatch attempt finished with `cancelled`".to_owned()
        ))
    );
    assert_eq!(
        evaluate_what_if_check_runs(
            unrelated_green,
            &head,
            &required,
            &attempt_for(&[9002], AttemptProgress::CompletedSuccess),
        ),
        Ok(WhatIfCheckVerdict::Pending(vec![
            "awaiting latest workflow_dispatch attempt completion".to_owned(),
        ]))
    );
    assert!(CompleteCheckRuns::parse(r#"{"check_runs":[]}"#, &head).is_err());
    assert!(
        CompleteCheckRuns::parse(
            r#"{"total_count":35,"check_runs":[{"id":1,"name":"CI Gate","status":"completed","conclusion":"success"}]}"#,
            &head,
        )
        .is_err()
    );
    // Overlapping pages: total returned rows == total_count (2) via duplicate IDs, but distinct IDs == 1 < 2!
    let overlap_checks = concat!(
        r#"{"total_count":2,"check_runs":[{"id":1,"name":"CI Gate","status":"completed","conclusion":"success"}]}"#,
        "\n",
        r#"{"total_count":2,"check_runs":[{"id":1,"name":"CI Gate","status":"completed","conclusion":"success"}]}"#,
    );
    assert!(
        CompleteCheckRuns::parse(overlap_checks, &head)
            .is_err_and(|e| e.contains("observed 1 distinct check-run IDs, expected at least 2"))
    );
    let overlap_wd = format!(
        r#"[{{"total_count":2,"workflow_runs":[{{"id":11,"run_number":1,"run_attempt":1,"event":"workflow_dispatch","head_sha":"{SHA_NEW_1}","status":"completed","conclusion":"success","check_suite_id":9001}}]}},{{"total_count":2,"workflow_runs":[{{"id":11,"run_number":1,"run_attempt":1,"event":"workflow_dispatch","head_sha":"{SHA_NEW_1}","status":"completed","conclusion":"success","check_suite_id":9001}}]}}]"#
    );
    assert!(
        LatestDispatchAttempt::parse(&overlap_wd, &head)
            .is_err_and(|e| e.contains("observed 1 distinct workflow-run IDs, expected at least 2"))
    );
    Ok(())
}

#[test]
fn rejects_unverified_skipped_check_suites_and_accepts_cooccurring_passes() -> Result<(), String> {
    let head = test_sha(SHA_NEW_1)?;
    let required = BTreeSet::from(["CI Gate".to_owned(), "Coverage Gate".to_owned()]);
    let empty_attempt = LatestDispatchAttempt::absent();
    let wd_attempt = attempt_for(&[9001], AttemptProgress::CompletedSuccess);
    // Unrelated check_suite.id (e.g. from pull_request) or missing check_suite never passes without dispatch.
    assert_eq!(
        evaluate_what_if_check_runs(
            r#"{"total_count":3,"check_runs":[
                {"id":1,"name":"Merge Conflict Gate","status":"completed","conclusion":"skipped","check_suite":{"id":7777}},
                {"id":2,"name":"CI Gate","status":"completed","conclusion":"success"},
                {"id":3,"name":"Coverage Gate","status":"completed","conclusion":"success"}
            ]}"#,
            &head,
            &required,
            &empty_attempt,
        ),
        Ok(WhatIfCheckVerdict::Empty)
    );
    assert_eq!(
        evaluate_what_if_check_runs(
            r#"{"total_count":3,"check_runs":[
                {"id":1,"name":"Merge Conflict Gate","status":"completed","conclusion":"skipped"},
                {"id":2,"name":"CI Gate","status":"completed","conclusion":"success"},
                {"id":3,"name":"Coverage Gate","status":"completed","conclusion":"success"}
            ]}"#,
            &head,
            &required,
            &empty_attempt,
        ),
        Ok(WhatIfCheckVerdict::Empty)
    );
    // Verified workflow_dispatch suite with co-occurring Merge Conflict Gate SKIPPED and SUCCESS passes cleanly.
    assert_eq!(
        evaluate_what_if_check_runs(
            r#"{"total_count":4,"check_runs":[
                {"id":1,"name":"Merge Conflict Gate","status":"completed","conclusion":"skipped","check_suite":{"id":9001}},
                {"id":2,"name":"Merge Conflict Gate","status":"completed","conclusion":"success","check_suite":{"id":9001}},
                {"id":3,"name":"CI Gate","status":"completed","conclusion":"success","check_suite":{"id":9001}},
                {"id":4,"name":"Coverage Gate","status":"completed","conclusion":"success","check_suite":{"id":9001}}
            ]}"#,
            &head,
            &required,
            &wd_attempt,
        ),
        Ok(WhatIfCheckVerdict::Passed)
    );
    // Skipped Merge Conflict Gate and helpers from a verified workflow_dispatch suite with zero
    // required checks return Pending (never Empty).
    assert_eq!(
        evaluate_what_if_check_runs(
            r#"{"total_count":3,"check_runs":[
                {"id":1,"name":"Merge Conflict Gate","status":"completed","conclusion":"skipped","check_suite":{"id":9001}},
                {"id":2,"name":"Fail-Fast Cancel (CI Gate)","status":"completed","conclusion":"success","check_suite":{"id":9001}},
                {"id":3,"name":"Fail-Fast Cancel (Supply-Chain Gate)","status":"completed","conclusion":"skipped","check_suite":{"id":9001}}
            ]}"#,
            &head,
            &BTreeSet::new(),
            &wd_attempt,
        ),
        Ok(WhatIfCheckVerdict::Pending(vec![
            "awaiting verification gates for workflow_dispatch run".to_owned(),
        ]))
    );
    // Unverified ignored fail-fast helpers alone with zero required checks still return Empty.
    assert_eq!(
        evaluate_what_if_check_runs(
            r#"{"total_count":1,"check_runs":[
                {"id":1,"name":"Fail-Fast Cancel (CI Gate)","status":"completed","conclusion":"skipped"}
            ]}"#,
            &head,
            &BTreeSet::new(),
            &empty_attempt,
        ),
        Ok(WhatIfCheckVerdict::Empty)
    );
    // If Merge Conflict Gate is explicitly required and has no passing run, SKIPPED fails closed.
    let req_with_merge_conflict = BTreeSet::from(["Merge Conflict Gate".to_owned()]);
    assert!(matches!(
        evaluate_what_if_check_runs(
            r#"{"total_count":1,"check_runs":[{"id":1,"name":"Merge Conflict Gate","status":"completed","conclusion":"skipped","check_suite":{"id":9001}}]}"#,
            &head,
            &req_with_merge_conflict,
            &wd_attempt,
        ),
        Ok(WhatIfCheckVerdict::Failed(_))
    ));
    assert!(matches!(
        evaluate_what_if_check_runs(
            r#"{"total_count":1,"check_runs":[{"id":1,"name":"Other Gate","status":"completed","conclusion":"skipped","check_suite":{"id":9001}}]}"#,
            &head,
            &required,
            &wd_attempt,
        ),
        Ok(WhatIfCheckVerdict::Failed(_))
    ));
    assert!(evaluate_what_if_check_runs("not-json", &head, &required, &empty_attempt).is_err());
    Ok(())
}

#[test]
fn requires_verified_dispatch_pass_on_mixed_suites_with_empty_required_checks() -> Result<(), String>
{
    let head = test_sha(SHA_NEW_1)?;
    let wd_attempt = attempt_for(&[9001], AttemptProgress::CompletedSuccess);
    assert_eq!(
        evaluate_what_if_check_runs(
            r#"{"total_count":2,"check_runs":[
                {"id":1,"name":"Merge Conflict Gate","status":"completed","conclusion":"skipped","check_suite":{"id":9001}},
                {"id":2,"name":"External Lint","status":"completed","conclusion":"success","check_suite":{"id":7777}}
            ]}"#,
            &head,
            &BTreeSet::new(),
            &wd_attempt,
        ),
        Ok(WhatIfCheckVerdict::Pending(vec![
            "awaiting verification gates for workflow_dispatch run".to_owned(),
        ]))
    );
    assert_eq!(
        evaluate_what_if_check_runs(
            r#"{"total_count":2,"check_runs":[
                {"id":1,"name":"Merge Conflict Gate","status":"completed","conclusion":"skipped","check_suite":{"id":9001}},
                {"id":2,"name":"CI Gate","status":"completed","conclusion":"success","check_suite":{"id":9001}}
            ]}"#,
            &head,
            &BTreeSet::new(),
            &wd_attempt,
        ),
        Ok(WhatIfCheckVerdict::Passed)
    );
    let req_ci = BTreeSet::from(["CI Gate".to_owned()]);
    assert_eq!(
        evaluate_what_if_check_runs(
            r#"{"total_count":2,"check_runs":[
                {"id":1,"name":"Merge Conflict Gate","status":"completed","conclusion":"skipped","check_suite":{"id":9001}},
                {"id":2,"name":"CI Gate","status":"completed","conclusion":"success","check_suite":{"id":7777}}
            ]}"#,
            &head,
            &req_ci,
            &wd_attempt,
        ),
        Ok(WhatIfCheckVerdict::Pending(vec!["CI Gate".to_owned()]))
    );
    assert_eq!(
        evaluate_what_if_check_runs(
            r#"{"total_count":1,"check_runs":[
                {"id":1,"name":"Fail-Fast Cancel (CI Gate)","status":"completed","conclusion":"skipped","check_suite":{"id":9001}}
            ]}"#,
            &head,
            &BTreeSet::new(),
            &wd_attempt,
        ),
        Ok(WhatIfCheckVerdict::Pending(vec![
            "awaiting verification gates for workflow_dispatch run".to_owned(),
        ]))
    );
    Ok(())
}

#[test]
fn parses_workflow_dispatch_suite_ids_and_binds_stage2_check_suites() -> Result<(), String> {
    let head = FullGitSha::try_new(SHA_NEW_1.to_owned()).map_err(|e| e.to_string())?;
    // Newer (run_number, run_attempt) = (2, 1) wins even when its check_suite_id (9001) is lower than older (1, 1) (9500).
    let wd_json = format!(
        r#"[
            {{"total_count":5,"workflow_runs":[
                {{"id":10,"run_number":1,"run_attempt":1,"event":"workflow_dispatch","head_sha":"{SHA_NEW_1}","status":"completed","conclusion":"failure","check_suite_id":9500}},
                {{"id":11,"run_number":2,"run_attempt":1,"event":"workflow_dispatch","head_sha":"{SHA_NEW_1}","status":"completed","conclusion":"success","check_suite_id":9001}},
                {{"id":14,"run_number":1,"run_attempt":2,"event":"workflow_dispatch","head_sha":"{SHA_NEW_1}","status":"in_progress","conclusion":null,"check_suite_id":9000}},
                {{"id":12,"run_number":3,"run_attempt":1,"event":"pull_request","head_sha":"{SHA_NEW_1}","status":"completed","conclusion":"success","check_suite_id":9002}},
                {{"id":13,"run_number":4,"run_attempt":1,"event":"workflow_dispatch","head_sha":"{SHA_NEW_2}","status":"completed","conclusion":"success","check_suite_id":9003}}
            ]}}
        ]"#
    );
    let parsed_attempt = LatestDispatchAttempt::parse(&wd_json, &head)?;
    assert_eq!(
        parsed_attempt,
        LatestDispatchAttempt::verified(
            NonZeroU64::new(9001).ok_or("nonzero")?,
            VerifiedProgress::Succeeded,
            BTreeSet::from([
                NonZeroU64::new(9000).ok_or("nonzero")?,
                NonZeroU64::new(9500).ok_or("nonzero")?,
            ]),
        )
    );
    assert!(parsed_attempt.is_verified_dispatch_suite(9001));
    assert!(parsed_attempt.is_verified_dispatch_suite(9000));
    assert!(parsed_attempt.is_verified_dispatch_suite(9500));
    assert!(!parsed_attempt.is_verified_dispatch_suite(9002));
    assert!(!parsed_attempt.is_verified_dispatch_suite(0));
    assert!(!LatestDispatchAttempt::absent().is_verified_dispatch_suite(9001));
    // Re-run (1, 2) reusing suite 9001 supersedes failed (1, 1); same-key multi-run preserves in_progress/failure.
    let wd_rerun_ok = format!(
        r#"[{{"total_count":2,"workflow_runs":[
            {{"id":18,"run_number":1,"run_attempt":1,"event":"workflow_dispatch","head_sha":"{SHA_NEW_1}","status":"completed","conclusion":"failure","check_suite_id":9001}},
            {{"id":19,"run_number":1,"run_attempt":2,"event":"workflow_dispatch","head_sha":"{SHA_NEW_1}","status":"completed","conclusion":"success","check_suite_id":9001}}
        ]}}]"#
    );
    assert_eq!(
        LatestDispatchAttempt::parse(&wd_rerun_ok, &head)?,
        attempt_for(&[9001], AttemptProgress::CompletedSuccess)
    );
    let wd_newer_failed = format!(
        r#"[{{"total_count":2,"workflow_runs":[
            {{"id":30,"run_number":1,"run_attempt":1,"event":"workflow_dispatch","head_sha":"{SHA_NEW_1}","status":"completed","conclusion":"success","check_suite_id":9001}},
            {{"id":31,"run_number":2,"run_attempt":1,"event":"workflow_dispatch","head_sha":"{SHA_NEW_1}","status":"completed","conclusion":"cancelled","check_suite_id":9002}}
        ]}}]"#
    );
    assert_eq!(
        LatestDispatchAttempt::parse(&wd_newer_failed, &head)?,
        attempt_for(&[9001, 9002], AttemptProgress::CompletedFailed)
    );
    let wd_same_key_mix = format!(
        r#"[{{"total_count":3,"workflow_runs":[
            {{"id":25,"run_number":2,"run_attempt":1,"event":"workflow_dispatch","head_sha":"{SHA_NEW_1}","status":"completed","conclusion":"success","check_suite_id":9002}},
            {{"id":26,"run_number":2,"run_attempt":1,"event":"workflow_dispatch","head_sha":"{SHA_NEW_1}","status":"completed","conclusion":"cancelled","check_suite_id":9002}},
            {{"id":27,"run_number":2,"run_attempt":1,"event":"workflow_dispatch","head_sha":"{SHA_NEW_1}","status":"in_progress","conclusion":null,"check_suite_id":9002}}
        ]}}]"#
    );
    assert_eq!(
        LatestDispatchAttempt::parse(&wd_same_key_mix, &head)?,
        attempt_for(&[9002], AttemptProgress::InProgress)
    );
    let wd_same_key_ok_fail = format!(
        r#"[{{"total_count":2,"workflow_runs":[
            {{"id":28,"run_number":2,"run_attempt":1,"event":"workflow_dispatch","head_sha":"{SHA_NEW_1}","status":"completed","conclusion":"cancelled","check_suite_id":9002}},
            {{"id":29,"run_number":2,"run_attempt":1,"event":"workflow_dispatch","head_sha":"{SHA_NEW_1}","status":"completed","conclusion":"success","check_suite_id":9002}}
        ]}}]"#
    );
    assert_eq!(
        LatestDispatchAttempt::parse(&wd_same_key_ok_fail, &head)?,
        attempt_for(&[9002], AttemptProgress::CompletedFailed)
    );
    let wd_in_prog = format!(
        r#"[{{"total_count":1,"workflow_runs":[{{"id":20,"run_number":1,"run_attempt":1,"event":"workflow_dispatch","head_sha":"{SHA_NEW_1}","status":"in_progress","conclusion":null,"check_suite_id":9002}}]}}]"#
    );
    assert_eq!(
        LatestDispatchAttempt::parse(&wd_in_prog, &head)?,
        attempt_for(&[9002], AttemptProgress::InProgress)
    );
    let wd_cancelled = format!(
        r#"[{{"total_count":1,"workflow_runs":[{{"id":21,"run_number":1,"run_attempt":1,"event":"workflow_dispatch","head_sha":"{SHA_NEW_1}","status":"completed","conclusion":"cancelled","check_suite_id":9002}}]}}]"#
    );
    assert_eq!(
        LatestDispatchAttempt::parse(&wd_cancelled, &head)?,
        attempt_for(&[9002], AttemptProgress::CompletedFailed)
    );
    let wd_missing_conc = format!(
        r#"[{{"total_count":1,"workflow_runs":[{{"id":22,"run_number":1,"run_attempt":1,"event":"workflow_dispatch","head_sha":"{SHA_NEW_1}","status":"completed","conclusion":null,"check_suite_id":9002}}]}}]"#
    );
    assert_eq!(
        LatestDispatchAttempt::parse(&wd_missing_conc, &head)?,
        LatestDispatchAttempt::verified(
            NonZeroU64::new(9002).ok_or("nonzero")?,
            VerifiedProgress::Failed {
                detail: "latest workflow_dispatch attempt finished with `missing conclusion`"
                    .to_owned(),
            },
            BTreeSet::new(),
        )
    );
    Ok(())
}

#[test]
fn rejects_malformed_workflow_dispatch_and_check_run_payloads() -> Result<(), String> {
    let head = FullGitSha::try_new(SHA_NEW_1.to_owned()).map_err(|e| e.to_string())?;
    for bad_wd in [
        "[]".to_owned(),
        "bad".to_owned(),
        r#"[{"workflow_runs":[]}]"#.to_owned(),
        format!(
            r#"[{{"total_count":2,"workflow_runs":[{{"id":1,"run_number":1,"run_attempt":1,"event":"workflow_dispatch","head_sha":"{SHA_NEW_1}","status":"completed","conclusion":"success","check_suite_id":9001}}]}}]"#
        ),
        format!(
            r#"[{{"total_count":1,"workflow_runs":[{{"id":1,"run_number":1,"run_attempt":1,"event":"workflow_dispatch","head_sha":"{SHA_NEW_1}","status":"completed","conclusion":"success","check_suite_id":0}}]}}]"#
        ),
        format!(
            r#"[{{"total_count":1,"workflow_runs":[{{"id":1,"run_number":1,"run_attempt":1,"event":"workflow_dispatch","head_sha":"{SHA_NEW_1}","status":"completed","conclusion":"success"}}]}}]"#
        ),
        format!(
            r#"[{{"total_count":1,"workflow_runs":[{{"id":1,"run_number":0,"run_attempt":1,"event":"workflow_dispatch","head_sha":"{SHA_NEW_1}","status":"completed","conclusion":"success","check_suite_id":9001}}]}}]"#
        ),
        format!(
            r#"[{{"total_count":1,"workflow_runs":[{{"id":1,"run_attempt":1,"event":"workflow_dispatch","head_sha":"{SHA_NEW_1}","status":"completed","conclusion":"success","check_suite_id":9001}}]}}]"#
        ),
        format!(
            r#"[{{"total_count":1,"workflow_runs":[{{"id":1,"run_number":1,"run_attempt":0,"event":"workflow_dispatch","head_sha":"{SHA_NEW_1}","status":"completed","conclusion":"success","check_suite_id":9001}}]}}]"#
        ),
        format!(
            r#"[{{"total_count":1,"workflow_runs":[{{"id":1,"run_number":1,"event":"workflow_dispatch","head_sha":"{SHA_NEW_1}","status":"completed","conclusion":"success","check_suite_id":9001}}]}}]"#
        ),
        format!(
            r#"[{{"total_count":2,"workflow_runs":[{{"id":1,"run_number":1,"run_attempt":1,"event":"workflow_dispatch","head_sha":"{SHA_NEW_1}","status":"completed","conclusion":"success","check_suite_id":9001}},{{"id":2,"run_number":1,"run_attempt":1,"event":"workflow_dispatch","head_sha":"{SHA_NEW_1}","status":"completed","conclusion":"success","check_suite_id":9002}}]}}]"#
        ),
        format!(
            r#"[{{"total_count":1,"workflow_runs":[{{"run_number":1,"run_attempt":1,"event":"workflow_dispatch","head_sha":"{SHA_NEW_1}","status":"completed","conclusion":"success","check_suite_id":9001}}]}}]"#
        ),
        format!(
            r#"[{{"total_count":1,"workflow_runs":[{{"id":0,"run_number":1,"run_attempt":1,"event":"workflow_dispatch","head_sha":"{SHA_NEW_1}","status":"completed","conclusion":"success","check_suite_id":9001}}]}}]"#
        ),
        format!(
            r#"[{{"total_count":1,"workflow_runs":[{{"id":10,"run_number":1,"run_attempt":1,"event":"workflow_dispatch","head_sha":"{SHA_NEW_1}","status":"completed","conclusion":"success","check_suite_id":9001}}]}},{{"total_count":1,"workflow_runs":[{{"id":10,"run_number":1,"run_attempt":1,"event":"workflow_dispatch","head_sha":"{SHA_NEW_1}","status":"completed","conclusion":"failure","check_suite_id":9001}}]}}]"#
        ),
    ] {
        assert!(LatestDispatchAttempt::parse(&bad_wd, &head).is_err(), "bad_wd={bad_wd}");
    }
    // Check-runs parser requires nonzero IDs, rejects conflicting duplicate IDs, and deduplicates identical overlap rows.
    for bad_cr in [
        r#"{"total_count":1,"check_runs":[{"name":"CI Gate","status":"completed","conclusion":"success"}]}"#,
        r#"{"total_count":1,"check_runs":[{"id":0,"name":"CI Gate","status":"completed","conclusion":"success"}]}"#,
        "{\"total_count\":1,\"check_runs\":[{\"id\":7,\"name\":\"CI Gate\",\"status\":\"completed\",\"conclusion\":\"success\"}]}\n{\"total_count\":1,\"check_runs\":[{\"id\":7,\"name\":\"CI Gate\",\"status\":\"completed\",\"conclusion\":\"failure\"}]}",
    ] {
        assert!(CompleteCheckRuns::parse(bad_cr, &head).is_err(), "bad_cr={bad_cr}");
    }
    let dedup_cr = "{\"total_count\":1,\"check_runs\":[{\"id\":7,\"name\":\"CI Gate\",\"status\":\"completed\",\"conclusion\":\"success\",\"check_suite\":{\"id\":9001}}]}\n{\"total_count\":1,\"check_runs\":[{\"id\":7,\"name\":\"CI Gate\",\"status\":\"completed\",\"conclusion\":\"success\",\"check_suite\":{\"id\":9001}}]}";
    assert!(CompleteCheckRuns::parse(dedup_cr, &head).is_ok());
    Ok(())
}

#[test]
fn binds_stage2_workflow_dispatch_runs_before_check_runs() -> Result<(), String> {
    let wd_json = format!(
        r#"[{{"total_count":1,"workflow_runs":[{{"id":11,"run_number":1,"run_attempt":1,"event":"workflow_dispatch","head_sha":"{SHA_NEW_1}","status":"completed","conclusion":"success","check_suite_id":9001}}]}}]"#
    );
    let (owned, wt) = owned_wt()?;
    let push_args = args_vec(&[
        "dkubb/add/child",
        "--onto",
        "main",
        "--parent",
        "dkubb/add/parent",
        "--push-what-if",
    ]);
    let wd_ep = format!(
        "repos/dkubb/symbiote/actions/workflows/ci.yml/runs?head_sha={SHA_NEW_1}&event=workflow_dispatch&per_page=100"
    );
    let skipped_only_json = r#"{"total_count":1,"check_runs":[{"id":1,"name":"Merge Conflict Gate","status":"completed","conclusion":"skipped","check_suite":{"id":9001}}]}"#;
    let mut steps = local_stage2_prefix(&wt);
    steps.extend([
        rules_api_step(RULES_JSON),
        ok_step(
            "gh",
            &["api", "--paginate", "--slurp", "--hostname", "github.com", &wd_ep],
            &wd_json,
        ),
        checks_api_step(SHA_NEW_1, skipped_only_json),
        ok_step("git", &["worktree", "remove", "--force", &wt], ""),
    ]);
    let mut r_pending = MockRunner::new(steps);
    let out = run_with_runner(Path::new("/repo"), &push_args, &owned, "dag-chart", &mut r_pending)?;
    assert!(matches!(out.stage, OutcomeStage::WhatIf { what_if_ci: WhatIfCiState::Pending, .. }));
    r_pending.assert_drained();

    let mut empty_rules_steps = local_stage2_prefix(&wt);
    empty_rules_steps.extend([
        rules_api_step("[]"),
        ok_step(
            "gh",
            &["api", "--paginate", "--slurp", "--hostname", "github.com", &wd_ep],
            &wd_json,
        ),
        checks_api_step(SHA_NEW_1, skipped_only_json),
        ok_step("git", &["worktree", "remove", "--force", &wt], ""),
    ]);
    let mut r_empty_rules = MockRunner::new(empty_rules_steps);
    let out_empty_rules =
        run_with_runner(Path::new("/repo"), &push_args, &owned, "dag-chart", &mut r_empty_rules)?;
    assert!(matches!(
        out_empty_rules.stage,
        OutcomeStage::WhatIf { what_if_ci: WhatIfCiState::Pending, .. }
    ));
    r_empty_rules.assert_drained();

    for wd_reply in [
        fail_step(
            "gh",
            &["api", "--paginate", "--slurp", "--hostname", "github.com", &wd_ep],
            "api err",
        ),
        ok_step(
            "gh",
            &["api", "--paginate", "--slurp", "--hostname", "github.com", &wd_ep],
            "{bad",
        ),
    ] {
        let mut err_steps = local_stage2_prefix(&wt);
        err_steps.extend([
            rules_api_step(RULES_JSON),
            wd_reply,
            ok_step("git", &["worktree", "remove", "--force", &wt], ""),
        ]);
        let mut r_err = MockRunner::new(err_steps);
        assert!(
            run_with_runner(Path::new("/repo"), &push_args, &owned, "dag-chart", &mut r_err)
                .is_err()
        );
        r_err.assert_drained();
    }
    Ok(())
}

#[test]
fn enforces_paginated_required_checks_from_page_two_and_verifies_remote_repo() -> Result<(), String>
{
    let (owned, wt) = owned_wt()?;
    let collapse_args = collapse_args_vec(false);
    let push_args = args_vec(&[
        "dkubb/add/child",
        "--onto",
        "main",
        "--parent",
        "dkubb/add/parent",
        "--push-what-if",
    ]);

    // 1. Page 2 of branch rules introduces `Security Audit` required check -> missing check blocks collapse!
    let two_page_rules = concat!(
        r#"[{"type":"required_status_checks","parameters":{"required_status_checks":[{"context":"CI Gate"}]}}]"#,
        "\n",
        r#"[{"type":"required_status_checks","parameters":{"required_status_checks":[{"context":"Security Audit"}]}}]"#,
    );
    let mut page2_steps = collapse_guards_steps(false);
    page2_steps.extend(local_stage2_prefix(&wt));
    page2_steps.extend([
        rules_api_step(two_page_rules),
        wd_runs_ok_step(SHA_NEW_1),
        checks_api_step(SHA_NEW_1, CHECKS_GREEN_JSON),
        ok_step("git", &["worktree", "remove", "--force", &wt], ""),
    ]);
    let mut r_page2 = MockRunner::new(page2_steps);
    let page2_err =
        run_with_runner(Path::new("/repo"), &collapse_args, &owned, "dag-chart", &mut r_page2)
            .err()
            .ok_or("missing page-2 required check must keep collapse pending")?;
    assert!(page2_err.contains("Security Audit"), "page2_err={page2_err}");
    r_page2.assert_drained();

    // 2. Remote pointing to fork/different GitHub repo fails fast before fetch or push!
    let mut r_mismatch = MockRunner::new(vec![
        ok_step(
            "gh",
            &["repo", "view", "--json", "nameWithOwner", "--jq", ".nameWithOwner"],
            "dkubb/symbiote\n",
        ),
        ok_step(
            "git",
            &["remote", "get-url", "--all", "origin"],
            "https://github.com/other/fork.git\n",
        ),
        ok_step(
            "git",
            &["remote", "get-url", "--push", "--all", "origin"],
            "https://github.com/other/fork.git\n",
        ),
    ]);
    let mismatch_err =
        run_with_runner(Path::new("/repo"), &push_args, &owned, "dag-chart", &mut r_mismatch)
            .err()
            .ok_or("mismatched remote repo must fail")?;
    assert!(mismatch_err.contains("does not match GitHub repository"), "err={mismatch_err}");
    r_mismatch.assert_drained();

    // 3. Distinct fetch vs push URLs fail fast before fetch or push!
    let mut r_pushurl = MockRunner::new(vec![
        ok_step(
            "gh",
            &["repo", "view", "--json", "nameWithOwner", "--jq", ".nameWithOwner"],
            "dkubb/symbiote\n",
        ),
        ok_step(
            "git",
            &["remote", "get-url", "--all", "origin"],
            "https://github.com/dkubb/symbiote.git\n",
        ),
        ok_step(
            "git",
            &["remote", "get-url", "--push", "--all", "origin"],
            "https://github.com/other/fork.git\n",
        ),
    ]);
    let pushurl_err =
        run_with_runner(Path::new("/repo"), &push_args, &owned, "dag-chart", &mut r_pushurl)
            .err()
            .ok_or("distinct fetch/push URLs must fail")?;
    assert!(pushurl_err.contains("differs from push URL"), "err={pushurl_err}");
    r_pushurl.assert_drained();
    Ok(())
}

#[test]
fn rejects_collapse_when_remote_repo_mismatches_gh() -> Result<(), String> {
    let (owned, _wt) = owned_wt()?;
    let collapse_args = collapse_args_vec(false);
    let mut collapse_mismatch_steps = collapse_guards_steps(false);
    collapse_mismatch_steps.extend([
        ok_step(
            "gh",
            &["repo", "view", "--json", "nameWithOwner", "--jq", ".nameWithOwner"],
            "dkubb/symbiote\n",
        ),
        ok_step(
            "git",
            &["remote", "get-url", "--all", "origin"],
            "https://github.com/other/fork.git\n",
        ),
        ok_step(
            "git",
            &["remote", "get-url", "--push", "--all", "origin"],
            "https://github.com/other/fork.git\n",
        ),
    ]);
    let mut r_collapse_mismatch = MockRunner::new(collapse_mismatch_steps);
    let collapse_mismatch_err = run_with_runner(
        Path::new("/repo"),
        &collapse_args,
        &owned,
        "dag-chart",
        &mut r_collapse_mismatch,
    )
    .err()
    .ok_or("mismatched remote repo under --collapse must fail")?;
    assert!(
        collapse_mismatch_err.contains("does not match GitHub repository"),
        "err={collapse_mismatch_err}"
    );
    r_collapse_mismatch.assert_drained();
    Ok(())
}

#[test]
fn propagates_verified_remote_fetch_ls_remote_and_collapse_query_errors() -> Result<(), String> {
    let (owned, wt) = owned_wt()?;
    let collapse_args = collapse_args_vec(false);
    let push_args = args_vec(&[
        "dkubb/add/child",
        "--onto",
        "main",
        "--parent",
        "dkubb/add/parent",
        "--push-what-if",
    ]);
    let mut fetch_fail_steps = Vec::from(verify_remote_steps());
    fetch_fail_steps.push(fail_step(
        "git",
        &[
            "fetch",
            "--no-tags",
            "--refmap=",
            crate::merge_pr::VERIFIED_REMOTE_SLOT,
            "+refs/heads/main:refs/remotes/origin/main",
        ],
        "verified fetch failed",
    ));
    let mut r_fetch_fail = MockRunner::new(fetch_fail_steps);
    let fetch_err =
        run_with_runner(Path::new("/repo"), &push_args, &owned, "dag-chart", &mut r_fetch_fail)
            .err()
            .ok_or("verified fetch error must fail")?;
    assert!(fetch_err.contains("verified fetch failed"), "err={fetch_err}");
    r_fetch_fail.assert_drained();

    let mut ls_spawn_steps = Vec::from(verify_remote_steps());
    ls_spawn_steps.extend([
        verified_fetch_branch_step("origin", "main"),
        ok_step("git", &["rev-parse", "--verify", "refs/remotes/origin/main"], SHA_GP),
        ok_step(
            "git",
            &["rev-parse", "--verify", "--quiet", "refs/heads/dkubb/add/parent"],
            SHA_PARENT,
        ),
        err_step(
            "git",
            &[
                "ls-remote",
                "--exit-code",
                "--heads",
                crate::merge_pr::VERIFIED_REMOTE_SLOT,
                "refs/heads/dkubb/add/parent",
            ],
            "verified ls-remote spawn failed",
        ),
    ]);
    let mut r_ls_spawn = MockRunner::new(ls_spawn_steps);
    let ls_err =
        run_with_runner(Path::new("/repo"), &push_args, &owned, "dag-chart", &mut r_ls_spawn)
            .err()
            .ok_or("verified ls-remote spawn error must fail")?;
    assert!(ls_err.contains("verified ls-remote spawn failed"), "err={ls_err}");
    r_ls_spawn.assert_drained();

    let mut col_query_steps = collapse_guards_steps(false);
    col_query_steps.extend(local_stage2_prefix(&wt));
    col_query_steps.extend([
        fail_step(
            "gh",
            &[
                "api",
                "--paginate",
                "--hostname",
                "github.com",
                "repos/dkubb/symbiote/rules/branches/main?per_page=100",
            ],
            "collapse rules api failed",
        ),
        ok_step("git", &["worktree", "remove", "--force", &wt], ""),
    ]);
    let mut r_col_query = MockRunner::new(col_query_steps);
    let col_q_err =
        run_with_runner(Path::new("/repo"), &collapse_args, &owned, "dag-chart", &mut r_col_query)
            .err()
            .ok_or("collapse CI query error must fail")?;
    assert!(col_q_err.contains("collapse rules api failed"), "err={col_q_err}");
    r_col_query.assert_drained();
    Ok(())
}

#[test]
fn enforces_rti_candidate_range_invariants_before_running_rti() -> Result<(), String> {
    let (owned, wt) = owned_wt()?;
    let collapse_args = collapse_args_vec(false);
    let gp_sha = test_sha(SHA_GP)?;
    let h1 = test_sha(SHA_NEW_1)?;
    let h2 = test_sha(SHA_NEW_2)?;
    let range_ok = RtiCandidateRange::try_new(&gp_sha, h1.clone(), vec![h1.clone()], 1)?;
    assert_eq!(range_ok.head(), &h1);
    assert_eq!(range_ok.commits(), std::slice::from_ref(&h1));
    assert_eq!(range_ok.verified_count().get(), 1);
    assert!(
        RtiCandidateRange::try_new(&gp_sha, h1.clone(), Vec::new(), 1)
            .is_err_and(|e| e.contains("zero commits"))
    );
    assert!(
        RtiCandidateRange::try_new(&gp_sha, h1.clone(), vec![h1.clone()], 2)
            .is_err_and(|e| e.contains("expected 2"))
    );
    assert!(
        RtiCandidateRange::try_new(&gp_sha, h1.clone(), vec![h1.clone(), h1.clone()], 2)
            .is_err_and(|e| e.contains("duplicate commit SHAs"))
    );
    assert!(
        RtiCandidateRange::try_new(&gp_sha, h1.clone(), vec![gp_sha.clone(), h1.clone()], 2)
            .is_err_and(|e| e.contains("unexpectedly includes target commit"))
    );
    assert!(
        RtiCandidateRange::try_new(&gp_sha, h1.clone(), vec![h2], 1)
            .is_err_and(|e| e.contains("terminal commit does not match"))
    );

    // Mismatched terminal SHA fails fast BEFORE invoking RTI or deleting the green probe!
    let mut bad_term_steps = collapse_guards_steps(false);
    bad_term_steps.extend(local_stage2_prefix(&wt));
    bad_term_steps.extend([
        rules_api_step(RULES_JSON),
        wd_runs_ok_step(SHA_NEW_1),
        checks_api_step(SHA_NEW_1, CHECKS_GREEN_JSON),
        ok_step("git", &["rev-list", "--reverse", &format!("{SHA_GP}..{SHA_NEW_1}")], SHA_NEW_2),
        ok_step("git", &["worktree", "remove", "--force", &wt], ""),
    ]);
    let mut r_bad_term = MockRunner::new(bad_term_steps);
    let term_err =
        run_with_runner(Path::new("/repo"), &collapse_args, &owned, "dag-chart", &mut r_bad_term)
            .err()
            .ok_or("mismatched terminal RTI commit must fail closed before running RTI")?;
    assert!(term_err.contains("terminal commit does not match"), "err={term_err}");
    r_bad_term.assert_drained();
    Ok(())
}

#[test]
fn post_rti_hosted_ci_refresh_blocks_promotion_for_pending_failed_and_empty() -> Result<(), String>
{
    let (owned, wt) = owned_wt()?;
    let collapse_args = collapse_args_vec(false);
    let temp_ref = child_temp_ref();
    let delete_lease = format!("--force-with-lease=refs/heads/{temp_ref}:{SHA_NEW_1}");
    let delete_refspec = format!(":refs/heads/{temp_ref}");

    // 1) Green -> Pending: blocks promotion and preserves probe ref.
    let mut steps = collapse_guards_steps(false);
    steps.extend(local_stage2_prefix(&wt));
    steps.extend([
        rules_api_step(RULES_JSON),
        wd_runs_ok_step(SHA_NEW_1),
        checks_api_step(SHA_NEW_1, CHECKS_GREEN_JSON),
        ok_step("git", &["rev-list", "--reverse", &format!("{SHA_GP}..{SHA_NEW_1}")], SHA_NEW_1),
        ok_step("git", &["checkout", "--detach", SHA_NEW_1], "").with_cwd(Path::new(&wt)),
        cargo_xtask_rti_ok_step(&wt, SHA_NEW_1),
        rules_api_step(RULES_JSON),
        wd_runs_in_progress_step(SHA_NEW_1),
        checks_api_step(SHA_NEW_1, CHECKS_PENDING_JSON),
        ok_step("git", &["worktree", "remove", "--force", &wt], ""),
    ]);
    let mut r_refresh = MockRunner::new(steps);
    let err =
        run_with_runner(Path::new("/repo"), &collapse_args, &owned, "dag-chart", &mut r_refresh)
            .err()
            .ok_or("green-to-pending CI refresh after RTI must block promotion")?;
    assert!(err.contains("still pending") && err.contains("Preserving remote probe"), "err={err}");
    r_refresh.assert_drained();

    // 2) Green -> Failed (cleanup ok and cleanup err): reports post-RTI abort, never "skipped Stage 3 RTI".
    for (del_step, expect_substr) in [
        (
            ok_step(
                "git",
                &["push", &delete_lease, crate::merge_pr::VERIFIED_REMOTE_SLOT, &delete_refspec],
                "",
            ),
            "aborted promotion after Stage 3 RTI and cleaned up",
        ),
        (
            fail_step(
                "git",
                &["push", &delete_lease, crate::merge_pr::VERIFIED_REMOTE_SLOT, &delete_refspec],
                "lease mismatch",
            ),
            "aborted promotion after Stage 3 RTI, cleanup warning:",
        ),
    ] {
        let mut s_fail = collapse_guards_steps(false);
        s_fail.extend(local_stage2_prefix(&wt));
        s_fail.extend([
            rules_api_step(RULES_JSON),
            wd_runs_ok_step(SHA_NEW_1),
            checks_api_step(SHA_NEW_1, CHECKS_GREEN_JSON),
            ok_step(
                "git",
                &["rev-list", "--reverse", &format!("{SHA_GP}..{SHA_NEW_1}")],
                SHA_NEW_1,
            ),
            ok_step("git", &["checkout", "--detach", SHA_NEW_1], "").with_cwd(Path::new(&wt)),
            cargo_xtask_rti_ok_step(&wt, SHA_NEW_1),
            rules_api_step(RULES_JSON),
            wd_runs_failed_step(SHA_NEW_1),
            checks_api_step(SHA_NEW_1, CHECKS_EMPTY_JSON),
            del_step,
            ok_step("git", &["worktree", "remove", "--force", &wt], ""),
        ]);
        let mut r_fail = MockRunner::new(s_fail);
        let fail_err =
            run_with_runner(Path::new("/repo"), &collapse_args, &owned, "dag-chart", &mut r_fail)
                .err()
                .ok_or("green-to-failed CI refresh after RTI must fail")?;
        assert!(
            fail_err.contains(expect_substr) && !fail_err.contains("skipped Stage 3 RTI"),
            "err={fail_err}"
        );
        r_fail.assert_drained();
    }

    // 3) Green -> Empty: blocks promotion and preserves remote probe.
    let mut s_empty = collapse_guards_steps(false);
    s_empty.extend(local_stage2_prefix(&wt));
    s_empty.extend([
        rules_api_step(RULES_JSON),
        wd_runs_ok_step(SHA_NEW_1),
        checks_api_step(SHA_NEW_1, CHECKS_GREEN_JSON),
        ok_step("git", &["rev-list", "--reverse", &format!("{SHA_GP}..{SHA_NEW_1}")], SHA_NEW_1),
        ok_step("git", &["checkout", "--detach", SHA_NEW_1], "").with_cwd(Path::new(&wt)),
        cargo_xtask_rti_ok_step(&wt, SHA_NEW_1),
        rules_api_step(RULES_JSON),
        wd_runs_empty_step(SHA_NEW_1),
        checks_api_step(SHA_NEW_1, CHECKS_EMPTY_JSON),
        ok_step("git", &["worktree", "remove", "--force", &wt], ""),
    ]);
    let mut r_empty = MockRunner::new(s_empty);
    let empty_err =
        run_with_runner(Path::new("/repo"), &collapse_args, &owned, "dag-chart", &mut r_empty)
            .err()
            .ok_or("green-to-empty CI refresh after RTI must block promotion")?;
    assert!(
        empty_err.contains("has not passed yet") && !empty_err.contains("skipped Stage 3 RTI"),
        "err={empty_err}"
    );
    r_empty.assert_drained();
    Ok(())
}

#[test]
fn stage2_verifies_helper_only_and_mixed_suite_workflow_dispatch_runs() -> Result<(), String> {
    let (owned, wt) = owned_wt()?;
    let push_args = args_vec(&[
        "dkubb/add/child",
        "--onto",
        "main",
        "--parent",
        "dkubb/add/parent",
        "--push-what-if",
    ]);
    let collapse_args = args_vec(&[
        "dkubb/add/child",
        "--onto",
        "main",
        "--parent",
        "dkubb/add/parent",
        "--collapse",
    ]);
    let wd_ep = format!(
        "repos/dkubb/symbiote/actions/workflows/ci.yml/runs?head_sha={SHA_NEW_1}&event=workflow_dispatch&per_page=100"
    );
    let wd_json = format!(
        r#"[{{"total_count":1,"workflow_runs":[{{"id":1,"run_number":1,"run_attempt":1,"event":"workflow_dispatch","head_sha":"{SHA_NEW_1}","status":"completed","conclusion":"success","check_suite_id":9001}}]}}]"#
    );

    let helper_only_json = r#"{"total_count":1,"check_runs":[{"id":1,"name":"Fail-Fast Cancel (CI Gate)","status":"completed","conclusion":"skipped","check_suite":{"id":9001}}]}"#;
    let mut helper_only_steps = local_stage2_prefix(&wt);
    helper_only_steps.extend([
        rules_api_step("[]"),
        ok_step(
            "gh",
            &["api", "--paginate", "--slurp", "--hostname", "github.com", &wd_ep],
            &wd_json,
        ),
        checks_api_step(SHA_NEW_1, helper_only_json),
        ok_step("git", &["worktree", "remove", "--force", &wt], ""),
    ]);
    let mut r_helper_only = MockRunner::new(helper_only_steps);
    let out_helper_only =
        run_with_runner(Path::new("/repo"), &push_args, &owned, "dag-chart", &mut r_helper_only)?;
    assert!(matches!(
        out_helper_only.stage,
        OutcomeStage::WhatIf { what_if_ci: WhatIfCiState::Pending, .. }
    ));
    r_helper_only.assert_drained();

    let mixed_suite_json = r#"{"total_count":2,"check_runs":[{"id":1,"name":"External Lint","status":"completed","conclusion":"success","check_suite":{"id":7777}},{"id":2,"name":"Merge Conflict Gate","status":"completed","conclusion":"skipped","check_suite":{"id":9001}}]}"#;
    let mut mixed_steps = collapse_guards_steps(false);
    mixed_steps.extend(local_stage2_prefix(&wt));
    mixed_steps.extend([
        rules_api_step("[]"),
        ok_step(
            "gh",
            &["api", "--paginate", "--slurp", "--hostname", "github.com", &wd_ep],
            &wd_json,
        ),
        checks_api_step(SHA_NEW_1, mixed_suite_json),
        ok_step("git", &["worktree", "remove", "--force", &wt], ""),
    ]);
    let mut r_mixed = MockRunner::new(mixed_steps);
    let mixed_err =
        run_with_runner(Path::new("/repo"), &collapse_args, &owned, "dag-chart", &mut r_mixed)
            .err()
            .ok_or("mixed-suite verified dispatch without passing gate must refuse --collapse")?;
    assert!(mixed_err.contains("still pending"));
    r_mixed.assert_drained();
    Ok(())
}

#[test]
fn tries_grandparent_head_first_and_runs_local_stage2() -> Result<(), String> {
    let (owned, wt) = owned_wt()?;
    let mut runner = MockRunner::new(vec![
        ok_step(
            "gh",
            &["pr", "view", "dkubb/add/child", "--json", "baseRefName", "--jq", ".baseRefName"],
            "dkubb/add/parent\n",
        ),
        remote_url_step("origin"),
        fetch_branch_step("origin", "main"),
        ok_step("git", &["rev-parse", "--verify", "refs/remotes/origin/main"], SHA_GP),
        ref_missing_step("refs/heads/dkubb/add/parent"),
        ls_remote_exists_step("origin", "dkubb/add/parent", SHA_PARENT),
        fetch_branch_step("origin", "dkubb/add/parent"),
        ok_step(
            "git",
            &["rev-parse", "--verify", "refs/remotes/origin/dkubb/add/parent"],
            SHA_PARENT,
        ),
        ok_step("git", &["rev-parse", "--verify", "refs/heads/dkubb/add/child"], SHA_BRANCH),
        is_ancestor_ok_step(),
        ok_step("git", &["merge-base", SHA_PARENT, SHA_GP], SHA_FORK),
        log_source_step(&format!(
            "{}\n{}\n",
            source_log_line(SHA_NEW_1, TS_COMMIT_1),
            source_log_line(SHA_NEW_2, TS_COMMIT_2)
        )),
        show_ts_step(SHA_GP, TS_TARGET),
        ok_step("git", &["worktree", "add", "--detach", &wt, SHA_GP], ""),
        pick_ok_step(SHA_NEW_1, TS_COMMIT_1),
        pick_ok_step(SHA_NEW_2, TS_COMMIT_2),
        ok_step("git", &["rev-parse", "HEAD"], SHA_NEW_2),
        cargo_xtask_ok_step(&wt, "check"),
        cargo_xtask_ok_step(&wt, "test"),
        ok_step("git", &["worktree", "remove", "--force", &wt], ""),
    ]);

    let result = run_and_print(
        Path::new("/repo"),
        &args_vec(&["dkubb/add/child", "--onto", "main"]),
        &owned,
        "dag-chart",
        &mut runner,
    );
    assert_eq!(result, Ok(()));
    runner.assert_drained();

    // Direct entry error paths exercise `super::run`, `run_with_temp_root`, and `OwnedTempDir::create_exclusive_in`.
    assert!(super::run(Path::new("."), &args_vec(&["--bad-flag"])).is_err());
    assert!(
        super::run_with_temp_root(
            Path::new("."),
            &args_vec(&["--bad-flag"]),
            Path::new("/nonexistent/symbiote-temp-root"),
        )
        .is_err()
    );
    let mut empty_runner = MockRunner::new(vec![]);
    assert!(
        run_and_print(
            Path::new("/repo"),
            &args_vec(&["--bad-flag"]),
            &owned,
            "dag-chart",
            &mut empty_runner
        )
        .is_err()
    );
    assert_eq!(super::resolve_dag_chart_bin(Some("/custom/dag-chart")), "/custom/dag-chart");
    assert_eq!(super::resolve_dag_chart_bin(None), "dag-chart");
    Ok(())
}

#[test]
fn falls_back_to_fork_point_on_grandparent_conflict_and_dispatches_what_if_ci() -> Result<(), String>
{
    let (owned, wt) = owned_wt()?;
    let temp_ref = child_temp_ref();
    let mut steps = Vec::from(verify_remote_steps());
    steps.extend([
        verified_fetch_branch_step("origin", "main"),
        ok_step("git", &["rev-parse", "--verify", "refs/remotes/origin/main"], SHA_GP),
    ]);
    steps.extend(verified_parent_local_only_steps());
    steps.extend([
        ok_step("git", &["rev-parse", "--verify", "refs/heads/dkubb/add/child"], SHA_BRANCH),
        is_ancestor_ok_step(),
        ok_step("git", &["merge-base", SHA_PARENT, SHA_GP], SHA_FORK),
        log_source_step(&source_log_line(SHA_NEW_1, TS_COMMIT_1)),
        // Grandparent HEAD conflicts -> abort inside temp worktree and reuse worktree for fork point.
        show_ts_step(SHA_GP, TS_TARGET),
        ok_step("git", &["worktree", "add", "--detach", &wt, SHA_GP], ""),
        pick_fail_step(SHA_NEW_1, TS_COMMIT_1),
        ls_files_conflict_step(),
        ok_step("git", &["cherry-pick", "--abort"], "").with_cwd(owned.worktree_dir()),
        // Fallback to fork point reuses the same worktree.
        show_ts_step(SHA_FORK, TS_TARGET),
        ok_step("git", &["checkout", "--detach", "--force", SHA_FORK], ""),
        ok_step("git", &["clean", "-fdx", "-e", "/target"], ""),
        pick_ok_step(SHA_NEW_1, TS_COMMIT_1),
        ok_step("git", &["rev-parse", "HEAD"], SHA_NEW_1),
        cargo_xtask_ok_step(&wt, "check"),
        cargo_xtask_ok_step(&wt, "test"),
        // Push what-if CI.
        rules_api_step(RULES_JSON),
        wd_runs_empty_step(SHA_NEW_1),
        checks_api_step(SHA_NEW_1, CHECKS_EMPTY_JSON),
        ls_remote_probe_step(&temp_ref, None),
        push_probe_lease_step(&temp_ref, SHA_NEW_1, None),
        ok_step(
            "gh",
            &[
                "workflow",
                "run",
                "ci.yml",
                "--repo",
                "github.com/dkubb/symbiote",
                "--ref",
                &temp_ref,
            ],
            "",
        ),
        ok_step("git", &["worktree", "remove", "--force", &wt], ""),
    ]);
    let mut runner = MockRunner::new(steps);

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
        &owned,
        "dag-chart",
        &mut runner,
    );
    assert!(outcome.is_ok());
    if let Ok(out) = outcome {
        assert!(matches!(
            &out.stage,
            OutcomeStage::WhatIf {
                target_kind: ReparentTargetKind::ForkPoint,
                target_sha,
                what_if_ci: WhatIfCiState::Dispatched,
                ..
            } if target_sha.as_str() == SHA_FORK
        ));
        assert!(format_outcome(&out).contains("fork-point"));
    }
    runner.assert_drained();
    Ok(())
}

fn bisect_two_commit_reuse_steps(target: &str) -> Vec<MockStep> {
    let [co, clean] = reuse_wt_steps(target);
    vec![
        show_ts_step(target, TS_TARGET),
        co,
        clean,
        pick_ok_step(SHA_NEW_1, TS_COMMIT_1),
        pick_ok_step(SHA_NEW_2, TS_COMMIT_2),
        ok_step("git", &["rev-parse", "HEAD"], SHA_NEW_2),
    ]
}

#[test]
fn bisects_unmerged_parent_prefix_and_collapses_after_green_ci_and_rti() -> Result<(), String> {
    let (owned, wt) = owned_wt()?;
    let temp_ref = child_temp_ref();
    let mut steps = collapse_guards_steps(false);
    steps.extend(verify_remote_steps());
    steps.extend([
        verified_fetch_branch_step("origin", "main"),
        ok_step("git", &["rev-parse", "--verify", "refs/remotes/origin/main"], SHA_GP),
    ]);
    steps.extend(verified_parent_local_only_steps());
    steps.extend([
        ok_step("git", &["rev-parse", "--verify", "refs/heads/dkubb/add/child"], SHA_BRANCH),
        is_ancestor_ok_step(),
        ok_step("git", &["merge-base", SHA_PARENT, SHA_GP], SHA_GP),
        log_source_step(&format!(
            "{}\n{}\n",
            source_log_line(SHA_NEW_1, TS_COMMIT_1),
            source_log_line(SHA_NEW_2, TS_COMMIT_2)
        )),
        show_ts_step(SHA_GP, TS_TARGET),
        ok_step("git", &["worktree", "add", "--detach", &wt, SHA_GP], ""),
        pick_ok_step(SHA_NEW_1, TS_COMMIT_1),
        pick_ok_step(SHA_NEW_2, TS_COMMIT_2),
        ok_step("git", &["rev-parse", "HEAD"], SHA_NEW_2),
        cargo_xtask_fail_step(&wt, "check", "missing parent symbol"),
        ok_step(
            "git",
            &["rev-list", "--reverse", &format!("{SHA_GP}..{SHA_PARENT}")],
            &format!("{SHA_P1}\n{SHA_P2}\n"),
        ),
    ]);
    steps.extend(bisect_two_commit_reuse_steps(SHA_P2));
    steps.push(cargo_xtask_ok_step(&wt, "check"));
    steps.push(show_ts_step(SHA_P1, TS_TARGET));
    steps.extend(reuse_wt_steps(SHA_P1));
    steps.extend([
        pick_fail_step(SHA_NEW_1, TS_COMMIT_1),
        ls_files_conflict_step(),
        ok_step("git", &["cherry-pick", "--abort"], ""),
    ]);
    steps.extend(bisect_two_commit_reuse_steps(SHA_P2));
    steps.extend([
        cargo_xtask_ok_step(&wt, "test"),
        rules_api_step(RULES_JSON),
        wd_runs_ok_step(SHA_NEW_2),
        checks_api_step(SHA_NEW_2, CHECKS_GREEN_JSON),
        ok_step(
            "git",
            &["rev-list", "--reverse", &format!("{SHA_P2}..{SHA_NEW_2}")],
            &format!("{SHA_NEW_1}\n{SHA_NEW_2}\n"),
        ),
        ok_step("git", &["checkout", "--detach", SHA_NEW_1], "").with_cwd(owned.worktree_dir()),
        cargo_xtask_rti_ok_step(&wt, SHA_NEW_1),
        ok_step("git", &["checkout", "--detach", SHA_NEW_2], "").with_cwd(owned.worktree_dir()),
        cargo_xtask_rti_ok_step(&wt, SHA_NEW_2),
        rules_api_step(RULES_JSON),
        wd_runs_ok_step(SHA_NEW_2),
        checks_api_step(SHA_NEW_2, CHECKS_GREEN_JSON),
    ]);
    steps.extend(collapse_guards_steps(false));
    steps.extend([
        ok_step(
            "git",
            &["update-ref", "--no-deref", "refs/heads/dkubb/add/child", SHA_NEW_2, SHA_BRANCH],
            "",
        ),
        delete_probe_step(&temp_ref, SHA_NEW_2),
        ok_step("git", &["worktree", "remove", "--force", &wt], ""),
    ]);
    let mut runner = MockRunner::new(steps);

    let mut args = collapse_args_vec(false);
    args.push("--bisect-parent-prefix".to_owned());
    let out = run_with_runner(Path::new("/repo"), &args, &owned, "dag-chart", &mut runner)?;
    assert!(matches!(
        &out.stage,
        OutcomeStage::Collapsed {
            plan: CollapsePlan::PromoteOntoParentPrefix { target_sha },
            rti_commits_verified: 2,
            ..
        } if target_sha.as_str() == SHA_P2
    ));
    assert!(
        format_outcome(&out)
            .contains("collapsed `dkubb/add/child` onto `dkubb/add/parent` (parent-prefix)")
    );
    runner.assert_drained();
    Ok(())
}

#[test]
fn refuses_task_edge_removal_for_parent_prefix_target() -> Result<(), String> {
    let (owned, wt) = owned_wt()?;
    let mut steps = collapse_guards_steps(true);
    steps.extend(verify_remote_steps());
    steps.extend(git_resolve_prefix_with_fetch(false));
    steps.extend([
        show_ts_step(SHA_GP, TS_TARGET),
        ok_step("git", &["worktree", "add", "--detach", &wt, SHA_GP], ""),
        pick_fail_step(SHA_NEW_1, TS_COMMIT_1),
        ls_files_conflict_step(),
        ok_step("git", &["cherry-pick", "--abort"], ""),
        ok_step("git", &["rev-list", "--reverse", &format!("{SHA_GP}..{SHA_PARENT}")], SHA_P1),
        show_ts_step(SHA_P1, TS_TARGET),
    ]);
    steps.extend(reuse_wt_steps(SHA_P1));
    steps.extend([
        pick_ok_step(SHA_NEW_1, TS_COMMIT_1),
        ok_step("git", &["rev-parse", "HEAD"], SHA_NEW_1),
        cargo_xtask_ok_step(&wt, "check"),
        show_ts_step(SHA_P1, TS_TARGET),
    ]);
    steps.extend(reuse_wt_steps(SHA_P1));
    steps.extend([
        pick_ok_step(SHA_NEW_1, TS_COMMIT_1),
        ok_step("git", &["rev-parse", "HEAD"], SHA_NEW_1),
        cargo_xtask_ok_step(&wt, "test"),
        ok_step("git", &["worktree", "remove", "--force", &wt], ""),
    ]);
    let mut args = collapse_args_vec(true);
    args.push("--bisect-parent-prefix".to_owned());
    let mut r = MockRunner::new(steps);
    let err = run_with_runner(Path::new("/repo"), &args, &owned, "dag-chart", &mut r).err();
    assert!(err.as_deref().is_some_and(|e| e.contains("still requires parent prefix")));
    r.assert_drained();
    Ok(())
}

#[test]
fn rejects_stage2_ci_failure_and_stage3_rti_failure_with_temp_ref_cleanup() -> Result<(), String> {
    let (owned, wt) = owned_wt()?;
    let temp_ref = child_temp_ref();

    // 1. Stage 2 what-if CI failed under --collapse -> deletes temp ref with lease, skips Stage 3 RTI.
    let mut ci_fail_steps = collapse_guards_steps(false);
    ci_fail_steps.extend(local_stage2_prefix(&wt));
    ci_fail_steps.extend([
        rules_api_step(RULES_JSON),
        wd_runs_ok_step(SHA_NEW_1),
        checks_api_step(SHA_NEW_1, CHECKS_FAILED_JSON),
        delete_probe_step(&temp_ref, SHA_NEW_1),
        ok_step("git", &["worktree", "remove", "--force", &wt], ""),
    ]);
    let mut runner_ci_fail = MockRunner::new(ci_fail_steps);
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
        &owned,
        "dag-chart",
        &mut runner_ci_fail,
    );
    assert!(err.is_err());
    runner_ci_fail.assert_drained();

    // 2. Stage 3 RTI failed -> deletes temp ref with lease and leaves branch untouched.
    let mut rti_fail_steps = collapse_guards_steps(false);
    rti_fail_steps.extend(local_stage2_prefix(&wt));
    rti_fail_steps.extend([
        rules_api_step(RULES_JSON),
        wd_runs_ok_step(SHA_NEW_1),
        checks_api_step(SHA_NEW_1, CHECKS_GREEN_JSON),
        ok_step("git", &["rev-list", "--reverse", &format!("{SHA_GP}..{SHA_NEW_1}")], SHA_NEW_1),
        ok_step("git", &["checkout", "--detach", SHA_NEW_1], ""),
        cargo_xtask_rti_fail_step(&wt, SHA_NEW_1, "mutant survived"),
        delete_probe_step(&temp_ref, SHA_NEW_1),
        ok_step("git", &["worktree", "remove", "--force", &wt], ""),
    ]);
    let mut runner_rti_fail = MockRunner::new(rti_fail_steps);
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
        &owned,
        "dag-chart",
        &mut runner_rti_fail,
    );
    assert!(err.is_err());
    runner_rti_fail.assert_drained();
    Ok(())
}

#[test]
fn redispatches_push_what_if_after_completed_failed_ci() -> Result<(), String> {
    let (owned, wt) = owned_wt()?;
    let temp_ref = child_temp_ref();
    let push_args = args_vec(&[
        "dkubb/add/child",
        "--onto",
        "main",
        "--parent",
        "dkubb/add/parent",
        "--push-what-if",
    ]);
    // 1) Failed CI observes distinct stale remote OID (`SHA_OLD_PROBE` != `SHA_NEW_1`) and pushes with that exact lease.
    let mut steps = local_stage2_prefix(&wt);
    steps.extend([
        rules_api_step(RULES_JSON),
        wd_runs_ok_step(SHA_NEW_1),
        checks_api_step(SHA_NEW_1, CHECKS_FAILED_JSON),
        ls_remote_probe_step(&temp_ref, Some(SHA_OLD_PROBE)),
        push_probe_lease_step(&temp_ref, SHA_NEW_1, Some(SHA_OLD_PROBE)),
        ok_step(
            "gh",
            &[
                "workflow",
                "run",
                "ci.yml",
                "--repo",
                "github.com/dkubb/symbiote",
                "--ref",
                &temp_ref,
            ],
            "",
        ),
        ok_step("git", &["worktree", "remove", "--force", &wt], ""),
    ]);
    let mut runner = MockRunner::new(steps);
    let out = run_with_runner(Path::new("/repo"), &push_args, &owned, "dag-chart", &mut runner)?;
    assert!(matches!(
        out.stage,
        OutcomeStage::WhatIf { what_if_ci: WhatIfCiState::Dispatched, .. }
    ));
    runner.assert_drained();

    // 2) Green CI under `--push-what-if` returns `WhatIfCiState::Passed` with zero push/dispatch.
    let mut green_steps = local_stage2_prefix(&wt);
    green_steps.extend([
        rules_api_step(RULES_JSON),
        wd_runs_ok_step(SHA_NEW_1),
        checks_api_step(SHA_NEW_1, CHECKS_GREEN_JSON),
        ok_step("git", &["worktree", "remove", "--force", &wt], ""),
    ]);
    let mut r_green = MockRunner::new(green_steps);
    let out_green =
        run_with_runner(Path::new("/repo"), &push_args, &owned, "dag-chart", &mut r_green)?;
    assert!(matches!(
        out_green.stage,
        OutcomeStage::WhatIf { what_if_ci: WhatIfCiState::Passed, .. }
    ));
    assert!(format_outcome(&out_green).contains("what-if CI: passed"));
    r_green.assert_drained();
    Ok(())
}

fn green_collapse_stage3_prefix(wt_str: &str, with_edge: bool) -> Vec<MockStep> {
    let mut steps = collapse_guards_steps(with_edge);
    steps.extend(local_stage2_prefix(wt_str));
    steps.extend([
        rules_api_step(RULES_JSON),
        wd_runs_ok_step(SHA_NEW_1),
        checks_api_step(SHA_NEW_1, CHECKS_GREEN_JSON),
        ok_step("git", &["rev-list", "--reverse", &format!("{SHA_GP}..{SHA_NEW_1}")], SHA_NEW_1),
        ok_step("git", &["checkout", "--detach", SHA_NEW_1], "").with_cwd(Path::new(wt_str)),
        cargo_xtask_rti_ok_step(wt_str, SHA_NEW_1),
        rules_api_step(RULES_JSON),
        wd_runs_ok_step(SHA_NEW_1),
        checks_api_step(SHA_NEW_1, CHECKS_GREEN_JSON),
    ]);
    steps
}

#[test]
fn handles_collapse_without_edge_and_cas_or_dag_chart_failures() -> Result<(), String> {
    let ((owned, wt), temp_ref) = (owned_wt()?, child_temp_ref());
    let mut steps = green_collapse_stage3_prefix(&wt, false);
    steps.extend(collapse_guards_steps(false));
    steps.extend([
        ok_step(
            "git",
            &["update-ref", "--no-deref", "refs/heads/dkubb/add/child", SHA_NEW_1, SHA_BRANCH],
            "",
        ),
        delete_probe_step(&temp_ref, SHA_NEW_1),
        ok_step("git", &["worktree", "remove", "--force", &wt], ""),
    ]);
    let mut r = MockRunner::new(steps);
    assert!(
        run_with_runner(Path::new("/repo"), &collapse_args_vec(false), &owned, "dag-chart", &mut r)
            .is_ok()
    );
    r.assert_drained();
    Ok(())
}

#[test]
fn collapses_grandparent_head_with_task_edge_after_post_promotion_clean_check() -> Result<(), String>
{
    let ((owned, wt), temp_ref) = (owned_wt()?, child_temp_ref());
    let repo_dir = TempDirGuard::new("collapse-edge-ok")?;
    let plan_path = repo_dir.path().join("plan.yaml");
    fs::write(
        &plan_path,
        "tasks:\n  - id: T-CHILD\n    depends_on:\n      - T-PARENT\n      - T-OTHER\n",
    )
    .map_err(|e| e.to_string())?;
    let mut steps = green_collapse_stage3_prefix(&wt, true);
    steps.extend(collapse_guards_steps(true));
    steps.extend([
        ok_step(
            "git",
            &["update-ref", "--no-deref", "refs/heads/dkubb/add/child", SHA_NEW_1, SHA_BRANCH],
            "",
        ),
        clean_status_step(),
        ok_step(
            "dag-chart",
            &["--file", "plan.yaml", "dependency", "remove", "--", "T-CHILD", "T-PARENT"],
            "",
        )
        .with_write(
            plan_path.clone(),
            "tasks:\n  - id: T-CHILD\n    depends_on:\n      - T-OTHER\n",
        ),
        delete_probe_step(&temp_ref, SHA_NEW_1),
        ok_step("git", &["worktree", "remove", "--force", &wt], ""),
    ]);
    let mut r = MockRunner::new(steps);
    let out =
        run_with_runner(repo_dir.path(), &collapse_args_vec(true), &owned, "dag-chart", &mut r);
    assert!(out.as_ref().is_ok_and(|o| format_outcome(o).contains("T-CHILD -> T-PARENT")));
    let after_plan = fs::read_to_string(&plan_path).map_err(|e| e.to_string())?;
    assert!(!after_plan.contains("T-PARENT") && after_plan.contains("T-OTHER"));
    r.assert_drained();
    Ok(())
}

#[test]
fn preserves_probe_on_branch_moved_or_infra_and_surfaces_cleanup_warnings() -> Result<(), String> {
    let ((owned, wt), temp_ref) = (owned_wt()?, child_temp_ref());

    // 1. CAS BranchMoved failure preserves the green probe ref (no delete push).
    let mut moved_steps = green_collapse_stage3_prefix(&wt, false);
    moved_steps.extend(collapse_guards_steps(false));
    moved_steps.extend([
        fail_step(
            "git",
            &["update-ref", "--no-deref", "refs/heads/dkubb/add/child", SHA_NEW_1, SHA_BRANCH],
            "moved",
        ),
        ok_step("git", &["worktree", "remove", "--force", &wt], ""),
    ]);
    let mut r_moved = MockRunner::new(moved_steps);
    let moved_err = run_with_runner(
        Path::new("/repo"),
        &collapse_args_vec(false),
        &owned,
        "dag-chart",
        &mut r_moved,
    )
    .err()
    .ok_or("CAS branch move must fail closed")?;
    assert!(moved_err.contains("moved") && !moved_err.contains("cleanup warning"));
    r_moved.assert_drained();

    // 2. CAS spawn Infrastructure error preserves the green probe ref.
    let mut infra_steps = green_collapse_stage3_prefix(&wt, false);
    infra_steps.extend(collapse_guards_steps(false));
    infra_steps.extend([
        err_step(
            "git",
            &["update-ref", "--no-deref", "refs/heads/dkubb/add/child", SHA_NEW_1, SHA_BRANCH],
            "git spawn failed",
        ),
        ok_step("git", &["worktree", "remove", "--force", &wt], ""),
    ]);
    let mut r_infra = MockRunner::new(infra_steps);
    let infra_err = run_with_runner(
        Path::new("/repo"),
        &collapse_args_vec(false),
        &owned,
        "dag-chart",
        &mut r_infra,
    )
    .err()
    .ok_or("CAS spawn failure must fail closed")?;
    assert!(infra_err.contains("git spawn failed"));
    r_infra.assert_drained();

    // 3. Probe deletion failure after successful collapse surfaces explicit cleanup warning.
    let lease = format!("--force-with-lease=refs/heads/{temp_ref}:{SHA_NEW_1}");
    let del_refspec = format!(":refs/heads/{temp_ref}");
    let mut warn_steps = green_collapse_stage3_prefix(&wt, false);
    warn_steps.extend(collapse_guards_steps(false));
    warn_steps.extend([
        ok_step(
            "git",
            &["update-ref", "--no-deref", "refs/heads/dkubb/add/child", SHA_NEW_1, SHA_BRANCH],
            "",
        ),
        fail_step(
            "git",
            &["push", &lease, crate::merge_pr::VERIFIED_REMOTE_SLOT, &del_refspec],
            "remote unavailable",
        ),
        ok_step("git", &["worktree", "remove", "--force", &wt], ""),
    ]);
    let mut r_warn = MockRunner::new(warn_steps);
    let out = run_with_runner(
        Path::new("/repo"),
        &collapse_args_vec(false),
        &owned,
        "dag-chart",
        &mut r_warn,
    )?;
    assert!(matches!(
        &out.stage,
        OutcomeStage::Collapsed { cleanup_warning: Some(w), .. } if w.contains("remote unavailable")
    ));
    assert!(format_outcome(&out).contains("cleanup warning:"));
    r_warn.assert_drained();
    Ok(())
}

#[test]
fn surfaces_cleanup_warnings_when_failed_ci_or_rti_probe_delete_fails() -> Result<(), String> {
    let ((owned, wt), temp_ref) = (owned_wt()?, child_temp_ref());
    let lease = format!("--force-with-lease=refs/heads/{temp_ref}:{SHA_NEW_1}");
    let del_refspec = format!(":refs/heads/{temp_ref}");

    // Stage 2 Failed CI delete failure surfaces cleanup warning.
    let mut ci_steps = collapse_guards_steps(false);
    ci_steps.extend(local_stage2_prefix(&wt));
    ci_steps.extend([
        rules_api_step(RULES_JSON),
        wd_runs_ok_step(SHA_NEW_1),
        checks_api_step(SHA_NEW_1, CHECKS_FAILED_JSON),
        fail_step(
            "git",
            &["push", &lease, crate::merge_pr::VERIFIED_REMOTE_SLOT, &del_refspec],
            "network down",
        ),
        ok_step("git", &["worktree", "remove", "--force", &wt], ""),
    ]);
    let mut r_ci = MockRunner::new(ci_steps);
    let ci_err = run_with_runner(
        Path::new("/repo"),
        &collapse_args_vec(false),
        &owned,
        "dag-chart",
        &mut r_ci,
    )
    .err()
    .ok_or("failed CI must error")?;
    assert!(ci_err.contains("cleanup warning:") && ci_err.contains("network down"));
    r_ci.assert_drained();

    // Stage 3 CandidateRejected delete failure surfaces cleanup warning.
    let mut rti_steps = collapse_guards_steps(false);
    rti_steps.extend(local_stage2_prefix(&wt));
    rti_steps.extend([
        rules_api_step(RULES_JSON),
        wd_runs_ok_step(SHA_NEW_1),
        checks_api_step(SHA_NEW_1, CHECKS_GREEN_JSON),
        ok_step("git", &["rev-list", "--reverse", &format!("{SHA_GP}..{SHA_NEW_1}")], SHA_NEW_1),
        ok_step("git", &["checkout", "--detach", SHA_NEW_1], ""),
        cargo_xtask_rti_fail_step(&wt, SHA_NEW_1, "mutant survived"),
        fail_step(
            "git",
            &["push", &lease, crate::merge_pr::VERIFIED_REMOTE_SLOT, &del_refspec],
            "lease rejected",
        ),
        ok_step("git", &["worktree", "remove", "--force", &wt], ""),
    ]);
    let mut r_rti = MockRunner::new(rti_steps);
    let rti_err = run_with_runner(
        Path::new("/repo"),
        &collapse_args_vec(false),
        &owned,
        "dag-chart",
        &mut r_rti,
    )
    .err()
    .ok_or("failed RTI must error")?;
    assert!(rti_err.contains("cleanup warning:") && rti_err.contains("lease rejected"));
    r_rti.assert_drained();
    Ok(())
}

#[test]
fn rollback_state_summary_reports_truthful_recovery_for_all_outcomes() {
    for (branch_out, plan_out, expect_substr, forbid_substr) in [
        (
            BranchRollbackOutcome::Restored,
            PlanEditOutcome::Retained,
            "dependency intact",
            "unconfirmed",
        ),
        (
            BranchRollbackOutcome::Restored,
            PlanEditOutcome::Applied,
            "`plan.yaml` changed before failure",
            "dependency intact",
        ),
        (
            BranchRollbackOutcome::Restored,
            PlanEditOutcome::Unverified,
            "`plan.yaml` state could not be verified",
            "dependency intact",
        ),
        (
            BranchRollbackOutcome::NotRestored,
            PlanEditOutcome::Retained,
            "current branch tip is unconfirmed while `plan.yaml` still retains the dependency",
            "remains at the reparented commit",
        ),
        (
            BranchRollbackOutcome::NotRestored,
            PlanEditOutcome::Applied,
            "current branch tip is unconfirmed while `plan.yaml` changed",
            "remains at the reparented commit",
        ),
        (
            BranchRollbackOutcome::NotRestored,
            PlanEditOutcome::Unverified,
            "both the current branch tip and `plan.yaml` state are unconfirmed",
            "remains at the reparented commit",
        ),
    ] {
        let s = rollback_state_summary(branch_out, plan_out);
        assert!(s.contains(expect_substr) && !s.contains(forbid_substr), "summary={s}");
        assert!(!s.contains("remains at the reparented commit"), "summary={s}");
    }
}

#[test]
fn rolls_back_branch_cas_and_preserves_probe_on_post_promotion_failure() -> Result<(), String> {
    let ((owned, wt), args) = (owned_wt()?, collapse_args_vec(true));

    let rb = |ok: bool| {
        mock_step(
            "git",
            &["update-ref", "--no-deref", "refs/heads/dkubb/add/child", SHA_BRANCH, SHA_NEW_1],
            None,
            i32::from(!ok),
            "",
            if ok { "" } else { "cas mismatch" },
        )
    };
    let dag = |ok: bool| {
        mock_step(
            "dag-chart",
            &["--file", "plan.yaml", "dependency", "remove", "--", "T-CHILD", "T-PARENT"],
            None,
            i32::from(!ok),
            "",
            if ok { "" } else { "missing edge" },
        )
    };
    let retained_dir = TempDirGuard::new("plan-retained-rb")?;
    let retained_plan = "tasks:\n  - id: T-CHILD\n    depends_on:\n      - T-PARENT\n";
    fs::write(retained_dir.path().join("plan.yaml"), retained_plan).map_err(|e| e.to_string())?;
    let absent_dir = TempDirGuard::new("plan-absent-rb")?;
    let active_wt_list = format!(
        "{}\nworktree /wt/concurrent\nHEAD {SHA_NEW_1}\nbranch refs/heads/dkubb/add/child\n",
        worktree_list_clean_str()
    );
    let rb_tail = |mut head: Vec<MockStep>, ok: bool| {
        head.extend([not_symbolic_ref_step("dkubb/add/child"), worktree_list_clean_step(), rb(ok)]);
        head
    };
    let dirty_status =
        || ok_step("git", &["status", "--porcelain", "--untracked-files=normal"], " M plan.yaml\n");
    let cases: Vec<(&Path, Vec<MockStep>, &str, &str)> = vec![
        (
            retained_dir.path(),
            rb_tail(vec![clean_status_step(), dag(false)], true),
            "dependency intact",
            "remains at the reparented commit",
        ),
        (
            absent_dir.path(),
            rb_tail(vec![dirty_status()], true),
            "`plan.yaml` state could not be verified",
            "dependency intact",
        ),
        (
            retained_dir.path(),
            rb_tail(vec![dirty_status()], true),
            "dependency intact",
            "remains at the reparented commit",
        ),
        (
            retained_dir.path(),
            rb_tail(vec![clean_status_step(), dag(false)], false),
            "current branch tip is unconfirmed while `plan.yaml` still retains the dependency",
            "remains at the reparented commit",
        ),
        (
            retained_dir.path(),
            rb_tail(vec![clean_status_step(), dag(true)], true),
            "exited 0 without removing",
            "remains at the reparented commit",
        ),
        (
            retained_dir.path(),
            vec![
                clean_status_step(),
                dag(false),
                not_symbolic_ref_step("dkubb/add/child"),
                ok_step("git", &["worktree", "list", "--porcelain"], &active_wt_list),
            ],
            "Refused to roll back",
            "remains at the reparented commit",
        ),
    ];
    for (repo_path, tail, expected, forbidden) in cases {
        let mut steps = green_collapse_stage3_prefix(&wt, true);
        steps.extend(collapse_guards_steps(true));
        steps.push(ok_step(
            "git",
            &["update-ref", "--no-deref", "refs/heads/dkubb/add/child", SHA_NEW_1, SHA_BRANCH],
            "",
        ));
        steps.extend(tail);
        steps.push(ok_step("git", &["worktree", "remove", "--force", &wt], ""));
        let mut r = MockRunner::new(steps);
        let err = run_with_runner(repo_path, &args, &owned, "dag-chart", &mut r).err();
        assert!(
            err.as_deref().is_some_and(|e| e.contains(expected) && !e.contains(forbidden)),
            "err={err:?}, expected={expected}, forbidden={forbidden}"
        );
        r.assert_drained();
    }
    Ok(())
}

#[test]
fn refuses_pre_dag_chart_invalid_plan_snapshots_without_mutation() -> Result<(), String> {
    let ((owned, wt), args) = (owned_wt()?, collapse_args_vec(true));
    let absent_dir = TempDirGuard::new("plan-pre-absent")?;
    let zero_edge_dir = TempDirGuard::new("plan-pre-zero")?;
    fs::write(zero_edge_dir.path().join("plan.yaml"), "tasks:\n  - id: T-CHILD\n")
        .map_err(|e| e.to_string())?;
    let dup_edge_dir = TempDirGuard::new("plan-pre-dup")?;
    fs::write(
        dup_edge_dir.path().join("plan.yaml"),
        "tasks:\n  - id: T-CHILD\n    depends_on:\n      - T-PARENT\n      - ' T-PARENT '\n",
    )
    .map_err(|e| e.to_string())?;
    let malformed_dir = TempDirGuard::new("plan-pre-malformed")?;
    fs::write(malformed_dir.path().join("plan.yaml"), "tasks: [\n").map_err(|e| e.to_string())?;
    let unreadable_dir = TempDirGuard::new("plan-pre-unreadable")?;
    fs::create_dir(unreadable_dir.path().join("plan.yaml")).map_err(|e| e.to_string())?;
    for (repo_path, expected) in [
        (absent_dir.path(), "does not exist"),
        (unreadable_dir.path(), "could not be read"),
        (zero_edge_dir.path(), "does not contain edge `T-CHILD -> T-PARENT`"),
        (dup_edge_dir.path(), "contains 2 ambiguous matching entries"),
        (malformed_dir.path(), "could not be validated"),
    ] {
        let mut steps = green_collapse_stage3_prefix(&wt, true);
        steps.extend(collapse_guards_steps(true));
        steps.extend([
            ok_step(
                "git",
                &["update-ref", "--no-deref", "refs/heads/dkubb/add/child", SHA_NEW_1, SHA_BRANCH],
                "",
            ),
            clean_status_step(),
            not_symbolic_ref_step("dkubb/add/child"),
            worktree_list_clean_step(),
            ok_step(
                "git",
                &["update-ref", "--no-deref", "refs/heads/dkubb/add/child", SHA_BRANCH, SHA_NEW_1],
                "",
            ),
            ok_step("git", &["worktree", "remove", "--force", &wt], ""),
        ]);
        let mut r = MockRunner::new(steps);
        let err = run_with_runner(repo_path, &args, &owned, "dag-chart", &mut r).err();
        assert!(
            err.as_deref()
                .is_some_and(|e| e.contains(expected) && !e.contains("dependency intact")),
            "err={err:?}, expected={expected}"
        );
        r.assert_drained();
    }
    Ok(())
}

#[test]
fn rejects_parent_inference_empty_range_conflict_and_local_stage2_failures() -> Result<(), String> {
    let (owned, wt) = owned_wt()?;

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
            &owned,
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
            &owned,
            "dag-chart",
            &mut r_bad_pr
        )
        .is_err()
    );

    // Empty branch range beyond parent.
    let mut empty_steps = vec![
        remote_url_step("origin"),
        fetch_branch_step("origin", "main"),
        ok_step("git", &["rev-parse", "--verify", "refs/remotes/origin/main"], SHA_GP),
    ];
    empty_steps.extend(parent_local_only_steps());
    empty_steps.extend([
        ok_step("git", &["rev-parse", "--verify", "refs/heads/dkubb/add/child"], SHA_BRANCH),
        is_ancestor_ok_step(),
        ok_step("git", &["merge-base", SHA_PARENT, SHA_GP], SHA_GP),
        log_source_step(""),
    ]);
    let mut r_empty = MockRunner::new(empty_steps);
    let empty_err = run_with_runner(
        Path::new("/repo"),
        &args_vec(&["dkubb/add/child", "--onto", "main", "--parent", "dkubb/add/parent"]),
        &owned,
        "dag-chart",
        &mut r_empty,
    )
    .err()
    .ok_or("empty branch commit range must fail")?;
    assert!(empty_err.contains("has no commits beyond parent"), "empty_err={empty_err}");
    r_empty.assert_drained();

    // Stage 1 conflict with no bisect runs cherry-pick --abort inside the temp worktree.
    let mut conf_steps = git_resolve_prefix();
    conf_steps.extend([
        show_ts_step(SHA_GP, TS_TARGET),
        ok_step("git", &["worktree", "add", "--detach", &wt, SHA_GP], ""),
        pick_fail_step(SHA_NEW_1, TS_COMMIT_1),
        ls_files_conflict_step(),
        ok_step("git", &["cherry-pick", "--abort"], "").with_cwd(owned.worktree_dir()),
        ok_step("git", &["worktree", "remove", "--force", &wt], ""),
    ]);
    let mut r_conflict = MockRunner::new(conf_steps);
    let conf_err = run_with_runner(
        Path::new("/repo"),
        &args_vec(&["dkubb/add/child", "--onto", "main", "--parent", "dkubb/add/parent"]),
        &owned,
        "dag-chart",
        &mut r_conflict,
    )
    .err()
    .ok_or("Stage 1 conflict must fail")?;
    assert!(conf_err.contains("Stage 1 clean-apply conflict"), "conf_err={conf_err}");
    r_conflict.assert_drained();
    Ok(())
}

#[test]
fn bisects_three_parents_and_replaces_passing_midpoint_with_shorter_prefix() -> Result<(), String> {
    let (owned, wt) = owned_wt()?;
    let sha_p3 = "9999999999999999999999999999999999999999";
    let mut steps = git_resolve_prefix();
    steps.extend([
        show_ts_step(SHA_GP, TS_TARGET),
        ok_step("git", &["worktree", "add", "--detach", &wt, SHA_GP], ""),
        pick_fail_step(SHA_NEW_1, TS_COMMIT_1),
        ls_files_conflict_step(),
        ok_step("git", &["cherry-pick", "--abort"], "").with_cwd(owned.worktree_dir()),
        ok_step(
            "git",
            &["rev-list", "--reverse", &format!("{SHA_GP}..{SHA_PARENT}")],
            &format!("{SHA_P1}\n{SHA_P2}\n{sha_p3}\n"),
        ),
        // Midpoint 1 (SHA_P2) passes check -> search left half [0, 1).
        show_ts_step(SHA_P2, TS_TARGET),
        ok_step("git", &["checkout", "--detach", "--force", SHA_P2], "")
            .with_cwd(owned.worktree_dir()),
        ok_step("git", &["clean", "-fdx", "-e", "/target"], "").with_cwd(owned.worktree_dir()),
        pick_ok_step(SHA_NEW_1, TS_COMMIT_1),
        ok_step("git", &["rev-parse", "HEAD"], SHA_NEW_1),
        cargo_xtask_ok_step(&wt, "check"),
        // Midpoint 0 (SHA_P1) ALSO passes check -> replaces best with shorter prefix SHA_P1!
        show_ts_step(SHA_P1, TS_TARGET),
        ok_step("git", &["checkout", "--detach", "--force", SHA_P1], "")
            .with_cwd(owned.worktree_dir()),
        ok_step("git", &["clean", "-fdx", "-e", "/target"], "").with_cwd(owned.worktree_dir()),
        pick_ok_step(SHA_NEW_1, TS_COMMIT_1),
        ok_step("git", &["rev-parse", "HEAD"], SHA_NEW_1),
        cargo_xtask_ok_step(&wt, "check"),
        // Final replay and full test run on selected shorter prefix SHA_P1.
        show_ts_step(SHA_P1, TS_TARGET),
        ok_step("git", &["checkout", "--detach", "--force", SHA_P1], "")
            .with_cwd(owned.worktree_dir()),
        ok_step("git", &["clean", "-fdx", "-e", "/target"], "").with_cwd(owned.worktree_dir()),
        pick_ok_step(SHA_NEW_1, TS_COMMIT_1),
        ok_step("git", &["rev-parse", "HEAD"], SHA_NEW_1),
        cargo_xtask_ok_step(&wt, "test"),
        ok_step("git", &["worktree", "remove", "--force", &wt], ""),
    ]);
    let mut runner = MockRunner::new(steps);
    let out = run_with_runner(
        Path::new("/repo"),
        &args_vec(&[
            "dkubb/add/child",
            "--onto",
            "main",
            "--parent",
            "dkubb/add/parent",
            "--bisect-parent-prefix",
        ]),
        &owned,
        "dag-chart",
        &mut runner,
    )?;
    assert!(matches!(
        &out.stage,
        OutcomeStage::Local { target_kind: ReparentTargetKind::ParentPrefix, target_sha }
            if target_sha.as_str() == SHA_P1
    ));
    runner.assert_drained();
    Ok(())
}

#[test]
fn rejects_local_stage2_check_and_test_failures() -> Result<(), String> {
    let (owned, wt) = owned_wt()?;

    let mut chk_steps = git_resolve_prefix();
    chk_steps.extend([
        show_ts_step(SHA_GP, TS_TARGET),
        ok_step("git", &["worktree", "add", "--detach", &wt, SHA_GP], ""),
        pick_ok_step(SHA_NEW_1, TS_COMMIT_1),
        ok_step("git", &["rev-parse", "HEAD"], SHA_NEW_1),
        cargo_xtask_fail_step(&wt, "check", "compile err"),
        ok_step("git", &["worktree", "remove", "--force", &wt], ""),
    ]);
    let mut r_check_fail = MockRunner::new(chk_steps);
    assert!(
        run_with_runner(
            Path::new("/repo"),
            &args_vec(&["dkubb/add/child", "--onto", "main", "--parent", "dkubb/add/parent"]),
            &owned,
            "dag-chart",
            &mut r_check_fail,
        )
        .is_err()
    );

    let mut tst_steps = git_resolve_prefix();
    tst_steps.extend([
        show_ts_step(SHA_GP, TS_TARGET),
        ok_step("git", &["worktree", "add", "--detach", &wt, SHA_GP], ""),
        pick_ok_step(SHA_NEW_1, TS_COMMIT_1),
        ok_step("git", &["rev-parse", "HEAD"], SHA_NEW_1),
        cargo_xtask_ok_step(&wt, "check"),
        cargo_xtask_fail_step(&wt, "test", "test err"),
        ok_step("git", &["worktree", "remove", "--force", &wt], ""),
    ]);
    let mut r_test_fail = MockRunner::new(tst_steps);
    assert!(
        run_with_runner(
            Path::new("/repo"),
            &args_vec(&["dkubb/add/child", "--onto", "main", "--parent", "dkubb/add/parent"]),
            &owned,
            "dag-chart",
            &mut r_test_fail,
        )
        .is_err()
    );

    let mut tst_spawn_steps = git_resolve_prefix();
    tst_spawn_steps.extend([
        show_ts_step(SHA_GP, TS_TARGET),
        ok_step("git", &["worktree", "add", "--detach", &wt, SHA_GP], ""),
        pick_ok_step(SHA_NEW_1, TS_COMMIT_1),
        ok_step("git", &["rev-parse", "HEAD"], SHA_NEW_1),
        cargo_xtask_ok_step(&wt, "check"),
        err_step("cargo", &["xtask", "test"], "cargo test spawn err"),
        ok_step("git", &["worktree", "remove", "--force", &wt], ""),
    ]);
    let mut r_test_spawn = MockRunner::new(tst_spawn_steps);
    let test_spawn_err = run_with_runner(
        Path::new("/repo"),
        &args_vec(&["dkubb/add/child", "--onto", "main", "--parent", "dkubb/add/parent"]),
        &owned,
        "dag-chart",
        &mut r_test_spawn,
    )
    .err()
    .ok_or("cargo xtask test spawn error must fail")?;
    assert!(test_spawn_err.contains("cargo test spawn err"), "err={test_spawn_err}");
    r_test_spawn.assert_drained();
    Ok(())
}

#[test]
fn gates_collapse_and_push_what_if_on_empty_or_pending_ci() -> Result<(), String> {
    let (owned, wt) = owned_wt()?;

    for (flags, wd_step, checks_json, expect_ok) in [
        (
            vec!["dkubb/add/child", "--onto", "main", "--parent", "dkubb/add/parent", "--collapse"],
            wd_runs_empty_step(SHA_NEW_1),
            CHECKS_EMPTY_JSON,
            false,
        ),
        (
            vec!["dkubb/add/child", "--onto", "main", "--parent", "dkubb/add/parent", "--collapse"],
            wd_runs_empty_step(SHA_NEW_1),
            CHECKS_GREEN_JSON,
            false,
        ),
        (
            vec!["dkubb/add/child", "--onto", "main", "--parent", "dkubb/add/parent", "--collapse"],
            wd_runs_in_progress_step(SHA_NEW_1),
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
            wd_runs_in_progress_step(SHA_NEW_1),
            CHECKS_PENDING_JSON,
            true,
        ),
    ] {
        let mut steps =
            if flags.contains(&"--collapse") { collapse_guards_steps(false) } else { Vec::new() };
        steps.extend(local_stage2_prefix(&wt));
        steps.extend([
            rules_api_step(RULES_JSON),
            wd_step,
            checks_api_step(SHA_NEW_1, checks_json),
            ok_step("git", &["worktree", "remove", "--force", &wt], ""),
        ]);
        let mut r = MockRunner::new(steps);
        let res =
            run_with_runner(Path::new("/repo"), &args_vec(&flags), &owned, "dag-chart", &mut r);
        assert_eq!(res.is_ok(), expect_ok);
        r.assert_drained();
    }
    Ok(())
}

#[test]
fn rejects_bisect_empty_range_and_no_passing_prefix() -> Result<(), String> {
    let (owned, wt) = owned_wt()?;

    let mut empty_steps = git_resolve_prefix();
    empty_steps.extend([
        show_ts_step(SHA_GP, TS_TARGET),
        ok_step("git", &["worktree", "add", "--detach", &wt, SHA_GP], ""),
        pick_fail_step(SHA_NEW_1, TS_COMMIT_1),
        ls_files_conflict_step(),
        ok_step("git", &["cherry-pick", "--abort"], ""),
        ok_step("git", &["rev-list", "--reverse", &format!("{SHA_GP}..{SHA_PARENT}")], ""),
        ok_step("git", &["worktree", "remove", "--force", &wt], ""),
    ]);
    let mut r_bisect_empty = MockRunner::new(empty_steps);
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
            &owned,
            "dag-chart",
            &mut r_bisect_empty,
        )
        .is_err()
    );

    let mut none_steps = git_resolve_prefix();
    none_steps.extend([
        show_ts_step(SHA_GP, TS_TARGET),
        ok_step("git", &["worktree", "add", "--detach", &wt, SHA_GP], ""),
        pick_fail_step(SHA_NEW_1, TS_COMMIT_1),
        ls_files_conflict_step(),
        ok_step("git", &["cherry-pick", "--abort"], ""),
        ok_step("git", &["rev-list", "--reverse", &format!("{SHA_GP}..{SHA_PARENT}")], SHA_P1),
        show_ts_step(SHA_P1, TS_TARGET),
        ok_step("git", &["checkout", "--detach", "--force", SHA_P1], ""),
        ok_step("git", &["clean", "-fdx", "-e", "/target"], ""),
        pick_ok_step(SHA_NEW_1, TS_COMMIT_1),
        ok_step("git", &["rev-parse", "HEAD"], SHA_NEW_1),
        cargo_xtask_fail_step(&wt, "check", "still fails"),
        ok_step("git", &["worktree", "remove", "--force", &wt], ""),
    ]);
    let mut r_bisect_none = MockRunner::new(none_steps);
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
            &owned,
            "dag-chart",
            &mut r_bisect_none,
        )
        .is_err()
    );
    Ok(())
}

#[test]
fn rejects_bisect_selected_prefix_test_or_replay_failures() -> Result<(), String> {
    let (owned, wt) = owned_wt()?;

    let mut test_fail_steps = git_resolve_prefix();
    test_fail_steps.extend([
        show_ts_step(SHA_GP, TS_TARGET),
        ok_step("git", &["worktree", "add", "--detach", &wt, SHA_GP], ""),
        pick_fail_step(SHA_NEW_1, TS_COMMIT_1),
        ls_files_conflict_step(),
        ok_step("git", &["cherry-pick", "--abort"], ""),
        ok_step("git", &["rev-list", "--reverse", &format!("{SHA_GP}..{SHA_PARENT}")], SHA_P1),
        show_ts_step(SHA_P1, TS_TARGET),
        ok_step("git", &["checkout", "--detach", "--force", SHA_P1], ""),
        ok_step("git", &["clean", "-fdx", "-e", "/target"], ""),
        pick_ok_step(SHA_NEW_1, TS_COMMIT_1),
        ok_step("git", &["rev-parse", "HEAD"], SHA_NEW_1),
        cargo_xtask_ok_step(&wt, "check"),
        show_ts_step(SHA_P1, TS_TARGET),
        ok_step("git", &["checkout", "--detach", "--force", SHA_P1], ""),
        ok_step("git", &["clean", "-fdx", "-e", "/target"], ""),
        pick_ok_step(SHA_NEW_1, TS_COMMIT_1),
        ok_step("git", &["rev-parse", "HEAD"], SHA_NEW_1),
        cargo_xtask_fail_step(&wt, "test", "test fail on prefix"),
        ok_step("git", &["worktree", "remove", "--force", &wt], ""),
    ]);
    let mut r_bisect_test_fail = MockRunner::new(test_fail_steps);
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
            &owned,
            "dag-chart",
            &mut r_bisect_test_fail,
        )
        .is_err()
    );
    r_bisect_test_fail.assert_drained();

    // Bisect second replay conflict guard.
    let mut conflict_steps = git_resolve_prefix();
    conflict_steps.extend([
        show_ts_step(SHA_GP, TS_TARGET),
        ok_step("git", &["worktree", "add", "--detach", &wt, SHA_GP], ""),
        pick_fail_step(SHA_NEW_1, TS_COMMIT_1),
        ls_files_conflict_step(),
        ok_step("git", &["cherry-pick", "--abort"], ""),
        ok_step("git", &["rev-list", "--reverse", &format!("{SHA_GP}..{SHA_PARENT}")], SHA_P1),
        show_ts_step(SHA_P1, TS_TARGET),
        ok_step("git", &["checkout", "--detach", "--force", SHA_P1], ""),
        ok_step("git", &["clean", "-fdx", "-e", "/target"], ""),
        pick_ok_step(SHA_NEW_1, TS_COMMIT_1),
        ok_step("git", &["rev-parse", "HEAD"], SHA_NEW_1),
        cargo_xtask_ok_step(&wt, "check"),
        show_ts_step(SHA_P1, TS_TARGET),
        ok_step("git", &["checkout", "--detach", "--force", SHA_P1], ""),
        ok_step("git", &["clean", "-fdx", "-e", "/target"], ""),
        pick_fail_step(SHA_NEW_1, TS_COMMIT_1),
        ls_files_conflict_step(),
        ok_step("git", &["cherry-pick", "--abort"], ""),
        ok_step("git", &["worktree", "remove", "--force", &wt], ""),
    ]);
    let mut r_bisect_replay_conflict = MockRunner::new(conflict_steps);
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
            &owned,
            "dag-chart",
            &mut r_bisect_replay_conflict,
        )
        .is_err()
    );

    // Silence unused FullGitSha warning if only used via strings above.
    assert!(FullGitSha::try_new(SHA_GP.to_owned()).is_ok());
    Ok(())
}

#[test]
fn propagates_fork_point_timestamp_read_failure_in_stage1_fallback() -> Result<(), String> {
    let (owned, wt) = owned_wt()?;
    let mut fp_ts_steps = vec![
        remote_url_step("origin"),
        fetch_branch_step("origin", "main"),
        ok_step("git", &["rev-parse", "--verify", "refs/remotes/origin/main"], SHA_GP),
    ];
    fp_ts_steps.extend(parent_local_only_steps());
    fp_ts_steps.extend([
        ok_step("git", &["rev-parse", "--verify", "refs/heads/dkubb/add/child"], SHA_BRANCH),
        is_ancestor_ok_step(),
        ok_step("git", &["merge-base", SHA_PARENT, SHA_GP], SHA_FORK),
        log_source_step(&source_log_line(SHA_NEW_1, TS_COMMIT_1)),
        show_ts_step(SHA_GP, TS_TARGET),
        ok_step("git", &["worktree", "add", "--detach", &wt, SHA_GP], ""),
        pick_fail_step(SHA_NEW_1, TS_COMMIT_1),
        ls_files_conflict_step(),
        ok_step("git", &["cherry-pick", "--abort"], ""),
        fail_step(
            "git",
            &[
                "-c",
                "i18n.commitEncoding=UTF-8",
                "-c",
                "i18n.logOutputEncoding=UTF-8",
                "show",
                "-s",
                "--format=%ct",
                SHA_FORK,
            ],
            "missing fork point",
        ),
        ok_step("git", &["worktree", "remove", "--force", &wt], ""),
    ]);
    let mut r_fp_ts_err = MockRunner::new(fp_ts_steps);
    let err = run_with_runner(
        Path::new("/repo"),
        &args_vec(&["dkubb/add/child", "--onto", "main", "--parent", "dkubb/add/parent"]),
        &owned,
        "dag-chart",
        &mut r_fp_ts_err,
    )
    .err()
    .ok_or("missing fork-point timestamp must fail Stage 1 fallback")?;
    assert!(err.contains("missing fork point"), "err={err}");

    // Conflict on both grandparent-head and fork-point reports fork-point kind.
    let mut both_steps = vec![
        remote_url_step("origin"),
        fetch_branch_step("origin", "main"),
        ok_step("git", &["rev-parse", "--verify", "refs/remotes/origin/main"], SHA_GP),
    ];
    both_steps.extend(parent_local_only_steps());
    both_steps.extend([
        ok_step("git", &["rev-parse", "--verify", "refs/heads/dkubb/add/child"], SHA_BRANCH),
        is_ancestor_ok_step(),
        ok_step("git", &["merge-base", SHA_PARENT, SHA_GP], SHA_FORK),
        log_source_step(&source_log_line(SHA_NEW_1, TS_COMMIT_1)),
        show_ts_step(SHA_GP, TS_TARGET),
        ok_step("git", &["worktree", "add", "--detach", &wt, SHA_GP], ""),
        pick_fail_step(SHA_NEW_1, TS_COMMIT_1),
        ls_files_conflict_step(),
        ok_step("git", &["cherry-pick", "--abort"], ""),
        show_ts_step(SHA_FORK, TS_TARGET),
        ok_step("git", &["checkout", "--detach", "--force", SHA_FORK], ""),
        ok_step("git", &["clean", "-fdx", "-e", "/target"], ""),
        pick_fail_step(SHA_NEW_1, TS_COMMIT_1),
        ls_files_conflict_step(),
        ok_step("git", &["cherry-pick", "--abort"], ""),
        ok_step("git", &["worktree", "remove", "--force", &wt], ""),
    ]);
    let mut r_both_conflict = MockRunner::new(both_steps);
    let both_err = run_with_runner(
        Path::new("/repo"),
        &args_vec(&["dkubb/add/child", "--onto", "main", "--parent", "dkubb/add/parent"]),
        &owned,
        "dag-chart",
        &mut r_both_conflict,
    )
    .err()
    .ok_or("conflict on both targets must fail closed")?;
    assert!(both_err.contains("fork-point"), "err={both_err}");
    Ok(())
}

fn err_step(program: &'static str, args: &[&str], msg: &str) -> MockStep {
    MockStep {
        program,
        args: args.iter().map(|s| (*s).to_owned()).collect(),
        expected_cwd: None,
        expected_envs: None,
        write_file: None,
        result: Err(msg.to_owned()),
    }
}

fn git_resolve_prefix_with_fetch(local_dry_run: bool) -> Vec<MockStep> {
    let mut steps = Vec::new();
    if local_dry_run {
        steps.push(remote_url_step("origin"));
        steps.extend([
            fetch_branch_step("origin", "main"),
            ok_step("git", &["rev-parse", "--verify", "refs/remotes/origin/main"], SHA_GP),
        ]);
        steps.extend(parent_local_only_steps());
    } else {
        steps.extend([
            verified_fetch_branch_step("origin", "main"),
            ok_step("git", &["rev-parse", "--verify", "refs/remotes/origin/main"], SHA_GP),
        ]);
        steps.extend(verified_parent_local_only_steps());
    }
    steps.extend([
        ok_step("git", &["rev-parse", "--verify", "refs/heads/dkubb/add/child"], SHA_BRANCH),
        is_ancestor_ok_step(),
        ok_step("git", &["merge-base", SHA_PARENT, SHA_GP], SHA_GP),
        log_source_step(&source_log_line(SHA_NEW_1, TS_COMMIT_1)),
    ]);
    steps
}

fn git_resolve_prefix() -> Vec<MockStep> {
    git_resolve_prefix_with_fetch(true)
}

fn local_stage2_prefix(wt_str: &str) -> Vec<MockStep> {
    let mut steps = Vec::from(verify_remote_steps());
    steps.extend(git_resolve_prefix_with_fetch(false));
    steps.extend([
        show_ts_step(SHA_GP, TS_TARGET),
        ok_step("git", &["worktree", "add", "--detach", wt_str, SHA_GP], ""),
        pick_ok_step(SHA_NEW_1, TS_COMMIT_1),
        ok_step("git", &["rev-parse", "HEAD"], SHA_NEW_1),
        cargo_xtask_ok_step(wt_str, "check"),
        cargo_xtask_ok_step(wt_str, "test"),
    ]);
    steps
}

#[test]
fn aborts_bisect_on_check_infrastructure_error() -> Result<(), String> {
    let (owned, wt) = owned_wt()?;
    for (status_code, detail) in [
        (None, "SIGTERM"),
        (Some(1), "xtask internal err"),
        (Some(2), "invalid invocation"),
        (Some(101), "xtask compile failed"),
    ] {
        let mut infra_steps = git_resolve_prefix();
        infra_steps.extend([
            show_ts_step(SHA_GP, TS_TARGET),
            ok_step("git", &["worktree", "add", "--detach", &wt, SHA_GP], ""),
            pick_fail_step(SHA_NEW_1, TS_COMMIT_1),
            ls_files_conflict_step(),
            ok_step("git", &["cherry-pick", "--abort"], ""),
            ok_step("git", &["rev-list", "--reverse", &format!("{SHA_GP}..{SHA_PARENT}")], SHA_P1),
            show_ts_step(SHA_P1, TS_TARGET),
        ]);
        infra_steps.extend(reuse_wt_steps(SHA_P1));
        infra_steps.extend([
            pick_ok_step(SHA_NEW_1, TS_COMMIT_1),
            ok_step("git", &["rev-parse", "HEAD"], SHA_NEW_1),
            cargo_xtask_check_infra_step(&wt, status_code, detail),
            ok_step("git", &["worktree", "remove", "--force", &wt], ""),
        ]);
        let mut r_infra = MockRunner::new(infra_steps);
        let err = run_with_runner(
            Path::new("/repo"),
            &args_vec(&[
                "dkubb/add/child",
                "--onto",
                "main",
                "--parent",
                "dkubb/add/parent",
                "--bisect-parent-prefix",
            ]),
            &owned,
            "dag-chart",
            &mut r_infra,
        )
        .err()
        .ok_or("bisect check infra error must fail immediately")?;
        assert!(err.contains("infrastructure error"), "err={err}");
        r_infra.assert_drained();
    }
    Ok(())
}

#[test]
fn bisects_fork_point_index_zero_and_allows_plan_edge_collapse() -> Result<(), String> {
    let ((owned, wt), temp_ref) = (owned_wt()?, child_temp_ref());
    let repo_dir = TempDirGuard::new("fp-edge-ok")?;
    let plan_path = repo_dir.path().join("plan.yaml");
    fs::write(
        &plan_path,
        "tasks:\n  - id: T-CHILD\n    depends_on:\n      - T-PARENT\n      - T-OTHER\n",
    )
    .map_err(|e| e.to_string())?;
    let mut fp_steps = collapse_guards_steps(true);
    fp_steps.extend(verify_remote_steps());
    fp_steps.extend([
        verified_fetch_branch_step("origin", "main"),
        ok_step("git", &["rev-parse", "--verify", "refs/remotes/origin/main"], SHA_GP),
    ]);
    fp_steps.extend(verified_parent_local_only_steps());
    fp_steps.extend([
        ok_step("git", &["rev-parse", "--verify", "refs/heads/dkubb/add/child"], SHA_BRANCH),
        is_ancestor_ok_step(),
        ok_step("git", &["merge-base", SHA_PARENT, SHA_GP], SHA_FORK),
        log_source_step(&source_log_line(SHA_NEW_1, TS_COMMIT_1)),
        show_ts_step(SHA_GP, TS_TARGET),
        ok_step("git", &["worktree", "add", "--detach", &wt, SHA_GP], ""),
        pick_ok_step(SHA_NEW_1, TS_COMMIT_1),
        ok_step("git", &["rev-parse", "HEAD"], SHA_NEW_1),
        cargo_xtask_fail_step(&wt, "check", "grandparent head API changed"),
        ok_step("git", &["rev-list", "--reverse", &format!("{SHA_FORK}..{SHA_PARENT}")], SHA_P1),
        show_ts_step(SHA_P1, TS_TARGET),
    ]);
    fp_steps.extend(reuse_wt_steps(SHA_P1));
    fp_steps.extend([
        pick_ok_step(SHA_NEW_1, TS_COMMIT_1),
        ok_step("git", &["rev-parse", "HEAD"], SHA_NEW_1),
        cargo_xtask_ok_step(&wt, "check"),
        show_ts_step(SHA_FORK, TS_TARGET),
    ]);
    fp_steps.extend(reuse_wt_steps(SHA_FORK));
    fp_steps.extend([
        pick_ok_step(SHA_NEW_1, TS_COMMIT_1),
        ok_step("git", &["rev-parse", "HEAD"], SHA_NEW_1),
        cargo_xtask_ok_step(&wt, "check"),
        show_ts_step(SHA_FORK, TS_TARGET),
    ]);
    fp_steps.extend(reuse_wt_steps(SHA_FORK));
    fp_steps.extend([
        pick_ok_step(SHA_NEW_1, TS_COMMIT_1),
        ok_step("git", &["rev-parse", "HEAD"], SHA_NEW_1),
        cargo_xtask_ok_step(&wt, "test"),
        rules_api_step(RULES_JSON),
        wd_runs_ok_step(SHA_NEW_1),
        checks_api_step(SHA_NEW_1, CHECKS_GREEN_JSON),
        ok_step("git", &["rev-list", "--reverse", &format!("{SHA_FORK}..{SHA_NEW_1}")], SHA_NEW_1),
        ok_step("git", &["checkout", "--detach", SHA_NEW_1], "").with_cwd(owned.worktree_dir()),
        cargo_xtask_rti_ok_step(&wt, SHA_NEW_1),
        rules_api_step(RULES_JSON),
        wd_runs_ok_step(SHA_NEW_1),
        checks_api_step(SHA_NEW_1, CHECKS_GREEN_JSON),
    ]);
    fp_steps.extend(collapse_guards_steps(true));
    fp_steps.extend([
        ok_step(
            "git",
            &["update-ref", "--no-deref", "refs/heads/dkubb/add/child", SHA_NEW_1, SHA_BRANCH],
            "",
        ),
        clean_status_step(),
        ok_step(
            "dag-chart",
            &["--file", "plan.yaml", "dependency", "remove", "--", "T-CHILD", "T-PARENT"],
            "",
        )
        .with_write(plan_path, "tasks:\n  - id: T-CHILD\n    depends_on:\n      - T-OTHER\n"),
        delete_probe_step(&temp_ref, SHA_NEW_1),
        ok_step("git", &["worktree", "remove", "--force", &wt], ""),
    ]);
    let mut fp_args = collapse_args_vec(true);
    fp_args.push("--bisect-parent-prefix".to_owned());
    let mut r_fp = MockRunner::new(fp_steps);
    let fp_out = run_with_runner(repo_dir.path(), &fp_args, &owned, "dag-chart", &mut r_fp)?;
    assert!(matches!(
        &fp_out.stage,
        OutcomeStage::Collapsed {
            plan: CollapsePlan::PromoteOntoGrandparent {
                target: super::GrandparentTarget::ForkPoint(sha),
                task_edge: Some(_),
            },
            ..
        } if sha.as_str() == SHA_FORK
    ));
    r_fp.assert_drained();
    Ok(())
}

#[test]
fn propagates_git_ref_resolution_errors_fail_closed() -> Result<(), String> {
    let (owned, _) = owned_wt()?;
    let base_args =
        args_vec(&["dkubb/add/child", "--onto", "main", "--parent", "dkubb/add/parent"]);

    let mut r_same_parent = MockRunner::new(vec![ok_step(
        "gh",
        &["pr", "view", "dkubb/add/child", "--json", "baseRefName", "--jq", ".baseRefName"],
        "main\n",
    )]);
    let same_err = run_with_runner(
        Path::new("/repo"),
        &args_vec(&["dkubb/add/child", "--onto", "main"]),
        &owned,
        "dag-chart",
        &mut r_same_parent,
    )
    .err()
    .ok_or("PR-inferred parent equal to grandparent must fail")?;
    assert!(same_err.contains("must differ from both"), "same_err={same_err}");
    r_same_parent.assert_drained();

    let err_cases: Vec<Vec<MockStep>> = vec![
        vec![err_step("git", &["remote", "get-url", "origin"], "spawn err")],
        vec![
            remote_url_step("origin"),
            fail_step(
                "git",
                &[
                    "fetch",
                    "--no-tags",
                    "--refmap=",
                    "origin",
                    "+refs/heads/main:refs/remotes/origin/main",
                ],
                "fetch err",
            ),
        ],
        vec![
            remote_url_step("origin"),
            fetch_branch_step("origin", "main"),
            fail_step("git", &["rev-parse", "--verify", "refs/remotes/origin/main"], "no gp"),
        ],
        vec![
            fail_step("git", &["remote", "get-url", "origin"], "no remote"),
            fail_step(
                "git",
                &["rev-parse", "--verify", "refs/remotes/origin/main"],
                "no remote ref",
            ),
            fail_step("git", &["rev-parse", "--verify", "refs/heads/main"], "no local main"),
        ],
        vec![
            fail_step("git", &["remote", "get-url", "origin"], "no remote"),
            ok_step("git", &["rev-parse", "--verify", "refs/remotes/origin/main"], SHA_GP),
            ref_missing_step("refs/heads/dkubb/add/parent"),
            ref_missing_step("refs/remotes/origin/dkubb/add/parent"),
        ],
        vec![
            fail_step("git", &["remote", "get-url", "origin"], "no remote"),
            ok_step("git", &["rev-parse", "--verify", "refs/remotes/origin/main"], SHA_GP),
            ref_missing_step("refs/heads/dkubb/add/parent"),
            fail_step(
                "git",
                &["rev-parse", "--verify", "--quiet", "refs/remotes/origin/dkubb/add/parent"],
                "corrupt tracking ref",
            ),
        ],
    ];
    for steps in err_cases {
        let mut r = MockRunner::new(steps);
        assert!(
            run_with_runner(Path::new("/repo"), &base_args, &owned, "dag-chart", &mut r).is_err()
        );
        r.assert_drained();
    }
    Ok(())
}

#[test]
fn propagates_parent_tip_resolution_errors_fail_closed() -> Result<(), String> {
    let (owned, _) = owned_wt()?;
    let base_args =
        args_vec(&["dkubb/add/child", "--onto", "main", "--parent", "dkubb/add/parent"]);
    let gp_ok = || {
        vec![
            remote_url_step("origin"),
            fetch_branch_step("origin", "main"),
            ok_step("git", &["rev-parse", "--verify", "refs/remotes/origin/main"], SHA_GP),
        ]
    };
    let p_local = "refs/heads/dkubb/add/parent";
    let p_remote = "refs/remotes/origin/dkubb/add/parent";
    let rp_local = ["rev-parse", "--verify", "--quiet", p_local];
    let ls_p = ["ls-remote", "--exit-code", "--heads", "origin", p_local];
    let both_tips = || {
        vec![
            ok_step("git", &rp_local, SHA_P1),
            ls_remote_exists_step("origin", "dkubb/add/parent", SHA_P2),
            fetch_branch_step("origin", "dkubb/add/parent"),
            ok_step("git", &["rev-parse", "--verify", p_remote], SHA_P2),
        ]
    };
    let mut div_a = both_tips();
    div_a.extend([
        mock_step("git", &["merge-base", "--is-ancestor", SHA_P1, SHA_P2], None, 1, "", ""),
        mock_step("git", &["merge-base", "--is-ancestor", SHA_P2, SHA_P1], None, 1, "", ""),
    ]);
    let mut anc1_err = both_tips();
    anc1_err.push(fail_step("git", &["merge-base", "--is-ancestor", SHA_P1, SHA_P2], "fatal"));
    let mut anc2_err = both_tips();
    anc2_err.extend([
        mock_step("git", &["merge-base", "--is-ancestor", SHA_P1, SHA_P2], None, 1, "", ""),
        mock_step("git", &["merge-base", "--is-ancestor", SHA_P2, SHA_P1], None, 128, "", ""),
    ]);
    let parent_err_tails: Vec<Vec<MockStep>> = vec![
        vec![err_step("git", &rp_local, "rev-parse spawn err")],
        vec![ok_step("git", &rp_local, "not-a-sha")],
        vec![mock_step("git", &rp_local, None, 128, "", "")],
        vec![fail_step("git", &rp_local, "corrupt local ref")],
        vec![ref_missing_step(p_local), err_step("git", &ls_p, "ls-remote spawn err")],
        vec![ref_missing_step(p_local), mock_step("git", &ls_p, None, 2, "", "fatal exit 2")],
        vec![ref_missing_step(p_local), fail_step("git", &ls_p, "network err")],
        vec![
            ref_missing_step(p_local),
            ls_remote_exists_step("origin", "dkubb/add/parent", SHA_PARENT),
            fail_step(
                "git",
                &["fetch", "--no-tags", "--refmap=", "origin", &format!("+{p_local}:{p_remote}")],
                "fetch parent err",
            ),
        ],
        vec![
            ref_missing_step(p_local),
            ls_remote_exists_step("origin", "dkubb/add/parent", SHA_PARENT),
            fetch_branch_step("origin", "dkubb/add/parent"),
            fail_step("git", &["rev-parse", "--verify", p_remote], "no remote"),
        ],
        div_a,
        anc1_err,
        anc2_err,
    ];
    for tail in parent_err_tails {
        let mut steps = gp_ok();
        steps.extend(tail);
        let mut r = MockRunner::new(steps);
        assert!(
            run_with_runner(Path::new("/repo"), &base_args, &owned, "dag-chart", &mut r).is_err()
        );
        r.assert_drained();
    }
    Ok(())
}

#[test]
fn propagates_branch_range_and_merge_base_errors_fail_closed() -> Result<(), String> {
    let (owned, _) = owned_wt()?;
    let base_args =
        args_vec(&["dkubb/add/child", "--onto", "main", "--parent", "dkubb/add/parent"]);
    let parent_prefix = || {
        let mut s = vec![
            remote_url_step("origin"),
            fetch_branch_step("origin", "main"),
            ok_step("git", &["rev-parse", "--verify", "refs/remotes/origin/main"], SHA_GP),
        ];
        s.extend(parent_local_only_steps());
        s
    };
    let br_ref = "refs/heads/dkubb/add/child";
    let br_ok = || ok_step("git", &["rev-parse", "--verify", br_ref], SHA_BRANCH);
    let range = format!("{SHA_PARENT}..{SHA_BRANCH}");
    let log_args = [
        "-c",
        "i18n.commitEncoding=UTF-8",
        "-c",
        "i18n.logOutputEncoding=UTF-8",
        "log",
        "--reverse",
        SOURCE_COMMIT_LOG_FORMAT,
        &range,
    ];
    let mb_ok = || ok_step("git", &["merge-base", SHA_PARENT, SHA_GP], SHA_GP);
    let anc_args = ["merge-base", "--is-ancestor", SHA_PARENT, SHA_BRANCH];
    let err_cases: Vec<(Vec<MockStep>, &str)> = vec![
        (vec![fail_step("git", &["rev-parse", "--verify", br_ref], "no branch")], "no branch"),
        (vec![br_ok(), mock_step("git", &anc_args, None, 1, "", "")], "not an ancestor"),
        (vec![br_ok(), err_step("git", &anc_args, "spawn err")], "spawn err"),
        (
            vec![
                br_ok(),
                is_ancestor_ok_step(),
                fail_step("git", &["merge-base", SHA_PARENT, SHA_GP], "no base"),
            ],
            "no base",
        ),
        (
            vec![
                br_ok(),
                is_ancestor_ok_step(),
                ok_step("git", &["merge-base", SHA_PARENT, SHA_GP], "not-a-sha"),
            ],
            "not-a-sha",
        ),
        (
            vec![br_ok(), is_ancestor_ok_step(), mb_ok(), fail_step("git", &log_args, "log boom")],
            "log boom",
        ),
        (vec![br_ok(), is_ancestor_ok_step(), mb_ok(), log_source_step("x")], "malformed"),
    ];
    for (tail, expected) in err_cases {
        let mut steps = parent_prefix();
        steps.extend(tail);
        let mut r = MockRunner::new(steps);
        let err = run_with_runner(Path::new("/repo"), &base_args, &owned, "dag-chart", &mut r)
            .err()
            .ok_or("expected branch range or merge-base error")?;
        assert!(err.contains(expected), "expected `{expected}` in `{err}`");
        r.assert_drained();
    }
    Ok(())
}

#[test]
fn propagates_stage1_replay_command_errors_fail_closed() -> Result<(), String> {
    let (owned, wt) = owned_wt()?;
    let base_args =
        args_vec(&["dkubb/add/child", "--onto", "main", "--parent", "dkubb/add/parent"]);

    let tails: Vec<Vec<MockStep>> = vec![
        vec![fail_step(
            "git",
            &[
                "-c",
                "i18n.commitEncoding=UTF-8",
                "-c",
                "i18n.logOutputEncoding=UTF-8",
                "show",
                "-s",
                "--format=%ct",
                SHA_GP,
            ],
            "ts err",
        )],
        vec![ok_step(
            "git",
            &[
                "-c",
                "i18n.commitEncoding=UTF-8",
                "-c",
                "i18n.logOutputEncoding=UTF-8",
                "show",
                "-s",
                "--format=%ct",
                SHA_GP,
            ],
            "not-a-ts",
        )],
        vec![
            show_ts_step(SHA_GP, TS_TARGET),
            fail_step("git", &["worktree", "add", "--detach", &wt, SHA_GP], "wt"),
            ok_step("git", &["worktree", "remove", "--force", &wt], ""),
        ],
        vec![
            show_ts_step(SHA_GP, TS_TARGET),
            ok_step("git", &["worktree", "add", "--detach", &wt, SHA_GP], ""),
            err_step(
                "git",
                &[
                    "-c",
                    "commit.gpgsign=false",
                    "-c",
                    "rerere.enabled=false",
                    "-c",
                    "i18n.commitEncoding=UTF-8",
                    "-c",
                    "i18n.logOutputEncoding=UTF-8",
                    "cherry-pick",
                    SHA_NEW_1,
                ],
                "spawn err",
            ),
            ok_step("git", &["worktree", "remove", "--force", &wt], ""),
        ],
        vec![
            show_ts_step(SHA_GP, TS_TARGET),
            ok_step("git", &["worktree", "add", "--detach", &wt, SHA_GP], ""),
            pick_ok_step(SHA_NEW_1, TS_COMMIT_1),
            fail_step("git", &["rev-parse", "HEAD"], "head err"),
            ok_step("git", &["worktree", "remove", "--force", &wt], ""),
        ],
        vec![
            show_ts_step(SHA_GP, TS_TARGET),
            ok_step("git", &["worktree", "add", "--detach", &wt, SHA_GP], ""),
            pick_ok_step(SHA_NEW_1, TS_COMMIT_1),
            ok_step("git", &["rev-parse", "HEAD"], "bad-head-sha"),
            ok_step("git", &["worktree", "remove", "--force", &wt], ""),
        ],
        vec![
            show_ts_step(SHA_GP, TS_TARGET),
            ok_step("git", &["worktree", "add", "--detach", &wt, SHA_GP], ""),
            pick_ok_step(SHA_NEW_1, TS_COMMIT_1),
            ok_step("git", &["rev-parse", "HEAD"], SHA_NEW_1),
            err_step("cargo", &["xtask", "check"], "cargo spawn err"),
            ok_step("git", &["worktree", "remove", "--force", &wt], ""),
        ],
    ];
    for tail in tails {
        let mut steps = git_resolve_prefix();
        steps.extend(tail);
        let mut r = MockRunner::new(steps);
        assert!(
            run_with_runner(Path::new("/repo"), &base_args, &owned, "dag-chart", &mut r).is_err()
        );
        r.assert_drained();
    }
    Ok(())
}

#[test]
fn propagates_bisect_command_errors_and_overlong_what_if_ref() -> Result<(), String> {
    let (owned, wt) = owned_wt()?;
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
            show_ts_step(SHA_GP, TS_TARGET),
            ok_step("git", &["worktree", "add", "--detach", &wt, SHA_GP], ""),
            pick_fail_step(SHA_NEW_1, TS_COMMIT_1),
            ls_files_conflict_step(),
            ok_step("git", &["cherry-pick", "--abort"], ""),
        ]);
        steps
    };
    let bisect_tails: Vec<Vec<MockStep>> = vec![
        vec![
            fail_step("git", &["rev-list", "--reverse", &format!("{SHA_GP}..{SHA_PARENT}")], "e"),
            ok_step("git", &["worktree", "remove", "--force", &wt], ""),
        ],
        vec![
            ok_step("git", &["rev-list", "--reverse", &format!("{SHA_GP}..{SHA_PARENT}")], "bad"),
            ok_step("git", &["worktree", "remove", "--force", &wt], ""),
        ],
        vec![
            ok_step("git", &["rev-list", "--reverse", &format!("{SHA_GP}..{SHA_PARENT}")], SHA_P1),
            show_ts_step(SHA_P1, TS_TARGET),
            fail_step("git", &["checkout", "--detach", "--force", SHA_P1], "co err"),
            ok_step("git", &["worktree", "remove", "--force", &wt], ""),
        ],
        vec![
            ok_step("git", &["rev-list", "--reverse", &format!("{SHA_GP}..{SHA_PARENT}")], SHA_P1),
            show_ts_step(SHA_P1, TS_TARGET),
            ok_step("git", &["checkout", "--detach", "--force", SHA_P1], ""),
            fail_step("git", &["clean", "-fdx", "-e", "/target"], "clean err"),
            ok_step("git", &["worktree", "remove", "--force", &wt], ""),
        ],
        vec![
            ok_step("git", &["rev-list", "--reverse", &format!("{SHA_GP}..{SHA_PARENT}")], SHA_P1),
            show_ts_step(SHA_P1, TS_TARGET),
            ok_step("git", &["checkout", "--detach", "--force", SHA_P1], ""),
            ok_step("git", &["clean", "-fdx", "-e", "/target"], ""),
            pick_ok_step(SHA_NEW_1, TS_COMMIT_1),
            ok_step("git", &["rev-parse", "HEAD"], SHA_NEW_1),
            cargo_xtask_ok_step(&wt, "check"),
            show_ts_step(SHA_P1, TS_TARGET),
            fail_step("git", &["checkout", "--detach", "--force", SHA_P1], "co2 err"),
            ok_step("git", &["worktree", "remove", "--force", &wt], ""),
        ],
    ];
    for tail in bisect_tails {
        let mut steps = conflict_prefix();
        steps.extend(tail);
        let mut r = MockRunner::new(steps);
        assert!(
            run_with_runner(Path::new("/repo"), &bisect_args, &owned, "dag-chart", &mut r).is_err()
        );
        r.assert_drained();
    }

    // Long branch names (250 bytes) now produce a bounded <=256-byte WhatIfRef and proceed cleanly.
    let long_branch = "a".repeat(250);
    let long_ref = WhatIfRef::for_branch(
        &GitBranchName::try_new(long_branch.clone()).map_err(|e| e.to_string())?,
    );
    assert!(long_ref.as_str().len() <= 256);
    Ok(())
}

#[test]
fn propagates_stage2_github_api_errors() -> Result<(), String> {
    let (owned, wt) = owned_wt()?;
    let push_args = args_vec(&[
        "dkubb/add/child",
        "--onto",
        "main",
        "--parent",
        "dkubb/add/parent",
        "--push-what-if",
    ]);
    let checks_ep = format!("repos/dkubb/symbiote/commits/{SHA_NEW_1}/check-runs?per_page=100");
    for early_steps in [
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
    ] {
        let mut r = MockRunner::new(early_steps);
        assert!(
            run_with_runner(Path::new("/repo"), &push_args, &owned, "dag-chart", &mut r).is_err()
        );
        r.assert_drained();
    }
    let gh_tails: Vec<Vec<MockStep>> = vec![
        vec![fail_step(
            "gh",
            &[
                "api",
                "--paginate",
                "--hostname",
                "github.com",
                "repos/dkubb/symbiote/rules/branches/main?per_page=100",
            ],
            "rules err",
        )],
        vec![rules_api_step("not-json")],
        vec![
            rules_api_step(RULES_JSON),
            wd_runs_empty_step(SHA_NEW_1),
            fail_step(
                "gh",
                &["api", "--paginate", "--hostname", "github.com", &checks_ep],
                "api err",
            ),
        ],
        vec![
            rules_api_step(RULES_JSON),
            wd_runs_empty_step(SHA_NEW_1),
            ok_step(
                "gh",
                &["api", "--paginate", "--hostname", "github.com", &checks_ep],
                "bad-json",
            ),
        ],
    ];
    for mut tail in gh_tails {
        tail.push(ok_step("git", &["worktree", "remove", "--force", &wt], ""));
        let mut steps = local_stage2_prefix(&wt);
        steps.extend(tail);
        let mut r = MockRunner::new(steps);
        assert!(
            run_with_runner(Path::new("/repo"), &push_args, &owned, "dag-chart", &mut r).is_err()
        );
        r.assert_drained();
    }
    Ok(())
}

#[test]
fn propagates_stage2_push_and_workflow_dispatch_errors() -> Result<(), String> {
    let (owned, wt) = owned_wt()?;
    let temp_ref = child_temp_ref();
    let full_ref = format!("refs/heads/{temp_ref}");
    assert_eq!(parse_observed_probe_oid("", &full_ref)?, None);
    assert_eq!(
        parse_observed_probe_oid(&format!("{SHA_NEW_1}\t{full_ref}\n"), &full_ref)?
            .map(|s| s.as_str().to_owned()),
        Some(SHA_NEW_1.to_owned())
    );
    for bad in [
        format!("{SHA_NEW_1}\t{full_ref}\n{SHA_NEW_2}\t{full_ref}\n"),
        "malformed-line".to_owned(),
        format!("{SHA_NEW_1}\trefs/heads/other\n"),
        format!("not-a-sha\t{full_ref}\n"),
    ] {
        assert!(parse_observed_probe_oid(&bad, &full_ref).is_err(), "expected error for `{bad}`");
    }

    let push_args = args_vec(&[
        "dkubb/add/child",
        "--onto",
        "main",
        "--parent",
        "dkubb/add/parent",
        "--push-what-if",
    ]);
    let refspec = format!("{SHA_NEW_1}:refs/heads/{temp_ref}");
    let empty_lease = format!("--force-with-lease=refs/heads/{temp_ref}:");
    let existing_lease = format!("--force-with-lease=refs/heads/{temp_ref}:{SHA_OLD_PROBE}");
    let gh_prefix = || vec![rules_api_step(RULES_JSON)];
    let tails: Vec<Vec<MockStep>> = vec![
        vec![
            wd_runs_empty_step(SHA_NEW_1),
            checks_api_step(SHA_NEW_1, CHECKS_EMPTY_JSON),
            fail_step(
                "git",
                &["ls-remote", "--heads", crate::merge_pr::VERIFIED_REMOTE_SLOT, &full_ref],
                "ls-remote err",
            ),
            ok_step("git", &["worktree", "remove", "--force", &wt], ""),
        ],
        vec![
            wd_runs_empty_step(SHA_NEW_1),
            checks_api_step(SHA_NEW_1, CHECKS_EMPTY_JSON),
            ls_remote_probe_step(&temp_ref, None),
            fail_step(
                "git",
                &["push", &empty_lease, crate::merge_pr::VERIFIED_REMOTE_SLOT, &refspec],
                "push err",
            ),
            ok_step("git", &["worktree", "remove", "--force", &wt], ""),
        ],
        vec![
            wd_runs_empty_step(SHA_NEW_1),
            checks_api_step(SHA_NEW_1, CHECKS_EMPTY_JSON),
            ls_remote_probe_step(&temp_ref, None),
            push_probe_lease_step(&temp_ref, SHA_NEW_1, None),
            fail_step(
                "gh",
                &[
                    "workflow",
                    "run",
                    "ci.yml",
                    "--repo",
                    "github.com/dkubb/symbiote",
                    "--ref",
                    &temp_ref,
                ],
                "err",
            ),
            ok_step("git", &["worktree", "remove", "--force", &wt], ""),
        ],
        vec![
            wd_runs_ok_step(SHA_NEW_1),
            checks_api_step(SHA_NEW_1, CHECKS_FAILED_JSON),
            ls_remote_probe_step(&temp_ref, Some(SHA_OLD_PROBE)),
            fail_step(
                "git",
                &["push", &existing_lease, crate::merge_pr::VERIFIED_REMOTE_SLOT, &refspec],
                "retry push err",
            ),
            ok_step("git", &["worktree", "remove", "--force", &wt], ""),
        ],
    ];
    for tail in tails {
        let mut steps = local_stage2_prefix(&wt);
        steps.extend(gh_prefix());
        steps.extend(tail);
        let mut r = MockRunner::new(steps);
        assert!(
            run_with_runner(Path::new("/repo"), &push_args, &owned, "dag-chart", &mut r).is_err()
        );
        r.assert_drained();
    }
    Ok(())
}

#[test]
fn propagates_stage3_git_and_checkout_errors() -> Result<(), String> {
    let (owned, wt) = owned_wt()?;
    let collapse_args = args_vec(&[
        "dkubb/add/child",
        "--onto",
        "main",
        "--parent",
        "dkubb/add/parent",
        "--collapse",
    ]);
    let base_prefix = || {
        let mut steps = collapse_guards_steps(false);
        steps.extend(local_stage2_prefix(&wt));
        steps.extend([
            rules_api_step(RULES_JSON),
            wd_runs_ok_step(SHA_NEW_1),
            checks_api_step(SHA_NEW_1, CHECKS_GREEN_JSON),
        ]);
        steps
    };
    // Stage 3 Infrastructure errors preserve the green remote probe ref (no delete push).
    let tails = vec![
        vec![
            fail_step(
                "git",
                &["rev-list", "--reverse", &format!("{SHA_GP}..{SHA_NEW_1}")],
                "rev err",
            ),
            ok_step("git", &["worktree", "remove", "--force", &wt], ""),
        ],
        vec![
            ok_step("git", &["rev-list", "--reverse", &format!("{SHA_GP}..{SHA_NEW_1}")], ""),
            ok_step("git", &["worktree", "remove", "--force", &wt], ""),
        ],
        vec![
            ok_step(
                "git",
                &["rev-list", "--reverse", &format!("{SHA_GP}..{SHA_NEW_1}")],
                &format!("{SHA_NEW_1}\n{SHA_NEW_2}\n"),
            ),
            ok_step("git", &["worktree", "remove", "--force", &wt], ""),
        ],
        vec![
            ok_step(
                "git",
                &["rev-list", "--reverse", &format!("{SHA_GP}..{SHA_NEW_1}")],
                "bad-sha",
            ),
            ok_step("git", &["worktree", "remove", "--force", &wt], ""),
        ],
        vec![
            ok_step(
                "git",
                &["rev-list", "--reverse", &format!("{SHA_GP}..{SHA_NEW_1}")],
                SHA_NEW_1,
            ),
            fail_step("git", &["checkout", "--detach", SHA_NEW_1], "co err"),
            ok_step("git", &["worktree", "remove", "--force", &wt], ""),
        ],
        vec![
            ok_step(
                "git",
                &["rev-list", "--reverse", &format!("{SHA_GP}..{SHA_NEW_1}")],
                SHA_NEW_1,
            ),
            ok_step("git", &["checkout", "--detach", SHA_NEW_1], ""),
            err_step("cargo", &["xtask", "rti", SHA_NEW_1], "rti spawn failed"),
            ok_step("git", &["worktree", "remove", "--force", &wt], ""),
        ],
        vec![
            ok_step(
                "git",
                &["rev-list", "--reverse", &format!("{SHA_GP}..{SHA_NEW_1}")],
                SHA_NEW_1,
            ),
            ok_step("git", &["checkout", "--detach", SHA_NEW_1], ""),
            cargo_xtask_rti_infra_step(&wt, SHA_NEW_1, None, "killed by SIGTERM"),
            ok_step("git", &["worktree", "remove", "--force", &wt], ""),
        ],
        vec![
            ok_step(
                "git",
                &["rev-list", "--reverse", &format!("{SHA_GP}..{SHA_NEW_1}")],
                SHA_NEW_1,
            ),
            ok_step("git", &["checkout", "--detach", SHA_NEW_1], ""),
            cargo_xtask_rti_infra_step(&wt, SHA_NEW_1, Some(127), "rti tool missing"),
            ok_step("git", &["worktree", "remove", "--force", &wt], ""),
        ],
    ];
    for tail in tails {
        let mut steps = base_prefix();
        steps.extend(tail);
        let mut r = MockRunner::new(steps);
        assert!(
            run_with_runner(Path::new("/repo"), &collapse_args, &owned, "dag-chart", &mut r)
                .is_err()
        );
        r.assert_drained();
    }
    Ok(())
}

#[test]
fn bisects_fork_point_index_zero_when_grandparent_head_check_fails() -> Result<(), String> {
    let (owned, wt) = owned_wt()?;
    let mut steps = vec![
        remote_url_step("origin"),
        fetch_branch_step("origin", "main"),
        ok_step("git", &["rev-parse", "--verify", "refs/remotes/origin/main"], SHA_GP),
    ];
    steps.extend(parent_local_only_steps());
    steps.extend([
        ok_step("git", &["rev-parse", "--verify", "refs/heads/dkubb/add/child"], SHA_BRANCH),
        is_ancestor_ok_step(),
        ok_step("git", &["merge-base", SHA_PARENT, SHA_GP], SHA_FORK),
        log_source_step(&source_log_line(SHA_NEW_1, TS_COMMIT_1)),
        show_ts_step(SHA_GP, TS_TARGET),
        ok_step("git", &["worktree", "add", "--detach", &wt, SHA_GP], ""),
        pick_ok_step(SHA_NEW_1, TS_COMMIT_1),
        ok_step("git", &["rev-parse", "HEAD"], SHA_NEW_1),
        cargo_xtask_fail_step(&wt, "check", "grandparent head check rejected"),
        ok_step("git", &["rev-list", "--reverse", &format!("{SHA_FORK}..{SHA_PARENT}")], SHA_P1),
        show_ts_step(SHA_P1, TS_TARGET),
    ]);
    steps.extend(reuse_wt_steps(SHA_P1));
    steps.extend([
        pick_ok_step(SHA_NEW_1, TS_COMMIT_1),
        ok_step("git", &["rev-parse", "HEAD"], SHA_NEW_1),
        cargo_xtask_ok_step(&wt, "check"),
        show_ts_step(SHA_FORK, TS_TARGET),
    ]);
    steps.extend(reuse_wt_steps(SHA_FORK));
    steps.extend([
        pick_ok_step(SHA_NEW_1, TS_COMMIT_1),
        ok_step("git", &["rev-parse", "HEAD"], SHA_NEW_1),
        cargo_xtask_ok_step(&wt, "check"),
        show_ts_step(SHA_FORK, TS_TARGET),
    ]);
    steps.extend(reuse_wt_steps(SHA_FORK));
    steps.extend([
        pick_ok_step(SHA_NEW_1, TS_COMMIT_1),
        ok_step("git", &["rev-parse", "HEAD"], SHA_NEW_1),
        cargo_xtask_ok_step(&wt, "test"),
        ok_step("git", &["worktree", "remove", "--force", &wt], ""),
    ]);
    let mut runner = MockRunner::new(steps);
    let out = run_with_runner(
        Path::new("/repo"),
        &args_vec(&[
            "dkubb/add/child",
            "--onto",
            "main",
            "--parent",
            "dkubb/add/parent",
            "--bisect-parent-prefix",
        ]),
        &owned,
        "dag-chart",
        &mut runner,
    )?;
    assert!(matches!(
        &out.stage,
        OutcomeStage::Local { target_kind: ReparentTargetKind::ForkPoint, target_sha, .. }
            if target_sha.as_str() == SHA_FORK
    ));
    runner.assert_drained();
    Ok(())
}

#[test]
fn parses_source_commit_metadata_and_computes_deterministic_timestamps() -> Result<(), String> {
    assert_eq!(parse_unix_timestamp(" 1700000000 \n", "target")?, 1_700_000_000);
    assert!(parse_unix_timestamp("not-a-timestamp", "target").is_err());

    assert_eq!(next_deterministic_committer_timestamp(100, 150), 150);
    assert_eq!(next_deterministic_committer_timestamp(100, 101), 101);
    assert_eq!(next_deterministic_committer_timestamp(100, 100), 101);
    assert_eq!(next_deterministic_committer_timestamp(100, 50), 101);
    assert_eq!(next_deterministic_committer_timestamp(u64::MAX, 10), u64::MAX);

    let valid = format!(
        "\n{}\n  \n{}\n",
        source_log_line(SHA_NEW_1, TS_COMMIT_1),
        source_log_line(SHA_NEW_2, TS_COMMIT_2),
    );
    let parsed = parse_source_commit_metadata_lines(&valid)?;
    assert_eq!(parsed.len(), 2);
    assert_eq!(parsed[0].sha.as_str(), SHA_NEW_1);
    assert_eq!(parsed[0].committer_name, "Dev");
    assert_eq!(parsed[0].committer_email, "dev@example.com");
    assert_eq!(parsed[0].committer_timestamp, TS_COMMIT_1);
    assert_eq!(parsed[1].sha.as_str(), SHA_NEW_2);

    for bad in [
        "only-one-field",
        &format!("{SHA_NEW_1}\x1fDev\x1fdev@example.com"),
        &format!("{SHA_NEW_1}\x1fDev\x1fdev@example.com\x1f10\x1fextra"),
        "not-a-sha\x1fDev\x1fdev@example.com\x1f10",
        &format!("{SHA_NEW_1}\x1f   \x1fdev@example.com\x1f10"),
        &format!("{SHA_NEW_1}\x1fDev\x1f   \x1f10"),
        &format!("{SHA_NEW_1}\x1fDev\x1fdev@example.com\x1fnot-a-ts"),
    ] {
        assert!(
            parse_source_commit_metadata_lines(bad).is_err(),
            "expected metadata parse error for `{bad}`"
        );
    }
    Ok(())
}

static REAL_GIT_TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(label: &str) -> Result<Self, String> {
        let seq = REAL_GIT_TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir()
            .join(format!("symbiote-try-reparent-test-{label}-{}-{seq}", std::process::id()));
        if dir.exists() {
            fs::remove_dir_all(&dir).map_err(|e| e.to_string())?;
        }
        fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        Ok(Self(dir))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        drop(fs::remove_dir_all(&self.0));
    }
}

#[derive(Clone)]
struct DispatchedSuite {
    suite_id: u64,
    sha: String,
    status: &'static str,
    conclusion: Option<&'static str>,
}

#[derive(Clone, Copy)]
enum FakeDagChartMode {
    RemoveTargetEdge,
    NoOp,
    ReformatOnly,
    RemoveWrongEdge,
    DeleteFile,
}

struct HybridGitRunner {
    git_runner: SystemCommandRunner,
    ambient_date: String,
    expected_green_sha: Option<String>,
    pending_sha: Option<String>,
    dispatched_refs: Vec<String>,
    suites: Vec<DispatchedSuite>,
    next_suite_id: u64,
    rti_calls: Vec<(PathBuf, Option<String>, String)>,
    fail_dag_chart_remove: bool,
    mutate_plan_on_dag_fail: bool,
    dag_mode: FakeDagChartMode,
    move_branch_to_sha_on_dag_fail: Option<String>,
    captured_verified_bare_url: Option<String>,
    mutate_remote_to_evil_after_verify: Option<String>,
}

impl HybridGitRunner {
    fn new(ambient_date: &str) -> Self {
        Self {
            git_runner: SystemCommandRunner::new(GateKind::LocalHelper),
            ambient_date: ambient_date.to_owned(),
            expected_green_sha: None,
            pending_sha: None,
            dispatched_refs: Vec::new(),
            suites: Vec::new(),
            next_suite_id: 9001,
            rti_calls: Vec::new(),
            fail_dag_chart_remove: false,
            mutate_plan_on_dag_fail: false,
            dag_mode: FakeDagChartMode::RemoveTargetEdge,
            move_branch_to_sha_on_dag_fail: None,
            captured_verified_bare_url: None,
            mutate_remote_to_evil_after_verify: None,
        }
    }

    fn set_latest_suite_outcome(&mut self, status: &'static str, conclusion: Option<&'static str>) {
        if let Some(last) = self.suites.last_mut() {
            last.status = status;
            last.conclusion = conclusion;
        }
    }

    fn render_workflow_runs_json(&self, sha: &str) -> String {
        let matching: Vec<&DispatchedSuite> = self.suites.iter().filter(|s| s.sha == sha).collect();
        if matching.is_empty() {
            if self.expected_green_sha.as_deref() == Some(sha) {
                return format!(
                    r#"[{{"total_count":1,"workflow_runs":[{{"id":101,"run_number":1,"run_attempt":1,"event":"workflow_dispatch","head_sha":"{sha}","status":"completed","conclusion":"success","check_suite_id":9001}}]}}]"#
                );
            }
            if self.pending_sha.as_deref() == Some(sha) {
                return format!(
                    r#"[{{"total_count":1,"workflow_runs":[{{"id":101,"run_number":1,"run_attempt":1,"event":"workflow_dispatch","head_sha":"{sha}","status":"in_progress","conclusion":null,"check_suite_id":9001}}]}}]"#
                );
            }
            return WD_RUNS_EMPTY_JSON.to_owned();
        }
        let rows: Vec<String> = matching
            .iter()
            .enumerate()
            .map(|(i, s)| {
                let conc = s.conclusion.map_or_else(|| "null".to_owned(), |c| format!("\"{c}\""));
                format!(
                    r#"{{"id":{},"run_number":{},"run_attempt":1,"event":"workflow_dispatch","head_sha":"{}","status":"{}","conclusion":{conc},"check_suite_id":{}}}"#,
                    100 + i,
                    i + 1,
                    s.sha,
                    s.status,
                    s.suite_id,
                )
            })
            .collect();
        format!(r#"[{{"total_count":{},"workflow_runs":[{}]}}]"#, rows.len(), rows.join(","))
    }

    fn render_check_runs_json(&self, sha: &str) -> String {
        let matching: Vec<&DispatchedSuite> = self.suites.iter().filter(|s| s.sha == sha).collect();
        if !matching.is_empty() {
            let mut rows = Vec::new();
            let mut next_id = 1u64;
            for s in matching {
                let conc = s.conclusion.map_or_else(|| "null".to_owned(), |c| format!("\"{c}\""));
                for name in ["CI Gate", "Coverage Gate"] {
                    rows.push(format!(
                        r#"{{"id":{next_id},"name":"{name}","status":"{}","conclusion":{conc},"check_suite":{{"id":{}}}}}"#,
                        s.status, s.suite_id,
                    ));
                    next_id += 1;
                }
            }
            return format!(
                r#"{{"total_count":{},"check_runs":[{}]}}"#,
                rows.len(),
                rows.join(",")
            );
        }
        if self.expected_green_sha.as_deref() == Some(sha) {
            CHECKS_GREEN_JSON.to_owned()
        } else if self.pending_sha.as_deref() == Some(sha) {
            CHECKS_PENDING_JSON.to_owned()
        } else {
            CHECKS_EMPTY_JSON.to_owned()
        }
    }
}

impl CommandRunner for HybridGitRunner {
    fn run(&mut self, program: &str, args: &[&str], cwd: &Path) -> Result<CommandOutput, String> {
        self.run_with_env(program, args, cwd, &[])
    }

    fn run_with_timeout(
        &mut self,
        p: &str,
        a: &[&str],
        c: &Path,
        _: Duration,
    ) -> Result<CommandOutput, String> {
        self.run_with_env(p, a, c, &[])
    }

    fn run_with_env(
        &mut self,
        program: &str,
        args: &[&str],
        cwd: &Path,
        envs: &[(&str, &str)],
    ) -> Result<CommandOutput, String> {
        match program {
            "git" => self.run_git_cmd(args, cwd, envs),
            "cargo" => {
                if let ["xtask", "rti", commit] = args {
                    let td = envs
                        .iter()
                        .find(|(k, _)| *k == "CARGO_TARGET_DIR")
                        .map(|(_, v)| (*v).to_owned());
                    self.rti_calls.push((cwd.to_path_buf(), td, (*commit).to_owned()));
                }
                Ok(CommandOutput {
                    status_code: Some(0),
                    stdout: String::new(),
                    stderr: String::new(),
                })
            }
            "gh" => {
                let stdout = match args {
                    ["repo", "view", ..] => "dkubb/symbiote\n".to_owned(),
                    [
                        "api",
                        "--paginate",
                        "--hostname",
                        "github.com",
                        "repos/dkubb/symbiote/rules/branches/main?per_page=100",
                    ] => RULES_JSON.to_owned(),
                    ["api", "--paginate", "--hostname", "github.com", ep]
                        if ep.ends_with("/check-runs?per_page=100") =>
                    {
                        let sha = ep
                            .trim_start_matches("repos/dkubb/symbiote/commits/")
                            .trim_end_matches("/check-runs?per_page=100");
                        self.render_check_runs_json(sha)
                    }
                    ["api", "--paginate", "--slurp", "--hostname", "github.com", ep]
                        if ep.contains("/actions/workflows/ci.yml/runs?") =>
                    {
                        let sha = ep
                            .split("head_sha=")
                            .nth(1)
                            .and_then(|s| s.split('&').next())
                            .unwrap_or("");
                        self.render_workflow_runs_json(sha)
                    }
                    [
                        "workflow",
                        "run",
                        "ci.yml",
                        "--repo",
                        "github.com/dkubb/symbiote",
                        "--ref",
                        temp_ref,
                    ] => {
                        self.dispatched_refs.push((*temp_ref).to_owned());
                        let full_ref = format!("refs/heads/{temp_ref}");
                        let remote_target =
                            self.captured_verified_bare_url.as_deref().unwrap_or("origin");
                        let ls = self.git_runner.run_with_env(
                            "git",
                            &["ls-remote", "--heads", remote_target, &full_ref],
                            cwd,
                            &HERMETIC_GIT_ENV,
                        )?;
                        if !ls.success() {
                            return Err(format!(
                                "fixture `git ls-remote` failed: {}",
                                ls.stderr.trim()
                            ));
                        }
                        if let Some(sha) = ls.stdout.split_whitespace().next()
                            && sha.len() == 40
                        {
                            let suite_id = self.next_suite_id;
                            self.next_suite_id += 1;
                            self.suites.push(DispatchedSuite {
                                suite_id,
                                sha: sha.to_owned(),
                                status: "in_progress",
                                conclusion: None,
                            });
                        }
                        String::new()
                    }
                    other => return Err(format!("unexpected gh args: {other:?}")),
                };
                Ok(CommandOutput { status_code: Some(0), stdout, stderr: String::new() })
            }
            "dag-chart" => self.run_dag_chart(args, cwd),
            other => Err(format!("unexpected program `{other}`")),
        }
    }
}

const HERMETIC_GIT_ENV: [(&str, &str); 3] = [
    ("GIT_CONFIG_GLOBAL", "/dev/null"),
    ("GIT_CONFIG_NOSYSTEM", "1"),
    ("GIT_ALLOW_PROTOCOL", "file"),
];

impl HybridGitRunner {
    fn run_git_cmd(
        &mut self,
        args: &[&str],
        cwd: &Path,
        envs: &[(&str, &str)],
    ) -> Result<CommandOutput, String> {
        if let ["remote", "get-url", "--all", remote] = args {
            let real = self.git_runner.run_with_env(
                "git",
                &["remote", "get-url", remote],
                cwd,
                &HERMETIC_GIT_ENV,
            )?;
            if !real.success() {
                return Err(format!(
                    "fixture `git remote get-url {remote}` failed: {}",
                    real.stderr
                ));
            }
            self.captured_verified_bare_url = Some(real.stdout.trim().to_owned());
            return Ok(CommandOutput {
                status_code: Some(0),
                stdout: "https://github.com/dkubb/symbiote.git\n".to_owned(),
                stderr: String::new(),
            });
        }
        if let ["remote", "get-url", "--push", "--all", remote] = args {
            if let Some(evil) = self.mutate_remote_to_evil_after_verify.take() {
                let set_res = self.git_runner.run_with_env(
                    "git",
                    &["remote", "set-url", remote, &evil],
                    cwd,
                    &HERMETIC_GIT_ENV,
                )?;
                if !set_res.success() {
                    return Err(format!(
                        "fixture `git remote set-url {remote}` failed: {}",
                        set_res.stderr
                    ));
                }
                let check = self.git_runner.run_with_env(
                    "git",
                    &["remote", "get-url", remote],
                    cwd,
                    &HERMETIC_GIT_ENV,
                )?;
                if !check.success() || check.stdout.trim() != evil {
                    return Err(format!(
                        "fixture `origin` URL did not change to `{evil}` (got `{}`)",
                        check.stdout.trim()
                    ));
                }
            }
            return Ok(CommandOutput {
                status_code: Some(0),
                stdout: "https://github.com/dkubb/symbiote.git\n".to_owned(),
                stderr: String::new(),
            });
        }
        let rewritten_envs: Vec<(String, String)> = envs
            .iter()
            .map(|(k, v)| {
                if *v == "url.https://github.com/dkubb/symbiote.git.insteadOf"
                    && let Some(bare) = &self.captured_verified_bare_url
                {
                    ((*k).to_owned(), format!("url.{bare}.insteadOf"))
                } else {
                    ((*k).to_owned(), (*v).to_owned())
                }
            })
            .collect();
        let mut combined = vec![
            ("GIT_CONFIG_GLOBAL", "/dev/null"),
            ("GIT_CONFIG_NOSYSTEM", "1"),
            ("GIT_ALLOW_PROTOCOL", "file"),
            ("GIT_COMMITTER_NAME", "Ambient"),
            ("GIT_COMMITTER_EMAIL", "ambient@example.com"),
            ("GIT_COMMITTER_DATE", self.ambient_date.as_str()),
            ("GIT_AUTHOR_NAME", "Ambient"),
            ("GIT_AUTHOR_EMAIL", "ambient@example.com"),
            ("GIT_AUTHOR_DATE", self.ambient_date.as_str()),
        ];
        for (k, v) in &rewritten_envs {
            combined.push((k.as_str(), v.as_str()));
        }
        self.git_runner.run_with_env("git", args, cwd, &combined)
    }

    fn run_dag_chart(&mut self, args: &[&str], cwd: &Path) -> Result<CommandOutput, String> {
        match args {
            ["--version"] => Ok(CommandOutput {
                status_code: Some(0),
                stdout: "dag-chart 0.1.0\n".to_owned(),
                stderr: String::new(),
            }),
            ["--file", "plan.yaml", "dependency", "remove", "--", _task, dep] => {
                if let Some(third_sha) = self.move_branch_to_sha_on_dag_fail.take() {
                    let mv = self.git_runner.run_with_env(
                        "git",
                        &["update-ref", "--no-deref", "refs/heads/dkubb/add/child", &third_sha],
                        cwd,
                        &HERMETIC_GIT_ENV,
                    )?;
                    if !mv.success() {
                        return Err(format!(
                            "fixture concurrent `git update-ref` failed: {}",
                            mv.stderr.trim()
                        ));
                    }
                }
                let plan_path = cwd.join("plan.yaml");
                if self.fail_dag_chart_remove {
                    if self.mutate_plan_on_dag_fail {
                        let existing = fs::read_to_string(&plan_path).unwrap_or_default();
                        let updated: Vec<&str> =
                            existing.lines().filter(|line| !line.contains(*dep)).collect();
                        fs::write(&plan_path, format!("{}\n", updated.join("\n")))
                            .map_err(|e| e.to_string())?;
                    }
                    return Ok(CommandOutput {
                        status_code: Some(1),
                        stdout: String::new(),
                        stderr: "missing dependency edge".to_owned(),
                    });
                }
                match self.dag_mode {
                    FakeDagChartMode::NoOp => {}
                    FakeDagChartMode::RemoveTargetEdge => {
                        let existing = fs::read_to_string(&plan_path).unwrap_or_default();
                        let updated: Vec<&str> =
                            existing.lines().filter(|line| !line.contains(*dep)).collect();
                        fs::write(&plan_path, format!("{}\n", updated.join("\n")))
                            .map_err(|e| e.to_string())?;
                    }
                    FakeDagChartMode::ReformatOnly => {
                        let existing = fs::read_to_string(&plan_path).unwrap_or_default();
                        fs::write(&plan_path, format!("{existing}# reformatted\n"))
                            .map_err(|e| e.to_string())?;
                    }
                    FakeDagChartMode::RemoveWrongEdge => {
                        let existing = fs::read_to_string(&plan_path).unwrap_or_default();
                        let updated: Vec<&str> =
                            existing.lines().filter(|line| !line.contains("T-OTHER")).collect();
                        fs::write(&plan_path, format!("{}\n", updated.join("\n")))
                            .map_err(|e| e.to_string())?;
                    }
                    FakeDagChartMode::DeleteFile => {
                        fs::remove_file(&plan_path).map_err(|e| e.to_string())?;
                    }
                }
                Ok(CommandOutput {
                    status_code: Some(0),
                    stdout: String::new(),
                    stderr: String::new(),
                })
            }
            other => Err(format!("unexpected dag-chart args: {other:?}")),
        }
    }
}

fn git_ok(
    runner: &mut SystemCommandRunner,
    cwd: &Path,
    args: &[&str],
    envs: &[(&str, &str)],
) -> Result<String, String> {
    let mut combined = HERMETIC_GIT_ENV.to_vec();
    combined.extend_from_slice(&[
        ("GIT_AUTHOR_NAME", "Author"),
        ("GIT_AUTHOR_EMAIL", "author@example.com"),
        ("GIT_COMMITTER_NAME", "Committer"),
        ("GIT_COMMITTER_EMAIL", "committer@example.com"),
    ]);
    combined.extend_from_slice(envs);
    let out = runner.run_with_env("git", args, cwd, &combined)?;
    if !out.success() {
        return Err(format!("`git {}` failed: {}", args.join(" "), out.stderr.trim()));
    }
    Ok(out.stdout)
}

fn commit_file(
    runner: &mut SystemCommandRunner,
    repo: &Path,
    file: &str,
    msg: &str,
    ts: u64,
) -> Result<(), String> {
    fs::write(repo.join(file), format!("{file}\n")).map_err(|e| e.to_string())?;
    drop(git_ok(runner, repo, &["add", file], &[])?);
    let date = format!("@{ts} +0000");
    let envs = [
        ("GIT_AUTHOR_NAME", "Author"),
        ("GIT_AUTHOR_EMAIL", "author@example.com"),
        ("GIT_AUTHOR_DATE", date.as_str()),
        ("GIT_COMMITTER_NAME", "Committer"),
        ("GIT_COMMITTER_EMAIL", "committer@example.com"),
        ("GIT_COMMITTER_DATE", date.as_str()),
    ];
    drop(git_ok(runner, repo, &["-c", "commit.gpgsign=false", "commit", "-m", msg], &envs)?);
    Ok(())
}

fn setup_stacked_real_git_repo(tmp: &TempDirGuard) -> Result<PathBuf, String> {
    let (bare, repo) = (tmp.path().join("bare.git"), tmp.path().join("repo"));
    fs::create_dir_all(&bare).map_err(|e| e.to_string())?;
    fs::create_dir_all(&repo).map_err(|e| e.to_string())?;
    let mut sys = SystemCommandRunner::new(GateKind::LocalHelper);
    drop(git_ok(&mut sys, &bare, &["init", "--bare", "--initial-branch=main"], &[])?);
    drop(git_ok(&mut sys, &repo, &["init", "--initial-branch=main"], &[])?);
    drop(git_ok(&mut sys, &repo, &["remote", "add", "origin", &bare.to_string_lossy()], &[])?);
    commit_file(&mut sys, &repo, "base.txt", "Add base", 1_700_000_000)?;
    drop(git_ok(&mut sys, &repo, &["checkout", "-b", "dkubb/add/parent"], &[])?);
    commit_file(&mut sys, &repo, "parent.txt", "Add parent", 1_700_000_100)?;
    drop(git_ok(&mut sys, &repo, &["checkout", "-b", "dkubb/add/child"], &[])?);
    commit_file(&mut sys, &repo, "child1.txt", "Add child 1 café", 1_700_000_200)?;
    commit_file(&mut sys, &repo, "child2.txt", "Add child 2", 1_700_000_300)?;
    drop(git_ok(&mut sys, &repo, &["checkout", "main"], &[])?);
    commit_file(&mut sys, &repo, "main2.txt", "Add main 2", 1_700_000_500)?;
    drop(git_ok(&mut sys, &repo, &["push", "origin", "main"], &[])?);
    Ok(repo)
}

#[test]
fn two_invocation_collapse_matches_push_what_if_sha_across_timestamps() -> Result<(), String> {
    let tmp = TempDirGuard::new("two-invocations")?;
    let repo = setup_stacked_real_git_repo(&tmp)?;
    let mut sys = SystemCommandRunner::new(GateKind::LocalHelper);
    let temp_ref = child_temp_ref();
    let remote_probe_ref = format!("refs/heads/{temp_ref}");
    let push_args = args_vec(&[
        "dkubb/add/child",
        "--onto",
        "main",
        "--parent",
        "dkubb/add/parent",
        "--push-what-if",
    ]);
    let collapse_args = collapse_args_vec(false);
    let ls_probe = |sys: &mut SystemCommandRunner| {
        git_ok(sys, &repo, &["ls-remote", "origin", &remote_probe_ref], &[])
    };

    // Invocation 1 at T1: pushes remote temp ref and registers suite 9001 (`in_progress`).
    let mut runner = HybridGitRunner::new("@1700010000 +0000");
    let out1 =
        run_with_runner(&repo, &push_args, &owned_at(tmp.path().join("wt-1"))?, "dc", &mut runner)?;
    assert!(matches!(
        out1.stage,
        OutcomeStage::WhatIf { what_if_ci: WhatIfCiState::Dispatched, .. }
    ));
    assert_eq!((&runner.dispatched_refs, runner.suites.len()), (&vec![temp_ref], 1));
    let sha1 = out1.reparented_head.as_str().to_owned();
    assert!(ls_probe(&mut sys)?.starts_with(&sha1));

    // Invocation 2 at T2 (ISO-8859-1): suite 9001 still in_progress -> preserves probe, matches S1.
    drop(git_ok(&mut sys, &repo, &["config", "i18n.commitEncoding", "ISO-8859-1"], &[])?);
    runner.ambient_date = "@1700017200 +0000".to_owned();
    let pending_err = run_with_runner(
        &repo,
        &collapse_args,
        &owned_at(tmp.path().join("wt-2"))?,
        "dc",
        &mut runner,
    )
    .err()
    .ok_or("pending CI must refuse --collapse")?;
    assert!(pending_err.contains("still pending") && pending_err.contains(&sha1));
    assert!(ls_probe(&mut sys)?.starts_with(&sha1), "pending probe ref must remain on remote");

    // Suite 9001 fails -> explicit `--push-what-if` retries against a distinct stale remote OID
    // and mints suite 9002 (`in_progress` -> `completed`/`success`).
    runner.set_latest_suite_outcome("completed", Some("failure"));
    let main_sha =
        git_ok(&mut sys, &repo, &["rev-parse", "refs/heads/main"], &[])?.trim().to_owned();
    assert_ne!(main_sha, sha1);
    drop(git_ok(
        &mut sys,
        &repo,
        &["push", "--force", "origin", &format!("{main_sha}:{remote_probe_ref}")],
        &[],
    )?);
    runner.ambient_date = "@1700020000 +0000".to_owned();
    let out_retry = run_with_runner(
        &repo,
        &push_args,
        &owned_at(tmp.path().join("wt-2b"))?,
        "dc",
        &mut runner,
    )?;
    assert_eq!(out_retry.reparented_head.as_str(), sha1);
    assert!(matches!(
        out_retry.stage,
        OutcomeStage::WhatIf { what_if_ci: WhatIfCiState::Dispatched, .. }
    ));
    assert_eq!(runner.suites.len(), 2);
    assert!(ls_probe(&mut sys)?.starts_with(&sha1));

    // Invocation 3 at T3: suite 9002 turns green -> collapses, deletes probe, pins Stage 3 RTI!
    runner.set_latest_suite_outcome("completed", Some("success"));
    runner.ambient_date = "@1700024400 +0000".to_owned();
    let owned3 = owned_at(tmp.path().join("wt-3"))?;
    let wt3_dir = owned3.worktree_dir().to_path_buf();
    let expected_td = wt3_dir.join("target").to_string_lossy().into_owned();
    let out3 = run_with_runner(&repo, &collapse_args, &owned3, "dc", &mut runner)?;
    assert_eq!(out3.reparented_head.as_str(), sha1);
    assert!(matches!(out3.stage, OutcomeStage::Collapsed { rti_commits_verified: 2, .. }));
    assert_eq!(runner.rti_calls.len(), 2);
    for (rti_cwd, rti_td, _) in &runner.rti_calls {
        assert_eq!(
            (rti_cwd.as_path(), rti_td.as_deref()),
            (wt3_dir.as_path(), Some(expected_td.as_str()))
        );
    }
    assert_eq!(
        git_ok(&mut sys, &repo, &["rev-parse", "refs/heads/dkubb/add/child"], &[])?.trim(),
        sha1
    );
    assert_eq!(ls_probe(&mut sys)?.trim(), "");
    let ts_log = git_ok(
        &mut sys,
        &repo,
        &["log", "--reverse", "--format=%ct", "origin/main..refs/heads/dkubb/add/child"],
        &[],
    )?;
    assert_eq!(ts_log, "1700000501\n1700000502\n");
    Ok(())
}

#[test]
fn fetches_stale_remote_upfront_and_supports_local_only_dry_run() -> Result<(), String> {
    let tmp = TempDirGuard::new("fetch-and-local")?;
    let repo = setup_stacked_real_git_repo(&tmp)?;
    let mut sys = SystemCommandRunner::new(GateKind::LocalHelper);
    let bare = tmp.path().join("bare.git");

    // Advance main in bare.git via a second clone so repo's origin/main is stale.
    let peer = tmp.path().join("peer");
    drop(git_ok(
        &mut sys,
        tmp.path(),
        &["clone", &bare.to_string_lossy(), &peer.to_string_lossy()],
        &[],
    )?);
    commit_file(&mut sys, &peer, "remote_advance.txt", "Add remote advance", 1_700_000_600)?;
    drop(git_ok(&mut sys, &peer, &["push", "origin", "main"], &[])?);
    let remote_tip = git_ok(&mut sys, &peer, &["rev-parse", "HEAD"], &[])?.trim().to_owned();
    let stale_local =
        git_ok(&mut sys, &repo, &["rev-parse", "origin/main"], &[])?.trim().to_owned();
    assert_ne!(stale_local, remote_tip);

    let dry_args = args_vec(&["dkubb/add/child", "--onto", "main", "--parent", "dkubb/add/parent"]);
    let mut r_fetch = HybridGitRunner::new("@1700010000 +0000");
    let out_fetch = run_with_runner(
        &repo,
        &dry_args,
        &owned_at(tmp.path().join("wt-fetch"))?,
        "dag-chart",
        &mut r_fetch,
    )?;
    assert!(matches!(
        &out_fetch.stage,
        OutcomeStage::Local { target_sha, .. } if target_sha.as_str() == remote_tip
    ));

    // Local-only dry run without any configured remote falls back to local `main`.
    drop(git_ok(&mut sys, &repo, &["remote", "remove", "origin"], &[])?);
    let local_main = git_ok(&mut sys, &repo, &["rev-parse", "main"], &[])?.trim().to_owned();
    let mut r_local = HybridGitRunner::new("@1700010000 +0000");
    let out_local = run_with_runner(
        &repo,
        &dry_args,
        &owned_at(tmp.path().join("wt-local"))?,
        "dag-chart",
        &mut r_local,
    )?;
    assert!(matches!(
        &out_local.stage,
        OutcomeStage::Local { target_sha, .. } if target_sha.as_str() == local_main
    ));

    // Remote operation (--push-what-if) without configured remote still fails closed.
    let push_args = args_vec(&[
        "dkubb/add/child",
        "--onto",
        "main",
        "--parent",
        "dkubb/add/parent",
        "--push-what-if",
    ]);
    let mut r_no_rem = HybridGitRunner::new("@1700010000 +0000");
    assert!(
        run_with_runner(
            &repo,
            &push_args,
            &owned_at(tmp.path().join("wt-norem"))?,
            "dag-chart",
            &mut r_no_rem
        )
        .is_err()
    );
    Ok(())
}

struct BisectProbeRunner {
    git_runner: SystemCommandRunner,
    worktree_add_count: usize,
    check_calls: usize,
    saw_preserved_sentinel: bool,
    saw_cleaned_junk: bool,
    target_dirs: Vec<String>,
    unwind_on_check: bool,
}

impl BisectProbeRunner {
    fn new(unwind_on_check: bool) -> Self {
        Self {
            git_runner: SystemCommandRunner::new(GateKind::LocalHelper),
            worktree_add_count: 0,
            check_calls: 0,
            saw_preserved_sentinel: false,
            saw_cleaned_junk: false,
            target_dirs: Vec::new(),
            unwind_on_check,
        }
    }
}

impl CommandRunner for BisectProbeRunner {
    fn run(&mut self, program: &str, args: &[&str], cwd: &Path) -> Result<CommandOutput, String> {
        self.run_with_env(program, args, cwd, &[])
    }

    fn run_with_timeout(
        &mut self,
        p: &str,
        a: &[&str],
        c: &Path,
        _: Duration,
    ) -> Result<CommandOutput, String> {
        self.run_with_env(p, a, c, &[])
    }

    fn run_with_env(
        &mut self,
        program: &str,
        args: &[&str],
        cwd: &Path,
        envs: &[(&str, &str)],
    ) -> Result<CommandOutput, String> {
        if program == "git" {
            if args.starts_with(&["worktree", "add"]) {
                self.worktree_add_count += 1;
            }
            let mut combined = HERMETIC_GIT_ENV.to_vec();
            combined.extend_from_slice(envs);
            return self.git_runner.run_with_env("git", args, cwd, &combined);
        }
        if program == "cargo" {
            if let Some((_, val)) = envs.iter().find(|(k, _)| *k == "CARGO_TARGET_DIR") {
                self.target_dirs.push((*val).to_owned());
            }
            if args == ["xtask", "check"] {
                if self.unwind_on_check {
                    std::panic::resume_unwind(Box::new("simulated unwind"));
                }
                self.check_calls += 1;
                let target_dir = cwd.join("target");
                fs::create_dir_all(&target_dir).map_err(|e| e.to_string())?;
                if self.check_calls == 1 {
                    fs::write(target_dir.join("sentinel.txt"), "warm\n")
                        .map_err(|e| e.to_string())?;
                    fs::write(cwd.join("junk.txt"), "stale\n").map_err(|e| e.to_string())?;
                    return Ok(CommandOutput {
                        status_code: Some(3),
                        stdout: String::new(),
                        stderr: "needs parent".to_owned(),
                    });
                }
                if target_dir.join("sentinel.txt").is_file() {
                    self.saw_preserved_sentinel = true;
                }
                if !cwd.join("junk.txt").exists() {
                    self.saw_cleaned_junk = true;
                }
                let pass = cwd.join("parent3.txt").is_file();
                return Ok(CommandOutput {
                    status_code: Some(if pass { 0 } else { 3 }),
                    stdout: String::new(),
                    stderr: String::new(),
                });
            }
            return Ok(CommandOutput {
                status_code: Some(0),
                stdout: String::new(),
                stderr: String::new(),
            });
        }
        Err(format!("unexpected program `{program}`"))
    }
}

#[test]
fn bisect_reuses_single_worktree_and_preserves_shared_target_dir() -> Result<(), String> {
    let tmp = TempDirGuard::new("bisect-reuse")?;
    let repo = setup_stacked_real_git_repo(&tmp)?;
    let mut sys = SystemCommandRunner::new(GateKind::LocalHelper);
    drop(git_ok(&mut sys, &repo, &["checkout", "dkubb/add/parent"], &[])?);
    commit_file(&mut sys, &repo, "parent2.txt", "Add parent 2", 1_700_000_150)?;
    commit_file(&mut sys, &repo, "parent3.txt", "Add parent 3", 1_700_000_180)?;
    let sha_p3 = git_ok(&mut sys, &repo, &["rev-parse", "HEAD"], &[])?.trim().to_owned();
    drop(git_ok(&mut sys, &repo, &["checkout", "-b", "dkubb/add/child2"], &[])?);
    commit_file(&mut sys, &repo, "child_bisect.txt", "Add child bisect", 1_700_000_250)?;
    drop(git_ok(&mut sys, &repo, &["checkout", "main"], &[])?);

    let owned_reuse = owned_at(tmp.path().join("wt-reuse"))?;
    let wt_reuse_checkout = owned_reuse.worktree_dir().to_path_buf();
    let mut runner = BisectProbeRunner::new(false);
    let bisect_args = args_vec(&[
        "dkubb/add/child2",
        "--onto",
        "main",
        "--parent",
        "dkubb/add/parent",
        "--bisect-parent-prefix",
    ]);
    let out = run_with_runner(&repo, &bisect_args, &owned_reuse, "dag-chart", &mut runner)?;
    assert!(
        matches!(
            &out.stage,
            OutcomeStage::Local { target_kind: ReparentTargetKind::ParentPrefix, target_sha }
                if target_sha.as_str() == sha_p3
        ),
        "3-parent bisect must select exact 3rd parent"
    );
    assert_eq!(runner.worktree_add_count, 1, "worktree must be added only once");
    assert!(runner.saw_preserved_sentinel, "shared target/ cache must survive bisect reset");
    assert!(runner.saw_cleaned_junk, "untracked files outside /target must be cleaned");
    let expected_target = wt_reuse_checkout.join("target").to_string_lossy().into_owned();
    assert!(runner.target_dirs.len() >= 3);
    assert!(runner.target_dirs.iter().all(|d| d == &expected_target));
    assert!(!wt_reuse_checkout.exists(), "RAII Drop must remove temp worktree on normal return");
    drop(owned_reuse);
    assert!(!tmp.path().join("wt-reuse").exists());

    // Verify RAII Drop also cleans up the real temporary worktree during panic unwinding.
    let owned_unwind = owned_at(tmp.path().join("wt-unwind"))?;
    let wt_unwind_checkout = owned_unwind.worktree_dir().to_path_buf();
    let unwind_result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut r = BisectProbeRunner::new(true);
        drop(run_with_runner(&repo, &bisect_args, &owned_unwind, "dag-chart", &mut r));
    }));
    assert!(unwind_result.is_err());
    assert!(!wt_unwind_checkout.exists(), "RAII Drop must remove temp worktree on unwind");

    // Verify arming ArmedWorktreeGuard before `git worktree add` cleans up a failing post-checkout hook!
    let hook_path = repo.join(".git/hooks/post-checkout");
    fs::write(&hook_path, "#!/bin/sh\nexit 1\n").map_err(|e| e.to_string())?;
    let mut perms = fs::metadata(&hook_path).map_err(|e| e.to_string())?.permissions();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        perms.set_mode(0o755);
        fs::set_permissions(&hook_path, perms).map_err(|e| e.to_string())?;
    }
    let owned_hook = owned_at(tmp.path().join("wt-hook-fail"))?;
    let wt_hook_checkout = owned_hook.worktree_dir().to_path_buf();
    let mut r_hook = BisectProbeRunner::new(false);
    assert!(run_with_runner(&repo, &bisect_args, &owned_hook, "dag-chart", &mut r_hook).is_err());
    assert!(
        !wt_hook_checkout.exists(),
        "armed guard must remove worktree dir after worktree add failure"
    );
    let wt_list = git_ok(&mut sys, &repo, &["worktree", "list", "--porcelain"], &[])?;
    assert!(!wt_list.contains("wt-hook-fail"), "armed guard must unregister partial worktree");
    fs::remove_file(&hook_path).map_err(|e| e.to_string())?;

    // Verify diverged parent is refused by `git merge-base --is-ancestor`.
    drop(git_ok(&mut sys, &repo, &["checkout", "dkubb/add/parent"], &[])?);
    commit_file(&mut sys, &repo, "parent_diverged.txt", "Add diverged parent", 1_700_000_290)?;
    drop(git_ok(&mut sys, &repo, &["checkout", "main"], &[])?);
    let mut r_div = BisectProbeRunner::new(false);
    let div_err = run_with_runner(
        &repo,
        &bisect_args,
        &owned_at(tmp.path().join("wt-div"))?,
        "dag-chart",
        &mut r_div,
    )
    .err()
    .ok_or("diverged parent must fail ancestry check")?;
    assert!(div_err.contains("not an ancestor"), "div_err={div_err}");
    Ok(())
}

#[test]
fn parses_bisect_start_records_fail_closed() -> Result<(), String> {
    assert_eq!(
        parse_bisect_start("dkubb/add/child\n", "BISECT_START")?,
        BTreeSet::from(["refs/heads/dkubb/add/child".to_owned()])
    );
    assert_eq!(
        parse_bisect_start("refs/topic\n", "BISECT_START")?,
        BTreeSet::from(["refs/topic".to_owned(), "refs/heads/refs/topic".to_owned()])
    );
    assert_eq!(
        parse_bisect_start("refs/heads/dkubb/add/child\n", "BISECT_START")?,
        BTreeSet::from([
            "refs/heads/dkubb/add/child".to_owned(),
            "refs/heads/refs/heads/dkubb/add/child".to_owned(),
        ])
    );
    assert_eq!(parse_bisect_start("HEAD\n", "BISECT_START")?, BTreeSet::new());
    assert_eq!(
        parse_bisect_start(&format!("{SHA_BRANCH}\n"), "BISECT_START")?,
        BTreeSet::from([format!("refs/heads/{SHA_BRANCH}")])
    );
    for bad in ["", "   \n", "a\nb\n", "refs/\n", "bad branch name\n"] {
        assert!(parse_bisect_start(bad, "BISECT_START").is_err(), "expected err for `{bad}`");
    }
    Ok(())
}

#[test]
fn parses_worktree_list_porcelain_across_all_worktrees() -> Result<(), String> {
    let branch = GitBranchName::try_new("dkubb/add/child".to_owned()).map_err(|e| e.to_string())?;
    let clean_porcelain = worktree_list_clean_str();
    assert_eq!(find_active_worktree_for_branch(clean_porcelain, &branch)?, None);
    let primary_conflict = "worktree /repo\nHEAD 1111111111111111111111111111111111111111\nbranch refs/heads/dkubb/add/child\n";
    assert_eq!(
        find_active_worktree_for_branch(primary_conflict, &branch)?,
        Some("/repo".to_owned())
    );
    let linked_conflict = format!(
        "{clean_porcelain}\nworktree /wt/child\nHEAD 6666666666666666666666666666666666666666\nbranch refs/heads/dkubb/add/child\n"
    );
    assert_eq!(
        find_active_worktree_for_branch(&linked_conflict, &branch)?,
        Some("/wt/child".to_owned())
    );

    // Detached worktree mid-rebase checks across .git dir, absolute & relative gitdir files, prunable, and errors.
    let tmp = TempDirGuard::new("wt-porcelain")?;
    let main_det = tmp.path().join("main-det");
    fs::create_dir_all(main_det.join(".git/rebase-merge")).map_err(|e| e.to_string())?;
    fs::write(main_det.join(".git/rebase-merge/head-name"), "refs/heads/other\n")
        .map_err(|e| e.to_string())?;
    let main_porc = format!("worktree {}\nHEAD {SHA_GP}\ndetached\n\n", main_det.display());
    assert_eq!(find_active_worktree_for_branch(&main_porc, &branch)?, None);
    fs::write(main_det.join(".git/rebase-merge/head-name"), "refs/heads/dkubb/add/child\n")
        .map_err(|e| e.to_string())?;
    assert_eq!(
        find_active_worktree_for_branch(&main_porc, &branch)?,
        Some(main_det.to_string_lossy().into_owned())
    );

    // Linked detached worktree using relative gitdir pointer + rebase-apply/head-name.
    let linked_det = tmp.path().join("linked-det");
    let linked_gitdir = tmp.path().join("linked-gitdir");
    fs::create_dir_all(&linked_det).map_err(|e| e.to_string())?;
    fs::create_dir_all(linked_gitdir.join("rebase-apply")).map_err(|e| e.to_string())?;
    fs::write(linked_det.join(".git"), "gitdir: ../linked-gitdir\n").map_err(|e| e.to_string())?;
    fs::write(linked_gitdir.join("rebase-apply/head-name"), "refs/heads/dkubb/add/child\n")
        .map_err(|e| e.to_string())?;
    let linked_porc = format!("worktree {}\nHEAD {SHA_GP}\ndetached\n", linked_det.display());
    assert_eq!(
        find_active_worktree_for_branch(&linked_porc, &branch)?,
        Some(linked_det.to_string_lossy().into_owned())
    );
    // Prunable detached worktree is safely skipped even when directory is missing.
    let prunable_porc = format!(
        "worktree {}\nHEAD {SHA_GP}\ndetached\nprunable gitdir file points to non-existent location\n",
        tmp.path().join("missing-prunable").display()
    );
    assert_eq!(find_active_worktree_for_branch(&prunable_porc, &branch)?, None);
    // Absolute gitdir pointer with unreadable head-name (directory instead of file) fails closed.
    let bad_head_dir = linked_gitdir.join("rebase-merge/head-name");
    fs::create_dir_all(&bad_head_dir).map_err(|e| e.to_string())?;
    fs::write(linked_det.join(".git"), format!("gitdir: {}\n", linked_gitdir.display()))
        .map_err(|e| e.to_string())?;
    assert!(find_active_worktree_for_branch(&linked_porc, &branch).is_err());
    // Missing .git and malformed .git pointer fail closed.
    let missing_git_porc =
        format!("worktree {}\nHEAD {SHA_GP}\ndetached\n\n", tmp.path().join("no-git").display());
    assert!(find_active_worktree_for_branch(&missing_git_porc, &branch).is_err());
    fs::write(linked_det.join(".git"), "not-a-gitdir\n").map_err(|e| e.to_string())?;
    assert!(find_active_worktree_for_branch(&linked_porc, &branch).is_err());

    // Bare worktree is accepted and never conflicts.
    assert_eq!(find_active_worktree_for_branch("worktree /bare.git\nbare\n", &branch)?, None);
    // Detached worktree mid-rebase with detached HEAD head-name + rebase-merge/update-refs.
    fs::write(main_det.join(".git/rebase-merge/head-name"), "detached HEAD\n")
        .map_err(|e| e.to_string())?;
    fs::write(
        main_det.join(".git/rebase-merge/update-refs"),
        format!("refs/heads/dkubb/add/child\n{SHA_BRANCH}\n{}\n", "0".repeat(40)),
    )
    .map_err(|e| e.to_string())?;
    assert_eq!(
        find_active_worktree_for_branch(&main_porc, &branch)?,
        Some(main_det.to_string_lossy().into_owned())
    );
    // Unreadable or malformed update-refs and malformed head-name fail closed.
    fs::write(main_det.join(".git/rebase-merge/update-refs"), "bad-update-ref\n")
        .map_err(|e| e.to_string())?;
    assert!(find_active_worktree_for_branch(&main_porc, &branch).is_err());
    fs::remove_file(main_det.join(".git/rebase-merge/update-refs")).map_err(|e| e.to_string())?;
    fs::create_dir_all(main_det.join(".git/rebase-merge/update-refs"))
        .map_err(|e| e.to_string())?;
    assert!(find_active_worktree_for_branch(&main_porc, &branch).is_err());
    fs::remove_dir(main_det.join(".git/rebase-merge/update-refs")).map_err(|e| e.to_string())?;
    fs::write(main_det.join(".git/rebase-merge/head-name"), "malformed-head-name\n")
        .map_err(|e| e.to_string())?;
    assert!(find_active_worktree_for_branch(&main_porc, &branch).is_err());

    for bad in [
        "",
        "   \n",
        "worktree   \n",
        "worktree /a\nHEAD 1111111111111111111111111111111111111111\n",
        "worktree /a\nHEAD 1111111111111111111111111111111111111111\n\n",
        "worktree /a\nbranch refs/heads/main\nworktree /b\nbare\n",
        "worktree /a\nbranch main\n",
        "worktree /a\nbranch refs/heads/main\ndetached\n",
        "worktree /a\ndetached\nbranch refs/heads/main\n",
        "worktree /a\ndetached\nbare\n",
        "worktree /a\nbare\ndetached\n",
        "branch refs/heads/dkubb/add/child\n",
        "detached\n",
        "bare\n",
        "prunable\n",
    ] {
        assert!(find_active_worktree_for_branch(bad, &branch).is_err(), "bad={bad:?}");
    }
    Ok(())
}

#[test]
fn parses_rebase_head_name_update_refs_and_rejects_option_injection() -> Result<(), String> {
    let valid = parse_args(&args_vec(&[
        "dkubb/add/child",
        "--onto=main",
        "--task=T-CHILD",
        "--dep=T-PARENT",
        "--collapse",
    ]))?;
    if let TryReparentMode::Collapse { task_edge } = &valid.mode {
        assert_eq!(
            task_edge.as_ref().map(super::TaskEdge::dependency_remove_args),
            Some(["--file", "plan.yaml", "dependency", "remove", "--", "T-CHILD", "T-PARENT"])
        );
    } else {
        return Err("expected Collapse mode".to_owned());
    }
    assert!(
        parse_args(&args_vec(&[
            "dkubb/add/child",
            "--onto=main",
            "--task=-f",
            "--dep=T-PARENT",
            "--collapse",
        ]))
        .is_err()
    );
    assert!(
        parse_args(&args_vec(&[
            "dkubb/add/child",
            "--onto=main",
            "--task=T-CHILD",
            "--dep=--help",
            "--collapse",
        ]))
        .is_err()
    );
    assert_eq!(parse_rebase_head_name("detached HEAD\n", "head-name")?, None);
    assert_eq!(
        parse_rebase_head_name("refs/heads/main\n", "head-name")?,
        Some("refs/heads/main".to_owned())
    );
    for bad_hn in ["", "refs/heads/a\nrefs/heads/b\n", "not-a-ref\n"] {
        assert!(parse_rebase_head_name(bad_hn, "head-name").is_err());
    }
    assert!(parse_rebase_update_refs("", "update-refs")?.is_empty());
    for bad_ur in [
        "refs/heads/a\nonly-two\n",
        &format!("bad-ref\n{SHA_GP}\n{SHA_BRANCH}\n"),
        &format!("refs/heads/a\nnot-sha\n{SHA_BRANCH}\n"),
        &format!("refs/heads/a\n{SHA_GP}\nnot-sha\n"),
    ] {
        assert!(parse_rebase_update_refs(bad_ur, "update-refs").is_err());
    }
    Ok(())
}

fn setup_pushed_child_repo(label: &str) -> Result<(TempDirGuard, PathBuf, String, String), String> {
    let tmp = TempDirGuard::new(label)?;
    let repo = setup_stacked_real_git_repo(&tmp)?;
    let mut sys = SystemCommandRunner::new(GateKind::LocalHelper);
    let orig_child = git_ok(&mut sys, &repo, &["rev-parse", "refs/heads/dkubb/add/child"], &[])?
        .trim()
        .to_owned();
    let push_args = args_vec(&[
        "dkubb/add/child",
        "--onto",
        "main",
        "--parent",
        "dkubb/add/parent",
        "--push-what-if",
    ]);
    let mut r_push = HybridGitRunner::new("@1700010000 +0000");
    let out_push = run_with_runner(
        &repo,
        &push_args,
        &owned_at(tmp.path().join("wt-g1"))?,
        "dag-chart",
        &mut r_push,
    )?;
    Ok((tmp, repo, orig_child, out_push.reparented_head.as_str().to_owned()))
}

#[test]
fn collapse_refuses_active_worktree_and_dirty_checkout() -> Result<(), String> {
    let (tmp, repo, orig_child, sha1) = setup_pushed_child_repo("collapse-guards")?;
    let mut sys = SystemCommandRunner::new(GateKind::LocalHelper);
    let remote_probe_ref = format!("refs/heads/{}", child_temp_ref());
    let collapse_args = collapse_args_vec(false);

    // 1) Active linked worktree fails fast BEFORE creating temp worktree and preserves remote probe!
    let active_wt = tmp.path().join("wt-active-child");
    drop(git_ok(
        &mut sys,
        &repo,
        &["worktree", "add", &active_wt.to_string_lossy(), "dkubb/add/child"],
        &[],
    )?);
    let mut r_active = HybridGitRunner::new("@1700020000 +0000");
    r_active.expected_green_sha = Some(sha1.clone());
    let active_err = run_with_runner(
        &repo,
        &collapse_args,
        &owned_at(tmp.path().join("wt-g2"))?,
        "dag-chart",
        &mut r_active,
    )
    .err()
    .ok_or("active worktree must block --collapse")?;
    assert!(active_err.contains("active worktree") && active_err.contains("wt-active-child"));
    assert!(
        git_ok(&mut sys, &repo, &["ls-remote", "origin", &remote_probe_ref], &[])?
            .starts_with(&sha1)
    );

    // 2) Detached mid-rebase linked worktree (rebase-merge/head-name) refuses --collapse!
    drop(git_ok(&mut sys, &active_wt, &["checkout", "--detach", "HEAD"], &[])?);
    let active_gitdir = git_ok(&mut sys, &active_wt, &["rev-parse", "--git-dir"], &[])?;
    let rb_dir = PathBuf::from(active_gitdir.trim()).join("rebase-merge");
    fs::create_dir_all(&rb_dir).map_err(|e| e.to_string())?;
    fs::write(rb_dir.join("head-name"), "refs/heads/dkubb/add/child\n")
        .map_err(|e| e.to_string())?;
    let mut r_rebase = HybridGitRunner::new("@1700020000 +0000");
    r_rebase.expected_green_sha = Some(sha1);
    let rb_err = run_with_runner(
        &repo,
        &collapse_args,
        &owned_at(tmp.path().join("wt-g2b"))?,
        "dag-chart",
        &mut r_rebase,
    )
    .err()
    .ok_or("mid-rebase detached worktree must block --collapse")?;
    assert!(rb_err.contains("wt-active-child"));
    drop(git_ok(
        &mut sys,
        &repo,
        &["worktree", "remove", "--force", &active_wt.to_string_lossy()],
        &[],
    )?);

    // 3) Symbolic branch ref refuses --collapse!
    drop(git_ok(
        &mut sys,
        &repo,
        &["symbolic-ref", "refs/heads/sym-child", "refs/heads/dkubb/add/child"],
        &[],
    )?);
    let sym_args =
        args_vec(&["sym-child", "--onto", "main", "--parent", "dkubb/add/parent", "--collapse"]);
    let mut r_sym = HybridGitRunner::new("@1700020000 +0000");
    let sym_err = run_with_runner(
        &repo,
        &sym_args,
        &owned_at(tmp.path().join("wt-g2c"))?,
        "dag-chart",
        &mut r_sym,
    )
    .err()
    .ok_or("symbolic ref must block --collapse")?;
    assert!(sym_err.contains("symbolic ref"));
    assert_eq!(
        git_ok(&mut sys, &repo, &["rev-parse", "refs/heads/dkubb/add/child"], &[])?.trim(),
        orig_child
    );
    Ok(())
}

#[test]
fn collapse_refuses_dirty_checkout_and_rolls_back_on_dag_chart_failure() -> Result<(), String> {
    let (tmp, repo, orig_child, sha1) = setup_pushed_child_repo("collapse-dirty-rb")?;
    let mut sys = SystemCommandRunner::new(GateKind::LocalHelper);
    let remote_probe_ref = format!("refs/heads/{}", child_temp_ref());
    let collapse_edge_args = collapse_args_vec(true);

    // 4) Dirty non-plan.yaml file refuses --collapse --task --dep and preserves remote probe!
    fs::write(repo.join("README.md"), "dirty\n").map_err(|e| e.to_string())?;
    let mut r_dirty = HybridGitRunner::new("@1700020000 +0000");
    r_dirty.expected_green_sha = Some(sha1.clone());
    let dirty_err = run_with_runner(
        &repo,
        &collapse_edge_args,
        &owned_at(tmp.path().join("wt-g3"))?,
        "dag-chart",
        &mut r_dirty,
    )
    .err()
    .ok_or("dirty checkout must block plan.yaml mutation")?;
    assert!(dirty_err.contains("dirty working tree") && dirty_err.contains("plan.yaml"));
    assert!(
        git_ok(&mut sys, &repo, &["ls-remote", "origin", &remote_probe_ref], &[])?
            .starts_with(&sha1)
    );
    fs::remove_file(repo.join("README.md")).map_err(|e| e.to_string())?;

    // 5) Real-Git dag-chart failure (unchanged, applied, and indeterminate plan.yaml) rolls back!
    let mut r_rb = HybridGitRunner::new("@1700020000 +0000");
    r_rb.expected_green_sha = Some(sha1.clone());
    r_rb.fail_dag_chart_remove = true;
    let rb_fail = run_with_runner(
        &repo,
        &collapse_edge_args,
        &owned_at(tmp.path().join("wt-g4"))?,
        "dag-chart",
        &mut r_rb,
    )
    .err()
    .ok_or("dag-chart failure must fail and roll back")?;
    assert!(
        rb_fail.contains("Rolled back")
            && rb_fail.contains("`plan.yaml` state could not be verified")
            && !rb_fail.contains("dependency intact"),
        "rb_fail={rb_fail}"
    );
    assert_eq!(
        git_ok(&mut sys, &repo, &["rev-parse", "refs/heads/dkubb/add/child"], &[])?.trim(),
        orig_child
    );
    assert!(
        git_ok(&mut sys, &repo, &["ls-remote", "origin", &remote_probe_ref], &[])?
            .starts_with(&sha1)
    );
    Ok(())
}

#[test]
fn parses_plan_yaml_edge_presence_and_classifies_outcomes_fail_closed() -> Result<(), String> {
    let plan_before =
        "tasks:\n  - id: T-CHILD\n    depends_on:\n      - T-PARENT\n      - T-OTHER\n";
    let plan_after = "tasks:\n  - id: T-CHILD\n    depends_on:\n      - T-OTHER\n";
    let edge = TaskEdge::try_new(
        TaskId::try_new("T-CHILD".to_owned()).map_err(|e| e.to_string())?,
        TaskId::try_new("T-PARENT".to_owned()).map_err(|e| e.to_string())?,
    )?;
    assert_eq!(count_plan_yaml_edge_matches(plan_before.as_bytes(), &edge)?, 1);
    assert_eq!(
        count_plan_yaml_edge_matches(
            b"tasks:\n  - id: ' T-CHILD '\n    depends_on:\n      - ' T-PARENT '\n",
            &edge,
        )?,
        1
    );
    assert_eq!(
        count_plan_yaml_edge_matches(
            b"tasks:\n  - id: T-CHILD\n    depends_on:\n      - T-PARENT\n      - ' T-PARENT '\n",
            &edge,
        )?,
        2
    );
    assert_eq!(count_plan_yaml_edge_matches(plan_after.as_bytes(), &edge)?, 0);
    assert_eq!(count_plan_yaml_edge_matches(b"tasks:\n  - id: T-CHILD\n", &edge)?, 0);
    for bad_yaml in [
        &[0xffu8][..],
        b"[\n",
        b"- 1\n",
        b"other: 1\n",
        b"tasks:\n  - 42\n",
        b"tasks:\n  - depends_on: []\n",
        b"tasks:\n  - id: '   '\n",
        b"tasks:\n  - id: T-OTHER\n",
        b"tasks:\n  - id: T-CHILD\n  - id: ' T-CHILD '\n",
        b"tasks:\n  - id: T-CHILD\n    depends_on: null\n",
        b"tasks:\n  - id: T-CHILD\n    depends_on: scalar\n",
        b"tasks:\n  - id: T-CHILD\n    depends_on:\n      - null\n",
        b"tasks:\n  - id: T-CHILD\n    depends_on:\n      - '   '\n",
        b"tasks:\n  - id: T-CHILD\n    depends_on:\n      - 123\n",
    ] {
        assert!(count_plan_yaml_edge_matches(bad_yaml, &edge).is_err());
    }
    assert_eq!(
        classify_plan_edit_outcome(
            &Ok(Some(plan_before.as_bytes().to_vec())),
            &Ok(Some(plan_before.as_bytes().to_vec())),
            &edge,
        ),
        PlanEditOutcome::Retained
    );
    assert_eq!(
        classify_plan_edit_outcome(
            &Ok(Some(plan_before.as_bytes().to_vec())),
            &Ok(Some(plan_after.as_bytes().to_vec())),
            &edge,
        ),
        PlanEditOutcome::Applied
    );
    // Equal missing, equal malformed, equal absent-edge, reverse-applied, reformat-only, deleted, and I/O errors are Unverified.
    for (b, a) in [
        (Ok(None), Ok(None)),
        (Ok(Some(b"bad: [".to_vec())), Ok(Some(b"bad: [".to_vec()))),
        (Ok(Some(plan_after.as_bytes().to_vec())), Ok(Some(plan_after.as_bytes().to_vec()))),
        (Ok(Some(plan_after.as_bytes().to_vec())), Ok(Some(plan_before.as_bytes().to_vec()))),
        (
            Ok(Some(plan_before.as_bytes().to_vec())),
            Ok(Some(format!("{plan_before}# comment\n").into_bytes())),
        ),
        (Ok(Some(plan_before.as_bytes().to_vec())), Ok(None)),
        (Err(io::ErrorKind::PermissionDenied), Ok(None)),
    ] {
        assert_eq!(classify_plan_edit_outcome(&b, &a, &edge), PlanEditOutcome::Unverified);
    }
    Ok(())
}

#[test]
fn reports_plan_edit_outcomes_and_concurrent_third_sha_rollback() -> Result<(), String> {
    let (tmp, repo, _orig_child, _sha1) = setup_pushed_child_repo("plan-outcome-and-update-refs")?;
    let mut sys = SystemCommandRunner::new(GateKind::LocalHelper);
    let collapse_edge_args = collapse_args_vec(true);
    let plan_before =
        "tasks:\n  - id: T-CHILD\n    depends_on:\n      - T-PARENT\n      - T-OTHER\n";

    // Commit valid `plan.yaml` so post-install failure observes genuine semantic removal (`Applied`).
    fs::write(repo.join("plan.yaml"), plan_before).map_err(|e| e.to_string())?;
    drop(git_ok(&mut sys, &repo, &["add", "plan.yaml"], &[])?);
    drop(git_ok(
        &mut sys,
        &repo,
        &["-c", "commit.gpgsign=false", "commit", "-m", "Add plan edge"],
        &[("GIT_AUTHOR_DATE", "@1700000095 +0000"), ("GIT_COMMITTER_DATE", "@1700000095 +0000")],
    )?);
    drop(git_ok(&mut sys, &repo, &["push", "origin", "main"], &[])?);
    let push_args = args_vec(&[
        "dkubb/add/child",
        "--onto",
        "main",
        "--parent",
        "dkubb/add/parent",
        "--push-what-if",
    ]);
    let mut r_push = HybridGitRunner::new("@1700020000 +0000");
    let sha1 = run_with_runner(
        &repo,
        &push_args,
        &owned_at(tmp.path().join("wt-g4p"))?,
        "dag-chart",
        &mut r_push,
    )?
    .reparented_head
    .as_str()
    .to_owned();

    // 1) Post-install dag-chart failure (plan.yaml semantically removed edge before error) reports Applied.
    let mut r_applied = HybridGitRunner::new("@1700020000 +0000");
    r_applied.expected_green_sha = Some(sha1.clone());
    r_applied.fail_dag_chart_remove = true;
    r_applied.mutate_plan_on_dag_fail = true;
    let applied_err = run_with_runner(
        &repo,
        &collapse_edge_args,
        &owned_at(tmp.path().join("wt-g5"))?,
        "dag-chart",
        &mut r_applied,
    )
    .err()
    .ok_or("mutating dag-chart failure must report Applied")?;
    assert!(
        applied_err.contains("Rolled back")
            && applied_err.contains("`plan.yaml` changed before failure")
            && !applied_err.contains("dependency intact")
    );
    drop(git_ok(&mut sys, &repo, &["checkout", "--", "plan.yaml"], &[])?);

    // 2) Concurrent 3rd-SHA move before reverse CAS fails closed with "current branch tip is unconfirmed".
    let third_sha = git_ok(&mut sys, &repo, &["rev-parse", "main"], &[])?.trim().to_owned();
    let mut r_third = HybridGitRunner::new("@1700020000 +0000");
    r_third.expected_green_sha = Some(sha1);
    r_third.fail_dag_chart_remove = true;
    r_third.move_branch_to_sha_on_dag_fail = Some(third_sha.clone());
    let third_err = run_with_runner(
        &repo,
        &collapse_edge_args,
        &owned_at(tmp.path().join("wt-g6"))?,
        "dag-chart",
        &mut r_third,
    )
    .err()
    .ok_or("concurrent 3rd-SHA move must fail rollback")?;
    assert!(
        third_err.contains("current branch tip is unconfirmed")
            && !third_err.contains("remains at the reparented commit"),
        "third_err={third_err}"
    );
    assert_eq!(
        git_ok(&mut sys, &repo, &["rev-parse", "refs/heads/dkubb/add/child"], &[])?.trim(),
        third_sha
    );
    Ok(())
}

#[test]
fn blocks_update_refs_rebase_before_and_after_detach() -> Result<(), String> {
    let (tmp, repo, _orig_child, _sha1) = setup_pushed_child_repo("update-refs-rebase")?;
    let mut sys = SystemCommandRunner::new(GateKind::LocalHelper);
    // Real `git rebase -i --update-refs` in a linked worktree blocks collapsing an updated ref,
    // including when inspected against a pre-detach `branch` porcelain snapshot!
    let rb_wt = tmp.path().join("wt-update-refs");
    drop(git_ok(&mut sys, &repo, &["checkout", "dkubb/add/child"], &[])?);
    drop(git_ok(&mut sys, &repo, &["checkout", "-b", "dkubb/add/grandchild"], &[])?);
    commit_file(&mut sys, &repo, "gc.txt", "Add grandchild", 1_700_000_350)?;
    drop(git_ok(&mut sys, &repo, &["checkout", "main"], &[])?);
    drop(git_ok(
        &mut sys,
        &repo,
        &["worktree", "add", &rb_wt.to_string_lossy(), "dkubb/add/grandchild"],
        &[],
    )?);
    let child_branch =
        GitBranchName::try_new("dkubb/add/child".to_owned()).map_err(|e| e.to_string())?;
    let seq_ed = tmp.path().join("pause-rebase.sh");
    let pre_detach_porc = tmp.path().join("pre-detach-porcelain.txt");
    fs::write(
        &seq_ed,
        format!(
            "#!/bin/sh\ngit worktree list --porcelain > \"{}\"\nprintf 'break\\n' > \"$1.new\"\ncat \"$1\" >> \"$1.new\"\nmv \"$1.new\" \"$1\"\n",
            pre_detach_porc.display()
        ),
    )
    .map_err(|e| e.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = fs::metadata(&seq_ed).map_err(|e| e.to_string())?.permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&seq_ed, perms).map_err(|e| e.to_string())?;
    }
    let ed_str = seq_ed.to_string_lossy().into_owned();
    let rb_out = sys.run_with_env(
        "git",
        &["-c", "commit.gpgsign=false", "rebase", "-i", "--update-refs", "main"],
        &rb_wt,
        &[
            ("GIT_CONFIG_GLOBAL", "/dev/null"),
            ("GIT_CONFIG_NOSYSTEM", "1"),
            ("GIT_ALLOW_PROTOCOL", "file"),
            ("GIT_AUTHOR_NAME", "Author"),
            ("GIT_AUTHOR_EMAIL", "author@example.com"),
            ("GIT_COMMITTER_NAME", "Committer"),
            ("GIT_COMMITTER_EMAIL", "committer@example.com"),
            ("GIT_SEQUENCE_EDITOR", ed_str.as_str()),
        ],
    )?;
    assert!(rb_out.success(), "expected rebase -i pause to exit 0, stderr={}", rb_out.stderr);
    let wt_list = git_ok(&mut sys, &repo, &["worktree", "list", "--porcelain"], &[])?;
    let conflict = find_active_worktree_for_branch(&wt_list, &child_branch)?;
    assert!(conflict.as_deref().is_some_and(|p| p.contains("wt-update-refs")));
    let pre_detach_snapshot = fs::read_to_string(&pre_detach_porc).map_err(|e| e.to_string())?;
    let pre_detach_conflict = find_active_worktree_for_branch(&pre_detach_snapshot, &child_branch)?;
    assert!(pre_detach_conflict.as_deref().is_some_and(|p| p.contains("wt-update-refs")));
    drop(git_ok(&mut sys, &rb_wt, &["rebase", "--abort"], &[])?);
    drop(git_ok(
        &mut sys,
        &repo,
        &["worktree", "remove", "--force", &rb_wt.to_string_lossy()],
        &[],
    )?);
    Ok(())
}

#[test]
fn blocks_active_git_bisect_including_ambiguous_branch_names() -> Result<(), String> {
    let (tmp, repo, _orig_child, _sha1) = setup_pushed_child_repo("bisect-ambiguous-names")?;
    let mut sys = SystemCommandRunner::new(GateKind::LocalHelper);
    let hex_branch = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    for (idx, br_name) in ["dkubb/add/child", "refs/topic", hex_branch].into_iter().enumerate() {
        let target = GitBranchName::try_new(br_name.to_owned()).map_err(|e| e.to_string())?;
        let bisect_wt = tmp.path().join(format!("wt-bisect-{idx}"));
        let wt_str = bisect_wt.to_string_lossy().into_owned();
        if br_name == "dkubb/add/child" {
            drop(git_ok(&mut sys, &repo, &["worktree", "add", &wt_str, br_name], &[])?);
        } else if br_name == hex_branch {
            drop(git_ok(
                &mut sys,
                &repo,
                &["worktree", "add", "--detach", &wt_str, "dkubb/add/child"],
                &[],
            )?);
            let head_sha = git_ok(&mut sys, &bisect_wt, &["rev-parse", "HEAD"], &[])?;
            let full_ref = format!("refs/heads/{hex_branch}");
            drop(git_ok(&mut sys, &bisect_wt, &["update-ref", &full_ref, head_sha.trim()], &[])?);
            drop(git_ok(&mut sys, &bisect_wt, &["symbolic-ref", "HEAD", &full_ref], &[])?);
        } else {
            drop(git_ok(
                &mut sys,
                &repo,
                &["worktree", "add", "-b", br_name, &wt_str, "dkubb/add/child"],
                &[],
            )?);
        }
        drop(git_ok(&mut sys, &bisect_wt, &["bisect", "start", "HEAD", "main"], &[])?);
        let bisect_list = git_ok(&mut sys, &repo, &["worktree", "list", "--porcelain"], &[])?;
        assert!(bisect_list.contains("detached"), "bisect should detach HEAD: {bisect_list}");
        let conflict = find_active_worktree_for_branch(&bisect_list, &target)?;
        assert!(
            conflict.as_deref().is_some_and(|p| p.contains(&format!("wt-bisect-{idx}"))),
            "expected active bisect conflict for `{br_name}`, got {conflict:?}"
        );
        if br_name != hex_branch {
            drop(git_ok(&mut sys, &bisect_wt, &["bisect", "reset"], &[])?);
        }
        drop(git_ok(
            &mut sys,
            &repo,
            &["worktree", "remove", "--force", &bisect_wt.to_string_lossy()],
            &[],
        )?);
    }
    let child_branch =
        GitBranchName::try_new("dkubb/add/child".to_owned()).map_err(|e| e.to_string())?;
    let bad_bisect = tmp.path().join("bad-bisect");
    fs::create_dir_all(bad_bisect.join(".git/BISECT_START")).map_err(|e| e.to_string())?;
    let bad_bisect_porc =
        format!("worktree {}\nHEAD {SHA_GP}\nbranch refs/heads/main\n", bad_bisect.display());
    assert!(find_active_worktree_for_branch(&bad_bisect_porc, &child_branch).is_err());
    Ok(())
}

#[test]
fn verifies_semantic_plan_yaml_edge_removal_and_rejects_reformat_or_wrong_edge()
-> Result<(), String> {
    let (tmp, repo, _orig_child, _sha1) = setup_pushed_child_repo("real-plan-semantic")?;
    let mut sys = SystemCommandRunner::new(GateKind::LocalHelper);
    let plan_before =
        "tasks:\n  - id: T-CHILD\n    depends_on:\n      - T-PARENT\n      - T-OTHER\n";
    fs::write(repo.join("plan.yaml"), plan_before).map_err(|e| e.to_string())?;
    drop(git_ok(&mut sys, &repo, &["add", "plan.yaml"], &[])?);
    drop(git_ok(
        &mut sys,
        &repo,
        &["-c", "commit.gpgsign=false", "commit", "-m", "Add plan edge"],
        &[("GIT_AUTHOR_DATE", "@1700000095 +0000"), ("GIT_COMMITTER_DATE", "@1700000095 +0000")],
    )?);
    drop(git_ok(&mut sys, &repo, &["push", "origin", "main"], &[])?);
    let push_args = args_vec(&[
        "dkubb/add/child",
        "--onto",
        "main",
        "--parent",
        "dkubb/add/parent",
        "--push-what-if",
    ]);
    let collapse_edge_args = collapse_args_vec(true);
    let mut r_push2 = HybridGitRunner::new("@1700020000 +0000");
    let out_push2 = run_with_runner(
        &repo,
        &push_args,
        &owned_at(tmp.path().join("wt-g7"))?,
        "dag-chart",
        &mut r_push2,
    )?;
    let sha2 = out_push2.reparented_head.as_str().to_owned();
    let orig_child2 = git_ok(&mut sys, &repo, &["rev-parse", "refs/heads/dkubb/add/child"], &[])?
        .trim()
        .to_owned();

    // Exit-0 no-op, reformat-only, wrong-edge removal, and file deletion all roll back!
    for (idx, (mode, expect_substr)) in [
        (FakeDagChartMode::NoOp, "exited 0 without removing"),
        (FakeDagChartMode::ReformatOnly, "exited 0 but"),
        (FakeDagChartMode::RemoveWrongEdge, "exited 0 but"),
        (FakeDagChartMode::DeleteFile, "exited 0 but"),
    ]
    .into_iter()
    .enumerate()
    {
        let mut r_bad = HybridGitRunner::new("@1700020500 +0000");
        r_bad.expected_green_sha = Some(sha2.clone());
        r_bad.dag_mode = mode;
        let bad_err = run_with_runner(
            &repo,
            &collapse_edge_args,
            &owned_at(tmp.path().join(format!("wt-g8-{idx}")))?,
            "dag-chart",
            &mut r_bad,
        )
        .err()
        .ok_or("invalid exit-0 plan.yaml edit must roll back")?;
        assert!(
            bad_err.contains(expect_substr) && bad_err.contains("Rolled back"),
            "err={bad_err}"
        );
        assert_eq!(
            git_ok(&mut sys, &repo, &["rev-parse", "refs/heads/dkubb/add/child"], &[])?.trim(),
            orig_child2
        );
        drop(git_ok(&mut sys, &repo, &["checkout", "--", "plan.yaml"], &[])?);
    }

    // Genuine target-edge removal promotes, removes T-PARENT, and preserves T-OTHER!
    let mut r_real_ok = HybridGitRunner::new("@1700020600 +0000");
    r_real_ok.expected_green_sha = Some(sha2.clone());
    let ok_out = run_with_runner(
        &repo,
        &collapse_edge_args,
        &owned_at(tmp.path().join("wt-g9"))?,
        "dag-chart",
        &mut r_real_ok,
    )?;
    assert_eq!(ok_out.reparented_head.as_str(), sha2);
    assert_eq!(
        git_ok(&mut sys, &repo, &["rev-parse", "refs/heads/dkubb/add/child"], &[])?.trim(),
        sha2
    );
    let updated_plan = fs::read_to_string(repo.join("plan.yaml")).map_err(|e| e.to_string())?;
    assert!(
        !updated_plan.contains("T-PARENT") && updated_plan.contains("T-OTHER"),
        "target edge removed and unrelated edge preserved: {updated_plan}"
    );
    Ok(())
}

#[test]
fn propagates_collapse_worktree_list_and_status_errors_fail_closed() -> Result<(), String> {
    let (owned, wt) = owned_wt()?;
    let (c_args, ce_args) = (collapse_args_vec(false), collapse_args_vec(true));
    let sym = &["symbolic-ref", "--quiet", "refs/heads/dkubb/add/child"];
    let sym_ok = || not_symbolic_ref_step("dkubb/add/child");
    let pre_cases: Vec<(&Vec<String>, Vec<MockStep>, &str)> = vec![
        (&c_args, vec![ok_step("git", sym, "refs/heads/other\n")], "symbolic ref"),
        (
            &c_args,
            vec![mock_step("git", sym, None, 1, "", "unexpected stderr")],
            "failed to verify symbolic-ref status",
        ),
        (
            &c_args,
            vec![mock_step("git", sym, None, 128, "", "fatal")],
            "failed to verify symbolic-ref status",
        ),
        (
            &c_args,
            vec![mock_step("git", sym, None, 128, "", "")],
            "failed to verify symbolic-ref status",
        ),
        (&c_args, vec![signal_step("git", sym, "")], "failed to verify symbolic-ref status"),
        (&c_args, vec![err_step("git", sym, "spawn err")], "spawn err"),
        (
            &c_args,
            vec![sym_ok(), fail_step("git", &["worktree", "list", "--porcelain"], "wt err")],
            "wt err",
        ),
        (
            &c_args,
            vec![sym_ok(), ok_step("git", &["worktree", "list", "--porcelain"], "")],
            "zero worktrees",
        ),
        (
            &c_args,
            vec![
                sym_ok(),
                ok_step(
                    "git",
                    &["worktree", "list", "--porcelain"],
                    "worktree /wt/active\nbranch refs/heads/dkubb/add/child\n\n",
                ),
            ],
            "/wt/active",
        ),
        (
            &ce_args,
            vec![
                sym_ok(),
                worktree_list_clean_step(),
                fail_step("git", &["status", "--porcelain", "--untracked-files=normal"], "err"),
            ],
            "err",
        ),
        (
            &ce_args,
            vec![
                sym_ok(),
                worktree_list_clean_step(),
                ok_step(
                    "git",
                    &["status", "--porcelain", "--untracked-files=normal"],
                    " M README.md\n",
                ),
            ],
            "dirty working tree",
        ),
        (
            &ce_args,
            vec![
                sym_ok(),
                worktree_list_clean_step(),
                clean_status_step(),
                fail_step("dag-chart", &["--version"], "not found"),
            ],
            "not found",
        ),
    ];
    for (args, steps, expected) in pre_cases {
        let mut r = MockRunner::new(steps);
        let err = run_with_runner(Path::new("/repo"), args, &owned, "dag-chart", &mut r)
            .err()
            .ok_or("expected collapse guard failure")?;
        assert!(err.contains(expected), "expected `{expected}` in `{err}`");
        r.assert_drained();
    }
    let mut recheck_steps = green_collapse_stage3_prefix(&wt, true);
    recheck_steps.extend([
        sym_ok(),
        worktree_list_clean_step(),
        ok_step("git", &["status", "--porcelain", "--untracked-files=normal"], " M plan.yaml\n"),
        ok_step("git", &["worktree", "remove", "--force", &wt], ""),
    ]);
    let mut r_recheck = MockRunner::new(recheck_steps);
    assert!(
        run_with_runner(Path::new("/repo"), &ce_args, &owned, "dag-chart", &mut r_recheck).is_err()
    );
    r_recheck.assert_drained();
    Ok(())
}

#[test]
fn allocates_exclusive_owned_temp_dir_and_reconciles_parent_tips() -> Result<(), String> {
    let base = TempDirGuard::new("owned-temp-unit")?;
    let taken = base.path().join("taken");
    fs::create_dir(&taken).map_err(|e| e.to_string())?;
    assert_eq!(
        OwnedTempDir::create_exclusive_at(taken).err(),
        Some(OwnedTempDirError::AlreadyExists)
    );
    let mut attempt = 0usize;
    let retried = OwnedTempDir::create_exclusive_with(base.path(), 3, &mut || {
        attempt += 1;
        if attempt == 1 { "taken".to_owned() } else { "fresh".to_owned() }
    })?;
    assert!(retried.worktree_dir().starts_with(base.path().join("fresh")));
    drop(retried);
    assert!(!base.path().join("fresh").exists());
    assert!(
        OwnedTempDir::create_exclusive_with(base.path(), 2, &mut || "taken".to_owned()).is_err()
    );
    assert!(OwnedTempDir::create_exclusive_in(&base.path().join("missing/nested")).is_err());

    // Parent tip reconciliation: Equal, RemoteAhead, and LocalAhead select canonical tip.
    let (owned, wt) = owned_wt()?;
    let dry_args = args_vec(&["dkubb/add/child", "--onto", "main", "--parent", "dkubb/add/parent"]);
    for (local_sha, remote_sha, anc_steps, chosen_sha) in [
        (SHA_PARENT, SHA_PARENT, vec![], SHA_PARENT),
        (
            SHA_P1,
            SHA_PARENT,
            vec![ok_step("git", &["merge-base", "--is-ancestor", SHA_P1, SHA_PARENT], "")],
            SHA_PARENT,
        ),
        (
            SHA_PARENT,
            SHA_P1,
            vec![
                mock_step(
                    "git",
                    &["merge-base", "--is-ancestor", SHA_PARENT, SHA_P1],
                    None,
                    1,
                    "",
                    "\nhint: grafts deprecated\n",
                ),
                ok_step("git", &["merge-base", "--is-ancestor", SHA_P1, SHA_PARENT], ""),
            ],
            SHA_PARENT,
        ),
    ] {
        let mut steps = vec![
            remote_url_step("origin"),
            fetch_branch_step("origin", "main"),
            ok_step("git", &["rev-parse", "--verify", "refs/remotes/origin/main"], SHA_GP),
            ok_step(
                "git",
                &["rev-parse", "--verify", "--quiet", "refs/heads/dkubb/add/parent"],
                local_sha,
            ),
            ls_remote_exists_step("origin", "dkubb/add/parent", remote_sha),
            fetch_branch_step("origin", "dkubb/add/parent"),
            ok_step(
                "git",
                &["rev-parse", "--verify", "refs/remotes/origin/dkubb/add/parent"],
                remote_sha,
            ),
        ];
        steps.extend(anc_steps);
        steps.extend([
            ok_step("git", &["rev-parse", "--verify", "refs/heads/dkubb/add/child"], SHA_BRANCH),
            ok_step("git", &["merge-base", "--is-ancestor", chosen_sha, SHA_BRANCH], ""),
            ok_step("git", &["merge-base", chosen_sha, SHA_GP], SHA_GP),
            log_source_step(&source_log_line(SHA_NEW_1, TS_COMMIT_1)),
            show_ts_step(SHA_GP, TS_TARGET),
            ok_step("git", &["worktree", "add", "--detach", &wt, SHA_GP], ""),
            pick_ok_step(SHA_NEW_1, TS_COMMIT_1),
            ok_step("git", &["rev-parse", "HEAD"], SHA_NEW_1),
            cargo_xtask_ok_step(&wt, "check"),
            cargo_xtask_ok_step(&wt, "test"),
            ok_step("git", &["worktree", "remove", "--force", &wt], ""),
        ]);
        let mut r = MockRunner::new(steps);
        assert!(
            run_with_runner(Path::new("/repo"), &dry_args, &owned, "dag-chart", &mut r).is_ok()
        );
        r.assert_drained();
    }
    Ok(())
}

/// What Git 2.55 writes to stderr with `LC_ALL=de_DE.UTF-8` and `GIT_GRAFT_FILE` set, next to
/// any answer of `merge-base --is-ancestor`.
const GERMAN_GRAFT_ADVICE: &str = concat!(
    "Hinweis: Die Unterstützung für <GIT_DIR>/info/grafts ist veraltet\n",
    "Hinweis: und wird in einer zukünftigen Git-Version entfernt.\n",
);

/// Characterizes `T-BUG-TRY-REPARENT-NEEDS-ENGLISH-GIT`: `README.md` promises a replay that
/// does not depend on the locale, but translated advice turns the answer "no" into an error.
#[test]
fn translated_git_advice_ends_the_ancestry_check_with_an_error() -> Result<(), String> {
    let (owned, _) = owned_wt()?;
    let args = args_vec(&["dkubb/add/child", "--onto", "main", "--parent", "dkubb/add/parent"]);
    let mut runner = MockRunner::new(vec![
        remote_url_step("origin"),
        fetch_branch_step("origin", "main"),
        ok_step("git", &["rev-parse", "--verify", "refs/remotes/origin/main"], SHA_GP),
        ok_step(
            "git",
            &["rev-parse", "--verify", "--quiet", "refs/heads/dkubb/add/parent"],
            SHA_PARENT,
        ),
        ls_remote_exists_step("origin", "dkubb/add/parent", SHA_P1),
        fetch_branch_step("origin", "dkubb/add/parent"),
        ok_step("git", &["rev-parse", "--verify", "refs/remotes/origin/dkubb/add/parent"], SHA_P1),
        mock_step(
            "git",
            &["merge-base", "--is-ancestor", SHA_PARENT, SHA_P1],
            None,
            1,
            "",
            GERMAN_GRAFT_ADVICE,
        ),
    ]);

    let result = run_with_runner(Path::new("/repo"), &args, &owned, "dag-chart", &mut runner);

    assert_eq!(
        result.err(),
        Some(format!(
            "failed to check ancestry `{SHA_PARENT}..{SHA_P1}`: {}",
            GERMAN_GRAFT_ADVICE.trim()
        ))
    );
    runner.assert_drained();
    Ok(())
}

#[test]
fn handles_detached_head_and_malformed_bisect_start_files() -> Result<(), String> {
    let (owned, _) = owned_wt()?;
    let child_branch =
        GitBranchName::try_new("dkubb/add/child".to_owned()).map_err(|e| e.to_string())?;
    let head_bisect = owned.path.join("head-bisect");
    fs::create_dir_all(head_bisect.join(".git")).map_err(|e| e.to_string())?;
    fs::write(head_bisect.join(".git/BISECT_START"), "HEAD\n").map_err(|e| e.to_string())?;
    let head_bisect_porc =
        format!("worktree {}\nHEAD {SHA_GP}\nbranch refs/heads/main\n", head_bisect.display());
    assert_eq!(find_active_worktree_for_branch(&head_bisect_porc, &child_branch)?, None);
    fs::write(head_bisect.join(".git/BISECT_START"), "bad branch\n").map_err(|e| e.to_string())?;
    assert!(find_active_worktree_for_branch(&head_bisect_porc, &child_branch).is_err());
    Ok(())
}

fn replay_pick_step(status: Option<i32>, stderr: &str) -> MockStep {
    let date = format!("@{TS_COMMIT_1} +0000");
    let cp_args = [
        "-c",
        "commit.gpgsign=false",
        "-c",
        "rerere.enabled=false",
        "-c",
        "i18n.commitEncoding=UTF-8",
        "-c",
        "i18n.logOutputEncoding=UTF-8",
        "cherry-pick",
        SHA_NEW_1,
    ];
    MockStep {
        program: "git",
        args: cp_args.iter().map(|s| (*s).to_owned()).collect(),
        expected_cwd: None,
        expected_envs: Some(vec![
            ("GIT_COMMITTER_NAME".to_owned(), "Dev".to_owned()),
            ("GIT_COMMITTER_EMAIL".to_owned(), "dev@example.com".to_owned()),
            ("GIT_COMMITTER_DATE".to_owned(), date),
        ]),
        write_file: None,
        result: Ok(CommandOutput {
            status_code: status,
            stdout: String::new(),
            stderr: stderr.to_owned(),
        }),
    }
}

#[test]
fn aborts_replay_and_bisect_on_cherry_pick_infrastructure_errors() -> Result<(), String> {
    let (owned, wt) = owned_wt()?;
    let bisect_args = args_vec(&[
        "dkubb/add/child",
        "--onto",
        "main",
        "--parent",
        "dkubb/add/parent",
        "--bisect-parent-prefix",
    ]);
    let cph = ["rev-parse", "--verify", "--quiet", "CHERRY_PICK_HEAD"];
    let diff = ["diff", "--cached", "--quiet", "HEAD"];
    for (pick_step, extra_steps) in [
        (replay_pick_step(None, "killed by SIGKILL"), Vec::new()),
        (replay_pick_step(Some(128), "fatal: corrupt object"), Vec::new()),
        (
            replay_pick_step(Some(1), "lock error without conflict"),
            vec![ok_step("git", &["ls-files", "-u"], ""), mock_step("git", &cph, None, 1, "", "")],
        ),
        (
            replay_pick_step(Some(1), "staged diff without unmerged entries"),
            vec![
                ok_step("git", &["ls-files", "-u"], ""),
                ok_step("git", &cph, SHA_NEW_1),
                mock_step("git", &diff, None, 1, "", ""),
            ],
        ),
    ] {
        let mut steps = git_resolve_prefix();
        steps.extend([
            show_ts_step(SHA_GP, TS_TARGET),
            ok_step("git", &["worktree", "add", "--detach", &wt, SHA_GP], ""),
            pick_step,
        ]);
        steps.extend(extra_steps);
        steps.extend([
            ok_step("git", &["cherry-pick", "--abort"], "").with_cwd(owned.worktree_dir()),
            ok_step("git", &["worktree", "remove", "--force", &wt], ""),
        ]);
        let mut r = MockRunner::new(steps);
        let err = run_with_runner(Path::new("/repo"), &bisect_args, &owned, "dag-chart", &mut r)
            .err()
            .ok_or("cherry-pick infra error must abort immediately")?;
        assert!(err.contains("infrastructure error"), "err={err}");
        r.assert_drained();
    }
    Ok(())
}

#[test]
fn classifies_empty_cherry_pick_conflict_and_propagates_ls_files_error() -> Result<(), String> {
    let (owned, wt) = owned_wt()?;
    let cph = ["rev-parse", "--verify", "--quiet", "CHERRY_PICK_HEAD"];
    let diff = ["diff", "--cached", "--quiet", "HEAD"];
    let bisect_args = args_vec(&[
        "dkubb/add/child",
        "--onto",
        "main",
        "--parent",
        "dkubb/add/parent",
        "--bisect-parent-prefix",
    ]);
    let mut empty_pick_steps = git_resolve_prefix();
    empty_pick_steps.extend([
        show_ts_step(SHA_GP, TS_TARGET),
        ok_step("git", &["worktree", "add", "--detach", &wt, SHA_GP], ""),
        replay_pick_step(Some(1), "le cherry-pick precedent est maintenant vide"),
        ok_step("git", &["ls-files", "-u"], ""),
        ok_step("git", &cph, SHA_NEW_1),
        ok_step("git", &diff, ""),
        ok_step("git", &["cherry-pick", "--abort"], ""),
        ok_step("git", &["worktree", "remove", "--force", &wt], ""),
    ]);
    let mut r_empty = MockRunner::new(empty_pick_steps);
    let empty_err = run_with_runner(
        Path::new("/repo"),
        &args_vec(&["dkubb/add/child", "--onto", "main", "--parent", "dkubb/add/parent"]),
        &owned,
        "dag-chart",
        &mut r_empty,
    )
    .err()
    .ok_or("empty cherry-pick conflict must error")?;
    assert!(empty_err.contains("Stage 1 clean-apply conflict"), "err={empty_err}");
    r_empty.assert_drained();

    let empty_ls = || ok_step("git", &["ls-files", "-u"], "");
    let ok_cph = || ok_step("git", &cph, SHA_NEW_1);
    let cases = [
        (vec![fail_step("git", &["ls-files", "-u"], "corrupt index")], "corrupt index"),
        (vec![empty_ls(), err_step("git", &cph, "cph spawn")], "cph spawn"),
        (vec![empty_ls(), fail_step("git", &cph, "cph fatal")], "CHERRY_PICK_HEAD"),
        (vec![empty_ls(), ok_cph(), err_step("git", &diff, "diff spawn")], "diff spawn"),
        (vec![empty_ls(), ok_cph(), fail_step("git", &diff, "diff fatal")], "staged diff"),
        (
            vec![empty_ls(), ok_cph(), mock_step("git", &diff, None, 128, "", "corrupt index")],
            "staged diff",
        ),
        (
            vec![ls_files_conflict_step(), fail_step("git", &["cherry-pick", "--abort"], "wedged")],
            "cherry-pick --abort",
        ),
        (
            vec![ls_files_conflict_step(), err_step("git", &["cherry-pick", "--abort"], "spawn")],
            "spawn",
        ),
    ];
    for (tail, expect_substr) in cases {
        let mut err_steps = git_resolve_prefix();
        err_steps.extend([
            show_ts_step(SHA_GP, TS_TARGET),
            ok_step("git", &["worktree", "add", "--detach", &wt, SHA_GP], ""),
            pick_fail_step(SHA_NEW_1, TS_COMMIT_1),
        ]);
        err_steps.extend(tail);
        err_steps.push(ok_step("git", &["worktree", "remove", "--force", &wt], ""));
        let mut r_err = MockRunner::new(err_steps);
        let msg =
            run_with_runner(Path::new("/repo"), &bisect_args, &owned, "dag-chart", &mut r_err)
                .err()
                .ok_or("expected replay probe/abort error")?;
        assert!(msg.contains(expect_substr), "msg={msg}");
        r_err.assert_drained();
    }
    Ok(())
}

#[test]
fn real_git_detects_content_conflict_and_already_applied_empty_cherry_pick() -> Result<(), String> {
    let tmp = TempDirGuard::new("real-git-conflict-and-empty")?;
    let repo = tmp.path().join("repo");
    let mut sys = SystemCommandRunner::new(GateKind::LocalHelper);
    fs::create_dir_all(&repo).map_err(|e| e.to_string())?;
    drop(git_ok(&mut sys, &repo, &["init", "-b", "main"], &[])?);
    fs::write(repo.join("shared.txt"), "base\n").map_err(|e| e.to_string())?;
    drop(git_ok(&mut sys, &repo, &["add", "shared.txt"], &[])?);
    drop(git_ok(&mut sys, &repo, &["commit", "-m", "base"], &[])?);
    drop(git_ok(&mut sys, &repo, &["checkout", "-b", "dkubb/add/parent"], &[])?);
    fs::write(repo.join("shared.txt"), "parent-line\n").map_err(|e| e.to_string())?;
    drop(git_ok(&mut sys, &repo, &["add", "shared.txt"], &[])?);
    drop(git_ok(&mut sys, &repo, &["commit", "-m", "parent"], &[])?);
    drop(git_ok(&mut sys, &repo, &["checkout", "-b", "dkubb/add/child-conflict"], &[])?);
    fs::write(repo.join("shared.txt"), "child-conflict-line\n").map_err(|e| e.to_string())?;
    drop(git_ok(&mut sys, &repo, &["add", "shared.txt"], &[])?);
    drop(git_ok(&mut sys, &repo, &["commit", "-m", "child conflict"], &[])?);
    drop(git_ok(
        &mut sys,
        &repo,
        &["checkout", "-b", "dkubb/add/child-empty", "dkubb/add/parent"],
        &[],
    )?);
    fs::write(repo.join("shared.txt"), "base\n").map_err(|e| e.to_string())?;
    drop(git_ok(&mut sys, &repo, &["add", "shared.txt"], &[])?);
    drop(git_ok(&mut sys, &repo, &["commit", "-m", "revert to base"], &[])?);
    drop(git_ok(&mut sys, &repo, &["checkout", "main"], &[])?);

    for (branch, wt_name) in
        [("dkubb/add/child-conflict", "wt-conflict"), ("dkubb/add/child-empty", "wt-empty")]
    {
        let mut runner = HybridGitRunner::new("@1700025000 +0000");
        let err = run_with_runner(
            &repo,
            &args_vec(&[branch, "--onto", "main", "--parent", "dkubb/add/parent"]),
            &owned_at(tmp.path().join(wt_name))?,
            "dag-chart",
            &mut runner,
        )
        .err()
        .ok_or("conflict and empty cherry-pick must fail Stage 1")?;
        assert!(err.contains("Stage 1 clean-apply conflict"), "branch={branch} err={err}");
        assert!(!tmp.path().join(wt_name).join("wt").exists());
    }
    Ok(())
}

#[test]
fn binds_verified_remote_url_on_toctou_mutation_and_pins_hosted_pr_repo() -> Result<(), String> {
    // 1) Hosted `gh pr view` passes host-qualified `--repo github.com/<owner>/<repo>` when `--parent` is omitted.
    let (owned, wt) = owned_wt()?;
    let temp_ref = child_temp_ref();
    let mut pr_steps = Vec::from(verify_remote_steps());
    pr_steps.push(ok_step(
        "gh",
        &[
            "pr",
            "view",
            "dkubb/add/child",
            "--repo",
            "github.com/dkubb/symbiote",
            "--json",
            "baseRefName",
            "--jq",
            ".baseRefName",
        ],
        "dkubb/add/parent\n",
    ));
    pr_steps.extend(git_resolve_prefix_with_fetch(false));
    pr_steps.extend([
        show_ts_step(SHA_GP, TS_TARGET),
        ok_step("git", &["worktree", "add", "--detach", &wt, SHA_GP], ""),
        pick_ok_step(SHA_NEW_1, TS_COMMIT_1),
        ok_step("git", &["rev-parse", "HEAD"], SHA_NEW_1),
        cargo_xtask_ok_step(&wt, "check"),
        cargo_xtask_ok_step(&wt, "test"),
        rules_api_step(RULES_JSON),
        wd_runs_ok_step(SHA_NEW_1),
        checks_api_step(SHA_NEW_1, CHECKS_GREEN_JSON),
        ok_step("git", &["worktree", "remove", "--force", &wt], ""),
    ]);
    let mut r_pr = MockRunner::new(pr_steps);
    let pr_out = run_with_runner(
        Path::new("/repo"),
        &args_vec(&["dkubb/add/child", "--onto", "main", "--push-what-if"]),
        &owned,
        "dag-chart",
        &mut r_pr,
    )?;
    assert_eq!(pr_out.parent.as_str(), "dkubb/add/parent");
    r_pr.assert_drained();

    // 2) Real-Git TOCTOU: mutating `remote.origin.url` to an evil bare repo right after
    //    `VerifiedGitHubRemote::verify` cannot redirect fetch, ls-remote, push, or delete!
    let (tmp, repo, _orig_child, _sha1) = setup_pushed_child_repo("remote-toctou")?;
    let mut sys = SystemCommandRunner::new(GateKind::LocalHelper);
    let orig_bare =
        git_ok(&mut sys, &repo, &["remote", "get-url", "origin"], &[])?.trim().to_owned();
    let evil_bare = tmp.path().join("evil-remote.git");
    fs::create_dir_all(&evil_bare).map_err(|e| e.to_string())?;
    drop(git_ok(&mut sys, &evil_bare, &["init", "--bare", "-q"], &[])?);
    let probe_full_ref = format!("refs/heads/{temp_ref}");
    drop(git_ok(&mut sys, &repo, &["push", &orig_bare, &format!(":{probe_full_ref}")], &[])?);

    let push_args = args_vec(&[
        "dkubb/add/child",
        "--onto",
        "main",
        "--parent",
        "dkubb/add/parent",
        "--push-what-if",
    ]);
    let mut r_toctou = HybridGitRunner::new("@1700030000 +0000");
    r_toctou.mutate_remote_to_evil_after_verify = Some(evil_bare.to_string_lossy().into_owned());
    let pushed = run_with_runner(
        &repo,
        &push_args,
        &owned_at(tmp.path().join("wt-toctou-push"))?,
        "dag-chart",
        &mut r_toctou,
    )?;
    assert_eq!(
        git_ok(&mut sys, &repo, &["remote", "get-url", "origin"], &[])?.trim(),
        evil_bare.to_string_lossy()
    );
    assert!(
        git_ok(&mut sys, &evil_bare, &["for-each-ref"], &[])?.trim().is_empty(),
        "mutated evil remote must never receive probe push"
    );
    let orig_probe = git_ok(&mut sys, &repo, &["ls-remote", &orig_bare, &probe_full_ref], &[])?;
    assert!(orig_probe.starts_with(pushed.reparented_head.as_str()), "orig_probe={orig_probe}");

    // Restore origin URL for verify, then mutate again before collapse deletion!
    drop(git_ok(&mut sys, &repo, &["remote", "set-url", "origin", &orig_bare], &[])?);
    r_toctou.set_latest_suite_outcome("completed", Some("success"));
    r_toctou.mutate_remote_to_evil_after_verify = Some(evil_bare.to_string_lossy().into_owned());
    let collapsed = run_with_runner(
        &repo,
        &collapse_args_vec(false),
        &owned_at(tmp.path().join("wt-toctou-col"))?,
        "dag-chart",
        &mut r_toctou,
    )?;
    assert_eq!(collapsed.reparented_head, pushed.reparented_head);
    assert_eq!(
        git_ok(&mut sys, &repo, &["ls-remote", &orig_bare, &probe_full_ref], &[])?.trim(),
        ""
    );
    assert_eq!(git_ok(&mut sys, &evil_bare, &["for-each-ref"], &[])?.trim(), "");
    Ok(())
}
