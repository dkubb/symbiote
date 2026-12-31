use std::collections::VecDeque;
use std::num::NonZeroU64;
use std::path::Path;
use std::process::ExitCode;
use std::time::Duration;

use crate::domain::{FullGitSha, RepoSlug};
use crate::merge_pr::{CommandOutput, CommandRunner};

use super::{
    ACTIVE_WORKFLOW_RUN_STATUSES, AncestryEvidence, CiFailFastArgs, CiFailFastExitDisposition,
    CiFailFastOutcome, CompareStatus, DependentRunDecision, EXIT_PARTIAL_DEPENDENT_ERRORS,
    InvalidWorkflowFileNameError, Layer3BudgetStatus, ObservedWorkflowJobs, ObservedWorkflowRun,
    ObservedWorkflowRuns, RECONCILIATION_WORKFLOW_RUN_STATUSES, SelfRunCancelDecision,
    SelfRunSiblingProbe, WorkflowFileName, WorkflowRunId, WorkflowRunStatus,
    WorkflowRunsListingCompleteness, clamped_layer3_call_timeout_ms, classify_layer3_budget,
    classify_self_run_siblings, classify_workflow_runs_listing, decide_dependent_run,
    decide_exit_disposition, decide_self_run_cancel, elapsed_duration_ms,
    exit_code_for_disposition, format_outcome, format_partial_error_diagnostic,
    is_active_sibling_gate_job, layer2_self_cancel_failed, needs_ancestry_check, parse_args,
    parse_compare_status, parse_workflow_jobs_pages, parse_workflow_run_status,
    parse_workflow_runs_pages, run, run_and_print, run_with_runner, run_with_runner_and_clock,
};

const FAILED_SHA: &str = "1111111111111111111111111111111111111111";
const STACKED_A_SHA: &str = "2222222222222222222222222222222222222222";
const STACKED_B_SHA: &str = "3333333333333333333333333333333333333333";
const UNRELATED_SHA: &str = "4444444444444444444444444444444444444444";
const BEHIND_SHA: &str = "5555555555555555555555555555555555555555";
const MISSING_SHA: &str = "6666666666666666666666666666666666666666";
const EMPTY_RUNS_PAGES: &str = r#"[{"total_count":0,"workflow_runs":[]}]"#;

fn s(raw: &[&str]) -> Vec<String> {
    raw.iter().map(|item| (*item).to_owned()).collect()
}

fn ok_out(stdout: &str) -> CommandOutput {
    CommandOutput { status_code: Some(0), stdout: stdout.to_owned(), stderr: String::new() }
}

fn err_out(code: i32, stdout: &str, stderr: &str) -> CommandOutput {
    CommandOutput { status_code: Some(code), stdout: stdout.to_owned(), stderr: stderr.to_owned() }
}

fn runs_ep(repo: &str, workflow: &str, status: WorkflowRunStatus) -> String {
    format!(
        "repos/{repo}/actions/workflows/{workflow}/runs?status={}&per_page=100",
        status.as_str()
    )
}

fn all_sweep_statuses() -> Vec<WorkflowRunStatus> {
    ACTIVE_WORKFLOW_RUN_STATUSES.into_iter().chain(RECONCILIATION_WORKFLOW_RUN_STATUSES).collect()
}

fn sweep_run_steps(
    repo: &str,
    workflow: &str,
    forward_overrides: &[(WorkflowRunStatus, CommandOutput)],
    reconcile_overrides: &[(WorkflowRunStatus, CommandOutput)],
) -> Vec<(String, Vec<String>, CommandOutput)> {
    let mut steps = Vec::new();
    for status in ACTIVE_WORKFLOW_RUN_STATUSES {
        let endpoint = runs_ep(repo, workflow, status);
        let output = forward_overrides
            .iter()
            .find(|(st, _)| *st == status)
            .map_or_else(|| ok_out(EMPTY_RUNS_PAGES), |(_, out)| out.clone());
        steps.push(step("gh", &["api", "--paginate", "--slurp", &endpoint], output));
    }
    for status in RECONCILIATION_WORKFLOW_RUN_STATUSES {
        let endpoint = runs_ep(repo, workflow, status);
        let output = reconcile_overrides
            .iter()
            .find(|(st, _)| *st == status)
            .map_or_else(|| ok_out(EMPTY_RUNS_PAGES), |(_, out)| out.clone());
        steps.push(step("gh", &["api", "--paginate", "--slurp", &endpoint], output));
    }
    steps
}

struct MockRunner {
    responses: VecDeque<(String, Vec<String>, CommandOutput)>,
    recorded_timeouts: Vec<Option<Duration>>,
}

impl MockRunner {
    fn new(steps: Vec<(String, Vec<String>, CommandOutput)>) -> Self {
        Self { responses: steps.into(), recorded_timeouts: Vec::new() }
    }

    fn assert_drained(&self) {
        assert!(
            self.responses.is_empty(),
            "unconsumed mock commands remaining: {:?}",
            self.responses
        );
    }

    fn pop_expected(&mut self, program: &str, args: &[&str]) -> Result<CommandOutput, String> {
        let actual_args = s(args);
        let Some((expected_prog, expected_args, output)) = self.responses.pop_front() else {
            return Err(format!("unexpected command `{program} {}`", actual_args.join(" ")));
        };
        assert_eq!(program, expected_prog, "unexpected command program");
        assert_eq!(actual_args, expected_args, "unexpected command args for `{program}`");
        Ok(output)
    }
}

