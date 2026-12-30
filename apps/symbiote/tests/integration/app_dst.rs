//! In-process application DST tracks and independent app outcome oracle.
//!
//! Exercises `execute_plan_with_ports` and `execute_command_with_ports` (`run-plan`,
//! `sym status`, `sym reconcile`, `run-plan --resume`) under deterministic virtual
//! time (`SimClock`, `SimTempIdPort`, `SimDrainWaitPort` — zero wall-clock sleeps),
//! simulated crashes (`run_until_simulated_crash`/`simulate_crash`), power-loss
//! `sync_probe` disk recording (`PowerRecorder`), worker faults, dynamic splices,
//! durable-deadline recovery, damage probes, and scoped path-leak checks.

#![forbid(unsafe_code)]
#![deny(clippy::wildcard_enum_match_arm)]
#![expect(
    clippy::disallowed_methods,
    reason = "tests exercise real OS clocks, threads, or subprocess fixtures"
)]

use core::num::{NonZeroU32, NonZeroU64};
use core::time::Duration;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use symbiote::{
    AppError, CliCommand, EventLogTailHealth, HaltKind, InDoubtJobList, InDoubtJobSummary,
    JobStatusSummary, PROVENANCE_LOG_FILE_NAME, PlanExecutionOutput, RunPlanOptions,
    SessionStatusSummary, StatusDisposition, execute_command_with_ports, execute_plan_with_ports,
    inspect_session_status, parse_cli_args,
};
use symbiote_adapter_cli::{
    CommandSpec, FakeProcessRunner, ProcessError, ProcessExit, ProcessOutput, ProcessSpawner,
    SpawnedProcess,
};
use symbiote_context::MAX_CONTEXT_ITEMS;
use symbiote_kernel::{EpochMillis, JobId, JobPhase, ScopeInstanceId};
use symbiote_petri::TransitionId;
use symbiote_runtime::{ClockPort as _, ManualClock, MonotonicInstant};
use symbiote_sim::{
    DirOrder, PowerRecorder, SimDrainWaitPort, SimRng, SimTempIdPort,
    check_scoped_paths_not_created, collect_absent_relative_paths, run_until_simulated_crash,
    simulate_crash,
};

#[path = "app_dst/changed_setting.rs"]
mod changed_setting;
#[path = "app_dst/interrupt.rs"]
mod interrupt;
#[cfg(unix)]
#[path = "app_dst/long_history.rs"]
mod long_history;
#[path = "app_dst/long_task.rs"]
mod long_task;
#[path = "app_dst/provider_failure.rs"]
mod provider_failure;
#[path = "app_dst/reconcile_kill.rs"]
mod reconcile_kill;
#[path = "app_dst/resume_settings.rs"]
mod resume_settings;
#[path = "app_dst/run_plan_kill.rs"]
mod run_plan_kill;
#[path = "app_dst/signal_drain.rs"]
mod signal_drain;
#[path = "app_dst/silent_stop.rs"]
mod silent_stop;
#[path = "app_dst/state_damage.rs"]
mod state_damage;

static SCRATCH_SEQ: AtomicU64 = AtomicU64::new(0);

struct ScratchDir(PathBuf);

impl ScratchDir {
    fn new(label: &str) -> Result<Self, String> {
        let seq = SCRATCH_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir()
            .join(format!("symbiote-app-dst-{label}-{}-{seq}", std::process::id()));
        fs::create_dir_all(&path).map_err(|e| format!("create scratch: {e}"))?;
        Ok(Self(path))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        drop(fs::remove_dir_all(&self.0));
    }
}

/// Observe the time at emission, independently of the deadline in the notice.
type TraceLine = (u64, String);

fn observed(clock: &ManualClock, line: &str) -> TraceLine {
    (clock.now_epoch_millis().as_millis(), line.to_owned())
}

/// Independent model and strict oracle for `run-plan` NDJSON progress streams
/// and final `PlanRunSummary` outputs.
///
/// Enforces:
/// - Closed allowlist of NDJSON event kinds (refuses unknown events fail-closed).
/// - Exact task identity by `(scope_id, transition_id)` place rather than ambiguous labels.
/// - Exact outcome-1 rule for compiled plan tasks (outcome 1 advances, outcome 2 stops
///   immediately as `capability_error`, any other outcome asks once more and fails
///   `validation_rejected` on second invalid answer; spliced child transitions still accept
///   any valid `GuardTag >= 1`).
/// - Exact declared dependency-port order for joined `Context` items (NEVER sorted!).
/// - Composite-only `composite_entry_rejected` enforcement and context item-limit checks.
mod outcome {
    use core::fmt::Write as _;
    use std::collections::{BTreeMap, BTreeSet};

    use serde_json::Value;
    use symbiote_context::MAX_CONTEXT_ITEMS;

    #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
    pub(super) struct PlaceKey {
        pub(super) scope_id: u64,
        pub(super) transition_id: u64,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) enum ExpectedTaskOutcome {
        Succeed,
        StopNotDone,
        AskAgainThenSucceed,
        AskAgainThenFail,
        FailCapability,
        Timeout,
    }

    #[derive(Debug, Clone)]
    pub(super) struct PlanTaskSpec {
        pub(super) id: String,
        pub(super) deps: Vec<String>,
        pub(super) expected: ExpectedTaskOutcome,
        pub(super) answer_delta: String,
        pub(super) splice_child_delta: Option<String>,
    }

    #[derive(Debug, Clone)]
    pub(super) struct PlanModel {
        pub(super) tasks: Vec<PlanTaskSpec>,
    }

    impl PlanModel {
        pub(super) fn render_yaml(&self) -> String {
            let mut out = String::from("tasks:\n");
            for task in &self.tasks {
                let _ = write!(
                    out,
                    "- id: {}\n  title: Task {}\n  status: pending\n",
                    task.id, task.id
                );
                if !task.deps.is_empty() {
                    out.push_str("  depends_on:\n");
                    for dep in &task.deps {
                        let _ = writeln!(out, "  - {dep}");
                    }
                }
            }
            out
        }

        pub(super) fn expected_ordered_context(&self, initial_item: &str) -> Vec<String> {
            let mut by_task: BTreeMap<&str, Vec<String>> = BTreeMap::new();
            let mut all_deps: BTreeSet<&str> = BTreeSet::new();
            for task in &self.tasks {
                for dep in &task.deps {
                    let _ = all_deps.insert(dep.as_str());
                }
            }
            for task in &self.tasks {
                let mut ctx = vec![initial_item.to_owned()];
                let mut seen: BTreeSet<String> = ctx.iter().cloned().collect();
                for dep in &task.deps {
                    if let Some(dep_ctx) = by_task.get(dep.as_str()) {
                        for item in dep_ctx {
                            if seen.insert(item.clone()) {
                                ctx.push(item.clone());
                            }
                        }
                    }
                }
                if seen.insert(task.answer_delta.clone()) {
                    ctx.push(task.answer_delta.clone());
                }
                if let Some(child) = &task.splice_child_delta
                    && seen.insert(child.clone())
                {
                    ctx.push(child.clone());
                }
                drop(by_task.insert(task.id.as_str(), ctx));
            }
            // Join terminal leaves in declared plan order without sorting.
            let leaves: Vec<&PlanTaskSpec> =
                self.tasks.iter().filter(|t| !all_deps.contains(t.id.as_str())).collect();
            let mut final_ctx = vec![initial_item.to_owned()];
            let mut seen: BTreeSet<String> = final_ctx.iter().cloned().collect();
            for leaf in leaves {
                if let Some(leaf_ctx) = by_task.get(leaf.id.as_str()) {
                    for item in leaf_ctx {
                        if seen.insert(item.clone()) {
                            final_ctx.push(item.clone());
                        }
                    }
                }
            }
            final_ctx
        }

        /// The tasks that can start: those that no failing task comes before.
        pub(super) fn reachable(&self) -> BTreeSet<&str> {
            let mut reachable = BTreeSet::new();
            let mut good = BTreeSet::new();
            for task in &self.tasks {
                if task.deps.iter().all(|dep| good.contains(dep.as_str())) {
                    let _ = reachable.insert(task.id.as_str());
                    if matches!(
                        task.expected,
                        ExpectedTaskOutcome::Succeed | ExpectedTaskOutcome::AskAgainThenSucceed
                    ) {
                        let _ = good.insert(task.id.as_str());
                    }
                }
            }
            reachable
        }

        /// Whether each task of the plan can succeed.
        pub(super) fn can_complete(&self) -> bool {
            self.tasks.iter().all(|task| {
                matches!(
                    task.expected,
                    ExpectedTaskOutcome::Succeed | ExpectedTaskOutcome::AskAgainThenSucceed
                )
            })
        }

        pub(super) fn task_spec(&self, task_id: &str) -> Option<&PlanTaskSpec> {
            self.tasks.iter().find(|t| t.id == task_id)
        }
    }

    #[derive(Debug, Default, Clone)]
    struct JobTrace {
        place: Option<PlaceKey>,
        task_id: Option<String>,
        is_plan_task: bool,
        attempt: usize,
        outcome: Option<u64>,
        failure: Option<Failure>,
    }

    impl JobTrace {
        fn created(place: PlaceKey, task_id: Option<String>, is_plan_task: bool) -> Self {
            Self { place: Some(place), task_id, is_plan_task, attempt: 1, ..Self::default() }
        }
    }

    #[derive(Debug, Clone)]
    struct Failure {
        reason: String,
        retry: Retry,
    }

    #[derive(Debug, Clone, Copy)]
    enum Retry {
        ReportedAt(u64),
        WaitingUntil(u64),
        Replaced,
        EarlierRun,
        LimitReached,
    }

    const KNOWN_EVENTS: &[&str] = &[
        "session_started",
        "session_recovered",
        "job_created",
        "job_submitted",
        "job_running",
        "job_in_doubt",
        "job_succeeded",
        "job_failed",
        "job_cancelled",
        "job_retried",
        "retry_wait",
        "retry_limit_reached",
        "cancel_requested",
        "cancel_acknowledged",
        "retry_evidence_recorded",
        "late_notification_recorded",
        "splice_admitted",
        "splice_rejected",
        "composite_entered",
        "composite_entry_rejected",
        "composite_exited",
        "admissions_paused",
        "admissions_resumed",
        "steering_guidance_queued",
        "report_refused",
        "report_dropped",
        "completed",
        "halted",
        "worker_telemetry",
        "worker_stop_unconfirmed",
        "task_soft_limit",
        "steering_applied",
        "process_containment",
        "interrupted",
    ];

