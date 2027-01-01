use std::collections::{BTreeSet, VecDeque};
use std::fmt::Write as _;
use std::fs;
use std::io;
use std::num::NonZeroU64;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use proptest::prelude::*;
use serde_json::json;

use super::{
    CollapsePlan, CompleteCheckRuns, GrandparentTarget, LatestDispatchAttempt, OutcomeStage,
    OwnedTempDir, OwnedTempDirError, PlanEditOutcome, TaskEdge, TryReparentArgs, TryReparentMode,
    VerifiedProgress, WhatIfCheckVerdict, WhatIfRef, classify_plan_edit_outcome,
    count_plan_yaml_edge_matches, evaluate_what_if_check_runs, find_active_worktree_for_branch,
    format_outcome, next_deterministic_committer_timestamp, parse_args, parse_bisect_start,
    parse_observed_probe_oid, parse_rebase_head_name, parse_rebase_update_refs,
    parse_source_commit_metadata_lines, parse_unix_timestamp, resolve_dag_chart_bin, run,
    run_and_print, run_with_runner, run_with_temp_root,
};
use crate::domain::{
    FullGitSha, GitBranchName, GitRemoteName, ReparentTargetKind, TaskId, WhatIfCiState,
};
use crate::merge_pr::{CommandOutput, CommandRunner};

enum ScriptedReply {
    Output(CommandOutput),
    Error(String),
}

struct RecordedCall {
    program: String,
    args: Vec<String>,
    cwd: PathBuf,
    envs: Vec<(String, String)>,
}

struct ScriptedRunner {
    responses: VecDeque<ScriptedReply>,
    calls: Vec<RecordedCall>,
}

impl ScriptedRunner {
    fn new(responses: Vec<ScriptedReply>) -> Self {
        Self { responses: VecDeque::from(responses), calls: Vec::new() }
    }

    fn is_drained(&self) -> bool {
        self.responses.is_empty()
    }

    fn has_call(&self, program: &str, args: &[&str]) -> bool {
        self.calls.iter().any(|c| {
            c.program == program
                && c.args.len() == args.len()
                && c.args.iter().zip(args).all(|(a, b)| a == b)
        })
    }

    fn calls_with_prefix(&self, program: &str, prefix: &[&str]) -> Vec<&RecordedCall> {
        self.calls
            .iter()
            .filter(|c| {
                c.program == program
                    && c.args.len() >= prefix.len()
                    && c.args.iter().zip(prefix).all(|(a, b)| a == b)
            })
            .collect()
    }

    fn verified_push_count(&self, lease: &str, refspec: &str) -> usize {
        self.calls
            .iter()
            .filter(|c| {
                c.program == "git"
                    && c.args.len() == 4
                    && c.args[0] == "push"
                    && c.args[1] == lease
                    && c.args[2].starts_with("__symbiote_verified_")
                    && c.args[3] == refspec
                    && c.envs
                        .iter()
                        .any(|(_, v)| v == "url.https://github.com/dkubb/symbiote.git.insteadOf")
            })
            .count()
    }
}

impl CommandRunner for ScriptedRunner {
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
        self.calls.push(RecordedCall {
            program: program.to_owned(),
            args: args.iter().map(|s| (*s).to_owned()).collect(),
            cwd: cwd.to_path_buf(),
            envs: envs.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect(),
        });
        assert!(!self.responses.is_empty(), "unexpected command `{program} {}`", args.join(" "));
        match self.responses.pop_front() {
            Some(ScriptedReply::Output(out)) => Ok(out),
            Some(ScriptedReply::Error(err)) => Err(err),
            None => Err(String::new()),
        }
    }
}

static PROP_TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

struct PropTempDir(PathBuf);

impl PropTempDir {
    fn new(label: &str) -> Self {
        let seq = PROP_TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir()
            .join(format!("symbiote-try-reparent-prop-{label}-{}-{seq}", std::process::id()));
        drop(fs::remove_dir_all(&dir));
        drop(fs::create_dir_all(&dir));
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for PropTempDir {
    fn drop(&mut self) {
        drop(fs::remove_dir_all(&self.0));
    }
}

fn ok_out(stdout: &str) -> ScriptedReply {
    ScriptedReply::Output(CommandOutput {
        status_code: Some(0),
        stdout: stdout.to_owned(),
        stderr: String::new(),
    })
}

fn fail_out(stderr: &str) -> ScriptedReply {
    ScriptedReply::Output(CommandOutput {
        status_code: Some(1),
        stdout: String::new(),
        stderr: stderr.to_owned(),
    })
}

fn err_out(msg: &str) -> ScriptedReply {
    ScriptedReply::Error(msg.to_owned())
}

fn not_sym_out() -> ScriptedReply {
    ScriptedReply::Output(CommandOutput {
        status_code: Some(1),
        stdout: String::new(),
        stderr: String::new(),
    })
}

fn sha(ch: char) -> String {
    std::iter::repeat_n(ch, 40).collect()
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(6))]

