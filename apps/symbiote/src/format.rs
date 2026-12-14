//! Human-readable and JSON formatters for `demo`, `dst`, `schema`, `run`, `run-plan`, and `status` outputs.

use core::fmt::Write as _;

use serde_json::{Value, json};
use symbiote_adapter_cli::provider_response_json_schema;
use symbiote_kernel::ScopeRollup;
use symbiote_sim::{SimReport, SimSeed};

use crate::cli::OutputFormat;
use crate::plan_runner::{
    CompiledStepSummary, PlanDryRunSummary, PlanExecutionOutput, PlanRunSummary,
};
use crate::reconcile::{ReconcileResolution, ReconcileSummary, ReconciledJobEntry};
use crate::session::SessionSummary;
use crate::status::{JobStatusSummary, SessionStatusSummary};

fn scope_rollup_json(rollup: &[ScopeRollup]) -> Vec<Value> {
    rollup
        .iter()
        .map(|scope| {
            json!({
                "scope_id": scope.scope_id.as_u64(),
                "parent": scope.parent.map(symbiote_kernel::ScopeInstanceId::as_u64),
                "revision": scope.revision.as_u64(),
                "open_jobs": scope.open_jobs,
                "completed_jobs": scope.completed_jobs,
                "output_state": scope.output_state.as_str(),
                "drain_state": scope.drain_state.as_str(),
            })
        })
        .collect()
}

fn demo_report_json_value(report: &SimReport) -> Value {
    json!({
        "seed": report.seed.as_u64(),
        "ticks": report.ticks,
        "accepted_events": report.accepted_events,
        "rejected_events": report.rejected_events,
        "splices_admitted": report.splices_admitted,
        "splices_rejected": report.splices_rejected,
        "retries_executed": report.retries_executed,
        "crashes_recovered": report.crashes_recovered,
        "store_faults_recovered": report.store_faults_recovered,
        "cancel_races_tested": report.cancel_races_tested,
        "confluence_trials_passed": report.confluence_trials_passed,
        "scope_rollup": scope_rollup_json(&report.scope_rollup),
        "final_context": report.final_context_items,
    })
}

fn append_scope_rollup_lines(out: &mut String, rollup: &[ScopeRollup]) {
    let _ = writeln!(out, "scope_rollup:");
    for scope in rollup {
        let parent = scope.parent.map_or_else(|| "root".to_owned(), |id| id.as_u64().to_string());
        let _ = writeln!(
            out,
            "  - scope={} parent={} revision={} open_jobs={} completed_jobs={} output={} drain={}",
            scope.scope_id.as_u64(),
            parent,
            scope.revision.as_u64(),
            scope.open_jobs,
            scope.completed_jobs,
            scope.output_state.as_str(),
            scope.drain_state.as_str(),
        );
    }
}

/// Format a single `demo` [`SimReport`] according to [`OutputFormat`].
#[must_use]
pub fn format_demo_report(report: &SimReport, format: OutputFormat) -> String {
    if format == OutputFormat::Json {
        return format!("{:#}", demo_report_json_value(report));
    }

    let mut out = String::new();
    let _ = writeln!(out, "Symbiote Hierarchical WorkflowNet Splice Demo");
    let _ = writeln!(out, "seed: {}", report.seed.as_u64());
    let _ = writeln!(out, "ticks: {}", report.ticks);
    let _ = writeln!(out, "accepted_events: {}", report.accepted_events);
    let _ = writeln!(out, "rejected_events: {}", report.rejected_events);
    let _ = writeln!(out, "splices_admitted: {}", report.splices_admitted);
    let _ = writeln!(out, "splices_rejected: {}", report.splices_rejected);
    let _ = writeln!(out, "retries_executed: {}", report.retries_executed);
    let _ = writeln!(out, "crashes_recovered: {}", report.crashes_recovered);
    let _ = writeln!(out, "store_faults_recovered: {}", report.store_faults_recovered);
    let _ = writeln!(out, "cancel_races_tested: {}", report.cancel_races_tested);
    let _ = writeln!(out, "confluence_trials_passed: {}", report.confluence_trials_passed);
    append_scope_rollup_lines(&mut out, &report.scope_rollup);
    let _ = write!(out, "final_context: [{}]", report.final_context_items.join(", "));
    out
}