    fn resolve_job_entry<'a>(
        jobs: &'a mut BTreeMap<u64, JobTrace>,
        retried_from: &BTreeMap<u64, u64>,
        jid: u64,
    ) -> Option<&'a mut JobTrace> {
        if !jobs.contains_key(&jid) {
            let mut cur = jid;
            let mut depth = 0usize;
            while let Some(&parent) = retried_from.get(&cur) {
                depth += 1;
                if depth > 64 {
                    break;
                }
                if let Some(template) = jobs.get(&parent).cloned() {
                    drop(jobs.insert(
                        jid,
                        JobTrace {
                            place: template.place,
                            task_id: template.task_id,
                            is_plan_task: template.is_plan_task,
                            // Reconciliation can replace a lost job without a failure.
                            attempt: template.attempt + usize::from(template.failure.is_some()),
                            outcome: None,
                            failure: None,
                        },
                    ));
                    break;
                }
                cur = parent;
            }
        }
        jobs.get_mut(&jid)
    }

    fn check_job_succeeded(
        jobs: &mut BTreeMap<u64, JobTrace>,
        retried_from: &BTreeMap<u64, u64>,
        succeeded_tasks: &mut BTreeSet<String>,
        model: &PlanModel,
        val: &Value,
    ) -> Result<(), String> {
        let jid = val["job_id"].as_u64().ok_or("job_succeeded missing job_id")?;
        let tag = val["outcome"].as_u64().ok_or("job_succeeded missing outcome")?;
        let entry = resolve_job_entry(jobs, retried_from, jid)
            .ok_or_else(|| format!("unknown job_id {jid} succeeded"))?;
        entry.outcome = Some(tag);
        if entry.is_plan_task {
            if tag != 1 {
                return Err(format!(
                    "plan task {:?} at {:?} succeeded with outcome {tag} (must be 1)",
                    entry.task_id, entry.place
                ));
            }
            if let Some(tid) = entry.task_id.as_deref() {
                let spec = model
                    .task_spec(tid)
                    .ok_or_else(|| format!("unexpected plan task_id `{tid}`"))?;
                for dep in &spec.deps {
                    if !succeeded_tasks.contains(dep) {
                        return Err(format!(
                            "task `{tid}` succeeded before dependency `{dep}` completed"
                        ));
                    }
                }
                if !matches!(
                    spec.expected,
                    ExpectedTaskOutcome::Succeed | ExpectedTaskOutcome::AskAgainThenSucceed
                ) {
                    return Err(format!(
                        "task `{tid}` succeeded despite expected outcome {:?}",
                        spec.expected
                    ));
                }
                let _ = succeeded_tasks.insert(tid.to_owned());
            }
        } else if tag == 0 {
            return Err(format!("child transition job {jid} succeeded with invalid tag 0"));
        }
        Ok(())
    }

    fn check_job_failed(
        jobs: &mut BTreeMap<u64, JobTrace>,
        retried_from: &BTreeMap<u64, u64>,
        model: &PlanModel,
        val: &Value,
        now: u64,
    ) -> Result<Option<u64>, String> {
        let jid = val["job_id"].as_u64().ok_or("job_failed missing job_id")?;
        let reason = val["reason"].as_str().ok_or("job_failed missing reason")?.to_owned();
        let entry = resolve_job_entry(jobs, retried_from, jid)
            .ok_or_else(|| format!("unknown job_id {jid} failed"))?;
        let mut limit_due = None;
        if entry.is_plan_task
            && let Some(tid) = entry.task_id.as_deref()
            && let Some(spec) = model.task_spec(tid)
        {
            match spec.expected {
                ExpectedTaskOutcome::StopNotDone | ExpectedTaskOutcome::FailCapability
                    if reason != "capability_error" =>
                {
                    return Err(format!(
                        "task `{tid}` failed with `{reason}`, expected `capability_error`"
                    ));
                }
                ExpectedTaskOutcome::AskAgainThenFail if reason != "validation_rejected" => {
                    return Err(format!(
                        "task `{tid}` failed with `{reason}`, expected `validation_rejected`"
                    ));
                }
                ExpectedTaskOutcome::Timeout if reason != "timed_out" => {
                    return Err(format!(
                        "task `{tid}` failed with `{reason}`, expected `timed_out`"
                    ));
                }
                ExpectedTaskOutcome::Succeed | ExpectedTaskOutcome::AskAgainThenSucceed => {
                    return Err(format!("task `{tid}` unexpectedly failed with `{reason}`"));
                }
                ExpectedTaskOutcome::StopNotDone
                | ExpectedTaskOutcome::FailCapability
                | ExpectedTaskOutcome::AskAgainThenFail
                | ExpectedTaskOutcome::Timeout => {}
            }
            if entry.attempt == 3 && spec.expected != ExpectedTaskOutcome::StopNotDone {
                limit_due = Some(jid);
            }
        }
        entry.failure = Some(Failure { reason, retry: Retry::ReportedAt(now) });
        Ok(limit_due)
    }

    fn check_retry_wait(
        jobs: &mut BTreeMap<u64, JobTrace>,
        model: &PlanModel,
        val: &Value,
    ) -> Result<(), String> {
        let job = val["job_id"].as_u64().ok_or("missing waiting job")?;
        let task = val["task_id"].as_str().ok_or("missing waiting task")?;
        let entry = jobs.get_mut(&job).ok_or("unknown waiting job")?;
        let failure = entry.failure.as_mut().ok_or("retry without failure")?;
        let Retry::ReportedAt(at) = failure.retry else {
            return Err(format!("unexpected retry notice: {val}"));
        };
        if entry.task_id.as_deref() != Some(task) || val["reason"] != failure.reason {
            return Err(format!("wrong task or failure: {val}"));
        }
        if val["event"] == "retry_limit_reached" {
            if entry.attempt != 3 || val["attempts"] != 3 || val["max_tries"] != 3 {
                return Err(format!("wrong retry limit: {val}"));
            }
            failure.retry = Retry::LimitReached;
            return Ok(());
        }
        let delay = super::retry_delay(entry.attempt)?;
        let due = at.saturating_add(delay);
        if val["delay_ms"] != delay
            || val["retry_at_epoch_ms"] != due
            || !model.task_spec(task).is_some_and(|spec| {
                matches!(
                    spec.expected,
                    ExpectedTaskOutcome::FailCapability | ExpectedTaskOutcome::Timeout
                )
            })
        {
            return Err(format!("unexpected retry wait: {val}"));
        }
        failure.retry = Retry::WaitingUntil(due);
        Ok(())
    }

    fn check_replacement(
        jobs: &mut BTreeMap<u64, JobTrace>,
        retried_from: &mut BTreeMap<u64, u64>,
        val: &Value,
        now: u64,
    ) -> Result<(), String> {
        let old = val["superseded_job_id"].as_u64().ok_or("job_retried missing superseded")?;
        let new = val["replacement_job_id"].as_u64().ok_or("job_retried missing replacement")?;
        let job = resolve_job_entry(jobs, retried_from, old)
            .ok_or_else(|| format!("unknown superseded job {old}"))?;
        // Recovery of an unowned synthetic job does not replace a failed task.
        if job.is_plan_task {
            let task = job.task_id.as_deref().ok_or("missing superseded task")?;
            let failure = job.failure.as_mut().ok_or("replaced a task without a failure")?;
            match failure.retry {
                Retry::WaitingUntil(due) if now >= due => {}
                Retry::EarlierRun => {}
                Retry::ReportedAt(_)
                | Retry::WaitingUntil(_)
                | Retry::Replaced
                | Retry::LimitReached => {
                    return Err(format!("invalid replacement of job {old} at {now}: {job:?}"));
                }
            }
            if val["task_id"] != task
                || val["reason"] != failure.reason
                || val["attempt"] != job.attempt + 1
                || val["max_tries"] != 3
                || job.attempt >= 3
            {
                return Err(format!("replacement disagrees with job {old}: {val}"));
            }
            failure.retry = Retry::Replaced;
        }
        let _ = retried_from.insert(new, old);
        Ok(())
    }

    #[derive(Debug, Default)]
    pub(super) struct DurableJobHints {
        pub(super) created: Vec<(u64, PlaceKey, Option<String>, bool)>,
        pub(super) retries: Vec<(u64, u64)>,
    }

    /// Validate a complete `run-plan` NDJSON progress trace and optional final
    /// `Context` items against the independent `PlanModel`.
    pub(super) fn verify_plan_trace(
        model: &PlanModel,
        initial_item: &str,
        lines: &[super::TraceLine],
        hints: &DurableJobHints,
        observed_final_context: Option<&[String]>,
    ) -> Result<(), String> {
        let mut jobs: BTreeMap<u64, JobTrace> = BTreeMap::new();
        let mut retried_from: BTreeMap<u64, u64> = BTreeMap::new();
        let mut atomic_places: BTreeSet<PlaceKey> = BTreeSet::new();
        for (jid, place, task_id, is_plan_task) in &hints.created {
            let _ = atomic_places.insert(*place);
            let job = JobTrace::created(*place, task_id.clone(), *is_plan_task);
            drop(jobs.insert(*jid, job));
        }
        for &(superseded, replacement) in &hints.retries {
            let _ = retried_from.insert(replacement, superseded);
        }
        let mut succeeded_tasks: BTreeSet<String> = BTreeSet::new();
        let mut limit_due = None;

        for (idx, (now, line)) in lines.iter().enumerate() {
            let val: Value =
                serde_json::from_str(line).map_err(|e| format!("line {idx} invalid JSON: {e}"))?;
            let event = val["event"].as_str().ok_or_else(|| format!("line {idx} missing event"))?;
            if !KNOWN_EVENTS.contains(&event) {
                return Err(format!("unknown progress event `{event}` at line {idx}"));
            }
            // A crash can cut the stream between the failure and its notice.
            let expected = limit_due.take();
            if event == "retry_limit_reached" {
                if expected.is_none() || expected != val["job_id"].as_u64() {
                    return Err(format!("unexpected retry limit: {val}"));
                }
            } else if expected.is_some() && event != "session_recovered" {
                return Err(format!("missing retry limit before {val}"));
            }
            match event {
                "session_recovered" => {
                    // A crash loses timers. Keep the failures for the three-try limit.
                    for failure in jobs.values_mut().filter_map(|job| job.failure.as_mut()) {
                        if !matches!(failure.retry, Retry::Replaced | Retry::LimitReached) {
                            failure.retry = Retry::EarlierRun;
                        }
                    }
                }
                "job_created" => {
                    let jid = val["job_id"].as_u64().ok_or("job_created missing job_id")?;
                    let scope_id =
                        val["scope_id"].as_u64().ok_or("job_created missing scope_id")?;
                    let transition_id =
                        val["transition_id"].as_u64().ok_or("job_created missing transition_id")?;
                    let place = PlaceKey { scope_id, transition_id };
                    let _ = atomic_places.insert(place);
                    let step_kind = val["step_kind"].as_str();
                    let task_id = val["task_id"].as_str().map(str::to_owned);
                    let is_plan_task = step_kind == Some("task");
                    drop(jobs.insert(jid, JobTrace::created(place, task_id, is_plan_task)));
                }
                "job_retried" => check_replacement(&mut jobs, &mut retried_from, &val, *now)?,
                "job_succeeded" => check_job_succeeded(
                    &mut jobs,
                    &retried_from,
                    &mut succeeded_tasks,
                    model,
                    &val,
                )?,
                "job_failed" => {
                    limit_due = check_job_failed(&mut jobs, &retried_from, model, &val, *now)?;
                }
                "retry_wait" | "retry_limit_reached" => check_retry_wait(&mut jobs, model, &val)?,
                "composite_entry_rejected" => {
                    let scope_id = val["parent_scope_id"]
                        .as_u64()
                        .ok_or("composite_entry_rejected missing parent_scope_id")?;
                    let transition_id = val["transition_id"]
                        .as_u64()
                        .ok_or("composite_entry_rejected missing transition_id")?;
                    if atomic_places.contains(&PlaceKey { scope_id, transition_id }) {
                        return Err(format!(
                            "composite_entry_rejected emitted for atomic place ({scope_id}, {transition_id})"
                        ));
                    }
                }
                _ => {}
            }
        }

        if let Some(job) = limit_due {
            return Err(format!("missing retry limit after job {job}"));
        }
        if let Some(actual_ctx) = observed_final_context {
            if actual_ctx.len() > MAX_CONTEXT_ITEMS {
                return Err(format!(
                    "final context exceeded MAX_CONTEXT_ITEMS ({} > {MAX_CONTEXT_ITEMS})",
                    actual_ctx.len()
                ));
            }
            let expected_ctx = model.expected_ordered_context(initial_item);
            if actual_ctx != expected_ctx.as_slice() {
                return Err(format!(
                    "ordered final context mismatch: expected {expected_ctx:?}, got {actual_ctx:?}"
                ));
            }
        }
        Ok(())
    }
}

use outcome::{
    DurableJobHints, ExpectedTaskOutcome, PlaceKey, PlanModel, PlanTaskSpec, verify_plan_trace,
};

fn build_seeded_plan(seed: u64, with_splice: bool) -> PlanModel {
    let mut rng = SimRng::from_u64(seed ^ 0x4150_505f_4453_5431);
    let shape = rng.next_usize_below(3);
    let splice_child = with_splice.then(|| format!("splice-child-{seed}"));
    match shape {
        0 => PlanModel {
            tasks: vec![
                PlanTaskSpec {
                    id: "T-A".to_owned(),
                    deps: vec![],
                    expected: ExpectedTaskOutcome::Succeed,
                    answer_delta: format!("ans-a-{seed}"),
                    splice_child_delta: splice_child,
                },
                PlanTaskSpec {
                    id: "T-B".to_owned(),
                    deps: vec!["T-A".to_owned()],
                    expected: ExpectedTaskOutcome::Succeed,
                    answer_delta: format!("ans-b-{seed}"),
                    splice_child_delta: None,
                },
            ],
        },
        1 => PlanModel {
            // Diamond DAG verifying exact declared dependency-port order (T-L before T-R)!
            tasks: vec![
                PlanTaskSpec {
                    id: "T-ROOT".to_owned(),
                    deps: vec![],
                    expected: ExpectedTaskOutcome::Succeed,
                    answer_delta: format!("root-{seed}"),
                    splice_child_delta: None,
                },
                PlanTaskSpec {
                    id: "T-L".to_owned(),
                    deps: vec!["T-ROOT".to_owned()],
                    expected: ExpectedTaskOutcome::Succeed,
                    answer_delta: format!("left-{seed}"),
                    splice_child_delta: splice_child,
                },
                PlanTaskSpec {
                    id: "T-R".to_owned(),
                    deps: vec!["T-ROOT".to_owned()],
                    expected: ExpectedTaskOutcome::Succeed,
                    answer_delta: format!("right-{seed}"),
                    splice_child_delta: None,
                },
                PlanTaskSpec {
                    id: "T-JOIN".to_owned(),
                    deps: vec!["T-L".to_owned(), "T-R".to_owned()],
                    expected: ExpectedTaskOutcome::Succeed,
                    answer_delta: format!("join-{seed}"),
                    splice_child_delta: None,
                },
            ],
        },
        _ => PlanModel {
            // Two independent leaves joined in declared plan order (T-1 before T-2).
            tasks: vec![
                PlanTaskSpec {
                    id: "T-1".to_owned(),
                    deps: vec![],
                    expected: ExpectedTaskOutcome::Succeed,
                    answer_delta: format!("one-{seed}"),
                    splice_child_delta: splice_child,
                },
                PlanTaskSpec {
                    id: "T-2".to_owned(),
                    deps: vec![],
                    expected: ExpectedTaskOutcome::Succeed,
                    answer_delta: format!("two-{seed}"),
                    splice_child_delta: None,
                },
            ],
        },
    }
}

#[derive(Debug, Default)]
struct AppWorldState {
    dispatches: BTreeMap<String, u32>,
    timings: Vec<(String, u64, Option<u64>, bool)>,
    hang_task: Option<String>,
    hang_first_attempt_only: bool,
}

struct VirtualHandle {
    world: Arc<Mutex<AppWorldState>>,
    clock: Arc<ManualClock>,
    timing_idx: usize,
    hanging: bool,
    output: Option<ProcessOutput>,
    killed: bool,
}

impl SpawnedProcess for VirtualHandle {
    fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
        if self.killed {
            return Ok(Some(ProcessOutput::new(
                ProcessExit::Signaled,
                String::new(),
                String::new(),
            )));
        }
        if self.hanging {
            return Ok(None);
        }
        Ok(self.output.take())
    }

    fn kill(&mut self) -> Result<(), ProcessError> {
        self.killed = true;
        let now_ms = self.clock.now().as_millis();
        if let Ok(mut guard) = self.world.lock()
            && let Some(slot) = guard.timings.get_mut(self.timing_idx)
        {
            slot.2 = Some(now_ms);
        }
        Ok(())
    }
}

