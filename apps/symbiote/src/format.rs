//! Human-readable and JSON formatters for `demo`, `dst`, `schema`, `run`, `run-plan`, `status`, `reconcile`, `watch`, `review`, and `babl-f` outputs.

use core::fmt::Write as _;
use core::num::NonZeroU8;

use serde_json::{Map, Value, json};
use symbiote_adapter_cli::provider_response_json_schema;
use symbiote_babl::ClaimStatus;
use symbiote_kernel::ScopeRollup;
#[cfg(feature = "sim")]
use symbiote_sim::{SimReport, SimSeed};

use symbiote_babl_runner::{
    BablFBacktestOutput, BablFDecideOutput, BablFOutput, BablFProposeOutput, BablFReportOutput,
    BablFSubcommand, OutputFormat, ReviewSummary, WatchLogFormatVersion, WatchPassRecord,
    WatchReport,
};

use crate::plan_runner::{
    CompiledStepSummary, PlanDryRunSummary, PlanExecutionOutput, PlanRunSummary,
};
use crate::provenance::{GitCommitOid, ReconcileRationaleProvenance, WorktreeCommitProvenance};
use crate::reconcile::{ReconcileResolution, ReconcileSummary, ReconciledJobEntry};
use crate::session::{AppError, SessionSummary};
use crate::status::{JobProducerProvenance, JobStatusSummary, SessionStatusSummary};

/// Bounded machine-readable CLI output format version discriminator (`1..=1`).
///
/// Emitted as `"format_version": 1` on structured CLI JSON outputs and
/// `run-plan` NDJSON progress lines so external scripts and orchestrators
/// have a stable, explicitly versioned machine-readable contract.
///
/// Backed by [`NonZeroU8`] so `0` is unrepresentable in layout and
/// `Option<CliOutputFormatVersion>` carries zero size overhead.
#[verin::domain(1..=1)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CliOutputFormatVersion(NonZeroU8);

const _: () =
    assert!(core::mem::size_of::<Option<CliOutputFormatVersion>>() == core::mem::size_of::<u8>());

impl CliOutputFormatVersion {
    /// Current machine-readable CLI output format version (`1`).
    pub const CURRENT: Self = Self::const_new::<1>();
}

verin::verus! {
    impl CliOutputFormatVersion {
        /// Return the underlying positive format version number (`1`).
        #[inline]
        #[must_use]
        pub const fn as_u8(self) -> (out: u8)
            ensures
                out == self@,
                out == 1,
        {
            self.as_inner().get()
        }
    }
}

impl Default for CliOutputFormatVersion {
    #[inline]
    fn default() -> Self {
        Self::CURRENT
    }
}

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

#[cfg(feature = "sim")]
fn demo_report_json_value(report: &SimReport) -> Map<String, Value> {
    Map::from_iter([
        ("seed".to_owned(), Value::from(report.seed.as_u64())),
        ("ticks".to_owned(), Value::from(report.ticks)),
        ("accepted_events".to_owned(), Value::from(report.accepted_events)),
        ("rejected_events".to_owned(), Value::from(report.rejected_events)),
        ("splices_admitted".to_owned(), Value::from(report.splices_admitted)),
        ("splices_rejected".to_owned(), Value::from(report.splices_rejected)),
        ("retries_executed".to_owned(), Value::from(report.retries_executed)),
        ("crashes_recovered".to_owned(), Value::from(report.crashes_recovered)),
        ("store_faults_recovered".to_owned(), Value::from(report.store_faults_recovered)),
        ("cancel_races_tested".to_owned(), Value::from(report.cancel_races_tested)),
        ("confluence_trials_passed".to_owned(), Value::from(report.confluence_trials_passed)),
        ("scope_rollup".to_owned(), Value::Array(scope_rollup_json(&report.scope_rollup))),
        ("final_context".to_owned(), json!(report.final_context_items)),
    ])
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
#[cfg(feature = "sim")]
#[must_use]
pub fn format_demo_report(report: &SimReport, format: OutputFormat) -> String {
    if format == OutputFormat::Json {
        let mut obj = demo_report_json_value(report);
        drop(obj.insert(
            "format_version".to_owned(),
            Value::from(CliOutputFormatVersion::CURRENT.as_u8()),
        ));
        return format!("{:#}", Value::Object(obj));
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
#[cfg(feature = "sim")]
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
        let per_seed: Vec<Value> =
            reports.iter().map(|report| Value::Object(demo_report_json_value(report))).collect();
        let value = json!({
            "format_version": CliOutputFormatVersion::CURRENT.as_u8(),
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
            "format_version": CliOutputFormatVersion::CURRENT.as_u8(),
            "provider": summary.provider.as_str(),
            "ticks": summary.ticks.as_usize(),
            "accepted_events": summary.accepted_events.as_usize(),
            "rejected_events": summary.rejected_events.as_usize(),
            "splices_admitted": summary.splices_admitted.as_usize(),
            "scope_rollup": scope_rollup_json(summary.scope_rollup.as_slice()),
            "final_context": summary.final_context.items(),
        });
        return format!("{value:#}");
    }

    let mut out = String::new();
    let _ = writeln!(out, "Symbiote Session Summary");
    let _ = writeln!(out, "provider: {}", summary.provider.as_str());
    let _ = writeln!(out, "ticks: {}", summary.ticks.as_usize());
    let _ = writeln!(out, "accepted_events: {}", summary.accepted_events.as_usize());
    let _ = writeln!(out, "rejected_events: {}", summary.rejected_events.as_usize());
    let _ = writeln!(out, "splices_admitted: {}", summary.splices_admitted.as_usize());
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
                let mut obj = Map::from_iter([
                    ("capability_id".to_owned(), Value::from(task.capability_id().as_u16())),
                    ("transition_id".to_owned(), Value::from(transition_id.as_u16())),
                    ("kind".to_owned(), Value::from(symbiote_plan::PlanStepKind::Task.as_str())),
                    ("task_id".to_owned(), Value::from(task.task_id().as_str())),
                    ("title".to_owned(), Value::from(task.title().as_str())),
                    ("status".to_owned(), Value::from(task.status().as_str())),
                    ("depends_on".to_owned(), json!(deps)),
                    (
                        "git_branch".to_owned(),
                        json!(task.git_branch().map(symbiote_plan::TaskBranch::as_str)),
                    ),
                    ("working_dir".to_owned(), Value::from(working_dir.as_str())),
                ]);
                if let Some(attempt) = task.attempt() {
                    drop(obj.insert(
                        "try_number".to_owned(),
                        Value::from(attempt.try_number().as_u8()),
                    ));
                    drop(
                        obj.insert(
                            "max_tries".to_owned(),
                            Value::from(attempt.max_tries().as_u8()),
                        ),
                    );
                }
                Value::Object(obj)
            }
            CompiledStepSummary::GateTrial {
                transition_id, task_id, working_dir, command, ..
            } => json!({
                "capability_id": s.capability_id().as_u16(),
                "transition_id": transition_id.as_u16(),
                "kind": s.kind().as_str(),
                "task_id": task_id.as_str(),
                "working_dir": working_dir.as_str(),
                "command": command,
            }),
            CompiledStepSummary::Gate { transition_id, gate, working_dir } => json!({
                "capability_id": *gate.capability_id().as_inner(),
                "transition_id": *transition_id.as_inner(),
                "kind": symbiote_plan::PlanStepKind::Gate.as_str(),
                "task_id": gate.task_id().as_str(),
                "try_number": gate.attempt().try_number().as_u8(),
                "max_tries": gate.attempt().max_tries().as_u8(),
                "working_dir": working_dir.as_str(),
            }),
            CompiledStepSummary::GatePass { transition_id, gate_pass } => json!({
                "capability_id": *gate_pass.capability_id().as_inner(),
                "transition_id": *transition_id.as_inner(),
                "kind": symbiote_plan::PlanStepKind::GatePass.as_str(),
                "task_id": gate_pass.task_id().as_str(),
                "try_number": gate_pass.attempt().try_number().as_u8(),
                "max_tries": gate_pass.attempt().max_tries().as_u8(),
            }),
        })
        .collect()
}