/// Format a completed multi-seed `dst` sweep according to [`OutputFormat`].
#[must_use]
pub fn format_dst_reports(
    start_seed: SimSeed,
    reports: &[SimReport],
    format: OutputFormat,
) -> String {
    let start_seed_u64 = start_seed.as_u64();
    let total_ticks: usize = reports.iter().map(|r| r.ticks).sum();
    let total_accepted: usize = reports.iter().map(|r| r.accepted_events).sum();
    let total_rejected: usize = reports.iter().map(|r| r.rejected_events).sum();
    let total_splices: usize = reports.iter().map(|r| r.splices_admitted).sum();
    let total_splices_rejected: usize = reports.iter().map(|r| r.splices_rejected).sum();
    let total_retries: usize = reports.iter().map(|r| r.retries_executed).sum();
    let total_crashes: usize = reports.iter().map(|r| r.crashes_recovered).sum();
    let total_store_faults: usize = reports.iter().map(|r| r.store_faults_recovered).sum();
    let total_cancel_races: usize = reports.iter().map(|r| r.cancel_races_tested).sum();
    let total_confluence_trials: usize = reports.iter().map(|r| r.confluence_trials_passed).sum();

    if format == OutputFormat::Json {
        let per_seed: Vec<Value> = reports.iter().map(demo_report_json_value).collect();
        let value = json!({
            "start_seed": start_seed_u64,
            "seeds_executed": reports.len(),
            "oracle_failures": 0,
            "total_ticks": total_ticks,
            "total_accepted_events": total_accepted,
            "total_rejected_events": total_rejected,
            "total_splices_admitted": total_splices,
            "total_splices_rejected": total_splices_rejected,
            "total_retries_executed": total_retries,
            "total_crashes_recovered": total_crashes,
            "total_store_faults_recovered": total_store_faults,
            "total_cancel_races_tested": total_cancel_races,
            "total_confluence_trials_passed": total_confluence_trials,
            "reports": per_seed,
        });
        return format!("{value:#}");
    }

    let mut out = String::new();
    let _ = writeln!(out, "Symbiote DST Chaos Sweep");
    let _ = writeln!(out, "start_seed: {start_seed_u64}");
    let _ = writeln!(out, "seeds_executed: {}", reports.len());
    let _ = writeln!(out, "oracle_failures: 0");
    let _ = writeln!(out, "total_ticks: {total_ticks}");
    let _ = writeln!(out, "total_accepted_events: {total_accepted}");
    let _ = writeln!(out, "total_rejected_events: {total_rejected}");
    let _ = writeln!(out, "total_splices_admitted: {total_splices}");
    let _ = writeln!(out, "total_splices_rejected: {total_splices_rejected}");
    let _ = writeln!(out, "total_retries_executed: {total_retries}");
    let _ = writeln!(out, "total_crashes_recovered: {total_crashes}");
    let _ = writeln!(out, "total_store_faults_recovered: {total_store_faults}");
    let _ = writeln!(out, "total_cancel_races_tested: {total_cancel_races}");
    let _ = write!(out, "total_confluence_trials_passed: {total_confluence_trials}");
    out
}

/// Format a completed provider [`SessionSummary`] according to [`OutputFormat`].
#[must_use]
pub fn format_session_summary(summary: &SessionSummary, format: OutputFormat) -> String {
    if format == OutputFormat::Json {
        let value = json!({
            "provider": summary.provider.as_str(),
            "ticks": summary.ticks.into_inner(),
            "accepted_events": summary.accepted_events.into_inner(),
            "rejected_events": summary.rejected_events.into_inner(),
            "splices_admitted": summary.splices_admitted.into_inner(),
            "scope_rollup": scope_rollup_json(summary.scope_rollup.as_slice()),
            "final_context": summary.final_context.items(),
        });
        return format!("{value:#}");
    }

    let mut out = String::new();
    let _ = writeln!(out, "Symbiote Session Summary");
    let _ = writeln!(out, "provider: {}", summary.provider.as_str());
    let _ = writeln!(out, "ticks: {}", summary.ticks.into_inner());
    let _ = writeln!(out, "accepted_events: {}", summary.accepted_events.into_inner());
    let _ = writeln!(out, "rejected_events: {}", summary.rejected_events.into_inner());
    let _ = writeln!(out, "splices_admitted: {}", summary.splices_admitted.into_inner());
    append_scope_rollup_lines(&mut out, summary.scope_rollup.as_slice());
    let _ = write!(out, "final_context: [{}]", summary.final_context.items().join(", "));
    out
}

/// Format `symbiote_adapter_cli::provider_response_json_schema()` as pretty JSON.
#[must_use]
pub fn format_provider_schema() -> String {
    let schema = provider_response_json_schema();
    format!("{schema:#}")
}

fn compiled_steps_json(steps: &[CompiledStepSummary]) -> Vec<Value> {
    steps
        .iter()
        .map(|s| match s {
            CompiledStepSummary::PlanFork { transition_id } => json!({
                "capability_id": *s.capability_id().as_inner(),
                "transition_id": *transition_id.as_inner(),
                "kind": symbiote_plan::PlanStepKind::PlanFork.as_str(),
            }),
            CompiledStepSummary::PlanJoin { transition_id, leaves } => {
                let deps: Vec<&str> = leaves.iter().map(symbiote_plan::TaskId::as_str).collect();
                json!({
                    "capability_id": *s.capability_id().as_inner(),
                    "transition_id": *transition_id.as_inner(),
                    "kind": symbiote_plan::PlanStepKind::PlanJoin.as_str(),
                    "depends_on": deps,
                })
            }
            CompiledStepSummary::Task { transition_id, task, working_dir } => {
                let deps: Vec<&str> =
                    task.depends_on().iter().map(symbiote_plan::TaskId::as_str).collect();
                json!({
                    "capability_id": *task.capability_id().as_inner(),
                    "transition_id": *transition_id.as_inner(),
                    "kind": symbiote_plan::PlanStepKind::Task.as_str(),
                    "task_id": task.task_id().as_str(),
                    "title": task.title().as_str(),
                    "status": task.status().as_str(),
                    "depends_on": deps,
                    "git_branch": task.git_branch().map(symbiote_plan::TaskBranch::as_str),
                    "working_dir": working_dir.as_str(),
                })
            }
        })
        .collect()
}