struct AppDstSpawner {
    model: PlanModel,
    world: Arc<Mutex<AppWorldState>>,
    clock: Arc<ManualClock>,
}

impl AppDstSpawner {
    fn identify_task(&self, prompt: &str) -> Option<String> {
        for task in &self.model.tasks {
            if prompt.contains(&format!("plan task `{}`", task.id)) {
                return Some(task.id.clone());
            }
        }
        if prompt.contains("child-splice-step") || prompt.contains("capability 901") {
            return Some("CHILD-SPLICE".to_owned());
        }
        None
    }

    fn build_output(&self, task_name: &str, attempt: u32) -> (bool, ProcessOutput) {
        if task_name == "CHILD-SPLICE" {
            let child_delta = self
                .model
                .tasks
                .iter()
                .find_map(|t| t.splice_child_delta.clone())
                .unwrap_or_else(|| "child".to_owned());
            let body = json!({
                "status": "SUCCESS",
                "structured_output": { "outcome": 2, "context_delta": [child_delta] }
            });
            return (
                false,
                ProcessOutput::new(ProcessExit::SUCCESS, body.to_string(), String::new()),
            );
        }

        let Some(spec) = self.model.task_spec(task_name) else {
            let body = json!({
                "status": "SUCCESS",
                "structured_output": { "outcome": 1, "context_delta": ["unknown"] }
            });
            return (
                false,
                ProcessOutput::new(ProcessExit::SUCCESS, body.to_string(), String::new()),
            );
        };

        let is_hanging = self.world.lock().is_ok_and(|w| {
            w.hang_task.as_deref() == Some(task_name)
                && (!w.hang_first_attempt_only || attempt == 1)
        });
        if is_hanging {
            return (true, ProcessOutput::new(ProcessExit::SUCCESS, String::new(), String::new()));
        }

        let (exit, body) = match spec.expected {
            ExpectedTaskOutcome::Succeed => {
                let mut structured = json!({
                    "outcome": 1,
                    "context_delta": [spec.answer_delta],
                });
                if spec.splice_child_delta.is_some() {
                    structured["expansion"] =
                        json!({ "PatternRef": { "id": "remediation", "version": 1 } });
                }
                (
                    ProcessExit::SUCCESS,
                    json!({ "status": "SUCCESS", "structured_output": structured }).to_string(),
                )
            }
            ExpectedTaskOutcome::StopNotDone => (
                ProcessExit::SUCCESS,
                json!({
                    "status": "SUCCESS",
                    "structured_output": { "outcome": 2, "context_delta": ["not-done"] }
                })
                .to_string(),
            ),
            ExpectedTaskOutcome::AskAgainThenSucceed => {
                let tag = if attempt == 1 { 7 } else { 1 };
                let delta = if attempt == 1 { "wrong-tag" } else { spec.answer_delta.as_str() };
                (
                    ProcessExit::SUCCESS,
                    json!({
                        "status": "SUCCESS",
                        "structured_output": { "outcome": tag, "context_delta": [delta] }
                    })
                    .to_string(),
                )
            }
            ExpectedTaskOutcome::AskAgainThenFail => (
                ProcessExit::SUCCESS,
                json!({
                    "status": "SUCCESS",
                    "structured_output": { "outcome": 9, "context_delta": ["bad-tag"] }
                })
                .to_string(),
            ),
            ExpectedTaskOutcome::FailCapability => (
                ProcessExit::Exited(symbiote_adapter_cli::ExitCode::const_new::<1>()),
                String::new(),
            ),
            ExpectedTaskOutcome::Timeout => {
                return (
                    true,
                    ProcessOutput::new(ProcessExit::SUCCESS, String::new(), String::new()),
                );
            }
        };
        (false, ProcessOutput::new(exit, body, String::new()))
    }
}

impl ProcessSpawner for AppDstSpawner {
    type Handle = VirtualHandle;

    fn spawn(&mut self, spec: &CommandSpec) -> Result<Self::Handle, ProcessError> {
        let prompt = format!("{}\n{}", spec.args.as_slice().join(" "), spec.stdin.as_str());
        let task_name = self.identify_task(&prompt).unwrap_or_else(|| "CHILD-SPLICE".to_owned());
        let now_ms = self.clock.now().as_millis();
        let (attempt, timing_idx) = {
            let mut guard = self
                .world
                .lock()
                .map_err(|_| ProcessError::IoFailed("world lock poisoned".to_owned()))?;
            let count = guard.dispatches.entry(task_name.clone()).or_insert(0);
            *count += 1;
            let attempt = *count;
            let idx = guard.timings.len();
            guard.timings.push((task_name.clone(), now_ms, None, false));
            (attempt, idx)
        };
        let (hanging, mut output) = self.build_output(&task_name, attempt);
        if spec.program.as_str().contains("codex") && !output.stdout.is_empty() {
            output.stdout = as_codex_event(&output.stdout);
        }
        if hanging && let Ok(mut guard) = self.world.lock() {
            guard.timings[timing_idx].3 = true;
        }
        Ok(VirtualHandle {
            world: Arc::clone(&self.world),
            clock: Arc::clone(&self.clock),
            timing_idx,
            hanging,
            output: Some(output),
            killed: false,
        })
    }
}

/// The answer in `agy_output` as the event that `codex exec --json` prints.
fn as_codex_event(agy_output: &str) -> String {
    let answer = serde_json::from_str::<Value>(agy_output)
        .map_or_else(|_| agy_output.to_owned(), |body| body["structured_output"].to_string());
    let item = json!({ "type": "agent_message", "text": answer });
    json!({ "type": "item.completed", "item": item }).to_string()
}

fn parse_run_plan_opts(args: &[&str]) -> Result<RunPlanOptions, String> {
    let cmd = parse_cli_args(args.iter().copied()).map_err(|e| format!("parse_cli_args: {e}"))?;
    match cmd {
        CliCommand::RunPlan(opts) => Ok(opts),
        CliCommand::Help(_)
        | CliCommand::Version(_)
        | CliCommand::Demo(_)
        | CliCommand::Dst(_)
        | CliCommand::Schema
        | CliCommand::Run(_)
        | CliCommand::Status(_)
        | CliCommand::Reconcile(_)
        | CliCommand::Watch(_)
        | CliCommand::Review(_)
        | CliCommand::BablF(_) => Err(format!("expected RunPlan, got {cmd:?}")),
    }
}

struct AppDstPorts {
    clock: Arc<ManualClock>,
    drain_wait: SimDrainWaitPort,
    temp_id: SimTempIdPort,
    interrupt: Arc<AtomicBool>,
}

impl AppDstPorts {
    fn new(temp_root: &Path, epoch_ms: u64) -> Self {
        let clock = Arc::new(ManualClock::at_epoch(
            MonotonicInstant::ZERO,
            EpochMillis::from_millis(epoch_ms),
        ));
        let drain_wait = SimDrainWaitPort::with_clock(Arc::clone(&clock));
        let temp_id = SimTempIdPort::new(temp_root, NonZeroU32::MIN);
        Self { clock, drain_wait, temp_id, interrupt: Arc::new(AtomicBool::new(false)) }
    }
}

fn run_reconcile_command(
    state_dir: &str,
    clock: &ManualClock,
    temp_id: &SimTempIdPort,
    drain_wait: &SimDrainWaitPort,
) -> Result<String, String> {
    let argv = [
        "reconcile",
        "--state-dir",
        state_dir,
        "--all",
        "--evidence",
        "dst-power-loss-reconcile",
        "--json",
    ];
    let cmd = parse_cli_args(argv).map_err(|e| e.to_string())?;
    execute_command_with_ports(&cmd, FakeProcessRunner::new(), |_| None, clock, temp_id, drain_wait)
        .map_err(|e| e.to_string())
}

fn initial_context_item(plan_path: &Path) -> String {
    format!("plan:{} filter:runnable", plan_path.display())
}

fn read_durable_job_hints(state_dir: &Path) -> Result<DurableJobHints, String> {
    let mut task_by_transition: BTreeMap<u64, (Option<String>, bool)> = BTreeMap::new();
    let bindings_path = state_dir.join("plan_bindings.json");
    if bindings_path.exists() {
        let raw = fs::read_to_string(&bindings_path).map_err(|e| format!("read bindings: {e}"))?;
        let val: Value = serde_json::from_str(&raw).map_err(|e| format!("parse bindings: {e}"))?;
        if let Some(arr) = val["bindings"].as_array() {
            for b in arr {
                if let Some(tid) = b["transition_id"].as_u64() {
                    let kind = b["kind"].as_str();
                    let task_id = b["task_id"].as_str().map(str::to_owned);
                    let is_plan_task = kind == Some("Task") || kind == Some("task");
                    drop(task_by_transition.insert(tid, (task_id, is_plan_task)));
                }
            }
        }
    }
    let path = state_dir.join(symbiote_runtime::EVENT_LOG_FILE_NAME);
    if !path.exists() {
        return Ok(DurableJobHints::default());
    }
    let text = fs::read_to_string(&path).map_err(|e| format!("read event_log: {e}"))?;
    let whole = text.rfind('\n').map_or("", |end| &text[..=end]);
    let mut hints = DurableJobHints::default();
    for line in whole.lines() {
        let rec: Value = serde_json::from_str(line).map_err(|e| format!("parse event_log: {e}"))?;
        if let Some(jc) = rec["event"]["payload"]["JobCreated"].as_object()
            && let (Some(jid), Some(scope_id), Some(transition_id)) = (
                jc.get("job").and_then(Value::as_u64),
                jc.get("scope").and_then(Value::as_u64),
                jc.get("transition").and_then(Value::as_u64),
            )
        {
            let (task_id, is_plan_task) =
                task_by_transition.get(&transition_id).cloned().unwrap_or((None, false));
            hints.created.push((jid, PlaceKey { scope_id, transition_id }, task_id, is_plan_task));
        }
        if let Some(jr) = rec["event"]["payload"]["JobRetried"].as_object()
            && let (Some(sup), Some(rep)) = (
                jr.get("superseded").and_then(Value::as_u64),
                jr.get("replacement").and_then(Value::as_u64),
            )
        {
            hints.retries.push((sup, rep));
        }
    }
    Ok(hints)
}

/// How a task ended according to the log.
#[derive(Debug, Clone, PartialEq, Eq)]
struct LoggedEnd {
    event: String,
    job: u64,
    attempt: usize,
    provider_failure: bool,
    transient: bool,
    well: bool,
    /// How often the task had been started by then.
    starts: u32,
}

impl LoggedEnd {
    const fn retryable(&self) -> bool {
        self.provider_failure && self.attempt < 3
    }

    const fn at_limit(&self) -> bool {
        self.provider_failure && self.attempt == 3
    }
}

fn expected_halt(error: &AppError, ends: &BTreeMap<String, LoggedEnd>) -> bool {
    if ends.values().any(|end| end.transient && end.retryable()) {
        return false;
    }
    if ends.values().any(LoggedEnd::at_limit) {
        matches!(error, AppError::InvalidConfig { field: "run-plan", detail }
            if detail.contains("retry limit") && ends.iter().any(|(task, end)| end.at_limit() && detail.contains(task)))
    } else {
        matches!(error, AppError::SessionHalted(HaltKind::Idle))
    }
}

/// The plan task of each job in the log.
fn task_names(state_dir: &Path) -> Result<BTreeMap<u64, String>, String> {
    let hints = read_durable_job_hints(state_dir)?;
    let mut tasks = BTreeMap::new();
    for (job, _, task, is_plan_task) in hints.created {
        if let Some(task) = task.filter(|_| is_plan_task) {
            drop(tasks.insert(job, task));
        }
    }
    for (old, new) in hints.retries {
        if let Some(task) = tasks.get(&old).cloned() {
            drop(tasks.insert(new, task));
        }
    }
    Ok(tasks)
}

fn retry_delay(attempt: usize) -> Result<u64, String> {
    match attempt {
        1 => Ok(30_000),
        2 => Ok(120_000),
        _ => Err(format!("unexpected retry after {attempt} failures")),
    }
}

/// Check time independently of any deadline announced in progress. Both events
/// must belong to this run because a restart discards the previous timer.
fn check_retry_time(
    lines: &[TraceLine],
    failure: &LoggedEnd,
    replacement: &str,
) -> Result<(), String> {
    let time = |id: &str| {
        lines
            .iter()
            .find_map(|(at, line)| {
                let progress: Value = serde_json::from_str(line).ok()?;
                (progress["event_id"] == id).then_some(*at)
            })
            .ok_or_else(|| format!("no time for event {id}"))
    };
    let due = time(&failure.event)?.saturating_add(retry_delay(failure.attempt)?);
    let at = time(replacement)?;
    if at < due {
        return Err(format!("job {} replaced at {at} before {due}", failure.job));
    }
    Ok(())
}

