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
    BranchRollbackOutcome, CollapsePlan, CompleteCheckRuns, GrandparentTarget,
    LatestDispatchAttempt, OutcomeStage, OwnedTempDir, OwnedTempDirError, PlanEditOutcome,
    RtiCandidateRange, TaskEdge, TryReparentArgs, TryReparentMode, VerifiedProgress,
    WhatIfCheckVerdict, WhatIfRef, classify_plan_edit_outcome, count_plan_yaml_edge_matches,
    evaluate_what_if_check_runs, find_active_worktree_for_branch, format_outcome,
    next_deterministic_committer_timestamp, parse_args, parse_bisect_start,
    parse_observed_probe_oid, parse_rebase_head_name, parse_rebase_update_refs,
    parse_source_commit_metadata_lines, parse_unix_timestamp, resolve_dag_chart_bin,
    rollback_state_summary, run, run_and_print, run_with_runner, run_with_temp_root,
};
use crate::domain::{
    FullGitSha, GateKind, GitBranchName, GitRemoteName, ReparentTargetKind, TaskId, WhatIfCiState,
};
use crate::merge_pr::{CommandOutput, CommandRunner, SystemCommandRunner};

enum ScriptedReply {
    Output(CommandOutput),
    Error(String),
    Panic(&'static str),
    WriteAndOk(PathBuf, &'static str),
    WriteAndFail(PathBuf, &'static str, &'static str),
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
            Some(ScriptedReply::Panic(msg)) => std::panic::resume_unwind(Box::new(msg)),
            Some(ScriptedReply::WriteAndOk(path, content)) => {
                drop(fs::write(&path, content));
                Ok(CommandOutput {
                    status_code: Some(0),
                    stdout: String::new(),
                    stderr: String::new(),
                })
            }
            Some(ScriptedReply::WriteAndFail(path, content, stderr)) => {
                drop(fs::write(&path, content));
                Ok(CommandOutput {
                    status_code: Some(1),
                    stdout: String::new(),
                    stderr: stderr.to_owned(),
                })
            }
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
        let fp_sha = sha('2');
        let pa_sha = sha('3');
        let br_sha = sha('4');
        let rep_sha = sha('5');
        let p1_sha = sha('6');
        let p2_sha = sha('7');
        let p3_sha = sha('8');
        let temp_ref_child = GitBranchName::try_new("child".to_owned())
            .ok()
            .map(|b| WhatIfRef::for_branch(&b))
            .map_or_default(|r| r.as_str().to_owned());

        let rules_json = json!([{
            "type": "required_status_checks",
            "parameters": {"required_status_checks": [{"context": "CI Gate"}]}
        }]).to_string();
        let ci_passed = json!({"total_count": 1, "check_runs": [{"id": 1, "name": "CI Gate", "status": "completed", "conclusion": "success", "check_suite": {"id": 9001}}]}).to_string();
        let ci_failed = json!({"total_count": 1, "check_runs": [{"id": 1, "name": "CI Gate", "status": "completed", "conclusion": "failure", "check_suite": {"id": 9001}}]}).to_string();
        let ci_pending = json!({"total_count": 1, "check_runs": [{"id": 1, "name": "CI Gate", "status": "in_progress", "check_suite": {"id": 9001}}]}).to_string();
        let ci_empty = json!({"total_count": 0, "check_runs": []}).to_string();
        let wd_empty = r#"[{"total_count":0,"workflow_runs":[]}]"#;
        let wd_ok = json!([{"total_count": 1, "workflow_runs": [{"id": 101, "run_number": 1, "run_attempt": 1, "event": "workflow_dispatch", "head_sha": rep_sha, "status": "completed", "conclusion": "success", "check_suite_id": 9001}]}]).to_string();
        let wd_in_prog_rep = json!([{"total_count": 1, "workflow_runs": [{"id": 101, "run_number": 1, "run_attempt": 1, "event": "workflow_dispatch", "head_sha": rep_sha, "status": "in_progress", "conclusion": null, "check_suite_id": 9001}]}]).to_string();
        let wd_failed_rep = json!([{"total_count": 1, "workflow_runs": [{"id": 102, "run_number": 2, "run_attempt": 1, "event": "workflow_dispatch", "head_sha": rep_sha, "status": "completed", "conclusion": "failure", "check_suite_id": 9002}]}]).to_string();
        let ls_unmerged = || ok_out("100644 deadbeef 1\tf.rs\n");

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

        // 2) Parent inference errors: gh failure, invalid branch name, equal to child
        let mut r_gh_err = ScriptedRunner::new(vec![fail_out("no pr")]);
        let gh_err = run_with_runner(repo, &["child".to_owned(), "--onto=main".to_owned()], wt, "dc", &mut r_gh_err).err();
        prop_assert!(gh_err.as_deref().is_some_and(|e| e.contains("no pr")) && r_gh_err.is_drained());
        let mut r_bad_p = ScriptedRunner::new(vec![ok_out("bad..parent")]);
        let bad_p_err = run_with_runner(repo, &["child".to_owned(), "--onto=main".to_owned()], wt, "dc", &mut r_bad_p).err();
        prop_assert!(bad_p_err.as_deref().is_some_and(|e| e.contains("bad..parent") || e.contains("invalid")) && r_bad_p.is_drained());
        let mut r_eq_p = ScriptedRunner::new(vec![ok_out("child")]);
        let eq_p_err = run_with_runner(repo, &["child".to_owned(), "--onto=main".to_owned()], wt, "dc", &mut r_eq_p).err();
        prop_assert!(eq_p_err.as_deref().is_some_and(|e| e.contains("must differ from both")) && r_eq_p.is_drained());

        // 3) Empty branch commits beyond parent + early rev-parse/is-ancestor/merge-base/log failures
        let mut r_empty_br = ScriptedRunner::new(vec![
            ok_out("https://x"), ok_out(""), ok_out(&gp_sha), ok_out(&pa_sha), ls_missing_out(), ok_out(&br_sha), ok_out(""), ok_out(&gp_sha), ok_out(""),
        ]);
        let empty_br_err = run_with_runner(repo, &base_args, wt, "dc", &mut r_empty_br).err();
        prop_assert!(empty_br_err.as_deref().is_some_and(|e| e.contains("has no commits beyond parent")) && r_empty_br.is_drained());
        let mut r_anc_spawn = ScriptedRunner::new(vec![
            ok_out("https://x"), ok_out(""), ok_out(&gp_sha), ok_out(&pa_sha), ls_missing_out(), ok_out(&br_sha), err_out("anc spawn"),
        ]);
        let anc_spawn_err = run_with_runner(repo, &base_args, wt, "dc", &mut r_anc_spawn).err();
        prop_assert!(anc_spawn_err.as_deref().is_some_and(|e| e.contains("anc spawn")) && r_anc_spawn.is_drained());
        let mut r_anc_false = ScriptedRunner::new(vec![
            ok_out("https://x"), ok_out(""), ok_out(&gp_sha), ok_out(&pa_sha), ls_missing_out(), ok_out(&br_sha), ref_missing_out(),
        ]);
        let anc_false_err = run_with_runner(repo, &base_args, wt, "dc", &mut r_anc_false).err();
        prop_assert!(anc_false_err.as_deref().is_some_and(|e| e.contains("not an ancestor")) && r_anc_false.is_drained());
        for fail_idx in 0..6 {
            let mut seq = vec![ok_out("https://x"), ok_out(""), ok_out(&gp_sha), ok_out(&pa_sha), ls_missing_out(), ok_out(&br_sha), ok_out(""), ok_out(&gp_sha), ok_out(&br_meta)];
            if fail_idx == 1 {
                seq = vec![ok_out("https://x"), ok_out(""), ok_out(&gp_sha), ref_missing_out(), ok_out(&pa_sha), ok_out(""), fail_out("boom remote")];
            } else {
                let slot = if fail_idx == 0 { 2 } else { 3 + fail_idx };
                seq.truncate(slot + 1);
                seq[slot] = fail_out("boom");
            }
            let mut r = ScriptedRunner::new(seq);
            let err = run_with_runner(repo, &base_args, wt, "dc", &mut r).err();
            prop_assert!(err.as_deref().is_some_and(|e| e.contains("boom")) && r.is_drained());
        }

        // 4) Conflict on gp_head -> fallback to fork_point reuses worktree -> succeeds! Also conflict on both -> Err!
        let mut r_fp = ScriptedRunner::new(vec![
            ok_out("https://x"), ok_out(""), ok_out(&gp_sha), ok_out(&pa_sha), ls_missing_out(), ok_out(&br_sha), ok_out(""), ok_out(&fp_sha), ok_out(&br_meta),
            ok_out(target_ts), ok_out(""), fail_out("conflict"), ls_unmerged(), ok_out(""), // gp_head fails, aborts, keeps worktree
            ok_out(target_ts), ok_out(""), ok_out(""), ok_out(""), ok_out(&rep_sha), ok_out(""), ok_out(""), ok_out(""), // fork_point reuses worktree (checkout + clean)
        ]);
        let out_fp = run_with_runner(repo, &base_args, wt, "dc", &mut r_fp);
        prop_assert!(out_fp.is_ok() && r_fp.is_drained());
        let fp_aborts = r_fp.calls_with_prefix("git", &["cherry-pick", "--abort"]);
        prop_assert_eq!(fp_aborts.len(), 1);
        prop_assert_eq!(fp_aborts[0].cwd.as_path(), owned.worktree_dir());
        prop_assert_ne!(fp_aborts[0].cwd.as_path(), repo);
        if let Ok(o) = out_fp {
            let is_fp = matches!(
                o.stage,
                OutcomeStage::Local { target_kind: ReparentTargetKind::ForkPoint, .. }
            );
            prop_assert!(is_fp);
        }

        let mut r_both_conf = ScriptedRunner::new(vec![
            ok_out("https://x"), ok_out(""), ok_out(&gp_sha), ok_out(&pa_sha), ls_missing_out(), ok_out(&br_sha), ok_out(""), ok_out(&fp_sha), ok_out(&br_meta),
            ok_out(target_ts), ok_out(""), fail_out("c1"), ls_unmerged(), ok_out(""),
            ok_out(target_ts), ok_out(""), ok_out(""), fail_out("c2"), ls_unmerged(), ok_out(""),
            ok_out(""), // RAII drop removes worktree once
        ]);
        let both_err = run_with_runner(repo, &base_args, wt, "dc", &mut r_both_conf).err();
        prop_assert!(both_err.as_deref().is_some_and(|e| e.contains("fork-point")) && r_both_conf.is_drained());
        let both_aborts = r_both_conf.calls_with_prefix("git", &["cherry-pick", "--abort"]);
        prop_assert_eq!(both_aborts.len(), 2);
        prop_assert!(both_aborts.iter().all(|c| c.cwd.as_path() == owned.worktree_dir()));

        // 5) Stage 1 target ts err / bad ts / worktree add err / cherry-pick spawn err / rev-parse HEAD err / local check err / cargo spawn err / local test err
        let local_prefix = || vec![ok_out("https://x"), ok_out(""), ok_out(&gp_sha), ok_out(&pa_sha), ls_missing_out(), ok_out(&br_sha), ok_out(""), ok_out(&gp_sha), ok_out(&br_meta)];
        let mut s_ts_err = local_prefix();
        s_ts_err.push(fail_out("ts fail"));
        let mut r_ts_err = ScriptedRunner::new(s_ts_err);
        prop_assert!(run_with_runner(repo, &base_args, wt, "dc", &mut r_ts_err).is_err() && r_ts_err.is_drained());
        let mut s_ts_bad = local_prefix();
        s_ts_bad.push(ok_out("not-a-ts"));
        let mut r_ts_bad = ScriptedRunner::new(s_ts_bad);
        prop_assert!(run_with_runner(repo, &base_args, wt, "dc", &mut r_ts_bad).is_err() && r_ts_bad.is_drained());
        let mut s_wt_err = local_prefix();
        s_wt_err.extend([ok_out(target_ts), fail_out("wt add fail"), ok_out("")]);
        let mut r_wt_err = ScriptedRunner::new(s_wt_err);
        let wt_add_err = run_with_runner(repo, &base_args, wt, "dc", &mut r_wt_err).err();
        prop_assert!(wt_add_err.as_deref().is_some_and(|e| e.contains("wt add fail")) && r_wt_err.is_drained());
        prop_assert!(r_wt_err.has_call("git", &["worktree", "remove", "--force", &wt_str]));
        let mut s_cp_spawn = local_prefix();
        s_cp_spawn.extend([ok_out(target_ts), ok_out(""), err_out("spawn err"), ok_out("")]);
        let mut r_cp_spawn = ScriptedRunner::new(s_cp_spawn);
        prop_assert!(run_with_runner(repo, &base_args, wt, "dc", &mut r_cp_spawn).is_err());
        prop_assert!(r_cp_spawn.is_drained());
        let cp_calls = r_cp_spawn.calls_with_prefix("git", &["-c", "commit.gpgsign=false"]);
        prop_assert_eq!(cp_calls.len(), 1);
        prop_assert_eq!(
            &cp_calls[0].envs,
            &vec![
                ("GIT_COMMITTER_NAME".to_owned(), "Dev".to_owned()),
                ("GIT_COMMITTER_EMAIL".to_owned(), "dev@example.com".to_owned()),
                ("GIT_COMMITTER_DATE".to_owned(), "@1700000010 +0000".to_owned()),
            ]
        );
        // Panic unwind RAII Drop check: TempWorktreeGuard removes worktree during unwind
        let mut s_unwind = local_prefix();
        s_unwind.extend([ok_out(target_ts), ok_out(""), ScriptedReply::Panic("sim unwind"), ok_out("")]);
        let mut r_unwind = ScriptedRunner::new(s_unwind);
        let unwind_res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            drop(run_with_runner(repo, &base_args, wt, "dc", &mut r_unwind));
        }));
        prop_assert!(unwind_res.is_err() && r_unwind.is_drained());
        prop_assert_eq!(r_unwind.calls_with_prefix("git", &["worktree", "remove", "--force"]).len(), 1);
        let expect_err_drained =
            |script: Vec<ScriptedReply>, args: &[String], expected_substr: &str| -> Result<(), TestCaseError> {
                let mut r = ScriptedRunner::new(script);
                let err = run_with_runner(repo, args, wt, "dc", &mut r).err();
                prop_assert!(
                    err.as_deref().is_some_and(|e| e.contains(expected_substr)),
                    "expected `{expected_substr}` in {err:?}"
                );
                prop_assert!(r.is_drained(), "script runner not drained for `{expected_substr}`");
                Ok(())
            };
        let mut s_head_err = local_prefix();
        s_head_err.extend([ok_out(target_ts), ok_out(""), ok_out(""), fail_out("bad head"), ok_out("")]);
        expect_err_drained(s_head_err, &base_args, "bad head")?;
        let reject_out = |s: &str| {
            ScriptedReply::Output(CommandOutput {
                status_code: Some(3),
                stdout: String::new(),
                stderr: s.to_owned(),
            })
        };
        let outer_cargo_err_out = |s: &str| {
            ScriptedReply::Output(CommandOutput {
                status_code: Some(101),
                stdout: String::new(),
                stderr: s.to_owned(),
            })
        };
        let signal_out = |s: &str| {
            ScriptedReply::Output(CommandOutput {
                status_code: None,
                stdout: String::new(),
                stderr: s.to_owned(),
            })
        };
        let mut s_chk_fail = local_prefix();
        s_chk_fail.extend([ok_out(target_ts), ok_out(""), ok_out(""), ok_out(&rep_sha), reject_out("check fail"), ok_out("")]);
        expect_err_drained(s_chk_fail, &base_args, "check fail")?;
        let mut s_chk_infra = local_prefix();
        s_chk_infra.extend([ok_out(target_ts), ok_out(""), ok_out(""), ok_out(&rep_sha), signal_out("killed"), ok_out("")]);
        let mut r_chk_infra = ScriptedRunner::new(s_chk_infra);
        let chk_infra_err = run_with_runner(repo, &base_args, wt, "dc", &mut r_chk_infra).err();
        prop_assert!(chk_infra_err.as_deref().is_some_and(|e| e.contains("infrastructure error")) && r_chk_infra.is_drained());
        let mut s_chk_101 = local_prefix();
        s_chk_101.extend([ok_out(target_ts), ok_out(""), ok_out(""), ok_out(&rep_sha), outer_cargo_err_out("xtask build failed"), ok_out("")]);
        let mut r_chk_101 = ScriptedRunner::new(s_chk_101);
        let chk_101_err = run_with_runner(repo, &base_args, wt, "dc", &mut r_chk_101).err();
        prop_assert!(chk_101_err.as_deref().is_some_and(|e| e.contains("outer Cargo build")) && r_chk_101.is_drained());
        let mut s_chk_spawn = local_prefix();
        s_chk_spawn.extend([ok_out(target_ts), ok_out(""), ok_out(""), ok_out(&rep_sha), err_out("cargo spawn"), ok_out("")]);
        expect_err_drained(s_chk_spawn, &base_args, "cargo spawn")?;
        let mut s_tst_fail = local_prefix();
        s_tst_fail.extend([ok_out(target_ts), ok_out(""), ok_out(""), ok_out(&rep_sha), ok_out(""), fail_out("test fail"), ok_out("")]);
        expect_err_drained(s_tst_fail, &base_args, "test fail")?;
        let mut s_tst_spawn = local_prefix();
        s_tst_spawn.extend([ok_out(target_ts), ok_out(""), ok_out(""), ok_out(&rep_sha), ok_out(""), err_out("cargo test spawn"), ok_out("")]);
        let mut r_tst_spawn = ScriptedRunner::new(s_tst_spawn);
        prop_assert!(run_with_runner(repo, &base_args, wt, "dc", &mut r_tst_spawn).is_err() && r_tst_spawn.is_drained());
        // Fork-point timestamp read failure propagates cleanly through `try_stage1_replay`
        let s_fp_ts_err = vec![
            ok_out("https://x"), ok_out(""), ok_out(&gp_sha), ok_out(&pa_sha), ls_missing_out(), ok_out(&br_sha),
            ok_out(""), ok_out(&fp_sha), ok_out(&br_meta),
            ok_out(target_ts), ok_out(""), fail_out("gp conf"), ls_unmerged(), ok_out(""),
            fail_out("fp ts err"), ok_out(""),
        ];
        let mut r_fp_ts_err = ScriptedRunner::new(s_fp_ts_err);
        prop_assert!(run_with_runner(repo, &base_args, wt, "dc", &mut r_fp_ts_err).is_err() && r_fp_ts_err.is_drained());

        // 6) --bisect-parent-prefix: empty parent commits, no passing prefix, ForkPoint discovery, passing prefix, infra abort
        let mut bisect_args = base_args.clone();
        bisect_args.push("--bisect-parent-prefix".to_owned());
        // Empty unmerged parent commits after local check fails
        let mut s_b_empty = local_prefix();
        s_b_empty.extend([ok_out(target_ts), ok_out(""), ok_out(""), ok_out(&rep_sha), reject_out("chk fail"), ok_out(""), ok_out("")]);
        expect_err_drained(s_b_empty, &bisect_args, "No unmerged parent commits")?;
        // rev-list err
        let mut s_b_rl_err = local_prefix();
        s_b_rl_err.extend([ok_out(target_ts), ok_out(""), ok_out(""), ok_out(&rep_sha), reject_out("chk fail"), fail_out("rl fail"), ok_out("")]);
        expect_err_drained(s_b_rl_err, &bisect_args, "rl fail")?;
        // 2 parent commits: mid=1 fails check, lo=2 ends -> no passing prefix
        let two_parents = format!("{p1_sha}\n{p2_sha}\n");
        let mut s_b_none = local_prefix();
        s_b_none.extend([
            ok_out(target_ts), ok_out(""), ok_out(""), ok_out(&rep_sha), reject_out("chk fail"),
            ok_out(&two_parents),
            ok_out(target_ts), ok_out(""), ok_out(""), ok_out(""), ok_out(&rep_sha), reject_out("mid1 fail"),
            ok_out(""), // RAII drop
        ]);
        expect_err_drained(s_b_none, &bisect_args, "no passing prefix")?;
        // Bisect aborts immediately on check infrastructure error (signal None or exit 1)
        for infra_reply in [signal_out("sigkill"), fail_out("xtask tool err")] {
            let mut s_b_infra = local_prefix();
            s_b_infra.extend([
                ok_out(target_ts), ok_out(""), fail_out("gp conf"), ls_unmerged(), ok_out(""),
                ok_out(&p1_sha),
                ok_out(target_ts), ok_out(""), ok_out(""), ok_out(""), ok_out(&rep_sha), infra_reply,
                ok_out(""),
            ]);
            let mut r_b_infra = ScriptedRunner::new(s_b_infra);
            let err = run_with_runner(repo, &bisect_args, wt, "dc", &mut r_b_infra).err();
            prop_assert!(err.as_deref().is_some_and(|e| e.contains("infrastructure error")) && r_b_infra.is_drained());
        }
        // Grandparent head check fails (exit 2), ForkPoint (index 0 in bisect) passes -> discovers ForkPoint!
        let s_b_fp = vec![
            ok_out("https://x"), ok_out(""), ok_out(&gp_sha), ok_out(&pa_sha), ls_missing_out(), ok_out(&br_sha),
            ok_out(""), ok_out(&fp_sha), ok_out(&br_meta),
            ok_out(target_ts), ok_out(""), ok_out(""), ok_out(&rep_sha), reject_out("gp head broke"),
            ok_out(&p1_sha),
            // Candidates [0: fp_sha, 1: p1_sha]: mid=1 passes, mid=0 passes -> selects ForkPoint!
            ok_out(target_ts), ok_out(""), ok_out(""), ok_out(""), ok_out(&rep_sha), ok_out(""),
            ok_out(target_ts), ok_out(""), ok_out(""), ok_out(""), ok_out(&rep_sha), ok_out(""),
            ok_out(target_ts), ok_out(""), ok_out(""), ok_out(""), ok_out(&rep_sha), ok_out(""),
            ok_out(""),
        ];
        let mut r_b_fp = ScriptedRunner::new(s_b_fp);
        let b_fp_res = run_with_runner(repo, &bisect_args, wt, "dc", &mut r_b_fp);
        let is_fp = matches!(
            b_fp_res,
            Ok(ref o) if matches!(
                &o.stage,
                OutcomeStage::Local { target_kind: ReparentTargetKind::ForkPoint, target_sha }
                    if target_sha.as_str() == fp_sha.as_str()
            )
        );
        prop_assert!(is_fp && r_b_fp.is_drained());
        // 3 parent commits: mid=1 (p2) fails check -> lo=2, mid=2 (p3) passes -> kills `hi - lo` -> `hi + lo` mutant!
        let three_parents = format!("{p1_sha}\n{p2_sha}\n{p3_sha}\n");
        let mut s_b3_ok = local_prefix();
        s_b3_ok.extend([
            ok_out(target_ts), ok_out(""), fail_out("gp conf"), ls_unmerged(), ok_out(""),
            ok_out(&three_parents),
            ok_out(target_ts), ok_out(""), ok_out(""), ok_out(""), ok_out(&rep_sha), reject_out("p2 fail"),
            ok_out(target_ts), ok_out(""), ok_out(""), ok_out(""), ok_out(&rep_sha), ok_out(""),
            ok_out(target_ts), ok_out(""), ok_out(""), ok_out(""), ok_out(&rep_sha), ok_out(""),
            ok_out(""), // RAII drop
        ]);
        let mut r_b3 = ScriptedRunner::new(s_b3_ok);
        let b3_res = run_with_runner(repo, &bisect_args, wt, "dc", &mut r_b3);
        prop_assert!(b3_res.is_ok() && r_b3.is_drained());
        if let Ok(o) = b3_res {
            let is_p3 = matches!(
                &o.stage,
                OutcomeStage::Local { target_kind: ReparentTargetKind::ParentPrefix, target_sha }
                    if target_sha.as_str() == p3_sha.as_str()
            );
            prop_assert!(is_p3);
        }
        prop_assert_eq!(r_b3.calls_with_prefix("git", &["worktree", "add"]).len(), 1);
        prop_assert!(r_b3.has_call("git", &["clean", "-fdx", "-e", "/target"]));

        // 3 parent commits where BOTH P2 and P1 pass -> asserts P2 -> P1 -> P1 sequence and final P1 target!
        let mut s_b3_shorter = local_prefix();
        s_b3_shorter.extend([
            ok_out(target_ts), ok_out(""), fail_out("gp conf"), ls_unmerged(), ok_out(""),
            ok_out(&three_parents),
            ok_out(target_ts), ok_out(""), ok_out(""), ok_out(""), ok_out(&rep_sha), ok_out(""),
            ok_out(target_ts), ok_out(""), ok_out(""), ok_out(""), ok_out(&rep_sha), ok_out(""),
            ok_out(target_ts), ok_out(""), ok_out(""), ok_out(""), ok_out(&rep_sha), ok_out(""),
            ok_out(""), // RAII drop
        ]);
        let mut r_b3_shorter = ScriptedRunner::new(s_b3_shorter);
        let b3_shorter_res = run_with_runner(repo, &bisect_args, wt, "dc", &mut r_b3_shorter);
        prop_assert!(b3_shorter_res.is_ok() && r_b3_shorter.is_drained());
        let b3_co_targets: Vec<&str> = r_b3_shorter
            .calls_with_prefix("git", &["checkout", "--detach", "--force"])
            .iter()
            .filter_map(|c| c.args.last().map(String::as_str))
            .collect();
        prop_assert_eq!(b3_co_targets, vec![p2_sha.as_str(), p1_sha.as_str(), p1_sha.as_str()]);
        if let Ok(o) = b3_shorter_res {
            let is_p1 = matches!(
                &o.stage,
                OutcomeStage::Local { target_kind: ReparentTargetKind::ParentPrefix, target_sha }
                    if target_sha.as_str() == p1_sha.as_str()
            );
            prop_assert!(is_p1);
        }

        // ParentPrefix + task_edge refused before hosted CI / Stage 3 / mutation
        let mut bisect_edge_args = bisect_args.clone();
        bisect_edge_args.extend(["--collapse".to_owned(), "--task=T-C".to_owned(), "--dep=T-P".to_owned()]);
        let mut s_b_edge = vec![
            not_sym_out(), ok_out(&wt_clean_main), ok_out(""), ok_out("dag-chart 0.1.0\n"),
            ok_out("dkubb/symbiote"), ok_out(gh_url), ok_out(gh_url),
        ];
        s_b_edge.extend([
            ok_out(""), ok_out(&gp_sha), ok_out(&pa_sha), ls_missing_out(), ok_out(&br_sha), ok_out(""), ok_out(&gp_sha), ok_out(&br_meta),
            ok_out(target_ts), ok_out(""), fail_out("gp conf"), ls_unmerged(), ok_out(""),
            ok_out(&p1_sha),
            ok_out(target_ts), ok_out(""), ok_out(""), ok_out(""), ok_out(&rep_sha), ok_out(""),
            ok_out(target_ts), ok_out(""), ok_out(""), ok_out(""), ok_out(&rep_sha), ok_out(""),
            ok_out(""),
        ]);
        let mut r_b_edge = ScriptedRunner::new(s_b_edge);
        let b_edge_err = run_with_runner(repo, &bisect_edge_args, wt, "dc", &mut r_b_edge).err();
        prop_assert!(b_edge_err.as_deref().is_some_and(|e| e.contains("still requires parent prefix")));
        prop_assert!(r_b_edge.is_drained() && r_b_edge.calls_with_prefix("gh", &["api"]).is_empty());

        // 2 parent commits: mid=1 passes check (hi=1), mid=0 conflicts (lo=1) -> replay best & test passes!
        let mut s_b_ok = local_prefix();
        s_b_ok.extend([
            ok_out(target_ts), ok_out(""), fail_out("gp conf"), ls_unmerged(), ok_out(""),
            ok_out(&two_parents),
            ok_out(target_ts), ok_out(""), ok_out(""), ok_out(""), ok_out(&rep_sha), ok_out(""),
            ok_out(target_ts), ok_out(""), ok_out(""), fail_out("p1 conf"), ls_unmerged(), ok_out(""),
            ok_out(target_ts), ok_out(""), ok_out(""), ok_out(""), ok_out(&rep_sha), ok_out(""),
            ok_out(""), // RAII drop
        ]);
        let b_res = run_with_runner(repo, &bisect_args, wt, "dc", &mut ScriptedRunner::new(s_b_ok));
        prop_assert!(b_res.is_ok());
        if let Ok(o) = b_res {
            let is_pp = matches!(
                o.stage,
                OutcomeStage::Local { target_kind: ReparentTargetKind::ParentPrefix, .. }
            );
            prop_assert!(is_pp);
        }
        // Bisect final replay conflict + bisect final test failure + bisect checkout/clean reuse errors
        let mut s_b_final_conf = local_prefix();
        s_b_final_conf.extend([
            ok_out(target_ts), ok_out(""), fail_out("gp conf"), ls_unmerged(), ok_out(""),
            ok_out(&p1_sha),
            ok_out(target_ts), ok_out(""), ok_out(""), ok_out(""), ok_out(&rep_sha), ok_out(""),
            ok_out(target_ts), ok_out(""), ok_out(""), fail_out("final conf"), ls_unmerged(), ok_out(""),
            ok_out(""),
        ]);
        expect_err_drained(s_b_final_conf, &bisect_args, "failed to replay cleanly")?;
        let mut s_b_final_tst = local_prefix();
        s_b_final_tst.extend([
            ok_out(target_ts), ok_out(""), fail_out("gp conf"), ls_unmerged(), ok_out(""),
            ok_out(&p1_sha),
            ok_out(target_ts), ok_out(""), ok_out(""), ok_out(""), ok_out(&rep_sha), ok_out(""),
            ok_out(target_ts), ok_out(""), ok_out(""), ok_out(""), ok_out(&rep_sha), fail_out("final test fail"),
            ok_out(""),
        ]);
        expect_err_drained(s_b_final_tst, &bisect_args, "final test fail")?;
        let mut s_b_co_err = local_prefix();
        s_b_co_err.extend([
            ok_out(target_ts), ok_out(""), fail_out("gp conf"), ls_unmerged(), ok_out(""),
            ok_out(&p1_sha),
            ok_out(target_ts), fail_out("co err"),
            ok_out(""),
        ]);
        expect_err_drained(s_b_co_err, &bisect_args, "co err")?;
        let mut s_b_clean_err = local_prefix();
        s_b_clean_err.extend([
            ok_out(target_ts), ok_out(""), fail_out("gp conf"), ls_unmerged(), ok_out(""),
            ok_out(&p1_sha),
            ok_out(target_ts), ok_out(""), fail_out("clean err"),
            ok_out(""),
        ]);
        expect_err_drained(s_b_clean_err, &bisect_args, "clean err")?;

        // 7) --push-what-if paths: remote verification, paginated rules, Empty, Pending, Failed, Passed, plus API errors
        let mut wif_args = base_args.clone();
        wif_args.push("--push-what-if".to_owned());
        // Mismatched GitHub repo and distinct fetch/push URLs fail closed before fetch/push
        let mut r_fork = ScriptedRunner::new(vec![
            ok_out("dkubb/symbiote"),
            ok_out("https://github.com/other/fork.git\n"),
            ok_out("https://github.com/other/fork.git\n"),
        ]);
        let fork_err = run_with_runner(repo, &wif_args, wt, "dc", &mut r_fork).err();
        prop_assert!(fork_err.as_deref().is_some_and(|e| e.contains("does not match GitHub repository")));
        prop_assert!(r_fork.is_drained() && r_fork.calls_with_prefix("git", &["fetch"]).is_empty());
        let mut r_pushurl = ScriptedRunner::new(vec![
            ok_out("dkubb/symbiote"),
            ok_out(gh_url),
            ok_out("https://github.com/other/fork.git\n"),
        ]);
        let pushurl_err = run_with_runner(repo, &wif_args, wt, "dc", &mut r_pushurl).err();
        prop_assert!(pushurl_err.as_deref().is_some_and(|e| e.contains("differs from push URL")));
        prop_assert!(r_pushurl.is_drained() && r_pushurl.calls_with_prefix("git", &["fetch"]).is_empty());

        let stage2_prefix = || {
            vec![
                ok_out("dkubb/symbiote"), ok_out(gh_url), ok_out(gh_url),
                ok_out(""), ok_out(&gp_sha), ok_out(&pa_sha), ls_missing_out(), ok_out(&br_sha), ok_out(""), ok_out(&gp_sha), ok_out(&br_meta),
                ok_out(target_ts), ok_out(""), ok_out(""), ok_out(&rep_sha), ok_out(""), ok_out(""),
            ]
        };
        // Paginated branch rules: page 2 introduces extra required check -> Pending
        let two_page_rules = format!(
            "{rules_json}\n{}",
            json!([{"type": "required_status_checks", "parameters": {"required_status_checks": [{"context": "Page2 Check"}]}}])
        );
        let mut s_page2 = stage2_prefix();
        s_page2.extend([ok_out(&two_page_rules), ok_out(&wd_ok), ok_out(&ci_passed), ok_out("")]);
        let mut r_page2 = ScriptedRunner::new(s_page2);
        let o_page2 = run_with_runner(repo, &wif_args, wt, "dc", &mut r_page2);
        let is_page2_pending = matches!(
            o_page2,
            Ok(ref o) if matches!(o.stage, OutcomeStage::WhatIf { what_if_ci: WhatIfCiState::Pending, .. })
        );
        prop_assert!(is_page2_pending && r_page2.is_drained());
        prop_assert!(r_page2.has_call(
            "gh",
            &[
                "api",
                "--paginate",
                "--hostname",
                "github.com",
                "repos/dkubb/symbiote/rules/branches/main?per_page=100",
            ],
        ));
        // Empty -> ls-remote + lease-guarded push + workflow run -> Dispatched
        let mut s_empty = stage2_prefix();
        s_empty.extend([ok_out(&rules_json), ok_out(wd_empty), ok_out(&ci_empty), ok_out(""), ok_out(""), ok_out(""), ok_out("")]);
        let mut r_we = ScriptedRunner::new(s_empty);
        let o_we = run_with_runner(repo, &wif_args, wt, "dc", &mut r_we);
        prop_assert!(o_we.is_ok() && r_we.is_drained());
        let empty_lease = format!("--force-with-lease=refs/heads/{temp_ref_child}:");
        let push_refspec = format!("{rep_sha}:refs/heads/{temp_ref_child}");
        prop_assert_eq!(r_we.verified_push_count(&empty_lease, &push_refspec), 1);
        // Hosted `gh pr view` passes `--repo <nwo>` when `--parent` is omitted
        let mut s_hosted_pr = vec![
            ok_out("dkubb/symbiote"), ok_out(gh_url), ok_out(gh_url),
            ok_out("parent\n"),
            ok_out(""), ok_out(&gp_sha), ok_out(&pa_sha), ls_missing_out(), ok_out(&br_sha), ok_out(""), ok_out(&gp_sha),
            ok_out(&br_meta), ok_out(target_ts), ok_out(""), ok_out(""), ok_out(&rep_sha), ok_out(""), ok_out(""),
            ok_out(&rules_json), ok_out(&wd_ok), ok_out(&ci_passed), ok_out(""),
        ];
        let mut r_hosted_pr = ScriptedRunner::new(std::mem::take(&mut s_hosted_pr));
        let hosted_pr_args: Vec<String> = ["child", "--onto", "main", "--push-what-if"]
            .iter()
            .map(|s| (*s).to_owned())
            .collect();
        prop_assert!(run_with_runner(repo, &hosted_pr_args, wt, "dc", &mut r_hosted_pr).is_ok() && r_hosted_pr.is_drained());
        prop_assert!(r_hosted_pr.has_call("gh", &["pr", "view", "child", "--repo", "github.com/dkubb/symbiote", "--json", "baseRefName", "--jq", ".baseRefName"]));
        // Green CI under --push-what-if -> WhatIfCiState::Passed (zero push, zero workflow run, formatted output)
        let mut s_pass = stage2_prefix();
        s_pass.extend([ok_out(&rules_json), ok_out(&wd_ok), ok_out(&ci_passed), ok_out("")]);
        let mut r_wpass = ScriptedRunner::new(s_pass);
        let o_wpass = run_with_runner(repo, &wif_args, wt, "dc", &mut r_wpass);
        let is_wpass = matches!(
            o_wpass,
            Ok(ref o) if matches!(o.stage, OutcomeStage::WhatIf { what_if_ci: WhatIfCiState::Passed, .. })
                && format_outcome(o).contains("what-if CI: passed")
        );
        prop_assert!(
            is_wpass
                && r_wpass.is_drained()
                && r_wpass.calls_with_prefix("git", &["push"]).is_empty()
                && r_wpass.calls_with_prefix("gh", &["workflow"]).is_empty()
        );
        // Pending rows -> exact WhatIfCiState::Pending + drained + zero push!
        let ci_mc_skipped = json!({"total_count": 1, "check_runs": [{"id": 1, "name": "Merge Conflict Gate", "status": "completed", "conclusion": "skipped", "check_suite": {"id": 9001}}]}).to_string();
        let wd_runs_ok = json!([{"total_count": 1, "workflow_runs": [{"id": 1, "run_number": 1, "run_attempt": 1, "event": "workflow_dispatch", "head_sha": rep_sha, "status": "completed", "conclusion": "success", "check_suite_id": 9001}]}]).to_string();
        let ci_helper_only = json!({"total_count": 1, "check_runs": [{"id": 1, "name": "Fail-Fast Cancel (CI Gate)", "status": "completed", "conclusion": "skipped", "check_suite": {"id": 9001}}]}).to_string();
        let ci_mixed_suite = json!({"total_count": 2, "check_runs": [
            {"id": 1, "name": "External Lint", "status": "completed", "conclusion": "success", "check_suite": {"id": 7777}},
            {"id": 2, "name": "Merge Conflict Gate", "status": "completed", "conclusion": "skipped", "check_suite": {"id": 9001}}
        ]}).to_string();
        for (rules_rep, wd_rep, checks_rep) in [
            (rules_json.as_str(), wd_in_prog_rep.as_str(), ci_pending.as_str()),
            (rules_json.as_str(), wd_runs_ok.as_str(), ci_mc_skipped.as_str()),
            ("[]", wd_runs_ok.as_str(), ci_helper_only.as_str()),
            ("[]", wd_runs_ok.as_str(), ci_mixed_suite.as_str()),
        ] {
            let mut s_p = stage2_prefix();
            s_p.extend([ok_out(rules_rep), ok_out(wd_rep), ok_out(checks_rep), ok_out("")]);
            let mut r_p = ScriptedRunner::new(s_p);
            let o_p = run_with_runner(repo, &wif_args, wt, "dc", &mut r_p);
            let is_pending = matches!(
                o_p,
                Ok(ref o) if matches!(o.stage, OutcomeStage::WhatIf { what_if_ci: WhatIfCiState::Pending, .. })
            );
            prop_assert!(
                is_pending
                    && r_p.is_drained()
                    && r_p.calls_with_prefix("git", &["push"]).is_empty()
            );
        }
        // Workflow dispatch runs API failure and invalid JSON fail closed before check-runs fetch
        let mut s_wd_err = stage2_prefix();
        s_wd_err.extend([ok_out(&rules_json), fail_out("wd err"), ok_out("")]);
        expect_err_drained(s_wd_err, &wif_args, "wd err")?;
        let mut s_wd_bad = stage2_prefix();
        s_wd_bad.extend([ok_out(&rules_json), ok_out("{bad"), ok_out("")]);
        expect_err_drained(s_wd_bad, &wif_args, "workflow_dispatch runs JSON")?;
        // Failed under --push-what-if -> observes distinct stale remote OID (`old_probe_sha` != `rep_sha`),
        // re-pushes with that exact lease, and re-dispatches CI!
        let old_probe_sha = sha('0');
        prop_assert_ne!(&old_probe_sha, &rep_sha);
        let distinct_lease_arg = format!("--force-with-lease=refs/heads/{temp_ref_child}:{old_probe_sha}");
        let existing_probe_line = format!("{old_probe_sha}\trefs/heads/{temp_ref_child}\n");
        let mut s_fail_retry = stage2_prefix();
        s_fail_retry.extend([ok_out(&rules_json), ok_out(&wd_ok), ok_out(&ci_failed), ok_out(&existing_probe_line), ok_out(""), ok_out(""), ok_out("")]);
        let mut r_wf = ScriptedRunner::new(s_fail_retry);
        let o_wf = run_with_runner(repo, &wif_args, wt, "dc", &mut r_wf);
        prop_assert!(o_wf.is_ok() && r_wf.is_drained());
        if let Ok(o) = o_wf {
            let is_dispatched = matches!(
                o.stage,
                OutcomeStage::WhatIf { what_if_ci: WhatIfCiState::Dispatched, .. }
            );
            prop_assert!(is_dispatched);
        }
        prop_assert_eq!(r_wf.verified_push_count(&distinct_lease_arg, &push_refspec), 1);
        prop_assert!(r_wf.has_call("gh", &["workflow", "run", "ci.yml", "--repo", "github.com/dkubb/symbiote", "--ref", &temp_ref_child]));
        // Failed under --push-what-if where re-push errors -> Err
        let mut s_fail_retry_err = stage2_prefix();
        s_fail_retry_err.extend([ok_out(&rules_json), ok_out(&wd_ok), ok_out(&ci_failed), ok_out(""), fail_out("push fail"), ok_out("")]);
        let mut r_fail_retry_err = ScriptedRunner::new(s_fail_retry_err);
        prop_assert!(run_with_runner(repo, &wif_args, wt, "dc", &mut r_fail_retry_err).is_err() && r_fail_retry_err.is_drained());
        // Early repo view failure and verified remote fetch/ls-remote errors before worktree
        let mut r_no_repo = ScriptedRunner::new(vec![fail_out("no repo")]);
        prop_assert!(run_with_runner(repo, &wif_args, wt, "dc", &mut r_no_repo).is_err() && r_no_repo.is_drained());
        let mut r_vfetch_err = ScriptedRunner::new(vec![
            ok_out("dkubb/symbiote"),
            ok_out(gh_url),
            ok_out(gh_url),
            fail_out("verified fetch fail"),
        ]);
        prop_assert!(run_with_runner(repo, &wif_args, wt, "dc", &mut r_vfetch_err).is_err() && r_vfetch_err.is_drained());
        let mut r_vls_err = ScriptedRunner::new(vec![
            ok_out("dkubb/symbiote"),
            ok_out(gh_url),
            ok_out(gh_url),
            ok_out(""),
            ok_out(&gp_sha),
            ok_out(&pa_sha),
            err_out("verified ls-remote spawn err"),
        ]);
        prop_assert!(run_with_runner(repo, &wif_args, wt, "dc", &mut r_vls_err).is_err() && r_vls_err.is_drained());
        // API & publish errors (branch rules, check runs, bad json, ls-remote err, push err, workflow err)
        for bad_step in 0usize..6 {
            let mut s = stage2_prefix();
            let mut tail = match bad_step {
                0 => vec![fail_out("no rules")],
                1 => vec![ok_out(&rules_json), ok_out(wd_empty), fail_out("no checks")],
                2 => vec![ok_out(&rules_json), ok_out(wd_empty), ok_out("{bad")],
                3 => vec![ok_out(&rules_json), ok_out(wd_empty), ok_out(&ci_empty), fail_out("ls err")],
                4 => vec![ok_out(&rules_json), ok_out(wd_empty), ok_out(&ci_empty), ok_out(""), fail_out("push fail")],
                _ => vec![ok_out(&rules_json), ok_out(wd_empty), ok_out(&ci_empty), ok_out(""), ok_out(""), fail_out("wf fail")],
            };
            tail.push(ok_out("")); // worktree remove
            s.extend(tail);
            let mut r = ScriptedRunner::new(s);
            prop_assert!(run_with_runner(repo, &wif_args, wt, "dc", &mut r).is_err() && r.is_drained());
        }

        // 8) --collapse paths with pre-worktree guards, re-verified guards, post-promotion check, and rollback
        let wt_clean = wt_clean_main.as_str();
        let col_guards = |with_edge: bool| {
            let mut g = vec![not_sym_out(), ok_out(wt_clean)];
            if with_edge {
                g.extend([ok_out(""), ok_out("dag-chart 0.1.0\n")]);
            }
            g
        };
        let col_prefix = |with_edge: bool| {
            let mut v = col_guards(with_edge);
            v.extend(stage2_prefix());
            v
        };
        let mut col_args = base_args.clone();
        col_args.push("--collapse".to_owned());
        // Collapse fails closed on mismatched remote repo before fetch/worktree
        let mut sc_fork = col_guards(false);
        sc_fork.extend([
            ok_out("dkubb/symbiote"),
            ok_out("https://github.com/other/fork.git\n"),
            ok_out("https://github.com/other/fork.git\n"),
        ]);
        let mut r_cfork = ScriptedRunner::new(sc_fork);
        let cfork_err = run_with_runner(repo, &col_args, wt, "dc", &mut r_cfork).err();
        prop_assert!(cfork_err.as_deref().is_some_and(|e| e.contains("does not match GitHub repository")) && r_cfork.is_drained());
        // RtiCandidateRange::try_new enforces non-empty/count/distinct/target-exclusion/terminal invariants BEFORE RTI
        {
            let gp_tok = FullGitSha::try_new(gp_sha.clone()).map_err(|e| TestCaseError::fail(e.to_string()))?;
            let h1_tok = FullGitSha::try_new(rep_sha.clone()).map_err(|e| TestCaseError::fail(e.to_string()))?;
            let h2_tok = FullGitSha::try_new(sha('e')).map_err(|e| TestCaseError::fail(e.to_string()))?;
            let range_ok = RtiCandidateRange::try_new(&gp_tok, h1_tok.clone(), vec![h1_tok.clone()], 1);
            prop_assert!(range_ok.as_ref().is_ok_and(|c| c.head() == &h1_tok && c.verified_count().get() == 1));
            prop_assert!(RtiCandidateRange::try_new(&gp_tok, h1_tok.clone(), Vec::new(), 1).is_err());
            prop_assert!(RtiCandidateRange::try_new(&gp_tok, h1_tok.clone(), vec![h1_tok.clone()], 2).is_err());
            prop_assert!(RtiCandidateRange::try_new(&gp_tok, h1_tok.clone(), vec![h1_tok.clone(), h1_tok.clone()], 2).is_err());
            prop_assert!(RtiCandidateRange::try_new(&gp_tok, h1_tok.clone(), vec![gp_tok.clone(), h1_tok.clone()], 2).is_err());
            prop_assert!(RtiCandidateRange::try_new(&gp_tok, h1_tok, vec![h2_tok], 1).is_err());
        }
        // Collapse with wrong terminal SHA in Stage 3 rev-list fails fast BEFORE invoking RTI and preserves probe
        let wrong_term_sha = sha('e');
        let mut sc_term = col_prefix(false);
        sc_term.extend([
            ok_out(&rules_json), ok_out(&wd_ok), ok_out(&ci_passed),
            ok_out(&wrong_term_sha),
            ok_out(""),
        ]);
        let mut r_cterm = ScriptedRunner::new(sc_term);
        let cterm_err = run_with_runner(repo, &col_args, wt, "dc", &mut r_cterm).err();
        prop_assert!(cterm_err.as_deref().is_some_and(|e| e.contains("terminal commit does not match")) && r_cterm.is_drained());
        prop_assert!(
            r_cterm.calls_with_prefix("cargo", &["xtask", "rti"]).is_empty()
                && r_cterm.calls_with_prefix("git", &["update-ref"]).is_empty()
                && r_cterm.calls_with_prefix("git", &["push"]).is_empty()
        );
        // Post-RTI hosted CI refresh: green -> pending blocks promotion and preserves remote probe ref
        let mut sc_refresh_pend = col_prefix(false);
        sc_refresh_pend.extend([
            ok_out(&rules_json), ok_out(&wd_ok), ok_out(&ci_passed),
            ok_out(&rep_sha), ok_out(""), ok_out(""),
            ok_out(&rules_json), ok_out(&wd_in_prog_rep), ok_out(&ci_pending),
            ok_out(""),
        ]);
        let mut r_cref = ScriptedRunner::new(sc_refresh_pend);
        let cref_err = run_with_runner(repo, &col_args, wt, "dc", &mut r_cref).err();
        prop_assert!(
            cref_err.as_deref().is_some_and(|e| e.contains("still pending") && e.contains("Preserving remote probe"))
                && r_cref.is_drained()
        );
        prop_assert!(r_cref.calls_with_prefix("git", &["update-ref"]).is_empty() && r_cref.calls_with_prefix("git", &["push"]).is_empty());
        // Post-RTI hosted CI refresh: green -> failed (cleanup ok & cleanup err) never claims "skipped Stage 3 RTI"
        for (del_reply, expect_sub) in [
            (ok_out(""), "aborted promotion after Stage 3 RTI and cleaned up"),
            (fail_out("lease err"), "aborted promotion after Stage 3 RTI, cleanup warning:"),
        ] {
            let mut sc_rf = col_prefix(false);
            sc_rf.extend([
                ok_out(&rules_json), ok_out(&wd_ok), ok_out(&ci_passed),
                ok_out(&rep_sha), ok_out(""), ok_out(""),
                ok_out(&rules_json), ok_out(&wd_failed_rep), ok_out(&ci_empty),
                del_reply,
                ok_out(""),
            ]);
            let mut r_rf = ScriptedRunner::new(sc_rf);
            let rf_err = run_with_runner(repo, &col_args, wt, "dc", &mut r_rf).err();
            prop_assert!(
                rf_err.as_deref().is_some_and(|e| e.contains(expect_sub) && !e.contains("skipped Stage 3 RTI"))
                    && r_rf.is_drained()
            );
        }
        // Post-RTI hosted CI refresh: green -> empty blocks promotion and preserves probe
        let mut sc_re = col_prefix(false);
        sc_re.extend([
            ok_out(&rules_json), ok_out(&wd_ok), ok_out(&ci_passed),
            ok_out(&rep_sha), ok_out(""), ok_out(""),
            ok_out(&rules_json), ok_out(wd_empty), ok_out(&ci_empty),
            ok_out(""),
        ]);
        let mut r_re = ScriptedRunner::new(sc_re);
        let re_err = run_with_runner(repo, &col_args, wt, "dc", &mut r_re).err();
        prop_assert!(
            re_err.as_deref().is_some_and(|e| e.contains("has not passed yet") && !e.contains("skipped Stage 3 RTI"))
                && r_re.is_drained()
                && r_re.calls_with_prefix("git", &["push"]).is_empty()
        );

        // Collapse CI query error fails closed and removes temp worktree without deleting probe
        let mut sc_qerr = col_prefix(false);
        sc_qerr.extend([fail_out("collapse rules fail"), ok_out("")]);
        let mut r_cqerr = ScriptedRunner::new(sc_qerr);
        let cqerr = run_with_runner(repo, &col_args, wt, "dc", &mut r_cqerr).err();
        prop_assert!(cqerr.as_deref().is_some_and(|e| e.contains("collapse rules fail")) && r_cqerr.is_drained());
        prop_assert!(r_cqerr.calls_with_prefix("git", &["push"]).is_empty());
        // Collapse with Failed CI -> Err + deletes remote temp ref (both Ok and cleanup warning paths)
        for (del_reply, expect_warn) in [(ok_out(""), false), (fail_out("stale lease"), true)] {
            let mut sc_f = col_prefix(false);
            sc_f.extend([ok_out(&rules_json), ok_out(&wd_ok), ok_out(&ci_failed), del_reply, ok_out("")]);
            let mut r_cf = ScriptedRunner::new(sc_f);
            let err = run_with_runner(repo, &col_args, wt, "dc", &mut r_cf).err();
            prop_assert!(err.as_deref().is_some_and(|e| e.contains("cleanup warning:") == expect_warn));
            prop_assert!(r_cf.is_drained());
            prop_assert_eq!(r_cf.verified_push_count(&lease_arg, &del_refspec), 1);
        }
        // Collapse with Empty CI or NoDispatch + unrelated green suite -> Err (no remote delete)
        for checks_body in [&ci_empty, &ci_passed] {
            let mut sc_e = col_prefix(false);
            sc_e.extend([ok_out(&rules_json), ok_out(wd_empty), ok_out(checks_body), ok_out("")]);
            let mut r_ce = ScriptedRunner::new(sc_e);
            prop_assert!(run_with_runner(repo, &col_args, wt, "dc", &mut r_ce).is_err() && r_ce.is_drained());
            prop_assert!(r_ce.calls_with_prefix("git", &["push"]).is_empty());
        }
        // Collapse with Pending CI -> Err (no remote delete)
        let mut sc_p = col_prefix(false);
        sc_p.extend([ok_out(&rules_json), ok_out(&wd_in_prog_rep), ok_out(&ci_pending), ok_out("")]);
        let mut r_cp = ScriptedRunner::new(sc_p);
        prop_assert!(run_with_runner(repo, &col_args, wt, "dc", &mut r_cp).is_err() && r_cp.is_drained());
        prop_assert!(r_cp.calls_with_prefix("git", &["push"]).is_empty());
        // Collapse with Passed CI, NO task_edge -> Ok!
        let mut sc_ok = col_prefix(false);
        sc_ok.extend([
            ok_out(&rules_json), ok_out(&wd_ok), ok_out(&ci_passed),
            ok_out(&rep_sha), ok_out(""), ok_out(""), // stage3 rev-list, checkout, rti
            ok_out(&rules_json), ok_out(&wd_ok), ok_out(&ci_passed), // post-RTI CI refresh
        ]);
        sc_ok.extend(col_guards(false));
        sc_ok.extend([ok_out(""), ok_out(""), ok_out("")]); // update-ref CAS, delete remote temp ref, remove worktree
        let mut r_cok = ScriptedRunner::new(sc_ok);
        prop_assert!(run_with_runner(repo, &col_args, wt, "dc", &mut r_cok).is_ok() && r_cok.is_drained());

        // Collapse onto bisected ParentPrefix without `--task`/`--dep` -> Ok and skips `dag-chart`!
        let mut col_bisect_args = col_args.clone();
        col_bisect_args.push("--bisect-parent-prefix".to_owned());
        let mut s_col_pp = col_guards(false);
        s_col_pp.extend([
            ok_out("dkubb/symbiote"), ok_out(gh_url), ok_out(gh_url),
            ok_out(""), ok_out(&gp_sha), ok_out(&pa_sha), ls_missing_out(), ok_out(&br_sha), ok_out(""), ok_out(&gp_sha),
            ok_out(&br_meta), ok_out(target_ts), ok_out(""), fail_out("gp conf"), ls_unmerged(), ok_out(""),
            ok_out(&p1_sha),
            ok_out(target_ts), ok_out(""), ok_out(""), ok_out(""), ok_out(&rep_sha), ok_out(""),
            ok_out(target_ts), ok_out(""), ok_out(""), ok_out(""), ok_out(&rep_sha), ok_out(""),
            ok_out(&rules_json), ok_out(&wd_ok), ok_out(&ci_passed),
            ok_out(&rep_sha), ok_out(""), ok_out(""),
            ok_out(&rules_json), ok_out(&wd_ok), ok_out(&ci_passed),
        ]);
        s_col_pp.extend(col_guards(false));
        s_col_pp.extend([ok_out(""), ok_out(""), ok_out("")]);
        let mut r_col_pp = ScriptedRunner::new(s_col_pp);
        let pp_out = run_with_runner(repo, &col_bisect_args, wt, "dc", &mut r_col_pp)
            .map_err(TestCaseError::fail)?;
        let is_collapsed_pp = matches!(
            &pp_out.stage,
            OutcomeStage::Collapsed {
                plan: CollapsePlan::PromoteOntoParentPrefix { target_sha },
                ..
            } if target_sha.as_str() == p1_sha.as_str()
        );
        prop_assert!(is_collapsed_pp);
        prop_assert!(r_col_pp.is_drained() && r_col_pp.calls_with_prefix("dc", &[]).is_empty());

        // Collapse refused pre-worktree when symbolic ref, worktree list error, or active linked worktree
        let wt_busy_linked = format!(
            "{wt_clean}\nworktree /wt/child\nHEAD 2222222222222222222222222222222222222222\nbranch refs/heads/child\n"
        );
        for (pre, expect_substr) in [
            (vec![ok_out("refs/heads/other\n")], "symbolic ref"),
            (vec![fail_out("fatal")], "failed to verify symbolic-ref status"),
            (
                vec![ScriptedReply::Output(CommandOutput {
                    status_code: Some(128),
                    stdout: String::new(),
                    stderr: "not a git repo".to_owned(),
                })],
                "failed to verify symbolic-ref status",
            ),
            (
                vec![ScriptedReply::Output(CommandOutput {
                    status_code: Some(128),
                    stdout: String::new(),
                    stderr: String::new(),
                })],
                "failed to verify symbolic-ref status",
            ),
            (
                vec![ScriptedReply::Output(CommandOutput {
                    status_code: None,
                    stdout: String::new(),
                    stderr: String::new(),
                })],
                "failed to verify symbolic-ref status",
            ),
            (vec![err_out("spawn")], "spawn"),
            (vec![not_sym_out(), fail_out("wt list err")], "wt list err"),
            (vec![not_sym_out(), ok_out("")], "zero worktrees"),
            (vec![not_sym_out(), ok_out(&wt_busy_linked)], "/wt/child"),
        ] {
            let mut r = ScriptedRunner::new(pre);
            let err = run_with_runner(repo, &col_args, wt, "dc", &mut r).err();
            prop_assert!(err.as_deref().is_some_and(|e| e.contains(expect_substr)));
            prop_assert!(r.is_drained() && r.calls_with_prefix("git", &["update-ref"]).is_empty() && r.calls_with_prefix("git", &["push"]).is_empty());
        }

        // Collapse with task_edge -> Ok (only when plan.yaml semantically removes T-P!), pre-worktree guards, and post-promotion rollback!
        let mut col_edge_args = col_args;
        col_edge_args.extend(["--task=T-C".to_owned(), "--dep=T-P".to_owned()]);
        let valid_plan_before =
            "tasks:\n  - id: T-C\n    depends_on:\n      - T-P\n      - T-OTHER\n";
        let valid_plan_after = "tasks:\n  - id: T-C\n    depends_on:\n      - T-OTHER\n";
        let valid_plan_reformat =
            "tasks:\n  - id: T-C\n    depends_on:\n      - T-P\n      - T-OTHER\n# fmt\n";
        let valid_plan_wrong_edge = "tasks:\n  - id: T-C\n    depends_on:\n      - T-P\n";
        let plan_ok_dir = PropTempDir::new("plan-ok");
        let plan_ok_path = plan_ok_dir.path().join("plan.yaml");
        drop(fs::write(&plan_ok_path, valid_plan_before));
        let mut sce_ok = col_prefix(true);
        sce_ok.extend([
            ok_out(&rules_json), ok_out(&wd_ok), ok_out(&ci_passed),
            ok_out(&rep_sha), ok_out(""), ok_out(""),
            ok_out(&rules_json), ok_out(&wd_ok), ok_out(&ci_passed),
        ]);
        sce_ok.extend(col_guards(true));
        sce_ok.extend([
            ok_out(""),
            ok_out(""),
            ScriptedReply::WriteAndOk(plan_ok_path.clone(), valid_plan_after),
            ok_out(""),
            ok_out(""),
        ]); // update-ref, post-clean, dag-chart (removes T-P, keeps T-OTHER), delete ref, remove wt
        let mut r_ceok = ScriptedRunner::new(sce_ok);
        prop_assert!(run_with_runner(plan_ok_dir.path(), &col_edge_args, wt, "dc", &mut r_ceok).is_ok() && r_ceok.is_drained());
        prop_assert!(r_ceok.has_call("dc", &["--file", "plan.yaml", "dependency", "remove", "--", "T-C", "T-P"]));
        let plan_after_ok = fs::read_to_string(&plan_ok_path).unwrap_or_default();
        prop_assert!(!plan_after_ok.contains("T-P") && plan_after_ok.contains("T-OTHER"));

        for (pre_edge, expect_substr) in [
            (vec![not_sym_out(), ok_out(wt_clean), fail_out("status err")], "status err"),
            (vec![not_sym_out(), ok_out(wt_clean), ok_out(" M README.md\n")], "dirty working tree"),
            (vec![not_sym_out(), ok_out(wt_clean), ok_out(" M plan.yaml\n")], "dirty working tree"),
            (vec![not_sym_out(), ok_out(wt_clean), ok_out(""), fail_out("no dag-chart")], "no dag-chart"),
        ] {
            let mut r = ScriptedRunner::new(pre_edge);
            let err = run_with_runner(repo, &col_edge_args, wt, "dc", &mut r).err();
            prop_assert!(err.as_deref().is_some_and(|e| e.contains(expect_substr)));
            prop_assert!(r.is_drained() && r.calls_with_prefix("git", &["update-ref"]).is_empty() && r.calls_with_prefix("dc", &["--file"]).is_empty() && r.calls_with_prefix("git", &["push"]).is_empty());
        }

        // Truthful (BranchRollbackOutcome, PlanEditOutcome) summaries
        for bo in [BranchRollbackOutcome::Restored, BranchRollbackOutcome::NotRestored] {
            for po in [PlanEditOutcome::Retained, PlanEditOutcome::Applied, PlanEditOutcome::Unverified] {
                let s = rollback_state_summary(bo, po);
                prop_assert!(!s.contains(';'));
                prop_assert!(!s.contains("remains at the reparented commit"));
                if po != PlanEditOutcome::Retained {
                    prop_assert!(!s.contains("dependency intact"));
                }
                if bo == BranchRollbackOutcome::NotRestored {
                    prop_assert!(s.contains("current branch tip") && s.contains("unconfirmed") && !s.contains("dependency intact"));
                }
            }
        }

        // Post-promotion dirty tree / pre-dag-chart single-edge refusals / dag-chart fail / exit-0 no-op / reformat-only / wrong-edge / concurrent checkout refusal
        let plan_retained_dir = PropTempDir::new("plan-retained");
        drop(fs::write(plan_retained_dir.path().join("plan.yaml"), valid_plan_before));
        let plan_absent_dir = PropTempDir::new("plan-absent");
        let plan_zero_dir = PropTempDir::new("plan-zero");
        drop(fs::write(plan_zero_dir.path().join("plan.yaml"), "tasks:\n  - id: T-C\n"));
        let plan_dup_dir = PropTempDir::new("plan-dup");
        drop(fs::write(
            plan_dup_dir.path().join("plan.yaml"),
            "tasks:\n  - id: T-C\n    depends_on:\n      - T-P\n      - ' T-P '\n",
        ));
        let plan_bad_dir = PropTempDir::new("plan-bad");
        drop(fs::write(plan_bad_dir.path().join("plan.yaml"), "tasks: [\n"));
        let plan_dir = PropTempDir::new("plan-outcome");
        let plan_applied_path = plan_dir.path().join("plan.yaml");
        drop(fs::write(&plan_applied_path, valid_plan_before));
        let plan_refmt_dir = PropTempDir::new("plan-refmt");
        let plan_refmt_path = plan_refmt_dir.path().join("plan.yaml");
        drop(fs::write(&plan_refmt_path, valid_plan_before));
        let plan_wrong_dir = PropTempDir::new("plan-wrong");
        let plan_wrong_path = plan_wrong_dir.path().join("plan.yaml");
        drop(fs::write(&plan_wrong_path, valid_plan_before));
        let plan_indet_dir = PropTempDir::new("plan-indet");
        drop(fs::create_dir(plan_indet_dir.path().join("plan.yaml")));
        for (target_repo, post_status, dag_res, rb_wt, rb_res, expect_substr, expect_rev_cas) in [
            (plan_absent_dir.path(), ok_out(" M README.md\n"), None, wt_clean, ok_out(""), "`plan.yaml` state could not be verified", true),
            (plan_retained_dir.path(), ok_out(" M README.md\n"), None, wt_clean, ok_out(""), "dependency intact", true),
            (plan_retained_dir.path(), ok_out(""), Some(fail_out("dag fail")), wt_clean, ok_out(""), "dependency intact", true),
            (plan_retained_dir.path(), ok_out(""), Some(fail_out("dag fail")), wt_clean, fail_out("rb fail (branch moved to 3rd sha)"), "current branch tip is unconfirmed while `plan.yaml` still retains the dependency", true),
            (plan_retained_dir.path(), ok_out(""), Some(ok_out("")), wt_clean, ok_out(""), "exited 0 without removing", true),
            (plan_refmt_dir.path(), ok_out(""), Some(ScriptedReply::WriteAndOk(plan_refmt_path, valid_plan_reformat)), wt_clean, ok_out(""), "exited 0 but", true),
            (plan_wrong_dir.path(), ok_out(""), Some(ScriptedReply::WriteAndOk(plan_wrong_path, valid_plan_wrong_edge)), wt_clean, ok_out(""), "exited 0 but", true),
            (plan_absent_dir.path(), ok_out(""), None, wt_clean, ok_out(""), "does not exist", true),
            (plan_indet_dir.path(), ok_out(""), None, wt_clean, ok_out(""), "could not be read", true),
            (plan_zero_dir.path(), ok_out(""), None, wt_clean, ok_out(""), "does not contain edge `T-C -> T-P`", true),
            (plan_dup_dir.path(), ok_out(""), None, wt_clean, ok_out(""), "contains 2 ambiguous matching entries", true),
            (plan_bad_dir.path(), ok_out(""), None, wt_clean, ok_out(""), "could not be validated", true),
            (
                plan_dir.path(),
                ok_out(""),
                Some(ScriptedReply::WriteAndFail(plan_applied_path, valid_plan_after, "post-install fail")),
                wt_clean,
                ok_out(""),
                "`plan.yaml` changed before failure",
                true,
            ),
            (
                plan_retained_dir.path(),
                ok_out(""),
                Some(fail_out("dag fail")),
                wt_busy_linked.as_str(),
                ok_out(""),
                "Refused to roll back",
                false,
            ),
        ] {
            let mut s = col_prefix(true);
            s.extend([
                ok_out(&rules_json), ok_out(&wd_ok), ok_out(&ci_passed),
                ok_out(&rep_sha), ok_out(""), ok_out(""),
                ok_out(&rules_json), ok_out(&wd_ok), ok_out(&ci_passed),
            ]);
            s.extend(col_guards(true));
            s.push(ok_out("")); // promote_branch_cas
            s.push(post_status);
            if let Some(dr) = dag_res {
                s.push(dr);
            }
            s.extend([not_sym_out(), ok_out(rb_wt)]); // pre-rollback ownership recheck
            if expect_rev_cas {
                s.push(rb_res);
            }
            s.push(ok_out("")); // worktree remove
            let mut r_rb = ScriptedRunner::new(s);
            let err = run_with_runner(target_repo, &col_edge_args, wt, "dc", &mut r_rb).err();
            prop_assert!(err.as_deref().is_some_and(|e| e.contains(expect_substr)));
            prop_assert!(r_rb.is_drained());
            prop_assert_eq!(
                r_rb.has_call("git", &["update-ref", "--no-deref", "refs/heads/child", &br_sha, &rep_sha]),
                expect_rev_cas
            );
            prop_assert!(r_rb.calls_with_prefix("git", &["push"]).is_empty());
        }

        // Pre-promotion guard recheck refusal after Stage 3 preserves remote probe ref!
        let mut s_recheck = col_prefix(true);
        s_recheck.extend([
            ok_out(&rules_json), ok_out(&wd_ok), ok_out(&ci_passed),
            ok_out(&rep_sha), ok_out(""), ok_out(""),
            ok_out(&rules_json), ok_out(&wd_ok), ok_out(&ci_passed),
            not_sym_out(), ok_out(wt_clean), ok_out(" M README.md\n"),
            ok_out(""),
        ]);
        let mut r_recheck = ScriptedRunner::new(s_recheck);
        let recheck_err = run_with_runner(repo, &col_edge_args, wt, "dc", &mut r_recheck).err();
        prop_assert!(recheck_err.as_deref().is_some_and(|e| e.contains("dirty working tree")));
        prop_assert!(r_recheck.is_drained() && r_recheck.calls_with_prefix("git", &["push"]).is_empty());

        // Stage 3 CandidateRejected (exit 2) deletes probe (both ok and cleanup warning), while
        // Infrastructure (signal None, tool exit 1, spawn error) & BranchMoved preserve probe!
        for (fail_kind, expect_delete) in [
            ("rev_list", false),
            ("rev_list_empty", false),
            ("rev_list_mismatch", false),
            ("checkout", false),
            ("rti_spawn", false),
            ("rti_signal", false),
            ("rti_tool_err", false),
            ("rti_reject_ok_del", true),
            ("rti_reject_warn_del", true),
            ("cas_moved", false),
            ("cas_spawn", false),
        ] {
            let mut s = col_prefix(true);
            match fail_kind {
                "rev_list" => s.extend([ok_out(&rules_json), ok_out(&wd_ok), ok_out(&ci_passed), fail_out("rev err"), ok_out("")]),
                "rev_list_empty" => s.extend([ok_out(&rules_json), ok_out(&wd_ok), ok_out(&ci_passed), ok_out(""), ok_out("")]),
                "rev_list_mismatch" => s.extend([ok_out(&rules_json), ok_out(&wd_ok), ok_out(&ci_passed), ok_out(&format!("{rep_sha}\n{br_sha}\n")), ok_out("")]),
                "checkout" => s.extend([ok_out(&rules_json), ok_out(&wd_ok), ok_out(&ci_passed), ok_out(&rep_sha), fail_out("co err"), ok_out("")]),
                "rti_spawn" => s.extend([ok_out(&rules_json), ok_out(&wd_ok), ok_out(&ci_passed), ok_out(&rep_sha), ok_out(""), err_out("rti spawn"), ok_out("")]),
                "rti_signal" => s.extend([ok_out(&rules_json), ok_out(&wd_ok), ok_out(&ci_passed), ok_out(&rep_sha), ok_out(""), signal_out("sigterm"), ok_out("")]),
                "rti_tool_err" => s.extend([ok_out(&rules_json), ok_out(&wd_ok), ok_out(&ci_passed), ok_out(&rep_sha), ok_out(""), fail_out("tool missing"), ok_out("")]),
                "rti_reject_ok_del" => s.extend([ok_out(&rules_json), ok_out(&wd_ok), ok_out(&ci_passed), ok_out(&rep_sha), ok_out(""), reject_out("mutant"), ok_out(""), ok_out("")]),
                "rti_reject_warn_del" => s.extend([ok_out(&rules_json), ok_out(&wd_ok), ok_out(&ci_passed), ok_out(&rep_sha), ok_out(""), reject_out("mutant"), fail_out("del fail"), ok_out("")]),
                "cas_moved" => {
                    s.extend([
                        ok_out(&rules_json), ok_out(&wd_ok), ok_out(&ci_passed),
                        ok_out(&rep_sha), ok_out(""), ok_out(""),
                        ok_out(&rules_json), ok_out(&wd_ok), ok_out(&ci_passed),
                    ]);
                    s.extend(col_guards(true));
                    s.extend([fail_out("moved"), ok_out("")]);
                }
                _ => {
                    s.extend([
                        ok_out(&rules_json), ok_out(&wd_ok), ok_out(&ci_passed),
                        ok_out(&rep_sha), ok_out(""), ok_out(""),
                        ok_out(&rules_json), ok_out(&wd_ok), ok_out(&ci_passed),
                    ]);
                    s.extend(col_guards(true));
                    s.extend([err_out("cas spawn"), ok_out("")]);
                }
            }
            let mut r = ScriptedRunner::new(s);
            let err = run_with_runner(repo, &col_edge_args, wt, "dc", &mut r).err();
            prop_assert!(err.is_some() && r.is_drained());
            prop_assert!(r.has_call("git", &["worktree", "remove", "--force", &wt_str]));
            let del_count = r.verified_push_count(&lease_arg, &del_refspec);
            prop_assert_eq!(del_count, usize::from(expect_delete));
            if fail_kind == "rti_reject_warn_del" {
                prop_assert!(err.as_deref().is_some_and(|e| e.contains("cleanup warning:")));
            }
        }
        // Invalid SHAs on merge-base, log metadata, reparented HEAD, bisect rev-list, final replay err, repo nwo, branch rules, and stage3 rev-list!
        let mut r_bad_mb = ScriptedRunner::new(vec![ok_out("https://x"), ok_out(""), ok_out(&gp_sha), ok_out(&pa_sha), ls_missing_out(), ok_out(&br_sha), ok_out(""), ok_out("not-a-sha")]);
        prop_assert!(run_with_runner(repo, &base_args, wt, "dc", &mut r_bad_mb).is_err());
        let mut r_bad_rl = ScriptedRunner::new(vec![ok_out("https://x"), ok_out(""), ok_out(&gp_sha), ok_out(&pa_sha), ls_missing_out(), ok_out(&br_sha), ok_out(""), ok_out(&gp_sha), ok_out("not-a-sha")]);
        prop_assert!(run_with_runner(repo, &base_args, wt, "dc", &mut r_bad_rl).is_err());
        let mut s_bad_rh = local_prefix();
        s_bad_rh.extend([ok_out(target_ts), ok_out(""), ok_out(""), ok_out("not-a-sha"), ok_out("")]);
        expect_err_drained(s_bad_rh, &base_args, "reparented HEAD")?;
        let mut s_bad_brl = local_prefix();
        s_bad_brl.extend([ok_out(target_ts), ok_out(""), fail_out("conf"), ls_unmerged(), ok_out(""), ok_out("not-a-sha"), ok_out("")]);
        expect_err_drained(s_bad_brl, &bisect_args, "not-a-sha")?;
        let mut s_b_final_err = local_prefix();
        s_b_final_err.extend([
            ok_out(target_ts), ok_out(""), fail_out("conf"), ls_unmerged(), ok_out(""),
            ok_out(&p1_sha),
            ok_out(target_ts), ok_out(""), ok_out(""), ok_out(""), ok_out(&rep_sha), ok_out(""),
            ok_out(target_ts), fail_out("co err on final"),
            ok_out(""),
        ]);
        expect_err_drained(s_b_final_err, &bisect_args, "co err on final")?;
        let mut r_bad_nwo = ScriptedRunner::new(vec![ok_out("not-nwo")]);
        prop_assert!(run_with_runner(repo, &wif_args, wt, "dc", &mut r_bad_nwo).is_err() && r_bad_nwo.is_drained());
        let mut s_bad_rules = stage2_prefix();
        s_bad_rules.extend([ok_out("{bad"), ok_out("")]);
        expect_err_drained(s_bad_rules, &wif_args, "GitHub branch rules")?;
        let mut s_bad_s3 = col_prefix(true);
        s_bad_s3.extend([ok_out(&rules_json), ok_out(&wd_ok), ok_out(&ci_passed), ok_out("not-a-sha"), ok_out("")]);
        let mut r_bad_s3 = ScriptedRunner::new(s_bad_s3);
        prop_assert!(run_with_runner(repo, &col_edge_args, wt, "dc", &mut r_bad_s3).is_err() && r_bad_s3.is_drained());
        // ReplayExit::Infrastructure (signal None, fatal 128, unconfirmed exit 1) aborts with cleanup and zero bisect midpoints!
        let fatal_128 = ScriptedReply::Output(CommandOutput {
            status_code: Some(128),
            stdout: String::new(),
            stderr: "fatal: corrupt object".to_owned(),
        });
        let exit1_clean = || {
            ScriptedReply::Output(CommandOutput {
                status_code: Some(1),
                stdout: String::new(),
                stderr: String::new(),
            })
        };
        for (pick_reply, extra) in [
            (signal_out("SIGKILL"), Vec::new()),
            (fatal_128, Vec::new()),
            (fail_out("lock err"), vec![ok_out(""), exit1_clean()]),
            (fail_out("staged err"), vec![ok_out(""), ok_out(&rep_sha), exit1_clean()]),
        ] {
            let mut s_ri = local_prefix();
            s_ri.extend([ok_out(target_ts), ok_out(""), pick_reply]);
            s_ri.extend(extra);
            s_ri.extend([ok_out(""), ok_out("")]);
            let mut r_ri = ScriptedRunner::new(s_ri);
            let ri_err = run_with_runner(repo, &bisect_args, wt, "dc", &mut r_ri).err();
            prop_assert!(ri_err.as_deref().is_some_and(|e| e.contains("infrastructure error")) && r_ri.is_drained());
        }
        // `confirm_cherry_pick_conflict_or_empty` errors & failed `cherry-pick --abort` abort immediately
        for (tail, expect_sub) in [
            (vec![fail_out("ls-files err")], "ls-files err"),
            (vec![ok_out(""), err_out("cph spawn")], "cph spawn"),
            (vec![ok_out(""), fail_out("cph fatal")], "CHERRY_PICK_HEAD"),
            (vec![ok_out(""), ok_out(&rep_sha), err_out("diff spawn")], "diff spawn"),
            (vec![ok_out(""), ok_out(&rep_sha), fail_out("diff fatal")], "staged diff"),
            (
                vec![
                    ok_out(""),
                    ok_out(&rep_sha),
                    ScriptedReply::Output(CommandOutput {
                        status_code: Some(128),
                        stdout: String::new(),
                        stderr: "corrupt index".to_owned(),
                    }),
                ],
                "staged diff",
            ),
            (vec![ls_unmerged(), fail_out("abort wedged")], "cherry-pick --abort"),
            (vec![ls_unmerged(), err_out("abort spawn")], "abort spawn"),
        ] {
            let mut s_ce = local_prefix();
            s_ce.extend([ok_out(target_ts), ok_out(""), fail_out("conf")]);
            s_ce.extend(tail);
            s_ce.push(ok_out(""));
            let mut r_ce = ScriptedRunner::new(s_ce);
            let ce_err = run_with_runner(repo, &bisect_args, wt, "dc", &mut r_ce).err();
            prop_assert!(ce_err.as_deref().is_some_and(|e| e.contains(expect_sub)) && r_ce.is_drained());
        }
        // Locale-independent empty cherry-pick (`CHERRY_PICK_HEAD` + clean cached diff, non-English stderr)
        let mut s_empty_pick = local_prefix();
        s_empty_pick.extend([
            ok_out(target_ts), ok_out(""), fail_out("le cherry-pick est vide"),
            ok_out(""), ok_out(&rep_sha), ok_out(""), ok_out(""), ok_out(""),
        ]);
        let mut r_ep = ScriptedRunner::new(s_empty_pick);
        let ep_err = run_with_runner(repo, &base_args, wt, "dc", &mut r_ep).err();
        prop_assert!(ep_err.as_deref().is_some_and(|e| e.contains("Stage 1 clean-apply conflict")) && r_ep.is_drained());
    }
}

