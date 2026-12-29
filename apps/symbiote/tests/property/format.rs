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
            fn accepts_up_to_current_version_and_rejects_future_versions(
                raw in prop_oneof![
                    Just(CliOutputFormatVersion::CURRENT.as_u8()),
                    Just(CliOutputFormatVersion::CURRENT.as_u8() + 1),
                    1u8..=u8::MAX,
                ]
            ) {
                let current = CliOutputFormatVersion::CURRENT.as_u8();
                for candidate in [raw, current, current + 1] {
                    if let Some(nz) = NonZeroU8::new(candidate) {
                        let parsed = CliOutputFormatVersion::try_new(nz);
                        if candidate <= current {
                            prop_assert_eq!(
                                parsed.ok().map(CliOutputFormatVersion::as_u8),
                                Some(candidate)
                            );
                        } else {
                            prop_assert!(parsed.is_err());
                        }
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
                    prop_assert_eq!(
                        CliOutputFormatVersion::default().as_u8(),
                        CliOutputFormatVersion::CURRENT.as_u8()
                    );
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
            half_minutes in 1u16..=29,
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
                    task_timeout: format!("PT{}M", 2 * half_minutes).parse().expect("valid duration"),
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
                    let soft = format!("PT{half_minutes}M");
                    let hard = format!("PT{}M", 2 * half_minutes);
                    prop_assert_eq!(val["task_soft_limit"].as_str(), Some(soft.as_str()));
                    prop_assert_eq!(val["task_timeout"].as_str(), Some(hard.as_str()));
                    let text = format_plan_dry_run(&summary, OutputFormat::Text);
                    let soft_line = format!("task_soft_limit: {soft}\n");
                    let hard_line = format!("task_timeout: {hard}\n");
                    prop_assert!(text.contains(&soft_line));
                    prop_assert!(text.contains(&hard_line));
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
                    event_log_tail_health: crate::status::EventLogTailHealth::Clean,
                    event_log_digest_status: if accepted % 2 == 0 {
                        symbiote_runtime::LogDigestStatus::Verified
                    } else {
                        symbiote_runtime::LogDigestStatus::LegacyUnchecked
                    },
                    context_log_tail_health: ContextLogTailHealth::Clean,
                    context_log_digest_status: if rejected % 2 == 0 {
                        symbiote_runtime::LogDigestStatus::Verified
                    } else {
                        symbiote_runtime::LogDigestStatus::LegacyUnchecked
                    },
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
                    if summary.event_log_digest_status.is_legacy_unchecked() {
                        prop_assert_eq!(val["event_log_digest_status"].as_str(), Some("legacy_unchecked"));
                    } else {
                        prop_assert!(val.get("event_log_digest_status").is_none());
                    }
                    if summary.context_log_digest_status.is_legacy_unchecked() {
                        prop_assert_eq!(val["context_log_digest_status"].as_str(), Some("legacy_unchecked"));
                    } else {
                        prop_assert!(val.get("context_log_digest_status").is_none());
                    }
                }
            }
        }

        #[test]
        fn text_and_json_cover_all_optional_sections_and_digest_statuses(
            has_session in any::<bool>(),
            session_count in 0usize..=2,
            has_warning in any::<bool>(),
            ev_legacy in any::<bool>(),
            ctx_legacy in any::<bool>(),
            has_jobs in any::<bool>(),
            has_final_context in any::<bool>(),
        ) {
            let Ok(state_dir) = StateDirPath::from_str(".symbiote/prop-text") else {
                return Err(TestCaseError::fail("state_dir"));
            };
            let multi_session = session_count > 1;
            let sessions = if session_count == 0 {
                crate::status::SessionRecordList::default()
            } else {
                let (Ok(ev1), Ok(ev2)) = (EventId::try_new(1, 1), EventId::try_new(1, 2)) else {
                    return Err(TestCaseError::fail("event ids"));
                };
                let mut recs = vec![symbiote_kernel::SessionRecord {
                    session_id: SessionId::const_new::<1>(),
                    status: symbiote_kernel::SessionStatus::Active,
                    initial_context_id: symbiote_context::ContextId::const_new::<1>(),
                    head: symbiote_context::ContextId::const_new::<1>(),
                    run_salt: None,
                    start_event: ev1,
                    steering_state: symbiote_kernel::CoordinatorSteeringState::Running,
                    late_notification_count:
                        symbiote_kernel::SessionLateNotificationCount::ZERO,
                }];
                if multi_session {
                    recs.push(symbiote_kernel::SessionRecord {
                        session_id: SessionId::const_new::<2>(),
                        status: symbiote_kernel::SessionStatus::Completed,
                        initial_context_id: symbiote_context::ContextId::const_new::<2>(),
                        head: symbiote_context::ContextId::const_new::<3>(),
                        run_salt: None,
                        start_event: ev2,
                        steering_state: symbiote_kernel::CoordinatorSteeringState::Paused,
                        late_notification_count:
                            symbiote_kernel::SessionLateNotificationCount::ZERO,
                    });
                }
                let Ok(list) = crate::status::SessionRecordList::try_new(recs) else {
                    return Err(TestCaseError::fail("sessions"));
                };
                list
            };
            let jobs = if has_jobs {
                let Ok(list) = JobStatusList::try_new(vec![JobStatusSummary {
                    job_id: JobId::const_new::<1>(),
                    scope: ROOT_SCOPE_ID,
                    transition: TransitionId::const_new::<1>(),
                    capability: CapabilityId::const_new::<1001>(),
                    phase: JobPhase::Running,
                    cancel_state: CancelRequestState::None,
                    producer: JobProducerProvenance::Unrecorded,
                    worktree_commits: crate::provenance::WorktreeCommitProvenance::Unrecorded,
                    reconciliations: crate::provenance::ReconcileProvenanceList::default(),
                }]) else {
                    return Err(TestCaseError::fail("jobs"));
                };
                list
            } else {
                JobStatusList::default()
            };
            let context_warning = if has_warning {
                crate::status::StatusDiagnostic::from_str("corrupt context").ok()
            } else {
                None
            };
            let final_context = if has_final_context {
                Context::try_new(vec!["goal".to_owned(), "done".to_owned()]).ok()
            } else {
                None
            };
            let summary = SessionStatusSummary {
                state_dir,
                session_id: if has_session { Some(SessionId::const_new::<1>()) } else { None },
                sessions,
                disposition: StatusDisposition::Active,
                context_status: ContextRecoveryStatus::Verified,
                context_warning,
                event_log_tail_health: crate::status::EventLogTailHealth::Clean,
                event_log_digest_status: if ev_legacy {
                    symbiote_runtime::LogDigestStatus::LegacyUnchecked
                } else {
                    symbiote_runtime::LogDigestStatus::Verified
                },
                context_log_tail_health: ContextLogTailHealth::Clean,
                context_log_digest_status: if ctx_legacy {
                    symbiote_runtime::LogDigestStatus::LegacyUnchecked
                } else {
                    symbiote_runtime::LogDigestStatus::Verified
                },
                provenance_log_tail_health: crate::status::ProvenanceLogTailHealth::Clean,
                accepted_events: EventCount::const_new::<2>(),
                rejected_events: EventCount::const_new::<1>(),
                admission_count: EventCount::const_new::<0>(),
                scope_rollup: ScopeRollupList::empty(),
                jobs,
                final_context,
            };

            let text = format_session_status(&summary, OutputFormat::Text);
            let expected_session = if has_session { "session_id: 1" } else { "session_id: none" };
            let expected_final = if has_final_context {
                "final_context: [goal, done]"
            } else {
                "final_context: <unavailable>"
            };
            prop_assert!(text.contains("Symbiote Session Status"));
            prop_assert!(text.contains(expected_session));
            prop_assert_eq!(text.contains("sessions:\n"), multi_session);
            prop_assert_eq!(text.contains("context_warning: corrupt context"), has_warning);
            prop_assert_eq!(text.contains("event_log_digest_status: legacy_unchecked"), ev_legacy);
            prop_assert_eq!(text.contains("context_log_digest_status: legacy_unchecked"), ctx_legacy);
            prop_assert_eq!(text.contains("job=1 "), has_jobs);
            prop_assert!(text.contains(expected_final));

            let json_str = format_session_status(&summary, OutputFormat::Json);
            let Ok(val) = serde_json::from_str::<Value>(&json_str) else {
                return Err(TestCaseError::fail("json"));
            };
            prop_assert_eq!(val.get("sessions").is_some(), multi_session);
            prop_assert_eq!(val.get("event_log_digest_status").is_some(), ev_legacy);
            prop_assert_eq!(val.get("context_log_digest_status").is_some(), ctx_legacy);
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
                        task_timeout: symbiote::TaskTimeout::DEFAULT,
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

mod complete_text_and_json_formatters {
    use core::str::FromStr;

    use proptest::prelude::*;
    use serde_json::Value;
    use symbiote_adapter_cli::{CliExecutionMode, WorkingDir};
    use symbiote_atlas::{ModelName, PatternId, PatternVersion};
    use symbiote_context::{Context, ContextId};
    use symbiote_event_log::EventId;
    use symbiote_kernel::{
        ArtifactDigest, CapabilityId, CoordinatorSteeringState, JobId, JobPhase, ROOT_SCOPE_ID,
        RetryWitnessId, RevisionId, ScopeDrainState, ScopeInstanceId, ScopeOutputState,
        ScopeRollup, SessionId, SessionLateNotificationCount, SessionRecord, SessionStatus,
    };
    use symbiote_petri::TransitionId;
    use symbiote_plan::{
        BoundGate, BoundGatePass, BoundTask, JoinedLeaves, MaxTaskTries, PlanTask, TaskAttempt,
        TaskId, TaskStatus, TaskTitle, TaskTryNumber,
    };
    use symbiote_runtime::{ArtifactStatus, ProducerDescriptor, ProducerPatternRef, ProviderName};
    use symbiote_scheduler::Capacity;
    #[cfg(feature = "sim")]
    use symbiote_sim::{FaultProfile, SimSeed, run_hierarchical_splice_demo, run_seed_sweep};

    #[cfg(feature = "sim")]
    use super::super::{format_demo_report, format_dst_reports};
    use super::super::{
        format_plan_dry_run, format_plan_run_summary, format_provider_schema,
        format_reconcile_summary, format_session_status, format_session_summary,
    };
    use crate::cli::{
        CliProviderChoice, MaxTicks, OutputFormat, PlanFilterMode, PlanPath, ProviderChoice,
        ReconcileEvidence, ResumeMode, StateDirPath,
    };
    use crate::plan_runner::{
        BlockedPollCount, CompiledStepList, CompiledStepSummary, PlanDryRunSummary, PlanRunSummary,
        SyntheticStepPresence,
    };
    use crate::provenance::{
        GitCommitOid, ReconcileProvenanceList, ReconcileRationaleProvenance,
        WorktreeCommitProvenance, WorktreeCommitSpan,
    };
    use crate::reconcile::{
        ReconcileResolution, ReconcileSummary, ReconciledJobEntry, ReconciledJobList,
    };
    use crate::session::{EventCount, ScopeRollupList, SessionSummary};
    use crate::status::{
        CancelRequestState, ContextLogTailHealth, ContextRecoveryStatus, JobProducerProvenance,
        JobStatusList, JobStatusSummary, ProvenanceLogTailHealth, SessionRecordList,
        SessionStatusSummary, StatusDiagnostic, StatusDisposition,
    };

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(4))]

        #[test]
        fn text_and_json_formatters_preserve_all_optional_and_nested_fields(
            seed in 1u64..=4,
            has_model in any::<bool>(),
            has_end_commit in any::<bool>(),
            has_witness in any::<bool>(),
            has_state_dir in any::<bool>(),
            has_warning in any::<bool>(),
        ) {
            // CliOutputFormatVersion FromStr & Display
            prop_assert_eq!(
                crate::CliOutputFormatVersion::from_str("1"),
                Ok(crate::CliOutputFormatVersion::CURRENT)
            );
            prop_assert!(crate::CliOutputFormatVersion::from_str("abc").is_err());
            prop_assert!(crate::CliOutputFormatVersion::from_str("2").is_err());
            prop_assert_eq!(crate::CliOutputFormatVersion::CURRENT.to_string(), "1");

            // Provider schema is always valid JSON object
            let schema_str = format_provider_schema();
            let schema_val = serde_json::from_str::<Value>(&schema_str);
            prop_assert!(schema_val.is_ok_and(|v| v.is_object()));

            // Demo & DST in Text mode
            #[cfg(feature = "sim")]
            {
                if let Ok(report) = run_hierarchical_splice_demo(seed, FaultProfile::clean()) {
                    let text = format_demo_report(&report, OutputFormat::Text);
                    let expected_seed = format!("seed: {seed}");
                    prop_assert!(text.contains("Symbiote Hierarchical WorkflowNet Splice Demo"));
                    prop_assert!(text.contains(&expected_seed));
                    prop_assert!(text.contains("parent=root"));
                }
                if let Ok(reports) = run_seed_sweep(seed, 1, FaultProfile::clean()) {
                    let text = format_dst_reports(SimSeed::new(seed), &reports, OutputFormat::Text);
                    let expected_start = format!("start_seed: {seed}");
                    prop_assert!(text.contains("Symbiote DST Chaos Sweep"));
                    prop_assert!(text.contains(&expected_start));
                }
            }

            // SessionSummary in Text mode with both root and child scopes
            if let (Ok(final_context), Ok(scope_rollup)) = (
                Context::try_new(vec!["goal".to_owned(), "done".to_owned()]),
                ScopeRollupList::try_new(vec![
                    ScopeRollup {
                        scope_id: ROOT_SCOPE_ID,
                        parent: None,
                        session_id: None,
                        revision: RevisionId::const_new::<1>(),
                        open_jobs: 0,
                        completed_jobs: 1,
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
                ]),
            ) {
                let summary = SessionSummary {
                    provider: ProviderChoice::Agy,
                    ticks: MaxTicks::const_new::<4>(),
                    accepted_events: EventCount::const_new::<3>(),
                    rejected_events: EventCount::const_new::<0>(),
                    splices_admitted: EventCount::const_new::<1>(),
                    final_context,
                    scope_rollup,
                };
                let text = format_session_summary(&summary, OutputFormat::Text);
                prop_assert!(text.contains("Symbiote Session Summary"));
                prop_assert!(text.contains("parent=root"));
                prop_assert!(text.contains("parent=1"));
            }

            // PlanDryRunSummary with ALL FIVE CompiledStepSummary variants (Text + Json)
            if let (Ok(plan_path), Ok(t1), Ok(t2), Ok(title1), Ok(wdir)) = (
                PlanPath::from_str("plan.yaml"),
                TaskId::from_str("T-1"),
                TaskId::from_str("T-2"),
                TaskTitle::from_str("Task 1"),
                WorkingDir::from_str("."),
            ) {
                let base_task = PlanTask::new(t1.clone(), title1, TaskStatus::Pending);
                if let (Ok(attempt), Ok(bound_no_att), Ok(bound_att_base), Ok(leaves)) = (
                    TaskAttempt::try_new(
                        TaskTryNumber::const_new::<1>(),
                        MaxTaskTries::const_new::<3>(),
                    ),
                    BoundTask::try_from_plan_task(CapabilityId::const_new::<1001>(), &base_task),
                    BoundTask::try_from_plan_task(CapabilityId::const_new::<1002>(), &base_task),
                    JoinedLeaves::try_new(vec![t1.clone(), t2]),
                ) && let (Ok(gate), Ok(gate_pass)) = (
                    BoundGate::try_new(CapabilityId::const_new::<2025>(), t1.clone(), attempt),
                    BoundGatePass::try_new(CapabilityId::const_new::<3049>(), t1, attempt),
                ) {
                    let bound_att = bound_att_base.with_attempt(attempt);
                    if let Ok(steps) = CompiledStepList::try_new(vec![
                        CompiledStepSummary::PlanFork { transition_id: TransitionId::const_new::<1>() },
                        CompiledStepSummary::Task {
                            transition_id: TransitionId::const_new::<2>(),
                            task: bound_no_att,
                            working_dir: wdir.clone(),
                        },
                        CompiledStepSummary::Task {
                            transition_id: TransitionId::const_new::<3>(),
                            task: bound_att,
                            working_dir: wdir.clone(),
                        },
                        CompiledStepSummary::Gate {
                            transition_id: TransitionId::const_new::<4>(),
                            gate,
                            working_dir: wdir,
                        },
                        CompiledStepSummary::GatePass {
                            transition_id: TransitionId::const_new::<5>(),
                            gate_pass,
                        },
                        CompiledStepSummary::PlanJoin {
                            transition_id: TransitionId::const_new::<6>(),
                            leaves,
                        },
                    ]) {
                        let dry = PlanDryRunSummary {
                            plan_path,
                            filter: PlanFilterMode::All,
                            provider: CliProviderChoice::Agy,
                            worker_mode: CliExecutionMode::ReadOnly,
                            capacity: Capacity::const_new::<2>(),
                            task_timeout: symbiote::TaskTimeout::DEFAULT,
                            task_count: EventCount::const_new::<1>(),
                            transition_count: EventCount::const_new::<6>(),
                            place_count: EventCount::const_new::<7>(),
                            has_plan_fork: SyntheticStepPresence::Present,
                            has_plan_join: SyntheticStepPresence::Present,
                            steps,
                        };
                        let dry_json = format_plan_dry_run(&dry, OutputFormat::Json);
                        let dry_val = serde_json::from_str::<Value>(&dry_json);
                        prop_assert!(dry_val.is_ok());
                        if let Ok(v) = dry_val {
                            prop_assert_eq!(v["steps"].as_array().map(Vec::len), Some(6));
                        }
                        let dry_text = format_plan_dry_run(&dry, OutputFormat::Text);
                        prop_assert!(dry_text.contains("Symbiote Compiled Plan (Dry Run)"));
                        prop_assert!(dry_text.contains("working_dir=synthetic"));
                    }
                }
            }

            // PlanRunSummary with state_dir Some/None in Text + Json
            if let (Ok(plan_path), Ok(final_context), Ok(sd)) = (
                PlanPath::from_str("plan.yaml"),
                Context::try_new(vec!["done".to_owned()]),
                StateDirPath::from_str(".sym"),
            ) {
                let run_sum = PlanRunSummary {
                    plan_path,
                    provider: CliProviderChoice::Codex,
                    worker_mode: CliExecutionMode::WorkspaceWrite,
                    filter: PlanFilterMode::Runnable,
                    capacity: Capacity::const_new::<2>(),
                    resume: ResumeMode::Fresh,
                    state_dir: if has_state_dir { Some(sd) } else { None },
                    session_id: SessionId::const_new::<1>(),
                    ticks: EventCount::const_new::<5>(),
                    blocked_polls: BlockedPollCount::const_new::<2>(),
                    accepted_events: EventCount::const_new::<5>(),
                    rejected_events: EventCount::const_new::<0>(),
                    splices_admitted: EventCount::const_new::<0>(),
                    task_count: EventCount::const_new::<1>(),
                    final_context,
                    scope_rollup: ScopeRollupList::empty(),
                };
                let run_text = format_plan_run_summary(&run_sum, OutputFormat::Text);
                prop_assert!(run_text.contains("Symbiote Plan Execution Summary"));
                prop_assert_eq!(run_text.contains("state_dir: .sym"), has_state_dir);
            }

            // SessionStatusSummary covering EVERY producer, worktree, reconciliation, multi-session, and optional branch
            if let (
                Ok(state_dir),
                Ok(digest_a),
                Ok(digest_b),
                Ok(digest_c),
                Ok(oid_a),
                Ok(oid_b),
                Ok(ev_rationale),
                Ok(diag),
                Ok(pat_id),
                Ok(model_name),
                Ok(provider_name),
                Ok(final_ctx),
                Ok(ev_s1),
                Ok(ev_s2),
            ) = (
                StateDirPath::from_str(".sym/status"),
                ArtifactDigest::from_bytes(b"artifact-a"),
                ArtifactDigest::from_bytes(b"artifact-b"),
                ArtifactDigest::from_bytes(b"artifact-c"),
                GitCommitOid::from_str("1".repeat(40).as_str()),
                GitCommitOid::from_str("2".repeat(40).as_str()),
                ReconcileEvidence::from_str("operator confirmed worker exited"),
                StatusDiagnostic::from_str("artifact digest mismatch"),
                PatternId::from_str("remediation"),
                ModelName::from_str("gpt-5"),
                ProviderName::try_new("codex".to_owned()),
                Context::try_new(vec!["ctx".to_owned()]),
                EventId::try_new(1, 1),
                EventId::try_new(1, 2),
            ) {
                let mut desc_full = if has_model {
                    ProducerDescriptor::new(
                        provider_name,
                        Some(model_name),
                        Some(digest_b.clone()),
                        Some(digest_c.clone()),
                    )
                    .with_pattern(ProducerPatternRef::new(pat_id, PatternVersion::const_new::<1>()))
                } else {
                    ProducerDescriptor::new(provider_name, None, None, None)
                };
                let _ = &mut desc_full;
                let witness = if has_witness { Some(RetryWitnessId::const_new::<9>()) } else { None };
                let recs = ReconcileProvenanceList::try_new(vec![
                    ReconcileRationaleProvenance::Resolved {
                        witness_id: witness,
                        artifact_digest: digest_a.clone(),
                        rationale: ev_rationale,
                    },
                    ReconcileRationaleProvenance::Unavailable {
                        witness_id: if has_witness { None } else { Some(RetryWitnessId::const_new::<10>()) },
                        artifact_digest: digest_b.clone(),
                        status: ArtifactStatus::Invalid,
                        diagnostic: Some(diag.clone()),
                    },
                ]);
                let jobs = recs.ok().and_then(|reconciliations| {
                    JobStatusList::try_new(vec![
                        JobStatusSummary {
                            job_id: JobId::const_new::<1>(),
                            scope: ROOT_SCOPE_ID,
                            transition: TransitionId::const_new::<1>(),
                            capability: CapabilityId::const_new::<1001>(),
                            phase: JobPhase::Succeeded,
                            cancel_state: CancelRequestState::None,
                            producer: JobProducerProvenance::Resolved {
                                descriptor_id: digest_a.clone(),
                                descriptor: desc_full,
                            },
                            worktree_commits: WorktreeCommitProvenance::Resolved {
                                artifact_digest: digest_b.clone(),
                                span: WorktreeCommitSpan {
                                    start_commit: oid_a,
                                    end_commit: if has_end_commit { Some(oid_b) } else { None },
                                },
                            },
                            reconciliations,
                        },
                        JobStatusSummary {
                            job_id: JobId::const_new::<2>(),
                            scope: ROOT_SCOPE_ID,
                            transition: TransitionId::const_new::<2>(),
                            capability: CapabilityId::const_new::<1002>(),
                            phase: JobPhase::InDoubt,
                            cancel_state: CancelRequestState::Requested,
                            producer: JobProducerProvenance::Unavailable {
                                descriptor_id: digest_c.clone(),
                                status: ArtifactStatus::DurablyMissing,
                                diagnostic: Some(diag.clone()),
                            },
                            worktree_commits: WorktreeCommitProvenance::Unavailable {
                                artifact_digest: digest_c,
                                status: ArtifactStatus::Invalid,
                                diagnostic: Some(diag.clone()),
                            },
                            reconciliations: ReconcileProvenanceList::default(),
                        },
                        JobStatusSummary {
                            job_id: JobId::const_new::<3>(),
                            scope: ROOT_SCOPE_ID,
                            transition: TransitionId::const_new::<3>(),
                            capability: CapabilityId::const_new::<1003>(),
                            phase: JobPhase::Created,
                            cancel_state: CancelRequestState::None,
                            producer: JobProducerProvenance::Unrecorded,
                            worktree_commits: WorktreeCommitProvenance::Unrecorded,
                            reconciliations: ReconcileProvenanceList::default(),
                        },
                    ])
                    .ok()
                });
                let sessions = SessionRecordList::try_new(vec![
                    SessionRecord {
                        session_id: SessionId::const_new::<1>(),
                        status: SessionStatus::Completed,
                        initial_context_id: ContextId::const_new::<1>(),
                        head: ContextId::const_new::<2>(),
                        run_salt: None,
                        start_event: ev_s1,
                        steering_state: CoordinatorSteeringState::Running,
                        late_notification_count: SessionLateNotificationCount::ZERO,
                    },
                    SessionRecord {
                        session_id: SessionId::const_new::<2>(),
                        status: SessionStatus::Active,
                        initial_context_id: ContextId::const_new::<3>(),
                        head: ContextId::const_new::<3>(),
                        run_salt: None,
                        start_event: ev_s2,
                        steering_state: CoordinatorSteeringState::Paused,
                        late_notification_count: SessionLateNotificationCount::ZERO,
                    },
                ]);
                if let (Some(jobs), Ok(sessions)) = (jobs, sessions) {
                    let status = SessionStatusSummary {
                        state_dir,
                        session_id: if has_warning { Some(SessionId::const_new::<1>()) } else { None },
                        sessions,
                        disposition: StatusDisposition::InDoubt,
                        context_status: ContextRecoveryStatus::Unavailable,
                        context_warning: if has_warning { Some(diag) } else { None },
                        event_log_tail_health: crate::status::EventLogTailHealth::Clean,
                        event_log_digest_status: if has_warning {
                            symbiote_runtime::LogDigestStatus::LegacyUnchecked
                        } else {
                            symbiote_runtime::LogDigestStatus::Verified
                        },
                        context_log_tail_health: ContextLogTailHealth::Clean,
                        context_log_digest_status: if has_warning {
                            symbiote_runtime::LogDigestStatus::LegacyUnchecked
                        } else {
                            symbiote_runtime::LogDigestStatus::Verified
                        },
                        provenance_log_tail_health: ProvenanceLogTailHealth::Clean,
                        accepted_events: EventCount::const_new::<4>(),
                        rejected_events: EventCount::const_new::<1>(),
                        admission_count: EventCount::const_new::<2>(),
                        scope_rollup: ScopeRollupList::empty(),
                        jobs,
                        final_context: if has_warning { Some(final_ctx) } else { None },
                    };
                    let st_json = format_session_status(&status, OutputFormat::Json);
                    let st_val = serde_json::from_str::<Value>(&st_json);
                    prop_assert!(st_val.is_ok());
                    if let Ok(v) = st_val {
                        prop_assert_eq!(v["sessions"].as_array().map(Vec::len), Some(2));
                        prop_assert_eq!(v["jobs"].as_array().map(Vec::len), Some(3));
                    }
                    let st_text = format_session_status(&status, OutputFormat::Text);
                    prop_assert!(st_text.contains("Symbiote Session Status"));
                    prop_assert!(st_text.contains("sessions:"));
                    prop_assert!(st_text.contains("reconcile witness="));

                    // Single-session status in Text mode (covers sessions.len() <= 1 false branch & final_context None/Some)
                    let mut single_status = status;
                    single_status.sessions = SessionRecordList::default();
                    let single_text = format_session_status(&single_status, OutputFormat::Text);
                    prop_assert!(!single_text.contains("\nsessions:\n"));
                }
            }

            // ReconcileSummary in Text mode with both Retried and Cancelled
            if let (Ok(state_dir), Ok(evidence), Ok(ev1), Ok(ev2)) = (
                StateDirPath::from_str(".sym/rec"),
                ReconcileEvidence::from_str("confirmed"),
                EventId::try_new(1, 2),
                EventId::try_new(1, 3),
            ) && let Ok(reconciled_jobs) = ReconciledJobList::try_new(vec![
                ReconciledJobEntry {
                    original_job: JobId::const_new::<1>(),
                    resolution: ReconcileResolution::Retried {
                        replacement_job: JobId::const_new::<2>(),
                        evidence_event: ev1,
                    },
                },
                ReconciledJobEntry {
                    original_job: JobId::const_new::<3>(),
                    resolution: ReconcileResolution::Cancelled { cancelled_event: ev2 },
                },
            ]) {
                let rec = ReconcileSummary {
                    state_dir,
                    session_id: SessionId::const_new::<1>(),
                    evidence,
                    reconciled_jobs,
                    remaining_in_doubt: EventCount::const_new::<0>(),
                    disposition: StatusDisposition::Active,
                };
                let text = format_reconcile_summary(&rec, OutputFormat::Text);
                prop_assert!(text.contains("resolution=retried"));
                prop_assert!(text.contains("resolution=cancelled"));
            }

            // WatchReport in Json and Text modes (Some/None last_completed_commit & event_id)
            if let (Ok(git_ref), Ok(repo_path), Ok(scratch_dir), Ok(signal_log_path), Ok(oid), Ok(ev1)) = (
                symbiote_babl_runner::watch::GitRefName::try_new("main".to_owned()),
                symbiote_babl_runner::watch::WatchRepoPath::try_new(".".to_owned()),
                symbiote_babl_runner::watch::WatchScratchDir::try_new("/tmp/w".to_owned()),
                symbiote_babl_runner::watch::SignalLogPath::try_new("/tmp/w/s.jsonl".to_owned()),
                symbiote_babl::GitOid::try_new("0123456789abcdef0123456789abcdef01234567"),
                EventId::try_new(7, 1),
            ) {
                let watch = symbiote_babl_runner::watch::WatchReport {
                    git_ref,
                    repo_path,
                    scratch_dir,
                    signal_log_path,
                    stop_reason: symbiote_babl_runner::watch::WatchStopReason::CompletedOnce,
                    cycles_executed: 1,
                    commits_evaluated: 1,
                    preemptions: 0,
                    signals_emitted: 1,
                    cleaned_worktrees: 1,
                    last_completed_commit: if has_warning { Some(oid.clone()) } else { None },
                    passes: vec![
                        symbiote_babl_runner::watch::WatchPassRecord {
                            commit_oid: oid.clone(),
                            pass: symbiote_babl_runner::watch::WatchPassKind::StaticVerify,
                            outcome: symbiote_babl_runner::watch::WatchPassOutcome::Passed,
                            elapsed_ms: 50,
                            event_id: Some(ev1),
                            seed_window: None,
                        },
                        symbiote_babl_runner::watch::WatchPassRecord {
                            commit_oid: oid,
                            pass: symbiote_babl_runner::watch::WatchPassKind::DstSweep,
                            outcome: symbiote_babl_runner::watch::WatchPassOutcome::Preempted,
                            elapsed_ms: 0,
                            event_id: None,
                            seed_window: if has_warning {
                                symbiote_babl_runner::watch::SeedWindow::try_new(
                                    0,
                                    crate::cli::SeedCount::const_new::<10>(),
                                )
                            } else {
                                None
                            },
                        },
                    ],
                    exploration: if has_warning {
                        Some(symbiote_babl_runner::watch::WatchExplorationSummary {
                            mode: symbiote_babl_runner::watch::WatchExplorationMode::Continuous,
                            seed_windows_executed: 1,
                            coverage_plateaus_detected: 1,
                            surviving_mutants_detected: 0,
                        })
                    } else {
                        None
                    },
                };
                let w_json = crate::format_watch_report(&watch, OutputFormat::Json);
                let parsed = serde_json::from_str::<Value>(&w_json);
                prop_assert!(parsed.is_ok());
                if let Ok(v) = parsed {
                    prop_assert_eq!(v["format_version"].as_u64(), Some(2));
                }
                let w_text = crate::format_watch_report(&watch, OutputFormat::Text);
                prop_assert!(w_text.contains("Symbiote Watch Report"));
            }

            if let (Ok(pack_id), Ok(pack_version), Ok(rev_range), Ok(base_oid), Ok(oid), Ok(krate), Ok(log_p)) = (
                symbiote_babl_runner::review::PackId::try_new("foreign-pack".to_owned()),
                symbiote_babl_runner::review::PackVersion::try_new("1.0.0".to_owned()),
                symbiote_babl_runner::review::RevisionRange::parse("main..HEAD"),
                symbiote_babl::GitOid::try_new("fedcba9876543210fedcba9876543210fedcba98"),
                symbiote_babl::GitOid::try_new("0123456789abcdef0123456789abcdef01234567"),
                symbiote_babl::CrateName::try_new("symbiote-babl".to_owned()),
                symbiote_babl_runner::review::SignalLogPath::try_new("signals.jsonl".to_owned()),
            ) && let Ok(affected_crates) = symbiote_babl::AffectedCrates::try_new(vec![krate])
            {
                let mut rev = symbiote_babl_runner::review::ReviewSummary {
                    pack_id,
                    pack_version,
                    pack_schema_version: symbiote_babl_runner::review::PackSchemaVersion::V1,
                    mode: symbiote_babl_runner::review::ReviewMode::ReadOnly,
                    isolation: symbiote_babl_runner::review::ReviewIsolation::RevisionPinnedRange,
                    rev_range,
                    base_commit_oid: base_oid,
                    head_commit_oid: oid,
                    stratum: symbiote_babl::WorkStratum::L4,
                    loaded_rubrics: vec!["rubrics/l4.md".to_owned()],
                    skipped_strata: vec![
                        symbiote_babl::WorkStratum::L3,
                        symbiote_babl::WorkStratum::L2,
                        symbiote_babl::WorkStratum::L1,
                    ],
                    hard_constraint_count: 1,
                    active_detector_count: 1,
                    changed_files: vec!["crates/symbiote-babl/src/lib.rs".to_owned()],
                    affected_crates,
                    omitted_affected_crates: 0,
                    omitted_linked_tags: 0,
                    output_log: None,
                    signals: Vec::new(),
                };
                let text_none = super::super::format_review_summary(&rev, OutputFormat::Text);
                prop_assert!(text_none.contains("output_log: none"));
                prop_assert!(!text_none.contains("omitted_affected_crates:"));
                prop_assert!(!text_none.contains("omitted_linked_tags:"));
                let json_none = super::super::format_review_summary(&rev, OutputFormat::Json);
                prop_assert!(json_none.contains("\"format_version\": 1"));
                prop_assert!(json_none.contains("\"omitted_affected_crates\": 0"));
                prop_assert!(json_none.contains("\"omitted_linked_tags\": 0"));
                rev.omitted_affected_crates = 2;
                rev.omitted_linked_tags = 9;
                rev.output_log = Some(log_p);
                let text_some = super::super::format_review_summary(&rev, OutputFormat::Text);
                prop_assert!(text_some.contains("omitted_affected_crates: 2"));
                prop_assert!(text_some.contains("omitted_linked_tags: 9"));
                prop_assert!(text_some.contains("output_log: signals.jsonl"));
                let json_some = super::super::format_review_summary(&rev, OutputFormat::Json);
                prop_assert!(json_some.contains("\"omitted_affected_crates\": 2"));
                prop_assert!(json_some.contains("\"omitted_linked_tags\": 9"));
                prop_assert!(json_some.contains("\"output_log\": \"signals.jsonl\""));
            }

            // Cover format_babl_f_output / report / propose / decide in Text and Json modes
            if let (Ok(oid), Ok(krate), Ok(log_p), Ok(rule_id), Ok(title), Ok(topic), Ok(rat)) = (
                symbiote_babl::GitOid::try_new("0123456789abcdef0123456789abcdef01234567"),
                symbiote_babl::CrateName::try_new("symbiote-babl".to_owned()),
                symbiote_babl_runner::review::SignalLogPath::try_new("babl.jsonl".to_owned()),
                symbiote_babl::RuleId::try_new("local:old".to_owned()),
                symbiote_babl::SignalSummary::try_new("Old".to_owned()),
                symbiote_babl::RuleId::try_new("soft_limit_crossing".to_owned()),
                symbiote_babl::RationaleText::try_new("Accepted.".to_owned()),
            ) && let (Ok(crates), Ok(id1), Ok(id2), Ok(id3), Ok(id4), Ok(s1), Ok(s2)) = (
                symbiote_babl::AffectedCrates::try_new(vec![krate]),
                EventId::try_new(10, 1),
                EventId::try_new(12, 1),
                EventId::try_new(13, 1),
                EventId::try_new(14, 1),
                symbiote_babl::SignalSummary::try_new("soft limit".to_owned()),
                symbiote_babl::SignalSummary::try_new("cross review".to_owned()),
            ) {
                let mut log = symbiote_babl::SignalLog::with_defaults();
                if let Ok(e1) = symbiote_babl::SignalEvent::try_new(symbiote_babl::SignalEventParams {
                    format_version: symbiote_babl::FormatVersion::V1,
                    source: symbiote_babl::SignalSource::SoftLimit,
                    stratum: symbiote_babl::WorkStratum::L2,
                    status: symbiote_babl::ClaimStatus::Observed,
                    commit_oid: oid.clone(),
                    affected_crates: crates.clone(),
                    linked_tags: symbiote_babl::LinkedTags::empty(),
                    causal_parents: symbiote_babl::CausalParents::empty(),
                    body: symbiote_babl::SignalBody::Observation(symbiote_babl::ObservationPayload {
                        summary: s1,
                        target_layer: Some(symbiote_babl::PreventionLayer::Evaluation),
                        witness: None,
                    }),
                }) {
                    drop(log.admit(id1, e1));
                }
                if let Ok(e2) = symbiote_babl::SignalEvent::try_new(symbiote_babl::SignalEventParams {
                    format_version: symbiote_babl::FormatVersion::V1,
                    source: symbiote_babl::SignalSource::CrossReview,
                    stratum: symbiote_babl::WorkStratum::L3,
                    status: symbiote_babl::ClaimStatus::Observed,
                    commit_oid: oid.clone(),
                    affected_crates: crates,
                    linked_tags: symbiote_babl::LinkedTags::empty(),
                    causal_parents: symbiote_babl::CausalParents::empty(),
                    body: symbiote_babl::SignalBody::Observation(symbiote_babl::ObservationPayload {
                        summary: s2,
                        target_layer: Some(symbiote_babl::PreventionLayer::Guidance),
                        witness: None,
                    }),
                }) {
                    drop(log.admit(id2, e2));
                }
                let mut prefs = vec![symbiote_babl::PreferenceRule {
                    rule_id: rule_id.clone(),
                    title,
                    stratum: symbiote_babl::WorkStratum::L2,
                    layer: symbiote_babl::PreventionLayer::Guidance,
                    status: symbiote_babl::PreferenceStatus::Active,
                    topic,
                    affected_crates: symbiote_babl::AffectedCrates::empty(),
                    linked_tags: symbiote_babl::LinkedTags::empty(),
                    supersedes_rule: None,
                }];
                let rep = symbiote_babl::analyze_signal_log(&log, &prefs);
                let rep_out = symbiote_babl_runner::babl_f::BablFOutput::Report(symbiote_babl_runner::babl_f::BablFReportOutput {
                    signal_log: log_p.clone(),
                    preference_counts: symbiote_babl_runner::babl_f::BablFPreferenceCounts::from_rules(
                        &rep.preferences,
                    ),
                    report: rep,
                });
                prop_assert!(
                    super::super::format_babl_f_output(&rep_out, OutputFormat::Text)
                        .contains("Symbiote babl-f Report")
                );
                prop_assert!(
                    super::super::format_babl_f_output(&rep_out, OutputFormat::Json)
                        .contains("\"format_version\": 1")
                );

                let plan = symbiote_babl::plan_promotions(&log, &prefs);
                if let Some(first_prop) = plan.proposals.first()
                    && let Ok(prop_ev) = first_prop.to_signal_event(oid.clone())
                {
                    drop(log.admit(id3, prop_ev));
                }
                let prop_out =
                    symbiote_babl_runner::babl_f::BablFOutput::Propose(symbiote_babl_runner::babl_f::BablFProposeOutput {
                        signal_log: log_p.clone(),
                        commit_oid: oid.clone(),
                        record_mode: symbiote_babl_runner::babl_f::BablFRecordMode::AppendToLog,
                        recorded_event_ids: vec![id3],
                        plan,
                    });
                prop_assert!(
                    super::super::format_babl_f_output(&prop_out, OutputFormat::Text)
                        .contains("Symbiote babl-f Promotion Plan")
                );
                prop_assert!(
                    super::super::format_babl_f_output(&prop_out, OutputFormat::Json)
                        .contains("\"subcommand\": \"propose\"")
                );

                if let Ok(outcome) = symbiote_babl::apply_human_ruling(
                    &mut log,
                    &mut prefs,
                    symbiote_babl::RulingRequest {
                        event_id: id4,
                        target_event: id3,
                        verdict: symbiote_babl::HumanVerdict::Accepted,
                        commit_oid: oid,
                        rationale: rat,
                        trade_off: None,
                        supersedes_rule: Some(rule_id),
                        retirement_gate: None,
                    },
                ) {
                    let dec_out =
                        symbiote_babl_runner::babl_f::BablFOutput::Decide(symbiote_babl_runner::babl_f::BablFDecideOutput {
                            signal_log: log_p,
                            event_id: outcome.accepted_event_id,
                            target_event: outcome.target_event,
                            verdict: outcome.verdict,
                            prior_status: outcome.prior_status,
                            resulting_status: outcome.resulting_status,
                            retirement_gate_status: if has_warning {
                                Some(symbiote_babl::RetirementGateStatus::Satisfied)
                            } else {
                                None
                            },
                            transitioned_rules: outcome.transitioned_rules,
                            event: outcome.event,
                        });
                    prop_assert!(
                        super::super::format_babl_f_output(&dec_out, OutputFormat::Text)
                            .contains("Symbiote babl-f Human Ruling")
                    );
                    prop_assert!(
                        super::super::format_babl_f_output(&dec_out, OutputFormat::Json)
                            .contains("\"subcommand\": \"decide\"")
                    );

                    if let (Ok(bt_sig), Ok(bt_id), Ok(bt_oid), Ok(bt_parent), Ok(bt_rule), Ok(bt_cand), Ok(bt_sum)) = (
                        symbiote_babl_runner::review::SignalLogPath::try_new("signals.jsonl".to_owned()),
                        symbiote_event_log::EventId::try_new(15, 1),
                        symbiote_babl::GitOid::try_new("0123456789abcdef0123456789abcdef01234567"),
                        symbiote_babl::GitOid::try_new("fedcba9876543210fedcba9876543210fedcba98"),
                        symbiote_babl::RuleId::try_new("clippy:unwrap".to_owned()),
                        symbiote_babl::CandidateSpec::try_new("clippy::unwrap_used".to_owned()),
                        symbiote_babl::SignalSummary::try_new("ToolCandidateBacktested".to_owned()),
                    ) {
                        let bt_fp = symbiote_babl::MaintenanceFootprint {
                            spec_lines: symbiote_babl::FootprintLines::const_new::<1>(),
                            spec_bytes: symbiote_babl::FootprintBytes::const_new::<19>(),
                            pre_fix_runtime_ms: symbiote_babl::FootprintRuntimeMs::const_new::<20>(),
                            post_fix_runtime_ms: symbiote_babl::FootprintRuntimeMs::const_new::<10>(),
                            external_dependencies: symbiote_babl::FootprintDepsCount::const_new::<0>(),
                        };
                        let bt_ev = symbiote_babl::build_backtest_signal_event(
                            symbiote_babl::BacktestEventParams {
                                fix_commit: bt_oid.clone(),
                                detector_kind: symbiote_babl::CandidateDetectorKind::ClippyConfig,
                                rule_id: bt_rule.clone(),
                                stratum: symbiote_babl::WorkStratum::L2,
                                pre_fix_caught: has_warning,
                                post_fix_false_positives: 0,
                                summary: bt_sum,
                                affected_crates: symbiote_babl::AffectedCrates::empty(),
                                linked_tags: symbiote_babl::LinkedTags::empty(),
                                causal_parents: symbiote_babl::CausalParents::empty(),
                            },
                        );
                        let bt_out = symbiote_babl_runner::babl_f::BablFOutput::Backtest(Box::new(
                            symbiote_babl_runner::backtest::BablFBacktestOutput {
                                signal_log: bt_sig,
                                event_id: bt_id,
                                fix_commit: bt_oid,
                                parent_commit: bt_parent,
                                detector_kind: symbiote_babl::CandidateDetectorKind::ClippyConfig,
                                candidate: bt_cand,
                                rule_id: bt_rule,
                                pre_fix_caught: has_warning,
                                pre_fix_witness: has_warning.then(|| "err".to_owned()),
                                post_fix_false_positives: 0,
                                verdict: symbiote_babl::check_backtest_verdict(has_warning, 0),
                                footprint: bt_fp,
                                cleaned_worktrees: 2,
                                burndown: symbiote_babl_runner::backtest::BurndownReport {
                                    mode: symbiote_babl::BurndownMode::Disabled,
                                    gate_status: symbiote_babl::BurndownGateStatus::Disabled,
                                    candidate_check: has_warning.then_some(
                                        symbiote_babl_runner::backtest::RatifiedCandidateCheck::Verified,
                                    ),
                                    autofix_tool: None,
                                    plan_file: None,
                                    queued_task_id: has_warning.then(|| "T-B".to_owned()),
                                    draft_branch: has_warning.then(|| "draft/b".to_owned()),
                                    changed_files: Vec::new(),
                                },
                                event: bt_ev,
                            },
                        ));
                        prop_assert!(
                            super::super::format_babl_f_output(&bt_out, OutputFormat::Text)
                                .contains("Symbiote babl-f Historical Backtest")
                        );
                        prop_assert!(
                            super::super::format_babl_f_output(&bt_out, OutputFormat::Json)
                                .contains("\"subcommand\": \"backtest\"")
                        );
                    }
                }
            }
        }
    }
}

