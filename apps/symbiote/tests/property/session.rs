use core::str::FromStr;
use std::collections::VecDeque;

use proptest::prelude::*;
use serde_json::json;
use symbiote_adapter_cli::{
    CliExecutionMode, CliProviderKind, CliWorkerPort, FakeProcessRunner, ModelName,
};
use symbiote_adapter_llm::EndpointUrl;
use symbiote_kernel::JobId;
use symbiote_petri::GuardTag;
use symbiote_runtime::{DispatchedJob, WorkerError, WorkerPort, WorkerReport};
use verin::ClosedSet;

use super::{
    AppError, CAP_PLAN, CliExitCode, EventCount, HaltKind, build_cli_provider_config,
    execute_session_with_worker, resolve_openresponses_config, starter_catalog_ids,
};
use crate::cli::{GoalText, MaxTicks, OutputFormat, ProviderChoice, RunOptions};

mod cli_exit_code {
    use super::*;

    proptest! {
        #[test]
        fn index_wire_and_byte_code_round_trip(idx in 0usize..6) {
            let code = CliExitCode::members()[idx];
            prop_assert_eq!(code.index(), idx);
            prop_assert_eq!(CliExitCode::verus_from_index(idx), Some(code));
            prop_assert_eq!(CliExitCode::parse(code.as_str()), Ok(code));
            prop_assert_eq!(CliExitCode::from_str(code.as_str()), Ok(code));
            prop_assert_eq!(CliExitCode::verus_parse_bytes(code.as_str().as_bytes()), Some(code));
            prop_assert_eq!(code.to_string(), code.as_str());
            prop_assert!(code.as_u8() <= 4 || code.as_u8() == crate::EXIT_CODE_INTERRUPTED);
            prop_assert_eq!(code.is_success(), code.as_u8() == 0);
        }
    }
}

mod app_error {
    use super::*;
    use crate::cli::CliParseError;
    use crate::session::BudgetStopResumability;

    mod cli_exit_code {
        use super::*;

        proptest! {
            #[test]
            fn always_returns_non_success_code_matching_resumability(
                resumable in any::<bool>(),
                is_tick in any::<bool>(),
                ticks in 1usize..=10_000,
                polls in 1usize..=172_800,
            ) {
                let resumability = if resumable {
                    BudgetStopResumability::Resumable
                } else {
                    BudgetStopResumability::Transient
                };
                let expected = if resumable {
                    CliExitCode::ResumableStop
                } else {
                    CliExitCode::Failure
                };
                if is_tick {
                    if let Some(limit) = MaxTicks::try_from_usize(ticks) {
                        let err = AppError::TickBudgetExceeded { limit, resumability };
                        prop_assert_eq!(err.cli_exit_code(), expected);
                        prop_assert!(!err.cli_exit_code().is_success());
                    }
                } else if let Some(Ok(limit)) = u32::try_from(polls)
                    .ok()
                    .and_then(core::num::NonZeroU32::new)
                    .map(crate::cli::MaxBlockedPolls::try_new)
                {
                    let err = AppError::BlockedPollBudgetExceeded { limit, resumability };
                    prop_assert_eq!(err.cli_exit_code(), expected);
                    prop_assert!(!err.cli_exit_code().is_success());
                }
                let parse_err = AppError::from(CliParseError::MissingSubcommand);
                prop_assert_eq!(parse_err.cli_exit_code(), CliExitCode::Usage);
                let in_doubt = AppError::JobsInDoubt(crate::plan_runner::InDoubtJobList::default());
                prop_assert_eq!(in_doubt.cli_exit_code(), CliExitCode::InDoubt);
                let halted = AppError::SessionHalted(HaltKind::Idle);
                prop_assert_eq!(halted.cli_exit_code(), CliExitCode::Failure);
            }
        }
    }

    mod exit_code {
        use super::*;

