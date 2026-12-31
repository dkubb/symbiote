use std::collections::VecDeque;
use std::path::Path;
use std::process::ExitCode;
use std::time::Duration;

use proptest::prelude::*;

use crate::domain::{FullGitSha, RepoSlug};
use crate::merge_pr::{CommandOutput, CommandRunner};

use super::{
    ACTIVE_WORKFLOW_RUN_STATUSES, AncestryEvidence, CiFailFastExitDisposition, CiFailFastOutcome,
    CompareStatus, DependentRunDecision, EXIT_PARTIAL_DEPENDENT_ERRORS,
    InvalidWorkflowFileNameError, Layer3BudgetStatus, ObservedWorkflowJobs,
    RECONCILIATION_WORKFLOW_RUN_STATUSES, SelfRunCancelDecision, SelfRunSiblingProbe,
    WorkflowFileName, WorkflowRunId, WorkflowRunStatus, WorkflowRunsListingCompleteness,
    clamped_layer3_call_timeout_ms, classify_layer3_budget, classify_self_run_siblings,
    classify_workflow_runs_listing, decide_dependent_run, decide_exit_disposition,
    decide_self_run_cancel, elapsed_duration_ms, exit_code_for_disposition, format_outcome,
    format_partial_error_diagnostic, is_active_sibling_gate_job, layer2_self_cancel_failed,
    needs_ancestry_check, parse_args, parse_compare_status, parse_workflow_jobs_pages,
    parse_workflow_run_status, parse_workflow_runs_pages, run, run_and_print, run_with_runner,
    run_with_runner_and_clock,
};

const EMPTY_RUNS_PAGES: &str = r#"[{"total_count":0,"workflow_runs":[]}]"#;

#[derive(Clone)]
enum ScriptStep {
    Output { prog: String, args: Vec<String>, out: CommandOutput },
    Error { prog: String, args: Vec<String>, err: String },
}

struct ScriptedRunner {
    responses: VecDeque<ScriptStep>,
    recorded_timeouts: Vec<Option<Duration>>,
}

impl ScriptedRunner {
    fn from_steps(steps: Vec<ScriptStep>) -> Self {
        Self { responses: steps.into(), recorded_timeouts: Vec::new() }
    }

    fn is_drained(&self) -> bool {
        self.responses.is_empty()
    }

    fn pop_expected(&mut self, program: &str, args: &[&str]) -> Result<CommandOutput, String> {
        let actual_args: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
        match self.responses.pop_front() {
            Some(ScriptStep::Output { prog, args: expected_args, out }) => {
                if program != prog || actual_args != expected_args {
                    return Err(format!(
                        "command mismatch: expected `{prog} {}`, got `{program} {}`",
                        expected_args.join(" "),
                        actual_args.join(" "),
                    ));
                }
                Ok(out)
            }
            Some(ScriptStep::Error { prog, args: expected_args, err }) => {
                if program != prog || actual_args != expected_args {
                    return Err(format!(
                        "command mismatch: expected `{prog} {}`, got `{program} {}`",
                        expected_args.join(" "),
                        actual_args.join(" "),
                    ));
                }
                Err(err)
            }
            None => Err(format!("unexpected command `{program} {}`", actual_args.join(" "))),
        }
    }
}

impl CommandRunner for ScriptedRunner {
    fn run(&mut self, program: &str, args: &[&str], _cwd: &Path) -> Result<CommandOutput, String> {
        self.recorded_timeouts.push(None);
        self.pop_expected(program, args)
    }

    fn run_with_timeout(
        &mut self,
        program: &str,
        args: &[&str],
        _cwd: &Path,
        timeout: Duration,
    ) -> Result<CommandOutput, String> {
        self.recorded_timeouts.push(Some(timeout));
        self.pop_expected(program, args)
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

fn ok_step(prog: &str, args: &[&str], stdout: impl Into<String>) -> ScriptStep {
    ScriptStep::Output {
        prog: prog.to_owned(),
        args: args.iter().map(|s| (*s).to_owned()).collect(),
        out: CommandOutput { status_code: Some(0), stdout: stdout.into(), stderr: String::new() },
    }
}

fn err_step(prog: &str, args: &[&str], stderr: &str) -> ScriptStep {
    ScriptStep::Output {
        prog: prog.to_owned(),
        args: args.iter().map(|s| (*s).to_owned()).collect(),
        out: CommandOutput {
            status_code: Some(1),
            stdout: String::new(),
            stderr: stderr.to_owned(),
        },
    }
}

fn spawn_err_step(prog: &str, args: &[&str], err: &str) -> ScriptStep {
    ScriptStep::Error {
        prog: prog.to_owned(),
        args: args.iter().map(|s| (*s).to_owned()).collect(),
        err: err.to_owned(),
    }
}

fn runs_ep(repo: &str, workflow: &str, status: WorkflowRunStatus) -> String {
    format!(
        "repos/{repo}/actions/workflows/{workflow}/runs?status={}&per_page=100",
        status.as_str()
    )
}

fn sweep_eps(repo: &str, workflow: &str) -> Vec<String> {
    ACTIVE_WORKFLOW_RUN_STATUSES
        .into_iter()
        .chain(RECONCILIATION_WORKFLOW_RUN_STATUSES)
        .map(|st| runs_ep(repo, workflow, st))
        .collect()
}

fn hex_sha(byte: u8) -> String {
    format!("{byte:02x}").repeat(20)
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(16))]