/// Format a `run-plan --dry-run` [`PlanDryRunSummary`] according to [`OutputFormat`].
#[must_use]
pub fn format_plan_dry_run(summary: &PlanDryRunSummary, format: OutputFormat) -> String {
    if format == OutputFormat::Json {
        let value = json!({
            "mode": "dry-run",
            "plan_path": summary.plan_path.as_str(),
            "filter": summary.filter.as_str(),
            "provider": summary.provider.as_str(),
            "worker_mode": summary.worker_mode.as_str(),
            "capacity": summary.capacity.into_inner(),
            "task_count": summary.task_count.into_inner(),
            "transition_count": summary.transition_count.into_inner(),
            "place_count": summary.place_count.into_inner(),
            "has_plan_fork": summary.has_plan_fork.is_present(),
            "has_plan_join": summary.has_plan_join.is_present(),
            "steps": compiled_steps_json(summary.steps.as_slice()),
        });
        return format!("{value:#}");
    }

    let mut out = String::new();
    let _ = writeln!(out, "Symbiote Compiled Plan (Dry Run)");
    let _ = writeln!(out, "plan_path: {}", summary.plan_path.as_str());
    let _ = writeln!(out, "filter: {}", summary.filter.as_str());
    let _ = writeln!(out, "provider: {}", summary.provider.as_str());
    let _ = writeln!(out, "worker_mode: {}", summary.worker_mode.as_str());
    let _ = writeln!(out, "capacity: {}", summary.capacity.into_inner());
    let _ = writeln!(out, "task_count: {}", summary.task_count.into_inner());
    let _ = writeln!(out, "transition_count: {}", summary.transition_count.into_inner());
    let _ = writeln!(out, "place_count: {}", summary.place_count.into_inner());
    let _ = writeln!(out, "has_plan_fork: {}", summary.has_plan_fork.as_str());
    let _ = writeln!(out, "has_plan_join: {}", summary.has_plan_join.as_str());
    let _ = writeln!(out, "steps:");
    for (idx, step) in summary.steps.iter().enumerate() {
        let label = step.task_id().map_or(step.kind().as_str(), symbiote_plan::TaskId::as_str);
        let dir = step.working_dir().map_or("synthetic", symbiote_adapter_cli::WorkingDir::as_str);
        let suffix = if idx + 1 == summary.steps.len() { "" } else { "\n" };
        let _ = write!(
            out,
            "  - cap={} tr={} kind={} label={} working_dir={}{suffix}",
            *step.capability_id().as_inner(),
            *step.transition_id().as_inner(),
            step.kind().as_str(),
            label,
            dir,
        );
    }
    out
}

/// Format a completed `run-plan` [`PlanRunSummary`] according to [`OutputFormat`].
#[must_use]
pub fn format_plan_run_summary(summary: &PlanRunSummary, format: OutputFormat) -> String {
    if format == OutputFormat::Json {
        let value = json!({
            "mode": "execute",
            "plan_path": summary.plan_path.as_str(),
            "provider": summary.provider.as_str(),
            "worker_mode": summary.worker_mode.as_str(),
            "filter": summary.filter.as_str(),
            "capacity": summary.capacity.into_inner(),
            "resume": summary.resume.as_str(),
            "state_dir": summary.state_dir.as_ref().map(crate::cli::StateDirPath::as_str),
            "session_id": summary.session_id.as_u64(),
            "ticks": summary.ticks.into_inner(),
            "blocked_polls": summary.blocked_polls.into_inner(),
            "accepted_events": summary.accepted_events.into_inner(),
            "rejected_events": summary.rejected_events.into_inner(),
            "splices_admitted": summary.splices_admitted.into_inner(),
            "task_count": summary.task_count.into_inner(),
            "scope_rollup": scope_rollup_json(summary.scope_rollup.as_slice()),
            "final_context": summary.final_context.items(),
        });
        return format!("{value:#}");
    }

    let mut out = String::new();
    let _ = writeln!(out, "Symbiote Plan Execution Summary");
    let _ = writeln!(out, "plan_path: {}", summary.plan_path.as_str());
    let _ = writeln!(out, "provider: {}", summary.provider.as_str());
    let _ = writeln!(out, "worker_mode: {}", summary.worker_mode.as_str());
    let _ = writeln!(out, "filter: {}", summary.filter.as_str());
    let _ = writeln!(out, "capacity: {}", summary.capacity.into_inner());
    let _ = writeln!(out, "resume: {}", summary.resume.as_str());
    if let Some(dir) = &summary.state_dir {
        let _ = writeln!(out, "state_dir: {}", dir.as_str());
    }
    let _ = writeln!(out, "session_id: {}", summary.session_id.as_u64());
    let _ = writeln!(out, "ticks: {}", summary.ticks.into_inner());
    let _ = writeln!(out, "blocked_polls: {}", summary.blocked_polls.into_inner());
    let _ = writeln!(out, "accepted_events: {}", summary.accepted_events.into_inner());
    let _ = writeln!(out, "rejected_events: {}", summary.rejected_events.into_inner());
    let _ = writeln!(out, "splices_admitted: {}", summary.splices_admitted.into_inner());
    let _ = writeln!(out, "task_count: {}", summary.task_count.into_inner());
    append_scope_rollup_lines(&mut out, summary.scope_rollup.as_slice());
    let _ = write!(out, "final_context: [{}]", summary.final_context.items().join(", "));
    out
}

/// Format either branch of [`PlanExecutionOutput`] according to [`OutputFormat`].
#[must_use]
pub fn format_plan_execution_output(output: &PlanExecutionOutput, format: OutputFormat) -> String {
    match output {
        PlanExecutionOutput::DryRun(dry) => format_plan_dry_run(dry, format),
        PlanExecutionOutput::Executed(summary) => format_plan_run_summary(summary, format),
    }
}

fn jobs_status_json(jobs: &[JobStatusSummary]) -> Vec<Value> {
    jobs.iter()
        .map(|job| {
            json!({
                "job_id": job.job_id.as_u64(),
                "scope": job.scope.as_u64(),
                "transition": *job.transition.as_inner(),
                "capability": *job.capability.as_inner(),
                "phase": job.phase.as_str(),
                "cancel_requested": job.cancel_state.is_requested(),
            })
        })
        .collect()
}