        proptest! {
            #[test]
            fn matches_cli_exit_code_as_u8(resumable in any::<bool>()) {
                let resumability = if resumable {
                    BudgetStopResumability::Resumable
                } else {
                    BudgetStopResumability::Transient
                };
                let err = AppError::TickBudgetExceeded {
                    limit: MaxTicks::const_new::<1>(),
                    resumability,
                };
                prop_assert_eq!(err.exit_code(), err.cli_exit_code().as_u8());
                prop_assert_ne!(err.exit_code(), 0);
            }
        }
    }
}

mod event_count {
    use super::*;

    proptest! {
        #[test]
        fn as_usize_matches_validated_count(raw in 0usize..=1_000_000) {
            let count = EventCount::try_from_usize(raw);
            prop_assert_eq!(count.map(EventCount::as_usize), Some(raw));
        }
    }
}

mod halt_kind {
    use super::*;

    proptest! {
        #[test]
        fn index_and_wire_representation_round_trip(idx in 0usize..2) {
            let kind = HaltKind::members()[idx];
            prop_assert_eq!(kind.index(), idx);
            prop_assert_eq!(HaltKind::verus_from_index(idx), Some(kind));
            prop_assert_eq!(HaltKind::parse(kind.as_str()), Ok(kind));
            prop_assert_eq!(HaltKind::from_str(kind.as_str()), Ok(kind));
            prop_assert_eq!(HaltKind::verus_parse_bytes(kind.as_str().as_bytes()), Some(kind));
            prop_assert_eq!(kind.to_string(), kind.as_str());
        }
    }
}

mod resolve_openresponses_config {
    use super::*;

    proptest! {
        #[test]
        fn prefers_explicit_flags_over_environment_and_redacts_secret_tokens(
            host in "[a-z0-9]{1,12}",
            model in "[a-zA-Z0-9._-]{1,24}",
            secret in "sk-[a-zA-Z0-9]{8,20}",
        ) {
            let flag_url = format!("https://{host}.example.com/v1");
            if let (Ok(goal), Ok(parsed_model), Ok(parsed_url)) = (
                GoalText::from_str("goal"),
                ModelName::try_new(model.clone()),
                EndpointUrl::try_new(flag_url.clone()),
            ) {
                let opts = RunOptions {
                    provider: ProviderChoice::OpenResponses,
                    goal,
                    model: Some(parsed_model),
                    base_url: Some(parsed_url),
                    worker_mode: CliExecutionMode::ReadOnly,
        env_passthrough: crate::CliEnvPassthrough::empty(),
                    max_ticks: MaxTicks::const_new::<32>(),
                    format: OutputFormat::Text,
                };
                let resolved = resolve_openresponses_config(&opts, |key| match key {
                    "OPENRESPONSES_BASE_URL" => Some("https://fallback.example.com/v1".to_owned()),
                    "OPENRESPONSES_MODEL" => Some("fallback-model".to_owned()),
                    "OPENRESPONSES_API_KEY" => Some(secret.clone()),
                    _ => None,
                });
                prop_assert!(resolved.is_ok());
                if let Ok(cfg) = resolved {
                    prop_assert_eq!(cfg.base_url().as_str(), flag_url.as_str());
                    prop_assert_eq!(cfg.model.as_str(), model.as_str());
                    prop_assert_eq!(
                        cfg.bearer_token()
                            .map(symbiote_adapter_llm::BearerToken::expose_secret),
                        Some(secret.as_str())
                    );
                    let rendered = format!("{cfg:?}");
                    prop_assert!(!rendered.contains(&secret));
                }
            }
        }
    }
}

mod execute_session_with_worker {
    use super::*;

    struct PropDelayedWorker {
        empty_polls: usize,
        complete_jobs: bool,
        plan_note: String,
        verify_note: String,
        pending: VecDeque<Option<WorkerReport<String>>>,
    }

    impl PropDelayedWorker {
        const fn new(
            empty_polls: usize,
            complete_jobs: bool,
            plan_note: String,
            verify_note: String,
        ) -> Self {
            Self { empty_polls, complete_jobs, plan_note, verify_note, pending: VecDeque::new() }
        }
    }

