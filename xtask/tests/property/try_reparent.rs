use std::collections::{BTreeSet, VecDeque};
use std::path::Path;
use std::time::Duration;

use proptest::prelude::*;
use serde_json::json;

use super::{
    OwnedTempDir, WhatIfCheckVerdict, derive_what_if_ref, evaluate_what_if_check_runs,
    format_outcome, parse_args, parse_workflow_dispatch_check_suite_ids, resolve_dag_chart_bin,
    run, run_and_print, run_with_runner,
};
use crate::domain::{
    FullGitSha, GitBranchName, GitRemoteName, ReparentTargetKind, TaskId, WhatIfCiState,
};
use crate::merge_pr::{CommandOutput, CommandRunner};

enum ScriptedReply {
    Output(CommandOutput),
    Error(String),
}

struct ScriptedRunner {
    responses: VecDeque<ScriptedReply>,
    calls: Vec<(String, Vec<String>)>,
}

impl ScriptedRunner {
    fn new(responses: Vec<ScriptedReply>) -> Self {
        Self { responses: VecDeque::from(responses), calls: Vec::new() }
    }
}

impl CommandRunner for ScriptedRunner {
    fn run(&mut self, program: &str, args: &[&str], _cwd: &Path) -> Result<CommandOutput, String> {
        self.calls.push((program.to_owned(), args.iter().map(|s| (*s).to_owned()).collect()));
        match self.responses.pop_front() {
            Some(ScriptedReply::Output(out)) => Ok(out),
            Some(ScriptedReply::Error(err)) => Err(err),
            None => Err(format!("unexpected command `{program} {}`", args.join(" "))),
        }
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

    fn run_with_env(
        &mut self,
        program: &str,
        args: &[&str],
        cwd: &Path,
        _envs: &[(&str, &str)],
    ) -> Result<CommandOutput, String> {
        self.run(program, args, cwd)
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

fn gate_reject_out(stderr: &str) -> ScriptedReply {
    ScriptedReply::Output(CommandOutput {
        status_code: Some(i32::from(crate::domain::GATE_REJECTED_EXIT_CODE)),
        stdout: String::new(),
        stderr: stderr.to_owned(),
    })
}

fn err_out(msg: &str) -> ScriptedReply {
    ScriptedReply::Error(msg.to_owned())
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
        // resolve_dag_chart_bin & OwnedTempDir
        prop_assert_eq!(resolve_dag_chart_bin(None), "dag-chart");
        prop_assert_eq!(resolve_dag_chart_bin(Some("/bin/dc")), "/bin/dc");
        let p1 = OwnedTempDir::create_exclusive_in(&std::env::temp_dir())
            .map_err(TestCaseError::fail)?;
        let p2 = OwnedTempDir::create_exclusive_in(&std::env::temp_dir())
            .map_err(TestCaseError::fail)?;
        prop_assert_ne!(p1.worktree_dir(), p2.worktree_dir());

        // Top-level run() fails cleanly on invalid args
        prop_assert!(run(Path::new("."), &["--bad".to_owned()]).is_err());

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
        let parsed = parse_args(&args);
        prop_assert!(parsed.is_ok());
        if let Ok(cfg) = parsed {
            prop_assert!(cfg.push_what_if);
            prop_assert!(cfg.collapse);
            prop_assert!(cfg.task_edge.is_some());
        }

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

        // derive_what_if_ref: normal, punctuation/trailing-dash collapse, empty slug fallback ("___"), and overlong ref (>256)
        if let Ok(b) = GitBranchName::try_new(format!("dkubb/Feature_{slug}---")) {
            let r = derive_what_if_ref(&b);
            prop_assert!(r.is_ok());
            if let Ok(ref_name) = r {
                prop_assert!(ref_name.as_str().starts_with("dkubb/try/reparent-"));
                prop_assert!(!ref_name.as_str().ends_with('-'));
            }
        }
        if let Ok(b_under) = GitBranchName::try_new("a/___".to_owned()) {
            let r = derive_what_if_ref(&b_under);
            prop_assert_eq!(r.map(|n| n.as_str().to_owned()), Ok("dkubb/try/reparent-branch".to_owned()));
        }
        if let Ok(b_long) = GitBranchName::try_new("a".repeat(250)) {
            prop_assert!(derive_what_if_ref(&b_long).is_err());
        }

        // evaluate_what_if_check_runs: bad JSON, empty, pending status, failed conclusion, missing required check, passed,
        // workflow_dispatch check-suite binding, and Merge Conflict Gate SKIPPED alone returning Pending
        let req: BTreeSet<String> = ["CI Gate".to_owned()].into_iter().collect();
        let empty_suites = BTreeSet::new();
        let wd_suites = BTreeSet::from([9001u64]);
        let bad_json = "{bad";
        prop_assert!(evaluate_what_if_check_runs(bad_json, &req, &empty_suites).is_err());
        prop_assert_eq!(
            evaluate_what_if_check_runs(r#"{"check_runs":[]}"#, &req, &empty_suites),
            Ok(WhatIfCheckVerdict::Empty)
        );
        let in_prog = json!({"check_runs": [{"name": "CI Gate", "status": "in_progress"}]}).to_string();
        let is_pend = matches!(evaluate_what_if_check_runs(&in_prog, &req, &empty_suites), Ok(WhatIfCheckVerdict::Pending(_)));
        prop_assert!(is_pend);
        let failed = json!({"check_runs": [{"name": "CI Gate", "status": "completed", "conclusion": "failure"}]}).to_string();
        let is_fail = matches!(evaluate_what_if_check_runs(&failed, &req, &empty_suites), Ok(WhatIfCheckVerdict::Failed(_)));
        prop_assert!(is_fail);
        let missing_req = json!({"check_runs": [{"name": "Other", "status": "completed", "conclusion": "success"}]}).to_string();
        let is_miss = matches!(evaluate_what_if_check_runs(&missing_req, &req, &empty_suites), Ok(WhatIfCheckVerdict::Pending(_)));
        prop_assert!(is_miss);
        let full_wf_req: BTreeSet<String> = [
            "CI Gate (fmt, check, clippy, test, docs, doc-build, verify, commit-msg, verus)".to_owned(),
            "Supply-Chain Gate (cargo-deny)".to_owned(),
            "Coverage Gate (4-axis nightly llvm-cov)".to_owned(),
        ]
        .into_iter()
        .collect();
        let passed = json!({"check_runs": [
            {"name": "Merge Conflict Gate", "status": "completed", "conclusion": "skipped", "check_suite": {"id": 9001}},
            {"name": "CI Gate (fmt, check, clippy, test, docs, doc-build, verify, commit-msg, verus)", "status": "completed", "conclusion": "success", "check_suite": {"id": 9001}},
            {"name": "Supply-Chain Gate (cargo-deny)", "status": "completed", "conclusion": "success", "check_suite": {"id": 9001}},
            {"name": "Coverage Gate (4-axis nightly llvm-cov)", "status": "completed", "conclusion": "success", "check_suite": {"id": 9001}},
            {"name": "Fail-Fast Cancel (CI Gate)", "status": "completed", "conclusion": "skipped", "check_suite": {"id": 9001}},
            {"name": "Fail-Fast Cancel (Supply-Chain Gate)", "status": "completed", "conclusion": "skipped", "check_suite": {"id": 9001}},
            {"name": "Fail-Fast Cancel (Coverage Gate)", "status": "completed", "conclusion": "skipped", "check_suite": {"id": 9001}}
        ]}).to_string();
        prop_assert_eq!(evaluate_what_if_check_runs(&passed, &full_wf_req, &wd_suites), Ok(WhatIfCheckVerdict::Passed));
        // Merge Conflict Gate SKIPPED alone with non-empty required checks returns Pending (never Empty).
        let mc_skipped_alone = json!({"check_runs": [
            {"name": "Merge Conflict Gate", "status": "completed", "conclusion": "skipped", "check_suite": {"id": 9001}}
        ]}).to_string();
        prop_assert_eq!(
            evaluate_what_if_check_runs(&mc_skipped_alone, &req, &wd_suites),
            Ok(WhatIfCheckVerdict::Pending(vec!["CI Gate".to_owned()]))
        );
        // Unverified suite on Merge Conflict Gate SKIPPED fails closed.
        let unverified_mc_fail = matches!(
            evaluate_what_if_check_runs(&mc_skipped_alone, &req, &empty_suites),
            Ok(WhatIfCheckVerdict::Failed(_))
        );
        prop_assert!(unverified_mc_fail);
        let only_non_passing_helpers = json!({"check_runs": [
            {"name": "Merge Conflict Gate", "status": "completed", "conclusion": "skipped", "check_suite": {"id": 9001}},
            {"name": "Fail-Fast Cancel (CI Gate)", "status": "completed", "conclusion": "success", "check_suite": {"id": 9001}}
        ]}).to_string();
        prop_assert_eq!(
            evaluate_what_if_check_runs(&only_non_passing_helpers, &BTreeSet::new(), &wd_suites),
            Ok(WhatIfCheckVerdict::Pending(vec![
                "awaiting verification gates for workflow_dispatch run".to_owned(),
            ]))
        );
        // Mixed-suite regression: unrelated passing suite must not satisfy an empty-required-checks
        // verified workflow_dispatch suite that has not passed any verification gate yet.
        let mixed_suite_pending = json!({"check_runs": [
            {"name": "External Lint", "status": "completed", "conclusion": "success", "check_suite": {"id": 7777}},
            {"name": "Merge Conflict Gate", "status": "completed", "conclusion": "skipped", "check_suite": {"id": 9001}}
        ]}).to_string();
        prop_assert_eq!(
            evaluate_what_if_check_runs(&mixed_suite_pending, &BTreeSet::new(), &wd_suites),
            Ok(WhatIfCheckVerdict::Pending(vec![
                "awaiting verification gates for workflow_dispatch run".to_owned(),
            ]))
        );
        // Passing a gate inside the verified workflow_dispatch suite itself yields Passed.
        let verified_dispatch_pass = json!({"check_runs": [
            {"name": "Merge Conflict Gate", "status": "completed", "conclusion": "skipped", "check_suite": {"id": 9001}},
            {"name": "CI Gate", "status": "completed", "conclusion": "success", "check_suite": {"id": 9001}}
        ]}).to_string();
        prop_assert_eq!(
            evaluate_what_if_check_runs(&verified_dispatch_pass, &BTreeSet::new(), &wd_suites),
            Ok(WhatIfCheckVerdict::Passed)
        );
        // Mixed-suite regression with non-empty required checks: an unrelated earlier suite
        // passing CI Gate must not satisfy a verified workflow_dispatch suite.
        let mixed_req_suite_pending = json!({"check_runs": [
            {"name": "CI Gate", "status": "completed", "conclusion": "success", "check_suite": {"id": 7777}},
            {"name": "Merge Conflict Gate", "status": "completed", "conclusion": "skipped", "check_suite": {"id": 9001}}
        ]}).to_string();
        prop_assert_eq!(
            evaluate_what_if_check_runs(&mixed_req_suite_pending, &req, &wd_suites),
            Ok(WhatIfCheckVerdict::Pending(vec!["CI Gate".to_owned()]))
        );
        // Verified workflow_dispatch FailFastHelper alone returns Pending.
        let verified_helper_only = json!({"check_runs": [
            {"name": "Fail-Fast Cancel (CI Gate)", "status": "completed", "conclusion": "skipped", "check_suite": {"id": 9001}}
        ]}).to_string();
        prop_assert_eq!(
            evaluate_what_if_check_runs(&verified_helper_only, &BTreeSet::new(), &wd_suites),
            Ok(WhatIfCheckVerdict::Pending(vec![
                "awaiting verification gates for workflow_dispatch run".to_owned(),
            ]))
        );
        let only_unverified_helper = json!({"check_runs": [
            {"name": "Fail-Fast Cancel (CI Gate)", "status": "completed", "conclusion": "skipped"}
        ]}).to_string();
        prop_assert_eq!(
            evaluate_what_if_check_runs(&only_unverified_helper, &BTreeSet::new(), &empty_suites),
            Ok(WhatIfCheckVerdict::Empty)
        );
        let skipped_other = json!({"check_runs": [
            {"name": "Other Gate", "status": "completed", "conclusion": "skipped", "check_suite": {"id": 9001}}
        ]}).to_string();
        let is_skip_fail =
            matches!(evaluate_what_if_check_runs(&skipped_other, &req, &wd_suites), Ok(WhatIfCheckVerdict::Failed(_)));
        prop_assert!(is_skip_fail);

        // parse_workflow_dispatch_check_suite_ids filtering and errors
        if let Ok(expected_head) = FullGitSha::try_new(sha('b')) {
            let wd_pages = json!([{
                "workflow_runs": [
                    {"event": "workflow_dispatch", "head_sha": sha('b'), "check_suite_id": 9001},
                    {"event": "pull_request", "head_sha": sha('b'), "check_suite_id": 9002},
                    {"event": "workflow_dispatch", "head_sha": sha('a'), "check_suite_id": 9003},
                    {"event": "workflow_dispatch", "head_sha": sha('b'), "check_suite_id": 0},
                    {"event": "workflow_dispatch", "head_sha": sha('b')}
                ]
            }]).to_string();
            prop_assert_eq!(
                parse_workflow_dispatch_check_suite_ids(&wd_pages, &expected_head),
                Ok(BTreeSet::from([9001]))
            );
            prop_assert!(parse_workflow_dispatch_check_suite_ids("[]", &expected_head).is_err());
            let bad_wd = "{bad";
            prop_assert!(parse_workflow_dispatch_check_suite_ids(bad_wd, &expected_head).is_err());
        }

        // format_outcome: non-collapsed vs collapsed, with & without dependency_removed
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
            let o1 = super::TryReparentOutcome {
                branch: br_n.clone(),
                parent: pa_n.clone(),
                grandparent: gp_n.clone(),
                remote: rm_n.clone(),
                target_kind: ReparentTargetKind::GrandparentHead,
                target_sha: t_sha.clone(),
                reparented_head: h_sha.clone(),
                commit_count: 1,
                what_if_ref: None,
                what_if_ci: WhatIfCiState::NotRequested,
                rti_commits_verified: 0,
                collapsed: false,
                dependency_removed: None,
            };
            prop_assert!(format_outcome(&o1).contains("verified `"));
            let o2 = super::TryReparentOutcome {
                collapsed: true,
                rti_commits_verified: 1,
                dependency_removed: Some((t_id, d_id)),
                ..o1
            };
            let s2 = format_outcome(&o2);
            prop_assert!(s2.contains("collapsed `"));
            prop_assert!(s2.contains("removed plan.yaml edge"));
        }
    }

    #[test]
    fn run_with_runner_exercises_stage1_bisect_what_if_ci_stage3_rti_and_collapse_paths(
        hex_seed in 0u8..6,
    ) {
        let _ = hex_seed;
        let repo = Path::new("/tmp/repo");
        let owned = OwnedTempDir::create_exclusive_in(&std::env::temp_dir())
            .map_err(TestCaseError::fail)?;
        let wt = &owned;
        let gp_sha = sha('1');
        let fp_sha = sha('2');
        let pa_sha = sha('3');
        let br_sha = sha('4');
        let rep_sha = sha('5');
        let p1_sha = sha('6');
        let p2_sha = sha('7');

        let rules_json = json!([{
            "type": "required_status_checks",
            "parameters": {"required_status_checks": [{"context": "CI Gate"}]}
        }]).to_string();
        let ci_passed = json!({"check_runs": [{"name": "CI Gate", "status": "completed", "conclusion": "success"}]}).to_string();
        let ci_failed = json!({"check_runs": [{"name": "CI Gate", "status": "completed", "conclusion": "failure"}]}).to_string();
        let ci_pending = json!({"check_runs": [{"name": "CI Gate", "status": "in_progress"}]}).to_string();
        let ci_empty = json!({"check_runs": []}).to_string();
        let br_meta = format!("{br_sha}\x1fDev\x1fdev@example.com\x1f1700000010\n");
        let target_ts = "1700000000\n";
        let ls_unmerged = || ok_out("100644 deadbeef 1\tf.rs\n");

        // 1) Happy local-only run via PR-inferred parent + remote parent fallback + run_and_print!
        let mut r1 = ScriptedRunner::new(vec![
            ok_out("parent\n"),     // gh pr view baseRefName
            ok_out(&gp_sha),        // rev-parse origin/main
            fail_out("no local"),   // rev-parse parent (local miss -> fallback to origin/parent)
            ok_out(&pa_sha),        // rev-parse origin/parent
            ok_out(&br_sha),        // rev-parse child
            ok_out(&gp_sha),        // merge-base == gp_sha
            ok_out(&br_meta),       // log source commit metadata
            ok_out(target_ts),      // show target timestamp
            ok_out(""),             // worktree add
            ok_out(""),             // cherry-pick
            ok_out(&rep_sha),       // rev-parse HEAD
            ok_out(""),             // cargo xtask check
            ok_out(""),             // cargo xtask test
            ok_out(""),             // worktree remove
        ]);
        let res1 = run_and_print(repo, &["child".to_owned(), "--onto=main".to_owned()], wt, "dag-chart", &mut r1);
        prop_assert!(res1.is_ok());
        // Error path of run_and_print on ScriptedRunner so one monomorphization covers both Ok and Err
        let mut r1_err = ScriptedRunner::new(Vec::new());
        prop_assert!(run_and_print(repo, &["--bad".to_owned()], wt, "dag-chart", &mut r1_err).is_err());

        // 2) Parent inference errors: gh failure, invalid branch name, equal to child
        let mut r_gh_err = ScriptedRunner::new(vec![fail_out("no pr")]);
        prop_assert!(run_with_runner(repo, &["child".to_owned(), "--onto=main".to_owned()], wt, "dc", &mut r_gh_err).is_err());
        let mut r_bad_p = ScriptedRunner::new(vec![ok_out("bad..parent")]);
        prop_assert!(run_with_runner(repo, &["child".to_owned(), "--onto=main".to_owned()], wt, "dc", &mut r_bad_p).is_err());
        let mut r_eq_p = ScriptedRunner::new(vec![ok_out("child")]);
        prop_assert!(run_with_runner(repo, &["child".to_owned(), "--onto=main".to_owned()], wt, "dc", &mut r_eq_p).is_err());

        // 3) Empty branch commits beyond parent + early rev-parse/merge-base/log failures
        let base_args = vec!["child".to_owned(), "--onto=main".to_owned(), "--parent=parent".to_owned()];
        let mut r_empty_br = ScriptedRunner::new(vec![
            ok_out(&gp_sha), ok_out(&pa_sha), ok_out(&br_sha), ok_out(&gp_sha), ok_out(""),
        ]);
        prop_assert!(run_with_runner(repo, &base_args, wt, "dc", &mut r_empty_br).is_err());
        for fail_idx in 0..5 {
            let mut seq = vec![ok_out(&gp_sha), ok_out(&pa_sha), ok_out(&br_sha), ok_out(&gp_sha), ok_out(&br_meta)];
            seq[fail_idx] = fail_out("boom");
            if fail_idx == 1 {
                seq.insert(2, fail_out("boom remote"));
            }
            let mut r = ScriptedRunner::new(seq);
            prop_assert!(run_with_runner(repo, &base_args, wt, "dc", &mut r).is_err());
        }

        // 4) Conflict on gp_head -> fallback to fork_point reuses worktree -> succeeds! Also conflict on both -> Err!
        let mut r_fp = ScriptedRunner::new(vec![
            ok_out(&gp_sha), ok_out(&pa_sha), ok_out(&br_sha), ok_out(&fp_sha), ok_out(&br_meta), ok_out(target_ts),
            ok_out(""), fail_out("conflict"), ls_unmerged(), ok_out(""), // gp_head fails & aborts
            ok_out(target_ts), ok_out(""), ok_out(""), ok_out(""), ok_out(&rep_sha), ok_out(""), ok_out(""), ok_out(""), // show ts + reset_to(fp) + replay + check + test + remove
        ]);
        let out_fp = run_with_runner(repo, &base_args, wt, "dc", &mut r_fp);
        prop_assert!(out_fp.is_ok());
        if let Ok(o) = out_fp {
            prop_assert_eq!(o.target_kind, ReparentTargetKind::ForkPoint);
        }

        let mut r_both_conf = ScriptedRunner::new(vec![
            ok_out(&gp_sha), ok_out(&pa_sha), ok_out(&br_sha), ok_out(&fp_sha), ok_out(&br_meta), ok_out(target_ts),
            ok_out(""), fail_out("c1"), ls_unmerged(), ok_out(""),
            ok_out(target_ts), ok_out(""), ok_out(""), fail_out("c2"), ls_unmerged(), ok_out(""), ok_out(""),
        ]);
        prop_assert!(run_with_runner(repo, &base_args, wt, "dc", &mut r_both_conf).is_err());

        // 5) Stage 1 worktree add err / cherry-pick spawn err / rev-parse HEAD err / local check err / local test err
        let mut r_wt_err = ScriptedRunner::new(vec![
            ok_out(&gp_sha), ok_out(&pa_sha), ok_out(&br_sha), ok_out(&gp_sha), ok_out(&br_meta), ok_out(target_ts),
            fail_out("wt add fail"), ok_out(""),
        ]);
        prop_assert!(run_with_runner(repo, &base_args, wt, "dc", &mut r_wt_err).is_err());
        let mut r_cp_spawn = ScriptedRunner::new(vec![
            ok_out(&gp_sha), ok_out(&pa_sha), ok_out(&br_sha), ok_out(&gp_sha), ok_out(&br_meta), ok_out(target_ts),
            ok_out(""), err_out("spawn err"), ok_out(""),
        ]);
        prop_assert!(run_with_runner(repo, &base_args, wt, "dc", &mut r_cp_spawn).is_err());
        let mut r_head_err = ScriptedRunner::new(vec![
            ok_out(&gp_sha), ok_out(&pa_sha), ok_out(&br_sha), ok_out(&gp_sha), ok_out(&br_meta), ok_out(target_ts),
            ok_out(""), ok_out(""), fail_out("bad head"), ok_out(""),
        ]);
        prop_assert!(run_with_runner(repo, &base_args, wt, "dc", &mut r_head_err).is_err());
        let mut r_chk_fail = ScriptedRunner::new(vec![
            ok_out(&gp_sha), ok_out(&pa_sha), ok_out(&br_sha), ok_out(&gp_sha), ok_out(&br_meta), ok_out(target_ts),
            ok_out(""), ok_out(""), ok_out(&rep_sha), fail_out("check fail"), ok_out(""),
        ]);
        prop_assert!(run_with_runner(repo, &base_args, wt, "dc", &mut r_chk_fail).is_err());
        let mut r_tst_fail = ScriptedRunner::new(vec![
            ok_out(&gp_sha), ok_out(&pa_sha), ok_out(&br_sha), ok_out(&gp_sha), ok_out(&br_meta), ok_out(target_ts),
            ok_out(""), ok_out(""), ok_out(&rep_sha), ok_out(""), fail_out("test fail"), ok_out(""),
        ]);
        prop_assert!(run_with_runner(repo, &base_args, wt, "dc", &mut r_tst_fail).is_err());

        // 6) --bisect-parent-prefix: empty parent commits, no passing prefix, passing prefix (ok & test fail & replay fail)
        let mut bisect_args = base_args.clone();
        bisect_args.push("--bisect-parent-prefix".to_owned());
        // Empty unmerged parent commits after local check fails
        let mut r_b_empty = ScriptedRunner::new(vec![
            ok_out(&gp_sha), ok_out(&pa_sha), ok_out(&br_sha), ok_out(&gp_sha), ok_out(&br_meta), ok_out(target_ts),
            ok_out(""), ok_out(""), ok_out(&rep_sha), gate_reject_out("chk fail"),
            ok_out(""), ok_out(""), // rev-list fork..parent empty + remove
        ]);
        prop_assert!(run_with_runner(repo, &bisect_args, wt, "dc", &mut r_b_empty).is_err());
        // rev-list err
        let mut r_b_rl_err = ScriptedRunner::new(vec![
            ok_out(&gp_sha), ok_out(&pa_sha), ok_out(&br_sha), ok_out(&gp_sha), ok_out(&br_meta), ok_out(target_ts),
            ok_out(""), ok_out(""), ok_out(&rep_sha), gate_reject_out("chk fail"),
            fail_out("rl fail"), ok_out(""),
        ]);
        prop_assert!(run_with_runner(repo, &bisect_args, wt, "dc", &mut r_b_rl_err).is_err());
        // 2 parent commits: mid=1 fails check, lo=2 ends -> no passing prefix
        let two_parents = format!("{p1_sha}\n{p2_sha}\n");
        let mut r_b_none = ScriptedRunner::new(vec![
            ok_out(&gp_sha), ok_out(&pa_sha), ok_out(&br_sha), ok_out(&gp_sha), ok_out(&br_meta), ok_out(target_ts),
            ok_out(""), ok_out(""), ok_out(&rep_sha), gate_reject_out("chk fail"),
            ok_out(&two_parents),
            ok_out(target_ts), ok_out(""), ok_out(""), ok_out(""), ok_out(&rep_sha), gate_reject_out("mid1 fail"), ok_out(""),
        ]);
        prop_assert!(run_with_runner(repo, &bisect_args, wt, "dc", &mut r_b_none).is_err());
        // 2 parent commits: mid=1 passes check (hi=1), mid=0 conflicts (lo=1) -> replay best & test passes!
        let mut r_b_ok = ScriptedRunner::new(vec![
            ok_out(&gp_sha), ok_out(&pa_sha), ok_out(&br_sha), ok_out(&gp_sha), ok_out(&br_meta), ok_out(target_ts),
            ok_out(""), fail_out("gp conf"), ls_unmerged(), ok_out(""),
            ok_out(&two_parents),
            // mid=1 (p2_sha): show ts + reset_to + replay ok + check ok
            ok_out(target_ts), ok_out(""), ok_out(""), ok_out(""), ok_out(&rep_sha), ok_out(""),
            // mid=0 (p1_sha): show ts + reset_to + conflict + ls-files -u + abort
            ok_out(target_ts), ok_out(""), ok_out(""), fail_out("p1 conf"), ls_unmerged(), ok_out(""),
            // final show ts + reset_to + replay on best_target (p2_sha) + local test ok + worktree remove
            ok_out(target_ts), ok_out(""), ok_out(""), ok_out(""), ok_out(&rep_sha), ok_out(""), ok_out(""),
        ]);
        let b_res = run_with_runner(repo, &bisect_args, wt, "dc", &mut r_b_ok);
        prop_assert!(b_res.is_ok());
        if let Ok(o) = b_res {
            prop_assert_eq!(o.target_kind, ReparentTargetKind::ParentPrefix);
        }
        // Bisect final replay conflict + bisect final test failure + bisect stage1 spawn err
        let mut r_b_final_conf = ScriptedRunner::new(vec![
            ok_out(&gp_sha), ok_out(&pa_sha), ok_out(&br_sha), ok_out(&gp_sha), ok_out(&br_meta), ok_out(target_ts),
            ok_out(""), fail_out("gp conf"), ls_unmerged(), ok_out(""),
            ok_out(&p1_sha),
            ok_out(target_ts), ok_out(""), ok_out(""), ok_out(""), ok_out(&rep_sha), ok_out(""),
            ok_out(target_ts), ok_out(""), ok_out(""), fail_out("final conf"), ls_unmerged(), ok_out(""), ok_out(""),
        ]);
        prop_assert!(run_with_runner(repo, &bisect_args, wt, "dc", &mut r_b_final_conf).is_err());
        let mut r_b_final_tst = ScriptedRunner::new(vec![
            ok_out(&gp_sha), ok_out(&pa_sha), ok_out(&br_sha), ok_out(&gp_sha), ok_out(&br_meta), ok_out(target_ts),
            ok_out(""), fail_out("gp conf"), ls_unmerged(), ok_out(""),
            ok_out(&p1_sha),
            ok_out(target_ts), ok_out(""), ok_out(""), ok_out(""), ok_out(&rep_sha), ok_out(""),
            ok_out(target_ts), ok_out(""), ok_out(""), ok_out(""), ok_out(&rep_sha), fail_out("final test fail"), ok_out(""),
        ]);
        prop_assert!(run_with_runner(repo, &bisect_args, wt, "dc", &mut r_b_final_tst).is_err());
        let mut r_b_spawn_err = ScriptedRunner::new(vec![
            ok_out(&gp_sha), ok_out(&pa_sha), ok_out(&br_sha), ok_out(&gp_sha), ok_out(&br_meta), ok_out(target_ts),
            ok_out(""), fail_out("gp conf"), ls_unmerged(), ok_out(""),
            ok_out(&p1_sha),
            ok_out(target_ts), fail_out("wt err"), ok_out(""),
        ]);
        prop_assert!(run_with_runner(repo, &bisect_args, wt, "dc", &mut r_b_spawn_err).is_err());

        // 7) --push-what-if paths: Empty (dispatches push + workflow), Pending (dispatched), Failed, Passed, plus API errors
        let mut wif_args = base_args.clone();
        wif_args.push("--push-what-if".to_owned());
        let stage2_prefix = || {
            vec![
                ok_out(&gp_sha), ok_out(&pa_sha), ok_out(&br_sha), ok_out(&gp_sha), ok_out(&br_meta), ok_out(target_ts),
                ok_out(""), ok_out(""), ok_out(&rep_sha), ok_out(""), ok_out(""),
            ]
        };
        // Empty -> push + workflow run -> Dispatched
        let mut s_empty = stage2_prefix();
        s_empty.extend([ok_out("dkubb/symbiote"), ok_out(&rules_json), ok_out(&ci_empty), ok_out(""), ok_out(""), ok_out("")]);
        let mut r_we = ScriptedRunner::new(s_empty);
        let o_we = run_with_runner(repo, &wif_args, wt, "dc", &mut r_we);
        prop_assert!(o_we.is_ok());
        // Pending -> Dispatched
        let mut s_pend = stage2_prefix();
        s_pend.extend([ok_out("dkubb/symbiote"), ok_out(&rules_json), ok_out(&ci_pending), ok_out("")]);
        let mut r_wp = ScriptedRunner::new(s_pend);
        prop_assert!(run_with_runner(repo, &wif_args, wt, "dc", &mut r_wp).is_ok());
        // Skipped Merge Conflict Gate alone from verified workflow_dispatch suite -> Pending -> Dispatched (no duplicate push)
        let ci_mc_skipped = json!({"check_runs": [{"name": "Merge Conflict Gate", "status": "completed", "conclusion": "skipped", "check_suite": {"id": 9001}}]}).to_string();
        let wd_runs_ok = json!([{"workflow_runs": [{"event": "workflow_dispatch", "head_sha": rep_sha, "check_suite_id": 9001}]}]).to_string();
        let mut s_wd_pend = stage2_prefix();
        s_wd_pend.extend([ok_out("dkubb/symbiote"), ok_out(&rules_json), ok_out(&ci_mc_skipped), ok_out(&wd_runs_ok), ok_out("")]);
        prop_assert!(run_with_runner(repo, &wif_args, wt, "dc", &mut ScriptedRunner::new(s_wd_pend)).is_ok());
        // Helper-only verified workflow_dispatch response with empty required checks -> Pending -> Dispatched (no duplicate push)
        let ci_helper_only = json!({"check_runs": [{"name": "Fail-Fast Cancel (CI Gate)", "status": "completed", "conclusion": "skipped", "check_suite": {"id": 9001}}]}).to_string();
        let mut s_helper_pend = stage2_prefix();
        s_helper_pend.extend([ok_out("dkubb/symbiote"), ok_out("[]"), ok_out(&ci_helper_only), ok_out(&wd_runs_ok), ok_out("")]);
        prop_assert!(run_with_runner(repo, &wif_args, wt, "dc", &mut ScriptedRunner::new(s_helper_pend)).is_ok());
        // Mixed-suite check_runs with VerificationGate carrying a check_suite ID alongside skipped Merge Conflict Gate -> Pending
        let ci_mixed_suite = json!({"check_runs": [
            {"name": "External Lint", "status": "completed", "conclusion": "success", "check_suite": {"id": 7777}},
            {"name": "Merge Conflict Gate", "status": "completed", "conclusion": "skipped", "check_suite": {"id": 9001}}
        ]}).to_string();
        let mut s_mixed_pend = stage2_prefix();
        s_mixed_pend.extend([ok_out("dkubb/symbiote"), ok_out("[]"), ok_out(&ci_mixed_suite), ok_out(&wd_runs_ok), ok_out("")]);
        prop_assert!(run_with_runner(repo, &wif_args, wt, "dc", &mut ScriptedRunner::new(s_mixed_pend)).is_ok());
        // Workflow dispatch runs API failure and invalid JSON fail closed
        let mut s_wd_err = stage2_prefix();
        s_wd_err.extend([ok_out("dkubb/symbiote"), ok_out(&rules_json), ok_out(&ci_mc_skipped), fail_out("wd err"), ok_out("")]);
        prop_assert!(run_with_runner(repo, &wif_args, wt, "dc", &mut ScriptedRunner::new(s_wd_err)).is_err());
        let mut s_wd_bad = stage2_prefix();
        s_wd_bad.extend([ok_out("dkubb/symbiote"), ok_out(&rules_json), ok_out(&ci_mc_skipped), ok_out("{bad"), ok_out("")]);
        prop_assert!(run_with_runner(repo, &wif_args, wt, "dc", &mut ScriptedRunner::new(s_wd_bad)).is_err());
        // Failed -> Err + deletes remote temp ref
        let mut s_fail = stage2_prefix();
        s_fail.extend([ok_out("dkubb/symbiote"), ok_out(&rules_json), ok_out(&ci_failed), ok_out(""), ok_out("")]);
        let mut r_wf = ScriptedRunner::new(s_fail);
        prop_assert!(run_with_runner(repo, &wif_args, wt, "dc", &mut r_wf).is_err());
        // API errors (repo view, branch rules, check runs, bad json, push err, workflow err)
        for bad_step in [0usize, 1, 2, 3, 4, 5] {
            let mut s = stage2_prefix();
            let mut tail = vec![ok_out("dkubb/symbiote"), ok_out(&rules_json), ok_out(&ci_empty), ok_out(""), ok_out("")];
            match bad_step {
                0 => tail[0] = fail_out("no repo"),
                1 => tail[1] = fail_out("no rules"),
                2 => tail[2] = fail_out("no checks"),
                3 => tail[2] = ok_out("{bad"),
                4 => tail[3] = fail_out("push fail"),
                _ => tail[4] = fail_out("wf fail"),
            }
            tail.push(ok_out("")); // worktree remove
            s.extend(tail);
            let mut r = ScriptedRunner::new(s);
            prop_assert!(run_with_runner(repo, &wif_args, wt, "dc", &mut r).is_err());
        }

        // 8) --collapse paths: Empty err, Pending err, Passed -> RTI ok + CAS ok + no task_edge / with task_edge + RTI fail + CAS fail + dag-chart fail + rev-list/checkout fail
        let mut col_args = base_args.clone();
        col_args.push("--collapse".to_owned());
        // Collapse with Empty CI -> Err
        let mut sc_e = stage2_prefix();
        sc_e.extend([ok_out("dkubb/symbiote"), ok_out(&rules_json), ok_out(&ci_empty), ok_out(""), ok_out("")]);
        prop_assert!(run_with_runner(repo, &col_args, wt, "dc", &mut ScriptedRunner::new(sc_e)).is_err());
        // Collapse with Pending CI -> Err
        let mut sc_p = stage2_prefix();
        sc_p.extend([ok_out("dkubb/symbiote"), ok_out(&rules_json), ok_out(&ci_pending), ok_out(""), ok_out("")]);
        prop_assert!(run_with_runner(repo, &col_args, wt, "dc", &mut ScriptedRunner::new(sc_p)).is_err());
        // Collapse with Passed CI, NO task_edge -> Ok!
        let mut sc_ok = stage2_prefix();
        sc_ok.extend([
            ok_out("dkubb/symbiote"), ok_out(&rules_json), ok_out(&ci_passed),
            ok_out(&rep_sha), ok_out(""), ok_out(""), // stage3 rev-list, checkout, rti
            ok_out(""), // update-ref CAS
            ok_out(""), // delete remote temp ref
            ok_out(""), // remove worktree
        ]);
        prop_assert!(run_with_runner(repo, &col_args, wt, "dc", &mut ScriptedRunner::new(sc_ok)).is_ok());

        // Collapse with task_edge -> Ok, and failure on rev-list / checkout / rti / CAS / dag-chart!
        let mut col_edge_args = col_args;
        col_edge_args.extend(["--task=T-C".to_owned(), "--dep=T-P".to_owned()]);
        let mut sce_ok = stage2_prefix();
        sce_ok.extend([
            ok_out("dkubb/symbiote"), ok_out(&rules_json), ok_out(&ci_passed),
            ok_out(&rep_sha), ok_out(""), ok_out(""),
            ok_out(""), ok_out(""), ok_out(""), ok_out(""),
        ]);
        prop_assert!(run_with_runner(repo, &col_edge_args, wt, "dc", &mut ScriptedRunner::new(sce_ok)).is_ok());

        for fail_idx in 0..5 {
            let mut s = stage2_prefix();
            let mut tail = vec![
                ok_out("dkubb/symbiote"), ok_out(&rules_json), ok_out(&ci_passed),
                ok_out(&rep_sha), ok_out(""), ok_out(""), ok_out(""), ok_out(""),
            ];
            tail[3 + fail_idx] = fail_out("collapse step fail");
            tail.extend([ok_out(""), ok_out("")]); // cleanup delete ref + remove worktree
            s.extend(tail);
            prop_assert!(run_with_runner(repo, &col_edge_args, wt, "dc", &mut ScriptedRunner::new(s)).is_err());
        }
        // Invalid SHAs on merge-base, rev-list, reparented HEAD, bisect rev-list, final replay err, repo nwo, branch rules, and stage3 rev-list!
        let mut r_bad_mb = ScriptedRunner::new(vec![ok_out(&gp_sha), ok_out(&pa_sha), ok_out(&br_sha), ok_out("not-a-sha")]);
        prop_assert!(run_with_runner(repo, &base_args, wt, "dc", &mut r_bad_mb).is_err());
        let mut r_bad_rl = ScriptedRunner::new(vec![ok_out(&gp_sha), ok_out(&pa_sha), ok_out(&br_sha), ok_out(&gp_sha), ok_out("not-a-sha")]);
        prop_assert!(run_with_runner(repo, &base_args, wt, "dc", &mut r_bad_rl).is_err());
        let mut r_bad_rh = ScriptedRunner::new(vec![
            ok_out(&gp_sha), ok_out(&pa_sha), ok_out(&br_sha), ok_out(&gp_sha), ok_out(&br_sha),
            ok_out(""), ok_out(""), ok_out("not-a-sha"),
        ]);
        prop_assert!(run_with_runner(repo, &base_args, wt, "dc", &mut r_bad_rh).is_err());
        let mut r_bad_brl = ScriptedRunner::new(vec![
            ok_out(&gp_sha), ok_out(&pa_sha), ok_out(&br_sha), ok_out(&gp_sha), ok_out(&br_sha),
            ok_out(""), fail_out("conf"), ok_out(""), ok_out(""),
            ok_out("not-a-sha"),
        ]);
        prop_assert!(run_with_runner(repo, &bisect_args, wt, "dc", &mut r_bad_brl).is_err());
        let mut r_b_final_err = ScriptedRunner::new(vec![
            ok_out(&gp_sha), ok_out(&pa_sha), ok_out(&br_sha), ok_out(&gp_sha), ok_out(&br_sha),
            ok_out(""), fail_out("conf"), ok_out(""), ok_out(""),
            ok_out(&p1_sha),
            ok_out(""), ok_out(""), ok_out(&rep_sha), ok_out(""), ok_out(""),
            fail_out("wt add err on final"),
        ]);
        prop_assert!(run_with_runner(repo, &bisect_args, wt, "dc", &mut r_b_final_err).is_err());
        let mut s_bad_nwo = stage2_prefix();
        s_bad_nwo.extend([ok_out("not-nwo"), ok_out("")]);
        prop_assert!(run_with_runner(repo, &wif_args, wt, "dc", &mut ScriptedRunner::new(s_bad_nwo)).is_err());
        let mut s_bad_rules = stage2_prefix();
        s_bad_rules.extend([ok_out("dkubb/symbiote"), ok_out("{bad"), ok_out("")]);
        prop_assert!(run_with_runner(repo, &wif_args, wt, "dc", &mut ScriptedRunner::new(s_bad_rules)).is_err());
        let mut s_bad_s3 = stage2_prefix();
        s_bad_s3.extend([ok_out("dkubb/symbiote"), ok_out(&rules_json), ok_out(&ci_passed), ok_out("not-a-sha"), ok_out(""), ok_out("")]);
        prop_assert!(run_with_runner(repo, &col_edge_args, wt, "dc", &mut ScriptedRunner::new(s_bad_s3)).is_err());

        // Overlong branch name in finish_after_local_stage2 -> derive_what_if_ref fails!
        let long_br = "a".repeat(250);
        let mut s_long = stage2_prefix();
        s_long.push(ok_out(""));
        prop_assert!(
            run_with_runner(
                repo,
                &[long_br, "--onto=main".to_owned(), "--parent=parent".to_owned(), "--push-what-if".to_owned()],
                wt,
                "dc",
                &mut ScriptedRunner::new(s_long),
            )
            .is_err()
        );
    }
}
