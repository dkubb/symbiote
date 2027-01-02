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
use symbiote_runtime::{
    DispatchedJob, ManualClock, OsTempIdPort, WorkerError, WorkerPort, WorkerReport,
};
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

    mod from {
        use super::*;

        mod symbiote_babl_runner {
            use super::*;

            mod runner_error {
                use ::symbiote_babl_runner::RunnerError;

                use super::*;

                proptest! {
                    #[test]
                    fn maps_all_runner_error_variants(
                        detail in "[a-z0-9 _-]{1,24}",
                        scratch_dir in "/tmp/[a-z0-9_-]{1,16}",
                    ) {
                        let invalid = AppError::from(RunnerError::InvalidConfig {
                            field: "watch",
                            detail: detail.clone(),
                        });
                        let invalid_ok = matches!(
                            invalid,
                            AppError::InvalidConfig { field: "watch", ref detail } if !detail.is_empty()
                        );
                        prop_assert!(invalid_ok);

                        let io_err = AppError::from(RunnerError::Io {
                            operation: "watch io",
                            detail: detail.clone(),
                        });
                        let io_ok = matches!(
                            io_err,
                            AppError::Io { operation: "watch io", ref detail } if !detail.is_empty()
                        );
                        prop_assert!(io_ok);

                        let locked = AppError::from(
                            RunnerError::ScratchDirLocked {
                                scratch_dir: scratch_dir.clone(),
                            },
                        );
                        let locked_ok = matches!(
                            locked,
                            AppError::Io { operation: "lock watch scratch directory", ref detail }
                                if detail.contains(&scratch_dir) && detail.contains("already locked")
                        );
                        prop_assert!(locked_ok);

                        let log_locked = AppError::from(
                            RunnerError::SignalLogLocked {
                                signal_log: scratch_dir.clone(),
                            },
                        );
                        let log_locked_ok = matches!(
                            log_locked,
                            AppError::Io { operation: "lock signal log", ref detail }
                                if detail.contains(&scratch_dir) && detail.contains("already locked")
                        );
                        prop_assert!(log_locked_ok);

                        let interrupted = AppError::from(RunnerError::Interrupted);
                        let interrupted_ok = matches!(
                            interrupted,
                            AppError::Interrupted {
                                resumability: symbiote::InterruptResumability::Clean(
                                    symbiote::BudgetStopResumability::Transient,
                                ),
                            }
                        );
                        prop_assert!(interrupted_ok);
                        prop_assert_eq!(
                            interrupted.cli_exit_code(),
                            symbiote::CliExitCode::Interrupted
                        );
                    }
                }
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
                let worker = CliWorkerPort::with_clock_and_temp_id(
                    build_cli_provider_config(
                        CliProviderKind::Agy,
                        None,
                        CliExecutionMode::ReadOnly,
                        &crate::cli::CliEnvPassthrough::empty(),
                    ),
                    runner,
                    ManualClock::new(),
                    OsTempIdPort::new(),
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

mod complete_session_surface {
    use core::str::FromStr;
    use std::collections::VecDeque;

    use proptest::prelude::*;
    use symbiote_adapter_cli::{CliExecutionMode, ModelName};
    use symbiote_adapter_llm::EndpointUrl;
    use symbiote_context::{Context, ContextId, ContextStore};
    use symbiote_event_log::EventId;
    use symbiote_kernel::{
        CapabilityId, ExecutionState, ExecutionView, JobId, KernelError, KernelToken,
        ROOT_SCOPE_ID, RevisionId, ScopeDrainState, ScopeOutputState, ScopeRollup,
    };
    use symbiote_petri::{GuardTag, TransitionId, WorkflowNet};
    use symbiote_plan::{CompileError, PlanFilter, PlanParseError, TaskId};
    use symbiote_runtime::{
        EventLogSnapshot, FormatVersion, JobReportSeq, PersistedArtifactKind, ReportDropCause,
        RuntimeError, StoreError, StoreIoErrorKind, StoreIoOp, TickOutcome,
    };
    #[cfg(feature = "sim")]
    use symbiote_sim::SimError;

    use super::super::{
        AppError, BudgetStopResumability, CliErrorKind, CliExitCode, EventCount, HaltKind,
        MAX_SCOPE_ROLLUPS, ScopeRollupList, SessionCoordOps, checked_context, checked_event_count,
        checked_tick_count, derive_final_context, drive_session_with_diagnostics,
        kernel_err_to_app, log_execution_soft_limits, log_refusal_soft_limit,
        resolve_openresponses_config, store_err_to_app, summarize_completed_session,
    };
    use crate::cli::{
        CliEnvPassthrough, CliParseError, GoalText, MaxBlockedPolls, MaxTicks, OutputFormat,
        ProviderChoice, RunOptions,
    };
    use crate::plan_runner::{InDoubtJobList, InDoubtJobSummary};

    struct ScriptedCoord {
        start_err: bool,
        snapshot_err: bool,
        outcomes: VecDeque<Result<TickOutcome, RuntimeError>>,
        state: ExecutionState,
        contexts: ContextStore<String>,
        snapshot: EventLogSnapshot,
    }

    impl ScriptedCoord {
        fn new(
            start_err: bool,
            snapshot_err: bool,
            outcomes: Vec<Result<TickOutcome, RuntimeError>>,
        ) -> Self {
            Self {
                start_err,
                snapshot_err,
                outcomes: outcomes.into(),
                state: ExecutionState::new(),
                contexts: ContextStore::new(),
                snapshot: EventLogSnapshot::default(),
            }
        }
    }

    const SAMPLE_STORE_IO_ERR: StoreError =
        StoreError::Io { op: StoreIoOp::ReadFile, kind: StoreIoErrorKind::Other };

    impl SessionCoordOps for ScriptedCoord {
        fn start_starter_session(
            &mut self,
            _workflow: WorkflowNet<CapabilityId, GuardTag>,
            _initial_context: Context<String>,
        ) -> Result<(), RuntimeError> {
            if self.start_err { Err(RuntimeError::Store(SAMPLE_STORE_IO_ERR)) } else { Ok(()) }
        }

        fn tick(&mut self) -> Result<TickOutcome, RuntimeError> {
            self.outcomes.pop_front().unwrap_or(Ok(TickOutcome::Idle))
        }

        fn max_stored_refusals_of_job(&self) -> usize {
            0
        }

        fn view(&self) -> ExecutionView<'_> {
            self.state.view()
        }

        fn contexts(&self) -> &ContextStore<String> {
            &self.contexts
        }

        fn load_snapshot(&self) -> Result<EventLogSnapshot, StoreError> {
            if self.snapshot_err { Err(SAMPLE_STORE_IO_ERR) } else { Ok(self.snapshot.clone()) }
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(8))]

        #[test]
        fn covers_event_count_bounds_scope_rollup_list_and_error_classification(
            over_events in 1_000_001usize..=2_000_000,
            over_ticks in 10_001usize..=20_000,
            refusals in 0usize..=32,
        ) {
            // EventCount bounds, FromStr & Display
            prop_assert_eq!(EventCount::const_new::<42>().as_u32(), 42);
            prop_assert_eq!(EventCount::from_str("42"), Ok(EventCount::const_new::<42>()));
            prop_assert!(EventCount::from_str("abc").is_err());
            prop_assert!(EventCount::from_str("9999999").is_err());
            prop_assert_eq!(EventCount::const_new::<42>().to_string(), "42");
            prop_assert_eq!(EventCount::try_from_usize(over_events), None);
            if usize::BITS > 32 {
                prop_assert_eq!(EventCount::try_from_usize((u32::MAX as usize) + 1), None);
            }
            prop_assert!(checked_event_count("ev", over_events).is_err());
            prop_assert!(checked_tick_count(0).is_err());
            prop_assert!(checked_tick_count(over_ticks).is_err());

            // ScopeRollupList Deref + Error (len, is_empty, Display)
            let sample_rollup = ScopeRollup {
                scope_id: ROOT_SCOPE_ID,
                parent: None,
                session_id: None,
                revision: RevisionId::const_new::<1>(),
                open_jobs: 0,
                completed_jobs: 0,
                output_state: ScopeOutputState::Pending,
                drain_state: ScopeDrainState::Drained,
            };
            if let Ok(list) = ScopeRollupList::try_new(vec![sample_rollup]) {
                let slice: &[ScopeRollup] = &list;
                prop_assert_eq!(slice.len(), 1);
            }
            let too_many = vec![sample_rollup; MAX_SCOPE_ROLLUPS + 1];
            let err_res = ScopeRollupList::try_new(too_many);
            prop_assert!(err_res.is_err());
            if let Err(err) = err_res {
                prop_assert_eq!(err.len(), MAX_SCOPE_ROLLUPS + 1);
                prop_assert!(!err.is_empty());
                prop_assert!(err.to_string().contains("exceeds maximum"));
            }

            // AppError Display, cli_exit_code, cli_error_kind, From<CliExitCode> for ExitCode
            let _std_code = std::process::ExitCode::from(CliExitCode::Success);
            let tid = TaskId::from_str("T-1").ok();
            let in_doubt_list = InDoubtJobList::try_new(vec![
                InDoubtJobSummary {
                    job_id: JobId::const_new::<1>(),
                    scope_id: ROOT_SCOPE_ID,
                    transition_id: TransitionId::const_new::<1>(),
                    task_id: tid,
                },
                InDoubtJobSummary {
                    job_id: JobId::const_new::<2>(),
                    scope_id: ROOT_SCOPE_ID,
                    transition_id: TransitionId::const_new::<2>(),
                    task_id: None,
                },
            ])
            .unwrap_or_default();
            let variants: Vec<(AppError, CliErrorKind, CliExitCode)> = vec![
                (
                    AppError::Parse(CliParseError::MissingSubcommand),
                    CliErrorKind::Parse,
                    CliExitCode::Usage,
                ),
                #[cfg(feature = "sim")]
                (
                    AppError::Sim(SimError::TickBudgetExceeded { limit: 1 }),
                    CliErrorKind::Sim,
                    CliExitCode::Failure,
                ),
                (
                    store_err_to_app(SAMPLE_STORE_IO_ERR),
                    CliErrorKind::Runtime,
                    CliExitCode::Failure,
                ),
                (
                    kernel_err_to_app(KernelError::MissingContext(ContextId::const_new::<1>())),
                    CliErrorKind::Runtime,
                    CliExitCode::Failure,
                ),
                (
                    AppError::MissingConfig("X"),
                    CliErrorKind::MissingConfig,
                    CliExitCode::Failure,
                ),
                (
                    AppError::InvalidConfig { field: "f", detail: "d".to_owned() },
                    CliErrorKind::InvalidConfig,
                    CliExitCode::Failure,
                ),
                (
                    AppError::SessionHalted(HaltKind::Stuck),
                    CliErrorKind::SessionHalted,
                    CliExitCode::Failure,
                ),
                (
                    AppError::SessionHalted(HaltKind::Idle),
                    CliErrorKind::SessionHalted,
                    CliExitCode::Failure,
                ),
                (
                    AppError::JobsInDoubt(in_doubt_list),
                    CliErrorKind::JobsInDoubt,
                    CliExitCode::InDoubt,
                ),
                (
                    AppError::TickBudgetExceeded {
                        limit: MaxTicks::const_new::<1>(),
                        resumability: BudgetStopResumability::Resumable,
                    },
                    CliErrorKind::TickBudgetExceeded,
                    CliExitCode::ResumableStop,
                ),
                (
                    AppError::BlockedPollBudgetExceeded {
                        limit: MaxBlockedPolls::const_new::<1>(),
                        resumability: BudgetStopResumability::Transient,
                    },
                    CliErrorKind::BlockedPollBudgetExceeded,
                    CliExitCode::Failure,
                ),
                (
                    AppError::Interrupted { resumability: crate::InterruptResumability::Clean(BudgetStopResumability::Resumable) },
                    CliErrorKind::Interrupted,
                    CliExitCode::Interrupted,
                ),
                (
                    AppError::Interrupted { resumability: crate::InterruptResumability::Clean(BudgetStopResumability::Transient) },
                    CliErrorKind::Interrupted,
                    CliExitCode::Interrupted,
                ),
                (
                    AppError::PlanParse(PlanParseError::MissingTasksSection),
                    CliErrorKind::PlanParse,
                    CliExitCode::Failure,
                ),
                (
                    AppError::PlanCompile(CompileError::EmptySubgraph {
                        filter: PlanFilter::Runnable,
                    }),
                    CliErrorKind::PlanCompile,
                    CliExitCode::Failure,
                ),
                (
                    AppError::Io { operation: "read", detail: "eof".to_owned() },
                    CliErrorKind::Io,
                    CliExitCode::Failure,
                ),
            ];
            if let Err(unsupported) =
                FormatVersion::decode_optional(PersistedArtifactKind::PlanBindings, Some(99))
            {
                let unsup_err = AppError::UnsupportedFormatVersion(unsupported);
                prop_assert_eq!(unsup_err.cli_error_kind(), CliErrorKind::UnsupportedFormatVersion);
                prop_assert_eq!(unsup_err.cli_exit_code(), CliExitCode::Failure);
                prop_assert!(!unsup_err.to_string().is_empty());
            }
            for (err, expected_kind, expected_code) in variants {
                prop_assert_eq!(err.cli_error_kind(), expected_kind);
                prop_assert_eq!(err.cli_exit_code(), expected_code);
                prop_assert!(!err.to_string().is_empty());
            }

            // Exercise fmt::Error propagation in InDoubtJobListDisplay (lines 298, 303, 312)
            {
                use core::fmt::Write as _;

                struct FailOnCallFmt {
                    fail_at: usize,
                    calls: usize,
                }

                impl core::fmt::Write for FailOnCallFmt {
                    fn write_str(&mut self, _s: &str) -> core::fmt::Result {
                        let idx = self.calls;
                        self.calls += 1;
                        if idx >= self.fail_at { Err(core::fmt::Error) } else { Ok(()) }
                    }
                }

                let in_doubt_err = AppError::JobsInDoubt(
                    InDoubtJobList::try_new(vec![
                        InDoubtJobSummary {
                            job_id: JobId::const_new::<1>(),
                            scope_id: ROOT_SCOPE_ID,
                            transition_id: TransitionId::const_new::<1>(),
                            task_id: TaskId::from_str("T-1").ok(),
                        },
                        InDoubtJobSummary {
                            job_id: JobId::const_new::<2>(),
                            scope_id: ROOT_SCOPE_ID,
                            transition_id: TransitionId::const_new::<2>(),
                            task_id: None,
                        },
                    ])
                    .unwrap_or_default(),
                );
                for fail_at in 0..10 {
                    let mut w = FailOnCallFmt { fail_at, calls: 0 };
                    let _ = write!(w, "{in_doubt_err}");
                }
            }

            // checked_context error & soft-limit warning loggers
            prop_assert!(
                checked_context(vec!["item".to_owned(); symbiote_context::MAX_CONTEXT_ITEMS + 1])
                    .is_err()
            );
            let mut warn_buf = Vec::new();
            log_refusal_soft_limit(refusals, &mut warn_buf);
            log_refusal_soft_limit(17, &mut warn_buf);
            prop_assert!(!warn_buf.is_empty());
            let state = ExecutionState::new();
            let contexts = ContextStore::new();
            let mut exec_buf = Vec::new();
            log_execution_soft_limits(state.view(), &contexts, &mut exec_buf);

            // derive_final_context: empty tokens, missing context id, and Context::join overflow
            prop_assert_eq!(derive_final_context(&contexts, &[]), Ok(Context::empty()));
            if let Ok(ev_id) = EventId::try_new(1, 1) {
                let missing_tok = KernelToken::new(
                    ev_id,
                    ContextId::const_new::<99>(),
                    GuardTag::const_new::<1>(),
                );
                let is_missing = matches!(
                    derive_final_context(&contexts, &[missing_tok]),
                    Err(AppError::Runtime(RuntimeError::Kernel(KernelError::MissingContext(_))))
                );
                prop_assert!(is_missing);

                // summarize_completed_session propagating derive_final_context error
                let sum_ctx_err = summarize_completed_session(
                    ProviderChoice::Agy,
                    MaxTicks::const_new::<1>(),
                    state.view(),
                    &contexts,
                    &[missing_tok],
                    Ok(EventLogSnapshot::default()),
                );
                let sum_is_missing = matches!(
                    sum_ctx_err,
                    Err(AppError::Runtime(RuntimeError::Kernel(KernelError::MissingContext(_))))
                );
                prop_assert!(sum_is_missing);

                // Context::join LimitExceeded error path in derive_final_context
                let half = symbiote_context::MAX_CONTEXT_ITEMS / 2 + 1;
                if let (Ok(c1), Ok(c2), Ok(ev2)) = (
                    Context::try_new(vec!["a".to_owned(); half]),
                    Context::try_new(vec!["b".to_owned(); half]),
                    EventId::try_new(1, 2),
                ) {
                    let mut big_store = ContextStore::new();
                    if let (Ok(id1), Ok(id2)) = (big_store.intern(c1), big_store.intern(c2)) {
                        let t1 = KernelToken::new(ev_id, id1, GuardTag::const_new::<1>());
                        let t2 = KernelToken::new(ev2, id2, GuardTag::const_new::<1>());
                        let join_err = derive_final_context(&big_store, &[t1, t2]);
                        let is_limit = matches!(
                            join_err,
                            Err(AppError::Runtime(RuntimeError::Context(
                                symbiote_context::ContextError::LimitExceeded
                            )))
                        );
                        prop_assert!(is_limit);
                    }
                }
            }
        }

        #[test]
        fn resolve_openresponses_config_covers_every_fallback_and_validation_error(
            use_openai_fallback in any::<bool>(),
        ) {
            if let Ok(goal) = GoalText::from_str("goal") {
                let base_opts = RunOptions {
                    provider: ProviderChoice::OpenResponses,
                    goal,
                    model: None,
                    base_url: None,
                    worker_mode: CliExecutionMode::ReadOnly,
                    env_passthrough: CliEnvPassthrough::empty(),
                    max_ticks: MaxTicks::const_new::<16>(),
                    format: OutputFormat::Text,
                };
                // Missing base URL
                prop_assert_eq!(
                    resolve_openresponses_config(&base_opts, |_| None),
                    Err(AppError::MissingConfig(
                        "--base-url, OPENRESPONSES_BASE_URL, or OPENAI_BASE_URL"
                    ))
                );
                // Invalid env base URL
                let bad_url = matches!(
                    resolve_openresponses_config(&base_opts, |k| {
                        (k == "OPENRESPONSES_BASE_URL").then(|| "not a url".to_owned())
                    }),
                    Err(AppError::InvalidConfig { field: "base_url", .. })
                );
                prop_assert!(bad_url);
                // Missing model
                prop_assert_eq!(
                    resolve_openresponses_config(&base_opts, |k| {
                        let key = if use_openai_fallback { "OPENAI_BASE_URL" } else { "OPENRESPONSES_BASE_URL" };
                        (k == key).then(|| "https://api.example.com/v1".to_owned())
                    }),
                    Err(AppError::MissingConfig("--model or OPENRESPONSES_MODEL"))
                );
                // Invalid env model
                let bad_model = matches!(
                    resolve_openresponses_config(&base_opts, |k| match k {
                        "OPENRESPONSES_BASE_URL" => Some("https://api.example.com/v1".to_owned()),
                        "OPENRESPONSES_MODEL" => Some("bad\nmodel".to_owned()),
                        _ => None,
                    }),
                    Err(AppError::InvalidConfig { field: "model", .. })
                );
                prop_assert!(bad_model);
                // Valid without token (OPENAI_BASE_URL fallback)
                let no_token = resolve_openresponses_config(&base_opts, |k| match k {
                    "OPENAI_BASE_URL" => Some("https://api.example.com/v1".to_owned()),
                    "OPENRESPONSES_MODEL" => Some("gpt-5".to_owned()),
                    _ => None,
                });
                prop_assert!(no_token.is_ok());
                // Valid with OPENAI_API_KEY fallback
                let openai_key = resolve_openresponses_config(&base_opts, |k| match k {
                    "OPENAI_BASE_URL" => Some("https://api.example.com/v1".to_owned()),
                    "OPENRESPONSES_MODEL" => Some("gpt-5".to_owned()),
                    "OPENAI_API_KEY" => Some("sk-test1234".to_owned()),
                    _ => None,
                });
                prop_assert!(openai_key.is_ok());
                // Invalid bearer token (newline)
                let bad_tok = matches!(
                    resolve_openresponses_config(&base_opts, |k| match k {
                        "OPENRESPONSES_BASE_URL" => Some("https://api.example.com/v1".to_owned()),
                        "OPENRESPONSES_MODEL" => Some("gpt-5".to_owned()),
                        "OPENRESPONSES_API_KEY" => Some("bad\nsecret".to_owned()),
                        _ => None,
                    }),
                    Err(AppError::InvalidConfig { field: "bearer_token", .. })
                );
                prop_assert!(bad_tok);
                // Endpoint validation error (embedded credentials / invalid endpoint)
                if let (Ok(http_url), Ok(model)) = (
                    EndpointUrl::try_new("http://remote.example.com/v1".to_owned()),
                    ModelName::try_new("gpt-5".to_owned()),
                ) {
                    let mut http_opts = base_opts.clone();
                    http_opts.base_url = Some(http_url);
                    http_opts.model = Some(model);
                    // Non-TLS remote URL rejects bearer token in with_bearer_token
                    let non_tls_tok = matches!(
                        resolve_openresponses_config(&http_opts, |k| {
                            (k == "OPENRESPONSES_API_KEY").then(|| "sk-remote".to_owned())
                        }),
                        Err(AppError::InvalidConfig { field: "bearer_token", .. })
                    );
                    prop_assert!(non_tls_tok);
                }
                let prefix = "https://api.example.com/";
                let near_limit = format!("{prefix}{}", "a".repeat(2_044 - prefix.len()));
                if let (Ok(bad_ep), Ok(model)) = (
                    EndpointUrl::try_new(near_limit),
                    ModelName::try_new("gpt-5".to_owned()),
                ) {
                    let mut bad_opts = base_opts;
                    bad_opts.base_url = Some(bad_ep);
                    bad_opts.model = Some(model);
                    let bad_ep_err = matches!(
                        resolve_openresponses_config(&bad_opts, |_| None),
                        Err(AppError::InvalidConfig { field: "base_url", .. })
                    );
                    prop_assert!(bad_ep_err);
                }
            }
        }

        #[test]
        fn drive_session_handles_start_err_tick_err_drop_stuck_idle_and_snapshot_err(
            goal_raw in "[a-z]{1,8}",
        ) {
            if let Ok(goal) = GoalText::from_str(&goal_raw) {
                for mode in 0u8..6 {
                    let mut diag = Vec::new();
                    match mode {
                        0 => {
                            let mut c = ScriptedCoord::new(true, false, Vec::new());
                            let res = drive_session_with_diagnostics(&mut c, ProviderChoice::Agy, &goal, MaxTicks::const_new::<4>(), &mut diag);
                            prop_assert!(matches!(res, Err(AppError::Runtime(RuntimeError::Store(_)))));
                        }
                        1 => {
                            let mut c = ScriptedCoord::new(false, false, vec![Err(RuntimeError::Store(SAMPLE_STORE_IO_ERR))]);
                            let res = drive_session_with_diagnostics(&mut c, ProviderChoice::Agy, &goal, MaxTicks::const_new::<4>(), &mut diag);
                            prop_assert!(matches!(res, Err(AppError::Runtime(RuntimeError::Store(_)))));
                        }
                        2 => {
                            let mut c = ScriptedCoord::new(
                                false,
                                false,
                                vec![
                                    Ok(TickOutcome::ReportDropped {
                                        job: JobId::const_new::<1>(),
                                        cause: ReportDropCause::NumberUsed {
                                            seq: JobReportSeq::const_new::<1>(),
                                            other_recorded: false,
                                        },
                                    }),
                                    Ok(TickOutcome::Idle),
                                ],
                            );
                            let res = drive_session_with_diagnostics(&mut c, ProviderChoice::Agy, &goal, MaxTicks::const_new::<4>(), &mut diag);
                            prop_assert_eq!(res, Err(AppError::SessionHalted(HaltKind::Idle)));
                            prop_assert!(String::from_utf8_lossy(&diag).contains("dropped a report about job 1"));
                        }
                        3 => {
                            let mut c = ScriptedCoord::new(false, false, vec![Ok(TickOutcome::Stuck(Vec::new()))]);
                            let res = drive_session_with_diagnostics(&mut c, ProviderChoice::Agy, &goal, MaxTicks::const_new::<4>(), &mut diag);
                            prop_assert_eq!(res, Err(AppError::SessionHalted(HaltKind::Stuck)));
                        }
                        4 => {
                            let mut c = ScriptedCoord::new(false, true, vec![Ok(TickOutcome::Completed(Vec::new()))]);
                            let res = drive_session_with_diagnostics(&mut c, ProviderChoice::Agy, &goal, MaxTicks::const_new::<4>(), &mut diag);
                            prop_assert!(matches!(res, Err(AppError::Runtime(RuntimeError::Store(_)))));
                        }
                        _ => {
                            let state = ExecutionState::new();
                            let contexts = ContextStore::new();
                            let err = summarize_completed_session(
                                ProviderChoice::Agy,
                                MaxTicks::const_new::<1>(),
                                state.view(),
                                &contexts,
                                &[],
                                Err(SAMPLE_STORE_IO_ERR),
                            );
                            prop_assert!(matches!(err, Err(AppError::Runtime(RuntimeError::Store(_)))));
                        }
                    }
                }
            }
        }
    }
}