mod format_babl_f_backtest {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(16))]

        #[test]
        fn formats_backtest_text_and_json_faithfully(
            has_witness in any::<bool>(),
            has_check in any::<bool>(),
            verified_check in any::<bool>(),
            has_task in any::<bool>(),
            has_branch in any::<bool>(),
        ) {
            if let (Ok(bt_sig), Ok(bt_id), Ok(bt_oid), Ok(bt_parent), Ok(bt_cand), Ok(bt_rule), Ok(bt_sum), Ok(lines), Ok(bytes), Ok(pre_ms), Ok(post_ms), Ok(deps)) = (
                symbiote_babl_runner::review::SignalLogPath::try_new("signals.jsonl".to_owned()),
                symbiote_event_log::EventId::try_new(15, 1),
                symbiote_babl::GitOid::try_new("a".repeat(40)),
                symbiote_babl::GitOid::try_new("b".repeat(40)),
                symbiote_babl::CandidateSpec::try_new("clippy::unwrap_used".to_owned()),
                symbiote_babl::RuleId::try_new("clippy:unwrap".to_owned()),
                symbiote_babl::SignalSummary::try_new("ToolCandidateBacktested".to_owned()),
                symbiote_babl::FootprintLines::try_new(1),
                symbiote_babl::FootprintBytes::try_new(19),
                symbiote_babl::FootprintRuntimeMs::try_new(10),
                symbiote_babl::FootprintRuntimeMs::try_new(5),
                symbiote_babl::FootprintDepsCount::try_new(0),
            ) {
                let fp = symbiote_babl::MaintenanceFootprint {
                    spec_lines: lines,
                    spec_bytes: bytes,
                    pre_fix_runtime_ms: pre_ms,
                    post_fix_runtime_ms: post_ms,
                    external_dependencies: deps,
                };
                let ev = symbiote_babl::build_backtest_signal_event(
                    symbiote_babl::BacktestEventParams {
                        fix_commit: bt_oid.clone(),
                        detector_kind: symbiote_babl::CandidateDetectorKind::ClippyConfig,
                        rule_id: bt_rule.clone(),
                        stratum: symbiote_babl::WorkStratum::L2,
                        pre_fix_caught: has_witness,
                        post_fix_false_positives: 0,
                        summary: bt_sum,
                        affected_crates: symbiote_babl::AffectedCrates::empty(),
                        linked_tags: symbiote_babl::LinkedTags::empty(),
                        causal_parents: symbiote_babl::CausalParents::empty(),
                    },
                );
                let check = has_check.then_some(if verified_check {
                    symbiote_babl_runner::backtest::RatifiedCandidateCheck::Verified
                } else {
                    symbiote_babl_runner::backtest::RatifiedCandidateCheck::UnverifiedExplicitRuleId
                });
                let output = symbiote_babl_runner::backtest::BablFBacktestOutput {
                    signal_log: bt_sig,
                    event_id: bt_id,
                    fix_commit: bt_oid,
                    parent_commit: bt_parent,
                    detector_kind: symbiote_babl::CandidateDetectorKind::ClippyConfig,
                    candidate: bt_cand,
                    rule_id: bt_rule,
                    pre_fix_caught: has_witness,
                    pre_fix_witness: has_witness.then(|| "err witness".to_owned()),
                    post_fix_false_positives: 0,
                    verdict: symbiote_babl::check_backtest_verdict(has_witness, 0),
                    footprint: fp,
                    cleaned_worktrees: 2,
                    burndown: symbiote_babl_runner::backtest::BurndownReport {
                        mode: symbiote_babl::BurndownMode::DraftBranch,
                        gate_status: symbiote_babl::BurndownGateStatus::Permitted,
                        candidate_check: check,
                        autofix_tool: None,
                        plan_file: None,
                        queued_task_id: has_task.then(|| "T-BURNDOWN-X".to_owned()),
                        draft_branch: has_branch.then(|| "draft/b".to_owned()),
                        changed_files: vec!["src/lib.rs".to_owned()],
                    },
                    event: ev,
                };
                let text = super::super::format_babl_f_backtest(&output, OutputFormat::Text);
                prop_assert!(text.contains("Symbiote babl-f Historical Backtest"));
                prop_assert!(text.contains("signal_log: signals.jsonl"));
                prop_assert!(text.contains("event_id: 15:1"));
                prop_assert!(text.contains("candidate: [clippy_config] clippy::unwrap_used (rule=clippy:unwrap)"));
                prop_assert!(text.contains("footprint: lines=1 bytes=19 pre_ms=10 post_ms=5 deps=0"));
                prop_assert!(text.contains("cleaned_worktrees: 2"));
                prop_assert_eq!(text.contains("pre_fix_witness: err witness"), has_witness);
                prop_assert_eq!(text.contains("candidate_check="), has_check);
                if let Some(c) = check {
                    let expected_check = format!("candidate_check={}", c.as_str());
                    prop_assert!(text.contains(&expected_check));
                }
                prop_assert_eq!(text.contains("queued_task=T-BURNDOWN-X"), has_task);
                prop_assert_eq!(text.contains("draft_branch=draft/b changed_files=1"), has_branch);

                let json_str = super::super::format_babl_f_backtest(&output, OutputFormat::Json);
                if let Ok(val) = serde_json::from_str::<serde_json::Value>(&json_str) {
                    prop_assert_eq!(val["format_version"].as_u64(), Some(1));
                    prop_assert_eq!(val["subcommand"].as_str(), Some("backtest"));
                    prop_assert_eq!(val["rule_id"].as_str(), Some("clippy:unwrap"));
                    prop_assert_eq!(
                        val["burndown"]["candidate_check"].as_str(),
                        check.map(symbiote_babl_runner::backtest::RatifiedCandidateCheck::as_str),
                    );
                } else {
                    prop_assert!(false, "backtest JSON must parse");
                }
            }
        }
    }
}

