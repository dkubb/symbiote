use core::num::NonZeroU8;
use core::str::FromStr;

use proptest::prelude::*;
use serde_json::Value;
use symbiote_adapter_cli::{CliExecutionMode, WorkingDir};
use symbiote_context::Context;
use symbiote_event_log::EventId;
use symbiote_kernel::{
    CapabilityId, JobId, JobPhase, ROOT_SCOPE_ID, RevisionId, ScopeDrainState, ScopeOutputState,
    ScopeRollup, SessionId,
};
use symbiote_petri::TransitionId;
use symbiote_plan::{BoundTask, PlanTask, TaskId, TaskStatus, TaskTitle};
use symbiote_scheduler::Capacity;
#[cfg(feature = "sim")]
use symbiote_sim::{FaultProfile, SimSeed, run_hierarchical_splice_demo, run_seed_sweep};

use super::{
    CliOutputFormatVersion, format_plan_dry_run, format_plan_run_summary, format_reconcile_summary,
    format_session_status, format_session_summary,
};
#[cfg(feature = "sim")]
use super::{format_demo_report, format_dst_reports};
use crate::cli::{
    CliProviderChoice, MaxTicks, OutputFormat, PlanFilterMode, PlanPath, ProviderChoice,
    ReconcileEvidence, ResumeMode, StateDirPath,
};
use crate::plan_runner::{
    BlockedPollCount, CompiledStepList, CompiledStepSummary, PlanDryRunSummary, PlanRunSummary,
    SyntheticStepPresence,
};
use crate::reconcile::{
    ReconcileResolution, ReconcileSummary, ReconciledJobEntry, ReconciledJobList,
};
use crate::session::{EventCount, ScopeRollupList, SessionSummary};
use crate::status::{
    CancelRequestState, ContextLogTailHealth, ContextRecoveryStatus, JobProducerProvenance,
    JobStatusList, JobStatusSummary, SessionStatusSummary, StatusDisposition,
};

mod cli_output_format_version {
    use super::*;

    mod as_u8 {
        use super::*;

        proptest! {
            #[test]
            fn accepts_only_version_one_and_returns_one(raw in 1u8..=u8::MAX) {
                if let Some(nz) = NonZeroU8::new(raw) {
                    let parsed = CliOutputFormatVersion::try_new(nz);
                    if raw == 1 {
                        prop_assert_eq!(parsed.ok().map(CliOutputFormatVersion::as_u8), Some(1));
                    } else {
                        prop_assert!(parsed.is_err());
                    }
                }
            }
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

            proptest! {
                #[test]
                fn always_matches_current_version(_seed in 0u8..=16) {
                    prop_assert_eq!(CliOutputFormatVersion::default(), CliOutputFormatVersion::CURRENT);
                    prop_assert_eq!(CliOutputFormatVersion::default().as_u8(), 1);
                }
            }
        }
    }
}

#[cfg(feature = "sim")]
mod format_demo_report {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(8))]

        #[test]
        fn json_output_always_emits_format_version_one(seed in 1u64..=16) {
            if let Ok(report) = run_hierarchical_splice_demo(seed, FaultProfile::clean()) {
                let json_str = format_demo_report(&report, OutputFormat::Json);
                let parsed = serde_json::from_str::<Value>(&json_str);
                prop_assert!(parsed.is_ok());
                if let Ok(val) = parsed {
                    prop_assert_eq!(
                        val["format_version"].as_u64(),
                        Some(u64::from(CliOutputFormatVersion::CURRENT.as_u8()))
                    );
                    prop_assert_eq!(val["seed"].as_u64(), Some(seed));
                }
            }
        }
    }
}