#[derive(Clone)]
struct PropSuite {
    suite_id: u64,
    sha: String,
    status: &'static str,
    conclusion: Option<&'static str>,
}

struct PropHybridGitRunner {
    git_runner: SystemCommandRunner,
    ambient_date: String,
    suites: Vec<PropSuite>,
    next_suite_id: u64,
    calls: Vec<RecordedCall>,
    captured_verified_bare_url: Option<String>,
    mutate_remote_to_evil_after_verify: Option<String>,
}

impl PropHybridGitRunner {
    fn new(ambient_date: String) -> Self {
        Self {
            git_runner: SystemCommandRunner::new(GateKind::LocalHelper),
            ambient_date,
            suites: Vec::new(),
            next_suite_id: 9001,
            calls: Vec::new(),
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

    fn has_call(&self, program: &str, args: &[&str]) -> bool {
        self.calls.iter().any(|c| {
            c.program == program
                && c.args.len() == args.len()
                && c.args.iter().zip(args).all(|(a, b)| a == b)
        })
    }

    fn has_verified_push(&self, lease: &str, refspec: &str) -> bool {
        self.calls.iter().any(|c| {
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
}

impl PropHybridGitRunner {
    fn run_git_cmd(
        &mut self,
        args: &[&str],
        cwd: &Path,
        envs: &[(&str, &str)],
    ) -> Result<CommandOutput, String> {
        let hermetic = [
            ("GIT_CONFIG_GLOBAL", "/dev/null"),
            ("GIT_CONFIG_NOSYSTEM", "1"),
            ("GIT_ALLOW_PROTOCOL", "file"),
        ];
        if let ["remote", "get-url", "--all", remote] = args {
            let real = self.git_runner.run_with_env(
                "git",
                &["remote", "get-url", remote],
                cwd,
                &hermetic,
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
                    &hermetic,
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
                    &hermetic,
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
}

impl CommandRunner for PropHybridGitRunner {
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
        match program {
            "git" => self.run_git_cmd(args, cwd, envs),
            "cargo" => Ok(CommandOutput {
                status_code: Some(0),
                stdout: String::new(),
                stderr: String::new(),
            }),
            "gh" => self.run_gh(args, cwd),
            other => Err(format!("unexpected program `{other}`")),
        }
    }
}

impl PropHybridGitRunner {
    fn run_gh(&mut self, args: &[&str], cwd: &Path) -> Result<CommandOutput, String> {
        let rules_json = json!([{
            "type": "required_status_checks",
            "parameters": {"required_status_checks": [{"context": "CI Gate"}]}
        }])
        .to_string();
        let stdout = match args {
            ["repo", "view", ..] => "dkubb/symbiote\n".to_owned(),
            [
                "api",
                "--paginate",
                "--hostname",
                "github.com",
                "repos/dkubb/symbiote/rules/branches/main?per_page=100",
            ] => rules_json,
            ["api", "--paginate", "--hostname", "github.com", ep]
                if ep.ends_with("/check-runs?per_page=100") =>
            {
                let sha = ep
                    .trim_start_matches("repos/dkubb/symbiote/commits/")
                    .trim_end_matches("/check-runs?per_page=100");
                let runs: Vec<_> = self
                    .suites
                    .iter()
                    .filter(|s| s.sha == sha)
                    .enumerate()
                    .map(|(i, s)| {
                        json!({
                            "id": i + 1,
                            "name": "CI Gate",
                            "status": s.status,
                            "conclusion": s.conclusion,
                            "check_suite": {"id": s.suite_id},
                        })
                    })
                    .collect();
                json!({"total_count": runs.len(), "check_runs": runs}).to_string()
            }
            ["api", "--paginate", "--slurp", "--hostname", "github.com", ep]
                if ep.contains("/actions/workflows/ci.yml/runs?") =>
            {
                let sha =
                    ep.split("head_sha=").nth(1).and_then(|s| s.split('&').next()).unwrap_or("");
                let runs: Vec<_> = self
                    .suites
                    .iter()
                    .filter(|s| s.sha == sha)
                    .enumerate()
                    .map(|(i, s)| {
                        json!({
                            "id": 100 + i,
                            "run_number": i + 1,
                            "run_attempt": 1,
                            "event": "workflow_dispatch",
                            "head_sha": s.sha,
                            "status": s.status,
                            "conclusion": s.conclusion,
                            "check_suite_id": s.suite_id,
                        })
                    })
                    .collect();
                json!([{"total_count": runs.len(), "workflow_runs": runs}]).to_string()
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
                let full_ref = format!("refs/heads/{temp_ref}");
                let remote_target = self.captured_verified_bare_url.as_deref().unwrap_or("origin");
                let ls = self.git_runner.run_with_env(
                    "git",
                    &["ls-remote", "--heads", remote_target, &full_ref],
                    cwd,
                    &PROP_HERMETIC_GIT_ENV,
                )?;
                if !ls.success() {
                    return Err(format!("fixture `git ls-remote` failed: {}", ls.stderr.trim()));
                }
                if let Some(sha) = ls.stdout.split_whitespace().next()
                    && sha.len() == 40
                {
                    let suite_id = self.next_suite_id;
                    self.next_suite_id += 1;
                    self.suites.push(PropSuite {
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
}

const PROP_HERMETIC_GIT_ENV: [(&str, &str); 3] = [
    ("GIT_CONFIG_GLOBAL", "/dev/null"),
    ("GIT_CONFIG_NOSYSTEM", "1"),
    ("GIT_ALLOW_PROTOCOL", "file"),
];

fn prop_git_ok(
    runner: &mut SystemCommandRunner,
    cwd: &Path,
    args: &[&str],
    envs: &[(&str, &str)],
) -> Result<String, String> {
    let mut combined = PROP_HERMETIC_GIT_ENV.to_vec();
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

fn prop_commit_file(
    runner: &mut SystemCommandRunner,
    repo: &Path,
    file: &str,
    msg: &str,
    ts: u64,
) -> Result<String, String> {
    fs::write(repo.join(file), format!("{file}\n")).map_err(|e| e.to_string())?;
    drop(prop_git_ok(runner, repo, &["add", file], &[])?);
    let date = format!("@{ts} +0000");
    let envs = [
        ("GIT_AUTHOR_NAME", "Author"),
        ("GIT_AUTHOR_EMAIL", "author@example.com"),
        ("GIT_AUTHOR_DATE", date.as_str()),
        ("GIT_COMMITTER_NAME", "Committer"),
        ("GIT_COMMITTER_EMAIL", "committer@example.com"),
        ("GIT_COMMITTER_DATE", date.as_str()),
    ];
    drop(prop_git_ok(runner, repo, &["-c", "commit.gpgsign=false", "commit", "-m", msg], &envs)?);
    Ok(prop_git_ok(runner, repo, &["rev-parse", "HEAD"], &[])?.trim().to_owned())
}

fn setup_prop_real_repo(
    tmp: &PropTempDir,
    commit_count: usize,
    base_ts: u64,
    src_ts_delta: u64,
) -> Result<(PathBuf, Vec<String>, Vec<u64>), String> {
    let (bare, repo) = (tmp.path().join("bare.git"), tmp.path().join("repo"));
    fs::create_dir_all(&bare).map_err(|e| e.to_string())?;
    fs::create_dir_all(&repo).map_err(|e| e.to_string())?;
    let mut sys = SystemCommandRunner::new(GateKind::LocalHelper);
    drop(prop_git_ok(&mut sys, &bare, &["init", "--bare", "--initial-branch=main"], &[])?);
    drop(prop_git_ok(&mut sys, &repo, &["init", "--initial-branch=main"], &[])?);
    drop(prop_git_ok(&mut sys, &repo, &["remote", "add", "origin", &bare.to_string_lossy()], &[])?);
    drop(prop_commit_file(&mut sys, &repo, "base.txt", "Add base", base_ts)?);
    drop(prop_git_ok(&mut sys, &repo, &["checkout", "-b", "dkubb/add/parent"], &[])?);
    drop(prop_commit_file(&mut sys, &repo, "parent.txt", "Add parent", base_ts + 10)?);
    drop(prop_git_ok(&mut sys, &repo, &["checkout", "-b", "dkubb/add/child"], &[])?);
    let mut source_shas = Vec::with_capacity(commit_count);
    let mut source_timestamps = Vec::with_capacity(commit_count);
    for idx in 0..commit_count {
        let ts = base_ts + 20 + u64::try_from(idx).unwrap_or(0) * src_ts_delta;
        let sha = prop_commit_file(
            &mut sys,
            &repo,
            &format!("child_{idx}.txt"),
            &format!("Add child {idx} café"),
            ts,
        )?;
        source_shas.push(sha);
        source_timestamps.push(ts);
    }
    drop(prop_git_ok(&mut sys, &repo, &["checkout", "main"], &[])?);
    let main_tip_ts = base_ts + 50;
    drop(prop_commit_file(&mut sys, &repo, "main2.txt", "Add main 2", main_tip_ts)?);
    drop(prop_git_ok(&mut sys, &repo, &["push", "origin", "main"], &[])?);
    let mut expected_ts = Vec::with_capacity(commit_count);
    let mut prev = main_tip_ts;
    for src_ts in source_timestamps {
        let next = if src_ts > prev { src_ts } else { prev.saturating_add(1) };
        prev = next;
        expected_ts.push(next);
    }
    Ok((repo, source_shas, expected_ts))
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(3))]

    #[test]
    fn real_git_two_invocation_replay_matches_sha_across_clocks(
        commit_count in 2usize..=3,
        base_ts in 1_700_000_000u64..1_700_020_000u64,
        src_ts_delta in 0u64..40,
        clock_skew in 3_600u64..86_400u64,
    ) {
        let tmp = PropTempDir::new("real-two-inv");
        let (repo, source_shas, expected_ts) =
            setup_prop_real_repo(&tmp, commit_count, base_ts, src_ts_delta)
                .map_err(TestCaseError::fail)?;
        let temp_ref = GitBranchName::try_new("dkubb/add/child".to_owned())
            .map(|b| WhatIfRef::for_branch(&b).as_str().to_owned())
            .map_err(|e| TestCaseError::fail(e.to_string()))?;
        let push_args: Vec<String> = [
            "dkubb/add/child", "--onto", "main", "--parent", "dkubb/add/parent", "--push-what-if",
        ]
        .iter()
        .map(|s| (*s).to_owned())
        .collect();
        let collapse_args: Vec<String> = [
            "dkubb/add/child", "--onto", "main", "--parent", "dkubb/add/parent", "--collapse",
        ]
        .iter()
        .map(|s| (*s).to_owned())
        .collect();

        // Invocation 1 at T1: --push-what-if replays commits deterministically and registers suite 9001 (`in_progress`).
        let owned1 = OwnedTempDir::create_exclusive_at(tmp.path().join("wt-1"))
            .map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
        let mut runner = PropHybridGitRunner::new(format!("@{} +0000", base_ts + 10_000));
        let out1 = run_with_runner(&repo, &push_args, &owned1, "dag-chart", &mut runner)
            .map_err(TestCaseError::fail)?;
        let is_dispatched1 = matches!(
            out1.stage,
            OutcomeStage::WhatIf { what_if_ci: WhatIfCiState::Dispatched, .. }
        );
        prop_assert!(is_dispatched1 && runner.suites.len() == 1);
        let sha1 = out1.reparented_head.as_str().to_owned();
        let picks1 = runner.calls_with_prefix(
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
        let pick_shas1: Vec<String> =
            picks1.iter().filter_map(|c| c.args.last().cloned()).collect();
        prop_assert_eq!(pick_shas1, source_shas);

        // Invocation 1b: while suite 9001 is `in_progress`, --collapse refuses and preserves remote probe!
        let owned1b = OwnedTempDir::create_exclusive_at(tmp.path().join("wt-1b"))
            .map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
        let pend_err = run_with_runner(&repo, &collapse_args, &owned1b, "dag-chart", &mut runner).err();
        prop_assert!(pend_err.as_deref().is_some_and(|e| e.contains("still pending")));

        // Invocation 2 at T1 + 600 under ISO-8859-1 ambient encoding with Failed suite 9001 and a
        // DISTINCT pre-existing remote probe OID (`main_sha` != `sha1`): re-pushes with that exact lease + mints suite 9002!
        let mut sys = SystemCommandRunner::new(GateKind::LocalHelper);
        drop(
            prop_git_ok(&mut sys, &repo, &["config", "i18n.commitEncoding", "ISO-8859-1"], &[])
                .map_err(TestCaseError::fail)?,
        );
        let main_sha = prop_git_ok(&mut sys, &repo, &["rev-parse", "refs/heads/main"], &[])
            .map_err(TestCaseError::fail)?
            .trim()
            .to_owned();
        prop_assert_ne!(&main_sha, &sha1);
        drop(
            prop_git_ok(
                &mut sys,
                &repo,
                &["push", "--force", "origin", &format!("{main_sha}:refs/heads/{temp_ref}")],
                &[],
            )
            .map_err(TestCaseError::fail)?,
        );
        runner.set_latest_suite_outcome("completed", Some("failure"));
        runner.ambient_date = format!("@{} +0000", base_ts + 10_600);
        runner.calls.clear();
        let owned2 = OwnedTempDir::create_exclusive_at(tmp.path().join("wt-2"))
            .map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
        let out2 = run_with_runner(&repo, &push_args, &owned2, "dag-chart", &mut runner)
            .map_err(TestCaseError::fail)?;
        prop_assert_eq!(out2.reparented_head.as_str(), sha1.as_str());
        let is_dispatched2 = matches!(
            out2.stage,
            OutcomeStage::WhatIf { what_if_ci: WhatIfCiState::Dispatched, .. }
        );
        prop_assert!(is_dispatched2 && runner.suites.len() == 2);
        let retry_lease = format!("--force-with-lease=refs/heads/{temp_ref}:{main_sha}");
        let push_refspec = format!("{sha1}:refs/heads/{temp_ref}");
        prop_assert!(runner.has_verified_push(&retry_lease, &push_refspec));
        prop_assert!(runner.has_call("gh", &["workflow", "run", "ci.yml", "--repo", "github.com/dkubb/symbiote", "--ref", &temp_ref]));

        // Invocation 3 at T1 + clock_skew: suite 9002 turns green (superseding failed 9001!),
        // exact SHA match, independent timestamps, distinct Stage 3 SHAs + cwd + CARGO_TARGET_DIR in worktree!
        runner.set_latest_suite_outcome("completed", Some("success"));
        runner.ambient_date = format!("@{} +0000", base_ts + 10_000 + clock_skew);
        runner.calls.clear();
        // Real-Git TOCTOU: mutate `origin` to an evil bare repo right after verify.
        // Verified URL binding must still delete the probe on the original remote only!
        let orig_bare = prop_git_ok(&mut sys, &repo, &["remote", "get-url", "origin"], &[])
            .map_err(TestCaseError::fail)?
            .trim()
            .to_owned();
        let evil_bare = tmp.path().join("evil-prop-remote.git");
        prop_assert!(fs::create_dir_all(&evil_bare).is_ok());
        drop(prop_git_ok(&mut sys, &evil_bare, &["init", "--bare", "-q"], &[]).map_err(TestCaseError::fail)?);
        runner.mutate_remote_to_evil_after_verify = Some(evil_bare.to_string_lossy().into_owned());
        let owned3 = OwnedTempDir::create_exclusive_at(tmp.path().join("wt-3"))
            .map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
        let wt3_dir = owned3.worktree_dir().to_path_buf();
        let expected_td3 = wt3_dir.join("target").to_string_lossy().into_owned();
        let out3 = run_with_runner(&repo, &collapse_args, &owned3, "dag-chart", &mut runner)
            .map_err(TestCaseError::fail)?;
        let cur_origin = prop_git_ok(&mut sys, &repo, &["remote", "get-url", "origin"], &[])
            .map_err(TestCaseError::fail)?;
        let evil_str = evil_bare.to_string_lossy();
        prop_assert_eq!(cur_origin.trim(), evil_str.as_ref());
        let evil_refs = prop_git_ok(&mut sys, &evil_bare, &["for-each-ref"], &[])
            .map_err(TestCaseError::fail)?;
        prop_assert!(evil_refs.trim().is_empty());
        let probe_full_ref = format!("refs/heads/{temp_ref}");
        let orig_probe_after =
            prop_git_ok(&mut sys, &repo, &["ls-remote", &orig_bare, &probe_full_ref], &[])
                .map_err(TestCaseError::fail)?;
        prop_assert!(orig_probe_after.trim().is_empty());
        prop_assert_eq!(out3.reparented_head.as_str(), sha1.as_str());
        let is_collapsed3 = matches!(
            out3.stage,
            OutcomeStage::Collapsed { rti_commits_verified, cleanup_warning: None, .. }
                if rti_commits_verified == commit_count
        );
        prop_assert!(is_collapsed3);
        let s3_co = runner.calls_with_prefix("git", &["checkout", "--detach"]);
        let s3_rti = runner.calls_with_prefix("cargo", &["xtask", "rti"]);
        prop_assert_eq!(s3_co.len(), commit_count);
        prop_assert_eq!(s3_rti.len(), commit_count);
        let mut seen_s3 = BTreeSet::new();
        for idx in 0..commit_count {
            prop_assert_eq!(s3_co[idx].cwd.as_path(), wt3_dir.as_path());
            prop_assert_ne!(s3_co[idx].cwd.as_path(), repo.as_path());
            prop_assert_eq!(s3_rti[idx].cwd.as_path(), wt3_dir.as_path());
            let rti_td = s3_rti[idx]
                .envs
                .iter()
                .find(|(k, _)| k == "CARGO_TARGET_DIR")
                .map(|(_, v)| v.as_str());
            prop_assert_eq!(rti_td, Some(expected_td3.as_str()));
            let co_sha = s3_co[idx].args.last().cloned().unwrap_or_default();
            let rti_sha = s3_rti[idx].args.last().cloned().unwrap_or_default();
            prop_assert_eq!(&co_sha, &rti_sha);
            prop_assert!(seen_s3.insert(co_sha));
        }
        prop_assert_eq!(s3_rti.last().and_then(|c| c.args.last()).map(String::as_str), Some(sha1.as_str()));
        let actual_ts: Vec<u64> = prop_git_ok(
            &mut sys,
            &repo,
            &["log", "--reverse", "--format=%ct", "origin/main..refs/heads/dkubb/add/child"],
            &[],
        )
        .map_err(TestCaseError::fail)?
        .lines()
        .filter_map(|l| l.trim().parse::<u64>().ok())
        .collect();
        prop_assert_eq!(actual_ts, expected_ts);
    }
}