impl CommandRunner for MockRunner {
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

fn step(prog: &str, args: &[&str], out: CommandOutput) -> (String, Vec<String>, CommandOutput) {
    (prog.to_owned(), s(args), out)
}

fn paginate_step(endpoint: &str, out: CommandOutput) -> (String, Vec<String>, CommandOutput) {
    step("gh", &["api", "--paginate", "--slurp", endpoint], out)
}

fn cancel_step(run_id: &str) -> (String, Vec<String>, CommandOutput) {
    step("gh", &["run", "cancel", run_id, "--repo", "dkubb/symbiote"], ok_out(""))
}

#[test]
fn parse_args_accepts_space_and_equals_forms_and_rejects_invalid_inputs() -> Result<(), String> {
    let parsed_space = parse_args(&s(&[
        "--run-id",
        "100",
        "--sha",
        &FAILED_SHA.to_ascii_uppercase(),
        "--repo",
        "dkubb/symbiote",
        "--workflow",
        "ci.yml",
        "--dry-run",
    ]))?;
    assert_eq!(
        parsed_space,
        CiFailFastArgs {
            run_id: WorkflowRunId::from_u64(100).ok_or("run_id")?,
            failed_sha: FullGitSha::try_new(FAILED_SHA.to_owned()).map_err(|e| e.to_string())?,
            repo: Some(RepoSlug::try_new("dkubb/symbiote".to_owned()).map_err(|e| e.to_string())?),
            workflow: WorkflowFileName::try_new("ci.yml".to_owned()).map_err(|e| e.to_string())?,
            dry_run: true,
        }
    );

    let parsed_eq = parse_args(&s(&[
        "--run-id=200",
        &format!("--sha={FAILED_SHA}"),
        "--repo=dkubb/symbiote",
        "--workflow=release.yml",
    ]))?;
    assert_eq!(parsed_eq.run_id.as_u64(), 200);
    assert_eq!(parsed_eq.workflow.as_str(), "release.yml");
    assert!(!parsed_eq.dry_run);

    let parsed_defaults = parse_args(&s(&["--run-id", "300", "--sha", FAILED_SHA]))?;
    assert_eq!(parsed_defaults.repo, None);
    assert_eq!(parsed_defaults.workflow.as_str(), "ci.yml");

    // Verify invalid `--repo` error message is context-neutral and never blames `gh repo view`.
    for bad_repo in [
        "invalid",
        "../evil",
        "owner/repo?per_page=1#",
        "-owner/repo",
        "owner-/repo",
        "owner/-repo",
        "owner/.",
        "owner/..",
        "owner/a..b",
        "owner/repo%2F",
        "own.er/repo",
        "own_er/repo",
        "owner/repo\x07",
    ] {
        let err = parse_args(&s(&["--run-id", "1", "--sha", FAILED_SHA, "--repo", bad_repo]))
            .err()
            .ok_or_else(|| format!("expected invalid --repo `{bad_repo}` to fail"))?;
        assert!(
            !err.contains("gh repo view"),
            "error for `--repo {bad_repo}` must be context-neutral, got: {err}"
        );
    }

    for bad in [
        s(&[]),
        s(&["--run-id"]),
        s(&["--run-id", "0", "--sha", FAILED_SHA]),
        s(&["--run-id=0", "--sha", FAILED_SHA]),
        s(&["--run-id", "1", "--run-id", "2", "--sha", FAILED_SHA]),
        s(&["--run-id", "1"]),
        s(&["--run-id", "1", "--sha"]),
        s(&["--run-id", "1", "--sha", "not-a-sha"]),
        s(&["--run-id", "1", "--sha=not-a-sha"]),
        s(&["--run-id", "1", "--sha", FAILED_SHA, "--sha", STACKED_A_SHA]),
        s(&["--run-id", "1", "--sha", FAILED_SHA, "--repo"]),
        s(&["--run-id", "1", "--sha", FAILED_SHA, "--repo=invalid"]),
        s(&["--run-id", "1", "--sha", FAILED_SHA, "--repo", "a/b", "--repo", "c/d"]),
        s(&["--run-id", "1", "--sha", FAILED_SHA, "--workflow"]),
        s(&["--run-id", "1", "--sha", FAILED_SHA, "--workflow", "../evil.yml"]),
        s(&["--run-id", "1", "--sha", FAILED_SHA, "--workflow=../evil.yml"]),
        s(&["--run-id", "1", "--sha", FAILED_SHA, "--workflow", "a.yml", "--workflow", "b.yml"]),
        s(&["--run-id", "1", "--sha", FAILED_SHA, "--workflow=a.yml", "--workflow=b.yml"]),
        s(&["--run-id", "1", "--sha", FAILED_SHA, "--unknown"]),
        s(&["--run-id", "1", "--sha", FAILED_SHA, "positional"]),
    ] {
        assert!(parse_args(&bad).is_err(), "expected error for args {bad:?}");
    }
    Ok(())
}

#[test]
fn parsers_handle_multi_page_slurped_json_and_fail_closed_on_malformed_inputs() -> Result<(), String>
{
    assert_eq!(parse_workflow_run_status(" IN_PROGRESS "), Some(WorkflowRunStatus::InProgress));
    assert_eq!(parse_workflow_run_status("queued"), Some(WorkflowRunStatus::Queued));
    assert_eq!(parse_workflow_run_status("completed"), Some(WorkflowRunStatus::Completed));
    assert_eq!(parse_workflow_run_status("bogus_state"), None);

    // Multi-page slurped workflow runs: full 100-item page 1 followed by active run on page 2.
    let page1_entries: Vec<String> = (1000u64..1100u64)
        .map(|id| format!(r#"{{"id":{id},"head_sha":"{UNRELATED_SHA}","status":"completed"}}"#))
        .collect();
    let multi_page_runs = format!(
        r#"[{{"total_count":102,"workflow_runs":[{}]}},{{"total_count":102,"workflow_runs":[{{"id":10,"head_sha":"  {}  ","status":"in_progress"}},{{"id":11,"head_sha":"{STACKED_A_SHA}","status":"unknown_future_state"}}]}}]"#,
        page1_entries.join(","),
        FAILED_SHA.to_ascii_uppercase(),
    );
    let parsed_runs = parse_workflow_runs_pages(&multi_page_runs)?;
    assert_eq!(parsed_runs.observed_runs, 102);
    assert_eq!(parsed_runs.reported_total, 102);
    assert_eq!(parsed_runs.runs.len(), 102);
    assert_eq!(
        parsed_runs.runs[100],
        ObservedWorkflowRun {
            id: WorkflowRunId::from_u64(10).ok_or("10")?,
            head_sha: format!("  {}  ", FAILED_SHA.to_ascii_uppercase()),
            status: Some(WorkflowRunStatus::InProgress),
        }
    );
    assert_eq!(
        parsed_runs.runs[101],
        ObservedWorkflowRun {
            id: WorkflowRunId::from_u64(11).ok_or("11")?,
            head_sha: STACKED_A_SHA.to_owned(),
            status: None,
        }
    );
    let truncated_runs = parse_workflow_runs_pages(
        r#"[{"total_count":1200,"workflow_runs":[{"id":10,"head_sha":"1111111111111111111111111111111111111111","status":"in_progress"}]}]"#,
    )?;
    assert_eq!(
        truncated_runs,
        ObservedWorkflowRuns {
            runs: vec![ObservedWorkflowRun {
                id: WorkflowRunId::from_u64(10).ok_or("10")?,
                head_sha: FAILED_SHA.to_owned(),
                status: Some(WorkflowRunStatus::InProgress),
            }],
            observed_runs: 1,
            reported_total: 1200,
        }
    );
    // Overlapping pages with duplicate run IDs count distinct IDs so truncation is detected.
    let overlapping_runs = format!(
        r#"[{{"total_count":101,"workflow_runs":[{}]}},{{"total_count":101,"workflow_runs":[{{"id":1000,"head_sha":"{UNRELATED_SHA}","status":"completed"}}]}}]"#,
        page1_entries.join(","),
    );
    let parsed_overlap_runs = parse_workflow_runs_pages(&overlapping_runs)?;
    assert_eq!(parsed_overlap_runs.observed_runs, 100);
    assert_eq!(parsed_overlap_runs.reported_total, 101);
    assert_eq!(parsed_overlap_runs.runs.len(), 100);
    assert_eq!(
        classify_workflow_runs_listing(
            parsed_overlap_runs.observed_runs,
            parsed_overlap_runs.reported_total,
        ),
        WorkflowRunsListingCompleteness::Truncated
    );
    assert!(parse_workflow_runs_pages("[]").is_err());
    assert!(parse_workflow_runs_pages("not json").is_err());
    assert!(parse_workflow_runs_pages(r#"[{"workflow_runs":[]}]"#).is_err());
    assert!(
        parse_workflow_runs_pages(
            r#"[{"total_count":1,"workflow_runs":[{"id":0,"head_sha":"","status":""}]}]"#
        )
        .is_err()
    );
    Ok(())
}

#[test]
fn compare_and_jobs_parsers_deduplicate_ids_and_fail_safe_on_unknown_status() -> Result<(), String>
{
    assert_eq!(parse_compare_status(r#"{"status":"AHEAD"}"#), Ok(CompareStatus::Ahead));
    assert_eq!(parse_compare_status(r#"{"status":"identical"}"#), Ok(CompareStatus::Identical));
    assert_eq!(parse_compare_status(r#"{"status":"behind"}"#), Ok(CompareStatus::Behind));
    assert_eq!(parse_compare_status(r#"{"status":"diverged"}"#), Ok(CompareStatus::Diverged));
    assert!(parse_compare_status(r#"{"status":"weird"}"#).is_err());
    assert!(parse_compare_status("not json").is_err());

    // Multi-page slurped workflow jobs exclude FailFastHelperCheck jobs from active_gate_jobs,
    // treat unknown non-helper statuses fail-safe as active, and count distinct job IDs.
    let page1_jobs: Vec<String> = (1u64..=100u64)
        .map(|id| format!(r#"{{"id":{id},"name":"Merge Conflict Gate","status":"completed"}}"#))
        .collect();
    let multi_page_jobs = format!(
        r#"[{{"total_count":105,"jobs":[{}]}},{{"total_count":105,"jobs":[{{"id":101,"name":"Fail-Fast Cancel (CI Gate)","status":"in_progress"}},{{"id":102,"name":"Fail-Fast Cancel (Supply-Chain Gate)","status":"unknown"}},{{"id":103,"name":"Coverage Gate","status":"in_progress"}},{{"id":104,"name":"","status":"queued"}},{{"id":105,"name":"Other","status":"unknown"}}]}}]"#,
        page1_jobs.join(",")
    );
    assert_eq!(
        parse_workflow_jobs_pages(&multi_page_jobs),
        Ok(ObservedWorkflowJobs { active_gate_jobs: 3, observed_jobs: 105, reported_total: 105 })
    );
    // Overlapping pages with duplicate job IDs count distinct IDs and detect truncation.
    let overlapping_jobs = format!(
        r#"[{{"total_count":101,"jobs":[{}]}},{{"total_count":101,"jobs":[{{"id":1,"name":"Merge Conflict Gate","status":"completed"}}]}}]"#,
        page1_jobs.join(",")
    );
    let parsed_overlap_jobs = parse_workflow_jobs_pages(&overlapping_jobs)?;
    assert_eq!(
        parsed_overlap_jobs,
        ObservedWorkflowJobs { active_gate_jobs: 0, observed_jobs: 100, reported_total: 101 }
    );
    assert_eq!(
        classify_self_run_siblings(
            parsed_overlap_jobs.active_gate_jobs,
            parsed_overlap_jobs.observed_jobs,
            parsed_overlap_jobs.reported_total,
        ),
        SelfRunSiblingProbe::ProbeUnavailable
    );
    assert!(parse_workflow_jobs_pages("[]").is_err());
    assert!(parse_workflow_jobs_pages(r#"[{"jobs":[]}]"#).is_err());
    assert!(
        parse_workflow_jobs_pages(
            r#"[{"total_count":1,"jobs":[{"name":"CI Gate","status":"completed"}]}]"#
        )
        .is_err()
    );
    assert!(
        parse_workflow_jobs_pages(
            r#"[{"total_count":1,"jobs":[{"id":0,"name":"CI Gate","status":"completed"}]}]"#
        )
        .is_err()
    );
    assert!(parse_workflow_jobs_pages("not json").is_err());
    Ok(())
}

#[test]
fn run_sweeps_dependents_first_then_cancels_self_last() -> Result<(), String> {
    let page1_jobs: Vec<String> = (1u64..=100u64)
        .map(|id| format!(r#"{{"id":{id},"name":"CI Gate","status":"completed"}}"#))
        .collect();
    let jobs_json = format!(
        r#"[{{"total_count":102,"jobs":[{}]}},{{"total_count":102,"jobs":[{{"id":101,"name":"Fail-Fast Cancel (CI Gate)","status":"in_progress"}},{{"id":102,"name":"Coverage Gate","status":"in_progress"}}]}}]"#,
        page1_jobs.join(",")
    );
    let requested_json = format!(
        r#"[{{"total_count":1,"workflow_runs":[{{"id":107,"head_sha":"{STACKED_B_SHA}","status":"requested"}}]}}]"#
    );
    let pending_json = format!(
        r#"[{{"total_count":1,"workflow_runs":[{{"id":106,"head_sha":"{BEHIND_SHA}","status":"pending"}}]}}]"#
    );
    let waiting_json = format!(
        r#"[{{"total_count":1,"workflow_runs":[{{"id":104,"head_sha":"  {}  ","status":"waiting"}}]}}]"#,
        FAILED_SHA.to_ascii_uppercase(),
    );
    let queued_json = format!(
        r#"[{{"total_count":2,"workflow_runs":[{{"id":102,"head_sha":"{STACKED_A_SHA}","status":"queued"}},{{"id":103,"head_sha":"{STACKED_A_SHA}","status":"queued"}}]}}]"#
    );
    let in_progress_json = format!(
        r#"[{{"total_count":5,"workflow_runs":[{{"id":100,"head_sha":"{FAILED_SHA}","status":"in_progress"}},{{"id":101,"head_sha":"{STACKED_A_SHA}","status":"completed"}},{{"id":102,"head_sha":"{STACKED_A_SHA}","status":"in_progress"}}]}},{{"total_count":5,"workflow_runs":[{{"id":105,"head_sha":"{UNRELATED_SHA}","status":"in_progress"}},{{"id":108,"head_sha":"  {}  ","status":"in_progress"}}]}}]"#,
        STACKED_A_SHA.to_ascii_uppercase(),
    );
    let cmp = |head| format!("repos/dkubb/symbiote/compare/{FAILED_SHA}...{head}");

    let mut steps = vec![step(
        "gh",
        &["repo", "view", "--json", "nameWithOwner", "--jq", ".nameWithOwner"],
        ok_out("dkubb/symbiote\n"),
    )];
    // Layer 3 runs first: collects all 6 forward statuses plus [queued, in_progress]
    // reconciliation before issuing any compare or cancel calls.
    steps.extend(sweep_run_steps(
        "dkubb/symbiote",
        "release.yml",
        &[
            (WorkflowRunStatus::Requested, ok_out(&requested_json)),
            (WorkflowRunStatus::Pending, ok_out(&pending_json)),
            (WorkflowRunStatus::Waiting, ok_out(&waiting_json)),
            (WorkflowRunStatus::Queued, ok_out(&queued_json)),
            (WorkflowRunStatus::InProgress, ok_out(&in_progress_json)),
        ],
        &[],
    ));
    steps.extend([
        step("gh", &["api", &cmp(STACKED_B_SHA)], ok_out(r#"{"status":"ahead"}"#)),
        cancel_step("107"),
        step("gh", &["api", &cmp(BEHIND_SHA)], ok_out(r#"{"status":"behind"}"#)),
        cancel_step("104"),
        step("gh", &["api", &cmp(STACKED_A_SHA)], ok_out(r#"{"status":"ahead"}"#)),
        cancel_step("102"),
        cancel_step("103"),
        step("gh", &["api", &cmp(UNRELATED_SHA)], ok_out(r#"{"status":"diverged"}"#)),
        cancel_step("108"),
        // Layer 2 runs last so self-cancellation never terminates Layer 3 early.
        paginate_step(
            "repos/dkubb/symbiote/actions/runs/100/jobs?per_page=100",
            ok_out(&jobs_json),
        ),
        cancel_step("100"),
    ]);

    let mut runner = MockRunner::new(steps);
    let outcome = run_with_runner(
        Path::new("."),
        &s(&["--run-id", "100", "--sha", FAILED_SHA, "--workflow", "release.yml"]),
        &mut runner,
    )?;
    runner.assert_drained();
    let ids: Vec<u64> = outcome.cancelled_dependent_runs.iter().map(|id| id.as_u64()).collect();
    assert_eq!(ids, vec![107, 104, 102, 103, 108]);
    assert_eq!(
        (
            outcome.skipped_self,
            outcome.skipped_inactive,
            outcome.skipped_unrelated,
            outcome.skipped_unknown_ancestry,
            outcome.self_run_decision,
            outcome.self_run_cancelled,
            outcome.layer2_probe_failed,
            outcome.layer3_error_count,
            outcome.errors.len(),
        ),
        (1, 1, 2, 0, SelfRunCancelDecision::CancelSelfRun, true, false, 0, 0)
    );
    let rendered = format_outcome(&outcome);
    for needle in [
        "ci-fail-fast: repo=dkubb/symbiote workflow=release.yml run=100 sha=111111111",
        "dependents (cancelled): 107, 104, 102, 103, 108",
        "skipped: self=1 inactive=1 unrelated=2 unknown_ancestry=0",
        "self-run: cancelled run 100",
        "errors: 0",
    ] {
        assert!(rendered.contains(needle), "missing `{needle}` in:\n{rendered}");
    }
    Ok(())
}

#[test]
fn run_catches_pending_to_in_progress_transition_and_reconciliation_arrivals() -> Result<(), String>
{
    // Run 501 moves pending -> in_progress between queries, so it is absent from
    // pending/waiting/queued and caught by forward in_progress. Run 502 arrives
    // late and is caught by the reconciliation queued pass.
    let jobs_only_helpers = r#"[{"total_count":3,"jobs":[{"id":1,"name":"CI Gate","status":"completed"},{"id":2,"name":"Fail-Fast Cancel (CI Gate)","status":"in_progress"},{"id":3,"name":"Fail-Fast Cancel (Supply-Chain Gate)","status":"in_progress"}]}]"#;
    let forward_in_progress = format!(
        r#"[{{"total_count":1,"workflow_runs":[{{"id":501,"head_sha":"{STACKED_A_SHA}","status":"in_progress"}}]}}]"#
    );
    let reconcile_queued = format!(
        r#"[{{"total_count":1,"workflow_runs":[{{"id":502,"head_sha":"{STACKED_B_SHA}","status":"queued"}}]}}]"#
    );
    let cmp_a = format!("repos/dkubb/symbiote/compare/{FAILED_SHA}...{STACKED_A_SHA}");
    let cmp_b = format!("repos/dkubb/symbiote/compare/{FAILED_SHA}...{STACKED_B_SHA}");

    let mut steps = sweep_run_steps(
        "dkubb/symbiote",
        "ci.yml",
        &[(WorkflowRunStatus::InProgress, ok_out(&forward_in_progress))],
        &[(WorkflowRunStatus::Queued, ok_out(&reconcile_queued))],
    );
    steps.extend([
        step("gh", &["api", &cmp_a], ok_out(r#"{"status":"ahead"}"#)),
        cancel_step("501"),
        step("gh", &["api", &cmp_b], ok_out(r#"{"status":"ahead"}"#)),
        cancel_step("502"),
        paginate_step(
            "repos/dkubb/symbiote/actions/runs/500/jobs?per_page=100",
            ok_out(jobs_only_helpers),
        ),
    ]);

    let mut runner = MockRunner::new(steps);
    let outcome = run_with_runner(
        Path::new("."),
        &s(&["--repo", "dkubb/symbiote", "--run-id", "500", "--sha", FAILED_SHA]),
        &mut runner,
    )?;
    runner.assert_drained();
    let ids: Vec<u64> = outcome.cancelled_dependent_runs.iter().map(|id| id.as_u64()).collect();
    assert_eq!(ids, vec![501, 502]);
    // Concurrent Fail-Fast Cancel watchers must never count as active sibling gate jobs.
    assert_eq!(outcome.self_run_decision, SelfRunCancelDecision::SkipNoActiveSiblings);
    assert!(!outcome.self_run_cancelled);
    assert_eq!(outcome.errors, Vec::<String>::new());
    Ok(())
}

#[test]
fn run_skips_self_cancel_when_no_siblings_are_active_and_supports_dry_run() -> Result<(), String> {
    let ar_json = format!(
        r#"[{{"total_count":2,"workflow_runs":[{{"id":200,"head_sha":"{FAILED_SHA}","status":"in_progress"}},{{"id":201,"head_sha":"{STACKED_A_SHA}","status":"action_required"}}]}}]"#
    );
    let jobs_only_self_helper = r#"[{"total_count":2,"jobs":[{"id":1,"name":"CI Gate","status":"completed"},{"id":2,"name":"Fail-Fast Cancel (CI Gate)","status":"in_progress"}]}]"#;
    let compare_stacked_a = format!("repos/dkubb/symbiote/compare/{FAILED_SHA}...{STACKED_A_SHA}");

    // 1. Live run with only helper active and full total_count observed skips self-cancel cleanly.
    let mut live_steps = sweep_run_steps(
        "dkubb/symbiote",
        "ci.yml",
        &[(WorkflowRunStatus::ActionRequired, ok_out(&ar_json))],
        &[],
    );
    live_steps.push(step("gh", &["api", &compare_stacked_a], ok_out(r#"{"status":"ahead"}"#)));
    live_steps.push(cancel_step("201"));
    live_steps.push(paginate_step(
        "repos/dkubb/symbiote/actions/runs/200/jobs?per_page=100",
        ok_out(jobs_only_self_helper),
    ));
    let mut live_runner = MockRunner::new(live_steps);
    let code = run_and_print(
        Path::new("."),
        &s(&["--repo", "dkubb/symbiote", "--run-id", "200", "--sha", FAILED_SHA]),
        &mut live_runner,
    )?;
    live_runner.assert_drained();
    assert_eq!(code, ExitCode::SUCCESS);

    // 2. Dry-run with active gate sibling plans both dependent and self cancel without mutating.
    let jobs_with_sibling = r#"[{"total_count":2,"jobs":[{"id":1,"name":"Fail-Fast Cancel (CI Gate)","status":"in_progress"},{"id":2,"name":"Coverage Gate","status":"queued"}]}]"#;
    let mut dry_steps = sweep_run_steps(
        "dkubb/symbiote",
        "ci.yml",
        &[(WorkflowRunStatus::ActionRequired, ok_out(&ar_json))],
        &[],
    );
    dry_steps.push(step("gh", &["api", &compare_stacked_a], ok_out(r#"{"status":"ahead"}"#)));
    dry_steps.push(paginate_step(
        "repos/dkubb/symbiote/actions/runs/200/jobs?per_page=100",
        ok_out(jobs_with_sibling),
    ));
    let mut dry_runner = MockRunner::new(dry_steps);
    let dry_outcome = run_with_runner(
        Path::new("."),
        &s(&["--repo", "dkubb/symbiote", "--run-id", "200", "--sha", FAILED_SHA, "--dry-run"]),
        &mut dry_runner,
    )?;
    dry_runner.assert_drained();
    assert!(dry_outcome.dry_run);
    assert_eq!(dry_outcome.cancelled_dependent_runs.len(), 1);
    assert_eq!(dry_outcome.self_run_decision, SelfRunCancelDecision::CancelSelfRun);
    assert!(!dry_outcome.self_run_cancelled);
    let dry_text = format_outcome(&dry_outcome);
    assert!(dry_text.contains(
        "ci-fail-fast (dry-run): repo=dkubb/symbiote workflow=ci.yml run=200 sha=111111111"
    ));
    assert!(dry_text.contains("dependents (would cancel): 201"));
    assert!(dry_text.contains("skipped: self=1 inactive=0 unrelated=0 unknown_ancestry=0"));
    assert!(dry_text.contains("self-run: would cancel run 200"));
    Ok(())
}

#[test]
fn run_cancels_self_on_truncated_or_unknown_jobs_and_exits_2_on_truncated_runs()
-> Result<(), String> {
    // 1. Truncated jobs probe forces fail-safe self-cancel.
    let jobs_truncated = r#"[{"total_count":5,"jobs":[{"id":1,"name":"CI Gate","status":"completed"},{"id":2,"name":"Fail-Fast Cancel (CI Gate)","status":"in_progress"}]}]"#;
    let mut steps = sweep_run_steps("dkubb/symbiote", "ci.yml", &[], &[]);
    steps.extend([
        paginate_step(
            "repos/dkubb/symbiote/actions/runs/200/jobs?per_page=100",
            ok_out(jobs_truncated),
        ),
        cancel_step("200"),
    ]);
    let mut runner = MockRunner::new(steps);
    let trunc_outcome = run_with_runner(
        Path::new("."),
        &s(&["--repo", "dkubb/symbiote", "--run-id", "200", "--sha", FAILED_SHA]),
        &mut runner,
    )?;
    runner.assert_drained();
    assert_eq!(trunc_outcome.self_run_decision, SelfRunCancelDecision::CancelSelfRun);
    assert!(trunc_outcome.self_run_cancelled);
    assert_eq!(trunc_outcome.errors, Vec::<String>::new());

    // 2. Non-helper job with unknown status fails safe as active and cancels self.
    let jobs_unknown_status = r#"[{"total_count":2,"jobs":[{"id":1,"name":"Coverage Gate","status":"future_active_state"},{"id":2,"name":"Fail-Fast Cancel (CI Gate)","status":"in_progress"}]}]"#;
    let mut unknown_steps = sweep_run_steps("dkubb/symbiote", "ci.yml", &[], &[]);
    unknown_steps.extend([
        paginate_step(
            "repos/dkubb/symbiote/actions/runs/200/jobs?per_page=100",
            ok_out(jobs_unknown_status),
        ),
        cancel_step("200"),
    ]);
    let mut unknown_runner = MockRunner::new(unknown_steps);
    let unknown_outcome = run_with_runner(
        Path::new("."),
        &s(&["--repo", "dkubb/symbiote", "--run-id", "200", "--sha", FAILED_SHA]),
        &mut unknown_runner,
    )?;
    unknown_runner.assert_drained();
    assert_eq!(unknown_outcome.self_run_decision, SelfRunCancelDecision::CancelSelfRun);
    assert!(unknown_outcome.self_run_cancelled);

    // 3. Truncated workflow-runs listing records an explicit error, still cancels
    // observed dependents, and returns exit code 2 when Layer 2 completed cleanly.
    let jobs_clean_no_siblings = r#"[{"total_count":2,"jobs":[{"id":1,"name":"CI Gate","status":"completed"},{"id":2,"name":"Fail-Fast Cancel (CI Gate)","status":"in_progress"}]}]"#;
    let trunc_runs_json = format!(
        r#"[{{"total_count":1050,"workflow_runs":[{{"id":205,"head_sha":"{STACKED_A_SHA}","status":"in_progress"}}]}}]"#
    );
    let cmp_a = format!("repos/dkubb/symbiote/compare/{FAILED_SHA}...{STACKED_A_SHA}");
    let mut trunc_steps = sweep_run_steps(
        "dkubb/symbiote",
        "ci.yml",
        &[(WorkflowRunStatus::InProgress, ok_out(&trunc_runs_json))],
        &[],
    );
    trunc_steps.push(step("gh", &["api", &cmp_a], ok_out(r#"{"status":"ahead"}"#)));
    trunc_steps.push(cancel_step("205"));
    trunc_steps.push(paginate_step(
        "repos/dkubb/symbiote/actions/runs/200/jobs?per_page=100",
        ok_out(jobs_clean_no_siblings),
    ));
    let mut trunc_runner = MockRunner::new(trunc_steps);
    let exit_code = run_and_print(
        Path::new("."),
        &s(&["--repo", "dkubb/symbiote", "--run-id", "200", "--sha", FAILED_SHA]),
        &mut trunc_runner,
    )?;
    trunc_runner.assert_drained();
    assert_eq!(exit_code, ExitCode::from(EXIT_PARTIAL_DEPENDENT_ERRORS));
    Ok(())
}

#[test]
fn run_stops_layer3_on_aggregate_wall_clock_budget_and_still_runs_layer2() -> Result<(), String> {
    let jobs_active = r#"[{"total_count":2,"jobs":[{"id":1,"name":"Fail-Fast Cancel (CI Gate)","status":"in_progress"},{"id":2,"name":"Coverage Gate","status":"in_progress"}]}]"#;

    // 1. Budget exhausted during Layer 3 run listing stops listing immediately and still runs Layer 2.
    let mut list_clock_reads = 0usize;
    let list_steps = vec![
        paginate_step(
            &runs_ep("dkubb/symbiote", "ci.yml", WorkflowRunStatus::Requested),
            ok_out(EMPTY_RUNS_PAGES),
        ),
        paginate_step(
            "repos/dkubb/symbiote/actions/runs/700/jobs?per_page=100",
            ok_out(jobs_active),
        ),
        cancel_step("700"),
    ];
    let mut list_runner = MockRunner::new(list_steps);
    let list_outcome = run_with_runner_and_clock(
        Path::new("."),
        &s(&["--repo", "dkubb/symbiote", "--run-id", "700", "--sha", FAILED_SHA]),
        &mut list_runner,
        120_000,
        &mut || {
            list_clock_reads += 1;
            if list_clock_reads == 1 { 10_000 } else { 120_000 }
        },
    )?;
    list_runner.assert_drained();
    assert_eq!(
        list_runner.recorded_timeouts,
        vec![Some(Duration::from_secs(30)), None, None],
        "expected Layer 3 listing call capped at 30000ms and Layer 2 calls unclamped"
    );
    assert!(list_outcome.self_run_cancelled);
    assert_eq!(list_outcome.layer3_error_count, 1);
    assert!(list_outcome.errors[0].contains("Layer 3 run listing stopped after reaching 120000ms"));

    // 2. Budget exhausted before Layer 3 compare stops compare/cancel and still runs Layer 2.
    let ip_two = format!(
        r#"[{{"total_count":1,"workflow_runs":[{{"id":701,"head_sha":"{STACKED_A_SHA}","status":"in_progress"}}]}}]"#
    );
    let mut cmp_clock_reads = 0usize;
    let mut cmp_steps = sweep_run_steps(
        "dkubb/symbiote",
        "ci.yml",
        &[(WorkflowRunStatus::InProgress, ok_out(&ip_two))],
        &[],
    );
    cmp_steps.extend([
        paginate_step(
            "repos/dkubb/symbiote/actions/runs/700/jobs?per_page=100",
            ok_out(jobs_active),
        ),
        cancel_step("700"),
    ]);
    let mut cmp_runner = MockRunner::new(cmp_steps);
    let cmp_outcome = run_with_runner_and_clock(
        Path::new("."),
        &s(&["--repo", "dkubb/symbiote", "--run-id", "700", "--sha", FAILED_SHA]),
        &mut cmp_runner,
        120_000,
        &mut || {
            cmp_clock_reads += 1;
            if cmp_clock_reads <= 8 { 50_000 } else { 120_000 }
        },
    )?;
    cmp_runner.assert_drained();
    assert!(cmp_outcome.self_run_cancelled);
    assert_eq!(cmp_outcome.cancelled_dependent_runs, Vec::<WorkflowRunId>::new());
    assert_eq!(cmp_outcome.layer3_error_count, 1);
    assert!(
        cmp_outcome.errors[0]
            .contains("Layer 3 ancestry comparison stopped after reaching 120000ms")
    );
    Ok(())
}

#[test]
fn run_clamps_in_flight_layer3_calls_to_remaining_deadline() -> Result<(), String> {
    let jobs_active = r#"[{"total_count":2,"jobs":[{"id":1,"name":"Fail-Fast Cancel (CI Gate)","status":"in_progress"},{"id":2,"name":"Coverage Gate","status":"in_progress"}]}]"#;

    // 1. Calls started at 119900ms of a 120000ms budget clamp strictly to 100ms before exhaustion.
    let ip_identical = format!(
        r#"[{{"total_count":1,"workflow_runs":[{{"id":702,"head_sha":"{FAILED_SHA}","status":"in_progress"}}]}}]"#
    );
    let mut cancel_clock_reads = 0usize;
    let mut cancel_steps = sweep_run_steps(
        "dkubb/symbiote",
        "ci.yml",
        &[(WorkflowRunStatus::InProgress, ok_out(&ip_identical))],
        &[],
    );
    cancel_steps.extend([
        paginate_step(
            "repos/dkubb/symbiote/actions/runs/700/jobs?per_page=100",
            ok_out(jobs_active),
        ),
        cancel_step("700"),
    ]);
    let mut cancel_runner = MockRunner::new(cancel_steps);
    let cancel_outcome = run_with_runner_and_clock(
        Path::new("."),
        &s(&["--repo", "dkubb/symbiote", "--run-id", "700", "--sha", FAILED_SHA]),
        &mut cancel_runner,
        120_000,
        &mut || {
            cancel_clock_reads += 1;
            if cancel_clock_reads <= 8 { 119_900 } else { 120_000 }
        },
    )?;
    cancel_runner.assert_drained();
    let mut expected_timeouts = vec![Some(Duration::from_millis(100)); 8];
    expected_timeouts.extend([None, None]);
    assert_eq!(
        cancel_runner.recorded_timeouts, expected_timeouts,
        "Layer 3 calls started at 119900ms of a 120000ms budget must clamp to 100ms, never 1000ms"
    );
    assert!(cancel_outcome.self_run_cancelled);
    assert_eq!(cancel_outcome.cancelled_dependent_runs, Vec::<WorkflowRunId>::new());
    assert_eq!(cancel_outcome.layer3_error_count, 1);
    assert!(
        cancel_outcome.errors[0]
            .contains("Layer 3 dependent cancellation stopped after reaching 120000ms")
    );

    // 2. Listing, compare, and live cancel clamp progressively across fractional boundaries.
    let ip_two = format!(
        r#"[{{"total_count":1,"workflow_runs":[{{"id":701,"head_sha":"{STACKED_A_SHA}","status":"in_progress"}}]}}]"#
    );
    let cmp_stacked = format!("repos/dkubb/symbiote/compare/{FAILED_SHA}...{STACKED_A_SHA}");
    let mut clamp_steps = sweep_run_steps(
        "dkubb/symbiote",
        "ci.yml",
        &[(WorkflowRunStatus::InProgress, ok_out(&ip_two))],
        &[],
    );
    clamp_steps.push(step("gh", &["api", &cmp_stacked], ok_out(r#"{"status":"ahead"}"#)));
    clamp_steps.push(cancel_step("701"));
    clamp_steps.push(paginate_step(
        "repos/dkubb/symbiote/actions/runs/700/jobs?per_page=100",
        ok_out(jobs_active),
    ));
    clamp_steps.push(cancel_step("700"));
    let mut clamp_reads = 0usize;
    let mut clamp_runner = MockRunner::new(clamp_steps);
    let clamp_outcome = run_with_runner_and_clock(
        Path::new("."),
        &s(&["--repo", "dkubb/symbiote", "--run-id", "700", "--sha", FAILED_SHA]),
        &mut clamp_runner,
        120_000,
        &mut || {
            clamp_reads += 1;
            match clamp_reads {
                1..=8 => 115_500,
                9 => 118_750,
                _ => 119_900,
            }
        },
    )?;
    clamp_runner.assert_drained();
    assert_eq!(clamp_outcome.cancelled_dependent_runs.len(), 1);
    assert!(clamp_outcome.self_run_cancelled);
    assert_eq!(clamp_outcome.errors, Vec::<String>::new());
    let mut expected_clamp = vec![Some(Duration::from_millis(4_500)); 8];
    expected_clamp.extend([
        Some(Duration::from_millis(1_250)),
        Some(Duration::from_millis(100)),
        None,
        None,
    ]);
    assert_eq!(clamp_runner.recorded_timeouts, expected_clamp);
    Ok(())
}

#[test]
fn run_fails_closed_on_api_errors_and_surfaces_layer2_failure_as_err() -> Result<(), String> {
    let ip_json = format!(
        r#"[{{
            "total_count": 3,
            "workflow_runs": [
                {{"id": 301, "head_sha": "not-a-sha", "status": "in_progress"}},
                {{"id": 302, "head_sha": "{MISSING_SHA}", "status": "in_progress"}},
                {{"id": 303, "head_sha": "{STACKED_A_SHA}", "status": "in_progress"}}
            ]
        }}]"#
    );
    let compare_missing = format!("repos/dkubb/symbiote/compare/{FAILED_SHA}...{MISSING_SHA}");
    let compare_stacked_a = format!("repos/dkubb/symbiote/compare/{FAILED_SHA}...{STACKED_A_SHA}");

    let mut steps = sweep_run_steps(
        "dkubb/symbiote",
        "ci.yml",
        &[(WorkflowRunStatus::InProgress, ok_out(&ip_json))],
        &[],
    );
    steps.extend([
        step("gh", &["api", &compare_missing], err_out(1, "", "HTTP 404: Not Found")),
        step("gh", &["api", &compare_stacked_a], ok_out(r#"{"status":"ahead"}"#)),
        step(
            "gh",
            &["run", "cancel", "303", "--repo", "dkubb/symbiote"],
            err_out(1, "", "HTTP 409: already completed"),
        ),
        paginate_step(
            "repos/dkubb/symbiote/actions/runs/300/jobs?per_page=100",
            err_out(1, "", "HTTP 502: Bad Gateway"),
        ),
        step(
            "gh",
            &["run", "cancel", "300", "--repo", "dkubb/symbiote"],
            err_out(1, "", "HTTP 409: cannot cancel"),
        ),
    ]);

    let mut runner = MockRunner::new(steps.clone());
    let outcome = run_with_runner(
        Path::new("."),
        &s(&["--repo", "dkubb/symbiote", "--run-id", "300", "--sha", FAILED_SHA]),
        &mut runner,
    )?;
    runner.assert_drained();
    assert_eq!(outcome.cancelled_dependent_runs, Vec::<WorkflowRunId>::new());
    assert_eq!(outcome.skipped_unknown_ancestry, 2);
    assert_eq!(outcome.self_run_decision, SelfRunCancelDecision::CancelSelfRun);
    assert!(!outcome.self_run_cancelled);
    assert!(outcome.layer2_probe_failed);
    assert_eq!(outcome.layer3_error_count, 3);
    assert_eq!(outcome.errors.len(), 5);
    let summary = format_outcome(&outcome);
    assert!(summary.contains("dependents (cancelled): none"));
    assert!(summary.contains("skipped: self=0 inactive=0 unrelated=0 unknown_ancestry=2"));
    assert!(summary.contains("self-run: failed to cancel run 300"));
    assert!(summary.contains("errors: 5 ("));

    // Through run_and_print, failed live Layer 2 self-cancel returns Err (exit code 1).
    let mut err_runner = MockRunner::new(steps);
    let err = run_and_print(
        Path::new("."),
        &s(&["--repo", "dkubb/symbiote", "--run-id", "300", "--sha", FAILED_SHA]),
        &mut err_runner,
    )
    .err()
    .ok_or("expected Layer 2 self-cancel failure to return Err")?;
    err_runner.assert_drained();
    assert!(err.contains("HTTP 409: cannot cancel"));
    Ok(())
}

#[test]
fn run_isolates_list_runs_failure_and_distinguishes_probe_vs_layer3_diagnostics()
-> Result<(), String> {
    // 1. Layer 3 list failure + Layer 2 succeeds -> exit code 2 with Layer 3 diagnostic.
    let mut list_err_steps = sweep_run_steps(
        "dkubb/symbiote",
        "ci.yml",
        &[(WorkflowRunStatus::Requested, err_out(1, "", "rate limited"))],
        &[],
    );
    list_err_steps.extend([
        paginate_step(
            "repos/dkubb/symbiote/actions/runs/400/jobs?per_page=100",
            ok_out(
                r#"[{"total_count":2,"jobs":[{"id":1,"name":"Fail-Fast Cancel (CI Gate)","status":"in_progress"},{"id":2,"name":"Coverage Gate","status":"in_progress"}]}]"#,
            ),
        ),
        cancel_step("400"),
    ]);
    let mut list_err_runner = MockRunner::new(list_err_steps);
    let code = run_and_print(
        Path::new("."),
        &s(&["--repo", "dkubb/symbiote", "--run-id", "400", "--sha", FAILED_SHA]),
        &mut list_err_runner,
    )?;
    list_err_runner.assert_drained();
    assert_eq!(code, ExitCode::from(EXIT_PARTIAL_DEPENDENT_ERRORS));

    // 2. Layer 3 clean + Layer 2 jobs probe fails + Layer 2 self-cancel succeeds -> exit code 2
    // with accurate Layer 2 probe diagnostic (never mislabeled as Layer 3 errors).
    let mut probe_err_steps = sweep_run_steps("dkubb/symbiote", "ci.yml", &[], &[]);
    probe_err_steps.extend([
        paginate_step(
            "repos/dkubb/symbiote/actions/runs/401/jobs?per_page=100",
            err_out(1, "", "HTTP 503: jobs unavailable"),
        ),
        cancel_step("401"),
    ]);
    let mut probe_err_runner = MockRunner::new(probe_err_steps.clone());
    let probe_outcome = run_with_runner(
        Path::new("."),
        &s(&["--repo", "dkubb/symbiote", "--run-id", "401", "--sha", FAILED_SHA]),
        &mut probe_err_runner,
    )?;
    probe_err_runner.assert_drained();
    assert!(probe_outcome.layer2_probe_failed);
    assert_eq!(probe_outcome.layer3_error_count, 0);
    assert!(probe_outcome.self_run_cancelled);
    let probe_only_diag = format_partial_error_diagnostic(&probe_outcome);
    assert!(
        probe_only_diag.starts_with(
            "xtask `ci-fail-fast` completed Layer 2 self-cancel after Layer 2 jobs probe error: "
        ),
        "unexpected probe-only diagnostic: {probe_only_diag}"
    );
    let mut probe_print_runner = MockRunner::new(probe_err_steps);
    assert_eq!(
        run_and_print(
            Path::new("."),
            &s(&["--repo", "dkubb/symbiote", "--run-id", "401", "--sha", FAILED_SHA]),
            &mut probe_print_runner,
        )?,
        ExitCode::from(EXIT_PARTIAL_DEPENDENT_ERRORS)
    );
    probe_print_runner.assert_drained();

    // 3. Verify all three diagnostic formatting arms explicitly.
    let base_outcome = CiFailFastOutcome {
        repo: RepoSlug::try_new("dkubb/symbiote".to_owned()).map_err(|e| e.to_string())?,
        workflow: WorkflowFileName::try_new("ci.yml".to_owned()).map_err(|e| e.to_string())?,
        run_id: WorkflowRunId::from_u64(600).ok_or("600")?,
        failed_sha: FullGitSha::try_new(FAILED_SHA.to_owned()).map_err(|e| e.to_string())?,
        dry_run: false,
        cancelled_dependent_runs: vec![],
        skipped_self: 1,
        skipped_inactive: 0,
        skipped_unrelated: 0,
        skipped_unknown_ancestry: 0,
        self_run_decision: SelfRunCancelDecision::SkipNoActiveSiblings,
        self_run_cancelled: false,
        layer2_probe_failed: false,
        layer3_error_count: 0,
        errors: vec![],
    };
    let both_diag = format_partial_error_diagnostic(&CiFailFastOutcome {
        layer2_probe_failed: true,
        layer3_error_count: 1,
        errors: vec!["l3 err".to_owned(), "l2 probe err".to_owned()],
        ..base_outcome.clone()
    });
    assert_eq!(
        both_diag,
        "xtask `ci-fail-fast` completed Layer 2 self-cancel with Layer 2 probe and Layer 3 errors: l3 err; l2 probe err"
    );
    let l3_only_diag = format_partial_error_diagnostic(&CiFailFastOutcome {
        layer2_probe_failed: false,
        layer3_error_count: 1,
        errors: vec!["l3 err".to_owned()],
        ..base_outcome.clone()
    });
    assert_eq!(l3_only_diag, "xtask `ci-fail-fast` completed Layer 2 with Layer 3 errors: l3 err");

    // Exercise format_outcome SkipNoActiveSiblings branch directly too.
    let skipped_text = format_outcome(&base_outcome);
    assert!(
        skipped_text
            .contains("ci-fail-fast: repo=dkubb/symbiote workflow=ci.yml run=600 sha=111111111")
    );
    assert!(skipped_text.contains("skipped: self=1 inactive=0 unrelated=0 unknown_ancestry=0"));
    assert!(skipped_text.contains("skipped (no active sibling jobs)"));
    Ok(())
}

#[test]
fn format_partial_error_diagnostic_reports_dry_run_without_claiming_cancel() -> Result<(), String> {
    let base_outcome = CiFailFastOutcome {
        repo: RepoSlug::try_new("dkubb/symbiote".to_owned()).map_err(|e| e.to_string())?,
        workflow: WorkflowFileName::try_new("ci.yml".to_owned()).map_err(|e| e.to_string())?,
        run_id: WorkflowRunId::from_u64(600).ok_or("600")?,
        failed_sha: FullGitSha::try_new(FAILED_SHA.to_owned()).map_err(|e| e.to_string())?,
        dry_run: true,
        cancelled_dependent_runs: vec![],
        skipped_self: 0,
        skipped_inactive: 0,
        skipped_unrelated: 0,
        skipped_unknown_ancestry: 0,
        self_run_decision: SelfRunCancelDecision::CancelSelfRun,
        self_run_cancelled: false,
        layer2_probe_failed: true,
        layer3_error_count: 1,
        errors: vec!["l3 err".to_owned(), "l2 probe err".to_owned()],
    };
    assert_eq!(
        format_partial_error_diagnostic(&base_outcome),
        "xtask `ci-fail-fast` dry-run evaluated Layer 2 without cancelling with Layer 2 probe and Layer 3 errors: l3 err; l2 probe err"
    );
    let dry_probe = CiFailFastOutcome {
        layer2_probe_failed: true,
        layer3_error_count: 0,
        errors: vec!["l2 probe err".to_owned()],
        ..base_outcome.clone()
    };
    assert_eq!(
        format_partial_error_diagnostic(&dry_probe),
        "xtask `ci-fail-fast` dry-run evaluated Layer 2 without cancelling after Layer 2 jobs probe error: l2 probe err"
    );
    let dry_l3 = CiFailFastOutcome {
        layer2_probe_failed: false,
        layer3_error_count: 1,
        errors: vec!["l3 err".to_owned()],
        ..base_outcome
    };
    assert_eq!(
        format_partial_error_diagnostic(&dry_l3),
        "xtask `ci-fail-fast` dry-run evaluated Layer 2 without cancelling with Layer 3 errors: l3 err"
    );
    Ok(())
}

#[test]
fn run_validates_repo_resolution_and_bad_argument_entrypoints() {
    // Repo resolution failure aborts early cleanly.
    let mut repo_err_runner = MockRunner::new(vec![step(
        "gh",
        &["repo", "view", "--json", "nameWithOwner", "--jq", ".nameWithOwner"],
        err_out(1, "", "not logged in"),
    )]);
    assert!(
        run_with_runner(
            Path::new("."),
            &s(&["--run-id", "500", "--sha", FAILED_SHA]),
            &mut repo_err_runner
        )
        .is_err()
    );
    repo_err_runner.assert_drained();

    // Invalid repository slug from `gh repo view` also fails closed.
    let mut bad_slug_runner = MockRunner::new(vec![step(
        "gh",
        &["repo", "view", "--json", "nameWithOwner", "--jq", ".nameWithOwner"],
        ok_out("../evil\n"),
    )]);
    assert!(
        run_with_runner(
            Path::new("."),
            &s(&["--run-id", "500", "--sha", FAILED_SHA]),
            &mut bad_slug_runner,
        )
        .is_err()
    );
    bad_slug_runner.assert_drained();

    // Real `run` entrypoint and `run_and_print` reject bad args immediately without spawning `gh`.
    assert!(run(Path::new("."), &[]).is_err());
    let mut unused_runner = MockRunner::new(vec![]);
    assert!(run_and_print(Path::new("."), &[], &mut unused_runner).is_err());
    unused_runner.assert_drained();
}

#[test]
fn domains_and_decision_functions_enforce_invariants() -> Result<(), String> {
    assert_eq!(WorkflowRunId::from_u64(0), None);
    let rid = WorkflowRunId::from_u64(42_000_000_000).ok_or("valid run id")?;
    assert_eq!(rid.as_u64(), 42_000_000_000);
    assert_eq!(rid.as_inner().get(), 42_000_000_000);
    assert_eq!(rid.into_inner().get(), 42_000_000_000);
    assert_eq!(WorkflowRunId::try_from(NonZeroU64::MIN).map(WorkflowRunId::as_u64), Ok(1));
    assert_eq!(format!("{rid}"), "42000000000");
    assert_eq!("42000000000".parse::<WorkflowRunId>(), Ok(rid));
    assert!("0".parse::<WorkflowRunId>().is_err());

    assert_eq!(format!("{InvalidWorkflowFileNameError}"), "invalid workflow filename");
    let wf = WorkflowFileName::try_new(" ci.yml ".to_owned()).map_err(|e| e.to_string())?;
    assert_eq!(wf.as_str(), "ci.yml");
    assert_eq!(format!("{wf}"), "ci.yml");
    assert_eq!("ci.yml".parse::<WorkflowFileName>(), Ok(wf.clone()));
    assert_eq!(wf.into_inner(), "ci.yml");
    for bad in ["", "-ci.yml", ".ci.yml", "ci.yml.", "a..b.yml", "dir/ci.yml"] {
        assert!(WorkflowFileName::try_new(bad.to_owned()).is_err(), "expected error for `{bad}`");
    }

    assert_eq!(
        ACTIVE_WORKFLOW_RUN_STATUSES,
        [
            WorkflowRunStatus::Requested,
            WorkflowRunStatus::Pending,
            WorkflowRunStatus::Waiting,
            WorkflowRunStatus::ActionRequired,
            WorkflowRunStatus::Queued,
            WorkflowRunStatus::InProgress,
        ]
    );
    assert_eq!(
        RECONCILIATION_WORKFLOW_RUN_STATUSES,
        [WorkflowRunStatus::Queued, WorkflowRunStatus::InProgress]
    );
    assert_eq!(all_sweep_statuses().len(), 8);

    let mut active_count = 0usize;
    for &status in WorkflowRunStatus::members() {
        assert_eq!(WorkflowRunStatus::parse(status.as_str()), Ok(status));
        if status.is_active() {
            assert!(ACTIVE_WORKFLOW_RUN_STATUSES.contains(&status));
            active_count += 1;
        }
    }
    assert_eq!(active_count, ACTIVE_WORKFLOW_RUN_STATUSES.len());
    assert!(WorkflowRunStatus::parse("not-a-status").is_err());

    for &cmp in CompareStatus::members() {
        assert_eq!(CompareStatus::parse(cmp.as_str()), Ok(cmp));
        assert_eq!(
            cmp.base_is_ancestor(),
            matches!(cmp, CompareStatus::Ahead | CompareStatus::Identical)
        );
    }
    assert!(CompareStatus::parse("not-a-compare").is_err());
    Ok(())
}

#[test]
fn decision_truth_tables_enforce_fail_closed_and_exit_contracts() {
    let mut status_opts = vec![None];
    status_opts.extend(WorkflowRunStatus::members().iter().copied().map(Some));
    let mut evidences = vec![AncestryEvidence::Unknown];
    evidences.extend(CompareStatus::members().iter().copied().map(AncestryEvidence::Known));

    for is_self in [false, true] {
        for &status in &status_opts {
            assert_eq!(
                is_active_sibling_gate_job(is_self, status),
                !is_self && status.is_none_or(WorkflowRunStatus::is_active)
            );
            let needs_check = needs_ancestry_check(is_self, status);
            assert_eq!(needs_check, !is_self && status.is_some_and(WorkflowRunStatus::is_active));
            for &evidence in &evidences {
                let decision = decide_dependent_run(is_self, status, evidence);
                let expected = if is_self {
                    DependentRunDecision::SkipSelfRun
                } else if !status.is_some_and(WorkflowRunStatus::is_active) {
                    DependentRunDecision::SkipInactive
                } else {
                    match evidence {
                        AncestryEvidence::Known(cmp) if cmp.base_is_ancestor() => {
                            DependentRunDecision::Cancel
                        }
                        AncestryEvidence::Known(_) => DependentRunDecision::SkipUnrelated,
                        AncestryEvidence::Unknown => DependentRunDecision::SkipUnknownAncestry,
                    }
                };
                assert_eq!(decision, expected);
            }
        }
    }

    assert_eq!(classify_layer3_budget(0, 120_000), Layer3BudgetStatus::WithinBudget);
    assert_eq!(classify_layer3_budget(119_900, 120_000), Layer3BudgetStatus::WithinBudget);
    assert_eq!(classify_layer3_budget(120_000, 120_000), Layer3BudgetStatus::Exhausted);
    assert_eq!(classify_layer3_budget(180_000, 120_000), Layer3BudgetStatus::Exhausted);
    assert_eq!(clamped_layer3_call_timeout_ms(0, 120_000, 30_000), Some(30_000));
    assert_eq!(clamped_layer3_call_timeout_ms(90_000, 120_000, 30_000), Some(30_000));
    assert_eq!(clamped_layer3_call_timeout_ms(90_001, 120_000, 30_000), Some(29_999));
    assert_eq!(clamped_layer3_call_timeout_ms(119_900, 120_000, 30_000), Some(100));
    assert_eq!(clamped_layer3_call_timeout_ms(119_999, 120_000, 30_000), Some(1));
    assert_eq!(clamped_layer3_call_timeout_ms(120_000, 120_000, 30_000), None);
    assert_eq!(clamped_layer3_call_timeout_ms(180_000, 120_000, 30_000), None);
    assert_eq!(clamped_layer3_call_timeout_ms(0, 120_000, 0), None);
    assert_eq!(elapsed_duration_ms(Duration::ZERO), 0);
    assert_eq!(elapsed_duration_ms(Duration::from_millis(119_900)), 119_900);
    assert_eq!(elapsed_duration_ms(Duration::new(119, 900_000_001)), 119_901);
    assert_eq!(elapsed_duration_ms(Duration::MAX), u64::MAX);

    assert_eq!(classify_self_run_siblings(0, 0, 0), SelfRunSiblingProbe::NoActiveSiblings);
    assert_eq!(classify_self_run_siblings(0, 2, 2), SelfRunSiblingProbe::NoActiveSiblings);
    assert_eq!(classify_self_run_siblings(0, 2, 5), SelfRunSiblingProbe::ProbeUnavailable);
    assert_eq!(classify_self_run_siblings(1, 2, 5), SelfRunSiblingProbe::ActiveSiblingsPresent);
    assert_eq!(classify_self_run_siblings(1, 5, 5), SelfRunSiblingProbe::ActiveSiblingsPresent);
    assert_eq!(
        decide_self_run_cancel(SelfRunSiblingProbe::NoActiveSiblings),
        SelfRunCancelDecision::SkipNoActiveSiblings
    );
    assert_eq!(
        decide_self_run_cancel(SelfRunSiblingProbe::ActiveSiblingsPresent),
        SelfRunCancelDecision::CancelSelfRun
    );
    assert_eq!(
        decide_self_run_cancel(SelfRunSiblingProbe::ProbeUnavailable),
        SelfRunCancelDecision::CancelSelfRun
    );

    assert_eq!(classify_workflow_runs_listing(0, 0), WorkflowRunsListingCompleteness::Complete);
    assert_eq!(classify_workflow_runs_listing(2, 2), WorkflowRunsListingCompleteness::Complete);
    assert_eq!(classify_workflow_runs_listing(3, 2), WorkflowRunsListingCompleteness::Complete);
    assert_eq!(classify_workflow_runs_listing(1, 2), WorkflowRunsListingCompleteness::Truncated);

    for decision in
        [SelfRunCancelDecision::CancelSelfRun, SelfRunCancelDecision::SkipNoActiveSiblings]
    {
        for dry_run in [false, true] {
            for self_cancelled in [false, true] {
                let failed = layer2_self_cancel_failed(decision, dry_run, self_cancelled);
                assert_eq!(
                    failed,
                    decision == SelfRunCancelDecision::CancelSelfRun && !dry_run && !self_cancelled
                );
            }
        }
    }
    assert_eq!(decide_exit_disposition(false, false), CiFailFastExitDisposition::Clean);
    assert_eq!(
        decide_exit_disposition(false, true),
        CiFailFastExitDisposition::PartialDependentErrors
    );
    assert_eq!(decide_exit_disposition(true, false), CiFailFastExitDisposition::Layer2Failed);
    assert_eq!(decide_exit_disposition(true, true), CiFailFastExitDisposition::Layer2Failed);
    assert_eq!(exit_code_for_disposition(CiFailFastExitDisposition::Clean), 0);
    assert_eq!(
        exit_code_for_disposition(CiFailFastExitDisposition::PartialDependentErrors),
        EXIT_PARTIAL_DEPENDENT_ERRORS
    );
    assert_eq!(exit_code_for_disposition(CiFailFastExitDisposition::Layer2Failed), 1);
}