/// Format a read-only [`SessionStatusSummary`] according to [`OutputFormat`].
#[must_use]
pub fn format_session_status(status: &SessionStatusSummary, format: OutputFormat) -> String {
    if format == OutputFormat::Json {
        let value = json!({
            "state_dir": status.state_dir.as_str(),
            "session_id": status.session_id.map(symbiote_kernel::SessionId::as_u64),
            "disposition": status.disposition.as_str(),
            "context_status": status.context_status.as_str(),
            "context_warning": status.context_warning.as_ref().map(crate::status::StatusDiagnostic::as_str),
            "event_log_tail_health": status.event_log_tail_health.as_str(),
            "context_log_tail_health": status.context_log_tail_health.as_str(),
            "accepted_events": status.accepted_events.into_inner(),
            "rejected_events": status.rejected_events.into_inner(),
            "admission_count": status.admission_count.into_inner(),
            "scope_rollup": scope_rollup_json(status.scope_rollup.as_slice()),
            "jobs": jobs_status_json(status.jobs.as_slice()),
            "final_context": status.final_context.as_ref().map(symbiote_context::Context::items),
        });
        return format!("{value:#}");
    }

    let mut out = String::new();
    let _ = writeln!(out, "Symbiote Session Status");
    let _ = writeln!(out, "state_dir: {}", status.state_dir.as_str());
    let session_label =
        status.session_id.map_or_else(|| "none".to_owned(), |id| id.as_u64().to_string());
    let _ = writeln!(out, "session_id: {session_label}");
    let _ = writeln!(out, "disposition: {}", status.disposition.as_str());
    let _ = writeln!(out, "context_status: {}", status.context_status.as_str());
    if let Some(warning) = &status.context_warning {
        let _ = writeln!(out, "context_warning: {}", warning.as_str());
    }
    let _ = writeln!(out, "event_log_tail_health: {}", status.event_log_tail_health.as_str());
    let _ = writeln!(out, "context_log_tail_health: {}", status.context_log_tail_health.as_str());
    let _ = writeln!(out, "accepted_events: {}", status.accepted_events.into_inner());
    let _ = writeln!(out, "rejected_events: {}", status.rejected_events.into_inner());
    let _ = writeln!(out, "admission_count: {}", status.admission_count.into_inner());
    append_scope_rollup_lines(&mut out, status.scope_rollup.as_slice());
    let _ = writeln!(out, "jobs:");
    for job in status.jobs.as_slice() {
        let _ = writeln!(
            out,
            "  - job={} scope={} transition={} capability={} phase={} cancel_requested={}",
            job.job_id.as_u64(),
            job.scope.as_u64(),
            *job.transition.as_inner(),
            *job.capability.as_inner(),
            job.phase.as_str(),
            job.cancel_state.is_requested(),
        );
    }
    if let Some(final_context) = &status.final_context {
        let _ = write!(out, "final_context: [{}]", final_context.items().join(", "));
    } else {
        let _ = write!(out, "final_context: <unavailable>");
    }
    out
}

fn reconciled_jobs_json(entries: &[ReconciledJobEntry]) -> Vec<Value> {
    entries
        .iter()
        .map(|entry| match entry.resolution {
            ReconcileResolution::Retried { replacement_job, evidence_event } => json!({
                "original_job": entry.original_job.as_u64(),
                "resolution": "retried",
                "replacement_job": replacement_job.as_u64(),
                "evidence_event": evidence_event.to_string(),
            }),
            ReconcileResolution::Cancelled { cancelled_event } => json!({
                "original_job": entry.original_job.as_u64(),
                "resolution": "cancelled",
                "cancelled_event": cancelled_event.to_string(),
            }),
        })
        .collect()
}

/// Format a [`ReconcileSummary`] according to [`OutputFormat`].
#[must_use]
pub fn format_reconcile_summary(summary: &ReconcileSummary, format: OutputFormat) -> String {
    if format == OutputFormat::Json {
        let value = json!({
            "state_dir": summary.state_dir.as_str(),
            "session_id": summary.session_id.as_u64(),
            "evidence": summary.evidence.as_str(),
            "reconciled_jobs": reconciled_jobs_json(summary.reconciled_jobs.as_slice()),
            "remaining_in_doubt": summary.remaining_in_doubt.into_inner(),
            "disposition": summary.disposition.as_str(),
        });
        return format!("{value:#}");
    }

    let mut out = String::new();
    let _ = writeln!(out, "Symbiote Session Reconciliation Summary");
    let _ = writeln!(out, "state_dir: {}", summary.state_dir.as_str());
    let _ = writeln!(out, "session_id: {}", summary.session_id.as_u64());
    let _ = writeln!(out, "evidence: {}", summary.evidence.as_str());
    let _ = writeln!(out, "reconciled_jobs:");
    for entry in summary.reconciled_jobs.as_slice() {
        match entry.resolution {
            ReconcileResolution::Retried { replacement_job, evidence_event } => {
                let _ = writeln!(
                    out,
                    "  - original_job={} resolution=retried replacement_job={} evidence_event={}",
                    entry.original_job.as_u64(),
                    replacement_job.as_u64(),
                    evidence_event,
                );
            }
            ReconcileResolution::Cancelled { cancelled_event } => {
                let _ = writeln!(
                    out,
                    "  - original_job={} resolution=cancelled cancelled_event={}",
                    entry.original_job.as_u64(),
                    cancelled_event,
                );
            }
        }
    }
    let _ = writeln!(out, "remaining_in_doubt: {}", summary.remaining_in_doubt.into_inner());
    let _ = write!(out, "disposition: {}", summary.disposition.as_str());
    out
}

