//! Persisted-shape and CLI JSON output snapshot tests locking durable
//! `FormatVersion` 3 `plan_bindings.json` and `CliOutputFormatVersion` 1 CLI JSON schemas.
//!
//! Any addition, removal, or rename of serialized `PlanBindings`, `PlanBinding`,
//! or top-level CLI JSON fields fails these tests loudly until the owning
//! version discriminator is bumped and the snapshot updated.

#![forbid(unsafe_code)]
#![expect(
    clippy::disallowed_methods,
    reason = "tests exercise real OS clocks, threads, or subprocess fixtures"
)]

#[path = "../support/worker_wait.rs"]
mod worker_wait;

use core::str::FromStr;
use std::collections::BTreeSet;
use std::fs;
use std::sync::Arc;

use serde_json::{Value, json};
use symbiote::{
    CatalogMode, CliOutputFormatVersion, CliProviderChoice, ExecutionMode, MaxBlockedPolls,
    MaxTicks, OutputFormat, PlanCapacity, PlanExecutionOutput, PlanFilterMode, PlanPath,
    PollIntervalMs, ProviderChoice, ReconcileEvidence, ReconcileResolution, ReconcileSummary,
    ReconciledJobEntry, ReconciledJobList, ResumeMode, RunPlanOptions, ScopeRollupList,
    SessionSummary, StateDirPath, StatusDisposition, execute_plan_with_spawner_and_clock,
    format_plan_dry_run, format_plan_run_summary, format_provider_schema, format_reconcile_summary,
    format_session_status, format_session_summary, inspect_session_status,
};
#[cfg(feature = "sim")]
use symbiote::{format_demo_report, format_dst_reports};
use symbiote_adapter_cli::{CliExecutionMode, FakeProcessRunner, ThreadedProcessSpawner};
use symbiote_atlas::ModelName;
use symbiote_context::Context;
use symbiote_event_log::EventId;
use symbiote_kernel::{JobId, SessionId};
use symbiote_runtime::{FormatVersion, ManualClock};
use symbiote_scheduler::Capacity;
#[cfg(feature = "sim")]
use symbiote_sim::{FaultProfile, SimSeed, run_hierarchical_splice_demo, run_seed_sweep};

fn sorted_object_keys(value: &Value) -> Vec<String> {
    let mut keys: Vec<String> =
        value.as_object().map_or_default(|map| map.keys().cloned().collect());
    keys.sort();
    keys
}