    #[test]
    fn parse_args_and_json_parsers_enforce_fail_closed_contracts(
        run_id in 1u64..100_000,
        sha_byte in 0u8..=255,
        owner in "[a-z]{2,8}",
        repo in "[a-z]{2,8}",
        wf_stem in "[a-z]{2,8}",
        use_eq in any::<bool>(),
        dry_run in any::<bool>(),
    ) {
        let sha = hex_sha(sha_byte);
        let slug = format!("{owner}/{repo}");
        let wf = format!("{wf_stem}.yml");

        let mut argv = if use_eq {
            vec![
                format!("--run-id={run_id}"),
                format!("--sha={sha}"),
                format!("--repo={slug}"),
                format!("--workflow={wf}"),
            ]
        } else {
            vec![
                "--run-id".to_owned(),
                run_id.to_string(),
                "--sha".to_owned(),
                sha.clone(),
                "--repo".to_owned(),
                slug.clone(),
                "--workflow".to_owned(),
                wf.clone(),
            ]
        };
        if dry_run {
            argv.push("--dry-run".to_owned());
        }

        let parsed = parse_args(&argv);
        prop_assert!(parsed.is_ok());
        if let Ok(args) = parsed {
            prop_assert_eq!(args.run_id.as_u64(), run_id);
            prop_assert_eq!(args.failed_sha.as_str(), sha.as_str());
            prop_assert_eq!(args.repo.as_ref().map(RepoSlug::as_str), Some(slug.as_str()));
            prop_assert_eq!(args.workflow.as_str(), wf.as_str());
            prop_assert_eq!(args.dry_run, dry_run);
        }

        let minimal = parse_args(&[
            "--run-id".to_owned(),
            run_id.to_string(),
            "--sha".to_owned(),
            sha.clone(),
        ]);
        prop_assert!(minimal.is_ok());
        if let Ok(args) = minimal {
            prop_assert_eq!(args.repo, None);
            prop_assert_eq!(args.workflow.as_str(), "ci.yml");
        }

        for bad in [
            vec![],
            vec!["--run-id".to_owned()],
            vec!["--run-id".to_owned(), "0".to_owned(), "--sha".to_owned(), sha.clone()],
            vec!["--run-id=0".to_owned(), "--sha".to_owned(), sha.clone()],
            vec!["--run-id".to_owned(), "1".to_owned(), "--run-id=2".to_owned(), "--sha".to_owned(), sha.clone()],
            vec!["--run-id".to_owned(), "1".to_owned()],
            vec!["--run-id".to_owned(), "1".to_owned(), "--sha".to_owned()],
            vec!["--run-id".to_owned(), "1".to_owned(), "--sha".to_owned(), "short".to_owned()],
            vec!["--run-id".to_owned(), "1".to_owned(), "--sha=short".to_owned()],
            vec!["--run-id".to_owned(), "1".to_owned(), "--sha".to_owned(), sha.clone(), "--sha".to_owned(), sha.clone()],
            vec!["--run-id".to_owned(), "1".to_owned(), "--sha".to_owned(), sha.clone(), "--repo".to_owned()],
            vec!["--run-id".to_owned(), "1".to_owned(), "--sha".to_owned(), sha.clone(), "--repo".to_owned(), "../evil".to_owned()],
            vec!["--run-id".to_owned(), "1".to_owned(), "--sha".to_owned(), sha.clone(), "--repo=owner/repo?per_page=1#".to_owned()],
            vec!["--run-id".to_owned(), "1".to_owned(), "--sha".to_owned(), sha.clone(), "--repo=a/b".to_owned(), "--repo=c/d".to_owned()],
            vec!["--run-id".to_owned(), "1".to_owned(), "--sha".to_owned(), sha.clone(), "--workflow".to_owned()],
            vec!["--run-id".to_owned(), "1".to_owned(), "--sha".to_owned(), sha.clone(), "--workflow".to_owned(), "../x".to_owned()],
            vec!["--run-id".to_owned(), "1".to_owned(), "--sha".to_owned(), sha.clone(), "--workflow=../x".to_owned()],
            vec!["--run-id".to_owned(), "1".to_owned(), "--sha".to_owned(), sha.clone(), "--workflow".to_owned(), "a.yml".to_owned(), "--workflow".to_owned(), "b.yml".to_owned()],
            vec!["--run-id".to_owned(), "1".to_owned(), "--sha".to_owned(), sha.clone(), "--workflow=a.yml".to_owned(), "--workflow=b.yml".to_owned()],
            vec!["--run-id".to_owned(), "1".to_owned(), "--sha".to_owned(), sha.clone(), "--extra".to_owned()],
        ] {
            prop_assert!(parse_args(&bad).is_err());
        }

        // Status, multi-page slurped runs, compare, and multi-page slurped jobs JSON parsing
        for &status in WorkflowRunStatus::members() {
            prop_assert_eq!(parse_workflow_run_status(status.as_str()), Some(status));
        }
        prop_assert_eq!(parse_workflow_run_status("mystery_status"), None);

        let page1_filler: Vec<String> = (100_001u64..100_101u64)
            .map(|id| format!(r#"{{"id":{id},"head_sha":"{sha}","status":"completed"}}"#))
            .collect();
        let multi_runs_json = format!(
            r#"[{{"total_count":101,"workflow_runs":[{}]}},{{"total_count":101,"workflow_runs":[{{"id":{run_id},"head_sha":"{sha}","status":"in_progress"}}]}}]"#,
            page1_filler.join(",")
        );
        let parsed_runs = parse_workflow_runs_pages(&multi_runs_json);
        prop_assert!(parsed_runs.is_ok());
        if let Ok(observed) = parsed_runs {
            prop_assert_eq!(observed.observed_runs, 101);
            prop_assert_eq!(observed.reported_total, 101);
            prop_assert_eq!(observed.runs.len(), 101);
            prop_assert_eq!(observed.runs[100].id.as_u64(), run_id);
        }
        // Overlapping pages with duplicate run IDs count distinct IDs and detect truncation.
        let overlap_runs_json = format!(
            r#"[{{"total_count":101,"workflow_runs":[{}]}},{{"total_count":101,"workflow_runs":[{{"id":100001,"head_sha":"{sha}","status":"completed"}}]}}]"#,
            page1_filler.join(",")
        );
        let parsed_overlap_runs = parse_workflow_runs_pages(&overlap_runs_json);
        prop_assert!(parsed_overlap_runs.is_ok());
        if let Ok(observed) = parsed_overlap_runs {
            prop_assert_eq!(observed.observed_runs, 100);
            prop_assert_eq!(observed.reported_total, 101);
            prop_assert_eq!(
                classify_workflow_runs_listing(observed.observed_runs, observed.reported_total),
                WorkflowRunsListingCompleteness::Truncated
            );
        }
        prop_assert!(parse_workflow_runs_pages("[]").is_err());
        prop_assert!(parse_workflow_runs_pages("not-json").is_err());
        let missing_total_json = r#"[{"workflow_runs":[]}]"#;
        prop_assert!(parse_workflow_runs_pages(missing_total_json).is_err());
        let zero_run_json =
            r#"[{"total_count":1,"workflow_runs":[{"id":0,"head_sha":"","status":"queued"}]}]"#;
        prop_assert!(parse_workflow_runs_pages(zero_run_json).is_err());

        for &cmp in CompareStatus::members() {
            let cmp_json = format!(r#"{{"status":"{}"}}"#, cmp.as_str());
            prop_assert_eq!(parse_compare_status(&cmp_json), Ok(cmp));
        }
        let bad_cmp_json = r#"{"status":"unknown"}"#;
        prop_assert!(parse_compare_status(bad_cmp_json).is_err());
        prop_assert!(parse_compare_status("not-json").is_err());

        let page1_jobs: Vec<String> = (1u64..=100u64)
            .map(|id| format!(r#"{{"id":{id},"name":"CI Gate","status":"completed"}}"#))
            .collect();
        let multi_jobs_json = format!(
            r#"[{{"total_count":104,"jobs":[{}]}},{{"total_count":104,"jobs":[{{"id":101,"name":"Fail-Fast Cancel (CI Gate)","status":"in_progress"}},{{"id":102,"name":"Coverage Gate","status":"queued"}},{{"id":103,"name":"Supply-Chain Gate","status":"in_progress"}},{{"id":104,"name":"Unknown Gate","status":"future_state"}}]}}]"#,
            page1_jobs.join(",")
        );
        prop_assert_eq!(
            parse_workflow_jobs_pages(&multi_jobs_json),
            Ok(ObservedWorkflowJobs { active_gate_jobs: 3, observed_jobs: 104, reported_total: 104 })
        );
        let overlap_jobs_json = format!(
            r#"[{{"total_count":101,"jobs":[{}]}},{{"total_count":101,"jobs":[{{"id":1,"name":"CI Gate","status":"completed"}}]}}]"#,
            page1_jobs.join(",")
        );
        prop_assert_eq!(
            parse_workflow_jobs_pages(&overlap_jobs_json),
            Ok(ObservedWorkflowJobs { active_gate_jobs: 0, observed_jobs: 100, reported_total: 101 })
        );
        prop_assert!(parse_workflow_jobs_pages("[]").is_err());
        let missing_job_id_json =
            r#"[{"total_count":1,"jobs":[{"name":"CI Gate","status":"completed"}]}]"#;
        prop_assert!(parse_workflow_jobs_pages(missing_job_id_json).is_err());
        let zero_job_id_json =
            r#"[{"total_count":1,"jobs":[{"id":0,"name":"CI Gate","status":"completed"}]}]"#;
        prop_assert!(parse_workflow_jobs_pages(zero_job_id_json).is_err());
        prop_assert!(parse_workflow_jobs_pages("not-json").is_err());
        prop_assert!(run(Path::new("."), &[]).is_err());
    }

    #[test]
    fn orchestration_sweeps_dependents_first_enforces_budget_and_runs_layer2_last(
        self_id in 10u64..1000,
        base_byte in 1u8..200,
        dry_run in any::<bool>(),
        active_siblings in any::<bool>(),
    ) {
        let failed_sha = hex_sha(base_byte);
        let stacked_sha = hex_sha(base_byte.wrapping_add(1));
        let unrelated_sha = hex_sha(base_byte.wrapping_add(2));
        let behind_sha = hex_sha(base_byte.wrapping_add(3));
        let err_sha = hex_sha(base_byte.wrapping_add(4));

        let id_completed = self_id + 1;
        let id_stacked_1 = self_id + 2;
        let id_stacked_2 = self_id + 3;
        let id_same_sha = self_id + 4;
        let id_unrelated = self_id + 5;
        let id_behind = self_id + 6;
        let id_bad_sha = self_id + 7;
        let id_compare_err = self_id + 8;

        let id_stacked_1_str = id_stacked_1.to_string();
        let id_stacked_2_str = id_stacked_2.to_string();
        let id_same_sha_str = id_same_sha.to_string();
        let self_id_str = self_id.to_string();

        let requested_json = format!(
            r#"[{{"total_count":1,"workflow_runs":[{{"id":{id_behind},"head_sha":"{behind_sha}","status":"requested"}}]}}]"#
        );
        let pending_json = format!(
            r#"[{{"total_count":1,"workflow_runs":[{{"id":{id_unrelated},"head_sha":"{unrelated_sha}","status":"pending"}}]}}]"#
        );
        let waiting_json = format!(
            r#"[{{"total_count":1,"workflow_runs":[{{"id":{id_same_sha},"head_sha":"  {}  ","status":"waiting"}}]}}]"#,
            failed_sha.to_ascii_uppercase(),
        );
        let ar_json = format!(
            r#"[{{"total_count":1,"workflow_runs":[{{"id":{id_bad_sha},"head_sha":"bad-sha","status":"action_required"}}]}}]"#
        );
        let queued_json = format!(
            r#"[{{"total_count":2,"workflow_runs":[{{"id":{id_stacked_1},"head_sha":"{stacked_sha}","status":"queued"}},{{"id":{id_stacked_2},"head_sha":"  {}  ","status":"queued"}}]}}]"#,
            stacked_sha.to_ascii_uppercase(),
        );
        // Page 1 has self, completed, duplicate id_stacked_1; page 2 has id_compare_err.
        let in_progress_json = format!(
            r#"[
                {{"total_count":4,"workflow_runs":[
                    {{"id":{self_id},"head_sha":"{failed_sha}","status":"in_progress"}},
                    {{"id":{id_completed},"head_sha":"{stacked_sha}","status":"completed"}},
                    {{"id":{id_stacked_1},"head_sha":"{stacked_sha}","status":"in_progress"}}
                ]}},
                {{"total_count":4,"workflow_runs":[
                    {{"id":{id_compare_err},"head_sha":"{err_sha}","status":"in_progress"}}
                ]}}
            ]"#
        );
        let jobs_json = if active_siblings {
            r#"[{"total_count":2,"jobs":[{"id":1,"name":"Fail-Fast Cancel (CI Gate)","status":"in_progress"},{"id":2,"name":"Coverage Gate","status":"in_progress"}]}]"#
        } else {
            r#"[{"total_count":3,"jobs":[{"id":1,"name":"CI Gate","status":"completed"},{"id":2,"name":"Fail-Fast Cancel (CI Gate)","status":"in_progress"},{"id":3,"name":"Fail-Fast Cancel (Supply-Chain Gate)","status":"in_progress"}]}]"#
        };

        let release_eps = sweep_eps("dkubb/symbiote", "release.yml");
        let jobs_ep = format!("repos/dkubb/symbiote/actions/runs/{self_id}/jobs?per_page=100");
        let cmp_behind = format!("repos/dkubb/symbiote/compare/{failed_sha}...{behind_sha}");
        let cmp_unrel = format!("repos/dkubb/symbiote/compare/{failed_sha}...{unrelated_sha}");
        let cmp_stacked = format!("repos/dkubb/symbiote/compare/{failed_sha}...{stacked_sha}");
        let cmp_err = format!("repos/dkubb/symbiote/compare/{failed_sha}...{err_sha}");

        let mut steps = vec![ok_step(
            "gh",
            &["repo", "view", "--json", "nameWithOwner", "--jq", ".nameWithOwner"],
            "dkubb/symbiote\n",
        )];
        // Layer 3 runs first: sweeps all 6 forward statuses plus 2 reconciliation statuses.
        let forward_payloads = [
            requested_json.as_str(),
            pending_json.as_str(),
            waiting_json.as_str(),
            ar_json.as_str(),
            queued_json.as_str(),
            in_progress_json.as_str(),
            EMPTY_RUNS_PAGES,
            EMPTY_RUNS_PAGES,
        ];
        for (ep, payload) in release_eps.iter().zip(forward_payloads) {
            steps.push(ok_step("gh", &["api", "--paginate", "--slurp", ep], payload));
        }
        // Evaluation phase after collection.
        steps.push(ok_step("gh", &["api", &cmp_behind], r#"{"status":"behind"}"#));
        steps.push(ok_step("gh", &["api", &cmp_unrel], r#"{"status":"diverged"}"#));
        if !dry_run {
            steps.push(ok_step(
                "gh",
                &["run", "cancel", &id_same_sha_str, "--repo", "dkubb/symbiote"],
                "",
            ));
        }
        steps.push(ok_step("gh", &["api", &cmp_stacked], r#"{"status":"ahead"}"#));
        if !dry_run {
            steps.push(ok_step(
                "gh",
                &["run", "cancel", &id_stacked_1_str, "--repo", "dkubb/symbiote"],
                "",
            ));
            steps.push(ok_step(
                "gh",
                &["run", "cancel", &id_stacked_2_str, "--repo", "dkubb/symbiote"],
                "",
            ));
        }
        steps.push(err_step("gh", &["api", &cmp_err], "404 missing"));
        // Layer 2 runs last.
        steps.push(ok_step("gh", &["api", "--paginate", "--slurp", &jobs_ep], jobs_json));
        if !dry_run && active_siblings {
            steps.push(ok_step("gh", &["run", "cancel", &self_id_str, "--repo", "dkubb/symbiote"], ""));
        }

        let mut argv = vec![
            "--run-id".to_owned(),
            self_id_str.clone(),
            "--sha".to_owned(),
            failed_sha.clone(),
            "--workflow".to_owned(),
            "release.yml".to_owned(),
        ];
        if dry_run {
            argv.push("--dry-run".to_owned());
        }

        let mut runner = ScriptedRunner::from_steps(steps);
        let outcome = run_with_runner(Path::new("."), &argv, &mut runner);
        prop_assert!(outcome.is_ok());
        prop_assert!(runner.is_drained());
        if let Ok(out) = outcome {
            let ids: Vec<u64> = out.cancelled_dependent_runs.iter().map(|id| id.as_u64()).collect();
            prop_assert_eq!(ids, vec![id_same_sha, id_stacked_1, id_stacked_2]);
            prop_assert_eq!(out.skipped_self, 1);
            prop_assert_eq!(out.skipped_inactive, 1);
            prop_assert_eq!(out.skipped_unrelated, 2);
            prop_assert_eq!(out.skipped_unknown_ancestry, 2);
            prop_assert_eq!(out.self_run_cancelled, !dry_run && active_siblings);
            prop_assert!(!out.layer2_probe_failed);
            prop_assert_eq!(out.layer3_error_count, 2);
            prop_assert_eq!(out.errors.len(), 2);
            let formatted = format_outcome(&out);
            let expected_header = format!(
                "ci-fail-fast{}: repo=dkubb/symbiote workflow=release.yml run={self_id} sha={}",
                if dry_run { " (dry-run)" } else { "" },
                &failed_sha[..9],
            );
            prop_assert!(formatted.contains(&expected_header));
            prop_assert!(
                formatted.contains("skipped: self=1 inactive=1 unrelated=2 unknown_ancestry=2")
            );
        }

        // Exercise clean Ok(ExitCode::SUCCESS) path through run_and_print (explicit --repo, zero errors).
        let ci_eps = sweep_eps("dkubb/symbiote", "ci.yml");
        let mut clean_steps = Vec::new();
        for (idx, ep) in ci_eps.iter().enumerate() {
            let payload = if idx == 5 {
                format!(
                    r#"[{{"total_count":1,"workflow_runs":[{{"id":{self_id},"head_sha":"{failed_sha}","status":"in_progress"}}]}}]"#
                )
            } else {
                EMPTY_RUNS_PAGES.to_owned()
            };
            clean_steps.push(ok_step("gh", &["api", "--paginate", "--slurp", ep], payload));
        }
        clean_steps.push(ok_step(
            "gh",
            &["api", "--paginate", "--slurp", &jobs_ep],
            r#"[{"total_count":1,"jobs":[{"id":1,"name":"Fail-Fast Cancel (CI Gate)","status":"in_progress"}]}]"#,
        ));
        let mut clean_runner = ScriptedRunner::from_steps(clean_steps);
        prop_assert_eq!(
            run_and_print(
                Path::new("."),
                &[
                    "--repo".to_owned(),
                    "dkubb/symbiote".to_owned(),
                    "--run-id".to_owned(),
                    self_id_str.clone(),
                    "--sha".to_owned(),
                    failed_sha.clone(),
                ],
                &mut clean_runner,
            ),
            Ok(ExitCode::SUCCESS)
        );
        prop_assert!(clean_runner.is_drained());

        // Exercise Layer 3 truncated workflow-runs listing + Layer 2 clean -> exit code 2.
        let mut trunc_steps = Vec::new();
        for (idx, ep) in ci_eps.iter().enumerate() {
            let payload = if idx == 5 {
                format!(
                    r#"[{{"total_count":1050,"workflow_runs":[{{"id":{id_same_sha},"head_sha":"{failed_sha}","status":"in_progress"}}]}}]"#
                )
            } else {
                EMPTY_RUNS_PAGES.to_owned()
            };
            trunc_steps.push(ok_step("gh", &["api", "--paginate", "--slurp", ep], payload));
        }
        trunc_steps.push(ok_step(
            "gh",
            &["run", "cancel", &id_same_sha_str, "--repo", "dkubb/symbiote"],
            "",
        ));
        trunc_steps.push(ok_step(
            "gh",
            &["api", "--paginate", "--slurp", &jobs_ep],
            r#"[{"total_count":1,"jobs":[{"id":1,"name":"Fail-Fast Cancel (CI Gate)","status":"in_progress"}]}]"#,
        ));
        let mut trunc_runner = ScriptedRunner::from_steps(trunc_steps);
        prop_assert_eq!(
            run_and_print(
                Path::new("."),
                &[
                    "--repo".to_owned(),
                    "dkubb/symbiote".to_owned(),
                    "--run-id".to_owned(),
                    self_id_str.clone(),
                    "--sha".to_owned(),
                    failed_sha.clone(),
                ],
                &mut trunc_runner,
            ),
            Ok(ExitCode::from(EXIT_PARTIAL_DEPENDENT_ERRORS))
        );
        prop_assert!(trunc_runner.is_drained());

        // Exercise Layer 3 clean + Layer 2 jobs probe failure + Layer 2 self-cancel succeeds -> exit code 2.
        let mut probe_err_steps = Vec::new();
        for ep in &ci_eps {
            probe_err_steps.push(ok_step("gh", &["api", "--paginate", "--slurp", ep], EMPTY_RUNS_PAGES));
        }
        probe_err_steps.push(err_step("gh", &["api", "--paginate", "--slurp", &jobs_ep], "jobs 503"));
        probe_err_steps.push(ok_step("gh", &["run", "cancel", &self_id_str, "--repo", "dkubb/symbiote"], ""));
        let mut probe_err_runner = ScriptedRunner::from_steps(probe_err_steps);
        prop_assert_eq!(
            run_and_print(
                Path::new("."),
                &[
                    "--repo".to_owned(),
                    "dkubb/symbiote".to_owned(),
                    "--run-id".to_owned(),
                    self_id_str.clone(),
                    "--sha".to_owned(),
                    failed_sha.clone(),
                ],
                &mut probe_err_runner,
            ),
            Ok(ExitCode::from(EXIT_PARTIAL_DEPENDENT_ERRORS))
        );
        prop_assert!(probe_err_runner.is_drained());

        // Exercise Layer 3 dependent cancel error + Layer 2 jobs probe failure + self cancel failure -> Err (exit 1).
        let mut err_steps = Vec::new();
        for (idx, ep) in ci_eps.iter().enumerate() {
            let payload = if idx == 4 {
                format!(
                    r#"[{{"total_count":1,"workflow_runs":[{{"id":{id_same_sha},"head_sha":"{failed_sha}","status":"queued"}}]}}]"#
                )
            } else {
                EMPTY_RUNS_PAGES.to_owned()
            };
            err_steps.push(ok_step("gh", &["api", "--paginate", "--slurp", ep], payload));
        }
        err_steps.push(err_step(
            "gh",
            &["run", "cancel", &id_same_sha_str, "--repo", "dkubb/symbiote"],
            "cancel dep failed",
        ));
        err_steps.push(err_step("gh", &["api", "--paginate", "--slurp", &jobs_ep], "jobs api failed"));
        err_steps.push(err_step(
            "gh",
            &["run", "cancel", &self_id_str, "--repo", "dkubb/symbiote"],
            "cancel self failed",
        ));
        let mut err_runner = ScriptedRunner::from_steps(err_steps);
        prop_assert!(
            run_and_print(
                Path::new("."),
                &[
                    "--repo".to_owned(),
                    "dkubb/symbiote".to_owned(),
                    "--run-id".to_owned(),
                    self_id_str.clone(),
                    "--sha".to_owned(),
                    failed_sha.clone(),
                ],
                &mut err_runner,
            )
            .is_err()
        );
        prop_assert!(err_runner.is_drained());

        // Exercise Layer 3 spawn error + Layer 2 truncated jobs probe cancelling self.
        let mut list_fail_steps = Vec::new();
        for (idx, ep) in ci_eps.iter().enumerate() {
            if idx == 0 {
                list_fail_steps.push(spawn_err_step(
                    "gh",
                    &["api", "--paginate", "--slurp", ep],
                    "spawn failed",
                ));
            } else {
                list_fail_steps.push(ok_step(
                    "gh",
                    &["api", "--paginate", "--slurp", ep],
                    EMPTY_RUNS_PAGES,
                ));
            }
        }
        list_fail_steps.push(ok_step(
            "gh",
            &["api", "--paginate", "--slurp", &jobs_ep],
            r#"[{"total_count":4,"jobs":[{"id":1,"name":"Fail-Fast Cancel (CI Gate)","status":"in_progress"}]}]"#,
        ));
        list_fail_steps.push(ok_step("gh", &["run", "cancel", &self_id_str, "--repo", "dkubb/symbiote"], ""));
        let mut list_fail_runner = ScriptedRunner::from_steps(list_fail_steps);
        let list_fail_out = run_with_runner(
            Path::new("."),
            &[
                "--repo".to_owned(),
                "dkubb/symbiote".to_owned(),
                "--run-id".to_owned(),
                self_id_str.clone(),
                "--sha".to_owned(),
                failed_sha.clone(),
            ],
            &mut list_fail_runner,
        );
        prop_assert!(list_fail_out.is_ok());
        prop_assert!(list_fail_runner.is_drained());
        if let Ok(out) = list_fail_out {
            prop_assert_eq!(out.errors.len(), 1);
            prop_assert!(out.self_run_cancelled);
            let text = format_outcome(&out);
            prop_assert!(text.contains("dependents (cancelled): none"));
        }

        // Exercise deterministic Layer 3 wall-clock budget exhaustion at listing, compare, and live cancel
        // proving Layer 3 stops cleanly and Layer 2 still runs afterward.
        let jobs_active_json = r#"[{"total_count":2,"jobs":[{"id":1,"name":"Fail-Fast Cancel (CI Gate)","status":"in_progress"},{"id":2,"name":"Coverage Gate","status":"in_progress"}]}]"#;
        let base_clock_argv = [
            "--repo".to_owned(),
            "dkubb/symbiote".to_owned(),
            "--run-id".to_owned(),
            self_id_str.clone(),
            "--sha".to_owned(),
            failed_sha.clone(),
        ];
        // (a) Exhausted during listing:
        let mut l_reads = 0usize;
        let mut l_runner = ScriptedRunner::from_steps(vec![
            ok_step("gh", &["api", "--paginate", "--slurp", &ci_eps[0]], EMPTY_RUNS_PAGES),
            ok_step("gh", &["api", "--paginate", "--slurp", &jobs_ep], jobs_active_json),
            ok_step("gh", &["run", "cancel", &self_id_str, "--repo", "dkubb/symbiote"], ""),
        ]);
        let l_out = run_with_runner_and_clock(Path::new("."), &base_clock_argv, &mut l_runner, 120_000, &mut || {
            l_reads += 1;
            if l_reads == 1 { 0 } else { 120_000 }
        });
        prop_assert!(l_out.is_ok());
        prop_assert!(l_runner.is_drained());
        if let Ok(o) = l_out {
            prop_assert!(o.self_run_cancelled);
            prop_assert_eq!(o.layer3_error_count, 1);
        }
        // (b) Exhausted during compare:
        let mut c_reads = 0usize;
        let mut c_steps = Vec::new();
        for (idx, ep) in ci_eps.iter().enumerate() {
            let payload = if idx == 5 {
                format!(
                    r#"[{{"total_count":1,"workflow_runs":[{{"id":{id_stacked_1},"head_sha":"{stacked_sha}","status":"in_progress"}}]}}]"#
                )
            } else {
                EMPTY_RUNS_PAGES.to_owned()
            };
            c_steps.push(ok_step("gh", &["api", "--paginate", "--slurp", ep], payload));
        }
        c_steps.push(ok_step("gh", &["api", "--paginate", "--slurp", &jobs_ep], jobs_active_json));
        c_steps.push(ok_step("gh", &["run", "cancel", &self_id_str, "--repo", "dkubb/symbiote"], ""));
        let mut c_runner = ScriptedRunner::from_steps(c_steps);
        let c_out = run_with_runner_and_clock(Path::new("."), &base_clock_argv, &mut c_runner, 120_000, &mut || {
            c_reads += 1;
            if c_reads <= 8 { 50_000 } else { 120_000 }
        });
        prop_assert!(c_out.is_ok());
        prop_assert!(c_runner.is_drained());
        if let Ok(o) = c_out {
            prop_assert!(o.self_run_cancelled);
            prop_assert_eq!(o.layer3_error_count, 1);
        }
        // (c) Exhausted during live cancel at fractional-second boundary (119900ms -> 100ms):
        let mut k_reads = 0usize;
        let mut k_steps = Vec::new();
        for (idx, ep) in ci_eps.iter().enumerate() {
            let payload = if idx == 5 {
                format!(
                    r#"[{{"total_count":1,"workflow_runs":[{{"id":{id_same_sha},"head_sha":"{failed_sha}","status":"in_progress"}}]}}]"#
                )
            } else {
                EMPTY_RUNS_PAGES.to_owned()
            };
            k_steps.push(ok_step("gh", &["api", "--paginate", "--slurp", ep], payload));
        }
        k_steps.push(ok_step("gh", &["api", "--paginate", "--slurp", &jobs_ep], jobs_active_json));
        k_steps.push(ok_step("gh", &["run", "cancel", &self_id_str, "--repo", "dkubb/symbiote"], ""));
        let mut k_runner = ScriptedRunner::from_steps(k_steps);
        let k_out = run_with_runner_and_clock(Path::new("."), &base_clock_argv, &mut k_runner, 120_000, &mut || {
            k_reads += 1;
            if k_reads <= 8 { 119_900 } else { 120_000 }
        });
        prop_assert!(k_out.is_ok());
        prop_assert!(k_runner.is_drained());
        prop_assert_eq!(
            k_runner.recorded_timeouts,
            vec![
                Some(Duration::from_millis(100)),
                Some(Duration::from_millis(100)),
                Some(Duration::from_millis(100)),
                Some(Duration::from_millis(100)),
                Some(Duration::from_millis(100)),
                Some(Duration::from_millis(100)),
                Some(Duration::from_millis(100)),
                Some(Duration::from_millis(100)),
                None,
                None,
            ]
        );
        if let Ok(o) = k_out {
            prop_assert!(o.self_run_cancelled);
            prop_assert_eq!(o.layer3_error_count, 1);
        }

        let mut bad_args_runner = ScriptedRunner::from_steps(vec![]);
        prop_assert!(run_and_print(Path::new("."), &[], &mut bad_args_runner).is_err());
        prop_assert!(bad_args_runner.is_drained());

        let mut repo_fail_runner = ScriptedRunner::from_steps(vec![err_step(
            "gh",
            &["repo", "view", "--json", "nameWithOwner", "--jq", ".nameWithOwner"],
            "repo view failed",
        )]);
        prop_assert!(
            run_with_runner(
                Path::new("."),
                &[
                    "--run-id".to_owned(),
                    self_id_str.clone(),
                    "--sha".to_owned(),
                    failed_sha.clone(),
                ],
                &mut repo_fail_runner,
            )
            .is_err()
        );
        prop_assert!(repo_fail_runner.is_drained());

        let mut bad_slug_runner = ScriptedRunner::from_steps(vec![ok_step(
            "gh",
            &["repo", "view", "--json", "nameWithOwner", "--jq", ".nameWithOwner"],
            "../evil",
        )]);
        prop_assert!(
            run_with_runner(
                Path::new("."),
                &[
                    "--run-id".to_owned(),
                    self_id_str,
                    "--sha".to_owned(),
                    failed_sha.clone(),
                ],
                &mut bad_slug_runner,
            )
            .is_err()
        );
        prop_assert!(bad_slug_runner.is_drained());

        // Exercise format_outcome failed-self-cancel and all format_partial_error_diagnostic arms.
        if let (Some(rid), Ok(sha_dom), Ok(wf_dom), Ok(repo_dom)) = (
            WorkflowRunId::from_u64(self_id),
            FullGitSha::try_new(failed_sha),
            WorkflowFileName::try_new("ci.yml".to_owned()),
            RepoSlug::try_new("dkubb/symbiote".to_owned()),
        ) {
            let failed_self = CiFailFastOutcome {
                repo: repo_dom,
                workflow: wf_dom,
                run_id: rid,
                failed_sha: sha_dom,
                dry_run: false,
                cancelled_dependent_runs: vec![],
                skipped_self: 0,
                skipped_inactive: 0,
                skipped_unrelated: 0,
                skipped_unknown_ancestry: 0,
                self_run_decision: SelfRunCancelDecision::CancelSelfRun,
                self_run_cancelled: false,
                layer2_probe_failed: true,
                layer3_error_count: 1,
                errors: vec!["boom".to_owned()],
            };
            prop_assert!(format_outcome(&failed_self).contains("failed to cancel run"));
            prop_assert!(
                format_partial_error_diagnostic(&failed_self)
                    .contains("Layer 2 probe and Layer 3 errors")
            );
            let probe_only = CiFailFastOutcome {
                layer2_probe_failed: true,
                layer3_error_count: 0,
                ..failed_self.clone()
            };
            prop_assert!(
                format_partial_error_diagnostic(&probe_only)
                    .contains("after Layer 2 jobs probe error")
            );
            let l3_only = CiFailFastOutcome {
                layer2_probe_failed: false,
                layer3_error_count: 1,
                ..failed_self.clone()
            };
            prop_assert!(
                format_partial_error_diagnostic(&l3_only)
                    .contains("completed Layer 2 with Layer 3 errors")
            );
            let dry_probe = CiFailFastOutcome {
                dry_run: true,
                layer2_probe_failed: true,
                layer3_error_count: 0,
                ..failed_self.clone()
            };
            prop_assert!(
                format_partial_error_diagnostic(&dry_probe)
                    .contains("dry-run evaluated Layer 2 without cancelling after Layer 2 jobs probe error")
            );
            let dry_both = CiFailFastOutcome {
                dry_run: true,
                layer2_probe_failed: true,
                layer3_error_count: 1,
                ..failed_self.clone()
            };
            prop_assert!(
                format_partial_error_diagnostic(&dry_both)
                    .contains("dry-run evaluated Layer 2 without cancelling with Layer 2 probe and Layer 3 errors")
            );
            let dry_l3 = CiFailFastOutcome {
                dry_run: true,
                layer2_probe_failed: false,
                layer3_error_count: 1,
                ..failed_self
            };
            prop_assert!(
                format_partial_error_diagnostic(&dry_l3)
                    .contains("dry-run evaluated Layer 2 without cancelling with Layer 3 errors")
            );
        }

        // Cover all domain constructors, accessors, and decision truth tables in property suite too.
        prop_assert_eq!(WorkflowRunId::from_u64(0), None);
        for raw_id in [1u64, self_id, u64::MAX] {
            if let Some(rid) = WorkflowRunId::from_u64(raw_id) {
                prop_assert_eq!(rid.as_u64(), raw_id);
                prop_assert_eq!(rid.as_inner().get(), raw_id);
                prop_assert_eq!(rid.into_inner().get(), raw_id);
                prop_assert_eq!(WorkflowRunId::try_from(rid.into_inner()), Ok(rid));
                prop_assert_eq!(format!("{rid}"), raw_id.to_string());
                prop_assert_eq!(raw_id.to_string().parse::<WorkflowRunId>(), Ok(rid));
            }
        }
        prop_assert!("0".parse::<WorkflowRunId>().is_err());

        prop_assert_eq!(format!("{InvalidWorkflowFileNameError}"), "invalid workflow filename");
        if let Ok(wf) = WorkflowFileName::try_new("ci.yml".to_owned()) {
            prop_assert_eq!(wf.as_str(), "ci.yml");
            prop_assert_eq!(format!("{wf}"), "ci.yml");
            prop_assert_eq!("ci.yml".parse::<WorkflowFileName>(), Ok(wf.clone()));
            prop_assert_eq!(wf.into_inner(), "ci.yml");
        }
        for bad_wf in ["", "-ci.yml", ".ci.yml", "ci.yml.", "a..b.yml", "dir/ci.yml"] {
            prop_assert!(WorkflowFileName::try_new(bad_wf.to_owned()).is_err());
        }

        for &status in WorkflowRunStatus::members() {
            prop_assert_eq!(WorkflowRunStatus::parse(status.as_str()), Ok(status));
        }
        prop_assert!(WorkflowRunStatus::parse("not-a-status").is_err());

        for &cmp in CompareStatus::members() {
            prop_assert_eq!(CompareStatus::parse(cmp.as_str()), Ok(cmp));
            prop_assert_eq!(
                cmp.base_is_ancestor(),
                matches!(cmp, CompareStatus::Ahead | CompareStatus::Identical)
            );
        }
        prop_assert!(CompareStatus::parse("not-a-compare").is_err());

        let mut status_opts = vec![None];
        status_opts.extend(WorkflowRunStatus::members().iter().copied().map(Some));
        let mut evidences = vec![AncestryEvidence::Unknown];
        evidences.extend(CompareStatus::members().iter().copied().map(AncestryEvidence::Known));
        for is_self in [false, true] {
            for &status in &status_opts {
                prop_assert_eq!(
                    is_active_sibling_gate_job(is_self, status),
                    !is_self && status.is_none_or(WorkflowRunStatus::is_active)
                );
                let needs_check = needs_ancestry_check(is_self, status);
                prop_assert_eq!(
                    needs_check,
                    !is_self && status.is_some_and(WorkflowRunStatus::is_active)
                );
                for &evidence in &evidences {
                    let decision = decide_dependent_run(is_self, status, evidence);
                    let expected_cancel = needs_check
                        && matches!(evidence, AncestryEvidence::Known(c) if c.base_is_ancestor());
                    prop_assert_eq!(decision == DependentRunDecision::Cancel, expected_cancel);
                }
            }
        }
        prop_assert_eq!(classify_layer3_budget(0, 120_000), Layer3BudgetStatus::WithinBudget);
        prop_assert_eq!(classify_layer3_budget(119_900, 120_000), Layer3BudgetStatus::WithinBudget);
        prop_assert_eq!(classify_layer3_budget(120_000, 120_000), Layer3BudgetStatus::Exhausted);
        prop_assert_eq!(classify_layer3_budget(200_000, 120_000), Layer3BudgetStatus::Exhausted);
        for (elapsed, budget, max_call, expected) in [
            (0u64, 120_000u64, 30_000u64, Some(30_000u64)),
            (90_000, 120_000, 30_000, Some(30_000)),
            (90_001, 120_000, 30_000, Some(29_999)),
            (119_900, 120_000, 30_000, Some(100)),
            (119_999, 120_000, 30_000, Some(1)),
            (120_000, 120_000, 30_000, None),
            (180_000, 120_000, 30_000, None),
            (0, 120_000, 0, None),
        ] {
            let actual = clamped_layer3_call_timeout_ms(elapsed, budget, max_call);
            prop_assert_eq!(actual, expected);
            if let Some(ms) = actual {
                prop_assert!(ms >= 1);
                prop_assert!(ms <= max_call);
                prop_assert!(elapsed + ms <= budget);
            }
        }
        prop_assert_eq!(elapsed_duration_ms(Duration::ZERO), 0);
        prop_assert_eq!(elapsed_duration_ms(Duration::from_millis(119_900)), 119_900);
        prop_assert_eq!(elapsed_duration_ms(Duration::new(119, 900_000_001)), 119_901);
        prop_assert_eq!(elapsed_duration_ms(Duration::MAX), u64::MAX);

        for active in 0usize..=2 {
            for observed in 0usize..=3 {
                for total in 0usize..=3 {
                    let probe = classify_self_run_siblings(active, observed, total);
                    let expected_probe = if active >= 1 {
                        SelfRunSiblingProbe::ActiveSiblingsPresent
                    } else if observed < total {
                        SelfRunSiblingProbe::ProbeUnavailable
                    } else {
                        SelfRunSiblingProbe::NoActiveSiblings
                    };
                    prop_assert_eq!(probe, expected_probe);
                    let self_decision = decide_self_run_cancel(probe);
                    prop_assert_eq!(
                        self_decision == SelfRunCancelDecision::CancelSelfRun,
                        expected_probe != SelfRunSiblingProbe::NoActiveSiblings
                    );
                    let completeness = classify_workflow_runs_listing(observed, total);
                    prop_assert_eq!(
                        completeness == WorkflowRunsListingCompleteness::Truncated,
                        observed < total
                    );
                }
            }
        }
        prop_assert_eq!(
            decide_self_run_cancel(SelfRunSiblingProbe::ProbeUnavailable),
            SelfRunCancelDecision::CancelSelfRun
        );

        for decision in [SelfRunCancelDecision::CancelSelfRun, SelfRunCancelDecision::SkipNoActiveSiblings] {
            for dry in [false, true] {
                for cancelled in [false, true] {
                    let l2_failed = layer2_self_cancel_failed(decision, dry, cancelled);
                    prop_assert_eq!(
                        l2_failed,
                        decision == SelfRunCancelDecision::CancelSelfRun && !dry && !cancelled
                    );
                    for has_err in [false, true] {
                        let disp = decide_exit_disposition(l2_failed, has_err);
                        let code = exit_code_for_disposition(disp);
                        let expected_code = if l2_failed {
                            1
                        } else if has_err {
                            EXIT_PARTIAL_DEPENDENT_ERRORS
                        } else {
                            0
                        };
                        prop_assert_eq!(code, expected_code);
                    }
                }
            }
        }
        prop_assert_eq!(
            exit_code_for_disposition(CiFailFastExitDisposition::Clean),
            0
        );
    }
}