/// The plan tasks that ended according to the log.
fn ends_in_log(
    state_dir: &Path,
    model: &PlanModel,
    before: &BTreeSet<String>,
    lines: &[TraceLine],
) -> Result<BTreeMap<String, LoggedEnd>, String> {
    let path = state_dir.join(symbiote_runtime::EVENT_LOG_FILE_NAME);
    let mut ends = BTreeMap::<String, LoggedEnd>::new();
    let mut attempts = BTreeMap::<String, usize>::new();
    if !path.exists() {
        return Ok(ends);
    }
    let tasks = task_names(state_dir)?;
    let text = fs::read_to_string(&path).map_err(|e| format!("read event_log: {e}"))?;
    let whole = text.rfind('\n').map_or("", |end| &text[..=end]);
    for line in whole.lines() {
        let record: Value =
            serde_json::from_str(line).map_err(|e| format!("parse event_log: {e}"))?;
        let event = &record["event"];
        let retry = &event["payload"]["JobRetried"];
        if let Some(old) = retry["superseded"].as_u64()
            && let Some(task) = tasks.get(&old)
            && let Some(end) = ends.remove(task)
        {
            // A validation refusal still needs a new run. Every replacement
            // of a failed attempt must cite its own failure, even across power loss.
            let evidence = &retry["evidence_event"];
            let id = format!("{}:{}", evidence["producer"], evidence["seq"]);
            if end.job != old
                || end.event != id
                || !(end.transient || before.contains(&id))
                || !end.retryable()
            {
                return Err(format!("invalid replacement of task `{task}` after {end:?}"));
            }
            if !before.contains(&id) {
                let replacement = format!("{}:{}", event["id"]["producer"], event["id"]["seq"]);
                check_retry_time(lines, &end, &replacement)?;
            }
        }
        for (kind, well) in [("JobSucceeded", true), ("JobFailed", false)] {
            let Some(job) = event["payload"][kind]["job"].as_u64() else {
                continue;
            };
            if let Some(task) = tasks.get(&job) {
                let id = format!("{}:{}", event["id"]["producer"], event["id"]["seq"]);
                let spec = model.task_spec(task).ok_or("unknown task ended")?;
                let transient = !well
                    && matches!(
                        spec.expected,
                        ExpectedTaskOutcome::FailCapability | ExpectedTaskOutcome::Timeout
                    );
                let provider_failure =
                    transient || (!well && spec.expected == ExpectedTaskOutcome::AskAgainThenFail);
                let count = attempts.entry(task.clone()).or_default();
                *count += 1;
                let end = LoggedEnd {
                    event: id,
                    job,
                    well,
                    starts: 0,
                    attempt: *count,
                    provider_failure,
                    transient,
                };
                if ends.insert(task.clone(), end).is_some() {
                    return Err(format!("task `{task}` ended twice"));
                }
            }
        }
    }
    Ok(ends)
}

fn extract_final_context(output: &PlanExecutionOutput) -> Result<Vec<String>, String> {
    match output {
        PlanExecutionOutput::Executed(summary) => Ok(summary.final_context.items().to_vec()),
        PlanExecutionOutput::DryRun(_) => Err("expected Executed summary, got DryRun".to_owned()),
    }
}

/// Negative-control unit tests proving the independent app outcome oracle rejects
/// every injected defect class (unknown events, out-of-order context, fabricated
/// answers, invalid plan-task outcomes, composite refusal on atomic places, and
/// dependency order violations).
#[test]
fn app_outcome_oracle_negative_controls_reject_injected_defects() {
    let model = PlanModel {
        tasks: vec![
            PlanTaskSpec {
                id: "T-L".to_owned(),
                deps: vec![],
                expected: ExpectedTaskOutcome::Succeed,
                answer_delta: "left".to_owned(),
                splice_child_delta: None,
            },
            PlanTaskSpec {
                id: "T-R".to_owned(),
                deps: vec![],
                expected: ExpectedTaskOutcome::Succeed,
                answer_delta: "right".to_owned(),
                splice_child_delta: None,
            },
        ],
    };
    let good_lines = vec![
        (0, json!({"event":"job_created","job_id":1,"scope_id":1,"transition_id":1,"step_kind":"task","task_id":"T-L"}).to_string()),
        (0, json!({"event":"job_succeeded","job_id":1,"outcome":1}).to_string()),
        (0, json!({"event":"job_created","job_id":2,"scope_id":1,"transition_id":2,"step_kind":"task","task_id":"T-R"}).to_string()),
        (0, json!({"event":"job_succeeded","job_id":2,"outcome":1}).to_string()),
    ];
    let empty_hints = DurableJobHints::default();
    let good_ctx = vec!["plan-start".to_owned(), "left".to_owned(), "right".to_owned()];
    assert_eq!(
        verify_plan_trace(&model, "plan-start", &good_lines, &empty_hints, Some(&good_ctx)),
        Ok(())
    );

    // 1. Unknown progress event must fail closed.
    let mut bad_unknown = good_lines.clone();
    bad_unknown.push((0, json!({"event":"future_unknown_event"}).to_string()));
    assert!(
        verify_plan_trace(&model, "plan-start", &bad_unknown, &empty_hints, Some(&good_ctx))
            .is_err()
    );

    // 2. Out-of-order context (swapped T-R before T-L) must fail closed (NEVER sort!).
    let swapped_ctx = vec!["plan-start".to_owned(), "right".to_owned(), "left".to_owned()];
    assert!(
        verify_plan_trace(&model, "plan-start", &good_lines, &empty_hints, Some(&swapped_ctx))
            .is_err()
    );

    // 3. Plan task succeeding with outcome != 1 must fail closed (including on retried jobs).
    let bad_outcome = vec![
        (0, json!({"event":"job_created","job_id":1,"scope_id":1,"transition_id":1,"step_kind":"task","task_id":"T-L"}).to_string()),
        (0, json!({"event":"job_succeeded","job_id":1,"outcome":2}).to_string()),
    ];
    assert!(verify_plan_trace(&model, "plan-start", &bad_outcome, &empty_hints, None).is_err());
    let bad_retried_outcome = vec![
        (0, json!({"event":"job_created","job_id":1,"scope_id":1,"transition_id":1,"step_kind":"task","task_id":"T-L"}).to_string()),
        (0, json!({"event":"job_succeeded","job_id":9,"outcome":2}).to_string()),
    ];
    let retry_hints = DurableJobHints { created: vec![], retries: vec![(1, 9)] };
    assert!(
        verify_plan_trace(&model, "plan-start", &bad_retried_outcome, &retry_hints, None).is_err()
    );

    // 4. CompositeEntryRejected emitted on an atomic transition must fail closed.
    let mut bad_composite = good_lines.clone();
    bad_composite.push(
        (0, json!({"event":"composite_entry_rejected","parent_scope_id":1,"transition_id":1,"reason":"cap"})
            .to_string()),
    );
    assert!(
        verify_plan_trace(&model, "plan-start", &bad_composite, &empty_hints, Some(&good_ctx))
            .is_err()
    );

    // 5. Dependent task succeeding before its dependency must fail closed.
    let dep_model = PlanModel {
        tasks: vec![
            PlanTaskSpec {
                id: "T-A".to_owned(),
                deps: vec![],
                expected: ExpectedTaskOutcome::Succeed,
                answer_delta: "a".to_owned(),
                splice_child_delta: None,
            },
            PlanTaskSpec {
                id: "T-B".to_owned(),
                deps: vec!["T-A".to_owned()],
                expected: ExpectedTaskOutcome::Succeed,
                answer_delta: "b".to_owned(),
                splice_child_delta: None,
            },
        ],
    };
    let premature = vec![
        (0, json!({"event":"job_created","job_id":2,"scope_id":1,"transition_id":2,"step_kind":"task","task_id":"T-B"}).to_string()),
        (0, json!({"event":"job_succeeded","job_id":2,"outcome":1}).to_string()),
    ];
    assert!(verify_plan_trace(&dep_model, "plan-start", &premature, &empty_hints, None).is_err());

    // 6. Oversized final context beyond MAX_CONTEXT_ITEMS must fail closed.
    let too_many: Vec<String> = (0..=MAX_CONTEXT_ITEMS).map(|i| format!("i{i}")).collect();
    assert!(
        verify_plan_trace(&model, "plan-start", &good_lines, &empty_hints, Some(&too_many))
            .is_err()
    );
}

fn failing_plan() -> PlanModel {
    PlanModel {
        tasks: vec![PlanTaskSpec {
            id: "T-A".to_owned(),
            deps: vec![],
            expected: ExpectedTaskOutcome::FailCapability,
            answer_delta: String::new(),
            splice_child_delta: None,
        }],
    }
}

#[test]
fn retry_oracle_rejects_missing_duplicate_wrong_and_early_waits() {
    let model = failing_plan();
    let verify = |lines: &[TraceLine]| {
        verify_plan_trace(&model, "start", lines, &DurableJobHints::default(), None)
    };
    let wait = |job, delay, deadline| {
        json!({
            "event": "retry_wait", "job_id": job, "task_id": "T-A",
            "reason": "capability_error", "delay_ms": delay, "retry_at_epoch_ms": deadline
        })
        .to_string()
    };
    let replacement = |old, new| {
        json!({
            "event":"job_retried", "superseded_job_id":old, "replacement_job_id":new,
            "task_id":"T-A", "reason":"capability_error", "attempt":new, "max_tries":3
        })
        .to_string()
    };
    let mut lines = vec![
        (0, json!({"event":"job_created","job_id":1,"scope_id":1,"transition_id":1,"step_kind":"task","task_id":"T-A"}).to_string()),
        (0, json!({"event":"job_failed","job_id":1,"reason":"capability_error"}).to_string()),
        (20_000, wait(1, 30_000, 30_000)),
        (30_000, replacement(1, 2)),
        (30_000, json!({"event":"job_failed","job_id":2,"reason":"capability_error"}).to_string()),
        (30_000, wait(2, 120_000, 150_000)),
        (150_000, replacement(2, 3)),
        (150_000, json!({"event":"job_failed","job_id":3,"reason":"capability_error"}).to_string()),
        (150_000, json!({
            "event":"retry_limit_reached", "job_id":3, "task_id":"T-A",
            "reason":"capability_error", "attempts":3, "max_tries":3
        }).to_string()),
    ];
    assert_eq!(verify(&lines), Ok(()));
    assert!(verify(&lines[..8]).is_err());
    let mut duplicate = lines.clone();
    duplicate.push(lines[8].clone());
    assert!(verify(&duplicate).is_err());
    let mut early = lines.clone();
    early.swap(7, 8);
    assert!(verify(&early).is_err());
    for (index, key) in
        [(3, "task_id"), (6, "reason"), (6, "attempt"), (8, "attempts"), (8, "job_id")]
    {
        let mut wrong = lines.clone();
        let mut event: Value = serde_json::from_str(&wrong[index].1).expect("valid event");
        event[key] = Value::Null;
        wrong[index].1 = event.to_string();
        assert!(verify(&wrong).is_err(), "accepted a missing {key}");
    }
    for index in [2, 5] {
        let mut missing = lines.clone();
        drop(missing.remove(index));
        assert!(verify(&missing).is_err());
        let mut duplicate = lines.clone();
        duplicate.insert(index, lines[index].clone());
        assert!(verify(&duplicate).is_err());
        let mut twice = lines.clone();
        twice.insert(index + 1, lines[index + 1].clone());
        assert!(verify(&twice).is_err());
        let mut early = lines.clone();
        early[index + 1].0 -= 1;
        assert!(verify(&early).is_err());
    }
    let mut unknown = lines.clone();
    unknown[6].1 = replacement(9, 3);
    assert!(verify(&unknown).is_err());
    lines[5].1 = wait(2, 30_000, 150_000);
    assert!(verify(&lines).is_err());
    lines[5].1 = wait(2, 120_000, 149_999);
    assert!(verify(&lines).is_err());
    lines[5].1 = json!({"event":"session_recovered"}).to_string();
    lines[6].0 = 30_000;
    assert_eq!(verify(&lines), Ok(()));
}