#[cfg(test)]
mod tests {
    use serde_json::Value;
    use symbiote_context::Context;
    use symbiote_kernel::{
        ROOT_SCOPE_ID, RevisionId, ScopeDrainState, ScopeInstanceId, ScopeOutputState, ScopeRollup,
    };
    use symbiote_sim::{FaultProfile, SimSeed, run_hierarchical_splice_demo, run_seed_sweep};

    use super::{
        format_demo_report, format_dst_reports, format_provider_schema, format_session_summary,
    };
    use crate::cli::{MaxTicks, OutputFormat, ProviderChoice};
    use crate::session::{EventCount, ScopeRollupList, SessionSummary};

    mod format_demo_report {
        use super::*;

        #[test]
        fn formats_human_readable_and_json_with_all_fields() {
            let report = run_hierarchical_splice_demo(1, FaultProfile::clean());
            assert!(report.is_ok());
            if let Ok(rep) = report {
                let text = format_demo_report(&rep, OutputFormat::Text);
                assert!(text.contains("seed: 1"));
                assert!(text.contains("splices_admitted: 2"));
                assert!(text.contains("splices_rejected: 0"));
                assert!(text.contains("store_faults_recovered: 0"));
                assert!(text.contains("confluence_trials_passed: 12"));
                assert!(text.contains("scope=1 parent=root"));
                assert!(text.contains("scope=2 parent=1"));
                assert!(text.contains("final_context: [goal, plan, remediate"));

                let json_str = format_demo_report(&rep, OutputFormat::Json);
                let parsed = serde_json::from_str::<Value>(&json_str);
                assert!(parsed.is_ok());
                if let Ok(val) = parsed {
                    assert_eq!(val["seed"], 1);
                    assert_eq!(val["splices_admitted"], 2);
                    assert_eq!(val["splices_rejected"], 0);
                    assert_eq!(val["crashes_recovered"], 0);
                    assert_eq!(val["store_faults_recovered"], 0);
                    assert_eq!(val["retries_executed"], 0);
                    assert_eq!(val["confluence_trials_passed"], 12);
                    assert_eq!(val["scope_rollup"].as_array().map(Vec::len), Some(2));
                    assert_eq!(val["final_context"].as_array().map(Vec::len), Some(10));
                }
            }
        }
    }

    mod format_dst_reports {
        use super::*;

        #[test]
        fn formats_aggregated_sweep_summary_in_text_and_json() {
            let sweep = run_seed_sweep(1, 3, FaultProfile::chaos());
            assert!(sweep.is_ok());
            if let Ok(reports) = sweep {
                let text = format_dst_reports(SimSeed::new(1), &reports, OutputFormat::Text);
                assert!(text.contains("start_seed: 1"));
                assert!(text.contains("seeds_executed: 3"));
                assert!(text.contains("oracle_failures: 0"));
                assert!(text.contains("total_splices_admitted: 6"));
                assert!(text.contains("total_splices_rejected:"));
                assert!(text.contains("total_store_faults_recovered:"));

                let json_str = format_dst_reports(SimSeed::new(1), &reports, OutputFormat::Json);
                let parsed = serde_json::from_str::<Value>(&json_str);
                assert!(parsed.is_ok());
                if let Ok(val) = parsed {
                    assert_eq!(val["start_seed"], 1);
                    assert_eq!(val["seeds_executed"], 3);
                    assert_eq!(val["oracle_failures"], 0);
                    assert_eq!(val["total_splices_admitted"], 6);
                    assert!(val["total_splices_rejected"].is_u64());
                    assert!(val["total_store_faults_recovered"].is_u64());
                    assert_eq!(val["reports"].as_array().map(Vec::len), Some(3));
                }
            }
        }
    }

    mod format_session_summary {
        use super::*;

        #[test]
        fn formats_provider_session_summary_in_text_and_json() {
            let final_context =
                Context::try_new(vec!["goal".to_owned(), "plan".to_owned(), "verify".to_owned()]);
            let scope_rollup = ScopeRollupList::try_new(vec![
                ScopeRollup {
                    scope_id: ROOT_SCOPE_ID,
                    parent: None,
                    revision: RevisionId::const_new::<2>(),
                    open_jobs: 0,
                    completed_jobs: 2,
                    output_state: ScopeOutputState::Returned,
                    drain_state: ScopeDrainState::Drained,
                },
                ScopeRollup {
                    scope_id: ScopeInstanceId::const_new::<2>(),
                    parent: Some(ROOT_SCOPE_ID),
                    revision: RevisionId::const_new::<1>(),
                    open_jobs: 0,
                    completed_jobs: 1,
                    output_state: ScopeOutputState::Returned,
                    drain_state: ScopeDrainState::Drained,
                },
            ]);
            assert!(final_context.is_ok());
            assert!(scope_rollup.is_ok());
            if let (Ok(final_context), Ok(scope_rollup)) = (final_context, scope_rollup) {
                let summary = SessionSummary {
                    provider: ProviderChoice::OpenResponses,
                    ticks: MaxTicks::const_new::<9>(),
                    accepted_events: EventCount::const_new::<11>(),
                    rejected_events: EventCount::const_new::<1>(),
                    splices_admitted: EventCount::const_new::<1>(),
                    final_context,
                    scope_rollup,
                };

                let text = format_session_summary(&summary, OutputFormat::Text);
                assert!(text.contains("provider: openresponses"));
                assert!(text.contains("ticks: 9"));
                assert!(text.contains("splices_admitted: 1"));
                assert!(text.contains("scope=1 parent=root"));
                assert!(text.contains("scope=2 parent=1"));
                assert!(text.contains("final_context: [goal, plan, verify]"));

                let json_str = format_session_summary(&summary, OutputFormat::Json);
                let parsed = serde_json::from_str::<Value>(&json_str);
                assert!(parsed.is_ok());
                if let Ok(val) = parsed {
                    assert_eq!(val["provider"], "openresponses");
                    assert_eq!(val["ticks"], 9);
                    assert_eq!(val["accepted_events"], 11);
                    assert_eq!(val["rejected_events"], 1);
                    assert_eq!(val["splices_admitted"], 1);
                    assert_eq!(val["scope_rollup"].as_array().map(Vec::len), Some(2));
                }
            }
        }
    }