    impl WorkerPort<String> for PropDelayedWorker {
        fn producer_provenance(
            &self,
            _job: &DispatchedJob<String>,
        ) -> symbiote_runtime::ProducerProvenance {
            symbiote_runtime::ProducerProvenance::Synthetic
        }

        fn dispatch(&mut self, job: DispatchedJob<String>) -> Result<(), WorkerError> {
            let note = if *job.input.capability() == CAP_PLAN {
                self.plan_note.clone()
            } else {
                self.verify_note.clone()
            };
            self.pending.push_back(Some(WorkerReport::Started { job: job.job_id }));
            for _ in 0..self.empty_polls {
                self.pending.push_back(None);
            }
            if self.complete_jobs {
                self.pending.push_back(Some(WorkerReport::Succeeded {
                    job: job.job_id,
                    outcome: GuardTag::const_new::<1>(),
                    context_delta: vec![note],
                    expansion: None,
                }));
            }
            Ok(())
        }

        fn send_cancel(&mut self, _job: JobId, _signal: symbiote_runtime::CancelSignal) {}

        fn poll_report(&mut self) -> Option<WorkerReport<String>> {
            self.pending.pop_front().flatten()
        }

        fn poll_durable_report(&mut self) -> Option<WorkerReport<String>> {
            self.poll_report()
        }

        fn poll_sequenced_report(
            &mut self,
        ) -> Option<symbiote_runtime::SequencedWorkerReport<String>> {
            None
        }

        fn acknowledge_report(&mut self, _job: JobId) {}

        fn unacknowledged_report(&self) -> Option<WorkerReport<String>> {
            None
        }

        fn unacknowledged_report_seq(&self) -> Option<symbiote_runtime::JobReportSeq> {
            None
        }

        fn job_ownership(&self, _job: JobId) -> symbiote_runtime::WorkerJobOwnership {
            symbiote_runtime::WorkerJobOwnership::Unknown
        }

        fn next_job_deadline(
            &self,
            _target: symbiote_runtime::JobDeadlineTarget,
        ) -> Option<symbiote_kernel::EpochMillis> {
            None
        }

        fn current_epoch_millis(&self) -> Option<symbiote_kernel::EpochMillis> {
            None
        }

        fn session_binding(&self) -> Option<symbiote_runtime::SessionBinding> {
            None
        }

        fn retention_state(&self) -> symbiote_runtime::WorkerRetentionState {
            symbiote_runtime::WorkerRetentionState::Clean
        }

        fn verify_session_binding(
            &self,
            expected: symbiote_runtime::SessionBinding,
        ) -> Result<(), symbiote_runtime::WorkerSessionError> {
            symbiote_runtime::verify_worker_session_binding(
                self.session_binding(),
                self.retention_state(),
                expected,
            )
        }

        fn bind_session(
            &mut self,
            _binding: symbiote_runtime::SessionBinding,
        ) -> Result<(), symbiote_runtime::WorkerSessionError> {
            Ok(())
        }

        fn session_initial_context(&self) -> Option<&symbiote_runtime::Context<String>> {
            None
        }

        fn verify_session_binding_with_context(
            &self,
            expected: symbiote_runtime::SessionBinding,
            _expected_initial_context: &symbiote_runtime::Context<String>,
        ) -> Result<(), symbiote_runtime::WorkerSessionError> {
            self.verify_session_binding(expected)
        }

        fn bind_session_with_context(
            &mut self,
            binding: symbiote_runtime::SessionBinding,
            _initial_context: &symbiote_runtime::Context<String>,
        ) -> Result<(), symbiote_runtime::WorkerSessionError> {
            self.bind_session(binding)
        }

        fn restore_job_report_cursor(
            &mut self,
            _job: JobId,
            _cursor: symbiote_runtime::JobReportCursor,
        ) {
        }

        fn deliver_steering_guidance(
            &mut self,
            _job: JobId,
            _guidance: &[symbiote_runtime::SteeringGuidance],
        ) {
        }
    }