#[test]
fn history_rejects_an_early_replacement_after_a_resumed_attempt_fails() -> Result<(), String> {
    let scratch = ScratchDir::new("retry-time")?;
    let mut session = state_damage::new_session(&scratch, failing_plan())?;
    let settings = resume_settings::Settings::new();
    let stopped = session.run_with(&settings, false, usize::MAX, &mut |line| {
        if line.contains(r#""event":"retry_wait""#) {
            simulate_crash();
        }
    })?;
    assert!(stopped.is_none());
    let before = read_event_log_ids(&session.state_dir)?;
    session.trace.clear();
    let resumed = session.run(&settings, true, usize::MAX)?;
    assert!(matches!(resumed, Some(Err(AppError::InvalidConfig { field: "run-plan", .. }))));
    let check =
        |lines: &[TraceLine]| ends_in_log(&session.state_dir, &session.model, &before, lines);
    drop(check(&session.trace)?);

    let (time, _) = session
        .trace
        .iter_mut()
        .find(|(_, line)| {
            line.contains(r#""event":"job_retried""#) && line.contains(r#""attempt":3"#)
        })
        .ok_or("third attempt missing")?;
    *time -= 1;
    assert!(check(&session.trace).is_err());
    Ok(())
}

fn verify_corrupt_bindings_rejected(
    seed: u64,
    state_dir: &Path,
    resume_opts: &RunPlanOptions,
    model: PlanModel,
    world: Arc<Mutex<AppWorldState>>,
    ports: &AppDstPorts,
) -> Result<(), String> {
    let bindings_path = state_dir.join("plan_bindings.json");
    fs::write(&bindings_path, b"{corrupt-json").map_err(|e| format!("corrupt bindings: {e}"))?;
    let corrupt_res = execute_plan_with_ports(
        resume_opts,
        AppDstSpawner { model, world, clock: Arc::clone(&ports.clock) },
        ports.clock.as_ref(),
        &ports.temp_id,
        &ports.drain_wait,
        &ports.interrupt,
        |_| {},
    );
    if corrupt_res.is_ok() {
        return Err(format!("seed {seed}: corrupt plan_bindings.json was accepted on --resume"));
    }
    let scoped = collect_absent_relative_paths(&[format!("symbiote-app-dst-leak-{seed}.tmp")]);
    check_scoped_paths_not_created(&scoped).map_err(|e| format!("scoped leak: {e}"))
}

const fn can_become_in_doubt_on_resume(phase: JobPhase) -> bool {
    match phase {
        JobPhase::Submitted | JobPhase::Running | JobPhase::InDoubt => true,
        JobPhase::Created
        | JobPhase::CancelObserved
        | JobPhase::Succeeded
        | JobPhase::Failed
        | JobPhase::Cancelled
        | JobPhase::Retried => false,
    }
}

fn crash_snapshot_in_flight_jobs(jobs: &[JobStatusSummary]) -> BTreeSet<JobId> {
    jobs.iter()
        .filter(|job| can_become_in_doubt_on_resume(job.phase))
        .map(|job| job.job_id)
        .collect()
}

fn validate_resume_in_doubt_stop(
    context_label: &str,
    already_reconciled: bool,
    in_flight_in_snapshot: &BTreeSet<JobId>,
    in_doubt: &InDoubtJobList,
) -> Result<(), String> {
    if already_reconciled {
        return Err(format!(
            "{context_label}: resume returned JobsInDoubt after reconciliation already ran: {in_doubt:?}"
        ));
    }
    if in_doubt.is_empty() {
        return Err(format!("{context_label}: resume returned empty JobsInDoubt list"));
    }
    let unexpected: Vec<u64> = in_doubt
        .iter()
        .map(|job| job.job_id)
        .filter(|job_id| !in_flight_in_snapshot.contains(job_id))
        .map(JobId::as_u64)
        .collect();
    if !unexpected.is_empty() {
        let expected: Vec<u64> = in_flight_in_snapshot.iter().copied().map(JobId::as_u64).collect();
        return Err(format!(
            "{context_label}: JobsInDoubt named unexpected job(s) {unexpected:?} not in-flight in crash snapshot {expected:?}"
        ));
    }
    Ok(())
}

fn resume_with_bounded_reconcile<T, R, FResume, FReconcile>(
    context_label: &str,
    already_reconciled: bool,
    in_flight_in_snapshot: &BTreeSet<JobId>,
    mut resume: FResume,
    mut reconcile: FReconcile,
) -> Result<T, String>
where
    FResume: FnMut() -> Result<T, AppError>,
    FReconcile: FnMut() -> Result<R, String>,
{
    match resume() {
        Ok(out) => Ok(out),
        Err(AppError::JobsInDoubt(in_doubt)) => {
            validate_resume_in_doubt_stop(
                context_label,
                already_reconciled,
                in_flight_in_snapshot,
                &in_doubt,
            )?;
            drop(reconcile().map_err(|e| format!("{context_label} reconcile after stop: {e}"))?);
            resume().map_err(|e| format!("{context_label} resume after reconcile failed: {e}"))
        }
        Err(err) => Err(format!("{context_label} resume failed: {err}")),
    }
}

fn reconcile_and_resume_after_crash<T, R, FResume, FReconcile>(
    context_label: &str,
    status: &SessionStatusSummary,
    resume: FResume,
    mut reconcile: FReconcile,
) -> Result<T, String>
where
    FResume: FnMut() -> Result<T, AppError>,
    FReconcile: FnMut() -> Result<R, String>,
{
    let in_flight_in_snapshot = crash_snapshot_in_flight_jobs(status.jobs.as_slice());
    let mut already_reconciled = false;
    if status.disposition == StatusDisposition::InDoubt {
        drop(reconcile().map_err(|e| format!("{context_label} reconcile: {e}"))?);
        already_reconciled = true;
    }
    resume_with_bounded_reconcile(
        context_label,
        already_reconciled,
        &in_flight_in_snapshot,
        resume,
        reconcile,
    )
}

/// Crashes of one session. The run after them goes to the end.
const MAX_APP_CRASHES: usize = 5;

/// Whether `line` is the last progress line of a session: it is done, or a task of it failed.
/// A session that stops for a job in doubt has not ended.
fn is_the_end(line: &str) -> bool {
    line.contains(r#""event":"completed""#)
        || (line.contains(r#""event":"halted""#) && line.contains(r#""halt_kind":"idle""#))
}

/// What one seed of [`crash_and_resume_app`] reached.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct AppCrashReport {
    /// The event of the last progress line before each crash.
    crashed_at: Vec<String>,
    /// Whether a task of the plan failed.
    halted: bool,
    /// Crashes after some of the plan tasks had ended, and before all had.
    half_way: usize,
    /// Crashes that left a job in doubt.
    in_doubt: usize,
    /// Tasks that were asked a second time in the same run.
    asked_again: usize,
}

/// Follows which plan tasks have ended, and how often each had been started by then.
#[derive(Debug, Default)]
struct FinishedTasks {
    task_of_job: BTreeMap<u64, String>,
    starts: BTreeMap<String, u32>,
    twice: Option<String>,
}

impl FinishedTasks {
    /// Learn the jobs of the log, because `sym reconcile` replaces jobs without a progress line.
    fn learn(&mut self, hints: DurableJobHints) {
        for (job, _, task, is_plan_task) in hints.created {
            if let Some(task) = task.filter(|_| is_plan_task) {
                drop(self.task_of_job.insert(job, task));
            }
        }
        for (superseded, replacement) in hints.retries {
            self.replace(superseded, replacement);
        }
    }

    /// Learn the ends that the log holds and that were not printed before a crash.
    fn learn_ends(
        &mut self,
        ends: &BTreeMap<String, LoggedEnd>,
        model: &PlanModel,
        world: &Mutex<AppWorldState>,
    ) -> Result<(), String> {
        if let Some(task) = self.starts.keys().find(|task| !ends.contains_key(*task)) {
            return Err(format!("the end of task `{task}` was printed, and is not in the log"));
        }
        for (task, end) in ends {
            let spec = model.task_spec(task).ok_or("the log has an unknown task")?;
            let ends_well = matches!(
                spec.expected,
                ExpectedTaskOutcome::Succeed | ExpectedTaskOutcome::AskAgainThenSucceed
            );
            if end.well != ends_well {
                return Err(format!("task `{task}` ended with {end:?} in the log"));
            }
            let starts = starts_of(world, task);
            let _starts = self.starts.entry(task.clone()).or_insert(starts);
        }
        Ok(())
    }

    fn replace(&mut self, superseded: u64, replacement: u64) {
        if let Some(task) = self.task_of_job.get(&superseded).cloned() {
            drop(self.task_of_job.insert(replacement, task));
        }
    }

    fn note(&mut self, line: &str, world: &Mutex<AppWorldState>) {
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            return;
        };
        let number = |key: &str| value[key].as_u64();
        match value["event"].as_str() {
            Some("job_created") if value["step_kind"] == "task" => {
                if let (Some(job), Some(task)) = (number("job_id"), value["task_id"].as_str()) {
                    drop(self.task_of_job.insert(job, task.to_owned()));
                }
            }
            Some("job_retried") => {
                if let (Some(old), Some(new)) =
                    (number("superseded_job_id"), number("replacement_job_id"))
                {
                    if let Some(task) = self.task_of_job.get(&old) {
                        let _previous = self.starts.remove(task);
                    }
                    self.replace(old, new);
                }
            }
            Some("job_succeeded" | "job_failed") => {
                if let Some(task) = number("job_id").and_then(|job| self.task_of_job.get(&job)) {
                    let starts = starts_of(world, task);
                    if self.starts.insert(task.clone(), starts).is_some() {
                        self.twice = Some(task.clone());
                    }
                }
            }
            _ => {}
        }
    }

    /// Each attempt ends at most once. Only a logged replacement may restart a task.
    fn check(&self, world: &Mutex<AppWorldState>) -> Result<(), String> {
        if let Some(task) = &self.twice {
            return Err(format!("task `{task}` ended twice"));
        }
        match self.starts.iter().find(|(task, starts)| starts_of(world, task) != **starts) {
            Some((task, _)) => Err(format!("task `{task}` was started again after it ended")),
            None => Ok(()),
        }
    }
}

fn starts_of(world: &Mutex<AppWorldState>, task: &str) -> u32 {
    world.lock().map_or(0, |guard| guard.dispatches.get(task).copied().unwrap_or(0))
}

/// Whether `line` only tells what a resume found, and not that the session went on.
fn only_recovers(line: &str) -> bool {
    ["session_recovered", "job_in_doubt", "halted"]
        .iter()
        .any(|event| line.contains(&format!(r#""event":"{event}""#)))
}

/// `sym status` of a stopped session: it can go on, or it ended as its plan has to, and nothing
/// else.
fn check_status_after_stop(
    disposition: StatusDisposition,
    model: &PlanModel,
    all_ended: bool,
    told_the_end: bool,
) -> Result<(), String> {
    let honest = match disposition {
        StatusDisposition::Completed => all_ended && model.can_complete(),
        StatusDisposition::Idle => all_ended && !model.can_complete(),
        StatusDisposition::Active | StatusDisposition::InDoubt => !told_the_end,
        StatusDisposition::NotStarted | StatusDisposition::Stuck | StatusDisposition::Corrupt => {
            false
        }
    };
    if honest { Ok(()) } else { Err(format!("status said {disposition:?}")) }
}

/// A plan of two to six tasks. Each depends on some of those before it. Half of the tasks
/// first answer with a wrong tag, and in half of the plans up to two tasks fail.
fn build_random_plan(rng: &mut SimRng, seed: u64) -> PlanModel {
    let count = 2 + rng.next_usize_below(5);
    let mut tasks: Vec<PlanTaskSpec> = Vec::new();
    for i in 0..count {
        let deps = (0..i).filter(|_| rng.chance_percent(35)).map(|dep| format!("T-{dep}"));
        tasks.push(PlanTaskSpec {
            id: format!("T-{i}"),
            deps: deps.collect(),
            expected: if rng.chance_percent(50) {
                ExpectedTaskOutcome::AskAgainThenSucceed
            } else {
                ExpectedTaskOutcome::Succeed
            },
            answer_delta: format!("answer-{i}-{seed}"),
            splice_child_delta: None,
        });
    }
    if rng.chance_percent(50) {
        for _ in 0..=rng.next_usize_below(2) {
            tasks[rng.next_usize_below(count)].expected = match rng.next_usize_below(3) {
                0 => ExpectedTaskOutcome::StopNotDone,
                1 => ExpectedTaskOutcome::AskAgainThenFail,
                _ => ExpectedTaskOutcome::FailCapability,
            };
        }
    }
    if rng.chance_percent(50) {
        let task = &mut tasks[rng.next_usize_below(count)];
        if task.expected == ExpectedTaskOutcome::Succeed {
            task.splice_child_delta = Some(format!("splice-child-{seed}"));
        }
    }
    PlanModel { tasks }
}

/// Run one session that crashes at random progress lines until it is done.
///
/// Its plan, its capacity and the crash points are drawn from the seed. After each crash
/// `sym status` must tell the truth, and only a failed attempt may be replaced. In the end
/// exactly the tasks that no failed task comes before have run, and the whole trace and the final
/// context must be those of the plan. A plan with a failed task halts, also if it is resumed.
#[allow(clippy::too_many_lines, reason = "one linear script of a session with its crashes")]
fn crash_and_resume_app(seed: u64) -> Result<AppCrashReport, String> {
    let mut rng = SimRng::from_u64(seed ^ 0x4150_505f_4352_5348);
    let mut report = AppCrashReport::default();
    let scratch = ScratchDir::new(&format!("exec-{seed}"))?;
    let plan_path = scratch.path().join("plan.yaml");
    let state_dir = scratch.path().join("state");
    let model = build_random_plan(&mut rng, seed);
    let reachable = model.reachable();
    fs::write(&plan_path, model.render_yaml()).map_err(|e| format!("write plan: {e}"))?;

    let plan_str = plan_path.to_str().ok_or("non-utf8 plan")?;
    let state_str = state_dir.to_str().ok_or("non-utf8 state")?;
    let capacity = (1 + rng.next_usize_below(4)).to_string();
    let ports = AppDstPorts::new(scratch.path(), 1_700_000_000_000 + (seed % 1_000_000) * 1000);
    let world = Arc::new(Mutex::new(AppWorldState::default()));
    let mut args = vec![
        "run-plan",
        plan_str,
        "--state-dir",
        state_str,
        "--catalog",
        "starter",
        "--capacity",
        &capacity,
    ];
    let mut opts = parse_run_plan_opts(&args)?;
    args.push("--resume");
    let resume_opts = parse_run_plan_opts(&args)?;

    let mut trace: Vec<TraceLine> = Vec::new();
    let mut finished = FinishedTasks::default();
    let mut ends = BTreeMap::<String, LoggedEnd>::new();
    // What happened so far, for the message of a failure.
    let mut story = format!("seed {seed} capacity {capacity}");
    // A run may also stop for a job in doubt, and is then resumed after a reconcile.
    for round in 0..=2 * MAX_APP_CRASHES + 1 {
        let may_crash = report.crashed_at.len() < MAX_APP_CRASHES;
        let crash_at_end = may_crash && rng.chance_percent(25);
        // Half of the plans print 22 lines or fewer without a crash, and 42 is the most in
        // 2,248 runs.
        let most = if rng.chance_percent(75) { 18 } else { 45 };
        let crash_after =
            if may_crash && !crash_at_end { 1 + rng.next_usize_below(most) } else { usize::MAX };
        let mut in_flight = BTreeSet::new();
        let mut reconciled = false;
        let mut can_go_on = false;
        if round > 0 {
            let dir = opts.state_dir.clone().ok_or("missing state dir")?;
            let status =
                inspect_session_status(&dir).map_err(|e| format!("{story} status: {e}"))?;
            in_flight = crash_snapshot_in_flight_jobs(status.jobs.as_slice());
            let all_ended = finished.starts.len() == reachable.len();
            let told_the_end = trace.last().is_some_and(|(_, line)| is_the_end(line));
            check_status_after_stop(status.disposition, &model, all_ended, told_the_end)
                .map_err(|e| format!("{story}: {e}"))?;
            can_go_on = status.disposition == StatusDisposition::Active;
            if status.disposition == StatusDisposition::InDoubt {
                drop(
                    run_reconcile_command(
                        state_str,
                        ports.clock.as_ref(),
                        &ports.temp_id,
                        &ports.drain_wait,
                    )
                    .map_err(|e| format!("{story} reconcile: {e}"))?,
                );
                reconciled = true;
                report.in_doubt += 1;
            }
            finished.learn(read_durable_job_hints(&state_dir)?);
        }
        let prior_ids = read_event_log_ids(&state_dir)?;
        let before: Vec<u32> = model.tasks.iter().map(|task| starts_of(&world, &task.id)).collect();
        let mut lines = Vec::new();
        let run = run_until_simulated_crash(|| {
            execute_plan_with_ports(
                &opts,
                AppDstSpawner {
                    model: model.clone(),
                    world: Arc::clone(&world),
                    clock: Arc::clone(&ports.clock),
                },
                ports.clock.as_ref(),
                &ports.temp_id,
                &ports.drain_wait,
                &ports.interrupt,
                |line| {
                    lines.push(observed(&ports.clock, line));
                    finished.note(line, &world);
                    let at_end = crash_at_end && is_the_end(line);
                    if at_end || lines.len() >= crash_after {
                        simulate_crash();
                    }
                },
            )
        });
        opts = resume_opts.clone();
        let _ = write!(story, "; run {round} gave {} lines", lines.len());
        let previous = ends;
        ends = ends_in_log(&state_dir, &model, &prior_ids, &lines)?;
        finished
            .learn_ends(&ends, &model, &world)
            .and_then(|()| finished.check(&world))
            .map_err(|e| format!("{story}: {e}"))?;
        for (task, before) in model.tasks.iter().zip(before) {
            let twice = before == 0 && starts_of(&world, &task.id) > 1;
            let wrong_first = task.expected == ExpectedTaskOutcome::AskAgainThenSucceed;
            report.asked_again += usize::from(twice && wrong_first);
            // A task that began and ended in one run was asked as often as its answers need.
            if before != 0 || !finished.starts.contains_key(&task.id) {
                continue;
            }
            let starts = starts_of(&world, &task.id);
            let needed = match task.expected {
                ExpectedTaskOutcome::AskAgainThenSucceed
                | ExpectedTaskOutcome::AskAgainThenFail => 2,
                ExpectedTaskOutcome::FailCapability | ExpectedTaskOutcome::Timeout => {
                    u32::try_from(ends[&task.id].attempt).map_err(|e| e.to_string())?
                }
                ExpectedTaskOutcome::Succeed | ExpectedTaskOutcome::StopNotDone => 1,
            };
            if starts != needed {
                return Err(format!("{story}: `{}` was asked {starts} times", task.id));
            }
        }
        let went_on = lines.iter().any(|(_, line)| !only_recovers(line));
        trace.extend(lines);
        match run {
            Err(_) => {
                let last: Value = trace
                    .last()
                    .and_then(|(_, line)| serde_json::from_str(line).ok())
                    .ok_or_else(|| format!("{story}: a crash without a progress line"))?;
                report.crashed_at.push(last["event"].as_str().unwrap_or_default().to_owned());
                let done = finished.starts.len();
                report.half_way += usize::from(done > 0 && done < reachable.len());
            }
            Ok(Err(AppError::JobsInDoubt(jobs))) => {
                validate_resume_in_doubt_stop(&story, reconciled, &in_flight, &jobs)?;
                if can_go_on && !went_on {
                    return Err(format!("{story}: status said active, but a resume did nothing"));
                }
            }
            Ok(ended) => {
                let context = match &ended {
                    Ok(out) if model.can_complete() => Some(extract_final_context(out)?),
                    Err(error) if !model.can_complete() && expected_halt(error, &ends) => None,
                    Ok(_) | Err(_) => return Err(format!("{story} ended with {ended:?}")),
                };
                verify_plan_trace(
                    &model,
                    &initial_context_item(&plan_path),
                    &trace,
                    &read_durable_job_hints(&state_dir)?,
                    context.as_deref(),
                )
                .map_err(|e| format!("{story}: {e}"))?;
                if !finished.starts.keys().map(String::as_str).eq(reachable.iter().copied()) {
                    return Err(format!("{story}: ended {:?}, not {reachable:?}", finished.starts));
                }
                for (task, end) in &previous {
                    if end.retryable() && ends.get(task).is_some_and(|new| new.event == end.event) {
                        return Err(format!("{story}: failed task `{task}` was not retried"));
                    }
                }
                // Each plan task may have ended while a job that one of them started had not.
                let nothing_left = !can_go_on && !reconciled;
                if nothing_left
                    && previous.len() == reachable.len()
                    && !previous.values().any(LoggedEnd::retryable)
                    && went_on
                    && !model.can_complete()
                {
                    return Err(format!("{story}: a final halt was resumed"));
                }
                if !report.halted && !model.can_complete() {
                    // Only failures still below the limit may start again.
                    report.halted = true;
                    continue;
                }
                let wrong = model.tasks.iter().find(|task| {
                    reachable.contains(task.id.as_str()) != (starts_of(&world, &task.id) > 0)
                });
                if let Some(task) = wrong {
                    return Err(format!("{story}: `{}` ran, or did not, by mistake", task.id));
                }
                drop(reachable);
                verify_corrupt_bindings_rejected(
                    seed,
                    &state_dir,
                    &resume_opts,
                    model,
                    world,
                    &ports,
                )?;
                return Ok(report);
            }
        }
    }
    Err(format!("{story}: the session never completed"))
}

/// [`crash_and_resume_app`] for the seed window. The DST canary plants its defect at this call.
fn run_app_crash_and_resume_seed(seed: u64) -> Result<(), String> {
    crash_and_resume_app(seed).map(drop)
}

/// In this seed both plan tasks had ended at the crash, but a job that one of them had started
/// was still running. A resume has to finish it, although no plan task can go on.
///
/// Bound to `spec/features/app.feature` (`@APP-22`).
#[test]
fn a_resume_finishes_a_child_job_after_the_plan_tasks_ended() {
    assert_eq!(crash_and_resume_app(10_041_456).map(drop), Ok(()));
}

/// The seeds of the crash track crash at different events, in each part of a session.
///
/// Bound to `spec/features/app.feature` (`@APP-22`, `@APP-44`).
#[test]
fn app_crashes_come_at_many_points_of_a_session() {
    let mut events = BTreeSet::new();
    let mut sums = [0; 4];
    for seed in 79..=94 {
        let result = crash_and_resume_app(seed);
        assert!(result.is_ok(), "{result:?}");
        let report = result.unwrap_or_default();
        let halted = usize::from(report.halted);
        for (sum, count) in
            sums.iter_mut().zip([halted, report.half_way, report.in_doubt, report.asked_again])
        {
            *sum += count;
        }
        events.extend(report.crashed_at);
    }
    for event in ["job_submitted", "job_running", "job_succeeded", "completed", "halted"] {
        assert!(events.contains(event), "no crash at `{event}`: {events:?}");
    }
    assert!(sums.iter().all(|count| *count >= 3), "a case was not reached: {sums:?}");
}

/// In-process app execution track exercising outcome-1 re-ask/stop rules,
/// capability failure classification, and independent plan trace validation.
///
/// Bound to `spec/features/app.feature` (`@APP-22`, `@APP-40`).
#[test]
fn app_in_process_execution_crashes_damage_and_reconcile_track() {
    for (label, expected_kind, should_succeed) in [
        ("reask-ok", ExpectedTaskOutcome::AskAgainThenSucceed, true),
        ("reask-fail", ExpectedTaskOutcome::AskAgainThenFail, false),
        ("stop-2", ExpectedTaskOutcome::StopNotDone, false),
        ("fail-exit", ExpectedTaskOutcome::FailCapability, false),
    ] {
        let scratch = ScratchDir::new(label);
        assert!(scratch.is_ok());
        let Ok(scratch) = scratch else {
            return;
        };
        let model = PlanModel {
            tasks: vec![
                PlanTaskSpec {
                    id: "T-1".to_owned(),
                    deps: vec![],
                    expected: expected_kind,
                    answer_delta: "ans-1".to_owned(),
                    splice_child_delta: None,
                },
                PlanTaskSpec {
                    id: "T-2".to_owned(),
                    deps: vec!["T-1".to_owned()],
                    expected: ExpectedTaskOutcome::Succeed,
                    answer_delta: "ans-2".to_owned(),
                    splice_child_delta: None,
                },
            ],
        };
        let plan_path = scratch.path().join("plan.yaml");
        let state_dir = scratch.path().join("state");
        assert!(fs::write(&plan_path, model.render_yaml()).is_ok());
        let opts = parse_run_plan_opts(&[
            "run-plan",
            plan_path.to_str().unwrap_or(""),
            "--state-dir",
            state_dir.to_str().unwrap_or(""),
        ]);
        assert!(opts.is_ok());
        let Ok(opts) = opts else {
            return;
        };
        let clock = Arc::new(ManualClock::new());
        let drain_wait = SimDrainWaitPort::with_clock(Arc::clone(&clock));
        let temp_id = SimTempIdPort::new(scratch.path(), NonZeroU32::MIN);
        let interrupt = AtomicBool::new(false);
        let world = Arc::new(Mutex::new(AppWorldState::default()));
        let mut lines = Vec::new();
        let out = execute_plan_with_ports(
            &opts,
            AppDstSpawner { model: model.clone(), world, clock: Arc::clone(&clock) },
            clock.as_ref(),
            &temp_id,
            &drain_wait,
            &interrupt,
            |line| lines.push(observed(&clock, line)),
        );
        assert_eq!(out.is_ok(), should_succeed, "case {label}: {out:?}");
        let ctx_opt = out.ok().and_then(|o| extract_final_context(&o).ok());
        let initial = initial_context_item(&plan_path);
        assert_eq!(
            verify_plan_trace(
                &model,
                &initial,
                &lines,
                &DurableJobHints::default(),
                ctx_opt.as_deref(),
            ),
            Ok(())
        );
    }
}

fn run_live_timeout_subtrack(
    seed: u64,
    scratch: &ScratchDir,
    plan_path: &Path,
    model: &PlanModel,
) -> Result<(), String> {
    let plan_str = plan_path.to_str().ok_or("non-utf8 plan")?;
    let state_dir = scratch.path().join("state-a");
    let state_str = state_dir.to_str().ok_or("non-utf8 state")?;
    let clock = Arc::new(ManualClock::at_epoch(
        MonotonicInstant::ZERO,
        EpochMillis::from_millis(1_700_000_000_000 + seed * 10_000),
    ));
    let drain = SimDrainWaitPort::with_clock(Arc::clone(&clock));
    let temp = SimTempIdPort::new(scratch.path(), NonZeroU32::MIN);
    let interrupt = AtomicBool::new(false);
    let world = Arc::new(Mutex::new(AppWorldState {
        hang_task: Some("T-HANG".to_owned()),
        hang_first_attempt_only: false,
        ..Default::default()
    }));
    let opts = parse_run_plan_opts(&[
        "run-plan",
        plan_str,
        "--state-dir",
        state_str,
        "--poll-ms",
        "1000",
        "--max-blocked-polls",
        "302",
        "--task-timeout",
        "PT5M1S",
    ])?;
    let mut lines = Vec::new();
    let res = execute_plan_with_ports(
        &opts,
        AppDstSpawner {
            model: model.clone(),
            world: Arc::clone(&world),
            clock: Arc::clone(&clock),
        },
        clock.as_ref(),
        &temp,
        &drain,
        &interrupt,
        |line| lines.push(observed(&clock, line)),
    );
    if !matches!(&res, Err(AppError::InvalidConfig { field: "run-plan", detail }) if detail.contains("retry limit"))
        || !lines.iter().any(|(_, line)| {
            line.contains("worker stopped at the hard limit (--task-timeout PT5M1S)")
        })
    {
        return Err(format!("seed {seed}: missing hard timeout diagnostic: {res:?}"));
    }
    verify_plan_trace(
        model,
        &initial_context_item(plan_path),
        &lines,
        &DurableJobHints::default(),
        None,
    )?;
    if let Ok(guard) = world.lock() {
        if guard.timings.len() != 3 {
            return Err(format!("expected 3 dispatches, got {}", guard.timings.len()));
        }
        for ((_, start, stop, hanging), due) in guard.timings.iter().zip([0, 331_000, 752_000]) {
            if !hanging || *start != due || *stop != Some(due + 301_000) {
                return Err(format!(
                    "expected start at {due} and timeout after 301s: {start}..{stop:?}"
                ));
            }
        }
    }
    if drain.total_wait_count() == 0 {
        return Err("virtual drain waits must advance SimClock".to_owned());
    }
    Ok(())
}

fn run_durable_deadline_crash_subtrack(
    seed: u64,
    scratch: &ScratchDir,
    plan_path: &Path,
    mut model: PlanModel,
) -> Result<(), String> {
    let plan_str = plan_path.to_str().ok_or("non-utf8 plan")?;
    let state_b = scratch.path().join("state-b");
    let state_b_str = state_b.to_str().ok_or("non-utf8 state-b")?;
    let clock_b = Arc::new(ManualClock::at_epoch(
        MonotonicInstant::ZERO,
        EpochMillis::from_millis(1_700_000_000_000 + seed * 10_000),
    ));
    let drain_b = SimDrainWaitPort::with_clock(Arc::clone(&clock_b));
    let temp_b = SimTempIdPort::new(scratch.path(), NonZeroU32::MIN);
    let interrupt = AtomicBool::new(false);
    model.tasks[0].expected = ExpectedTaskOutcome::Succeed;
    let world_b = Arc::new(Mutex::new(AppWorldState {
        hang_task: Some("T-HANG".to_owned()),
        hang_first_attempt_only: true,
        ..Default::default()
    }));
    let opts_b = parse_run_plan_opts(&[
        "run-plan",
        plan_str,
        "--state-dir",
        state_b_str,
        "--task-timeout",
        "PT5M",
    ])?;
    let crashed = run_until_simulated_crash(|| {
        execute_plan_with_ports(
            &opts_b,
            AppDstSpawner {
                model: model.clone(),
                world: Arc::clone(&world_b),
                clock: Arc::clone(&clock_b),
            },
            clock_b.as_ref(),
            &temp_b,
            &drain_b,
            &interrupt,
            |line| {
                if line.contains("\"job_running\"") {
                    simulate_crash();
                }
            },
        )
    });
    if crashed.is_ok() {
        return Err("expected simulated crash on job_running".to_owned());
    }

    let _ = clock_b.advance(Duration::from_secs(400));
    let resume_b =
        parse_run_plan_opts(&["run-plan", plan_str, "--state-dir", state_b_str, "--resume"])?;
    let in_doubt_res = execute_plan_with_ports(
        &resume_b,
        AppDstSpawner {
            model: model.clone(),
            world: Arc::clone(&world_b),
            clock: Arc::clone(&clock_b),
        },
        clock_b.as_ref(),
        &temp_b,
        &drain_b,
        &interrupt,
        |_| {},
    );
    if !matches!(in_doubt_res, Err(AppError::JobsInDoubt(_))) {
        return Err(format!("resume past durable deadline must end JobsInDoubt: {in_doubt_res:?}"));
    }

    let _reconciled = run_reconcile_command(state_b_str, clock_b.as_ref(), &temp_b, &drain_b)?;
    let completed = execute_plan_with_ports(
        &resume_b,
        AppDstSpawner { model: model.clone(), world: world_b, clock: Arc::clone(&clock_b) },
        clock_b.as_ref(),
        &temp_b,
        &drain_b,
        &interrupt,
        |_| {},
    )
    .map_err(|e| format!("post-reconcile resume failed: {e}"))?;
    let final_ctx = extract_final_context(&completed)?;
    let expected = model.expected_ordered_context(&initial_context_item(plan_path));
    if final_ctx != expected {
        return Err(format!(
            "post-reconcile context mismatch: expected {expected:?}, got {final_ctx:?}"
        ));
    }
    Ok(())
}

/// Virtual-clock deadline and durable-deadline crash-recovery track:
/// - Hanging tasks never time out before the configured timeout bound, never succeed,
///   and fail with `timed_out`.
/// - Crashing mid-flight and advancing `SimClock` past the durable deadline forces
///   `run-plan --resume` to report `JobsInDoubt`, which reconciles and finishes cleanly.
///
/// Bound to `spec/features/app.feature` (`@APP-22`).
#[test]
fn app_virtual_clock_deadline_and_crash_recovery_track() {
    for seed in 1u64..=3 {
        let scratch = ScratchDir::new(&format!("clock-{seed}"));
        assert!(scratch.is_ok());
        let Ok(scratch) = scratch else {
            return;
        };
        let plan_path = scratch.path().join("plan.yaml");
        let model = PlanModel {
            tasks: vec![
                PlanTaskSpec {
                    id: "T-HANG".to_owned(),
                    deps: vec![],
                    expected: ExpectedTaskOutcome::Timeout,
                    answer_delta: "hang-ans".to_owned(),
                    splice_child_delta: None,
                },
                PlanTaskSpec {
                    id: "T-AFTER".to_owned(),
                    deps: vec!["T-HANG".to_owned()],
                    expected: ExpectedTaskOutcome::Succeed,
                    answer_delta: "after-ans".to_owned(),
                    splice_child_delta: None,
                },
            ],
        };
        assert!(fs::write(&plan_path, model.render_yaml()).is_ok());
        assert_eq!(run_live_timeout_subtrack(seed, &scratch, &plan_path, &model), Ok(()));
        assert_eq!(run_durable_deadline_crash_subtrack(seed, &scratch, &plan_path, model), Ok(()));
    }
}

fn read_event_log_ids(state_dir: &Path) -> Result<BTreeSet<String>, String> {
    let path = state_dir.join(symbiote_runtime::EVENT_LOG_FILE_NAME);
    if !path.exists() {
        return Ok(BTreeSet::new());
    }
    let text = fs::read_to_string(&path).map_err(|e| format!("read event_log: {e}"))?;
    let whole = text.rfind('\n').map_or("", |end| &text[..=end]);
    let mut ids = BTreeSet::new();
    for line in whole.lines() {
        let rec: Value = serde_json::from_str(line).map_err(|e| format!("parse event_log: {e}"))?;
        if let (Some(producer), Some(seq)) =
            (rec["event"]["id"]["producer"].as_u64(), rec["event"]["id"]["seq"].as_u64())
        {
            let _ = ids.insert(format!("{producer}:{seq}"));
        }
    }
    Ok(ids)
}

struct PowerCrashExpectation<'a> {
    scratch_root: &'a Path,
    plan_str: &'a str,
    model: &'a PlanModel,
    printed_event_ids: &'a [String],
    live_ctx: &'a [String],
}

fn verify_app_power_crash_snapshot(
    idx: usize,
    crash: &symbiote_sim::PowerCrash,
    expected: &PowerCrashExpectation<'_>,
    ports: &AppDstPorts,
) -> Result<(), String> {
    let crash_root = expected.scratch_root.join(format!("crash-{idx}"));
    crash.write_to(&crash_root).map_err(|e| format!("write crash {idx}: {e}"))?;
    let crash_state = crash_root.join("state");
    if !crash_state.is_dir() {
        if crash.acknowledged() > 0 {
            return Err(format!(
                "crash {idx}: acknowledged {} facts but state dir missing",
                crash.acknowledged()
            ));
        }
        return Ok(());
    }
    let logged_ids = read_event_log_ids(&crash_state)?;
    for expected_eid in &expected.printed_event_ids[..crash.acknowledged()] {
        if !logged_ids.contains(expected_eid) {
            return Err(format!(
                "crash {idx}: printed fact {expected_eid} lost from event_log.jsonl"
            ));
        }
    }
    let crash_state_str = crash_state.to_str().ok_or("non-utf8 crash state")?;
    let status_opt = parse_run_plan_opts(&[
        "run-plan",
        expected.plan_str,
        "--state-dir",
        crash_state_str,
        "--catalog",
        "starter",
        "--resume",
    ])?;
    let status = inspect_session_status(&status_opt.state_dir.clone().ok_or("state")?)
        .map_err(|e| format!("crash {idx} status failed: {e}"))?;
    if status.disposition == StatusDisposition::Corrupt {
        return Err(format!("crash {idx}: legal post-power-loss disk reported Corrupt"));
    }
    if crash.acknowledged() == 0 && logged_ids.is_empty() {
        if status.disposition != StatusDisposition::NotStarted
            || status.session_id.is_some()
            || status.accepted_events.as_usize() != 0
        {
            return Err(format!(
                "crash {idx}: crash with zero logged events reported disposition={:?} session_id={:?} accepted={}; expected NotStarted",
                status.disposition,
                status.session_id,
                status.accepted_events.as_usize(),
            ));
        }
        let has_event_log = crash_state.join(symbiote_runtime::EVENT_LOG_FILE_NAME).exists();
        if has_event_log == (status.event_log_tail_health == EventLogTailHealth::Missing) {
            return Err(format!(
                "crash {idx}: event_log_tail_health {:?} disagreed with event_log.jsonl presence ({has_event_log})",
                status.event_log_tail_health,
            ));
        }
        return Ok(());
    }
    let _prov_exists = crash_state.join(PROVENANCE_LOG_FILE_NAME).exists();
    let rec_temp = SimTempIdPort::new(&crash_root, NonZeroU32::MIN);
    let resumed = reconcile_and_resume_after_crash(
        &format!("crash {idx}"),
        &status,
        || {
            let rec_world = Arc::new(Mutex::new(AppWorldState::default()));
            execute_plan_with_ports(
                &status_opt,
                AppDstSpawner {
                    model: expected.model.clone(),
                    world: Arc::clone(&rec_world),
                    clock: Arc::clone(&ports.clock),
                },
                ports.clock.as_ref(),
                &rec_temp,
                &ports.drain_wait,
                &ports.interrupt,
                |_| {},
            )
        },
        || {
            run_reconcile_command(
                crash_state_str,
                ports.clock.as_ref(),
                &rec_temp,
                &ports.drain_wait,
            )
        },
    )?;
    let resumed_ctx = extract_final_context(&resumed)?;
    if resumed_ctx != expected.live_ctx {
        return Err(format!(
            "crash {idx}: resumed context {resumed_ctx:?} != live context {:?}",
            expected.live_ctx
        ));
    }
    Ok(())
}

fn run_app_power_loss_seed(seed: u64) -> Result<(), String> {
    let scratch = ScratchDir::new(&format!("app-power-{seed}"))?;
    let live_root = scratch.path().join("live");
    fs::create_dir(&live_root).map_err(|e| format!("mkdir live: {e}"))?;
    let plan_path = scratch.path().join("plan.yaml");
    let model = build_seeded_plan(seed, true);
    fs::write(&plan_path, model.render_yaml()).map_err(|e| format!("write plan: {e}"))?;
    let plan_str = plan_path.to_str().ok_or("non-utf8 plan")?;

    let order = if seed.is_multiple_of(2) { DirOrder::Posix } else { DirOrder::Journaled };
    let recorder = PowerRecorder::with_order(&live_root, order, seed, 4)
        .map_err(|e| format!("PowerRecorder: {e}"))?;

    let state_dir = live_root.join("state");
    let state_str = state_dir.to_str().ok_or("non-utf8 state")?;
    let ports = AppDstPorts::new(&live_root, 1_700_000_000_000 + seed * 1000);
    let opts = parse_run_plan_opts(&[
        "run-plan",
        plan_str,
        "--state-dir",
        state_str,
        "--catalog",
        "starter",
        "--capacity",
        "2",
    ])?;
    let world = Arc::new(Mutex::new(AppWorldState::default()));
    let mut printed_event_ids: Vec<String> = Vec::new();
    let mut live_lines = Vec::new();

    let live_out = recorder
        .run(|| {
            execute_plan_with_ports(
                &opts,
                AppDstSpawner {
                    model: model.clone(),
                    world: Arc::clone(&world),
                    clock: Arc::clone(&ports.clock),
                },
                ports.clock.as_ref(),
                &ports.temp_id,
                &ports.drain_wait,
                &ports.interrupt,
                |line| {
                    live_lines.push(observed(&ports.clock, line));
                    if let Ok(val) = serde_json::from_str::<Value>(line)
                        && let Some(eid) = val["event_id"].as_str()
                    {
                        printed_event_ids.push(eid.to_owned());
                        recorder.acknowledge(printed_event_ids.len());
                    }
                },
            )
        })
        .map_err(|e| format!("live power run failed: {e}"))?;
    let live_ctx = extract_final_context(&live_out)?;
    verify_plan_trace(
        &model,
        &initial_context_item(&plan_path),
        &live_lines,
        &DurableJobHints::default(),
        Some(&live_ctx),
    )?;

    let crashes = recorder.crashes().map_err(|e| format!("crashes: {e}"))?;
    if crashes.is_empty() {
        return Err("expected at least one sampled power crash".to_owned());
    }
    let expected = PowerCrashExpectation {
        scratch_root: scratch.path(),
        plan_str,
        model: &model,
        printed_event_ids: &printed_event_ids,
        live_ctx: &live_ctx,
    };
    for (idx, crash) in crashes.iter().enumerate() {
        verify_app_power_crash_snapshot(idx, crash, &expected, &ports)?;
    }
    Ok(())
}

/// Regression seeds (`14`, `26`, `32`) where power loss before the first persisted
/// event leaves an empty state directory or only an empty `contexts.jsonl`.
///
/// Bound to `spec/features/app.feature` (`@APP-43`).
#[cfg(unix)]
#[test]
fn app_power_loss_unstarted_session_seeds_report_not_started() {
    for seed in [14u64, 26, 32] {
        let res = run_app_power_loss_seed(seed);
        assert!(res.is_ok(), "app power-loss unstarted regression seed {seed} failed: {res:?}");
    }
}

mod seed_window {
    use std::env;
    use std::path::Path;

    use symbiote_runtime::SystemClock;
    use symbiote_sim::{DST_RECEIPT_DIR_ENV, run_seed_window_track_with_env};

    use super::{
        resume_settings, run_app_crash_and_resume_seed, run_app_power_loss_seed, signal_drain,
        state_damage,
    };

    /// Print a failure on its own lines because `assert_eq!` escapes line breaks.
    fn report(failure: String) -> String {
        eprintln!("{failure}");
        failure
    }

    fn run_track(
        track: &str,
        check: impl Fn(u64, usize) -> Result<(), String> + Sync,
    ) -> Result<(), String> {
        let clock = SystemClock::new();
        let receipt_dir = env::var_os(DST_RECEIPT_DIR_ENV);
        run_seed_window_track_with_env(
            |name| env::var(name),
            receipt_dir.as_deref().map(Path::new),
            track,
            &clock,
            check,
            |_| Ok(()),
        )
    }

    /// Seed-window in-process application crash, `sym status`, `sym reconcile`,
    /// and `run-plan --resume` track driven by the shared DST seed window.
    ///
    /// Bound to `spec/features/app.feature` (`@APP-22`, `@APP-44`).
    #[test]
    fn app_crash_and_resume() {
        let result =
            run_track("app_crash_and_resume", |seed, _| run_app_crash_and_resume_seed(seed));
        assert_eq!(result.map_err(report), Ok(()));
    }

    /// Seed-window application power-loss crash-recovery track over
    /// `plan_bindings.json`, `provenance.jsonl`, `artifacts/`, `event_log.jsonl`,
    /// and `context_log.jsonl` using `PowerRecorder` (`sync_probe`), `SimClock`,
    /// `SimTempIdPort`, and `SimDrainWaitPort`.
    ///
    /// Bound to `spec/features/app.feature` (`@APP-36`, `@APP-44`).
    #[cfg(unix)]
    #[test]
    fn app_power_loss() {
        let result = run_track("app_power_loss", |seed, _| run_app_power_loss_seed(seed));
        assert_eq!(result.map_err(report), Ok(()));
    }

    /// Seed-window track of `run-plan --resume` with other settings and older bindings files.
    ///
    /// Bound to `spec/features/app.feature` (`@APP-44`, `@APP-45`).
    #[test]
    fn app_resume_settings() {
        let result = run_track("app_resume_settings", |seed, _| resume_settings::check_seed(seed));
        assert_eq!(result.map_err(report), Ok(()));
    }

    /// Seed-window track of `run-plan` that gets a signal to stop, and may be killed after it.
    ///
    /// Bound to `spec/features/app.feature` (`@APP-44`, `@APP-48`).
    #[test]
    fn app_signal_drain() {
        let result = run_track("app_signal_drain", |seed, _| signal_drain::check_seed(seed));
        assert_eq!(result.map_err(report), Ok(()));
    }

    /// Seed-window track of `sym status`, a resume and `sym reconcile` over one damaged file.
    ///
    /// Bound to `spec/features/app.feature` (`@APP-44`, `@APP-46`).
    #[test]
    fn app_state_damage() {
        let result = run_track("app_state_damage", |seed, _| state_damage::check_seed(seed));
        assert_eq!(result.map_err(report), Ok(()));
    }

    /// Seed-window track of one session through many process crashes and power losses.
    ///
    /// Bound to `spec/features/app.feature` (`@APP-44`, `@APP-47`).
    #[cfg(unix)]
    #[test]
    fn app_long_history() {
        let result = run_track("app_long_history", |seed, _| super::long_history::check_seed(seed));
        assert_eq!(result.map_err(report), Ok(()));
    }

    mod requested_window {
        use std::num::{NonZeroU8, NonZeroU32};
        use std::process::Command;
        use std::{env, fs};

        use symbiote_runtime::ManualClock;
        use symbiote_sim::{
            DST_CONFLUENCE_TRIALS_ENV, DST_RECEIPT_DIR_ENV, DST_SEED_COUNT_ENV, DST_START_SEED_ENV,
            RequestedSeedWindow, SeedWindowFailures, run_seed_window_track_with_env,
        };

        /// Negative control: an app-track defect reachable only inside the requested
        /// seed window fails with the exact failing seed, track name, and replay
        /// command, writes a failed-status receipt after finishing the window, and
        /// passes when the window excludes that seed.
        ///
        /// Bound to `spec/features/app.feature` (`@APP-44`).
        #[test]
        fn app_seed_window_negative_control_catches_in_window_defect() {
            let clock = ManualClock::new();
            let window = RequestedSeedWindow::try_new(
                5000,
                NonZeroU32::MIN.saturating_add(4),
                NonZeroU8::MIN.saturating_add(1),
            );
            assert!(window.is_ok());
            let Ok(in_window) = window else {
                return;
            };
            let defect = |seed: u64, _: usize| {
                if seed == 5003 { Err("planted app defect".to_owned()) } else { Ok(()) }
            };
            let failed = in_window.run_seeds("app_crash_and_resume", &clock, defect);
            assert_eq!(failed.executed, 5);
            assert_eq!(failed.failed_seeds, 1);
            assert!(failed.lines.first().is_some_and(|line| {
                line.starts_with(
                    "DST-FAILURE track=app_crash_and_resume seed=5003 trials=2 repeats=true ",
                ) && line.contains(
                    "replay=\"cargo xtask dst --profile bounded --start-seed 5003 --seeds 1 --trials 2 --filter 'test(=seed_window::app_crash_and_resume)'\"",
                ) && line.ends_with("error=planted app defect")
            }));

            let dir = env::temp_dir().join(format!("symbiote-app-dst-fail-{}", std::process::id()));
            drop(fs::remove_dir_all(&dir));
            assert!(fs::create_dir_all(&dir).is_ok());
            let failed_track = run_seed_window_track_with_env(
                |name| match name {
                    DST_START_SEED_ENV => Ok("5000".to_owned()),
                    DST_SEED_COUNT_ENV => Ok("5".to_owned()),
                    DST_CONFLUENCE_TRIALS_ENV => Ok("2".to_owned()),
                    _ => Err(env::VarError::NotPresent),
                },
                Some(&dir),
                "app_crash_and_resume",
                &clock,
                defect,
                |_| Ok(()),
            );
            assert!(failed_track.is_err());
            assert_eq!(
                fs::read_to_string(dir.join("app_crash_and_resume.receipt")).ok(),
                Some("start_seed=5000 seeds=5 trials=2 elapsed_ms=0 status=failed\n".to_owned())
            );
            assert!(fs::remove_dir_all(&dir).is_ok());

            let outside_window = RequestedSeedWindow::try_new(
                5005,
                NonZeroU32::MIN.saturating_add(4),
                NonZeroU8::MIN.saturating_add(1),
            );
            assert!(outside_window.is_ok());
            if let Ok(outside) = outside_window {
                let clean = outside.run_seeds("app_crash_and_resume", &clock, defect);
                assert_eq!(
                    clean,
                    SeedWindowFailures { executed: 5, ..SeedWindowFailures::default() }
                );
            }
        }

        /// End-to-end child-process check proving `seed_window::app_crash_and_resume`
        /// reads `SYMBIOTE_DST_*` from the environment, rejects invalid windows before
        /// running, and writes a receipt with elapsed duration and status for the
        /// executed window.
        ///
        /// Bound to `spec/features/app.feature` (`@APP-44`).
        #[test]
        fn app_track_takes_its_window_from_the_environment() {
            let dir = env::temp_dir().join(format!("symbiote-app-dst-env-{}", std::process::id()));
            drop(fs::remove_dir_all(&dir));
            assert!(fs::create_dir_all(&dir).is_ok());
            let run = |count: &str| {
                env::current_exe().and_then(|exe| {
                    Command::new(exe)
                        .args(["--exact", "seed_window::app_crash_and_resume"])
                        .env(DST_START_SEED_ENV, "5000")
                        .env(DST_SEED_COUNT_ENV, count)
                        .env(DST_CONFLUENCE_TRIALS_ENV, "2")
                        .env(DST_RECEIPT_DIR_ENV, &dir)
                        .output()
                })
            };
            let rejected = run("0").map(|output| output.status.success());
            let unwritten = fs::read_dir(&dir).map(Iterator::count);
            let accepted = run("2").map(|output| output.status.success());
            let receipt = fs::read_to_string(dir.join("app_crash_and_resume.receipt"));
            assert!(fs::remove_dir_all(&dir).is_ok());
            assert_eq!((rejected.ok(), unwritten.ok()), (Some(false), Some(0)));
            assert_eq!(accepted.ok(), Some(true));
            assert!(receipt.as_ref().is_ok_and(|raw| {
                raw.trim_end()
                    .strip_prefix("start_seed=5000 seeds=2 trials=2 elapsed_ms=")
                    .and_then(|rest| rest.strip_suffix(" status=passed"))
                    .is_some_and(|ms| ms.parse::<u64>().is_ok())
            }));
        }
    }
}

/// Regression check for `T-BUG-APP-POWER-TRACK-SKIPS-RECONCILE`:
/// when a power-loss crash snapshot has `StatusDisposition::Active` and `--resume`
/// halts with `AppError::JobsInDoubt` naming only jobs that were in-flight in the
/// crash snapshot, the track reconciles once, resumes once more, and verifies the
/// final context matches the live run.
#[cfg(unix)]
#[test]
fn app_power_loss_track_reconciles_a_session_that_asks_for_it() {
    let halted = (5u64..=20).filter_map(|seed| run_app_power_loss_seed(seed).err()).find(|error| {
        error.contains("in-doubt job(s) requiring operator reconciliation")
            || error.contains("JobsInDoubt")
    });
    assert_eq!(halted, None, "the track did not reconcile a session that asked for it");
}

fn make_in_doubt_list(job_ids: &[u64]) -> Result<InDoubtJobList, String> {
    let mut items = Vec::with_capacity(job_ids.len());
    for &raw_id in job_ids {
        let non_zero = NonZeroU64::new(raw_id).ok_or_else(|| format!("zero JobId {raw_id}"))?;
        let job_id =
            JobId::try_new(non_zero).map_err(|e| format!("invalid JobId {raw_id}: {e}"))?;
        items.push(InDoubtJobSummary {
            job_id,
            scope_id: ScopeInstanceId::const_new::<1>(),
            transition_id: TransitionId::const_new::<1>(),
            task_id: None,
        });
    }
    InDoubtJobList::try_new(items).map_err(|e| format!("invalid InDoubtJobList: {e}"))
}

fn assert_resume_rejected(
    label: &str,
    already_reconciled: bool,
    in_flight: &BTreeSet<JobId>,
    err: &AppError,
    expected_resume_calls: u32,
    expected_reconcile_calls: u32,
) {
    let mut resume_calls = 0u32;
    let mut reconcile_calls = 0u32;
    let res: Result<&str, String> = resume_with_bounded_reconcile(
        label,
        already_reconciled,
        in_flight,
        || {
            resume_calls += 1;
            Err(err.clone())
        },
        || {
            reconcile_calls += 1;
            Ok(())
        },
    );
    assert!(res.is_err(), "{label}: expected failure, got {res:?}");
    assert_eq!(resume_calls, expected_resume_calls, "{label}: unexpected resume count");
    assert_eq!(reconcile_calls, expected_reconcile_calls, "{label}: unexpected reconcile count");
}

/// Negative-control tests proving `resume_with_bounded_reconcile` never excuses
/// an unexpected job ID in `JobsInDoubt`, an empty `JobsInDoubt` list, a second
/// `JobsInDoubt` stop after reconciling once, or a stop after pre-resume reconcile.
#[test]
fn app_resume_reconcile_guard_negative_controls_reject_wrong_or_repeated_stops()
-> Result<(), String> {
    assert!(can_become_in_doubt_on_resume(JobPhase::Submitted));
    assert!(can_become_in_doubt_on_resume(JobPhase::Running));
    assert!(can_become_in_doubt_on_resume(JobPhase::InDoubt));
    assert!(!can_become_in_doubt_on_resume(JobPhase::Created));
    assert!(!can_become_in_doubt_on_resume(JobPhase::CancelObserved));
    assert!(!can_become_in_doubt_on_resume(JobPhase::Succeeded));
    assert!(!can_become_in_doubt_on_resume(JobPhase::Failed));
    assert!(!can_become_in_doubt_on_resume(JobPhase::Cancelled));
    assert!(!can_become_in_doubt_on_resume(JobPhase::Retried));

    let in_flight: BTreeSet<JobId> = [JobId::const_new::<2>()].into_iter().collect();
    let valid_list = make_in_doubt_list(&[2])?;
    let wrong_list = make_in_doubt_list(&[99])?;
    let mixed_list = make_in_doubt_list(&[2, 99])?;
    let empty_list = make_in_doubt_list(&[])?;

    // 1. Positive control: valid single JobsInDoubt naming an in-flight snapshot job
    // reconciles once and resumes once to succeed.
    let mut resume_calls = 0u32;
    let mut reconcile_calls = 0u32;
    let ok_res = resume_with_bounded_reconcile(
        "positive",
        false,
        &in_flight,
        || {
            resume_calls += 1;
            if resume_calls == 1 {
                Err(AppError::JobsInDoubt(valid_list.clone()))
            } else {
                Ok("completed")
            }
        },
        || {
            reconcile_calls += 1;
            Ok(())
        },
    );
    assert_eq!(ok_res, Ok("completed"));
    assert_eq!(resume_calls, 2);
    assert_eq!(reconcile_calls, 1);

    // 2. Unexpected, mixed, or empty job lists fail without reconciling.
    assert_resume_rejected(
        "wrong-job",
        false,
        &in_flight,
        &AppError::JobsInDoubt(wrong_list),
        1,
        0,
    );
    assert_resume_rejected(
        "mixed-job",
        false,
        &in_flight,
        &AppError::JobsInDoubt(mixed_list),
        1,
        0,
    );
    assert_resume_rejected(
        "empty-list",
        false,
        &in_flight,
        &AppError::JobsInDoubt(empty_list),
        1,
        0,
    );

    // 3. A second JobsInDoubt stop after reconciling once fails without a second reconcile.
    assert_resume_rejected(
        "second-stop",
        false,
        &in_flight,
        &AppError::JobsInDoubt(valid_list.clone()),
        2,
        1,
    );

    // 4. JobsInDoubt after pre-resume reconciliation already ran fails without reconciling again.
    assert_resume_rejected(
        "already-reconciled",
        true,
        &in_flight,
        &AppError::JobsInDoubt(valid_list),
        1,
        0,
    );

    // 5. Non-JobsInDoubt errors fail directly without reconciling.
    assert_resume_rejected(
        "other-error",
        false,
        &in_flight,
        &AppError::SessionHalted(HaltKind::Stuck),
        1,
        0,
    );
    Ok(())
}