    mod format_provider_schema {
        use super::*;

        #[test]
        fn emits_pretty_json_object_schema_with_workflow_definitions() {
            let rendered = format_provider_schema();
            assert!(rendered.contains('\n'));
            let parsed = serde_json::from_str::<Value>(&rendered);
            assert!(parsed.is_ok());
            if let Ok(val) = parsed {
                assert_eq!(val["type"], "object");
                assert!(val["properties"]["outcome"].is_object());
                assert!(val["properties"]["context_delta"].is_object());
                assert!(val["$defs"].is_object());
            }
        }
    }

    mod format_plan_output {
        use core::str::FromStr;

        use symbiote_adapter_cli::{CliExecutionMode, WorkingDir};
        use symbiote_kernel::{CapabilityId, SessionId};
        use symbiote_petri::TransitionId;
        use symbiote_plan::{
            BoundTask, JoinedLeaves, PlanTask, TaskBranch, TaskId, TaskStatus, TaskTitle,
        };
        use symbiote_scheduler::Capacity;

        use super::*;
        use crate::cli::{CliProviderChoice, PlanFilterMode, PlanPath, ResumeMode, StateDirPath};
        use crate::plan_runner::{
            CompiledStepList, CompiledStepSummary, PlanDryRunSummary, PlanExecutionOutput,
            PlanRunSummary, SyntheticStepPresence,
        };

        fn sample_compiled_steps() -> Option<CompiledStepList> {
            let t_id1 = TaskId::from_str("T-1").ok()?;
            let t_id2 = TaskId::from_str("T-2").ok()?;
            let t_title1 = TaskTitle::from_str("Build feature").ok()?;
            let t_title2 = TaskTitle::from_str("Verify feature").ok()?;
            let t_branch = TaskBranch::from_str("dkubb/add/t1").ok()?;
            let wdir = WorkingDir::from_str(".").ok()?;
            let join_leaves = JoinedLeaves::try_new(vec![t_id1.clone(), t_id2.clone()]).ok()?;
            let task1 = BoundTask::try_from_plan_task(
                CapabilityId::const_new::<1001>(),
                &PlanTask::new(t_id1, t_title1, TaskStatus::Pending).with_git_branch(t_branch),
            )
            .ok()?;
            let task2 = BoundTask::try_from_plan_task(
                CapabilityId::const_new::<1002>(),
                &PlanTask::new(t_id2, t_title2, TaskStatus::Pending),
            )
            .ok()?;
            CompiledStepList::try_new(vec![
                CompiledStepSummary::PlanFork { transition_id: TransitionId::const_new::<1>() },
                CompiledStepSummary::Task {
                    transition_id: TransitionId::const_new::<2>(),
                    task: task1,
                    working_dir: wdir.clone(),
                },
                CompiledStepSummary::Task {
                    transition_id: TransitionId::const_new::<3>(),
                    task: task2,
                    working_dir: wdir,
                },
                CompiledStepSummary::PlanJoin {
                    transition_id: TransitionId::const_new::<4>(),
                    leaves: join_leaves,
                },
            ])
            .ok()
        }