fn run_diamond_plan_for_snapshot(dir: &std::path::Path) -> Option<std::path::PathBuf> {
    let left_dir = dir.join("wt-left");
    let right_dir = dir.join("wt-right");
    fs::create_dir_all(&left_dir).ok()?;
    fs::create_dir_all(&right_dir).ok()?;
    let left_str = fs::canonicalize(&left_dir).ok()?.to_str()?.to_owned();
    let right_str = fs::canonicalize(&right_dir).ok()?.to_str()?.to_owned();

    // Two parallel roots force PlanFork, Task, and PlanJoin bindings to all serialize.
    let plan_file = dir.join("plan.yaml");
    fs::write(
        &plan_file,
        format!(
            "tasks:\n\
             \x20 - id: T-A\n\
             \x20   title: Branch A\n\
             \x20   description: Snapshot A\n\
             \x20   status: pending\n\
             \x20   git_branch: feat/a\n\
             \x20   git_worktree_path: {left_str}\n\
             \x20 - id: T-B\n\
             \x20   title: Branch B\n\
             \x20   description: Snapshot B\n\
             \x20   status: pending\n\
             \x20   git_branch: feat/b\n\
             \x20   git_worktree_path: {right_str}\n"
        ),
    )
    .ok()?;

    let state_path = dir.join("state");
    let state_dir = StateDirPath::try_new(state_path.to_str()?.to_owned()).ok()?;
    let opts = RunPlanOptions {
        plan_path: PlanPath::try_new(plan_file.to_str()?.to_owned()).ok()?,
        provider: CliProviderChoice::Codex,
        model: Some(ModelName::try_new("gpt-5".to_owned()).ok()?),
        worker_mode: CliExecutionMode::ReadOnly,
        env_passthrough: symbiote::CliEnvPassthrough::empty(),
        catalog: CatalogMode::None,
        filter: PlanFilterMode::All,
        capacity: PlanCapacity::Explicit(Capacity::const_new::<2>()),
        max_ticks: MaxTicks::const_new::<64>(),
        poll_ms: PollIntervalMs::const_new::<1>(),
        max_blocked_polls: MaxBlockedPolls::const_new::<200>(),
        execution_mode: ExecutionMode::Execute,
        state_dir: Some(state_dir),
        resume: ResumeMode::Fresh,
        task_timeout: None,
        liveness_timeout_secs: None,
        build_cache: symbiote_adapter_cli::SharedBuildCacheMode::Disabled,
        gate_config: None,
        format: OutputFormat::Json,
    };

    let mut runner = FakeProcessRunner::new();
    for note in ["done-a", "done-b"] {
        runner.push_stdout(
            json!({
                "type": "item.completed",
                "item": {
                    "type": "agent_message",
                    "text": json!({ "outcome": 1, "context_delta": [note] }).to_string()
                }
            })
            .to_string(),
        );
    }

    let (spawner, sleep) = worker_wait::tracked_threaded_spawner(runner);
    let out = execute_plan_with_spawner_and_clock(
        &opts,
        spawner,
        Arc::new(ManualClock::new()),
        sleep,
        |_| {},
    );
    assert!(
        matches!(out, Ok(PlanExecutionOutput::Executed(_))),
        "snapshot diamond plan run failed: {out:?}"
    );
    Some(state_path.join("plan_bindings.json"))
}