#[cfg(feature = "sim")]
mod format_dst_reports {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(6))]

        #[test]
        fn json_output_always_emits_format_version_one(start_seed in 1u64..=8, seeds in 1u64..=3) {
            if let Ok(reports) = run_seed_sweep(start_seed, seeds, FaultProfile::clean()) {
                let json_str = format_dst_reports(SimSeed::new(start_seed), &reports, OutputFormat::Json);
                let parsed = serde_json::from_str::<Value>(&json_str);
                prop_assert!(parsed.is_ok());
                if let Ok(val) = parsed {
                    prop_assert_eq!(
                        val["format_version"].as_u64(),
                        Some(u64::from(CliOutputFormatVersion::CURRENT.as_u8()))
                    );
                    prop_assert_eq!(val["start_seed"].as_u64(), Some(start_seed));
                    prop_assert_eq!(val["seeds_executed"].as_u64(), Some(seeds));
                }
            }
        }
    }
}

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
                Some(ticks_dom),
                Some(accepted_dom),
                Some(rejected_dom),
                Some(splices_dom),
                Ok(final_context),
                Ok(scope_rollup),
            ) = (
                MaxTicks::try_from_usize(ticks),
                EventCount::try_from_usize(accepted),
                EventCount::try_from_usize(rejected),
                EventCount::try_from_usize(splices),
                Context::try_new(items.clone()),
                ScopeRollupList::try_new(vec![ScopeRollup {
                    scope_id: ROOT_SCOPE_ID,
                    parent: None,
                    session_id: None,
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
                    prop_assert_eq!(
                        val["format_version"].as_u64(),
                        Some(u64::from(CliOutputFormatVersion::CURRENT.as_u8()))
                    );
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

mod format_plan_dry_run {
    use super::*;

    proptest! {
        #[test]
        fn json_output_always_emits_format_version_one(
            provider_idx in 0usize..2,
            filter_idx in 0usize..3,
            capacity_raw in 1usize..=8,
        ) {
            let provider = CliProviderChoice::members()[provider_idx];
            let filter = PlanFilterMode::members()[filter_idx];
            if let (Ok(plan_path), Ok(task_id), Ok(title), Ok(wdir), Some(capacity)) = (
                PlanPath::from_str("plan.yaml"),
                TaskId::from_str("T-1"),
                TaskTitle::from_str("Task 1"),
                WorkingDir::from_str("."),
                Capacity::try_from_usize(capacity_raw),
            ) && let Ok(task) = BoundTask::try_from_plan_task(
                CapabilityId::const_new::<1001>(),
                &PlanTask::new(task_id, title, TaskStatus::Pending),
            ) && let Ok(steps) = CompiledStepList::try_new(vec![CompiledStepSummary::Task {
                transition_id: TransitionId::const_new::<1>(),
                task,
                working_dir: wdir,
            }]) {
                let summary = PlanDryRunSummary {
                    plan_path,
                    filter,
                    provider,
                    worker_mode: CliExecutionMode::ReadOnly,
                    capacity,
                    task_count: EventCount::const_new::<1>(),
                    transition_count: EventCount::const_new::<1>(),
                    place_count: EventCount::const_new::<2>(),
                    has_plan_fork: SyntheticStepPresence::Absent,
                    has_plan_join: SyntheticStepPresence::Absent,
                    steps,
                };
                let json_str = format_plan_dry_run(&summary, OutputFormat::Json);
                let parsed = serde_json::from_str::<Value>(&json_str);
                prop_assert!(parsed.is_ok());
                if let Ok(val) = parsed {
                    prop_assert_eq!(
                        val["format_version"].as_u64(),
                        Some(u64::from(CliOutputFormatVersion::CURRENT.as_u8()))
                    );
                    prop_assert_eq!(val["mode"].as_str(), Some("dry-run"));
                    prop_assert_eq!(val["provider"].as_str(), Some(provider.as_str()));
                }
            }
        }
    }
}

mod format_plan_run_summary {
    use super::*;

    proptest! {
        #[test]
        fn json_output_always_emits_format_version_one(
            ticks in 1usize..200,
            blocked_polls in 0u64..200,
            accepted in 1usize..200,
        ) {
            if let (Ok(plan_path), Some(ticks_dom), Ok(blocked_dom), Some(accepted_dom), Ok(final_context)) = (
                PlanPath::from_str("plan.yaml"),
                EventCount::try_from_usize(ticks),
                BlockedPollCount::try_new(blocked_polls),
                EventCount::try_from_usize(accepted),
                Context::try_new(vec!["done".to_owned()]),
            ) {
                let summary = PlanRunSummary {
                    plan_path,
                    provider: CliProviderChoice::Agy,
                    worker_mode: CliExecutionMode::ReadOnly,
                    filter: PlanFilterMode::Runnable,
                    capacity: Capacity::const_new::<2>(),
                    resume: ResumeMode::Fresh,
                    state_dir: None,
                    session_id: SessionId::const_new::<1>(),
                    ticks: ticks_dom,
                    blocked_polls: blocked_dom,
                    accepted_events: accepted_dom,
                    rejected_events: EventCount::const_new::<0>(),
                    splices_admitted: EventCount::const_new::<0>(),
                    task_count: EventCount::const_new::<1>(),
                    final_context,
                    scope_rollup: ScopeRollupList::empty(),
                };
                let json_str = format_plan_run_summary(&summary, OutputFormat::Json);
                let parsed = serde_json::from_str::<Value>(&json_str);
                prop_assert!(parsed.is_ok());
                if let Ok(val) = parsed {
                    prop_assert_eq!(
                        val["format_version"].as_u64(),
                        Some(u64::from(CliOutputFormatVersion::CURRENT.as_u8()))
                    );
                    prop_assert_eq!(val["mode"].as_str(), Some("execute"));
                    prop_assert_eq!(val["ticks"].as_u64(), Some(ticks as u64));
                }
            }
        }
    }
}

mod format_session_status {
    use super::*;

    proptest! {
        #[test]
        fn json_output_always_emits_format_version_one(
            disp_idx in 0usize..StatusDisposition::members().len(),
            accepted in 0usize..200,
            rejected in 0usize..50,
            phase_idx in 0usize..JobPhase::members().len(),
        ) {
            let disposition = StatusDisposition::members()[disp_idx];
            let phase = JobPhase::members()[phase_idx];
            if let (Ok(state_dir), Some(accepted_dom), Some(rejected_dom), Ok(jobs)) = (
                StateDirPath::from_str(".symbiote/prop"),
                EventCount::try_from_usize(accepted),
                EventCount::try_from_usize(rejected),
                JobStatusList::try_new(vec![JobStatusSummary {
                    job_id: JobId::const_new::<1>(),
                    scope: ROOT_SCOPE_ID,
                    transition: TransitionId::const_new::<1>(),
                    capability: CapabilityId::const_new::<1001>(),
                    phase,
                    cancel_state: CancelRequestState::None,
                    producer: JobProducerProvenance::Unrecorded,
                    worktree_commits: crate::provenance::WorktreeCommitProvenance::Unrecorded,
                    reconciliations: crate::provenance::ReconcileProvenanceList::default(),
                }]),
            ) {
                let summary = SessionStatusSummary {
                    state_dir,
                    session_id: Some(SessionId::const_new::<1>()),
                    sessions: crate::status::SessionRecordList::default(),
                    disposition,
                    context_status: ContextRecoveryStatus::Verified,
                    context_warning: None,
                    event_log_tail_health: symbiote_runtime::LogTailHealth::Clean,
                    context_log_tail_health: ContextLogTailHealth::Clean,
                    provenance_log_tail_health: crate::status::ProvenanceLogTailHealth::Missing,
                    accepted_events: accepted_dom,
                    rejected_events: rejected_dom,
                    admission_count: EventCount::const_new::<0>(),
                    scope_rollup: ScopeRollupList::empty(),
                    jobs,
                    final_context: None,
                };
                let json_str = format_session_status(&summary, OutputFormat::Json);
                let parsed = serde_json::from_str::<Value>(&json_str);
                prop_assert!(parsed.is_ok());
                if let Ok(val) = parsed {
                    prop_assert_eq!(
                        val["format_version"].as_u64(),
                        Some(u64::from(CliOutputFormatVersion::CURRENT.as_u8()))
                    );
                    prop_assert_eq!(val["disposition"].as_str(), Some(disposition.as_str()));
                    prop_assert_eq!(val["jobs"][0]["phase"].as_str(), Some(phase.as_str()));
                }
            }
        }
    }
}

mod format_reconcile_summary {
    use super::*;

    proptest! {
        #[test]
        fn json_output_always_emits_format_version_one(
            remaining in 0usize..16,
            is_cancelled in any::<bool>(),
        ) {
            if let (Ok(state_dir), Ok(evidence), Some(remaining_dom), Ok(ev_id)) = (
                StateDirPath::from_str(".symbiote/rec"),
                ReconcileEvidence::from_str("operator confirmed worker exit"),
                EventCount::try_from_usize(remaining),
                EventId::try_new(1, 5),
            ) {
                let resolution = if is_cancelled {
                    ReconcileResolution::Cancelled { cancelled_event: ev_id }
                } else {
                    ReconcileResolution::Retried {
                        replacement_job: JobId::const_new::<2>(),
                        evidence_event: ev_id,
                    }
                };
                if let Ok(reconciled_jobs) = ReconciledJobList::try_new(vec![ReconciledJobEntry {
                    original_job: JobId::const_new::<1>(),
                    resolution,
                }]) {
                    let summary = ReconcileSummary {
                        state_dir,
                        session_id: SessionId::const_new::<1>(),
                        evidence,
                        reconciled_jobs,
                        remaining_in_doubt: remaining_dom,
                        disposition: StatusDisposition::Active,
                    };
                    let json_str = format_reconcile_summary(&summary, OutputFormat::Json);
                    let parsed = serde_json::from_str::<Value>(&json_str);
                    prop_assert!(parsed.is_ok());
                    if let Ok(val) = parsed {
                        prop_assert_eq!(
                            val["format_version"].as_u64(),
                            Some(u64::from(CliOutputFormatVersion::CURRENT.as_u8()))
                        );
                        prop_assert_eq!(val["remaining_in_doubt"].as_u64(), Some(remaining as u64));
                    }
                }
            }
        }
    }
}

mod format_plan_execution_output {
    use super::*;
    use crate::plan_runner::PlanExecutionOutput;

    proptest! {
        #[test]
        fn dispatches_dry_run_and_executed_variants_faithfully(
            is_dry_run in any::<bool>(),
            is_json in any::<bool>(),
            ticks in 1usize..64,
        ) {
            let format = if is_json { OutputFormat::Json } else { OutputFormat::Text };
            if is_dry_run {
                if let (Ok(plan_path), Ok(steps)) = (
                    PlanPath::from_str("plan.yaml"),
                    CompiledStepList::try_new(Vec::new()),
                ) {
                    let summary = PlanDryRunSummary {
                        plan_path,
                        filter: PlanFilterMode::Runnable,
                        provider: CliProviderChoice::Agy,
                        worker_mode: CliExecutionMode::ReadOnly,
                        capacity: Capacity::const_new::<2>(),
                        task_count: EventCount::const_new::<1>(),
                        transition_count: EventCount::const_new::<1>(),
                        place_count: EventCount::const_new::<2>(),
                        has_plan_fork: SyntheticStepPresence::Absent,
                        has_plan_join: SyntheticStepPresence::Absent,
                        steps,
                    };
                    let expected = format_plan_dry_run(&summary, format);
                    let actual = super::super::format_plan_execution_output(
                        &PlanExecutionOutput::DryRun(summary),
                        format,
                    );
                    prop_assert_eq!(actual, expected);
                }
            } else if let (Ok(plan_path), Some(ticks_dom), Ok(final_context)) = (
                PlanPath::from_str("plan.yaml"),
                EventCount::try_from_usize(ticks),
                Context::try_new(vec!["done".to_owned()]),
            ) {
                let summary = PlanRunSummary {
                    plan_path,
                    provider: CliProviderChoice::Agy,
                    worker_mode: CliExecutionMode::ReadOnly,
                    filter: PlanFilterMode::Runnable,
                    capacity: Capacity::const_new::<2>(),
                    resume: ResumeMode::Fresh,
                    state_dir: None,
                    session_id: SessionId::const_new::<1>(),
                    ticks: ticks_dom,
                    blocked_polls: BlockedPollCount::const_new::<0>(),
                    accepted_events: EventCount::const_new::<1>(),
                    rejected_events: EventCount::const_new::<0>(),
                    splices_admitted: EventCount::const_new::<0>(),
                    task_count: EventCount::const_new::<1>(),
                    final_context,
                    scope_rollup: ScopeRollupList::empty(),
                };
                let expected = format_plan_run_summary(&summary, format);
                let actual = super::super::format_plan_execution_output(
                    &PlanExecutionOutput::Executed(summary),
                    format,
                );
                prop_assert_eq!(actual, expected);
            }
        }
    }
}

mod format_cli_error {
    use super::*;
    use crate::session::AppError;

    proptest! {
        #[test]
        fn json_error_always_emits_format_version_one_and_preserves_message(
            detail in "[a-zA-Z0-9 _:-]{1,48}",
        ) {
            let err = AppError::Io { operation: "read state", detail };
            let rendered = super::super::format_cli_error(&err, OutputFormat::Json);
            let parsed = serde_json::from_str::<Value>(&rendered);
            prop_assert!(parsed.is_ok());
            if let Ok(val) = parsed {
                prop_assert_eq!(
                    val["format_version"].as_u64(),
                    Some(u64::from(CliOutputFormatVersion::CURRENT.as_u8()))
                );
                prop_assert_eq!(val["error"]["kind"].as_str(), Some("io"));
                let expected_msg = err.to_string();
                prop_assert_eq!(val["error"]["message"].as_str(), Some(expected_msg.as_str()));
            }
            let text = super::super::format_cli_error(&err, OutputFormat::Text);
            prop_assert_eq!(text, format!("error: {err}"));
        }
    }
}