    proptest! {
        #[test]
        fn accumulates_goal_and_provider_deltas_in_order(
            goal_raw in "[a-zA-Z0-9_-]{1,24}",
            plan_note in "[a-zA-Z0-9_-]{1,16}",
            verify_note in "[a-zA-Z0-9_-]{1,16}",
        ) {
            if let Ok(goal) = GoalText::try_new(goal_raw.clone()) {
                let mut runner = FakeProcessRunner::new();
                runner.push_stdout(
                    json!({
                        "status": "SUCCESS",
                        "structured_output": {
                            "outcome": 1,
                            "context_delta": [plan_note.clone()]
                        }
                    })
                    .to_string(),
                );
                runner.push_stdout(
                    json!({
                        "status": "SUCCESS",
                        "structured_output": {
                            "outcome": 1,
                            "context_delta": [verify_note.clone()]
                        }
                    })
                    .to_string(),
                );
                let worker = CliWorkerPort::new(
                    build_cli_provider_config(
                        CliProviderKind::Agy,
                        None,
                        CliExecutionMode::ReadOnly,
                        &crate::cli::CliEnvPassthrough::empty(),
                    ),
                    runner,
                    starter_catalog_ids(),
                );
                let res = execute_session_with_worker(
                    ProviderChoice::Agy,
                    &goal,
                    MaxTicks::const_new::<64>(),
                    worker,
                );
                prop_assert!(res.is_ok());
                if let Ok(summary) = res {
                    prop_assert_eq!(
                        summary.final_context.items(),
                        &[goal_raw, plan_note, verify_note]
                    );
                    prop_assert_eq!(summary.splices_admitted, EventCount::const_new::<0>());
                }
            }
        }

        #[test]
        fn polls_through_any_bounded_empty_polls_and_enforces_tick_budget(
            empty_polls in 0usize..=12,
            goal_raw in "[a-zA-Z0-9_-]{1,16}",
            plan_note in "[a-zA-Z0-9_-]{1,12}",
            verify_note in "[a-zA-Z0-9_-]{1,12}",
        ) {
            if let Ok(goal) = GoalText::try_new(goal_raw.clone()) {
                let expected_ticks = 9 + 2 * empty_polls;
                if let Some(exact_budget) = MaxTicks::try_from_usize(expected_ticks) {
                    let res = execute_session_with_worker(
                        ProviderChoice::Codex,
                        &goal,
                        exact_budget,
                        PropDelayedWorker::new(
                            empty_polls,
                            true,
                            plan_note.clone(),
                            verify_note.clone(),
                        ),
                    );
                    prop_assert!(res.is_ok());
                    if let Ok(summary) = res {
                        prop_assert_eq!(summary.ticks, exact_budget);
                        prop_assert_eq!(
                            summary.final_context.items(),
                            &[goal_raw, plan_note.clone(), verify_note.clone()]
                        );
                    }
                }

                if let Some(short_budget) = MaxTicks::try_from_usize(expected_ticks - 1) {
                    let exceeded = execute_session_with_worker(
                        ProviderChoice::Codex,
                        &goal,
                        short_budget,
                        PropDelayedWorker::new(empty_polls, true, plan_note, verify_note),
                    );
                    prop_assert_eq!(
                        exceeded,
                        Err(AppError::TickBudgetExceeded {
                            limit: short_budget,
                            resumability: crate::session::BudgetStopResumability::Transient,
                        })
                    );
                }

                let stalled_budget = MaxTicks::const_new::<6>();
                let stalled = execute_session_with_worker(
                    ProviderChoice::Codex,
                    &goal,
                    stalled_budget,
                    PropDelayedWorker::new(empty_polls, false, String::new(), String::new()),
                );
                prop_assert_eq!(
                    stalled,
                    Err(AppError::TickBudgetExceeded {
                        limit: stalled_budget,
                        resumability: crate::session::BudgetStopResumability::Transient,
                    })
                );
            }
        }
    }
}