#[test]
fn plan_bindings_persisted_shape_snapshot() {
    let checked = (|| -> Option<()> {
        assert_eq!(FormatVersion::CURRENT.as_u8(), 3);

        let dir = std::env::temp_dir()
            .join(format!("symbiote-snapshot-plan-bindings-{}", std::process::id()));
        drop(fs::remove_dir_all(&dir));
        let bindings_path = run_diamond_plan_for_snapshot(&dir)?;

        let persisted: Value = serde_json::from_slice(&fs::read(bindings_path).ok()?).ok()?;
        assert_eq!(
            sorted_object_keys(&persisted),
            vec![
                "base_dir",
                "bindings",
                "capacity",
                "catalog",
                "filter",
                "format_version",
                "model",
                "provider",
                "task_timeout_secs",
                "worker_mode",
            ]
        );
        assert_eq!(persisted["format_version"], Value::from(FormatVersion::CURRENT.as_u8()));

        let bindings = persisted["bindings"].as_array()?;
        let mut kinds = BTreeSet::new();
        for binding in bindings {
            assert_eq!(
                sorted_object_keys(binding),
                vec![
                    "capability_id",
                    "description",
                    "git_branch",
                    "kind",
                    "task_id",
                    "title",
                    "transition_id",
                    "working_dir",
                ]
            );
            let _ = kinds.insert(binding["kind"].as_str()?.to_owned());
        }
        assert_eq!(
            kinds,
            BTreeSet::from(["plan_fork".to_owned(), "plan_join".to_owned(), "task".to_owned()])
        );

        drop(fs::remove_dir_all(&dir));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

fn assert_demo_dst_run_json_shapes(expected_version: &Value) -> Option<()> {
    #[cfg(feature = "sim")]
    {
        let demo_rep = run_hierarchical_splice_demo(1, FaultProfile::clean()).ok()?;
        let demo_val: Value =
            serde_json::from_str(&format_demo_report(&demo_rep, OutputFormat::Json)).ok()?;
        assert_eq!(&demo_val["format_version"], expected_version);
        assert_eq!(
            sorted_object_keys(&demo_val),
            vec![
                "accepted_events",
                "cancel_races_tested",
                "confluence_trials_passed",
                "crashes_recovered",
                "final_context",
                "format_version",
                "rejected_events",
                "retries_executed",
                "scope_rollup",
                "seed",
                "splices_admitted",
                "splices_rejected",
                "store_faults_recovered",
                "ticks",
            ]
        );

        let sweep = run_seed_sweep(1, 2, FaultProfile::clean()).ok()?;
        let dst_val: Value =
            serde_json::from_str(&format_dst_reports(SimSeed::new(1), &sweep, OutputFormat::Json))
                .ok()?;
        assert_eq!(&dst_val["format_version"], expected_version);
        assert_eq!(
            sorted_object_keys(&dst_val),
            vec![
                "format_version",
                "oracle_failures",
                "reports",
                "seeds_executed",
                "start_seed",
                "total_accepted_events",
                "total_cancel_races_tested",
                "total_confluence_trials_passed",
                "total_crashes_recovered",
                "total_rejected_events",
                "total_retries_executed",
                "total_splices_admitted",
                "total_splices_rejected",
                "total_store_faults_recovered",
                "total_ticks",
            ]
        );
    }

    let run_summary = SessionSummary {
        provider: ProviderChoice::Agy,
        ticks: MaxTicks::const_new::<4>(),
        accepted_events: symbiote::EventCount::const_new::<5>(),
        rejected_events: symbiote::EventCount::const_new::<0>(),
        splices_admitted: symbiote::EventCount::const_new::<0>(),
        final_context: Context::try_new(vec!["done".to_owned()]).ok()?,
        scope_rollup: ScopeRollupList::empty(),
    };
    let run_val: Value =
        serde_json::from_str(&format_session_summary(&run_summary, OutputFormat::Json)).ok()?;
    assert_eq!(&run_val["format_version"], expected_version);
    assert_eq!(
        sorted_object_keys(&run_val),
        vec![
            "accepted_events",
            "final_context",
            "format_version",
            "provider",
            "rejected_events",
            "scope_rollup",
            "splices_admitted",
            "ticks",
        ]
    );
    Some(())
}

fn assert_plan_dry_run_shape(dir: &std::path::Path, expected_version: &Value) -> Option<PlanPath> {
    let dry_opts = RunPlanOptions {
        plan_path: PlanPath::try_new(dir.join("plan.yaml").to_str()?.to_owned()).ok()?,
        provider: CliProviderChoice::Codex,
        model: None,
        worker_mode: CliExecutionMode::ReadOnly,
        env_passthrough: symbiote::CliEnvPassthrough::empty(),
        catalog: CatalogMode::None,
        filter: PlanFilterMode::All,
        capacity: PlanCapacity::Explicit(Capacity::const_new::<2>()),
        max_ticks: MaxTicks::const_new::<64>(),
        poll_ms: PollIntervalMs::const_new::<1>(),
        max_blocked_polls: MaxBlockedPolls::const_new::<200>(),
        execution_mode: ExecutionMode::DryRun,
        state_dir: None,
        resume: ResumeMode::Fresh,
        task_timeout: None,
        liveness_timeout_secs: None,
        build_cache: symbiote_adapter_cli::SharedBuildCacheMode::Disabled,
        gate_config: None,
        format: OutputFormat::Json,
    };
    let PlanExecutionOutput::DryRun(dry_summary) = execute_plan_with_spawner_and_clock(
        &dry_opts,
        ThreadedProcessSpawner::new(FakeProcessRunner::new()),
        Arc::new(ManualClock::new()),
        |_| {},
        |_| {},
    )
    .ok()?
    else {
        return None;
    };
    let dry_val: Value =
        serde_json::from_str(&format_plan_dry_run(&dry_summary, OutputFormat::Json)).ok()?;
    assert_eq!(&dry_val["format_version"], expected_version);
    assert_eq!(
        sorted_object_keys(&dry_val),
        vec![
            "capacity",
            "filter",
            "format_version",
            "has_plan_fork",
            "has_plan_join",
            "mode",
            "place_count",
            "plan_path",
            "provider",
            "steps",
            "task_count",
            "task_soft_limit",
            "task_timeout",
            "transition_count",
            "worker_mode",
        ]
    );

    Some(dry_opts.plan_path)
}

fn assert_plan_json_shapes(
    dir: &std::path::Path,
    state_dir: &StateDirPath,
    expected_version: &Value,
) -> Option<()> {
    let plan_run_summary = symbiote::PlanRunSummary {
        plan_path: assert_plan_dry_run_shape(dir, expected_version)?,
        provider: CliProviderChoice::Codex,
        worker_mode: CliExecutionMode::ReadOnly,
        filter: PlanFilterMode::All,
        capacity: Capacity::const_new::<2>(),
        resume: ResumeMode::Fresh,
        state_dir: Some(state_dir.clone()),
        session_id: SessionId::const_new::<1>(),
        ticks: symbiote::EventCount::const_new::<5>(),
        blocked_polls: symbiote::BlockedPollCount::const_new::<0>(),
        accepted_events: symbiote::EventCount::const_new::<6>(),
        rejected_events: symbiote::EventCount::const_new::<0>(),
        splices_admitted: symbiote::EventCount::const_new::<0>(),
        task_count: symbiote::EventCount::const_new::<2>(),
        final_context: Context::try_new(vec!["done".to_owned()]).ok()?,
        scope_rollup: ScopeRollupList::empty(),
    };
    let plan_run_val: Value =
        serde_json::from_str(&format_plan_run_summary(&plan_run_summary, OutputFormat::Json))
            .ok()?;
    assert_eq!(&plan_run_val["format_version"], expected_version);
    assert_eq!(
        sorted_object_keys(&plan_run_val),
        vec![
            "accepted_events",
            "blocked_polls",
            "capacity",
            "filter",
            "final_context",
            "format_version",
            "mode",
            "plan_path",
            "provider",
            "rejected_events",
            "resume",
            "scope_rollup",
            "session_id",
            "splices_admitted",
            "state_dir",
            "task_count",
            "ticks",
            "worker_mode",
        ]
    );
    Some(())
}

#[test]
fn cli_output_json_shape_snapshot() {
    let checked = (|| -> Option<()> {
        let expected_version = Value::from(CliOutputFormatVersion::CURRENT.as_u8());
        assert_eq!(expected_version, Value::from(1));
        assert_demo_dst_run_json_shapes(&expected_version)?;

        let dir = std::env::temp_dir()
            .join(format!("symbiote-snapshot-cli-output-{}", std::process::id()));
        drop(fs::remove_dir_all(&dir));
        let bindings_path = run_diamond_plan_for_snapshot(&dir)?;
        let state_path = bindings_path.parent()?;
        let state_dir = StateDirPath::try_new(state_path.to_str()?.to_owned()).ok()?;
        let status = inspect_session_status(&state_dir).ok()?;
        let status_val: Value =
            serde_json::from_str(&format_session_status(&status, OutputFormat::Json)).ok()?;
        assert_eq!(status_val["format_version"], expected_version);
        assert_eq!(
            sorted_object_keys(&status_val),
            vec![
                "accepted_events",
                "admission_count",
                "context_log_tail_health",
                "context_status",
                "context_warning",
                "disposition",
                "event_log_tail_health",
                "final_context",
                "format_version",
                "jobs",
                "provenance_log_tail_health",
                "rejected_events",
                "scope_rollup",
                "session_id",
                "state_dir",
            ]
        );

        assert_plan_json_shapes(&dir, &state_dir, &expected_version)?;

        let reconcile_summary = ReconcileSummary {
            state_dir,
            session_id: SessionId::const_new::<1>(),
            evidence: ReconcileEvidence::from_str("operator confirmed exit").ok()?,
            reconciled_jobs: ReconciledJobList::try_new(vec![ReconciledJobEntry {
                original_job: JobId::const_new::<1>(),
                resolution: ReconcileResolution::Cancelled {
                    cancelled_event: EventId::try_new(1, 7).ok()?,
                },
            }])
            .ok()?,
            remaining_in_doubt: symbiote::EventCount::const_new::<0>(),
            disposition: StatusDisposition::Active,
        };
        let rec_val: Value =
            serde_json::from_str(&format_reconcile_summary(&reconcile_summary, OutputFormat::Json))
                .ok()?;
        assert_eq!(rec_val["format_version"], expected_version);
        assert_eq!(
            sorted_object_keys(&rec_val),
            vec![
                "disposition",
                "evidence",
                "format_version",
                "reconciled_jobs",
                "remaining_in_doubt",
                "session_id",
                "state_dir",
            ]
        );

        let schema_val: Value = serde_json::from_str(&format_provider_schema()).ok()?;
        assert!(schema_val.get("format_version").is_none());

        drop(fs::remove_dir_all(&dir));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[cfg(feature = "sim")]
#[test]
fn sim_v1_golden_fixtures_match_canonical_formatter_outputs() {
    let checked = (|| -> Option<()> {
        let demo_rep = run_hierarchical_splice_demo(1, FaultProfile::clean()).ok()?;
        assert_eq!(
            format_demo_report(&demo_rep, OutputFormat::Json),
            include_str!("../fixtures/demo_output_v1.json").trim_end()
        );

        let dst_reports = run_seed_sweep(1, 2, FaultProfile::chaos()).ok()?;
        assert_eq!(
            format_dst_reports(SimSeed::new(1), &dst_reports, OutputFormat::Json),
            include_str!("../fixtures/dst_output_v1.json").trim_end()
        );
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn core_cli_v1_golden_fixtures_match_canonical_formatter_outputs() {
    let checked = (|| -> Option<()> {
        let single_scope = ScopeRollupList::try_new(vec![symbiote_kernel::ScopeRollup {
            scope_id: symbiote_kernel::ROOT_SCOPE_ID,
            parent: None,
            session_id: None,
            revision: symbiote_kernel::RevisionId::const_new::<1>(),
            open_jobs: 0,
            completed_jobs: 2,
            output_state: symbiote_kernel::ScopeOutputState::Returned,
            drain_state: symbiote_kernel::ScopeDrainState::Drained,
        }])
        .ok()?;
        let run_summary = SessionSummary {
            provider: ProviderChoice::Agy,
            ticks: MaxTicks::const_new::<4>(),
            accepted_events: symbiote::EventCount::const_new::<5>(),
            rejected_events: symbiote::EventCount::const_new::<0>(),
            splices_admitted: symbiote::EventCount::const_new::<0>(),
            final_context: Context::try_new(vec!["goal:golden".to_owned(), "done".to_owned()])
                .ok()?,
            scope_rollup: single_scope,
        };
        assert_eq!(
            format_session_summary(&run_summary, OutputFormat::Json),
            include_str!("../fixtures/run_output_v1.json").trim_end()
        );

        let golden_state_dir = StateDirPath::from_str(".symbiote/golden-session").ok()?;
        let reconcile_summary = ReconcileSummary {
            state_dir: golden_state_dir,
            session_id: SessionId::const_new::<1>(),
            evidence: ReconcileEvidence::from_str("operator confirmed exit").ok()?,
            reconciled_jobs: ReconciledJobList::try_new(vec![ReconciledJobEntry {
                original_job: JobId::const_new::<1>(),
                resolution: ReconcileResolution::Cancelled {
                    cancelled_event: EventId::try_new(1, 7).ok()?,
                },
            }])
            .ok()?,
            remaining_in_doubt: symbiote::EventCount::const_new::<0>(),
            disposition: StatusDisposition::Active,
        };
        assert_eq!(
            format_reconcile_summary(&reconcile_summary, OutputFormat::Json),
            include_str!("../fixtures/reconcile_output_v1.json").trim_end()
        );

        assert_eq!(
            symbiote::format_cli_error(
                &symbiote::AppError::MissingConfig("OPENRESPONSES_MODEL"),
                OutputFormat::Json,
            ),
            include_str!("../fixtures/cli_error_v1.json").trim_end()
        );

        let review_val: Value =
            serde_json::from_str(include_str!("../fixtures/review_output_v1.json")).ok()?;
        assert_eq!(
            review_val["format_version"],
            Value::from(CliOutputFormatVersion::CURRENT.as_u8())
        );
        assert_eq!(
            sorted_object_keys(&review_val),
            vec![
                "active_detector_count",
                "affected_crates",
                "base_commit_oid",
                "changed_files",
                "format_version",
                "hard_constraint_count",
                "head_commit_oid",
                "isolation",
                "loaded_rubrics",
                "mode",
                "omitted_affected_crates",
                "omitted_linked_tags",
                "output_log",
                "pack_id",
                "pack_schema_version",
                "pack_version",
                "rev_range",
                "signal_counts",
                "signals",
                "skipped_strata",
                "stratum",
            ]
        );
        for line in include_str!("../fixtures/review_signals_v1.jsonl").lines() {
            let decoded: symbiote_babl::SignalEvent = serde_json::from_str(line).ok()?;
            assert_eq!(decoded.format_version(), symbiote_babl::FormatVersion::V1);
        }
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn plan_v1_golden_fixtures_match_canonical_formatter_outputs() {
    let checked = (|| -> Option<()> {
        let task = symbiote_plan::PlanTask::new(
            symbiote_plan::TaskId::from_str("T-1").ok()?,
            symbiote_plan::TaskTitle::from_str("Golden task").ok()?,
            symbiote_plan::TaskStatus::Pending,
        )
        .with_git_branch(symbiote_plan::TaskBranch::from_str("feat/golden").ok()?);
        let bound = symbiote_plan::BoundTask::try_from_plan_task(
            symbiote_kernel::CapabilityId::const_new::<1001>(),
            &task,
        )
        .ok()?;
        let dry_summary = symbiote::PlanDryRunSummary {
            plan_path: PlanPath::from_str("plan.yaml").ok()?,
            filter: PlanFilterMode::All,
            provider: CliProviderChoice::Codex,
            worker_mode: CliExecutionMode::ReadOnly,
            capacity: Capacity::const_new::<2>(),
            task_timeout: symbiote::TaskTimeout::DEFAULT,
            task_count: symbiote::EventCount::const_new::<1>(),
            transition_count: symbiote::EventCount::const_new::<1>(),
            place_count: symbiote::EventCount::const_new::<2>(),
            has_plan_fork: symbiote::SyntheticStepPresence::Absent,
            has_plan_join: symbiote::SyntheticStepPresence::Absent,
            steps: symbiote::CompiledStepList::try_new(vec![symbiote::CompiledStepSummary::Task {
                transition_id: symbiote_petri::TransitionId::const_new::<1>(),
                task: bound,
                working_dir: symbiote_adapter_cli::WorkingDir::from_str(".").ok()?,
            }])
            .ok()?,
        };
        assert_eq!(
            format_plan_dry_run(&dry_summary, OutputFormat::Json),
            include_str!("../fixtures/run_plan_dry_run_output_v1.json").trim_end()
        );

        let golden_state_dir = StateDirPath::from_str(".symbiote/golden-session").ok()?;
        let plan_scope = ScopeRollupList::try_new(vec![symbiote_kernel::ScopeRollup {
            scope_id: symbiote_kernel::ROOT_SCOPE_ID,
            parent: None,
            session_id: None,
            revision: symbiote_kernel::RevisionId::const_new::<1>(),
            open_jobs: 0,
            completed_jobs: 1,
            output_state: symbiote_kernel::ScopeOutputState::Returned,
            drain_state: symbiote_kernel::ScopeDrainState::Drained,
        }])
        .ok()?;
        let plan_run_summary = symbiote::PlanRunSummary {
            plan_path: PlanPath::from_str("plan.yaml").ok()?,
            provider: CliProviderChoice::Codex,
            worker_mode: CliExecutionMode::ReadOnly,
            filter: PlanFilterMode::All,
            capacity: Capacity::const_new::<2>(),
            resume: ResumeMode::Fresh,
            state_dir: Some(golden_state_dir),
            session_id: SessionId::const_new::<1>(),
            ticks: symbiote::EventCount::const_new::<5>(),
            blocked_polls: symbiote::BlockedPollCount::const_new::<0>(),
            accepted_events: symbiote::EventCount::const_new::<6>(),
            rejected_events: symbiote::EventCount::const_new::<0>(),
            splices_admitted: symbiote::EventCount::const_new::<0>(),
            task_count: symbiote::EventCount::const_new::<1>(),
            final_context: Context::try_new(vec!["done".to_owned()]).ok()?,
            scope_rollup: plan_scope,
        };
        assert_eq!(
            format_plan_run_summary(&plan_run_summary, OutputFormat::Json),
            include_str!("../fixtures/run_plan_output_v1.json").trim_end()
        );
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn watch_v2_and_legacy_v1_golden_fixtures_match_canonical_formatter_and_signal_log_replay() {
    let checked = (|| -> Option<()> {
        let oid =
            symbiote_babl::GitOid::try_new("0123456789abcdef0123456789abcdef01234567").ok()?;
        let report = symbiote::WatchReport {
            git_ref: symbiote::GitRefName::try_new("main".to_owned()).ok()?,
            repo_path: symbiote::WatchRepoPath::try_new(".".to_owned()).ok()?,
            scratch_dir: symbiote::WatchScratchDir::try_new(
                "/tmp/symbiote-watch-golden".to_owned(),
            )
            .ok()?,
            signal_log_path: symbiote::SignalLogPath::try_new(
                "/tmp/symbiote-watch-golden/babl-f-signals.jsonl".to_owned(),
            )
            .ok()?,
            stop_reason: symbiote::WatchStopReason::CompletedOnce,
            cycles_executed: 1,
            commits_evaluated: 1,
            preemptions: 0,
            signals_emitted: 2,
            cleaned_worktrees: 1,
            last_completed_commit: Some(oid.clone()),
            passes: vec![
                symbiote::WatchPassRecord {
                    commit_oid: oid.clone(),
                    pass: symbiote::WatchPassKind::StaticVerify,
                    outcome: symbiote::WatchPassOutcome::Passed,
                    elapsed_ms: 120,
                    event_id: Some(EventId::try_new(7, 1).ok()?),
                    seed_window: None,
                },
                symbiote::WatchPassRecord {
                    commit_oid: oid.clone(),
                    pass: symbiote::WatchPassKind::DstSweep,
                    outcome: symbiote::WatchPassOutcome::Passed,
                    elapsed_ms: 340,
                    event_id: Some(EventId::try_new(7, 2).ok()?),
                    seed_window: None,
                },
            ],
            exploration: None,
        };
        assert_eq!(
            symbiote::format_watch_report(&report, OutputFormat::Json),
            include_str!("../fixtures/watch_output_v2.json").trim_end()
        );
        let legacy_out_v1: Value =
            serde_json::from_str(include_str!("../fixtures/watch_output_v1.json")).ok()?;
        assert_eq!(legacy_out_v1["format_version"], Value::from(1));

        let (records_v2, log_v2) = symbiote::parse_and_replay_signal_log(include_str!(
            "../fixtures/watch_signal_log_v2.jsonl"
        ))
        .ok()?;
        assert_eq!(records_v2.len(), 2);
        assert_eq!(log_v2.len(), 2);
        let (records_v1, log_v1) = symbiote::parse_and_replay_signal_log(include_str!(
            "../fixtures/watch_signal_log_v1.jsonl"
        ))
        .ok()?;
        assert_eq!(records_v1.len(), 2);
        assert_eq!(log_v1.len(), 2);
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn watch_continuous_v2_and_legacy_v1_golden_fixtures_match_canonical_formatter_and_signal_log_replay()
 {
    let checked = (|| -> Option<()> {
        let oid =
            symbiote_babl::GitOid::try_new("0123456789abcdef0123456789abcdef01234567").ok()?;
        let w0 = symbiote::SeedWindow::try_new(0, symbiote::SeedCount::const_new::<10>())?;
        let w1 = symbiote::SeedWindow::try_new(10, symbiote::SeedCount::const_new::<10>())?;
        let cont_report = symbiote::WatchReport {
            git_ref: symbiote::GitRefName::try_new("main".to_owned()).ok()?,
            repo_path: symbiote::WatchRepoPath::try_new(".".to_owned()).ok()?,
            scratch_dir: symbiote::WatchScratchDir::try_new(
                "/tmp/symbiote-watch-continuous-golden".to_owned(),
            )
            .ok()?,
            signal_log_path: symbiote::SignalLogPath::try_new(
                "/tmp/symbiote-watch-continuous-golden/babl-f-signals.jsonl".to_owned(),
            )
            .ok()?,
            stop_reason: symbiote::WatchStopReason::MaxCyclesReached,
            cycles_executed: 2,
            commits_evaluated: 2,
            preemptions: 0,
            signals_emitted: 5,
            cleaned_worktrees: 2,
            last_completed_commit: Some(oid.clone()),
            passes: vec![
                symbiote::WatchPassRecord {
                    commit_oid: oid.clone(),
                    pass: symbiote::WatchPassKind::StaticVerify,
                    outcome: symbiote::WatchPassOutcome::Passed,
                    elapsed_ms: 100,
                    event_id: Some(EventId::try_new(7, 1).ok()?),
                    seed_window: None,
                },
                symbiote::WatchPassRecord {
                    commit_oid: oid.clone(),
                    pass: symbiote::WatchPassKind::DstSweep,
                    outcome: symbiote::WatchPassOutcome::Passed,
                    elapsed_ms: 200,
                    event_id: Some(EventId::try_new(7, 2).ok()?),
                    seed_window: Some(w0),
                },
                symbiote::WatchPassRecord {
                    commit_oid: oid.clone(),
                    pass: symbiote::WatchPassKind::DstSweep,
                    outcome: symbiote::WatchPassOutcome::Passed,
                    elapsed_ms: 210,
                    event_id: Some(EventId::try_new(7, 3).ok()?),
                    seed_window: Some(w1),
                },
                symbiote::WatchPassRecord {
                    commit_oid: oid.clone(),
                    pass: symbiote::WatchPassKind::DstCovProbe,
                    outcome: symbiote::WatchPassOutcome::Passed,
                    elapsed_ms: 150,
                    event_id: Some(EventId::try_new(7, 4).ok()?),
                    seed_window: None,
                },
                symbiote::WatchPassRecord {
                    commit_oid: oid,
                    pass: symbiote::WatchPassKind::DstMutantsProbe,
                    outcome: symbiote::WatchPassOutcome::OracleFailed,
                    elapsed_ms: 180,
                    event_id: Some(EventId::try_new(7, 5).ok()?),
                    seed_window: None,
                },
            ],
            exploration: Some(symbiote::WatchExplorationSummary {
                mode: symbiote::WatchExplorationMode::Continuous,
                seed_windows_executed: 2,
                coverage_plateaus_detected: 1,
                surviving_mutants_detected: 1,
            }),
        };
        assert_eq!(
            symbiote::format_watch_report(&cont_report, OutputFormat::Json),
            include_str!("../fixtures/watch_continuous_output_v2.json").trim_end()
        );
        let legacy_cont_v1: Value =
            serde_json::from_str(include_str!("../fixtures/watch_continuous_output_v1.json"))
                .ok()?;
        assert_eq!(legacy_cont_v1["format_version"], Value::from(1));

        for (jsonl, expected_len) in [
            (include_str!("../fixtures/watch_continuous_signal_log_v2.jsonl"), 6),
            (include_str!("../fixtures/watch_continuous_signal_log_v1.jsonl"), 6),
            (include_str!("../fixtures/watch_dst_failure_witness_v2.jsonl"), 3),
            (include_str!("../fixtures/watch_dst_failure_witness_v1.jsonl"), 3),
        ] {
            let (recs, log) = symbiote::parse_and_replay_signal_log(jsonl).ok()?;
            assert_eq!(recs.len(), expected_len);
            assert_eq!(log.len(), expected_len);
            let (babl_log, _) = symbiote::decode_babl_f_signal_log_str(jsonl).ok()?;
            assert_eq!(babl_log.len(), expected_len);
        }
        Some(())
    })();
    assert_eq!(checked, Some(()));
}
