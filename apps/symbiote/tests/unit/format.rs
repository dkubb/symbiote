use serde_json::Value;
use symbiote_context::Context;
use symbiote_kernel::{
    ROOT_SCOPE_ID, RevisionId, ScopeDrainState, ScopeInstanceId, ScopeOutputState, ScopeRollup,
};
#[cfg(feature = "sim")]
use symbiote_sim::{FaultProfile, SimSeed, run_hierarchical_splice_demo, run_seed_sweep};

#[cfg(feature = "sim")]
use super::{format_demo_report, format_dst_reports};
use super::{format_provider_schema, format_session_summary};
use crate::cli::{MaxTicks, OutputFormat, ProviderChoice};
use crate::session::{EventCount, ScopeRollupList, SessionSummary};

mod cli_output_format_version {
    use core::num::NonZeroU8;

    use super::super::CliOutputFormatVersion;

    mod as_u8 {
        use super::*;

        #[test]
        fn returns_current_version_one_and_rejects_out_of_range_values() {
            assert_eq!(CliOutputFormatVersion::CURRENT.as_u8(), 1);
            assert_eq!(
                NonZeroU8::new(1).and_then(|v| CliOutputFormatVersion::try_new(v).ok()),
                Some(CliOutputFormatVersion::CURRENT)
            );
            assert!(
                NonZeroU8::new(2)
                    .map(CliOutputFormatVersion::try_new)
                    .is_some_and(|res| res.is_err())
            );
        }
    }

    mod default {
        use super::*;

        #[expect(
            clippy::module_inception,
            reason = "RTI trait-method module layout mirrors Default::default"
        )]
        mod default {
            use super::*;

            #[test]
            fn defaults_to_current_version_one() {
                assert_eq!(CliOutputFormatVersion::default(), CliOutputFormatVersion::CURRENT);
                assert_eq!(CliOutputFormatVersion::default().as_u8(), 1);
            }
        }
    }
}

#[cfg(feature = "sim")]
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
                assert_eq!(val["format_version"], 1);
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