        #[test]
        fn formats_dry_run_plan_output_in_text_and_json() {
            let checked = (|| -> Option<()> {
                let plan_path = PlanPath::from_str("plan.yaml").ok()?;
                let steps = sample_compiled_steps()?;

                let dry = PlanExecutionOutput::DryRun(PlanDryRunSummary {
                    plan_path,
                    filter: PlanFilterMode::Runnable,
                    provider: CliProviderChoice::Agy,
                    worker_mode: CliExecutionMode::ReadOnly,
                    capacity: Capacity::const_new::<2>(),
                    task_count: EventCount::const_new::<2>(),
                    transition_count: EventCount::const_new::<4>(),
                    place_count: EventCount::const_new::<6>(),
                    has_plan_fork: SyntheticStepPresence::Present,
                    has_plan_join: SyntheticStepPresence::Present,
                    steps,
                });

                let dry_text = super::super::format_plan_execution_output(&dry, OutputFormat::Text);
                assert!(dry_text.contains("Symbiote Compiled Plan (Dry Run)"));
                assert!(dry_text.contains("worker_mode: read-only"));
                assert!(dry_text.contains("task_count: 2"));
                assert!(dry_text.contains("transition_count: 4"));
                assert!(dry_text.contains("place_count: 6"));
                assert!(dry_text.contains("label=T-1"));
                assert!(dry_text.contains("label=T-2"));
                let dry_json = super::super::format_plan_execution_output(&dry, OutputFormat::Json);
                let dry_val = serde_json::from_str::<Value>(&dry_json).ok()?;
                assert_eq!(dry_val["mode"], "dry-run");
                assert_eq!(dry_val["worker_mode"], "read-only");
                assert_eq!(dry_val["task_count"], 2);
                assert_eq!(dry_val["transition_count"], 4);
                assert_eq!(dry_val["place_count"], 6);
                assert_eq!(dry_val["has_plan_fork"], true);
                assert_eq!(dry_val["has_plan_join"], true);
                assert_eq!(dry_val["steps"].as_array().map(Vec::len), Some(4));
                assert_eq!(
                    (&dry_val["steps"][0]["kind"], dry_val["steps"][0].get("task_id")),
                    (&Value::String("plan_fork".to_owned()), None)
                );
                assert_eq!(
                    (&dry_val["steps"][1]["kind"], &dry_val["steps"][1]["task_id"]),
                    (&Value::String("task".to_owned()), &Value::String("T-1".to_owned()))
                );
                assert_eq!(
                    (&dry_val["steps"][2]["kind"], &dry_val["steps"][2]["task_id"]),
                    (&Value::String("task".to_owned()), &Value::String("T-2".to_owned()))
                );
                assert_eq!(
                    (
                        &dry_val["steps"][3]["kind"],
                        dry_val["steps"][3].get("task_id"),
                        &dry_val["steps"][3]["depends_on"]
                    ),
                    (
                        &Value::String("plan_join".to_owned()),
                        None,
                        &serde_json::json!(["T-1", "T-2"])
                    )
                );
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn formats_executed_plan_output_in_text_and_json() {
            let checked = (|| -> Option<()> {
                let plan_path = PlanPath::from_str("plan.yaml").ok()?;
                let state_dir = StateDirPath::from_str(".symbiote/s1").ok()?;
                let final_context = Context::try_new(vec!["done".to_owned()]).ok()?;
                let scope_rollup = ScopeRollupList::try_new(vec![ScopeRollup {
                    scope_id: ROOT_SCOPE_ID,
                    parent: None,
                    revision: RevisionId::const_new::<1>(),
                    open_jobs: 0,
                    completed_jobs: 1,
                    output_state: ScopeOutputState::Returned,
                    drain_state: ScopeDrainState::Drained,
                }])
                .ok()?;
                let executed = PlanExecutionOutput::Executed(PlanRunSummary {
                    plan_path,
                    provider: CliProviderChoice::Codex,
                    worker_mode: CliExecutionMode::WorkspaceWrite,
                    filter: PlanFilterMode::All,
                    capacity: Capacity::const_new::<4>(),
                    resume: ResumeMode::Resume,
                    state_dir: Some(state_dir),
                    session_id: SessionId::const_new::<1>(),
                    ticks: EventCount::const_new::<6>(),
                    blocked_polls: crate::plan_runner::BlockedPollCount::const_new::<2>(),
                    accepted_events: EventCount::const_new::<7>(),
                    rejected_events: EventCount::const_new::<0>(),
                    splices_admitted: EventCount::const_new::<0>(),
                    task_count: EventCount::const_new::<1>(),
                    final_context,
                    scope_rollup,
                });

                let exec_text =
                    super::super::format_plan_execution_output(&executed, OutputFormat::Text);
                assert!(exec_text.contains("Symbiote Plan Execution Summary"));
                assert!(exec_text.contains("worker_mode: workspace-write"));
                assert!(exec_text.contains("state_dir: .symbiote/s1"));
                let exec_json =
                    super::super::format_plan_execution_output(&executed, OutputFormat::Json);
                let exec_val = serde_json::from_str::<Value>(&exec_json).ok()?;
                assert_eq!(exec_val["mode"], "execute");
                assert_eq!(exec_val["worker_mode"], "workspace-write");
                assert_eq!(exec_val["resume"], "resume");
                assert_eq!(exec_val["blocked_polls"], 2);
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }
    }

    mod format_session_status {
        use core::str::FromStr;

        use symbiote_kernel::{CapabilityId, JobId, JobPhase, SessionId};
        use symbiote_petri::TransitionId;

        use super::*;
        use crate::cli::StateDirPath;
        use crate::status::{
            CancelRequestState, ContextRecoveryStatus, JobStatusList, JobStatusSummary,
            SessionStatusSummary, StatusDiagnostic, StatusDisposition,
        };

        #[test]
        fn formats_completed_and_warning_status_summaries_in_text_and_json() {
            let checked = (|| -> Option<()> {
                let state_dir = StateDirPath::from_str(".symbiote/live").ok()?;
                let jobs = JobStatusList::try_new(vec![JobStatusSummary {
                    job_id: JobId::const_new::<1>(),
                    scope: ROOT_SCOPE_ID,
                    transition: TransitionId::const_new::<1>(),
                    capability: CapabilityId::const_new::<1001>(),
                    phase: JobPhase::Succeeded,
                    cancel_state: CancelRequestState::None,
                }])
                .ok()?;
                let rollup = ScopeRollupList::try_new(vec![ScopeRollup {
                    scope_id: ROOT_SCOPE_ID,
                    parent: None,
                    revision: RevisionId::const_new::<1>(),
                    open_jobs: 0,
                    completed_jobs: 1,
                    output_state: ScopeOutputState::Returned,
                    drain_state: ScopeDrainState::Drained,
                }])
                .ok()?;
                let completed = SessionStatusSummary {
                    state_dir: state_dir.clone(),
                    session_id: Some(SessionId::const_new::<1>()),
                    disposition: StatusDisposition::Completed,
                    context_status: ContextRecoveryStatus::Verified,
                    context_warning: None,
                    event_log_tail_health: symbiote_runtime::LogTailHealth::Clean,
                    context_log_tail_health: crate::status::ContextLogTailHealth::Clean,
                    accepted_events: EventCount::const_new::<5>(),
                    rejected_events: EventCount::const_new::<0>(),
                    admission_count: EventCount::const_new::<0>(),
                    scope_rollup: rollup.clone(),
                    jobs: jobs.clone(),
                    final_context: Context::try_new(vec!["done".to_owned()]).ok(),
                };
                let text = super::super::format_session_status(&completed, OutputFormat::Text);
                assert!(text.contains("disposition: completed"));
                assert!(text.contains("event_log_tail_health: clean"));
                assert!(text.contains("context_log_tail_health: clean"));
                assert!(
                    text.contains("job=1 scope=1 transition=1 capability=1001 phase=succeeded")
                );
                assert!(text.contains("final_context: [done]"));

                let json_str = super::super::format_session_status(&completed, OutputFormat::Json);
                let val = serde_json::from_str::<Value>(&json_str).ok()?;
                assert_eq!(val["disposition"], "completed");
                assert_eq!(val["event_log_tail_health"], "clean");
                assert_eq!(val["context_log_tail_health"], "clean");
                assert_eq!(val["jobs"][0]["cancel_requested"], false);
                assert_eq!(val["final_context"], serde_json::json!(["done"]));

                let degraded = SessionStatusSummary {
                    state_dir,
                    session_id: None,
                    disposition: StatusDisposition::InDoubt,
                    context_status: ContextRecoveryStatus::Unavailable,
                    context_warning: StatusDiagnostic::from_str("missing context 1").ok(),
                    event_log_tail_health: symbiote_runtime::LogTailHealth::TornTrailingLine,
                    context_log_tail_health: crate::status::ContextLogTailHealth::Unknown,
                    accepted_events: EventCount::const_new::<0>(),
                    rejected_events: EventCount::const_new::<0>(),
                    admission_count: EventCount::const_new::<0>(),
                    scope_rollup: rollup,
                    jobs,
                    final_context: None,
                };
                let deg_text = super::super::format_session_status(&degraded, OutputFormat::Text);
                assert!(deg_text.contains("session_id: none"));
                assert!(deg_text.contains("disposition: in_doubt"));
                assert!(deg_text.contains("event_log_tail_health: torn_trailing_line"));
                assert!(deg_text.contains("context_log_tail_health: unknown"));
                assert!(deg_text.contains("context_warning: missing context 1"));
                assert!(deg_text.contains("final_context: <unavailable>"));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }
    }
}

#[cfg(test)]
mod proptests {
    use proptest::prelude::*;
    use serde_json::Value;
    use symbiote_context::Context;
    use symbiote_kernel::{
        ROOT_SCOPE_ID, RevisionId, ScopeDrainState, ScopeOutputState, ScopeRollup,
    };

    use super::format_session_summary;
    use crate::cli::{MaxTicks, OutputFormat, ProviderChoice};
    use crate::session::{EventCount, ScopeRollupList, SessionSummary};

    mod format_session_summary {
        use super::*;

        proptest! {
            #[test]
            fn json_output_always_parses_and_preserves_counts_and_context(
                provider_idx in 0usize..3,
                ticks in 1usize..500,
                accepted in 1usize..500,
                rejected in 0usize..50,
                splices in 0usize..10,
                items in prop::collection::vec("[a-zA-Z0-9_-]{1,12}", 1..=6),
            ) {
                let provider = ProviderChoice::members()[provider_idx];
                if let (
                    Ok(ticks_dom),
                    Ok(accepted_dom),
                    Ok(rejected_dom),
                    Ok(splices_dom),
                    Ok(final_context),
                    Ok(scope_rollup),
                ) = (
                    MaxTicks::try_new(ticks),
                    EventCount::try_new(accepted),
                    EventCount::try_new(rejected),
                    EventCount::try_new(splices),
                    Context::try_new(items.clone()),
                    ScopeRollupList::try_new(vec![ScopeRollup {
                        scope_id: ROOT_SCOPE_ID,
                        parent: None,
                        revision: RevisionId::const_new::<1>(),
                        open_jobs: 0,
                        completed_jobs: 2,
                        output_state: ScopeOutputState::Returned,
                        drain_state: ScopeDrainState::Drained,
                    }]),
                ) {
                    let summary = SessionSummary {
                        provider,
                        ticks: ticks_dom,
                        accepted_events: accepted_dom,
                        rejected_events: rejected_dom,
                        splices_admitted: splices_dom,
                        final_context,
                        scope_rollup,
                    };
                    let json_str = format_session_summary(&summary, OutputFormat::Json);
                    let parsed = serde_json::from_str::<Value>(&json_str);
                    prop_assert!(parsed.is_ok());
                    if let Ok(val) = parsed {
                        prop_assert_eq!(val["provider"].as_str(), Some(provider.as_str()));
                        prop_assert_eq!(val["ticks"].as_u64(), Some(ticks as u64));
                        prop_assert_eq!(val["accepted_events"].as_u64(), Some(accepted as u64));
                        prop_assert_eq!(val["rejected_events"].as_u64(), Some(rejected as u64));
                        prop_assert_eq!(val["splices_admitted"].as_u64(), Some(splices as u64));
                        let parsed_items: Vec<String> = val["final_context"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter_map(|v| v.as_str().map(ToOwned::to_owned))
                            .collect();
                        prop_assert_eq!(parsed_items, items);
                    }
                }
            }
        }
    }
}