mod format_review_summary {
    use serde_json::Value;

    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(32))]

        #[test]
        fn formats_omitted_counts_and_output_log_in_text_and_json(
            omitted_crates in 0usize..=12,
            omitted_tags in 0usize..=24,
            has_log in any::<bool>(),
        ) {
            if let (Ok(pack_id), Ok(pack_version), Ok(rev_range), Ok(base_oid), Ok(oid), Ok(krate), Ok(log_p)) = (
                symbiote_babl_runner::review::PackId::try_new("foreign-pack".to_owned()),
                symbiote_babl_runner::review::PackVersion::try_new("1.0.0".to_owned()),
                symbiote_babl_runner::review::RevisionRange::parse("main..HEAD"),
                symbiote_babl::GitOid::try_new("fedcba9876543210fedcba9876543210fedcba98"),
                symbiote_babl::GitOid::try_new("0123456789abcdef0123456789abcdef01234567"),
                symbiote_babl::CrateName::try_new("symbiote-babl".to_owned()),
                symbiote_babl_runner::review::SignalLogPath::try_new("signals.jsonl".to_owned()),
            ) && let Ok(affected_crates) = symbiote_babl::AffectedCrates::try_new(vec![krate])
            {
                let summary = symbiote_babl_runner::review::ReviewSummary {
                    pack_id,
                    pack_version,
                    pack_schema_version: symbiote_babl_runner::review::PackSchemaVersion::V1,
                    mode: symbiote_babl_runner::review::ReviewMode::ReadOnly,
                    isolation: symbiote_babl_runner::review::ReviewIsolation::RevisionPinnedRange,
                    rev_range,
                    base_commit_oid: base_oid,
                    head_commit_oid: oid,
                    stratum: symbiote_babl::WorkStratum::L4,
                    loaded_rubrics: vec!["rubrics/l4.md".to_owned()],
                    skipped_strata: vec![
                        symbiote_babl::WorkStratum::L3,
                        symbiote_babl::WorkStratum::L2,
                        symbiote_babl::WorkStratum::L1,
                    ],
                    hard_constraint_count: 1,
                    active_detector_count: 1,
                    changed_files: vec!["crates/symbiote-babl/src/lib.rs".to_owned()],
                    affected_crates,
                    omitted_affected_crates: omitted_crates,
                    omitted_linked_tags: omitted_tags,
                    output_log: has_log.then_some(log_p),
                    signals: Vec::new(),
                };
                let text = super::super::format_review_summary(&summary, OutputFormat::Text);
                prop_assert!(text.contains("Symbiote Cross-Review Summary"));
                prop_assert!(
                    text.contains("base_commit_oid: fedcba9876543210fedcba9876543210fedcba98")
                );
                prop_assert!(
                    text.contains("head_commit_oid: 0123456789abcdef0123456789abcdef01234567")
                );
                prop_assert!(text.contains("  - rubrics/l4.md"));
                prop_assert_eq!(
                    text.contains(&format!("omitted_affected_crates: {omitted_crates}")),
                    omitted_crates > 0
                );
                prop_assert_eq!(
                    text.contains("omitted_affected_crates:"),
                    omitted_crates > 0
                );
                prop_assert_eq!(
                    text.contains(&format!("omitted_linked_tags: {omitted_tags}")),
                    omitted_tags > 0
                );
                prop_assert_eq!(text.contains("omitted_linked_tags:"), omitted_tags > 0);
                prop_assert_eq!(text.contains("output_log: signals.jsonl"), has_log);
                prop_assert_eq!(text.contains("output_log: none"), !has_log);

                let json_str = super::super::format_review_summary(&summary, OutputFormat::Json);
                if let Ok(val) = serde_json::from_str::<Value>(&json_str) {
                    prop_assert_eq!(val["format_version"].as_u64(), Some(1));
                    prop_assert_eq!(
                        val["base_commit_oid"].as_str(),
                        Some("fedcba9876543210fedcba9876543210fedcba98")
                    );
                    prop_assert_eq!(
                        val["head_commit_oid"].as_str(),
                        Some("0123456789abcdef0123456789abcdef01234567")
                    );
                    prop_assert_eq!(
                        val["omitted_affected_crates"].as_u64(),
                        u64::try_from(omitted_crates).ok()
                    );
                    prop_assert_eq!(
                        val["omitted_linked_tags"].as_u64(),
                        u64::try_from(omitted_tags).ok()
                    );
                    if has_log {
                        prop_assert_eq!(val["output_log"].as_str(), Some("signals.jsonl"));
                    } else {
                        prop_assert!(val["output_log"].is_null());
                    }
                } else {
                    prop_assert!(false, "review JSON must parse");
                }
            }
        }
    }
}