#[cfg(feature = "sim")]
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
                assert_eq!(val["format_version"], 1);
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
                session_id: None,
                revision: RevisionId::const_new::<2>(),
                open_jobs: 0,
                completed_jobs: 2,
                output_state: ScopeOutputState::Returned,
                drain_state: ScopeDrainState::Drained,
            },
            ScopeRollup {
                scope_id: ScopeInstanceId::const_new::<2>(),
                parent: Some(ROOT_SCOPE_ID),
                session_id: None,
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
                assert_eq!(val["format_version"], 1);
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

mod format_plan_execution_output {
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

    #[test]
    fn parses_cli_output_format_version_from_str_bounds() {
        assert_eq!(
            super::super::CliOutputFormatVersion::from_str("1"),
            Ok(super::super::CliOutputFormatVersion::CURRENT)
        );
        assert!(super::super::CliOutputFormatVersion::from_str("0").is_err());
        assert!(super::super::CliOutputFormatVersion::from_str("2").is_err());
        assert!(super::super::CliOutputFormatVersion::from_str("invalid").is_err());
    }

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
                task_timeout: symbiote::TaskTimeout::DEFAULT,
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
                (&Value::String("plan_join".to_owned()), None, &serde_json::json!(["T-1", "T-2"]))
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
                session_id: None,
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
        CancelRequestState, ContextRecoveryStatus, JobProducerProvenance, JobStatusList,
        JobStatusSummary, SessionStatusSummary, StatusDiagnostic, StatusDisposition,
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
                producer: JobProducerProvenance::Unrecorded,
                worktree_commits: crate::provenance::WorktreeCommitProvenance::Unrecorded,
                reconciliations: crate::provenance::ReconcileProvenanceList::default(),
            }])
            .ok()?;
            let rollup = ScopeRollupList::try_new(vec![ScopeRollup {
                scope_id: ROOT_SCOPE_ID,
                parent: None,
                session_id: None,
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
                sessions: crate::status::SessionRecordList::default(),
                disposition: StatusDisposition::Completed,
                context_status: ContextRecoveryStatus::Verified,
                context_warning: None,
                event_log_tail_health: crate::status::EventLogTailHealth::Clean,
                event_log_digest_status: symbiote_runtime::LogDigestStatus::Verified,
                context_log_tail_health: crate::status::ContextLogTailHealth::Clean,
                context_log_digest_status: symbiote_runtime::LogDigestStatus::Verified,
                provenance_log_tail_health: crate::status::ProvenanceLogTailHealth::Clean,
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
            assert!(text.contains("provenance_log_tail_health: clean"));
            assert!(text.contains("job=1 scope=1 transition=1 capability=1001 phase=succeeded"));
            assert!(text.contains("final_context: [done]"));

            let json_str = super::super::format_session_status(&completed, OutputFormat::Json);
            let val = serde_json::from_str::<Value>(&json_str).ok()?;
            assert_eq!(val["format_version"], 1);
            assert_eq!(val["disposition"], "completed");
            assert_eq!(val["event_log_tail_health"], "clean");
            assert_eq!(val["context_log_tail_health"], "clean");
            assert_eq!(val["provenance_log_tail_health"], "clean");
            assert_eq!(val["jobs"][0]["cancel_requested"], false);
            assert_eq!(val["final_context"], serde_json::json!(["done"]));

            let degraded = SessionStatusSummary {
                state_dir,
                session_id: None,
                sessions: crate::status::SessionRecordList::default(),
                disposition: StatusDisposition::Corrupt,
                context_status: ContextRecoveryStatus::Unavailable,
                context_warning: StatusDiagnostic::from_str("missing context 1").ok(),
                event_log_tail_health: crate::status::EventLogTailHealth::TornTrailingLine,
                event_log_digest_status: symbiote_runtime::LogDigestStatus::LegacyUnchecked,
                context_log_tail_health: crate::status::ContextLogTailHealth::Missing,
                context_log_digest_status: symbiote_runtime::LogDigestStatus::LegacyUnchecked,
                provenance_log_tail_health:
                    crate::status::ProvenanceLogTailHealth::TornTrailingLine,
                accepted_events: EventCount::const_new::<0>(),
                rejected_events: EventCount::const_new::<0>(),
                admission_count: EventCount::const_new::<0>(),
                scope_rollup: rollup,
                jobs,
                final_context: None,
            };
            let deg_text = super::super::format_session_status(&degraded, OutputFormat::Text);
            assert!(deg_text.contains("session_id: none"));
            assert!(deg_text.contains("disposition: corrupt"));
            assert!(deg_text.contains("event_log_tail_health: torn_trailing_line"));
            assert!(deg_text.contains("event_log_digest_status: legacy_unchecked"));
            assert!(deg_text.contains("context_log_tail_health: missing"));
            assert!(deg_text.contains("context_log_digest_status: legacy_unchecked"));
            assert!(deg_text.contains("provenance_log_tail_health: torn_trailing_line"));
            let deg_json: Value = serde_json::from_str(&super::super::format_session_status(
                &degraded,
                OutputFormat::Json,
            ))
            .ok()?;
            assert_eq!(deg_json["event_log_digest_status"], "legacy_unchecked");
            assert_eq!(deg_json["context_log_digest_status"], "legacy_unchecked");
            assert!(deg_text.contains("context_warning: missing context 1"));
            assert!(deg_text.contains("final_context: <unavailable>"));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn formats_multi_session_records_in_text_and_json_when_more_than_one_session() {
        let checked = (|| -> Option<()> {
            let state_dir = StateDirPath::from_str(".symbiote/multi").ok()?;
            let e1 = symbiote_event_log::EventId::try_new(1, 1).ok()?;
            let e2 = symbiote_event_log::EventId::try_new(1, 2).ok()?;
            let multi_sessions = crate::status::SessionRecordList::try_new(vec![
                symbiote_kernel::SessionRecord {
                    session_id: SessionId::const_new::<1>(),
                    status: symbiote_kernel::SessionStatus::Completed,
                    initial_context_id: symbiote_context::ContextId::const_new::<1>(),
                    head: symbiote_context::ContextId::const_new::<2>(),
                    run_salt: None,
                    start_event: e1,
                    steering_state: symbiote_kernel::CoordinatorSteeringState::Running,
                    late_notification_count: symbiote_kernel::SessionLateNotificationCount::ZERO,
                },
                symbiote_kernel::SessionRecord {
                    session_id: SessionId::const_new::<2>(),
                    status: symbiote_kernel::SessionStatus::Active,
                    initial_context_id: symbiote_context::ContextId::const_new::<3>(),
                    head: symbiote_context::ContextId::const_new::<3>(),
                    run_salt: None,
                    start_event: e2,
                    steering_state: symbiote_kernel::CoordinatorSteeringState::Paused,
                    late_notification_count: symbiote_kernel::SessionLateNotificationCount::ZERO,
                },
            ])
            .ok()?;
            let multi = SessionStatusSummary {
                state_dir,
                session_id: Some(SessionId::const_new::<1>()),
                sessions: multi_sessions,
                disposition: StatusDisposition::Active,
                context_status: ContextRecoveryStatus::Verified,
                context_warning: None,
                event_log_tail_health: crate::status::EventLogTailHealth::Clean,
                event_log_digest_status: symbiote_runtime::LogDigestStatus::Verified,
                context_log_tail_health: crate::status::ContextLogTailHealth::Clean,
                context_log_digest_status: symbiote_runtime::LogDigestStatus::Verified,
                provenance_log_tail_health: crate::status::ProvenanceLogTailHealth::Clean,
                accepted_events: EventCount::const_new::<2>(),
                rejected_events: EventCount::const_new::<0>(),
                admission_count: EventCount::const_new::<0>(),
                scope_rollup: ScopeRollupList::empty(),
                jobs: JobStatusList::default(),
                final_context: None,
            };
            let multi_text = super::super::format_session_status(&multi, OutputFormat::Text);
            assert!(multi_text.contains("sessions:"));
            assert!(multi_text.contains("session=1 status=completed initial_context=1 head=2"));
            assert!(
                multi_text
                    .contains("session=2 status=active initial_context=3 head=3 steering=paused")
            );
            let multi_json: Value = serde_json::from_str(&super::super::format_session_status(
                &multi,
                OutputFormat::Json,
            ))
            .ok()?;
            assert_eq!(multi_json["sessions"].as_array().map(Vec::len), Some(2));
            assert_eq!(multi_json["sessions"][0]["head"], 2);
            assert_eq!(multi_json["sessions"][1]["steering_state"], "paused");

            // Exactly 1 session omits the multi-session rollup block in both text and JSON.
            let single_sessions = crate::status::SessionRecordList::try_new(vec![
                multi.sessions.as_slice()[0].clone(),
            ])
            .ok()?;
            let single = SessionStatusSummary { sessions: single_sessions, ..multi };
            let single_text = super::super::format_session_status(&single, OutputFormat::Text);
            assert!(!single_text.contains("sessions:"));
            let single_json: Value = serde_json::from_str(&super::super::format_session_status(
                &single,
                OutputFormat::Json,
            ))
            .ok()?;
            assert!(single_json.get("sessions").is_none());
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn formats_resolved_and_unavailable_job_producer_provenance_in_text_and_json() {
        let checked = (|| -> Option<()> {
            let state_dir = StateDirPath::from_str(".symbiote/prov").ok()?;
            let instr_digest =
                symbiote_kernel::ArtifactDigest::from_bytes(b"standing-policy").ok()?;
            let prompt_digest =
                symbiote_kernel::ArtifactDigest::from_bytes(b"rendered-prompt").ok()?;
            let desc = symbiote_runtime::ProducerDescriptor::new(
                symbiote_runtime::ProviderName::try_new("codex".to_owned()).ok()?,
                Some(symbiote_atlas::ModelName::try_new("gpt-5".to_owned()).ok()?),
                Some(instr_digest.clone()),
                Some(prompt_digest.clone()),
            )
            .with_pattern(symbiote_runtime::ProducerPatternRef::new(
                symbiote_atlas::PatternId::try_new("remediation".to_owned()).ok()?,
                symbiote_atlas::PatternVersion::const_new::<2>(),
            ));
            let digest = desc.content_digest().ok()?;
            let missing_digest = symbiote_kernel::ArtifactDigest::from_bytes(b"missing").ok()?;
            let jobs = JobStatusList::try_new(vec![
                JobStatusSummary {
                    job_id: JobId::const_new::<1>(),
                    scope: ROOT_SCOPE_ID,
                    transition: TransitionId::const_new::<1>(),
                    capability: CapabilityId::const_new::<1001>(),
                    phase: JobPhase::Succeeded,
                    cancel_state: CancelRequestState::None,
                    producer: JobProducerProvenance::Resolved {
                        descriptor_id: digest.clone(),
                        descriptor: desc,
                    },
                    worktree_commits: crate::provenance::WorktreeCommitProvenance::Unrecorded,
                    reconciliations: crate::provenance::ReconcileProvenanceList::default(),
                },
                JobStatusSummary {
                    job_id: JobId::const_new::<2>(),
                    scope: ROOT_SCOPE_ID,
                    transition: TransitionId::const_new::<2>(),
                    capability: CapabilityId::const_new::<1002>(),
                    phase: JobPhase::Failed,
                    cancel_state: CancelRequestState::None,
                    producer: JobProducerProvenance::Unavailable {
                        descriptor_id: missing_digest.clone(),
                        status: symbiote_runtime::ArtifactStatus::Invalid,
                        diagnostic: StatusDiagnostic::from_str("corrupted blob").ok(),
                    },
                    worktree_commits: crate::provenance::WorktreeCommitProvenance::Unrecorded,
                    reconciliations: crate::provenance::ReconcileProvenanceList::default(),
                },
            ])
            .ok()?;
            let summary = SessionStatusSummary {
                state_dir,
                session_id: Some(SessionId::const_new::<1>()),
                sessions: crate::status::SessionRecordList::default(),
                disposition: StatusDisposition::Completed,
                context_status: ContextRecoveryStatus::Verified,
                context_warning: None,
                event_log_tail_health: crate::status::EventLogTailHealth::Clean,
                event_log_digest_status: symbiote_runtime::LogDigestStatus::Verified,
                context_log_tail_health: crate::status::ContextLogTailHealth::Clean,
                context_log_digest_status: symbiote_runtime::LogDigestStatus::Verified,
                provenance_log_tail_health: crate::status::ProvenanceLogTailHealth::Missing,
                accepted_events: EventCount::const_new::<4>(),
                rejected_events: EventCount::const_new::<0>(),
                admission_count: EventCount::const_new::<0>(),
                scope_rollup: ScopeRollupList::empty(),
                jobs,
                final_context: None,
            };
            let text = super::super::format_session_status(&summary, OutputFormat::Text);
            assert!(text.contains("producer=codex/gpt-5"));
            assert!(text.contains(&format!("instruction_digest={}", instr_digest.as_str())));
            assert!(text.contains(&format!("prompt_digest={}", prompt_digest.as_str())));
            assert!(text.contains("pattern=remediation@2"));
            assert!(text.contains(&format!("producer_digest={}", digest.as_str())));
            assert!(text.contains("producer_status=invalid"));
            assert!(text.contains(&format!("producer_digest={}", missing_digest.as_str())));

            let json_str = super::super::format_session_status(&summary, OutputFormat::Json);
            let val: Value = serde_json::from_str(&json_str).ok()?;
            assert_eq!(val["format_version"], 1);
            assert_eq!(val["jobs"][0]["producer_descriptor_id"], digest.as_str());
            assert_eq!(val["jobs"][0]["producer"]["status"], "available");
            assert_eq!(val["jobs"][0]["producer"]["instruction_digest"], instr_digest.as_str());
            assert_eq!(val["jobs"][0]["producer"]["prompt_digest"], prompt_digest.as_str());
            assert_eq!(val["jobs"][0]["producer"]["pattern"]["id"], "remediation");
            assert_eq!(val["jobs"][0]["producer"]["pattern"]["version"], 2);
            assert_eq!(val["jobs"][1]["producer_descriptor_id"], missing_digest.as_str());
            assert_eq!(val["jobs"][1]["producer"]["status"], "invalid");
            assert_eq!(val["jobs"][1]["producer"]["diagnostic"], "corrupted blob");
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn formats_minimal_resolved_job_producer_without_optional_fields() {
        let checked = (|| -> Option<()> {
            let state_dir = StateDirPath::from_str(".symbiote/prov-min").ok()?;
            let desc = symbiote_runtime::ProducerDescriptor::new(
                symbiote_runtime::ProviderName::try_new("agy".to_owned()).ok()?,
                None,
                None,
                None,
            );
            let digest = desc.content_digest().ok()?;
            let jobs = JobStatusList::try_new(vec![JobStatusSummary {
                job_id: JobId::const_new::<1>(),
                scope: ROOT_SCOPE_ID,
                transition: TransitionId::const_new::<1>(),
                capability: CapabilityId::const_new::<1001>(),
                phase: JobPhase::Succeeded,
                cancel_state: CancelRequestState::None,
                producer: JobProducerProvenance::Resolved {
                    descriptor_id: digest.clone(),
                    descriptor: desc,
                },
                worktree_commits: crate::provenance::WorktreeCommitProvenance::Unrecorded,
                reconciliations: crate::provenance::ReconcileProvenanceList::default(),
            }])
            .ok()?;
            let summary = SessionStatusSummary {
                state_dir,
                session_id: Some(SessionId::const_new::<1>()),
                sessions: crate::status::SessionRecordList::default(),
                disposition: StatusDisposition::Completed,
                context_status: ContextRecoveryStatus::Verified,
                context_warning: None,
                event_log_tail_health: crate::status::EventLogTailHealth::Clean,
                event_log_digest_status: symbiote_runtime::LogDigestStatus::Verified,
                context_log_tail_health: crate::status::ContextLogTailHealth::Clean,
                context_log_digest_status: symbiote_runtime::LogDigestStatus::Verified,
                provenance_log_tail_health: crate::status::ProvenanceLogTailHealth::Missing,
                accepted_events: EventCount::const_new::<2>(),
                rejected_events: EventCount::const_new::<0>(),
                admission_count: EventCount::const_new::<0>(),
                scope_rollup: ScopeRollupList::empty(),
                jobs,
                final_context: None,
            };
            let text = super::super::format_session_status(&summary, OutputFormat::Text);
            assert!(text.contains("producer=agy "));
            assert!(!text.contains("instruction_digest="));
            assert!(!text.contains("prompt_digest="));
            assert!(!text.contains("pattern="));
            assert!(text.contains(&format!("producer_digest={}", digest.as_str())));

            let json_str = super::super::format_session_status(&summary, OutputFormat::Json);
            let val: Value = serde_json::from_str(&json_str).ok()?;
            assert_eq!(val["jobs"][0]["producer"]["provider"], "agy");
            assert!(val["jobs"][0]["producer"]["model"].is_null());
            assert!(val["jobs"][0]["producer"]["instruction_digest"].is_null());
            assert!(val["jobs"][0]["producer"]["prompt_digest"].is_null());
            assert!(val["jobs"][0]["producer"]["pattern"].is_null());
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    fn build_provenance_status_jobs(
        c1: &crate::provenance::GitCommitOid,
        c2: &crate::provenance::GitCommitOid,
        digests: &[symbiote_kernel::ArtifactDigest; 6],
    ) -> Option<JobStatusList> {
        use crate::provenance::{
            ReconcileProvenanceList, ReconcileRationaleProvenance, WorktreeCommitProvenance,
            WorktreeCommitSpan,
        };
        let [d1, d2, d3, r1, r2, r3] = digests;
        let evidence =
            crate::cli::ReconcileEvidence::from_str("operator confirmed worker exited").ok()?;
        let cancel_evidence =
            crate::cli::ReconcileEvidence::from_str("operator confirmed cancellation").ok()?;

        JobStatusList::try_new(vec![
            JobStatusSummary {
                job_id: JobId::const_new::<1>(),
                scope: ROOT_SCOPE_ID,
                transition: TransitionId::const_new::<1>(),
                capability: CapabilityId::const_new::<1001>(),
                phase: JobPhase::Succeeded,
                cancel_state: CancelRequestState::None,
                producer: JobProducerProvenance::Unrecorded,
                worktree_commits: WorktreeCommitProvenance::Resolved {
                    artifact_digest: d1.clone(),
                    span: WorktreeCommitSpan::completed(c1.clone(), c2.clone()),
                },
                reconciliations: ReconcileProvenanceList::try_new(vec![
                    ReconcileRationaleProvenance::Resolved {
                        witness_id: Some(symbiote_kernel::RetryWitnessId::const_new::<99>()),
                        artifact_digest: r1.clone(),
                        rationale: evidence,
                    },
                    ReconcileRationaleProvenance::Resolved {
                        witness_id: None,
                        artifact_digest: r2.clone(),
                        rationale: cancel_evidence,
                    },
                ])
                .ok()?,
            },
            JobStatusSummary {
                job_id: JobId::const_new::<2>(),
                scope: ROOT_SCOPE_ID,
                transition: TransitionId::const_new::<2>(),
                capability: CapabilityId::const_new::<1002>(),
                phase: JobPhase::Running,
                cancel_state: CancelRequestState::None,
                producer: JobProducerProvenance::Unrecorded,
                worktree_commits: WorktreeCommitProvenance::Resolved {
                    artifact_digest: d2.clone(),
                    span: WorktreeCommitSpan::started(c1.clone()),
                },
                reconciliations: ReconcileProvenanceList::default(),
            },
            JobStatusSummary {
                job_id: JobId::const_new::<3>(),
                scope: ROOT_SCOPE_ID,
                transition: TransitionId::const_new::<3>(),
                capability: CapabilityId::const_new::<1003>(),
                phase: JobPhase::InDoubt,
                cancel_state: CancelRequestState::None,
                producer: JobProducerProvenance::Unrecorded,
                worktree_commits: WorktreeCommitProvenance::Unavailable {
                    artifact_digest: d3.clone(),
                    status: symbiote_runtime::ArtifactStatus::DurablyMissing,
                    diagnostic: StatusDiagnostic::from_str("missing worktree span").ok(),
                },
                reconciliations: ReconcileProvenanceList::try_new(vec![
                    ReconcileRationaleProvenance::Unavailable {
                        witness_id: Some(symbiote_kernel::RetryWitnessId::const_new::<77>()),
                        artifact_digest: r3.clone(),
                        status: symbiote_runtime::ArtifactStatus::Invalid,
                        diagnostic: StatusDiagnostic::from_str("tampered rationale").ok(),
                    },
                    ReconcileRationaleProvenance::Unavailable {
                        witness_id: None,
                        artifact_digest: r3.clone(),
                        status: symbiote_runtime::ArtifactStatus::DurablyMissing,
                        diagnostic: None,
                    },
                ])
                .ok()?,
            },
        ])
        .ok()
    }

    fn build_provenance_status_fixture() -> Option<(
        SessionStatusSummary,
        crate::provenance::GitCommitOid,
        crate::provenance::GitCommitOid,
        [symbiote_kernel::ArtifactDigest; 6],
    )> {
        let state_dir = StateDirPath::from_str(".symbiote/prov-full").ok()?;
        let c1 = crate::provenance::GitCommitOid::try_new("1".repeat(40)).ok()?;
        let c2 = crate::provenance::GitCommitOid::try_new("2".repeat(40)).ok()?;
        let digest = |b: &[u8]| symbiote_kernel::ArtifactDigest::from_bytes(b).ok();
        let digests = [
            digest(b"wt-done")?,
            digest(b"wt-started")?,
            digest(b"wt-bad")?,
            digest(b"rec-1")?,
            digest(b"rec-2")?,
            digest(b"rec-3")?,
        ];
        let jobs = build_provenance_status_jobs(&c1, &c2, &digests)?;
        let summary = SessionStatusSummary {
            state_dir,
            session_id: Some(SessionId::const_new::<1>()),
            sessions: crate::status::SessionRecordList::default(),
            disposition: StatusDisposition::Corrupt,
            context_status: ContextRecoveryStatus::Verified,
            context_warning: None,
            event_log_tail_health: crate::status::EventLogTailHealth::Clean,
            event_log_digest_status: symbiote_runtime::LogDigestStatus::Verified,
            context_log_tail_health: crate::status::ContextLogTailHealth::Clean,
            context_log_digest_status: symbiote_runtime::LogDigestStatus::Verified,
            provenance_log_tail_health: crate::status::ProvenanceLogTailHealth::Clean,
            accepted_events: EventCount::const_new::<6>(),
            rejected_events: EventCount::const_new::<0>(),
            admission_count: EventCount::const_new::<0>(),
            scope_rollup: ScopeRollupList::empty(),
            jobs,
            final_context: None,
        };
        Some((summary, c1, c2, digests))
    }

    #[test]
    fn formats_worktree_commits_and_reconciliation_provenance_in_text_and_json() {
        let checked = (|| -> Option<()> {
            let (summary, c1, c2, [d1, d2, d3, r1, r2, r3]) = build_provenance_status_fixture()?;
            let text = super::super::format_session_status(&summary, OutputFormat::Text);
            assert!(text.contains(&format!("worktree_start_commit={}", c1.as_str())));
            assert!(text.contains(&format!("worktree_end_commit={}", c2.as_str())));
            assert!(text.contains("worktree_change=changed"));
            assert!(text.contains("worktree_change=in_progress"));
            assert!(text.contains(&format!(
                "worktree_commits_status=durably_missing worktree_digest={}",
                d3.as_str()
            )));
            assert!(text.contains("witness=99"));
            assert!(text.contains("rationale=operator confirmed worker exited"));
            assert!(text.contains("witness=none"));
            assert!(text.contains("rationale=operator confirmed cancellation"));
            assert!(text.contains("witness=77 status=invalid"));

            let json_str = super::super::format_session_status(&summary, OutputFormat::Json);
            let val: Value = serde_json::from_str(&json_str).ok()?;
            assert_eq!(val["jobs"][0]["worktree_commits"]["status"], "available");
            assert_eq!(val["jobs"][0]["worktree_commits"]["artifact_digest"], d1.as_str());
            assert_eq!(val["jobs"][0]["worktree_commits"]["start_commit"], c1.as_str());
            assert_eq!(val["jobs"][0]["worktree_commits"]["end_commit"], c2.as_str());
            assert_eq!(val["jobs"][0]["worktree_commits"]["change"], "changed");
            assert_eq!(val["jobs"][0]["reconciliations"][0]["status"], "available");
            assert_eq!(val["jobs"][0]["reconciliations"][0]["witness_id"], 99);
            assert_eq!(val["jobs"][0]["reconciliations"][0]["artifact_digest"], r1.as_str());
            assert_eq!(
                val["jobs"][0]["reconciliations"][0]["rationale"],
                "operator confirmed worker exited"
            );
            assert_eq!(val["jobs"][0]["reconciliations"][1]["witness_id"], Value::Null);
            assert_eq!(val["jobs"][0]["reconciliations"][1]["artifact_digest"], r2.as_str());
            assert_eq!(val["jobs"][1]["worktree_commits"]["artifact_digest"], d2.as_str());
            assert_eq!(val["jobs"][1]["worktree_commits"]["end_commit"], Value::Null);
            assert_eq!(val["jobs"][1]["worktree_commits"]["change"], "in_progress");
            assert!(val["jobs"][1].get("reconciliations").is_none());
            assert_eq!(val["jobs"][2]["worktree_commits"]["status"], "durably_missing");
            assert_eq!(val["jobs"][2]["worktree_commits"]["diagnostic"], "missing worktree span");
            assert_eq!(val["jobs"][2]["reconciliations"][0]["status"], "invalid");
            assert_eq!(val["jobs"][2]["reconciliations"][0]["artifact_digest"], r3.as_str());
            assert_eq!(val["jobs"][2]["reconciliations"][0]["diagnostic"], "tampered rationale");
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }
}

mod format_plan_dry_run {
    use core::str::FromStr;

    use symbiote_adapter_cli::{CliExecutionMode, WorkingDir};
    use symbiote_kernel::CapabilityId;
    use symbiote_petri::TransitionId;
    use symbiote_plan::{BoundTask, PlanTask, TaskId, TaskStatus, TaskTitle};
    use symbiote_scheduler::Capacity;

    use super::*;
    use crate::cli::{CliProviderChoice, PlanFilterMode, PlanPath};
    use crate::plan_runner::{
        CompiledStepList, CompiledStepSummary, PlanDryRunSummary, SyntheticStepPresence,
    };

    #[test]
    fn emits_format_version_one_in_json_and_renders_text() {
        let checked = (|| -> Option<()> {
            let task = BoundTask::try_from_plan_task(
                CapabilityId::const_new::<1001>(),
                &PlanTask::new(
                    TaskId::from_str("T-1").ok()?,
                    TaskTitle::from_str("Task 1").ok()?,
                    TaskStatus::Pending,
                ),
            )
            .ok()?;
            let steps = CompiledStepList::try_new(vec![CompiledStepSummary::Task {
                transition_id: TransitionId::const_new::<1>(),
                task,
                working_dir: WorkingDir::from_str(".").ok()?,
            }])
            .ok()?;
            let summary = PlanDryRunSummary {
                plan_path: PlanPath::from_str("plan.yaml").ok()?,
                filter: PlanFilterMode::Runnable,
                provider: CliProviderChoice::Agy,
                worker_mode: CliExecutionMode::ReadOnly,
                capacity: Capacity::const_new::<2>(),
                task_timeout: symbiote::TaskTimeout::DEFAULT,
                task_count: EventCount::const_new::<1>(),
                transition_count: EventCount::const_new::<1>(),
                place_count: EventCount::const_new::<2>(),
                has_plan_fork: SyntheticStepPresence::Absent,
                has_plan_join: SyntheticStepPresence::Absent,
                steps,
            };
            let text = super::super::format_plan_dry_run(&summary, OutputFormat::Text);
            assert!(text.contains("plan_path: plan.yaml"));
            assert!(text.contains("task_soft_limit: PT30M\n"));
            assert!(text.contains("task_timeout: PT1H\n"));
            let json_str = super::super::format_plan_dry_run(&summary, OutputFormat::Json);
            let val: Value = serde_json::from_str(&json_str).ok()?;
            assert_eq!(val["format_version"], 1);
            assert_eq!(val["mode"], "dry-run");
            assert_eq!(val["task_count"], 1);
            assert_eq!(val["task_soft_limit"], "PT30M");
            assert_eq!(val["task_timeout"], "PT1H");
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }
}

mod format_plan_run_summary {
    use core::str::FromStr;

    use symbiote_adapter_cli::CliExecutionMode;
    use symbiote_kernel::SessionId;
    use symbiote_scheduler::Capacity;

    use super::*;
    use crate::cli::{CliProviderChoice, PlanFilterMode, PlanPath, ResumeMode, StateDirPath};
    use crate::plan_runner::{BlockedPollCount, PlanRunSummary};

    #[test]
    fn emits_format_version_one_in_json_and_renders_text() {
        let checked = (|| -> Option<()> {
            let summary = PlanRunSummary {
                plan_path: PlanPath::from_str("plan.yaml").ok()?,
                provider: CliProviderChoice::Codex,
                worker_mode: CliExecutionMode::ReadOnly,
                filter: PlanFilterMode::All,
                capacity: Capacity::const_new::<2>(),
                resume: ResumeMode::Fresh,
                state_dir: Some(StateDirPath::from_str(".symbiote/s1").ok()?),
                session_id: SessionId::const_new::<1>(),
                ticks: EventCount::const_new::<3>(),
                blocked_polls: BlockedPollCount::const_new::<0>(),
                accepted_events: EventCount::const_new::<5>(),
                rejected_events: EventCount::const_new::<0>(),
                splices_admitted: EventCount::const_new::<0>(),
                task_count: EventCount::const_new::<1>(),
                final_context: Context::try_new(vec!["done".to_owned()]).ok()?,
                scope_rollup: ScopeRollupList::empty(),
            };
            let text = super::super::format_plan_run_summary(&summary, OutputFormat::Text);
            assert!(text.contains("session_id: 1"));
            let json_str = super::super::format_plan_run_summary(&summary, OutputFormat::Json);
            let val: Value = serde_json::from_str(&json_str).ok()?;
            assert_eq!(val["format_version"], 1);
            assert_eq!(val["mode"], "execute");
            assert_eq!(val["session_id"], 1);

            let transient = PlanRunSummary { state_dir: None, ..summary };
            let transient_text =
                super::super::format_plan_run_summary(&transient, OutputFormat::Text);
            assert!(!transient_text.contains("state_dir:"));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }
}

mod format_reconcile_summary {
    use core::str::FromStr;

    use symbiote_event_log::EventId;
    use symbiote_kernel::{JobId, SessionId};

    use super::*;
    use crate::cli::{ReconcileEvidence, StateDirPath};
    use crate::reconcile::{
        ReconcileResolution, ReconcileSummary, ReconciledJobEntry, ReconciledJobList,
    };
    use crate::status::StatusDisposition;

    #[test]
    fn emits_format_version_one_in_json_and_renders_retried_and_cancelled_text() {
        let checked = (|| -> Option<()> {
            let reconciled_jobs = ReconciledJobList::try_new(vec![
                ReconciledJobEntry {
                    original_job: JobId::const_new::<1>(),
                    resolution: ReconcileResolution::Retried {
                        replacement_job: JobId::const_new::<2>(),
                        evidence_event: EventId::try_new(1, 5).ok()?,
                    },
                },
                ReconciledJobEntry {
                    original_job: JobId::const_new::<3>(),
                    resolution: ReconcileResolution::Cancelled {
                        cancelled_event: EventId::try_new(1, 6).ok()?,
                    },
                },
            ])
            .ok()?;
            let summary = ReconcileSummary {
                state_dir: StateDirPath::from_str(".symbiote/rec").ok()?,
                session_id: SessionId::const_new::<1>(),
                evidence: ReconcileEvidence::from_str("operator confirmed exit").ok()?,
                reconciled_jobs,
                remaining_in_doubt: EventCount::const_new::<0>(),
                disposition: StatusDisposition::Active,
            };
            let text = super::super::format_reconcile_summary(&summary, OutputFormat::Text);
            assert!(text.contains("resolution=retried"));
            assert!(text.contains("resolution=cancelled"));
            let json_str = super::super::format_reconcile_summary(&summary, OutputFormat::Json);
            let val: Value = serde_json::from_str(&json_str).ok()?;
            assert_eq!(val["format_version"], 1);
            assert_eq!(val["disposition"], "active");
            assert_eq!(val["reconciled_jobs"][0]["resolution"], "retried");
            assert_eq!(val["reconciled_jobs"][1]["resolution"], "cancelled");
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }
}

mod format_cli_error {
    use super::*;
    use crate::session::AppError;

    #[test]
    fn renders_plain_text_and_versioned_json_matching_golden_fixture() {
        let err = AppError::MissingConfig("OPENRESPONSES_MODEL");
        assert_eq!(
            super::super::format_cli_error(&err, OutputFormat::Text),
            "error: missing required configuration: OPENRESPONSES_MODEL"
        );
        let rendered_json = super::super::format_cli_error(&err, OutputFormat::Json);
        assert_eq!(rendered_json, include_str!("../fixtures/cli_error_v1.json").trim_end());
    }
}

mod format_watch_report_tests {
    use super::*;
    use crate::cli::SeedCount;
    use symbiote_babl_runner::watch::{
        GitRefName, SeedWindow, SignalLogPath, WatchExplorationMode, WatchExplorationSummary,
        WatchPassKind, WatchPassOutcome, WatchPassRecord, WatchRepoPath, WatchReport,
        WatchScratchDir, WatchStopReason,
    };

    #[test]
    fn renders_watch_report_in_json_and_text() {
        let checked = (|| -> Option<()> {
            let oid =
                symbiote_babl::GitOid::try_new("0123456789abcdef0123456789abcdef01234567").ok()?;
            let report = WatchReport {
                git_ref: GitRefName::try_new("main".to_owned()).ok()?,
                repo_path: WatchRepoPath::try_new(".".to_owned()).ok()?,
                scratch_dir: WatchScratchDir::try_new("/tmp/symbiote-watch-golden".to_owned())
                    .ok()?,
                signal_log_path: SignalLogPath::try_new(
                    "/tmp/symbiote-watch-golden/babl-f-signals.jsonl".to_owned(),
                )
                .ok()?,
                stop_reason: WatchStopReason::CompletedOnce,
                cycles_executed: 1,
                commits_evaluated: 1,
                preemptions: 0,
                signals_emitted: 2,
                cleaned_worktrees: 1,
                last_completed_commit: Some(oid.clone()),
                passes: vec![
                    WatchPassRecord {
                        commit_oid: oid.clone(),
                        pass: WatchPassKind::StaticVerify,
                        outcome: WatchPassOutcome::Passed,
                        elapsed_ms: 120,
                        event_id: Some(symbiote_event_log::EventId::try_new(7, 1).ok()?),
                        seed_window: None,
                    },
                    WatchPassRecord {
                        commit_oid: oid.clone(),
                        pass: WatchPassKind::DstSweep,
                        outcome: WatchPassOutcome::Passed,
                        elapsed_ms: 340,
                        event_id: Some(symbiote_event_log::EventId::try_new(7, 2).ok()?),
                        seed_window: None,
                    },
                ],
                exploration: None,
            };

            let json_out = super::super::format_watch_report(&report, OutputFormat::Json);
            assert_eq!(json_out, include_str!("../fixtures/watch_output_v2.json").trim_end());

            let text_out = super::super::format_watch_report(&report, OutputFormat::Text);
            assert!(text_out.contains("Symbiote Watch Report"));
            assert!(text_out.contains("event_id=7:1"));

            let mut preempted_report = report;
            preempted_report.last_completed_commit = None;
            preempted_report.passes[1].outcome = WatchPassOutcome::Preempted;
            preempted_report.passes[1].event_id = None;
            preempted_report.passes[1].seed_window =
                SeedWindow::try_new(0, SeedCount::const_new::<10>());
            preempted_report.exploration = Some(WatchExplorationSummary {
                mode: WatchExplorationMode::Continuous,
                seed_windows_executed: 1,
                coverage_plateaus_detected: 1,
                surviving_mutants_detected: 1,
            });
            let json_cont =
                super::super::format_watch_report(&preempted_report, OutputFormat::Json);
            assert!(json_cont.contains("\"exploration\""));
            assert!(json_cont.contains("\"seed_window\""));
            let text_none =
                super::super::format_watch_report(&preempted_report, OutputFormat::Text);
            assert!(text_none.contains("last_completed_commit: none"));
            assert!(text_none.contains("event_id=none"));
            assert!(text_none.contains("exploration: mode=continuous"));
            assert!(text_none.contains("seed_window=0..10"));

            Some(())
        })();
        assert_eq!(checked, Some(()));
    }
}

mod format_review_summary {
    use symbiote_babl::{AffectedCrates, CrateName, GitOid, WorkStratum};

    use super::*;
    use symbiote_babl_runner::review::{
        PackId, PackSchemaVersion, PackVersion, ReviewIsolation, ReviewMode, ReviewSummary,
        RevisionRange, SignalLogPath,
    };

    #[test]
    fn renders_text_and_versioned_json_with_and_without_output_log() {
        let checked = (|| -> Option<()> {
            let mut summary = ReviewSummary {
                pack_id: PackId::try_new("foreign-pack".to_owned()).ok()?,
                pack_version: PackVersion::try_new("1.0.0".to_owned()).ok()?,
                pack_schema_version: PackSchemaVersion::V1,
                mode: ReviewMode::ReadOnly,
                isolation: ReviewIsolation::RevisionPinnedRange,
                rev_range: RevisionRange::parse("main..HEAD").ok()?,
                base_commit_oid: GitOid::try_new("fedcba9876543210fedcba9876543210fedcba98")
                    .ok()?,
                head_commit_oid: GitOid::try_new("0123456789abcdef0123456789abcdef01234567")
                    .ok()?,
                stratum: WorkStratum::L4,
                loaded_rubrics: vec!["rubrics/l4.md".to_owned()],
                skipped_strata: vec![WorkStratum::L3, WorkStratum::L2, WorkStratum::L1],
                hard_constraint_count: 2,
                active_detector_count: 1,
                changed_files: vec!["crates/symbiote-babl/src/lib.rs".to_owned()],
                affected_crates: AffectedCrates::try_new(vec![
                    CrateName::try_new("symbiote-babl".to_owned()).ok()?,
                ])
                .ok()?,
                omitted_affected_crates: 0,
                omitted_linked_tags: 0,
                output_log: None,
                signals: Vec::new(),
            };
            let text_none = super::super::format_review_summary(&summary, OutputFormat::Text);
            assert!(text_none.contains("Symbiote Cross-Review Summary"));
            assert!(
                text_none.contains("base_commit_oid: fedcba9876543210fedcba9876543210fedcba98")
            );
            assert!(
                text_none.contains("head_commit_oid: 0123456789abcdef0123456789abcdef01234567")
            );
            assert!(text_none.contains("  - rubrics/l4.md"));
            assert!(!text_none.contains("omitted_affected_crates:"));
            assert!(!text_none.contains("omitted_linked_tags:"));
            assert!(text_none.contains("output_log: none"));
            let json_none: Value = serde_json::from_str(&super::super::format_review_summary(
                &summary,
                OutputFormat::Json,
            ))
            .ok()?;
            assert_eq!(json_none["format_version"], 1);
            assert_eq!(json_none["base_commit_oid"], "fedcba9876543210fedcba9876543210fedcba98");
            assert_eq!(json_none["head_commit_oid"], "0123456789abcdef0123456789abcdef01234567");
            assert_eq!(json_none["omitted_affected_crates"], 0);
            assert_eq!(json_none["omitted_linked_tags"], 0);
            assert!(json_none["output_log"].is_null());

            summary.omitted_affected_crates = 3;
            summary.omitted_linked_tags = 16;
            summary.output_log = SignalLogPath::try_new("signals.jsonl".to_owned()).ok();
            let text_some = super::super::format_review_summary(&summary, OutputFormat::Text);
            assert!(text_some.contains("omitted_affected_crates: 3"));
            assert!(text_some.contains("omitted_linked_tags: 16"));
            assert!(text_some.contains("output_log: signals.jsonl"));
            let json_some: Value = serde_json::from_str(&super::super::format_review_summary(
                &summary,
                OutputFormat::Json,
            ))
            .ok()?;
            assert_eq!(json_some["omitted_affected_crates"], 3);
            assert_eq!(json_some["omitted_linked_tags"], 16);
            assert_eq!(json_some["output_log"], "signals.jsonl");
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }
}

mod format_babl_f {
    use symbiote_babl::{
        AffectedCrates, CausalParents, ClaimStatus, CrateName, FormatVersion, GitOid, HumanVerdict,
        LinkedTags, ObservationPayload, PreferenceRule, PreferenceStatus, PreventionLayer,
        RationaleText, RetirementGateStatus, RuleId, RulingRequest, SignalBody, SignalEvent,
        SignalEventParams, SignalLog, SignalSource, SignalSummary, WorkStratum, analyze_signal_log,
        apply_human_ruling, plan_promotions,
    };
    use symbiote_event_log::EventId;

    use super::*;
    use symbiote_babl_runner::babl_f::{
        BablFDecideOutput, BablFOutput, BablFPreferenceCounts, BablFProposeOutput, BablFRecordMode,
        BablFReportOutput,
    };
    use symbiote_babl_runner::review::SignalLogPath;

    fn sample_log_and_prefs() -> Option<(SignalLog, Vec<PreferenceRule>, GitOid, EventId)> {
        let oid = GitOid::try_new("0123456789abcdef0123456789abcdef01234567").ok()?;
        let krate = CrateName::try_new("symbiote-babl".to_owned()).ok()?;
        let crates = AffectedCrates::try_new(vec![krate]).ok()?;
        let mut log = SignalLog::with_defaults();
        let ev1 = SignalEvent::try_new(SignalEventParams {
            format_version: FormatVersion::V1,
            source: SignalSource::SoftLimit,
            stratum: WorkStratum::L2,
            status: ClaimStatus::Observed,
            commit_oid: oid.clone(),
            affected_crates: crates.clone(),
            linked_tags: LinkedTags::empty(),
            causal_parents: CausalParents::empty(),
            body: SignalBody::Observation(ObservationPayload {
                summary: SignalSummary::try_new("soft limit crossed".to_owned()).ok()?,
                target_layer: Some(PreventionLayer::Evaluation),
                witness: None,
            }),
        })
        .ok()?;
        let ev2 = SignalEvent::try_new(SignalEventParams {
            format_version: FormatVersion::V1,
            source: SignalSource::CrossReview,
            stratum: WorkStratum::L3,
            status: ClaimStatus::Observed,
            commit_oid: oid.clone(),
            affected_crates: crates,
            linked_tags: LinkedTags::empty(),
            causal_parents: CausalParents::empty(),
            body: SignalBody::Observation(ObservationPayload {
                summary: SignalSummary::try_new("foreign review finding".to_owned()).ok()?,
                target_layer: Some(PreventionLayer::Guidance),
                witness: None,
            }),
        })
        .ok()?;
        let id1 = EventId::try_new(10, 1).ok()?;
        let id2 = EventId::try_new(12, 1).ok()?;
        drop(log.admit(id1, ev1).ok()?);
        drop(log.admit(id2, ev2).ok()?);

        let prefs = vec![PreferenceRule {
            rule_id: RuleId::try_new("local:old-rule".to_owned()).ok()?,
            title: SignalSummary::try_new("Old rule".to_owned()).ok()?,
            stratum: WorkStratum::L2,
            layer: PreventionLayer::Guidance,
            status: PreferenceStatus::Active,
            topic: RuleId::try_new("soft_limit_crossing".to_owned()).ok()?,
            affected_crates: AffectedCrates::empty(),
            linked_tags: LinkedTags::empty(),
            supersedes_rule: None,
        }];
        Some((log, prefs, oid, id1))
    }

    #[test]
    fn renders_report_propose_and_decide_in_text_and_json() {
        let checked = (|| -> Option<()> {
            let (mut log, mut prefs, oid, id1) = sample_log_and_prefs()?;
            let report = analyze_signal_log(&log, &prefs);
            let log_path = SignalLogPath::try_new("babl.jsonl".to_owned()).ok()?;
            let rep_out = BablFOutput::Report(BablFReportOutput {
                signal_log: log_path.clone(),
                preference_counts: BablFPreferenceCounts::from_rules(&report.preferences),
                report,
            });
            let rep_text = super::super::format_babl_f_output(&rep_out, OutputFormat::Text);
            assert!(rep_text.contains("Symbiote babl-f Report"));
            let rep_json: Value = serde_json::from_str(&super::super::format_babl_f_output(
                &rep_out,
                OutputFormat::Json,
            ))
            .ok()?;
            assert_eq!(rep_json["format_version"], 1);
            assert_eq!(rep_json["subcommand"], "report");

            let plan = plan_promotions(&log, &prefs);
            let prop_id = EventId::try_new(13, 1).ok()?;
            let prop_ev = plan.proposals[0].to_signal_event(oid.clone()).ok()?;
            drop(log.admit(prop_id, prop_ev).ok()?);
            let prop_out = BablFOutput::Propose(BablFProposeOutput {
                signal_log: log_path.clone(),
                commit_oid: oid.clone(),
                record_mode: BablFRecordMode::AppendToLog,
                recorded_event_ids: vec![prop_id],
                plan,
            });
            let prop_text = super::super::format_babl_f_output(&prop_out, OutputFormat::Text);
            assert!(prop_text.contains("Symbiote babl-f Promotion Plan"));
            let prop_json: Value = serde_json::from_str(&super::super::format_babl_f_output(
                &prop_out,
                OutputFormat::Json,
            ))
            .ok()?;
            assert_eq!(prop_json["format_version"], 1);
            assert_eq!(prop_json["subcommand"], "propose");

            let outcome = apply_human_ruling(
                &mut log,
                &mut prefs,
                RulingRequest {
                    event_id: EventId::try_new(14, 1).ok()?,
                    target_event: prop_id,
                    verdict: HumanVerdict::Accepted,
                    commit_oid: oid.clone(),
                    rationale: RationaleText::try_new("Accepted ruling.".to_owned()).ok()?,
                    trade_off: None,
                    supersedes_rule: Some(RuleId::try_new("local:old-rule".to_owned()).ok()?),
                    retirement_gate: None,
                },
            )
            .ok()?;
            let _ = id1;
            let dec_out = BablFOutput::Decide(BablFDecideOutput {
                signal_log: log_path,
                event_id: outcome.accepted_event_id,
                target_event: outcome.target_event,
                verdict: outcome.verdict,
                prior_status: outcome.prior_status,
                resulting_status: outcome.resulting_status,
                retirement_gate_status: Some(RetirementGateStatus::Satisfied),
                transitioned_rules: outcome.transitioned_rules,
                event: outcome.event,
            });
            let dec_text = super::super::format_babl_f_output(&dec_out, OutputFormat::Text);
            assert!(dec_text.contains("Symbiote babl-f Human Ruling"));
            assert!(dec_text.contains("local:old-rule -> superseded"));
            let dec_json: Value = serde_json::from_str(&super::super::format_babl_f_output(
                &dec_out,
                OutputFormat::Json,
            ))
            .ok()?;
            assert_eq!(dec_json["format_version"], 1);
            assert_eq!(dec_json["subcommand"], "decide");
            assert_eq!(dec_json["retirement_gate_status"], "satisfied");
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn renders_backtest_in_text_and_json() {
        let checked = (|| -> Option<()> {
            let bt_out = BablFOutput::Backtest(Box::new(
                super::format_babl_f_backtest::sample_backtest_output()?,
            ));
            let bt_text = super::super::format_babl_f_output(&bt_out, OutputFormat::Text);
            assert!(
                bt_text.contains("Symbiote babl-f Historical Backtest")
                    && bt_text.contains("pre_fix_witness: error: unwrap_used")
                    && bt_text.contains("candidate_check=verified")
                    && bt_text.contains("queued_task=T-BURNDOWN-CLIPPY")
                    && bt_text.contains("draft_branch=draft/unwrap changed_files=1")
            );
            let bt_json: Value = serde_json::from_str(&super::super::format_babl_f_output(
                &bt_out,
                OutputFormat::Json,
            ))
            .ok()?;
            assert_eq!(bt_json["format_version"], 1);
            assert_eq!(bt_json["subcommand"], "backtest");
            assert_eq!(bt_json["burndown"]["candidate_check"], "verified");
            if let BablFOutput::Backtest(mut minimal) = bt_out {
                minimal.pre_fix_witness = None;
                minimal.burndown.candidate_check = None;
                minimal.burndown.queued_task_id = None;
                minimal.burndown.draft_branch = None;
                let min_text = super::super::format_babl_f_output(
                    &BablFOutput::Backtest(minimal),
                    OutputFormat::Text,
                );
                assert!(
                    !min_text.contains("pre_fix_witness:")
                        && !min_text.contains("candidate_check=")
                        && !min_text.contains("queued_task=")
                        && !min_text.contains("draft_branch=")
                );
            }
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }
}

mod format_babl_f_backtest {
    use super::*;

    pub(super) fn sample_backtest_output()
    -> Option<symbiote_babl_runner::backtest::BablFBacktestOutput> {
        let oid = symbiote_babl::GitOid::try_new("a".repeat(40)).ok()?;
        let parent_oid = symbiote_babl::GitOid::try_new("b".repeat(40)).ok()?;
        let bt_rule = symbiote_babl::RuleId::try_new("clippy:unwrap".to_owned()).ok()?;
        let bt_fp = symbiote_babl::MaintenanceFootprint {
            spec_lines: symbiote_babl::FootprintLines::try_new(1).ok()?,
            spec_bytes: symbiote_babl::FootprintBytes::try_new(19).ok()?,
            pre_fix_runtime_ms: symbiote_babl::FootprintRuntimeMs::try_new(10).ok()?,
            post_fix_runtime_ms: symbiote_babl::FootprintRuntimeMs::try_new(5).ok()?,
            external_dependencies: symbiote_babl::FootprintDepsCount::try_new(0).ok()?,
        };
        let bt_event =
            symbiote_babl::build_backtest_signal_event(symbiote_babl::BacktestEventParams {
                fix_commit: oid.clone(),
                detector_kind: symbiote_babl::CandidateDetectorKind::ClippyConfig,
                rule_id: bt_rule.clone(),
                stratum: symbiote_babl::WorkStratum::L2,
                pre_fix_caught: true,
                post_fix_false_positives: 0,
                summary: symbiote_babl::SignalSummary::try_new(
                    "ToolCandidateBacktested".to_owned(),
                )
                .ok()?,
                affected_crates: symbiote_babl::AffectedCrates::empty(),
                linked_tags: symbiote_babl::LinkedTags::empty(),
                causal_parents: symbiote_babl::CausalParents::empty(),
            });
        Some(symbiote_babl_runner::backtest::BablFBacktestOutput {
            signal_log: symbiote_babl_runner::review::SignalLogPath::try_new(
                "signals.jsonl".to_owned(),
            )
            .ok()?,
            event_id: symbiote_event_log::EventId::try_new(15, 1).ok()?,
            fix_commit: oid,
            parent_commit: parent_oid,
            detector_kind: symbiote_babl::CandidateDetectorKind::ClippyConfig,
            candidate: symbiote_babl::CandidateSpec::try_new("clippy::unwrap_used".to_owned())
                .ok()?,
            rule_id: bt_rule,
            pre_fix_caught: true,
            pre_fix_witness: Some("error: unwrap_used".to_owned()),
            post_fix_false_positives: 0,
            verdict: symbiote_babl::BacktestVerdict::CleanCatch,
            footprint: bt_fp,
            cleaned_worktrees: 3,
            burndown: symbiote_babl_runner::backtest::BurndownReport {
                mode: symbiote_babl::BurndownMode::DraftBranch,
                gate_status: symbiote_babl::BurndownGateStatus::Permitted,
                candidate_check: Some(
                    symbiote_babl_runner::backtest::RatifiedCandidateCheck::Verified,
                ),
                autofix_tool: Some(symbiote_babl::AutofixToolKind::ClippyFix),
                plan_file: None,
                queued_task_id: Some("T-BURNDOWN-CLIPPY".to_owned()),
                draft_branch: Some("draft/unwrap".to_owned()),
                changed_files: vec!["src/lib.rs".to_owned()],
            },
            event: bt_event,
        })
    }

    #[test]
    fn formats_json_and_text_with_and_without_optional_fields() -> Result<(), String> {
        let mut full = sample_backtest_output().ok_or("sample backtest output must build")?;
        let json_str = super::super::format_babl_f_backtest(&full, OutputFormat::Json);
        let parsed: Value = serde_json::from_str(&json_str).map_err(|e| e.to_string())?;
        assert_eq!(parsed["format_version"], 1);
        assert_eq!(parsed["subcommand"], "backtest");
        assert_eq!(parsed["rule_id"], "clippy:unwrap");
        assert_eq!(parsed["burndown"]["candidate_check"], "verified");

        let full_text = super::super::format_babl_f_backtest(&full, OutputFormat::Text);
        assert!(full_text.contains("Symbiote babl-f Historical Backtest"));
        assert!(full_text.contains("signal_log: signals.jsonl"));
        assert!(full_text.contains("event_id: 15:1"));
        assert!(
            full_text
                .contains("candidate: [clippy_config] clippy::unwrap_used (rule=clippy:unwrap)")
        );
        assert!(
            full_text
                .contains("verdict: clean_catch (pre_fix_caught=true, post_fix_false_positives=0)")
        );
        assert!(full_text.contains("pre_fix_witness: error: unwrap_used"));
        assert!(full_text.contains("footprint: lines=1 bytes=19 pre_ms=10 post_ms=5 deps=0"));
        assert!(full_text.contains("cleaned_worktrees: 3"));
        assert!(full_text.contains("burndown: mode=draft_branch gate=permitted candidate_check=verified queued_task=T-BURNDOWN-CLIPPY draft_branch=draft/unwrap changed_files=1"));

        full.pre_fix_witness = None;
        full.burndown.candidate_check =
            Some(symbiote_babl_runner::backtest::RatifiedCandidateCheck::UnverifiedExplicitRuleId);
        let unverified_text = super::super::format_babl_f_backtest(&full, OutputFormat::Text);
        assert!(unverified_text.contains("candidate_check=unverified_explicit_rule_id"));
        assert!(!unverified_text.contains("pre_fix_witness:"));

        full.burndown.candidate_check = None;
        full.burndown.queued_task_id = None;
        full.burndown.draft_branch = None;
        let minimal_text = super::super::format_babl_f_backtest(&full, OutputFormat::Text);
        assert!(!minimal_text.contains("candidate_check="));
        assert!(!minimal_text.contains("queued_task="));
        assert!(!minimal_text.contains("draft_branch="));
        Ok(())
    }
}