/// Format a `run-plan --dry-run` [`PlanDryRunSummary`] according to [`OutputFormat`].
#[must_use]
pub fn format_plan_dry_run(summary: &PlanDryRunSummary, format: OutputFormat) -> String {
    if format == OutputFormat::Json {
        let value = json!({
            "format_version": CliOutputFormatVersion::CURRENT.as_u8(),
            "mode": "dry-run",
            "plan_path": summary.plan_path.as_str(),
            "filter": summary.filter.as_str(),
            "provider": summary.provider.as_str(),
            "worker_mode": summary.worker_mode.as_str(),
            "capacity": summary.capacity.into_inner(),
            "task_soft_limit": summary.task_timeout.soft_limit().to_string(),
            "task_timeout": summary.task_timeout.to_string(),
            "task_count": summary.task_count.as_usize(),
            "transition_count": summary.transition_count.as_usize(),
            "place_count": summary.place_count.as_usize(),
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
    let _ = writeln!(out, "task_soft_limit: {}", summary.task_timeout.soft_limit());
    let _ = writeln!(out, "task_timeout: {}", summary.task_timeout);
    let _ = writeln!(out, "task_count: {}", summary.task_count.as_usize());
    let _ = writeln!(out, "transition_count: {}", summary.transition_count.as_usize());
    let _ = writeln!(out, "place_count: {}", summary.place_count.as_usize());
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
            "format_version": CliOutputFormatVersion::CURRENT.as_u8(),
            "mode": "execute",
            "plan_path": summary.plan_path.as_str(),
            "provider": summary.provider.as_str(),
            "worker_mode": summary.worker_mode.as_str(),
            "filter": summary.filter.as_str(),
            "capacity": summary.capacity.into_inner(),
            "resume": summary.resume.as_str(),
            "state_dir": summary.state_dir.as_ref().map(crate::cli::StateDirPath::as_str),
            "session_id": summary.session_id.as_u64(),
            "ticks": summary.ticks.as_usize(),
            "blocked_polls": summary.blocked_polls.as_u64(),
            "accepted_events": summary.accepted_events.as_usize(),
            "rejected_events": summary.rejected_events.as_usize(),
            "splices_admitted": summary.splices_admitted.as_usize(),
            "task_count": summary.task_count.as_usize(),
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
    let _ = writeln!(out, "ticks: {}", summary.ticks.as_usize());
    let _ = writeln!(out, "blocked_polls: {}", summary.blocked_polls.as_u64());
    let _ = writeln!(out, "accepted_events: {}", summary.accepted_events.as_usize());
    let _ = writeln!(out, "rejected_events: {}", summary.rejected_events.as_usize());
    let _ = writeln!(out, "splices_admitted: {}", summary.splices_admitted.as_usize());
    let _ = writeln!(out, "task_count: {}", summary.task_count.as_usize());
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

fn job_producer_json(producer: &JobProducerProvenance) -> (Option<&str>, Value) {
    match producer {
        JobProducerProvenance::Unrecorded => (None, Value::Null),
        JobProducerProvenance::Resolved { descriptor_id, descriptor } => {
            let pattern = descriptor.pattern().map(|pat| {
                json!({
                    "id": pat.id().as_str(),
                    "version": *pat.version().as_inner(),
                })
            });
            (
                Some(descriptor_id.as_str()),
                json!({
                    "status": "available",
                    "provider": descriptor.provider().as_str(),
                    "model": descriptor.model().map(symbiote_atlas::ModelName::as_str),
                    "instruction_digest": descriptor
                        .instruction_digest()
                        .map(symbiote_kernel::ArtifactDigest::as_str),
                    "prompt_digest": descriptor
                        .prompt_digest()
                        .map(symbiote_kernel::ArtifactDigest::as_str),
                    "pattern": pattern,
                }),
            )
        }
        JobProducerProvenance::Unavailable { descriptor_id, status, diagnostic } => (
            Some(descriptor_id.as_str()),
            json!({
                "status": status.as_str(),
                "diagnostic": diagnostic.as_ref().map(crate::status::StatusDiagnostic::as_str),
            }),
        ),
    }
}

fn worktree_commits_json(provenance: &WorktreeCommitProvenance) -> Option<Value> {
    match provenance {
        WorktreeCommitProvenance::Unrecorded => None,
        WorktreeCommitProvenance::Resolved { artifact_digest, span } => Some(json!({
            "status": "available",
            "artifact_digest": artifact_digest.as_str(),
            "start_commit": span.start_commit.as_str(),
            "end_commit": span.end_commit.as_ref().map(GitCommitOid::as_str),
            "change": span.change().as_str(),
        })),
        WorktreeCommitProvenance::Unavailable { artifact_digest, status, diagnostic } => {
            Some(json!({
                "status": status.as_str(),
                "artifact_digest": artifact_digest.as_str(),
                "diagnostic": diagnostic.as_ref().map(crate::status::StatusDiagnostic::as_str),
            }))
        }
    }
}

fn reconciliations_json(entries: &[ReconcileRationaleProvenance]) -> Option<Value> {
    if entries.is_empty() {
        return None;
    }
    let items: Vec<Value> = entries
        .iter()
        .map(|entry| match entry {
            ReconcileRationaleProvenance::Resolved { witness_id, artifact_digest, rationale } => {
                json!({
                    "status": "available",
                    "witness_id": witness_id.map(symbiote_kernel::RetryWitnessId::as_u64),
                    "artifact_digest": artifact_digest.as_str(),
                    "rationale": rationale.as_str(),
                })
            }
            ReconcileRationaleProvenance::Unavailable {
                witness_id,
                artifact_digest,
                status,
                diagnostic,
            } => json!({
                "status": status.as_str(),
                "witness_id": witness_id.map(symbiote_kernel::RetryWitnessId::as_u64),
                "artifact_digest": artifact_digest.as_str(),
                "diagnostic": diagnostic.as_ref().map(crate::status::StatusDiagnostic::as_str),
            }),
        })
        .collect();
    Some(Value::Array(items))
}

fn jobs_status_json(jobs: &[JobStatusSummary]) -> Vec<Value> {
    jobs.iter()
        .map(|job| {
            let (producer_descriptor_id, producer) = job_producer_json(&job.producer);
            let mut obj = Map::from_iter([
                ("job_id".to_owned(), Value::from(job.job_id.as_u64())),
                ("scope".to_owned(), Value::from(job.scope.as_u64())),
                ("transition".to_owned(), Value::from(job.transition.as_u16())),
                ("capability".to_owned(), Value::from(job.capability.as_u16())),
                ("phase".to_owned(), Value::from(job.phase.as_str())),
                ("cancel_requested".to_owned(), Value::from(job.cancel_state.is_requested())),
                ("producer_descriptor_id".to_owned(), json!(producer_descriptor_id)),
                ("producer".to_owned(), producer),
            ]);
            if let Some(worktree) = worktree_commits_json(&job.worktree_commits) {
                drop(obj.insert("worktree_commits".to_owned(), worktree));
            }
            if let Some(reconciliations) = reconciliations_json(job.reconciliations.as_slice()) {
                drop(obj.insert("reconciliations".to_owned(), reconciliations));
            }
            Value::Object(obj)
        })
        .collect()
}

fn append_job_status_lines(out: &mut String, job: &JobStatusSummary) {
    let _ = write!(
        out,
        "  - job={} scope={} transition={} capability={} phase={} cancel_requested={}",
        job.job_id.as_u64(),
        job.scope.as_u64(),
        *job.transition.as_inner(),
        *job.capability.as_inner(),
        job.phase.as_str(),
        job.cancel_state.is_requested(),
    );
    match &job.producer {
        JobProducerProvenance::Unrecorded => {}
        JobProducerProvenance::Resolved { descriptor_id, descriptor } => {
            let _ = write!(out, " producer={}", descriptor.provider().as_str());
            if let Some(model) = descriptor.model() {
                let _ = write!(out, "/{}", model.as_str());
            }
            if let Some(instruction_digest) = descriptor.instruction_digest() {
                let _ = write!(out, " instruction_digest={}", instruction_digest.as_str());
            }
            if let Some(prompt_digest) = descriptor.prompt_digest() {
                let _ = write!(out, " prompt_digest={}", prompt_digest.as_str());
            }
            if let Some(pattern) = descriptor.pattern() {
                let _ = write!(
                    out,
                    " pattern={}@{}",
                    pattern.id().as_str(),
                    pattern.version().as_inner()
                );
            }
            let _ = write!(out, " producer_digest={}", descriptor_id.as_str());
        }
        JobProducerProvenance::Unavailable { descriptor_id, status, .. } => {
            let _ = write!(
                out,
                " producer_status={} producer_digest={}",
                status.as_str(),
                descriptor_id.as_str()
            );
        }
    }
    match &job.worktree_commits {
        WorktreeCommitProvenance::Unrecorded => {}
        WorktreeCommitProvenance::Resolved { artifact_digest, span } => {
            let _ = write!(out, " worktree_start_commit={}", span.start_commit.as_str());
            if let Some(end_commit) = &span.end_commit {
                let _ = write!(out, " worktree_end_commit={}", end_commit.as_str());
            }
            let _ = write!(
                out,
                " worktree_change={} worktree_digest={}",
                span.change().as_str(),
                artifact_digest.as_str()
            );
        }
        WorktreeCommitProvenance::Unavailable { artifact_digest, status, .. } => {
            let _ = write!(
                out,
                " worktree_commits_status={} worktree_digest={}",
                status.as_str(),
                artifact_digest.as_str()
            );
        }
    }
    let _ = writeln!(out);
    for rec in job.reconciliations.as_slice() {
        match rec {
            ReconcileRationaleProvenance::Resolved { witness_id, artifact_digest, rationale } => {
                let witness =
                    witness_id.map_or_else(|| "none".to_owned(), |id| id.as_u64().to_string());
                let _ = writeln!(
                    out,
                    "    * reconcile witness={witness} digest={} rationale={}",
                    artifact_digest.as_str(),
                    rationale.as_str()
                );
            }
            ReconcileRationaleProvenance::Unavailable {
                witness_id,
                artifact_digest,
                status,
                ..
            } => {
                let witness =
                    witness_id.map_or_else(|| "none".to_owned(), |id| id.as_u64().to_string());
                let _ = writeln!(
                    out,
                    "    * reconcile witness={witness} status={} digest={}",
                    status.as_str(),
                    artifact_digest.as_str()
                );
            }
        }
    }
}

fn sessions_status_json(sessions: &[symbiote_kernel::SessionRecord]) -> Vec<Value> {
    sessions
        .iter()
        .map(|rec| {
            json!({
                "session_id": rec.session_id.as_u64(),
                "status": rec.status.as_str(),
                "initial_context_id": rec.initial_context_id.as_u64(),
                "head": rec.head.as_u64(),
                "steering_state": rec.steering_state.as_str(),
                "late_notification_count": rec.late_notification_count.as_usize(),
            })
        })
        .collect()
}

fn format_session_status_json(status: &SessionStatusSummary) -> String {
    let mut obj = Map::from_iter([
        ("format_version".to_owned(), Value::from(CliOutputFormatVersion::CURRENT.as_u8())),
        ("state_dir".to_owned(), Value::from(status.state_dir.as_str())),
        ("session_id".to_owned(), json!(status.session_id.map(symbiote_kernel::SessionId::as_u64))),
        ("disposition".to_owned(), Value::from(status.disposition.as_str())),
        ("context_status".to_owned(), Value::from(status.context_status.as_str())),
        (
            "context_warning".to_owned(),
            json!(status.context_warning.as_ref().map(crate::status::StatusDiagnostic::as_str)),
        ),
        ("event_log_tail_health".to_owned(), Value::from(status.event_log_tail_health.as_str())),
        (
            "context_log_tail_health".to_owned(),
            Value::from(status.context_log_tail_health.as_str()),
        ),
        (
            "provenance_log_tail_health".to_owned(),
            Value::from(status.provenance_log_tail_health.as_str()),
        ),
        ("accepted_events".to_owned(), Value::from(status.accepted_events.as_usize())),
        ("rejected_events".to_owned(), Value::from(status.rejected_events.as_usize())),
        ("admission_count".to_owned(), Value::from(status.admission_count.as_usize())),
        (
            "scope_rollup".to_owned(),
            Value::Array(scope_rollup_json(status.scope_rollup.as_slice())),
        ),
        ("jobs".to_owned(), Value::Array(jobs_status_json(status.jobs.as_slice()))),
        (
            "final_context".to_owned(),
            json!(status.final_context.as_ref().map(symbiote_context::Context::items)),
        ),
    ]);
    if status.event_log_digest_status.is_legacy_unchecked() {
        drop(obj.insert(
            "event_log_digest_status".to_owned(),
            Value::from(status.event_log_digest_status.as_str()),
        ));
    }
    if status.context_log_digest_status.is_legacy_unchecked() {
        drop(obj.insert(
            "context_log_digest_status".to_owned(),
            Value::from(status.context_log_digest_status.as_str()),
        ));
    }
    if status.sessions.len() > 1 {
        drop(obj.insert(
            "sessions".to_owned(),
            Value::Array(sessions_status_json(status.sessions.as_slice())),
        ));
    }
    let value = Value::Object(obj);
    format!("{value:#}")
}

/// Format a read-only [`SessionStatusSummary`] according to [`OutputFormat`].
#[must_use]
pub fn format_session_status(status: &SessionStatusSummary, format: OutputFormat) -> String {
    if format == OutputFormat::Json {
        return format_session_status_json(status);
    }

    let mut out = String::new();
    let _ = writeln!(out, "Symbiote Session Status");
    let _ = writeln!(out, "state_dir: {}", status.state_dir.as_str());
    let session_label =
        status.session_id.map_or_else(|| "none".to_owned(), |id| id.as_u64().to_string());
    let _ = writeln!(out, "session_id: {session_label}");
    if status.sessions.len() > 1 {
        let _ = writeln!(out, "sessions:");
        for rec in status.sessions.as_slice() {
            let _ = writeln!(
                out,
                "  - session={} status={} initial_context={} head={} steering={} late_notifications={}",
                rec.session_id.as_u64(),
                rec.status.as_str(),
                rec.initial_context_id.as_u64(),
                rec.head.as_u64(),
                rec.steering_state.as_str(),
                rec.late_notification_count.as_usize(),
            );
        }
    }
    let _ = writeln!(out, "disposition: {}", status.disposition.as_str());
    let _ = writeln!(out, "context_status: {}", status.context_status.as_str());
    if let Some(warning) = &status.context_warning {
        let _ = writeln!(out, "context_warning: {}", warning.as_str());
    }
    let _ = writeln!(out, "event_log_tail_health: {}", status.event_log_tail_health.as_str());
    if status.event_log_digest_status.is_legacy_unchecked() {
        let _ = writeln!(
            out,
            "event_log_digest_status: {} (legacy lines are not digest-checked)",
            status.event_log_digest_status.as_str()
        );
    }
    let _ = writeln!(out, "context_log_tail_health: {}", status.context_log_tail_health.as_str());
    if status.context_log_digest_status.is_legacy_unchecked() {
        let _ = writeln!(
            out,
            "context_log_digest_status: {} (legacy lines are not digest-checked)",
            status.context_log_digest_status.as_str()
        );
    }
    let _ =
        writeln!(out, "provenance_log_tail_health: {}", status.provenance_log_tail_health.as_str());
    let _ = writeln!(out, "accepted_events: {}", status.accepted_events.as_usize());
    let _ = writeln!(out, "rejected_events: {}", status.rejected_events.as_usize());
    let _ = writeln!(out, "admission_count: {}", status.admission_count.as_usize());
    append_scope_rollup_lines(&mut out, status.scope_rollup.as_slice());
    let _ = writeln!(out, "jobs:");
    for job in status.jobs.as_slice() {
        append_job_status_lines(&mut out, job);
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
            "format_version": CliOutputFormatVersion::CURRENT.as_u8(),
            "state_dir": summary.state_dir.as_str(),
            "session_id": summary.session_id.as_u64(),
            "evidence": summary.evidence.as_str(),
            "reconciled_jobs": reconciled_jobs_json(summary.reconciled_jobs.as_slice()),
            "remaining_in_doubt": summary.remaining_in_doubt.as_usize(),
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
    let _ = writeln!(out, "remaining_in_doubt: {}", summary.remaining_in_doubt.as_usize());
    let _ = write!(out, "disposition: {}", summary.disposition.as_str());
    out
}

fn watch_passes_json(passes: &[WatchPassRecord]) -> Vec<Value> {
    passes
        .iter()
        .map(|rec| {
            let mut obj = Map::from_iter([
                ("commit_oid".to_owned(), Value::from(rec.commit_oid.as_str())),
                ("pass".to_owned(), Value::from(rec.pass.as_str())),
                ("outcome".to_owned(), Value::from(rec.outcome.as_str())),
                ("elapsed_ms".to_owned(), Value::from(rec.elapsed_ms)),
                ("event_id".to_owned(), json!(rec.event_id.map(|id| id.to_string()))),
            ]);
            if let Some(window) = rec.seed_window {
                drop(obj.insert(
                    "seed_window".to_owned(),
                    json!({
                        "start_seed": window.start_seed(),
                        "seed_count": window.seed_count().as_u32(),
                        "next_seed": window.next_seed(),
                    }),
                ));
            }
            Value::Object(obj)
        })
        .collect()
}

/// Format a [`WatchReport`] according to [`OutputFormat`].
#[must_use]
pub fn format_watch_report(report: &WatchReport, format: OutputFormat) -> String {
    if format == OutputFormat::Json {
        let mut obj = Map::from_iter([
            ("format_version".to_owned(), Value::from(WatchLogFormatVersion::CURRENT.as_u8())),
            ("git_ref".to_owned(), Value::from(report.git_ref.as_str())),
            ("repo_path".to_owned(), Value::from(report.repo_path.as_str())),
            ("scratch_dir".to_owned(), Value::from(report.scratch_dir.as_str())),
            ("signal_log_path".to_owned(), Value::from(report.signal_log_path.as_str())),
            ("stop_reason".to_owned(), Value::from(report.stop_reason.as_str())),
            ("cycles_executed".to_owned(), Value::from(report.cycles_executed)),
            ("commits_evaluated".to_owned(), Value::from(report.commits_evaluated)),
            ("preemptions".to_owned(), Value::from(report.preemptions)),
            ("signals_emitted".to_owned(), Value::from(report.signals_emitted)),
            ("cleaned_worktrees".to_owned(), Value::from(report.cleaned_worktrees)),
            (
                "last_completed_commit".to_owned(),
                json!(report.last_completed_commit.as_ref().map(symbiote_babl::GitOid::as_str)),
            ),
            ("passes".to_owned(), Value::Array(watch_passes_json(&report.passes))),
        ]);
        if let Some(exp) = &report.exploration {
            drop(obj.insert(
                "exploration".to_owned(),
                json!({
                    "mode": exp.mode.as_str(),
                    "seed_windows_executed": exp.seed_windows_executed,
                    "coverage_plateaus_detected": exp.coverage_plateaus_detected,
                    "surviving_mutants_detected": exp.surviving_mutants_detected,
                }),
            ));
        }
        let value = Value::Object(obj);
        return format!("{value:#}");
    }

    let mut out = String::new();
    let _ = writeln!(out, "Symbiote Watch Report");
    let _ = writeln!(out, "git_ref: {}", report.git_ref.as_str());
    let _ = writeln!(out, "repo_path: {}", report.repo_path.as_str());
    let _ = writeln!(out, "scratch_dir: {}", report.scratch_dir.as_str());
    let _ = writeln!(out, "signal_log_path: {}", report.signal_log_path.as_str());
    let _ = writeln!(out, "stop_reason: {}", report.stop_reason.as_str());
    let _ = writeln!(out, "cycles_executed: {}", report.cycles_executed);
    let _ = writeln!(out, "commits_evaluated: {}", report.commits_evaluated);
    let _ = writeln!(out, "preemptions: {}", report.preemptions);
    let _ = writeln!(out, "signals_emitted: {}", report.signals_emitted);
    let _ = writeln!(out, "cleaned_worktrees: {}", report.cleaned_worktrees);
    let last_commit =
        report.last_completed_commit.as_ref().map_or("none", symbiote_babl::GitOid::as_str);
    let _ = writeln!(out, "last_completed_commit: {last_commit}");
    if let Some(exp) = &report.exploration {
        let _ = writeln!(
            out,
            "exploration: mode={} seed_windows={} coverage_plateaus={} surviving_mutants={}",
            exp.mode.as_str(),
            exp.seed_windows_executed,
            exp.coverage_plateaus_detected,
            exp.surviving_mutants_detected,
        );
    }
    let _ = write!(out, "passes: {}", report.passes.len());
    for rec in &report.passes {
        let event_label = rec.event_id.map_or_else(|| "none".to_owned(), |id| id.to_string());
        let _ = write!(
            out,
            "\n  - commit={} pass={} outcome={} elapsed_ms={} event_id={event_label}",
            rec.commit_oid.as_str(),
            rec.pass.as_str(),
            rec.outcome.as_str(),
            rec.elapsed_ms,
        );
        if let Some(window) = rec.seed_window {
            let _ = write!(out, " seed_window={}..{}", window.start_seed(), window.next_seed());
        }
    }
    out
}

/// Format a read-only cross-review [`ReviewSummary`] according to [`OutputFormat`].
#[must_use]
pub fn format_review_summary(summary: &ReviewSummary, format: OutputFormat) -> String {
    let observed = summary.count_by_status(ClaimStatus::Observed);
    let inferred = summary.count_by_status(ClaimStatus::Inferred);
    let contested = summary.count_by_status(ClaimStatus::Contested);
    let skipped: Vec<&str> = summary.skipped_strata.iter().map(|s| s.as_str()).collect();
    let crates: Vec<&str> =
        summary.affected_crates.as_slice().iter().map(symbiote_babl::CrateName::as_str).collect();

    if format == OutputFormat::Json {
        let value = json!({
            "format_version": CliOutputFormatVersion::CURRENT.as_u8(),
            "mode": summary.mode.as_str(),
            "isolation": summary.isolation.as_str(),
            "pack_id": summary.pack_id.as_str(),
            "pack_version": summary.pack_version.as_str(),
            "pack_schema_version": summary.pack_schema_version.as_u8(),
            "rev_range": summary.rev_range.to_string(),
            "base_commit_oid": summary.base_commit_oid.as_str(),
            "head_commit_oid": summary.head_commit_oid.as_str(),
            "stratum": summary.stratum.as_str(),
            "loaded_rubrics": summary.loaded_rubrics,
            "skipped_strata": skipped,
            "hard_constraint_count": summary.hard_constraint_count,
            "active_detector_count": summary.active_detector_count,
            "changed_files": summary.changed_files,
            "affected_crates": crates,
            "omitted_affected_crates": summary.omitted_affected_crates,
            "omitted_linked_tags": summary.omitted_linked_tags,
            "output_log": summary.output_log.as_ref().map(symbiote_babl_runner::review::SignalLogPath::as_str),
            "signal_counts": {
                "observed": observed,
                "inferred": inferred,
                "contested": contested,
                "total": summary.signals.len(),
            },
            "signals": summary.signals,
        });
        return format!("{value:#}");
    }

    let mut out = String::new();
    let _ = writeln!(out, "Symbiote Cross-Review Summary");
    let _ = writeln!(
        out,
        "pack: {}@{} (schema_version={})",
        summary.pack_id.as_str(),
        summary.pack_version.as_str(),
        summary.pack_schema_version.as_u8()
    );
    let _ = writeln!(out, "mode: {} ({})", summary.mode.as_str(), summary.isolation.as_str());
    let _ = writeln!(out, "rev_range: {}", summary.rev_range);
    let _ = writeln!(out, "base_commit_oid: {}", summary.base_commit_oid.as_str());
    let _ = writeln!(out, "head_commit_oid: {}", summary.head_commit_oid.as_str());
    let _ = writeln!(out, "stratum: {}", summary.stratum.as_str());
    let _ = writeln!(out, "loaded_rubrics: {}", summary.loaded_rubrics.len());
    for rubric in &summary.loaded_rubrics {
        let _ = writeln!(out, "  - {rubric}");
    }
    let _ = writeln!(out, "skipped_strata: [{}]", skipped.join(", "));
    let _ = writeln!(out, "hard_constraints: {}", summary.hard_constraint_count);
    let _ = writeln!(out, "active_detectors: {}", summary.active_detector_count);
    let _ = writeln!(out, "changed_files: {}", summary.changed_files.len());
    if summary.omitted_affected_crates > 0 {
        let _ = writeln!(out, "omitted_affected_crates: {}", summary.omitted_affected_crates);
    }
    if summary.omitted_linked_tags > 0 {
        let _ = writeln!(out, "omitted_linked_tags: {}", summary.omitted_linked_tags);
    }
    let _ = writeln!(
        out,
        "signals: total={} observed={observed} inferred={inferred} contested={contested}",
        summary.signals.len()
    );
    let log_label = summary.output_log.as_ref().map_or("none", |p| p.as_str());
    let _ = write!(out, "output_log: {log_label}");
    out
}

/// Format a [`BablFReportOutput`] (`sym babl-f report`) according to [`OutputFormat`].
#[must_use]
pub fn format_babl_f_report(output: &BablFReportOutput, format: OutputFormat) -> String {
    if format == OutputFormat::Json {
        let value = json!({
            "format_version": CliOutputFormatVersion::CURRENT.as_u8(),
            "subcommand": BablFSubcommand::Report.as_str(),
            "signal_log": output.signal_log.as_str(),
            "total_events": output.report.total_events,
            "preference_counts": output.preference_counts,
            "clusters": output.report.clusters,
            "preferences": output.report.preferences,
            "alignment_findings": output.report.alignment_findings,
            "compaction_proposals": output.report.compaction_proposals,
            "orthogonal_challenges": output.report.orthogonal_challenges,
        });
        return format!("{value:#}");
    }

    let mut out = String::new();
    let _ = writeln!(out, "Symbiote babl-f Report");
    let _ = writeln!(out, "signal_log: {}", output.signal_log.as_str());
    let _ = writeln!(out, "total_events: {}", output.report.total_events);
    let _ = writeln!(
        out,
        "preferences: active={} contested={} superseded={} retired={}",
        output.preference_counts.active,
        output.preference_counts.contested,
        output.preference_counts.superseded,
        output.preference_counts.retired,
    );
    let _ = writeln!(out, "clusters: {}", output.report.clusters.len());
    for cluster in &output.report.clusters {
        let _ = writeln!(
            out,
            "  - {} ({}x) {} -> {}: {}",
            cluster.cluster_id.as_str(),
            cluster.recurrence_count,
            cluster.current_layer.as_str(),
            cluster.recommended_layer.as_str(),
            cluster.sample_summary.as_str(),
        );
    }
    let _ = writeln!(out, "alignment_findings: {}", output.report.alignment_findings.len());
    let _ = writeln!(out, "compaction_proposals: {}", output.report.compaction_proposals.len());
    let _ = write!(out, "orthogonal_challenges: {}", output.report.orthogonal_challenges.len());
    for challenge in &output.report.orthogonal_challenges {
        let _ = write!(
            out,
            "\n  - {} [{} / {}]: {}",
            challenge.event_id,
            challenge.kind.as_str(),
            challenge.effective_status.as_str(),
            challenge.summary.as_str(),
        );
    }
    out
}

/// Format a [`BablFProposeOutput`] (`sym babl-f propose`) according to [`OutputFormat`].
#[must_use]
pub fn format_babl_f_propose(output: &BablFProposeOutput, format: OutputFormat) -> String {
    let recorded_ids: Vec<String> =
        output.recorded_event_ids.iter().map(ToString::to_string).collect();
    if format == OutputFormat::Json {
        let value = json!({
            "format_version": CliOutputFormatVersion::CURRENT.as_u8(),
            "subcommand": BablFSubcommand::Propose.as_str(),
            "signal_log": output.signal_log.as_str(),
            "commit_oid": output.commit_oid.as_str(),
            "record_mode": output.record_mode.as_str(),
            "recorded_event_ids": recorded_ids,
            "proposals": output.plan.proposals,
            "compaction_proposals": output.plan.compaction_proposals,
            "alignment_findings": output.plan.alignment_findings,
            "orthogonal_challenges": output.plan.orthogonal_challenges,
            "preferences": output.plan.preferences,
        });
        return format!("{value:#}");
    }

    let mut out = String::new();
    let _ = writeln!(out, "Symbiote babl-f Promotion Plan");
    let _ = writeln!(out, "signal_log: {}", output.signal_log.as_str());
    let _ = writeln!(out, "commit_oid: {}", output.commit_oid.as_str());
    let _ = writeln!(out, "record_mode: {}", output.record_mode.as_str());
    let _ = writeln!(out, "recorded_event_ids: [{}]", recorded_ids.join(", "));
    let _ = writeln!(out, "proposals: {}", output.plan.proposals.len());
    for proposal in &output.plan.proposals {
        let _ = writeln!(
            out,
            "  - {} score={} {} -> {} ({})",
            proposal.proposal.rule_id().as_str(),
            proposal.evidence.score,
            proposal.evidence.current_layer.as_str(),
            proposal.proposal.target_layer().as_str(),
            proposal.proposal.summary().as_str(),
        );
    }
    let _ = writeln!(out, "compaction_proposals: {}", output.plan.compaction_proposals.len());
    let _ = write!(out, "orthogonal_challenges: {}", output.plan.orthogonal_challenges.len());
    for challenge in &output.plan.orthogonal_challenges {
        let _ = write!(
            out,
            "\n  - {} [{}]: {}",
            challenge.event_id,
            challenge.kind.as_str(),
            challenge.summary.as_str(),
        );
    }
    out
}

/// Format a [`BablFDecideOutput`] (`sym babl-f decide`) according to [`OutputFormat`].
#[must_use]
pub fn format_babl_f_decide(output: &BablFDecideOutput, format: OutputFormat) -> String {
    if format == OutputFormat::Json {
        let transitions: Vec<Value> = output
            .transitioned_rules
            .iter()
            .map(|(rule_id, status)| {
                json!({
                    "rule_id": rule_id.as_str(),
                    "status": status.as_str(),
                })
            })
            .collect();
        let value = json!({
            "format_version": CliOutputFormatVersion::CURRENT.as_u8(),
            "subcommand": BablFSubcommand::Decide.as_str(),
            "signal_log": output.signal_log.as_str(),
            "event_id": output.event_id.to_string(),
            "target_event": output.target_event.to_string(),
            "verdict": output.verdict.as_str(),
            "prior_status": output.prior_status.as_str(),
            "resulting_status": output.resulting_status.as_str(),
            "retirement_gate_status": output
                .retirement_gate_status
                .map(symbiote_babl::RetirementGateStatus::as_str),
            "transitioned_rules": transitions,
            "event": output.event,
        });
        return format!("{value:#}");
    }

    let mut out = String::new();
    let _ = writeln!(out, "Symbiote babl-f Human Ruling");
    let _ = writeln!(out, "signal_log: {}", output.signal_log.as_str());
    let _ = writeln!(out, "event_id: {}", output.event_id);
    let _ = writeln!(out, "target_event: {}", output.target_event);
    let _ = writeln!(out, "verdict: {}", output.verdict.as_str());
    let _ = writeln!(
        out,
        "status_transition: {} -> {}",
        output.prior_status.as_str(),
        output.resulting_status.as_str(),
    );
    let gate = output.retirement_gate_status.map_or("none", |s| s.as_str());
    let _ = writeln!(out, "retirement_gate: {gate}");
    let _ = write!(out, "transitioned_rules: {}", output.transitioned_rules.len());
    for (rule_id, status) in &output.transitioned_rules {
        let _ = write!(out, "\n  - {} -> {}", rule_id.as_str(), status.as_str());
    }
    out
}

/// Format a [`BablFBacktestOutput`] (`sym babl-f backtest`) according to [`OutputFormat`].
#[must_use]
pub fn format_babl_f_backtest(output: &BablFBacktestOutput, format: OutputFormat) -> String {
    if format == OutputFormat::Json {
        let value = json!({
            "format_version": CliOutputFormatVersion::CURRENT.as_u8(),
            "subcommand": BablFSubcommand::Backtest.as_str(),
            "signal_log": output.signal_log.as_str(),
            "event_id": output.event_id.to_string(),
            "fix_commit": output.fix_commit.as_str(),
            "parent_commit": output.parent_commit.as_str(),
            "detector_kind": output.detector_kind.as_str(),
            "candidate": output.candidate.as_str(),
            "rule_id": output.rule_id.as_str(),
            "pre_fix_caught": output.pre_fix_caught,
            "pre_fix_witness": output.pre_fix_witness,
            "post_fix_false_positives": output.post_fix_false_positives,
            "verdict": output.verdict.as_str(),
            "footprint": output.footprint,
            "cleaned_worktrees": output.cleaned_worktrees,
            "burndown": output.burndown,
            "event": output.event,
        });
        return format!("{value:#}");
    }

    let mut out = String::new();
    let _ = writeln!(out, "Symbiote babl-f Historical Backtest");
    let _ = writeln!(out, "signal_log: {}", output.signal_log.as_str());
    let _ = writeln!(out, "event_id: {}", output.event_id);
    let _ = writeln!(out, "fix_commit: {}", output.fix_commit.as_str());
    let _ = writeln!(out, "parent_commit: {}", output.parent_commit.as_str());
    let _ = writeln!(
        out,
        "candidate: [{}] {} (rule={})",
        output.detector_kind.as_str(),
        output.candidate.as_str(),
        output.rule_id.as_str(),
    );
    let _ = writeln!(
        out,
        "verdict: {} (pre_fix_caught={}, post_fix_false_positives={})",
        output.verdict.as_str(),
        output.pre_fix_caught,
        output.post_fix_false_positives,
    );
    if let Some(witness) = &output.pre_fix_witness {
        let _ = writeln!(out, "pre_fix_witness: {witness}");
    }
    let _ = writeln!(
        out,
        "footprint: lines={} bytes={} pre_ms={} post_ms={} deps={}",
        output.footprint.spec_lines.as_u32(),
        output.footprint.spec_bytes.as_u32(),
        output.footprint.pre_fix_runtime_ms.as_u32(),
        output.footprint.post_fix_runtime_ms.as_u32(),
        output.footprint.external_dependencies.as_u16(),
    );
    let _ = writeln!(out, "cleaned_worktrees: {}", output.cleaned_worktrees);
    let _ = write!(
        out,
        "burndown: mode={} gate={}",
        output.burndown.mode.as_str(),
        output.burndown.gate_status.as_str(),
    );
    if let Some(check) = output.burndown.candidate_check {
        let _ = write!(out, " candidate_check={}", check.as_str());
    }
    if let Some(task_id) = &output.burndown.queued_task_id {
        let _ = write!(out, " queued_task={task_id}");
    }
    if let Some(branch) = &output.burndown.draft_branch {
        let _ = write!(
            out,
            " draft_branch={branch} changed_files={}",
            output.burndown.changed_files.len(),
        );
    }
    out
}

/// Format any [`BablFOutput`] branch according to [`OutputFormat`].
#[must_use]
pub fn format_babl_f_output(output: &BablFOutput, format: OutputFormat) -> String {
    match output {
        BablFOutput::Report(report) => format_babl_f_report(report, format),
        BablFOutput::Propose(propose) => format_babl_f_propose(propose, format),
        BablFOutput::Decide(decide) => format_babl_f_decide(decide, format),
        BablFOutput::Backtest(backtest) => format_babl_f_backtest(backtest, format),
    }
}

/// Format an [`AppError`] for CLI `stderr` emission according to [`OutputFormat`].
///
/// - [`OutputFormat::Text`]: emits `error: <message>`.
/// - [`OutputFormat::Json`]: emits pretty-printed JSON with `"format_version": 1`
///   and `"error": { "kind": "<closed wire kind>", "message": "<message>" }`.
#[must_use]
pub fn format_cli_error(error: &AppError, format: OutputFormat) -> String {
    if format == OutputFormat::Json {
        let value = json!({
            "format_version": CliOutputFormatVersion::CURRENT.as_u8(),
            "error": {
                "kind": error.cli_error_kind().as_str(),
                "message": error.to_string(),
            },
        });
        return format!("{value:#}");
    }
    format!("error: {error}")
}

#[cfg(test)]
#[path = "../tests/unit/format.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/format.rs"]
mod proptests;