    #[test]
    fn parse_args_what_if_ref_check_runs_and_formatting_preserve_contracts(
        slug in "[a-z][a-z0-9]{1,8}",
        use_equals in any::<bool>(),
        bisect in any::<bool>(),
    ) {
        // resolve_dag_chart_bin & OwnedTempDir exclusive creation
        prop_assert_eq!(resolve_dag_chart_bin(None), "dag-chart");
        prop_assert_eq!(resolve_dag_chart_bin(Some("/bin/dc")), "/bin/dc");
        let od1 = OwnedTempDir::create_exclusive_in(&std::env::temp_dir())
            .map_err(TestCaseError::fail)?;
        let od2 = OwnedTempDir::create_exclusive_in(&std::env::temp_dir())
            .map_err(TestCaseError::fail)?;
        prop_assert_ne!(od1.worktree_dir(), od2.worktree_dir());
        let base_dir = PropTempDir::new("owned-dir");
        let taken = base_dir.path().join("taken");
        fs::create_dir(&taken).map_err(|e| TestCaseError::fail(e.to_string()))?;
        prop_assert_eq!(
            OwnedTempDir::create_exclusive_at(taken).err(),
            Some(OwnedTempDirError::AlreadyExists)
        );
        let mut step = 0usize;
        let retry_ok = OwnedTempDir::create_exclusive_with(base_dir.path(), 3, &mut || {
            step += 1;
            if step == 1 { "taken".to_owned() } else { format!("fresh-{slug}") }
        });
        prop_assert!(retry_ok.is_ok());
        prop_assert!(
            OwnedTempDir::create_exclusive_with(base_dir.path(), 2, &mut || "taken".to_owned()).is_err()
        );
        prop_assert!(
            OwnedTempDir::create_exclusive_in(&base_dir.path().join("missing/nested")).is_err()
        );

        // Top-level run() & run_with_temp_root() fail cleanly on invalid args / missing temp root
        prop_assert!(run(Path::new("."), &["--bad".to_owned()]).is_err());
        prop_assert!(
            run_with_temp_root(
                Path::new("."),
                &["--bad".to_owned()],
                &base_dir.path().join("missing/nested"),
            )
            .is_err()
        );

        // Valid CLI flags in both `--flag val` and `--flag=val` forms
        let br = format!("feat/{slug}");
        let args = if use_equals {
            vec![
                br.clone(),
                "--onto=main".to_owned(),
                "--parent=parent-br".to_owned(),
                "--remote=upstream".to_owned(),
                "--collapse".to_owned(),
                "--task=T-CHILD".to_owned(),
                "--dep=T-PARENT".to_owned(),
            ]
        } else {
            let mut v = vec![
                br.clone(),
                "--onto".to_owned(),
                "main".to_owned(),
                "--parent".to_owned(),
                "parent-br".to_owned(),
                "--remote".to_owned(),
                "upstream".to_owned(),
                "--push-what-if".to_owned(),
                "--collapse".to_owned(),
                "--task".to_owned(),
                "T-CHILD".to_owned(),
                "--dep".to_owned(),
                "T-PARENT".to_owned(),
            ];
            if bisect {
                v.push("--bisect-parent-prefix".to_owned());
            }
            v
        };
        let expected_parsed = TryReparentArgs {
            branch: GitBranchName::try_new(br.clone())
                .map_err(|e| TestCaseError::fail(e.to_string()))?,
            grandparent: GitBranchName::try_new("main".to_owned())
                .map_err(|e| TestCaseError::fail(e.to_string()))?,
            parent: Some(
                GitBranchName::try_new("parent-br".to_owned())
                    .map_err(|e| TestCaseError::fail(e.to_string()))?,
            ),
            remote: GitRemoteName::try_new("upstream".to_owned())
                .map_err(|e| TestCaseError::fail(e.to_string()))?,
            mode: TryReparentMode::Collapse {
                task_edge: Some(
                    TaskEdge::try_new(
                        TaskId::try_new("T-CHILD".to_owned())
                            .map_err(|e| TestCaseError::fail(e.to_string()))?,
                        TaskId::try_new("T-PARENT".to_owned())
                            .map_err(|e| TestCaseError::fail(e.to_string()))?,
                    )
                    .map_err(TestCaseError::fail)?,
                ),
            },
            bisect_parent_prefix: !use_equals && bisect,
        };
        prop_assert_eq!(parse_args(&args), Ok(expected_parsed));

        // Every parse error branch
        let bad_cases: &[&[&str]] = &[
            &[],
            &["--unknown"],
            &["--onto"],
            &["--parent"],
            &["--remote"],
            &["--task"],
            &["--dep"],
            &["a", "b", "--onto", "main"],
            &["a", "--onto", "main", "--onto", "dev"],
            &["bad..branch", "--onto", "main"],
            &["a"],
            &["a", "--onto", "bad..onto"],
            &["a", "--onto", "a"],
            &["a", "--onto", "main", "--parent", "bad..p"],
            &["a", "--onto", "main", "--parent", "a"],
            &["a", "--onto", "main", "--parent", "main"],
            &["a", "--onto", "main", "--remote", "-bad"],
            &["a", "--onto", "main", "--task", "T-1"],
            &["a", "--onto", "main", "--dep", "T-1"],
            &["a", "--onto", "main", "--task", "T-1", "--dep", "T-2"],
            &["a", "--onto", "main", "--collapse", "--task", "", "--dep", "T-2"],
            &["a", "--onto", "main", "--collapse", "--task", "T-1", "--dep", ""],
            &["a", "--onto", "main", "--collapse", "--task", "T-1", "--dep", "T-1"],
        ];
        for case in bad_cases {
            let owned: Vec<String> = case.iter().map(|s| (*s).to_owned()).collect();
            prop_assert!(parse_args(&owned).is_err());
        }

        // WhatIfRef: collision-resistant full branch path + exact FNV-1a hash, empty slug fallback ("___"), and bounded 221..=256-byte branch names
        if let Ok(b_exact) = GitBranchName::try_new("dkubb/add/child".to_owned()) {
            let exact_ref = WhatIfRef::for_branch(&b_exact);
            prop_assert_eq!(
                exact_ref.as_str(),
                "dkubb/try/reparent-dkubb-add-child-4992f5ba72b0ac3a"
            );
        }
        if let Ok(b) = GitBranchName::try_new(format!("dkubb/Feature_{slug}---")) {
            let ref_name = WhatIfRef::for_branch(&b);
            prop_assert!(ref_name.as_str().starts_with("dkubb/try/reparent-dkubb-feature-"));
            prop_assert!(!ref_name.as_str().ends_with('-'));
        }
        if let (Ok(b1), Ok(b2), Ok(b3)) = (
            GitBranchName::try_new(format!("dkubb/add/{slug}")),
            GitBranchName::try_new(format!("dkubb/fix/{slug}")),
            GitBranchName::try_new(format!("dkubb-add-{slug}")),
        ) {
            prop_assert_ne!(WhatIfRef::for_branch(&b1), WhatIfRef::for_branch(&b2));
            prop_assert_ne!(WhatIfRef::for_branch(&b1), WhatIfRef::for_branch(&b3));
        }
        if let Ok(b_under) = GitBranchName::try_new("___".to_owned()) {
            prop_assert!(WhatIfRef::for_branch(&b_under).as_str().starts_with("dkubb/try/reparent-branch-"));
        }
        if let Ok(b_lead) = GitBranchName::try_new(format!("_{slug}")) {
            let prefix = format!("dkubb/try/reparent-{slug}-");
            prop_assert!(WhatIfRef::for_branch(&b_lead).as_str().starts_with(&prefix));
        }
        if let Ok(b_rep) = GitBranchName::try_new(format!("a__{slug}")) {
            let prefix = format!("dkubb/try/reparent-a-{slug}-");
            prop_assert!(WhatIfRef::for_branch(&b_rep).as_str().starts_with(&prefix));
        }
        if let (Ok(b_221), Ok(b_256)) = (
            GitBranchName::try_new("a".repeat(221)),
            GitBranchName::try_new(format!("{}-{}", "a".repeat(219), "b".repeat(36))),
        ) {
            let r_221 = WhatIfRef::for_branch(&b_221);
            let r_256 = WhatIfRef::for_branch(&b_256);
            prop_assert!(r_221.as_str().len() <= 256 && r_256.as_str().len() <= 256);
            prop_assert!(GitBranchName::try_new(r_221.as_str().to_owned()).is_ok());
            prop_assert!(GitBranchName::try_new(r_256.as_str().to_owned()).is_ok());
            prop_assert_ne!(r_221, r_256);
        }

        // evaluate_what_if_check_runs: paginated CompleteCheckRuns + attempt-scoped LatestDispatchAttempt
        let req: BTreeSet<String> = ["CI Gate".to_owned()].into_iter().collect();
        let nz = |v: u64| NonZeroU64::new(v).ok_or_else(|| TestCaseError::fail("nonzero"));
        let empty_attempt = LatestDispatchAttempt::absent();
        let wd_attempt = LatestDispatchAttempt::verified(
            nz(9001)?,
            VerifiedProgress::Succeeded,
            BTreeSet::new(),
        );
        let eval_head = FullGitSha::try_new(sha('b')).map_err(|e| TestCaseError::fail(e.to_string()))?;
        let bad_json = "{bad";
        prop_assert!(evaluate_what_if_check_runs(bad_json, &eval_head, &req, &empty_attempt).is_err());
        let missing_total = r#"{"check_runs":[]}"#;
        let truncated_page = r#"{"total_count":35,"check_runs":[{"id":1,"name":"CI Gate","status":"completed","conclusion":"success"}]}"#;
        prop_assert!(CompleteCheckRuns::parse(missing_total, &eval_head).is_err());
        prop_assert!(CompleteCheckRuns::parse(truncated_page, &eval_head).is_err());
        // Overlapping-page truncation witness: total rows == total_count (2) via duplicate IDs, distinct IDs == 1 < 2
        let overlap_checks = format!(
            "{}\n{}",
            json!({"total_count": 2, "check_runs": [{"id": 1, "name": "CI Gate", "status": "completed", "conclusion": "success"}]}),
            json!({"total_count": 2, "check_runs": [{"id": 1, "name": "CI Gate", "status": "completed", "conclusion": "success"}]}),
        );
        prop_assert!(CompleteCheckRuns::parse(&overlap_checks, &eval_head).is_err());
        let overlap_wd = json!([
            {"total_count": 2, "workflow_runs": [{"id": 11, "event": "workflow_dispatch", "head_sha": eval_head.as_str(), "status": "completed", "conclusion": "success", "check_suite_id": 9001}]},
            {"total_count": 2, "workflow_runs": [{"id": 11, "event": "workflow_dispatch", "head_sha": eval_head.as_str(), "status": "completed", "conclusion": "success", "check_suite_id": 9001}]},
        ]).to_string();
        prop_assert!(LatestDispatchAttempt::parse(&overlap_wd, &eval_head).is_err());
        // Missing/zero IDs and conflicting duplicate IDs fail closed; identical duplicate IDs deduplicate cleanly
        for bad_cr in [
            json!({"total_count": 1, "check_runs": [{"name": "CI Gate", "status": "completed", "conclusion": "success"}]}).to_string(),
            json!({"total_count": 1, "check_runs": [{"id": 0, "name": "CI Gate", "status": "completed", "conclusion": "success"}]}).to_string(),
            format!(
                "{}\n{}",
                json!({"total_count": 1, "check_runs": [{"id": 1, "name": "CI Gate", "status": "completed", "conclusion": "success"}]}),
                json!({"total_count": 1, "check_runs": [{"id": 1, "name": "CI Gate", "status": "completed", "conclusion": "failure"}]}),
            ),
        ] {
            prop_assert!(CompleteCheckRuns::parse(&bad_cr, &eval_head).is_err());
        }
        let dedup_cr = format!(
            "{}\n{}",
            json!({"total_count": 1, "check_runs": [{"id": 1, "name": "CI Gate", "status": "completed", "conclusion": "success", "check_suite": {"id": 9001}}]}),
            json!({"total_count": 1, "check_runs": [{"id": 1, "name": "CI Gate", "status": "completed", "conclusion": "success", "check_suite": {"id": 9001}}]}),
        );
        prop_assert!(CompleteCheckRuns::parse(&dedup_cr, &eval_head).is_ok());
        for bad_wd in [
            json!([{"total_count": 1, "workflow_runs": [{"event": "workflow_dispatch", "head_sha": eval_head.as_str(), "status": "completed", "conclusion": "success", "check_suite_id": 9001}]}]).to_string(),
            json!([{"total_count": 1, "workflow_runs": [{"id": 0, "event": "workflow_dispatch", "head_sha": eval_head.as_str(), "status": "completed", "conclusion": "success", "check_suite_id": 9001}]}]).to_string(),
            json!([
                {"total_count": 1, "workflow_runs": [{"id": 11, "event": "workflow_dispatch", "head_sha": eval_head.as_str(), "status": "completed", "conclusion": "success", "check_suite_id": 9001}]},
                {"total_count": 1, "workflow_runs": [{"id": 11, "event": "workflow_dispatch", "head_sha": eval_head.as_str(), "status": "completed", "conclusion": "failure", "check_suite_id": 9001}]},
            ]).to_string(),
        ] {
            prop_assert!(LatestDispatchAttempt::parse(&bad_wd, &eval_head).is_err());
        }
        prop_assert_eq!(
            evaluate_what_if_check_runs(r#"{"total_count":0,"check_runs":[]}"#, &eval_head, &req, &empty_attempt),
            Ok(WhatIfCheckVerdict::Empty)
        );
        let in_prog = json!({"total_count": 1, "check_runs": [{"id": 1, "name": "CI Gate", "status": "in_progress", "check_suite": {"id": 9001}}]}).to_string();
        prop_assert_eq!(evaluate_what_if_check_runs(&in_prog, &eval_head, &req, &empty_attempt), Ok(WhatIfCheckVerdict::Empty));
        let is_pend = matches!(evaluate_what_if_check_runs(&in_prog, &eval_head, &req, &wd_attempt), Ok(WhatIfCheckVerdict::Pending(_)));
        prop_assert!(is_pend);
        let failed = json!({"total_count": 1, "check_runs": [{"id": 1, "name": "CI Gate", "status": "completed", "conclusion": "failure", "check_suite": {"id": 9001}}]}).to_string();
        prop_assert_eq!(evaluate_what_if_check_runs(&failed, &eval_head, &req, &empty_attempt), Ok(WhatIfCheckVerdict::Empty));
        let is_fail = matches!(evaluate_what_if_check_runs(&failed, &eval_head, &req, &wd_attempt), Ok(WhatIfCheckVerdict::Failed(_)));
        prop_assert!(is_fail);
        let missing_req = json!({"total_count": 1, "check_runs": [{"id": 1, "name": "Other", "status": "completed", "conclusion": "success", "check_suite": {"id": 9001}}]}).to_string();
        let is_miss = matches!(evaluate_what_if_check_runs(&missing_req, &eval_head, &req, &wd_attempt), Ok(WhatIfCheckVerdict::Pending(_)));
        prop_assert!(is_miss);
        // Superseded failed suite 9001 does not poison green retry suite 9002. Incomplete or cancelled latest suite NEVER passes!
        let multi_page = format!(
            "{}\n{}",
            json!({"total_count": 2, "check_runs": [{"id": 1, "name": "CI Gate", "status": "completed", "conclusion": "failure", "check_suite": {"id": 9001}}]}),
            json!({"total_count": 2, "check_runs": [{"id": 2, "name": "CI Gate", "status": "completed", "conclusion": "success", "check_suite": {"id": 9002}}]}),
        );
        let retry_done = LatestDispatchAttempt::verified(
            nz(9002)?,
            VerifiedProgress::Succeeded,
            BTreeSet::from([nz(9001)?]),
        );
        let retry_running = LatestDispatchAttempt::verified(
            nz(9002)?,
            VerifiedProgress::InProgress,
            BTreeSet::from([nz(9001)?]),
        );
        let retry_cancelled = LatestDispatchAttempt::verified(
            nz(9002)?,
            VerifiedProgress::Failed {
                detail: "latest workflow_dispatch attempt finished with `cancelled`".to_owned(),
            },
            BTreeSet::new(),
        );
        let in_prog_9002 = json!({"total_count": 1, "check_runs": [{"id": 1, "name": "CI Gate", "status": "in_progress", "check_suite": {"id": 9002}}]}).to_string();
        prop_assert_eq!(
            evaluate_what_if_check_runs(&in_prog_9002, &eval_head, &req, &retry_running),
            Ok(WhatIfCheckVerdict::Pending(vec!["CI Gate (in_progress)".to_owned()]))
        );
        let fail_9002 = json!({"total_count": 1, "check_runs": [{"id": 1, "name": "CI Gate", "status": "completed", "conclusion": "failure", "check_suite": {"id": 9002}}]}).to_string();
        prop_assert!(matches!(
            evaluate_what_if_check_runs(&fail_9002, &eval_head, &req, &retry_cancelled),
            Ok(WhatIfCheckVerdict::Failed(reason)) if reason.contains("CI Gate")
        ));
        prop_assert_eq!(evaluate_what_if_check_runs(&multi_page, &eval_head, &req, &retry_done), Ok(WhatIfCheckVerdict::Passed));
        prop_assert_eq!(
            evaluate_what_if_check_runs(r#"{"total_count":0,"check_runs":[]}"#, &eval_head, &req, &retry_running),
            Ok(WhatIfCheckVerdict::Pending(vec!["awaiting latest workflow_dispatch attempt completion".to_owned()]))
        );
        let unrelated_green = json!({"total_count": 2, "check_runs": [
            {"id": 1, "name": "CI Gate", "status": "completed", "conclusion": "success", "check_suite": {"id": 7777}},
            {"id": 2, "name": "Zero Suite", "status": "completed", "conclusion": "success", "check_suite": {"id": 0}}
        ]}).to_string();
        prop_assert_eq!(
            evaluate_what_if_check_runs(&unrelated_green, &eval_head, &req, &retry_cancelled),
            Ok(WhatIfCheckVerdict::Failed("latest workflow_dispatch attempt finished with `cancelled`".to_owned()))
        );
        prop_assert_eq!(
            evaluate_what_if_check_runs(&unrelated_green, &eval_head, &req, &retry_done),
            Ok(WhatIfCheckVerdict::Pending(vec!["awaiting latest workflow_dispatch attempt completion".to_owned()]))
        );
        let full_wf_req: BTreeSet<String> = [
            "CI Gate (fmt, check, clippy, test, docs, doc-build, verify, commit-msg, verus)".to_owned(),
            "Supply-Chain Gate (cargo-deny)".to_owned(),
            "Coverage Gate (4-axis nightly llvm-cov)".to_owned(),
        ]
        .into_iter()
        .collect();
        let passed = json!({"total_count": 7, "check_runs": [
            {"id": 1, "name": "Merge Conflict Gate", "status": "completed", "conclusion": "skipped", "check_suite": {"id": 9001}},
            {"id": 2, "name": "CI Gate (fmt, check, clippy, test, docs, doc-build, verify, commit-msg, verus)", "status": "completed", "conclusion": "success", "check_suite": {"id": 9001}},
            {"id": 3, "name": "Supply-Chain Gate (cargo-deny)", "status": "completed", "conclusion": "success", "check_suite": {"id": 9001}},
            {"id": 4, "name": "Coverage Gate (4-axis nightly llvm-cov)", "status": "completed", "conclusion": "success", "check_suite": {"id": 9001}},
            {"id": 5, "name": "Fail-Fast Cancel (CI Gate)", "status": "completed", "conclusion": "skipped", "check_suite": {"id": 9001}},
            {"id": 6, "name": "Fail-Fast Cancel (Supply-Chain Gate)", "status": "completed", "conclusion": "skipped", "check_suite": {"id": 9001}},
            {"id": 7, "name": "Fail-Fast Cancel (Coverage Gate)", "status": "completed", "conclusion": "skipped", "check_suite": {"id": 9001}}
        ]}).to_string();
        prop_assert_eq!(evaluate_what_if_check_runs(&passed, &eval_head, &full_wf_req, &wd_attempt), Ok(WhatIfCheckVerdict::Passed));
        let mc_skipped_alone = json!({"total_count": 1, "check_runs": [
            {"id": 1, "name": "Merge Conflict Gate", "status": "completed", "conclusion": "skipped", "check_suite": {"id": 9001}}
        ]}).to_string();
        prop_assert_eq!(
            evaluate_what_if_check_runs(&mc_skipped_alone, &eval_head, &req, &wd_attempt),
            Ok(WhatIfCheckVerdict::Pending(vec!["CI Gate".to_owned()]))
        );
        prop_assert_eq!(
            evaluate_what_if_check_runs(&mc_skipped_alone, &eval_head, &req, &empty_attempt),
            Ok(WhatIfCheckVerdict::Empty)
        );
        let only_non_passing_helpers = json!({"total_count": 2, "check_runs": [
            {"id": 1, "name": "Merge Conflict Gate", "status": "completed", "conclusion": "skipped", "check_suite": {"id": 9001}},
            {"id": 2, "name": "Fail-Fast Cancel (CI Gate)", "status": "completed", "conclusion": "success", "check_suite": {"id": 9001}}
        ]}).to_string();
        prop_assert_eq!(
            evaluate_what_if_check_runs(&only_non_passing_helpers, &eval_head, &BTreeSet::new(), &wd_attempt),
            Ok(WhatIfCheckVerdict::Pending(vec![
                "awaiting verification gates for workflow_dispatch run".to_owned(),
            ]))
        );
        let mixed_suite_pending = json!({"total_count": 2, "check_runs": [
            {"id": 1, "name": "External Lint", "status": "completed", "conclusion": "success", "check_suite": {"id": 7777}},
            {"id": 2, "name": "Merge Conflict Gate", "status": "completed", "conclusion": "skipped", "check_suite": {"id": 9001}}
        ]}).to_string();
        prop_assert_eq!(
            evaluate_what_if_check_runs(&mixed_suite_pending, &eval_head, &BTreeSet::new(), &wd_attempt),
            Ok(WhatIfCheckVerdict::Pending(vec![
                "awaiting verification gates for workflow_dispatch run".to_owned(),
            ]))
        );
        let verified_dispatch_pass = json!({"total_count": 2, "check_runs": [
            {"id": 1, "name": "Merge Conflict Gate", "status": "completed", "conclusion": "skipped", "check_suite": {"id": 9001}},
            {"id": 2, "name": "CI Gate", "status": "completed", "conclusion": "success", "check_suite": {"id": 9001}}
        ]}).to_string();
        prop_assert_eq!(
            evaluate_what_if_check_runs(&verified_dispatch_pass, &eval_head, &BTreeSet::new(), &wd_attempt),
            Ok(WhatIfCheckVerdict::Passed)
        );
        let mixed_req_suite_pending = json!({"total_count": 2, "check_runs": [
            {"id": 1, "name": "CI Gate", "status": "completed", "conclusion": "success", "check_suite": {"id": 7777}},
            {"id": 2, "name": "Merge Conflict Gate", "status": "completed", "conclusion": "skipped", "check_suite": {"id": 9001}}
        ]}).to_string();
        prop_assert_eq!(
            evaluate_what_if_check_runs(&mixed_req_suite_pending, &eval_head, &req, &wd_attempt),
            Ok(WhatIfCheckVerdict::Pending(vec!["CI Gate".to_owned()]))
        );
        let verified_helper_only = json!({"total_count": 1, "check_runs": [
            {"id": 1, "name": "Fail-Fast Cancel (CI Gate)", "status": "completed", "conclusion": "skipped", "check_suite": {"id": 9001}}
        ]}).to_string();
        prop_assert_eq!(
            evaluate_what_if_check_runs(&verified_helper_only, &eval_head, &BTreeSet::new(), &wd_attempt),
            Ok(WhatIfCheckVerdict::Pending(vec![
                "awaiting verification gates for workflow_dispatch run".to_owned(),
            ]))
        );
        let only_unverified_helper = json!({"total_count": 1, "check_runs": [
            {"id": 1, "name": "Fail-Fast Cancel (CI Gate)", "status": "completed", "conclusion": "skipped"}
        ]}).to_string();
        prop_assert_eq!(
            evaluate_what_if_check_runs(&only_unverified_helper, &eval_head, &BTreeSet::new(), &empty_attempt),
            Ok(WhatIfCheckVerdict::Empty)
        );
        let skipped_other = json!({"total_count": 1, "check_runs": [
            {"id": 1, "name": "Other Gate", "status": "completed", "conclusion": "skipped", "check_suite": {"id": 9001}}
        ]}).to_string();
        let is_skip_fail =
            matches!(evaluate_what_if_check_runs(&skipped_other, &eval_head, &req, &wd_attempt), Ok(WhatIfCheckVerdict::Failed(_)));
        prop_assert!(is_skip_fail);

        // LatestDispatchAttempt::parse filtering, (run_number, run_attempt) ordering, and fail-closed validation
        let wd_pages = json!([{
            "total_count": 5,
            "workflow_runs": [
                {"id": 10, "run_number": 1, "run_attempt": 1, "event": "workflow_dispatch", "head_sha": sha('b'), "status": "completed", "conclusion": "failure", "check_suite_id": 9500},
                {"id": 11, "run_number": 2, "run_attempt": 1, "event": "workflow_dispatch", "head_sha": sha('b'), "status": "completed", "conclusion": "success", "check_suite_id": 9001},
                {"id": 14, "run_number": 1, "run_attempt": 2, "event": "workflow_dispatch", "head_sha": sha('b'), "status": "in_progress", "conclusion": null, "check_suite_id": 9000},
                {"id": 12, "run_number": 3, "run_attempt": 1, "event": "pull_request", "head_sha": sha('b'), "status": "completed", "conclusion": "success", "check_suite_id": 9002},
                {"id": 13, "run_number": 4, "run_attempt": 1, "event": "workflow_dispatch", "head_sha": sha('a'), "status": "completed", "conclusion": "success", "check_suite_id": 9003}
            ]
        }]).to_string();
        let expected_multi = LatestDispatchAttempt::verified(
            nz(9001)?,
            VerifiedProgress::Succeeded,
            BTreeSet::from([nz(9000)?, nz(9500)?]),
        );
        prop_assert_eq!(LatestDispatchAttempt::parse(&wd_pages, &eval_head), Ok(expected_multi.clone()));
        prop_assert!(expected_multi.is_verified_dispatch_suite(9001));
        prop_assert!(expected_multi.is_verified_dispatch_suite(9000));
        prop_assert!(expected_multi.is_verified_dispatch_suite(9500));
        prop_assert!(!expected_multi.is_verified_dispatch_suite(9002));
        prop_assert!(!expected_multi.is_verified_dispatch_suite(0));
        prop_assert!(!LatestDispatchAttempt::absent().is_verified_dispatch_suite(9001));
        // Same-key multi-run preserves in_progress/failure; rerun (1,2) supersedes failed (1,1)
        let wd_rerun = json!([{
            "total_count": 2,
            "workflow_runs": [
                {"id": 18, "run_number": 1, "run_attempt": 1, "event": "workflow_dispatch", "head_sha": sha('b'), "status": "completed", "conclusion": "failure", "check_suite_id": 9001},
                {"id": 19, "run_number": 1, "run_attempt": 2, "event": "workflow_dispatch", "head_sha": sha('b'), "status": "completed", "conclusion": "success", "check_suite_id": 9001}
            ]
        }]).to_string();
        prop_assert_eq!(LatestDispatchAttempt::parse(&wd_rerun, &eval_head), Ok(wd_attempt.clone()));
        let wd_newer_fail = json!([{
            "total_count": 2,
            "workflow_runs": [
                {"id": 30, "run_number": 1, "run_attempt": 1, "event": "workflow_dispatch", "head_sha": sha('b'), "status": "completed", "conclusion": "success", "check_suite_id": 9001},
                {"id": 31, "run_number": 2, "run_attempt": 1, "event": "workflow_dispatch", "head_sha": sha('b'), "status": "completed", "conclusion": "cancelled", "check_suite_id": 9002}
            ]
        }]).to_string();
        prop_assert_eq!(
            LatestDispatchAttempt::parse(&wd_newer_fail, &eval_head),
            Ok(LatestDispatchAttempt::verified(
                nz(9002)?,
                VerifiedProgress::Failed {
                    detail: "latest workflow_dispatch attempt finished with `cancelled`".to_owned(),
                },
                BTreeSet::from([nz(9001)?]),
            ))
        );
        let wd_same_key_in_prog = json!([{
            "total_count": 3,
            "workflow_runs": [
                {"id": 25, "run_number": 2, "run_attempt": 1, "event": "workflow_dispatch", "head_sha": sha('b'), "status": "completed", "conclusion": "success", "check_suite_id": 9002},
                {"id": 26, "run_number": 2, "run_attempt": 1, "event": "workflow_dispatch", "head_sha": sha('b'), "status": "completed", "conclusion": "cancelled", "check_suite_id": 9002},
                {"id": 27, "run_number": 2, "run_attempt": 1, "event": "workflow_dispatch", "head_sha": sha('b'), "status": "in_progress", "conclusion": null, "check_suite_id": 9002}
            ]
        }]).to_string();
        let expected_in_prog = LatestDispatchAttempt::verified(
            nz(9002)?,
            VerifiedProgress::InProgress,
            BTreeSet::new(),
        );
        prop_assert_eq!(LatestDispatchAttempt::parse(&wd_same_key_in_prog, &eval_head), Ok(expected_in_prog.clone()));
        let wd_same_key_fail = json!([{
            "total_count": 2,
            "workflow_runs": [
                {"id": 28, "run_number": 2, "run_attempt": 1, "event": "workflow_dispatch", "head_sha": sha('b'), "status": "completed", "conclusion": "cancelled", "check_suite_id": 9002},
                {"id": 29, "run_number": 2, "run_attempt": 1, "event": "workflow_dispatch", "head_sha": sha('b'), "status": "completed", "conclusion": "success", "check_suite_id": 9002}
            ]
        }]).to_string();
        prop_assert_eq!(LatestDispatchAttempt::parse(&wd_same_key_fail, &eval_head), Ok(retry_cancelled.clone()));
        let wd_in_prog = json!([{
            "total_count": 1,
            "workflow_runs": [
                {"id": 20, "run_number": 1, "run_attempt": 1, "event": "workflow_dispatch", "head_sha": sha('b'), "status": "in_progress", "conclusion": null, "check_suite_id": 9002}
            ]
        }]).to_string();
        prop_assert_eq!(LatestDispatchAttempt::parse(&wd_in_prog, &eval_head), Ok(expected_in_prog));
        let wd_cancelled = json!([{
            "total_count": 1,
            "workflow_runs": [
                {"id": 21, "run_number": 1, "run_attempt": 1, "event": "workflow_dispatch", "head_sha": sha('b'), "status": "completed", "conclusion": "cancelled", "check_suite_id": 9002}
            ]
        }]).to_string();
        prop_assert_eq!(LatestDispatchAttempt::parse(&wd_cancelled, &eval_head), Ok(retry_cancelled));
        let wd_missing_conc = json!([{
            "total_count": 1,
            "workflow_runs": [
                {"id": 22, "run_number": 1, "run_attempt": 1, "event": "workflow_dispatch", "head_sha": sha('b'), "status": "completed", "conclusion": null, "check_suite_id": 9002}
            ]
        }]).to_string();
        let expected_missing_conc = LatestDispatchAttempt::verified(
            nz(9002)?,
            VerifiedProgress::Failed {
                detail: "latest workflow_dispatch attempt finished with `missing conclusion`"
                    .to_owned(),
            },
            BTreeSet::new(),
        );
        prop_assert_eq!(LatestDispatchAttempt::parse(&wd_missing_conc, &eval_head), Ok(expected_missing_conc));
        let bad_wd_no_total = r#"[{"workflow_runs":[]}]"#.to_owned();
        let bad_wd_trunc = json!([{"total_count": 2, "workflow_runs": [{"id": 1, "run_number": 1, "run_attempt": 1, "event": "workflow_dispatch", "head_sha": sha('b'), "status": "completed", "conclusion": "success", "check_suite_id": 9001}]}]).to_string();
        let bad_wd_zero_sid = json!([{"total_count": 1, "workflow_runs": [{"id": 1, "run_number": 1, "run_attempt": 1, "event": "workflow_dispatch", "head_sha": sha('b'), "status": "completed", "conclusion": "success", "check_suite_id": 0}]}]).to_string();
        let bad_wd_no_sid = json!([{"total_count": 1, "workflow_runs": [{"id": 1, "run_number": 1, "run_attempt": 1, "event": "workflow_dispatch", "head_sha": sha('b'), "status": "completed", "conclusion": "success"}]}]).to_string();
        let bad_wd_zero_num = json!([{"total_count": 1, "workflow_runs": [{"id": 1, "run_number": 0, "run_attempt": 1, "event": "workflow_dispatch", "head_sha": sha('b'), "status": "completed", "conclusion": "success", "check_suite_id": 9001}]}]).to_string();
        let bad_wd_no_num = json!([{"total_count": 1, "workflow_runs": [{"id": 1, "run_attempt": 1, "event": "workflow_dispatch", "head_sha": sha('b'), "status": "completed", "conclusion": "success", "check_suite_id": 9001}]}]).to_string();
        let bad_wd_zero_att = json!([{"total_count": 1, "workflow_runs": [{"id": 1, "run_number": 1, "run_attempt": 0, "event": "workflow_dispatch", "head_sha": sha('b'), "status": "completed", "conclusion": "success", "check_suite_id": 9001}]}]).to_string();
        let bad_wd_no_att = json!([{"total_count": 1, "workflow_runs": [{"id": 1, "run_number": 1, "event": "workflow_dispatch", "head_sha": sha('b'), "status": "completed", "conclusion": "success", "check_suite_id": 9001}]}]).to_string();
        let bad_wd_conflict_suite = json!([{"total_count": 2, "workflow_runs": [
            {"id": 1, "run_number": 1, "run_attempt": 1, "event": "workflow_dispatch", "head_sha": sha('b'), "status": "completed", "conclusion": "success", "check_suite_id": 9001},
            {"id": 2, "run_number": 1, "run_attempt": 1, "event": "workflow_dispatch", "head_sha": sha('b'), "status": "completed", "conclusion": "success", "check_suite_id": 9002}
        ]}]).to_string();
        for bad_wd in ["[]".to_owned(), "{bad".to_owned(), bad_wd_no_total, bad_wd_trunc, bad_wd_zero_sid, bad_wd_no_sid, bad_wd_zero_num, bad_wd_no_num, bad_wd_zero_att, bad_wd_no_att, bad_wd_conflict_suite] {
            prop_assert!(LatestDispatchAttempt::parse(&bad_wd, &eval_head).is_err());
        }

        // Deterministic commit metadata parser and monotonic timestamp calculation
        prop_assert_eq!(parse_unix_timestamp(" 1700000000\n", "t"), Ok(1_700_000_000));
        prop_assert!(parse_unix_timestamp("bad", "t").is_err());
        prop_assert_eq!(next_deterministic_committer_timestamp(100, 150), 150);
        prop_assert_eq!(next_deterministic_committer_timestamp(100, 100), 101);
        prop_assert_eq!(next_deterministic_committer_timestamp(u64::MAX, 5), u64::MAX);
        let good_meta = format!("\n{}\x1fDev\x1fdev@example.com\x1f1700000010\n", sha('b'));
        prop_assert!(parse_source_commit_metadata_lines(&good_meta).is_ok());
        for bad_meta in [
            "bad-fields",
            &format!("{}\x1fDev\x1fdev@example.com\x1f10\x1fextra", sha('b')),
            "not-a-sha\x1fDev\x1fdev@example.com\x1f10",
            &format!("{}\x1f \x1fdev@example.com\x1f10", sha('b')),
            &format!("{}\x1fDev\x1f \x1f10", sha('b')),
            &format!("{}\x1fDev\x1fdev@example.com\x1fbad", sha('b')),
        ] {
            prop_assert!(parse_source_commit_metadata_lines(bad_meta).is_err());
        }

        // find_active_worktree_for_branch parsing, active rebase/bisect operation detection, and error branches
        if let Ok(br_check) = GitBranchName::try_new("child".to_owned()) {
            let tmp = PropTempDir::new("wt-rebase");
            let clean_dir = tmp.path().join("clean-main");
            drop(fs::create_dir_all(clean_dir.join(".git")));
            let clean_wt = format!(
                "worktree {}\nHEAD 1111111111111111111111111111111111111111\nbranch refs/heads/main\n",
                clean_dir.display()
            );
            prop_assert_eq!(find_active_worktree_for_branch(&clean_wt, &br_check), Ok(None));
            let busy_wt = format!("{clean_wt}\nworktree /wt/child\nHEAD 3333333333333333333333333333333333333333\nbranch refs/heads/child\n");
            prop_assert_eq!(find_active_worktree_for_branch(&busy_wt, &br_check), Ok(Some("/wt/child".to_owned())));
            // Branch worktree with BISECT_START (short branch name, HEAD, unreadable) & pre-detach update-refs
            drop(fs::write(clean_dir.join(".git/BISECT_START"), "child\n"));
            prop_assert_eq!(find_active_worktree_for_branch(&clean_wt, &br_check), Ok(Some(clean_dir.to_string_lossy().into_owned())));
            drop(fs::write(clean_dir.join(".git/BISECT_START"), "HEAD\n"));
            prop_assert_eq!(find_active_worktree_for_branch(&clean_wt, &br_check), Ok(None));
            drop(fs::write(clean_dir.join(".git/BISECT_START"), "bad branch\n"));
            prop_assert!(find_active_worktree_for_branch(&clean_wt, &br_check).is_err());
            drop(fs::remove_file(clean_dir.join(".git/BISECT_START")));
            drop(fs::create_dir_all(clean_dir.join(".git/BISECT_START")));
            prop_assert!(find_active_worktree_for_branch(&clean_wt, &br_check).is_err());
            drop(fs::remove_dir(clean_dir.join(".git/BISECT_START")));
            prop_assert_eq!(
                parse_bisect_start("child\n", "bs"),
                Ok(BTreeSet::from(["refs/heads/child".to_owned()]))
            );
            prop_assert_eq!(
                parse_bisect_start("refs/topic\n", "bs"),
                Ok(BTreeSet::from(["refs/topic".to_owned(), "refs/heads/refs/topic".to_owned()]))
            );
            prop_assert_eq!(
                parse_bisect_start("refs/heads/child\n", "bs"),
                Ok(BTreeSet::from([
                    "refs/heads/child".to_owned(),
                    "refs/heads/refs/heads/child".to_owned(),
                ]))
            );
            prop_assert_eq!(parse_bisect_start("HEAD\n", "bs"), Ok(BTreeSet::new()));
            let hex_br = sha('c');
            prop_assert_eq!(
                parse_bisect_start(&format!("{hex_br}\n"), "bs"),
                Ok(BTreeSet::from([format!("refs/heads/{hex_br}")]))
            );
            for bad_bs in ["", "  \n", "a\nb\n", "refs/\n", "bad branch\n"] {
                prop_assert!(parse_bisect_start(bad_bs, "bs").is_err());
            }
            // Semantic plan.yaml edge parser and outcome classification
            let p_edge = TaskEdge::try_new(
                TaskId::try_new("T-C".to_owned()).map_err(|e| TestCaseError::fail(e.to_string()))?,
                TaskId::try_new("T-P".to_owned()).map_err(|e| TestCaseError::fail(e.to_string()))?,
            )
            .map_err(TestCaseError::fail)?;
            let y_before = b"tasks:\n  - id: T-C\n    depends_on:\n      - T-P\n      - T-OTHER\n";
            let y_after = b"tasks:\n  - id: T-C\n    depends_on:\n      - T-OTHER\n";
            let y_reformat = b"tasks:\n  - id: T-C\n    depends_on:\n      - T-P\n      - T-OTHER\n# fmt\n";
            let y_wrong = b"tasks:\n  - id: T-C\n    depends_on:\n      - T-P\n";
            prop_assert_eq!(count_plan_yaml_edge_matches(y_before, &p_edge), Ok(1));
            prop_assert_eq!(
                count_plan_yaml_edge_matches(
                    b"tasks:\n  - id: ' T-C '\n    depends_on:\n      - ' T-P '\n",
                    &p_edge,
                ),
                Ok(1)
            );
            prop_assert_eq!(
                count_plan_yaml_edge_matches(
                    b"tasks:\n  - id: T-C\n    depends_on:\n      - T-P\n      - ' T-P '\n",
                    &p_edge,
                ),
                Ok(2)
            );
            prop_assert_eq!(count_plan_yaml_edge_matches(y_after, &p_edge), Ok(0));
            prop_assert_eq!(count_plan_yaml_edge_matches(b"tasks:\n  - id: T-C\n", &p_edge), Ok(0));
            for bad_y in [
                &[0xffu8][..],
                b"[\n",
                b"- 1\n",
                b"other: 1\n",
                b"tasks:\n  - 7\n",
                b"tasks:\n  - depends_on: []\n",
                b"tasks:\n  - id: '   '\n",
                b"tasks:\n  - id: T-OTHER\n",
                b"tasks:\n  - id: T-C\n  - id: ' T-C '\n",
                b"tasks:\n  - id: T-C\n    depends_on: null\n",
                b"tasks:\n  - id: T-C\n    depends_on: bad\n",
                b"tasks:\n  - id: T-C\n    depends_on:\n      - null\n",
                b"tasks:\n  - id: T-C\n    depends_on:\n      - '   '\n",
                b"tasks:\n  - id: T-C\n    depends_on:\n      - 9\n",
            ] {
                prop_assert!(count_plan_yaml_edge_matches(bad_y, &p_edge).is_err());
            }
            prop_assert_eq!(
                classify_plan_edit_outcome(&Ok(Some(y_before.to_vec())), &Ok(Some(y_before.to_vec())), &p_edge),
                PlanEditOutcome::Retained
            );
            prop_assert_eq!(
                classify_plan_edit_outcome(&Ok(Some(y_before.to_vec())), &Ok(Some(y_after.to_vec())), &p_edge),
                PlanEditOutcome::Applied
            );
            for (b, a) in [
                (Ok(None), Ok(None)),
                (Ok(Some(b"bad: [".to_vec())), Ok(Some(b"bad: [".to_vec()))),
                (Ok(Some(y_after.to_vec())), Ok(Some(y_after.to_vec()))),
                (Ok(Some(y_after.to_vec())), Ok(Some(y_before.to_vec()))),
                (Ok(Some(y_before.to_vec())), Ok(Some(y_reformat.to_vec()))),
                (Ok(Some(y_before.to_vec())), Ok(Some(y_wrong.to_vec()))),
                (Ok(Some(y_before.to_vec())), Ok(None)),
                (Err(io::ErrorKind::PermissionDenied), Ok(None)),
            ] {
                prop_assert_eq!(classify_plan_edit_outcome(&b, &a, &p_edge), PlanEditOutcome::Unverified);
            }
            let main_det = tmp.path().join("main-det");
            drop(fs::create_dir_all(main_det.join(".git/rebase-merge")));
            drop(fs::write(main_det.join(".git/rebase-merge/head-name"), "refs/heads/other\n"));
            let main_porc = format!("worktree {}\nHEAD {}\ndetached\n\n", main_det.display(), sha('a'));
            prop_assert_eq!(find_active_worktree_for_branch(&main_porc, &br_check), Ok(None));
            drop(fs::write(main_det.join(".git/rebase-merge/head-name"), "refs/heads/child\n"));
            prop_assert_eq!(find_active_worktree_for_branch(&main_porc, &br_check), Ok(Some(main_det.to_string_lossy().into_owned())));
            let linked_det = tmp.path().join("linked-det");
            let linked_gd = tmp.path().join("linked-gd");
            drop(fs::create_dir_all(&linked_det));
            drop(fs::create_dir_all(linked_gd.join("rebase-apply")));
            drop(fs::write(linked_det.join(".git"), "gitdir: ../linked-gd\n"));
            drop(fs::write(linked_gd.join("rebase-apply/head-name"), "refs/heads/child\n"));
            let linked_porc = format!("worktree {}\nHEAD {}\ndetached\n", linked_det.display(), sha('a'));
            prop_assert_eq!(find_active_worktree_for_branch(&linked_porc, &br_check), Ok(Some(linked_det.to_string_lossy().into_owned())));
            let prunable_porc = format!("worktree {}\nHEAD {}\ndetached\nprunable gone\n", tmp.path().join("gone").display(), sha('a'));
            prop_assert_eq!(find_active_worktree_for_branch(&prunable_porc, &br_check), Ok(None));
            drop(fs::create_dir_all(linked_gd.join("rebase-merge/head-name")));
            drop(fs::write(linked_det.join(".git"), format!("gitdir: {}\n", linked_gd.display())));
            prop_assert!(find_active_worktree_for_branch(&linked_porc, &br_check).is_err());
            let no_git_porc = format!(
                "worktree {}\nHEAD {}\ndetached\n\n",
                tmp.path().join("no-git").display(),
                sha('a')
            );
            prop_assert!(find_active_worktree_for_branch(&no_git_porc, &br_check).is_err());
            drop(fs::write(linked_det.join(".git"), "malformed\n"));
            prop_assert!(find_active_worktree_for_branch(&linked_porc, &br_check).is_err());
            prop_assert_eq!(find_active_worktree_for_branch("worktree /bare.git\nbare\n", &br_check), Ok(None));
            drop(fs::write(main_det.join(".git/rebase-merge/head-name"), "detached HEAD\n"));
            drop(fs::write(
                main_det.join(".git/rebase-merge/update-refs"),
                format!("refs/heads/child\n{}\n{}\n", sha('b'), "0".repeat(40)),
            ));
            prop_assert_eq!(find_active_worktree_for_branch(&main_porc, &br_check), Ok(Some(main_det.to_string_lossy().into_owned())));
            drop(fs::write(main_det.join(".git/rebase-merge/update-refs"), "bad-update-ref\n"));
            prop_assert!(find_active_worktree_for_branch(&main_porc, &br_check).is_err());
            drop(fs::remove_file(main_det.join(".git/rebase-merge/update-refs")));
            drop(fs::create_dir_all(main_det.join(".git/rebase-merge/update-refs")));
            prop_assert!(find_active_worktree_for_branch(&main_porc, &br_check).is_err());
            drop(fs::remove_dir(main_det.join(".git/rebase-merge/update-refs")));
            drop(fs::write(main_det.join(".git/rebase-merge/head-name"), "malformed-head-name\n"));
            prop_assert!(find_active_worktree_for_branch(&main_porc, &br_check).is_err());
            prop_assert_eq!(parse_rebase_head_name("detached HEAD\n", "hn"), Ok(None));
            prop_assert_eq!(parse_rebase_head_name("refs/heads/x\n", "hn"), Ok(Some("refs/heads/x".to_owned())));
            for bad_hn in ["", "refs/heads/a\nrefs/heads/b\n", "invalid\n"] {
                prop_assert!(parse_rebase_head_name(bad_hn, "hn").is_err());
            }
            prop_assert!(parse_rebase_update_refs("", "ur").is_ok_and(|s| s.is_empty()));
            for bad_ur in [
                "refs/heads/a\nshort\n",
                &format!("bad\n{}\n{}\n", sha('a'), sha('b')),
                &format!("refs/heads/a\nbad\n{}\n", sha('b')),
                &format!("refs/heads/a\n{}\nbad\n", sha('a')),
            ] {
                prop_assert!(parse_rebase_update_refs(bad_ur, "ur").is_err());
            }
            for bad_wt in [
                "",
                "  \n",
                "worktree  \n",
                "worktree /a\nHEAD 1111111111111111111111111111111111111111\n",
                "worktree /a\nHEAD 1111111111111111111111111111111111111111\n\n",
                "worktree /a\nbranch refs/heads/main\nworktree /b\nbare\n",
                "worktree /a\nbranch main\n",
                "worktree /a\nbranch refs/heads/main\ndetached\n",
                "worktree /a\ndetached\nbranch refs/heads/main\n",
                "worktree /a\ndetached\nbare\n",
                "worktree /a\nbare\ndetached\n",
                "branch refs/heads/child\n",
                "detached\n",
                "bare\n",
                "prunable\n",
            ] {
                prop_assert!(find_active_worktree_for_branch(bad_wt, &br_check).is_err());
            }
        }
        // TaskEdge leading-dash refusal and PlanEditOutcome classification
        prop_assert!(parse_args(&[
            "child".to_owned(), "--onto=main".to_owned(), "--task=-x".to_owned(), "--dep=T-P".to_owned(), "--collapse".to_owned(),
        ]).is_err());
        prop_assert!(parse_args(&[
            "child".to_owned(), "--onto=main".to_owned(), "--task=T-C".to_owned(), "--dep=--help".to_owned(), "--collapse".to_owned(),
        ]).is_err());
        prop_assert!(
            classify_plan_edit_outcome(
                &Err(io::ErrorKind::PermissionDenied),
                &Ok(None),
                &TaskEdge::try_new(
                    TaskId::try_new("T-C".to_owned())
                        .map_err(|e| TestCaseError::fail(e.to_string()))?,
                    TaskId::try_new("T-P".to_owned())
                        .map_err(|e| TestCaseError::fail(e.to_string()))?,
                )
                .map_err(TestCaseError::fail)?,
            ) == PlanEditOutcome::Unverified
        );
        // parse_observed_probe_oid empty, valid, and malformed records
        let probe_ref = "refs/heads/dkubb/try/reparent-child-0123456789abcdef";
        let valid_ls = format!("{}\t{probe_ref}\n", sha('b'));
        prop_assert_eq!(parse_observed_probe_oid("", probe_ref), Ok(None));
        prop_assert!(parse_observed_probe_oid(&valid_ls, probe_ref).is_ok_and(|o| o.is_some()));
        for bad_ls in [
            format!("{}\t{probe_ref}\n{}\t{probe_ref}\n", sha('a'), sha('b')),
            "no-tab".to_owned(),
            format!("{}\trefs/heads/other\n", sha('a')),
            format!("not-sha\t{probe_ref}\n"),
        ] {
            prop_assert!(parse_observed_probe_oid(&bad_ls, probe_ref).is_err());
        }

        // format_outcome: Local, WhatIf, and Collapsed (Grandparent with/without TaskEdge & ParentPrefix)
        if let (Ok(br_n), Ok(pa_n), Ok(gp_n), Ok(rm_n), Ok(t_sha), Ok(h_sha), Ok(t_id), Ok(d_id)) = (
            GitBranchName::try_new(br),
            GitBranchName::try_new("parent".to_owned()),
            GitBranchName::try_new("main".to_owned()),
            GitRemoteName::try_new("origin".to_owned()),
            FullGitSha::try_new(sha('a')),
            FullGitSha::try_new(sha('b')),
            TaskId::try_new("T-A".to_owned()),
            TaskId::try_new("T-B".to_owned()),
        ) {
            let wf_ref = WhatIfRef::for_branch(&br_n);
            let o1 = super::TryReparentOutcome {
                branch: br_n.clone(),
                parent: pa_n.clone(),
                grandparent: gp_n.clone(),
                remote: rm_n.clone(),
                reparented_head: h_sha.clone(),
                commit_count: 1,
                stage: OutcomeStage::Local {
                    target_kind: ReparentTargetKind::GrandparentHead,
                    target_sha: t_sha.clone(),
                },
            };
            prop_assert!(format_outcome(&o1).contains("verified `"));
            let o_wif = super::TryReparentOutcome {
                stage: OutcomeStage::WhatIf {
                    target_kind: ReparentTargetKind::ForkPoint,
                    target_sha: t_sha.clone(),
                    what_if_ref: wf_ref.clone(),
                    what_if_ci: WhatIfCiState::Pending,
                },
                ..o1.clone()
            };
            prop_assert!(format_outcome(&o_wif).contains("what-if CI: pending"));
            let edge = TaskEdge::try_new(t_id, d_id).ok();
            let o2 = super::TryReparentOutcome {
                stage: OutcomeStage::Collapsed {
                    plan: CollapsePlan::PromoteOntoGrandparent {
                        target: GrandparentTarget::GrandparentHead(t_sha.clone()),
                        task_edge: edge,
                    },
                    what_if_ref: wf_ref.clone(),
                    rti_commits_verified: 1,
                    cleanup_warning: Some("stale lease".to_owned()),
                },
                ..o1.clone()
            };
            let s2 = format_outcome(&o2);
            prop_assert!(s2.contains("collapsed `"));
            prop_assert!(s2.contains("removed plan.yaml edge"));
            prop_assert!(s2.contains("cleanup warning: stale lease"));
            let o3 = super::TryReparentOutcome {
                stage: OutcomeStage::Collapsed {
                    plan: CollapsePlan::PromoteOntoParentPrefix { target_sha: t_sha },
                    what_if_ref: wf_ref,
                    rti_commits_verified: 1,
                    cleanup_warning: None,
                },
                ..o1
            };
            prop_assert!(format_outcome(&o3).contains("onto `parent` (parent-prefix)"));
        }
    }

    #[test]
    fn run_with_runner_exercises_stage1_bisect_what_if_ci_stage3_rti_and_collapse_paths(
        commit_count in 2usize..=4,
        base_ts in 1_700_000_000u64..1_700_050_000u64,
        src_ts_delta in 0u64..5,
    ) {
        let repo = Path::new("/tmp/repo");
        let owned = OwnedTempDir::create_exclusive_in(&std::env::temp_dir())
            .map_err(TestCaseError::fail)?;
        let wt = &owned;
        let wt_str = owned.worktree_dir().to_string_lossy().into_owned();
        let wt_target_dir = owned.worktree_dir().join("target").to_string_lossy().into_owned();
        let ls_missing_out = || {
            ScriptedReply::Output(CommandOutput {
                status_code: Some(2),
                stdout: String::new(),
                stderr: String::new(),
            })
        };
        let ref_missing_out = || {
            ScriptedReply::Output(CommandOutput {
                status_code: Some(1),
                stdout: String::new(),
                stderr: "\nhint: grafts deprecated\n".to_owned(),
            })
        };
        let gp_sha = sha('1');
        let pa_sha = sha('3');
        let br_sha = sha('4');
        let rep_sha = sha('5');
        let p1_sha = sha('6');
        let p2_sha = sha('7');
        let temp_ref_child = GitBranchName::try_new("child".to_owned())
            .ok()
            .map(|b| WhatIfRef::for_branch(&b))
            .map_or_default(|r| r.as_str().to_owned());

        let rules_json = json!([{
            "type": "required_status_checks",
            "parameters": {"required_status_checks": [{"context": "CI Gate"}]}
        }]).to_string();
        let ci_passed = json!({"total_count": 1, "check_runs": [{"id": 1, "name": "CI Gate", "status": "completed", "conclusion": "success", "check_suite": {"id": 9001}}]}).to_string();
        let ci_empty = json!({"total_count": 0, "check_runs": []}).to_string();
        let wd_empty = r#"[{"total_count":0,"workflow_runs":[]}]"#;
        let wd_ok = json!([{"total_count": 1, "workflow_runs": [{"id": 101, "run_number": 1, "run_attempt": 1, "event": "workflow_dispatch", "head_sha": rep_sha, "status": "completed", "conclusion": "success", "check_suite_id": 9001}]}]).to_string();

        let br_meta = format!("{br_sha}\x1fDev\x1fdev@example.com\x1f1700000010\n");
        let target_ts = "1700000000\n";

        // 0) Property-generated multi-commit paired two-invocation (--push-what-if -> --collapse) test:
        //    independently computes expected monotonic GIT_COMMITTER_DATE, asserts UTF-8 encoding flags,
        //    exact cherry-pick order, distinct Stage 3 SHAs ending at rep_sha inside worktree, and drain!
        let mut multi_meta = String::new();
        let mut commit_shas = Vec::new();
        let mut replayed_shas = Vec::new();
        let mut expected_dates = Vec::new();
        let mut prev_t = base_ts;
        for idx in 0..commit_count {
            let hex_ch = char::from(b'a' + u8::try_from(idx).unwrap_or(0));
            let c_sha = sha(hex_ch);
            let src_ts = base_ts.saturating_add(src_ts_delta);
            let rep_t = if src_ts > prev_t { src_ts } else { prev_t.saturating_add(1) };
            prev_t = rep_t;
            expected_dates.push(format!("@{rep_t} +0000"));
            let _ = writeln!(multi_meta, "{c_sha}\x1fDev\x1fdev@example.com\x1f{src_ts}");
            commit_shas.push(c_sha);
            if idx + 1 == commit_count {
                replayed_shas.push(rep_sha.clone());
            } else {
                let rep_ch = char::from(b'9' - u8::try_from(idx).unwrap_or(0));
                replayed_shas.push(sha(rep_ch));
            }
        }
        let target_ts_str = format!("{base_ts}\n");
        let clean_wt_dir = PropTempDir::new("clean-wt");
        drop(fs::create_dir_all(clean_wt_dir.path().join(".git")));
        let wt_clean_main = format!(
            "worktree {}\nHEAD 1111111111111111111111111111111111111111\nbranch refs/heads/main\n",
            clean_wt_dir.path().display()
        );
        let gh_url = "https://github.com/dkubb/symbiote.git\n";
        let mut r_inv1 = ScriptedRunner::new({
            let mut v = vec![
                ok_out("dkubb/symbiote"), ok_out(gh_url), ok_out(gh_url),
                ok_out(""), ok_out(&gp_sha), ok_out(&pa_sha), ls_missing_out(), ok_out(&br_sha), ok_out(""), ok_out(&gp_sha), ok_out(&multi_meta),
                ok_out(&target_ts_str), ok_out(""),
            ];
            for _ in 0..commit_count {
                v.push(ok_out(""));
            }
            v.extend([
                ok_out(&rep_sha), ok_out(""), ok_out(""),
                ok_out(&rules_json), ok_out(wd_empty), ok_out(&ci_empty), ok_out(""), ok_out(""), ok_out(""), ok_out(""),
            ]);
            v
        });
        let push_args_gen = vec!["child".to_owned(), "--onto=main".to_owned(), "--parent=parent".to_owned(), "--push-what-if".to_owned()];
        let out_inv1 = run_with_runner(repo, &push_args_gen, wt, "dc", &mut r_inv1);
        prop_assert!(out_inv1.is_ok() && r_inv1.is_drained());
        let inv1_picks = r_inv1.calls_with_prefix(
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
            ],
        );
        prop_assert_eq!(inv1_picks.len(), commit_count);
        let inv1_pick_shas: Vec<&str> =
            inv1_picks.iter().filter_map(|c| c.args.last().map(String::as_str)).collect();
        let expected_pick_shas: Vec<&str> = commit_shas.iter().map(String::as_str).collect();
        prop_assert_eq!(inv1_pick_shas, expected_pick_shas);
        let inv1_dates: Vec<String> = inv1_picks
            .iter()
            .filter_map(|c| c.envs.iter().find(|(k, _)| k == "GIT_COMMITTER_DATE").map(|(_, v)| v.clone()))
            .collect();
        prop_assert_eq!(&inv1_dates, &expected_dates);
        let inv1_fetches = r_inv1.calls_with_prefix("git", &["fetch", "--no-tags", "--refmap="]);
        let has_verified_fetch = inv1_fetches.iter().any(|c| {
            c.args.len() == 5
                && c.args[3].starts_with("__symbiote_verified_")
                && c.args[4] == "+refs/heads/main:refs/remotes/origin/main"
                && c.envs
                    .iter()
                    .any(|(_, v)| v == "url.https://github.com/dkubb/symbiote.git.insteadOf")
        });
        prop_assert!(has_verified_fetch);
        prop_assert!(r_inv1.has_call("git", &["rev-parse", "--verify", "refs/remotes/origin/main"]));
        prop_assert!(r_inv1.has_call("git", &["merge-base", "--is-ancestor", &pa_sha, &br_sha]));
        prop_assert_eq!(
            r_inv1.calls_with_prefix(
                "git",
                &["-c", "i18n.commitEncoding=UTF-8", "-c", "i18n.logOutputEncoding=UTF-8", "log"]
            ).len(),
            1
        );
        prop_assert_eq!(
            r_inv1.calls_with_prefix(
                "git",
                &["-c", "i18n.commitEncoding=UTF-8", "-c", "i18n.logOutputEncoding=UTF-8", "show"]
            ).len(),
            1
        );
        if let Ok(o1) = &out_inv1 {
            let ok_stage = matches!(
                &o1.stage,
                OutcomeStage::WhatIf { target_sha, what_if_ci: WhatIfCiState::Dispatched, .. }
                    if target_sha.as_str() == gp_sha.as_str()
            );
            prop_assert!(ok_stage);
            prop_assert_eq!(o1.commit_count, commit_count);
        }

        let mut r_inv2 = ScriptedRunner::new({
            let mut v = vec![
                not_sym_out(), ok_out(&wt_clean_main),
                ok_out("dkubb/symbiote"), ok_out(gh_url), ok_out(gh_url),
                ok_out(""), ok_out(&gp_sha), ok_out(&pa_sha), ls_missing_out(), ok_out(&br_sha), ok_out(""), ok_out(&gp_sha), ok_out(&multi_meta),
                ok_out(&target_ts_str), ok_out(""),
            ];
            for _ in 0..commit_count {
                v.push(ok_out(""));
            }
            v.extend([
                ok_out(&rep_sha), ok_out(""), ok_out(""),
                ok_out(&rules_json), ok_out(&wd_ok), ok_out(&ci_passed),
                ok_out(&format!("{}\n", replayed_shas.join("\n"))),
            ]);
            for _ in 0..commit_count {
                v.extend([ok_out(""), ok_out("")]); // checkout + cargo xtask rti <replayed_commit>
            }
            v.extend([ok_out(&rules_json), ok_out(&wd_ok), ok_out(&ci_passed)]);
            v.extend([not_sym_out(), ok_out(&wt_clean_main), ok_out(""), ok_out(""), ok_out("")]);
            v
        });
        let col_args_gen = vec!["child".to_owned(), "--onto=main".to_owned(), "--parent=parent".to_owned(), "--collapse".to_owned()];
        let out_inv2 = run_with_runner(repo, &col_args_gen, wt, "dc", &mut r_inv2);
        prop_assert!(out_inv2.is_ok() && r_inv2.is_drained());
        let inv2_dates: Vec<String> = r_inv2
            .calls_with_prefix("git", &["-c", "commit.gpgsign=false"])
            .iter()
            .filter_map(|c| c.envs.iter().find(|(k, _)| k == "GIT_COMMITTER_DATE").map(|(_, v)| v.clone()))
            .collect();
        prop_assert_eq!(&inv2_dates, &inv1_dates);
        let s3_checkouts = r_inv2.calls_with_prefix("git", &["checkout", "--detach"]);
        prop_assert_eq!(s3_checkouts.len(), commit_count);
        for (idx, r_sha) in replayed_shas.iter().enumerate() {
            prop_assert_eq!(s3_checkouts[idx].cwd.as_path(), owned.worktree_dir());
            prop_assert_ne!(s3_checkouts[idx].cwd.as_path(), repo);
            prop_assert_eq!(s3_checkouts[idx].args.as_slice(), ["checkout", "--detach", r_sha.as_str()]);
            prop_assert!(r_inv2.has_call("cargo", &["xtask", "rti", r_sha]));
        }
        prop_assert_eq!(replayed_shas.last().map(String::as_str), Some(rep_sha.as_str()));
        prop_assert!(r_inv2.has_call("git", &["update-ref", "--no-deref", "refs/heads/child", &rep_sha, &br_sha]));
        let lease_arg = format!("--force-with-lease=refs/heads/{temp_ref_child}:{rep_sha}");
        let del_refspec = format!(":refs/heads/{temp_ref_child}");
        prop_assert_eq!(r_inv2.verified_push_count(&lease_arg, &del_refspec), 1);
        prop_assert_eq!(r_inv2.calls_with_prefix("git", &["worktree", "add"]).len(), 1);
        prop_assert_eq!(r_inv2.calls_with_prefix("git", &["worktree", "remove", "--force", &wt_str]).len(), 1);

        // 1) Happy local-only run via PR-inferred parent + remote parent fallback + run_and_print!
        let mut r1 = ScriptedRunner::new(vec![
            ok_out("parent\n"),     // gh pr view baseRefName
            ok_out("https://x"),    // git remote get-url origin
            ok_out(""),             // git fetch grandparent
            ok_out(&gp_sha),        // rev-parse refs/remotes/origin/main
            ref_missing_out(),      // rev-parse --quiet refs/heads/parent (local miss)
            ok_out(&pa_sha),        // git ls-remote --exit-code parent exists
            ok_out(""),             // git fetch parent
            ok_out(&pa_sha),        // rev-parse refs/remotes/origin/parent
            ok_out(&br_sha),        // rev-parse refs/heads/child
            ok_out(""),             // merge-base --is-ancestor parent child
            ok_out(&gp_sha),        // merge-base == gp_sha
            ok_out(&br_meta),       // log parent..child metadata
            ok_out(target_ts),      // show -s --format=%ct target
            ok_out(""),             // worktree add
            ok_out(""),             // cherry-pick
            ok_out(&rep_sha),       // rev-parse HEAD
            ok_out(""),             // cargo xtask check
            ok_out(""),             // cargo xtask test
            ok_out(""),             // worktree remove
        ]);
        let res1 = run_and_print(repo, &["child".to_owned(), "--onto=main".to_owned()], wt, "dag-chart", &mut r1);
        prop_assert!(res1.is_ok() && r1.is_drained());
        let test_calls = r1.calls_with_prefix("cargo", &["xtask", "test"]);
        prop_assert_eq!(test_calls.len(), 1);
        prop_assert_eq!(test_calls[0].cwd.as_path(), owned.worktree_dir());
        prop_assert_eq!(&test_calls[0].envs, &vec![("CARGO_TARGET_DIR".to_owned(), wt_target_dir)]);
        // Error path of run_and_print on ScriptedRunner so one monomorphization covers both Ok and Err
        let mut r1_err = ScriptedRunner::new(Vec::new());
        prop_assert!(run_and_print(repo, &["--bad".to_owned()], wt, "dag-chart", &mut r1_err).is_err());

        // Local-only dry run without configured remote + parent tip relation cases (Equal, RemoteAhead, LocalAhead, Diverged, None/None, ls-remote err, rev-parse err, is-ancestor err)
        let base_args = vec!["child".to_owned(), "--onto=main".to_owned(), "--parent=parent".to_owned()];
        let mut r_local_main = ScriptedRunner::new(vec![
            fail_out("no remote"),  // remote get-url fails
            fail_out("no ref"),     // rev-parse refs/remotes/origin/main fails -> fall back to refs/heads/main
            ok_out(&gp_sha),        // rev-parse refs/heads/main
            ref_missing_out(),      // rev-parse --quiet refs/heads/parent absent
            ok_out(&pa_sha),        // rev-parse --quiet refs/remotes/origin/parent
            ok_out(&br_sha), ok_out(""), ok_out(&gp_sha), ok_out(&br_meta),
            ok_out(target_ts), ok_out(""), ok_out(""), ok_out(&rep_sha), ok_out(""), ok_out(""), ok_out(""),
        ]);
        prop_assert!(run_with_runner(repo, &base_args, wt, "dc", &mut r_local_main).is_ok() && r_local_main.is_drained());
        let mut r_local_tracking = ScriptedRunner::new(vec![
            fail_out("no remote"),  // remote get-url fails
            ok_out(&gp_sha),        // rev-parse refs/remotes/origin/main succeeds without fetch
            ok_out(&pa_sha), ref_missing_out(), ok_out(&br_sha), ok_out(""), ok_out(&gp_sha), ok_out(&br_meta),
            ok_out(target_ts), ok_out(""), ok_out(""), ok_out(&rep_sha), ok_out(""), ok_out(""), ok_out(""),
        ]);
        prop_assert!(run_with_runner(repo, &base_args, wt, "dc", &mut r_local_tracking).is_ok() && r_local_tracking.is_drained());
        // Parent Equal, RemoteAhead, LocalAhead, Diverged, None/None, ls-remote err, quiet rev-parse err, is-ancestor err
        for (extra, expect_ok) in [
            (vec![ok_out(&pa_sha), ok_out(&pa_sha), ok_out(""), ok_out(&pa_sha), ok_out(&br_sha), ok_out(""), ok_out(&gp_sha), ok_out(&br_meta), ok_out(target_ts), ok_out(""), ok_out(""), ok_out(&rep_sha), ok_out(""), ok_out(""), ok_out("")], true),
            (vec![ok_out(&p1_sha), ok_out(&pa_sha), ok_out(""), ok_out(&pa_sha), ok_out(""), ok_out(&br_sha), ok_out(""), ok_out(&gp_sha), ok_out(&br_meta), ok_out(target_ts), ok_out(""), ok_out(""), ok_out(&rep_sha), ok_out(""), ok_out(""), ok_out("")], true),
            (vec![ok_out(&pa_sha), ok_out(&p1_sha), ok_out(""), ok_out(&p1_sha), ref_missing_out(), ok_out(""), ok_out(&br_sha), ok_out(""), ok_out(&gp_sha), ok_out(&br_meta), ok_out(target_ts), ok_out(""), ok_out(""), ok_out(&rep_sha), ok_out(""), ok_out(""), ok_out("")], true),
            (vec![ok_out(&p1_sha), ok_out(&p2_sha), ok_out(""), ok_out(&p2_sha), ref_missing_out(), ref_missing_out()], false),
            (vec![ref_missing_out(), ls_missing_out()], false),
            (vec![ok_out(&pa_sha), fail_out("ls-remote net err")], false),
            (vec![fail_out("corrupt ref")], false),
            (vec![ok_out(&p1_sha), ok_out(&p2_sha), ok_out(""), ok_out(&p2_sha), fail_out("anc1 err")], false),
            (vec![ok_out(&p1_sha), ok_out(&p2_sha), ok_out(""), ok_out(&p2_sha), ref_missing_out(), fail_out("anc2 err")], false),
            (vec![ok_out(&pa_sha), err_out("ls-remote spawn")], false),
            (vec![err_out("rev-parse spawn")], false),
            (vec![ok_out("not-a-sha")], false),
            (
                vec![ScriptedReply::Output(CommandOutput {
                    status_code: Some(128),
                    stdout: String::new(),
                    stderr: String::new(),
                })],
                false,
            ),
            (
                vec![
                    ok_out(&pa_sha),
                    ScriptedReply::Output(CommandOutput {
                        status_code: Some(2),
                        stdout: String::new(),
                        stderr: "fatal exit 2".to_owned(),
                    }),
                ],
                false,
            ),
            (
                vec![
                    ok_out(&p1_sha),
                    ok_out(&p2_sha),
                    ok_out(""),
                    ok_out(&p2_sha),
                    ScriptedReply::Output(CommandOutput {
                        status_code: Some(128),
                        stdout: String::new(),
                        stderr: String::new(),
                    }),
                ],
                false,
            ),
        ] {
            let mut s = vec![ok_out("https://x"), ok_out(""), ok_out(&gp_sha)];
            s.extend(extra);
            let mut r = ScriptedRunner::new(s);
            let res = run_with_runner(repo, &base_args, wt, "dc", &mut r);
            prop_assert_eq!(res.is_ok(), expect_ok);
            prop_assert!(r.is_drained());
        }
        let mut r_rem_spawn = ScriptedRunner::new(vec![err_out("spawn err")]);
        prop_assert!(run_with_runner(repo, &base_args, wt, "dc", &mut r_rem_spawn).is_err());
        let mut r_gp_fetch_err = ScriptedRunner::new(vec![ok_out("https://x"), fail_out("fetch err")]);
        prop_assert!(run_with_runner(repo, &base_args, wt, "dc", &mut r_gp_fetch_err).is_err());
        let mut r_no_local_gp = ScriptedRunner::new(vec![fail_out("no remote"), fail_out("no ref"), fail_out("no local")]);
        prop_assert!(run_with_runner(repo, &base_args, wt, "dc", &mut r_no_local_gp).is_err());
        let mut r_pa_fetch_err = ScriptedRunner::new(vec![
            ok_out("https://x"), ok_out(""), ok_out(&gp_sha), ref_missing_out(), ok_out(&pa_sha), fail_out("fetch parent err"),
        ]);
        prop_assert!(run_with_runner(repo, &base_args, wt, "dc", &mut r_pa_fetch_err).is_err());
        let mut r_pa_no_local_err = ScriptedRunner::new(vec![
            fail_out("no remote"), ok_out(&gp_sha), ref_missing_out(), fail_out("bad remote tracking"),
        ]);
        prop_assert!(run_with_runner(repo, &base_args, wt, "dc", &mut r_pa_no_local_err).is_err());

    }
}
