use core::str::FromStr;
use std::collections::BTreeMap;

use serde_json::json;
use symbiote_adapter_cli::{
    CliExecutionMode, CliProviderKind, CliWorkerPort, ExitCode, FakeProcessRunner, ModelName,
    ProcessExit, ProcessOutput,
};
use symbiote_adapter_llm::{BearerToken, EndpointUrl, FakeHttpTransport, OpenResponsesWorkerPort};
use symbiote_atlas::{PatternCatalog, PatternId, PatternVersion};
use symbiote_context::ContextStore;
use symbiote_kernel::{ExecutionState, JobId, KernelError, ROOT_SCOPE_ID, RevisionId, ScopeRollup};
use symbiote_petri::{
    GuardTag, InputPort, PetriNet, PlaceId, Transition, TransitionId, WorkflowNet,
};
use symbiote_runtime::{
    DispatchedJob, ExpansionProposal, RuntimeError, StoreError, WorkerError, WorkerPort,
    WorkerReport,
};
#[cfg(feature = "sim")]
use symbiote_sim::SimError;
use verin::ClosedSet;

use super::{
    AppError, BudgetStopResumability, CAP_PLAN, CAP_REMEDIATE, EXIT_CODE_FAILURE,
    EXIT_CODE_RESUMABLE_STOP, EventCount, HaltKind, MAX_SCOPE_ROLLUPS, PATTERN_FAN_OUT_IMPLEMENT,
    PATTERN_REMEDIATION, ScopeRollupList, build_cli_provider_config, build_starter_catalog,
    build_starter_workflow, checked_context, checked_event_count, checked_tick_count,
    execute_session_with_worker, resolve_openresponses_config, starter_catalog_ids,
    summarize_completed_session,
};
use crate::cli::{
    CliEnvPassthrough, CliParseError, GoalText, MaxTicks, OutputFormat, ProviderChoice, RunOptions,
};

fn sample_run_options(
    provider: ProviderChoice,
    model: Option<&str>,
    base_url: Option<&str>,
) -> Option<RunOptions> {
    let model = match model {
        Some(raw) => Some(ModelName::try_new(raw.to_owned()).ok()?),
        None => None,
    };
    let base_url = match base_url {
        Some(raw) => Some(EndpointUrl::try_new(raw.to_owned()).ok()?),
        None => None,
    };
    GoalText::from_str("deliver milestone").ok().map(|goal| RunOptions {
        provider,
        goal,
        model,
        base_url,
        worker_mode: CliExecutionMode::ReadOnly,
        env_passthrough: crate::CliEnvPassthrough::empty(),
        max_ticks: MaxTicks::const_new::<64>(),
        format: OutputFormat::Text,
    })
}

fn agy_receipt(payload: &serde_json::Value) -> String {
    json!({
        "status": "SUCCESS",
        "conversation_id": "conv-app",
        "structured_output": payload
    })
    .to_string()
}

fn codex_jsonl(payload: &serde_json::Value) -> String {
    json!({
        "type": "item.completed",
        "item": {
            "id": "m-1",
            "type": "agent_message",
            "text": payload.to_string()
        }
    })
    .to_string()
}

fn openresponses_completed(payload: &serde_json::Value) -> String {
    json!({
        "id": "resp-app",
        "status": "completed",
        "output": [{
            "type": "message",
            "content": [{
                "type": "output_text",
                "text": payload.to_string()
            }]
        }]
    })
    .to_string()
}

mod halt_kind {
    use super::*;

    #[test]
    fn round_trips_closed_set_wire_values() {
        assert_eq!(HaltKind::members(), &[HaltKind::Stuck, HaltKind::Idle]);
        for (idx, &kind) in HaltKind::members().iter().enumerate() {
            assert_eq!(kind.index(), idx);
            assert_eq!(*kind.refined_index().as_inner(), idx);
            assert_eq!(HaltKind::verus_from_index(idx), Some(kind));
            assert_eq!(HaltKind::verus_parse_bytes(kind.as_str().as_bytes()), Some(kind));
            assert_eq!(HaltKind::parse(kind.as_str()), Ok(kind));
            assert_eq!(HaltKind::from_str(kind.as_str()), Ok(kind));
            assert_eq!(kind.to_string(), kind.as_str());
        }
        assert_eq!(HaltKind::verus_from_index(2), None);
        assert_eq!(HaltKind::verus_parse_bytes(b"blocked"), None);
        assert!(HaltKind::parse("blocked").is_err());
        assert!(HaltKind::from_str("blocked").is_err());
    }
}

mod app_error {
    use super::*;

    #[test]
    fn displays_and_converts_all_variants() {
        let variants = [
            AppError::from(CliParseError::MissingSubcommand),
            #[cfg(feature = "sim")]
            AppError::from(SimError::TickBudgetExceeded { limit: 4 }),
            AppError::from(RuntimeError::Kernel(KernelError::SessionNotStarted)),
            AppError::MissingConfig("OPENRESPONSES_MODEL"),
            AppError::InvalidConfig { field: "base_url", detail: "unsupported scheme".to_owned() },
            AppError::SessionHalted(HaltKind::Stuck),
            AppError::SessionHalted(HaltKind::Idle),
            AppError::JobsInDoubt(
                crate::plan_runner::InDoubtJobList::try_new(vec![
                    crate::plan_runner::InDoubtJobSummary {
                        job_id: JobId::const_new::<1>(),
                        scope_id: ROOT_SCOPE_ID,
                        transition_id: TransitionId::const_new::<1>(),
                        task_id: symbiote_plan::TaskId::try_new("T-1".to_owned()).ok(),
                    },
                    crate::plan_runner::InDoubtJobSummary {
                        job_id: JobId::const_new::<2>(),
                        scope_id: symbiote_kernel::ScopeInstanceId::const_new::<2>(),
                        transition_id: TransitionId::const_new::<2>(),
                        task_id: None,
                    },
                ])
                .unwrap_or_default(),
            ),
            AppError::TickBudgetExceeded {
                limit: MaxTicks::const_new::<10>(),
                resumability: BudgetStopResumability::Resumable,
            },
            AppError::TickBudgetExceeded {
                limit: MaxTicks::const_new::<10>(),
                resumability: BudgetStopResumability::Transient,
            },
            AppError::BlockedPollBudgetExceeded {
                limit: crate::cli::MaxBlockedPolls::const_new::<10>(),
                resumability: BudgetStopResumability::Resumable,
            },
            AppError::BlockedPollBudgetExceeded {
                limit: crate::cli::MaxBlockedPolls::const_new::<10>(),
                resumability: BudgetStopResumability::Transient,
            },
            AppError::Interrupted {
                resumability: crate::InterruptResumability::Clean(
                    BudgetStopResumability::Resumable,
                ),
            },
            AppError::Interrupted {
                resumability: crate::InterruptResumability::Clean(
                    BudgetStopResumability::Transient,
                ),
            },
            AppError::from(symbiote_plan::CompileError::EmptySubgraph {
                filter: symbiote_plan::PlanFilter::Runnable,
            }),
            AppError::from(symbiote_plan::PlanParseError::MissingTasksSection),
            AppError::Io { operation: "read plan", detail: "not found".to_owned() },
        ];
        for err in variants {
            assert_ne!(err.to_string(), "");
            let dyn_err: &dyn core::error::Error = &err;
            assert_eq!(dyn_err.to_string(), err.to_string());
            if matches!(err, AppError::JobsInDoubt(_)) {
                let rendered = err.to_string();
                assert!(rendered.contains("job=1 (T-1)"));
                assert!(rendered.contains("job=2 (scope=2, transition=2)"));
            }
        }
        let stuck_msg = AppError::SessionHalted(HaltKind::Stuck).to_string();
        assert!(!stuck_msg.contains("without root exit"));
        assert!(stuck_msg.contains("stuck") && stuck_msg.contains("unmatched guarded tokens"));
        let idle_msg = AppError::SessionHalted(HaltKind::Idle).to_string();
        assert!(!idle_msg.contains("without root exit"));
        assert!(idle_msg.contains("idle"));

        let unsupported = symbiote_runtime::FormatVersion::decode_optional(
            symbiote_runtime::PersistedArtifactKind::PlanBindings,
            Some(99),
        )
        .err();
        assert!(matches!(
            unsupported.map(AppError::UnsupportedFormatVersion),
            Some(err)
                if err.cli_error_kind() == super::super::CliErrorKind::UnsupportedFormatVersion
        ));
    }

    #[test]
    fn maps_every_variant_to_distinct_closed_cli_error_kind() {
        use super::super::CliErrorKind;

        let checked = (|| -> Option<()> {
            for (idx, &kind) in CliErrorKind::members().iter().enumerate() {
                assert_eq!(kind.index(), idx);
                assert_eq!(CliErrorKind::parse(kind.as_str()), Ok(kind));
                assert_eq!(kind.to_string(), kind.as_str());
            }
            assert!(CliErrorKind::parse("unknown").is_err());

            let unsupported_ver = symbiote_runtime::FormatVersion::decode_optional(
                symbiote_runtime::PersistedArtifactKind::PlanBindings,
                Some(99),
            )
            .err()?;
            let pairs = [
                (AppError::from(CliParseError::MissingSubcommand), CliErrorKind::Parse),
                #[cfg(feature = "sim")]
                (AppError::from(SimError::TickBudgetExceeded { limit: 1 }), CliErrorKind::Sim),
                (
                    AppError::from(RuntimeError::Kernel(KernelError::SessionNotStarted)),
                    CliErrorKind::Runtime,
                ),
                (AppError::MissingConfig("OPENRESPONSES_MODEL"), CliErrorKind::MissingConfig),
                (
                    AppError::InvalidConfig { field: "model", detail: "bad".to_owned() },
                    CliErrorKind::InvalidConfig,
                ),
                (AppError::SessionHalted(HaltKind::Idle), CliErrorKind::SessionHalted),
                (
                    AppError::JobsInDoubt(crate::plan_runner::InDoubtJobList::default()),
                    CliErrorKind::JobsInDoubt,
                ),
                (
                    AppError::TickBudgetExceeded {
                        limit: MaxTicks::const_new::<1>(),
                        resumability: BudgetStopResumability::Transient,
                    },
                    CliErrorKind::TickBudgetExceeded,
                ),
                (
                    AppError::BlockedPollBudgetExceeded {
                        limit: crate::cli::MaxBlockedPolls::const_new::<1>(),
                        resumability: BudgetStopResumability::Transient,
                    },
                    CliErrorKind::BlockedPollBudgetExceeded,
                ),
                (
                    AppError::Interrupted {
                        resumability: crate::InterruptResumability::Clean(
                            BudgetStopResumability::Resumable,
                        ),
                    },
                    CliErrorKind::Interrupted,
                ),
                (
                    AppError::from(symbiote_plan::PlanParseError::MissingTasksSection),
                    CliErrorKind::PlanParse,
                ),
                (
                    AppError::from(symbiote_plan::CompileError::EmptySubgraph {
                        filter: symbiote_plan::PlanFilter::Runnable,
                    }),
                    CliErrorKind::PlanCompile,
                ),
                (
                    AppError::UnsupportedFormatVersion(unsupported_ver),
                    CliErrorKind::UnsupportedFormatVersion,
                ),
                (AppError::Io { operation: "read", detail: "eof".to_owned() }, CliErrorKind::Io),
            ];
            #[cfg(feature = "sim")]
            assert_eq!(pairs.len(), CliErrorKind::members().len());
            #[cfg(not(feature = "sim"))]
            assert_eq!(pairs.len() + 1, CliErrorKind::members().len());
            for (err, expected) in pairs {
                assert_eq!(err.cli_error_kind(), expected);
            }
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    mod cli_exit_code {
        use super::*;
        use crate::{
            CliExitCode, EXIT_CODE_FAILURE, EXIT_CODE_IN_DOUBT, EXIT_CODE_INTERRUPTED,
            EXIT_CODE_RESUMABLE_STOP, EXIT_CODE_USAGE,
        };

        #[test]
        fn classifies_every_app_error_variant_to_its_closed_exit_code() {
            let cases = [
                (
                    AppError::from(CliParseError::MissingSubcommand),
                    CliExitCode::Usage,
                    EXIT_CODE_USAGE,
                ),
                (
                    AppError::TickBudgetExceeded {
                        limit: MaxTicks::const_new::<10>(),
                        resumability: BudgetStopResumability::Resumable,
                    },
                    CliExitCode::ResumableStop,
                    EXIT_CODE_RESUMABLE_STOP,
                ),
                (
                    AppError::TickBudgetExceeded {
                        limit: MaxTicks::const_new::<10>(),
                        resumability: BudgetStopResumability::Transient,
                    },
                    CliExitCode::Failure,
                    EXIT_CODE_FAILURE,
                ),
                (
                    AppError::BlockedPollBudgetExceeded {
                        limit: crate::cli::MaxBlockedPolls::const_new::<10>(),
                        resumability: BudgetStopResumability::Resumable,
                    },
                    CliExitCode::ResumableStop,
                    EXIT_CODE_RESUMABLE_STOP,
                ),
                (
                    AppError::BlockedPollBudgetExceeded {
                        limit: crate::cli::MaxBlockedPolls::const_new::<10>(),
                        resumability: BudgetStopResumability::Transient,
                    },
                    CliExitCode::Failure,
                    EXIT_CODE_FAILURE,
                ),
                (
                    AppError::JobsInDoubt(crate::plan_runner::InDoubtJobList::default()),
                    CliExitCode::InDoubt,
                    EXIT_CODE_IN_DOUBT,
                ),
                #[cfg(feature = "sim")]
                (
                    AppError::from(SimError::TickBudgetExceeded { limit: 4 }),
                    CliExitCode::Failure,
                    EXIT_CODE_FAILURE,
                ),
                (
                    AppError::from(RuntimeError::Kernel(KernelError::SessionNotStarted)),
                    CliExitCode::Failure,
                    EXIT_CODE_FAILURE,
                ),
                (
                    AppError::MissingConfig("OPENRESPONSES_MODEL"),
                    CliExitCode::Failure,
                    EXIT_CODE_FAILURE,
                ),
                (
                    AppError::InvalidConfig { field: "base_url", detail: "bad".to_owned() },
                    CliExitCode::Failure,
                    EXIT_CODE_FAILURE,
                ),
                (AppError::SessionHalted(HaltKind::Stuck), CliExitCode::Failure, EXIT_CODE_FAILURE),
                (
                    AppError::from(symbiote_plan::PlanParseError::MissingTasksSection),
                    CliExitCode::Failure,
                    EXIT_CODE_FAILURE,
                ),
                (
                    AppError::from(symbiote_plan::CompileError::EmptySubgraph {
                        filter: symbiote_plan::PlanFilter::Runnable,
                    }),
                    CliExitCode::Failure,
                    EXIT_CODE_FAILURE,
                ),
                (
                    AppError::Io { operation: "read", detail: "err".to_owned() },
                    CliExitCode::Failure,
                    EXIT_CODE_FAILURE,
                ),
            ];
            for (err, expected_code, expected_byte) in cases {
                assert_eq!(err.cli_exit_code(), expected_code);
                assert_eq!(err.exit_code(), expected_byte);
            }
            let ver_err = symbiote_runtime::FormatVersion::decode_optional(
                symbiote_runtime::PersistedArtifactKind::PlanBindings,
                Some(99),
            );
            assert!(ver_err.is_err());
            if let Err(ver_err) = ver_err {
                let err = AppError::UnsupportedFormatVersion(ver_err);
                assert_eq!(err.cli_exit_code(), CliExitCode::Failure);
                assert_eq!(err.exit_code(), EXIT_CODE_FAILURE);
            }
        }

        #[test]
        fn classifies_interrupted_errors_to_exit_code_130() {
            for resumability in
                [BudgetStopResumability::Resumable, BudgetStopResumability::Transient]
            {
                let err = AppError::Interrupted {
                    resumability: crate::InterruptResumability::Clean(resumability),
                };
                assert_eq!(err.cli_exit_code(), CliExitCode::Interrupted);
                assert_eq!(err.exit_code(), EXIT_CODE_INTERRUPTED);
            }
        }
    }

    mod exit_code {
        use super::*;
        use crate::{
            EXIT_CODE_FAILURE, EXIT_CODE_IN_DOUBT, EXIT_CODE_RESUMABLE_STOP, EXIT_CODE_USAGE,
        };

        #[test]
        fn delegates_to_cli_exit_code_as_u8() {
            assert_eq!(
                AppError::from(CliParseError::MissingSubcommand).exit_code(),
                EXIT_CODE_USAGE
            );
            assert_eq!(
                AppError::TickBudgetExceeded {
                    limit: MaxTicks::const_new::<1>(),
                    resumability: BudgetStopResumability::Resumable,
                }
                .exit_code(),
                EXIT_CODE_RESUMABLE_STOP
            );
            assert_eq!(
                AppError::JobsInDoubt(crate::plan_runner::InDoubtJobList::default()).exit_code(),
                EXIT_CODE_IN_DOUBT
            );
            assert_eq!(AppError::SessionHalted(HaltKind::Idle).exit_code(), EXIT_CODE_FAILURE);
        }
    }

    use symbiote_babl_runner::RunnerError;

    mod from {
        use super::*;

        mod symbiote_babl_runner {
            use super::*;

            mod runner_error {
                use super::*;

                #[test]
                fn maps_all_runner_error_variants_to_app_error() {
                    let invalid = AppError::from(RunnerError::InvalidConfig {
                        field: "scratch_dir",
                        detail: "empty".to_owned(),
                    });
                    assert!(matches!(
                        invalid,
                        AppError::InvalidConfig { field: "scratch_dir", ref detail } if detail == "empty"
                    ));

                    let io_err = AppError::from(RunnerError::Io {
                        operation: "read log",
                        detail: "boom".to_owned(),
                    });
                    assert!(matches!(
                        io_err,
                        AppError::Io { operation: "read log", ref detail } if detail == "boom"
                    ));

                    let locked = AppError::from(RunnerError::ScratchDirLocked {
                        scratch_dir: "/tmp/watch".to_owned(),
                    });
                    assert!(matches!(
                        locked,
                        AppError::Io { operation: "lock watch scratch directory", ref detail }
                            if detail.contains("/tmp/watch") && detail.contains("already locked")
                    ));

                    let log_locked = AppError::from(RunnerError::SignalLogLocked {
                        signal_log: "/tmp/babl.jsonl".to_owned(),
                    });
                    assert!(matches!(
                        log_locked,
                        AppError::Io { operation: "lock signal log", ref detail }
                            if detail.contains("/tmp/babl.jsonl") && detail.contains("already locked")
                    ));

                    let interrupted = AppError::from(RunnerError::Interrupted);
                    assert!(matches!(
                        interrupted,
                        AppError::Interrupted {
                            resumability: symbiote::InterruptResumability::Clean(
                                symbiote::BudgetStopResumability::Transient,
                            ),
                        }
                    ));
                    assert_eq!(interrupted.cli_exit_code(), symbiote::CliExitCode::Interrupted);
                }
            }
        }
    }

    #[test]
    fn cli_exit_code_closed_set_and_event_count_accessors_preserve_invariants() {
        use verin::ClosedSet as _;

        use crate::{
            CliExitCode, EXIT_CODE_FAILURE, EXIT_CODE_IN_DOUBT, EXIT_CODE_INTERRUPTED,
            EXIT_CODE_RESUMABLE_STOP, EXIT_CODE_SUCCESS, EXIT_CODE_USAGE,
        };

        let expected = [
            (CliExitCode::Success, "success", EXIT_CODE_SUCCESS, true),
            (CliExitCode::Failure, "failure", EXIT_CODE_FAILURE, false),
            (CliExitCode::Usage, "usage", EXIT_CODE_USAGE, false),
            (CliExitCode::ResumableStop, "resumable_stop", EXIT_CODE_RESUMABLE_STOP, false),
            (CliExitCode::InDoubt, "in_doubt", EXIT_CODE_IN_DOUBT, false),
            (CliExitCode::Interrupted, "interrupted", EXIT_CODE_INTERRUPTED, false),
        ];
        assert_eq!(CliExitCode::members().len(), expected.len());
        for (idx, (code, wire, raw, is_ok)) in expected.into_iter().enumerate() {
            assert_eq!(code.index(), idx);
            assert_eq!(CliExitCode::parse(wire), Ok(code));
            assert_eq!(code.as_u8(), raw);
            assert_eq!(code.is_success(), is_ok);
            assert_eq!(std::process::ExitCode::from(code), std::process::ExitCode::from(raw));
        }
        assert_eq!(
            AppError::from(CliParseError::MissingSubcommand).cli_exit_code(),
            CliExitCode::Usage
        );
        assert_eq!(AppError::from(CliParseError::MissingSubcommand).exit_code(), EXIT_CODE_USAGE);
        assert_eq!(EventCount::const_new::<0>().as_usize(), 0);
        assert_eq!(EventCount::const_new::<1_000_000>().as_usize(), 1_000_000);
    }
}

mod cli_error_kind {
    use core::str::FromStr as _;

    use verin::ClosedSet as _;

    use crate::CliErrorKind;

    #[test]
    fn round_trips_closed_set_wire_values() {
        for (idx, &kind) in CliErrorKind::members().iter().enumerate() {
            assert_eq!(kind.index(), idx);
            assert_eq!(*kind.refined_index().as_inner(), idx);
            assert_eq!(CliErrorKind::verus_from_index(idx), Some(kind));
            assert_eq!(CliErrorKind::verus_parse_bytes(kind.as_str().as_bytes()), Some(kind));
            assert_eq!(CliErrorKind::parse(kind.as_str()), Ok(kind));
            assert_eq!(CliErrorKind::from_str(kind.as_str()), Ok(kind));
            assert_eq!(kind.to_string(), kind.as_str());
            let encoded = serde_json::to_string(&kind).ok();
            assert_eq!(encoded.as_deref(), Some(format!("\"{}\"", kind.as_str()).as_str()));
            let decoded: Option<CliErrorKind> =
                encoded.as_deref().and_then(|json| serde_json::from_str(json).ok());
            assert_eq!(decoded, Some(kind));
        }
        assert_eq!(CliErrorKind::verus_from_index(CliErrorKind::members().len()), None);
        assert_eq!(CliErrorKind::verus_parse_bytes(b"unknown"), None);
        assert!(CliErrorKind::parse("unknown").is_err());
        assert!(CliErrorKind::from_str("unknown").is_err());
        assert!(serde_json::from_str::<CliErrorKind>("\"unknown\"").is_err());
        assert!(serde_json::from_str::<CliErrorKind>("123").is_err());
    }
}

mod scope_rollup_list {
    use super::*;

    #[test]
    fn accepts_within_bound_and_rejects_excessive_entries() {
        assert!(ScopeRollupList::empty().is_empty());
        let sample = ScopeRollup {
            scope_id: ROOT_SCOPE_ID,
            parent: None,
            session_id: None,
            revision: RevisionId::const_new::<1>(),
            open_jobs: 0,
            completed_jobs: 0,
            output_state: symbiote_kernel::ScopeOutputState::Pending,
            drain_state: symbiote_kernel::ScopeDrainState::Active,
        };
        let ok = ScopeRollupList::try_new(vec![sample; MAX_SCOPE_ROLLUPS]);
        assert!(ok.is_ok());
        assert_eq!(ok.map(|list| list.len()), Ok(MAX_SCOPE_ROLLUPS));

        let err = ScopeRollupList::try_new(vec![sample; MAX_SCOPE_ROLLUPS + 1]);
        assert!(err.is_err());
        if let Err(overflow) = err {
            assert_eq!(overflow.len(), MAX_SCOPE_ROLLUPS + 1);
            assert!(!overflow.is_empty());
            assert!(overflow.to_string().contains("exceeds maximum"));
        }
    }

    #[test]
    fn accommodates_maximum_tick_budget_scope_count() {
        let sample = ScopeRollup {
            scope_id: ROOT_SCOPE_ID,
            parent: None,
            session_id: None,
            revision: RevisionId::const_new::<1>(),
            open_jobs: 0,
            completed_jobs: 0,
            output_state: symbiote_kernel::ScopeOutputState::Returned,
            drain_state: symbiote_kernel::ScopeDrainState::Drained,
        };
        // A 32x32 composite session produces 1,057 scopes within the 10,000-tick budget,
        // and the maximum possible scopes over 10,000 ticks plus root is 10,001.
        assert_eq!(ScopeRollupList::try_new(vec![sample; 1_057]).map(|l| l.len()), Ok(1_057));
        assert_eq!(ScopeRollupList::try_new(vec![sample; 10_001]).map(|l| l.len()), Ok(10_001));
    }
}

mod build_starter_workflow {
    use super::*;

    #[test]
    fn creates_valid_two_transition_workflow() {
        let wf = build_starter_workflow();
        assert!(wf.is_some());
        if let Some(net) = wf {
            assert_eq!(net.net().transitions().len(), 2);
            assert_eq!(net.net().places().len(), 3);
        }
    }
}

mod build_starter_catalog {
    use super::*;

    #[test]
    fn registers_remediation_and_fan_out_implement_patterns() {
        let catalog = build_starter_catalog();
        let ids = starter_catalog_ids();
        assert_eq!(ids.len(), 2);
        assert_eq!(ids[0].as_str(), PATTERN_REMEDIATION);
        assert_eq!(ids[1].as_str(), PATTERN_FAN_OUT_IMPLEMENT);
        for id in &ids {
            assert!(catalog.get(id, PatternVersion::const_new::<1>()).is_some());
        }
        if let Ok(remediation_id) = PatternId::try_new(PATTERN_REMEDIATION.to_owned()) {
            assert!(catalog.get(&remediation_id, PatternVersion::const_new::<1>()).is_some());
        }
    }
}

mod build_cli_provider_config {
    use symbiote_adapter_cli::{EnvVarName, OperationalEnvVarName, SecretEnvVarName};

    use super::*;

    #[test]
    fn builds_agy_and_codex_configs_with_optional_model_and_env_passthrough() {
        let checked = (|| -> Option<()> {
            let model = ModelName::try_new("gemini-3.1-pro".to_owned()).ok()?;
            let agy = build_cli_provider_config(
                CliProviderKind::Agy,
                Some(model),
                CliExecutionMode::WorkspaceWrite,
                &CliEnvPassthrough::empty(),
            );
            assert_eq!(agy.provider, CliProviderKind::Agy);
            assert_eq!(agy.program.as_str(), "agy");
            assert_eq!(agy.execution_mode, CliExecutionMode::WorkspaceWrite);
            assert_eq!(agy.model.as_ref().map(ModelName::as_str), Some("gemini-3.1-pro"));
            assert_eq!(agy.env_policy, CliProviderKind::Agy.default_env_policy());
            assert!(!agy.env_policy.allows_any_secret());

            let op = OperationalEnvVarName::try_new("RUST_LOG").ok()?;
            let sec = SecretEnvVarName::try_new("OPENAI_API_KEY").ok()?;
            let passthrough =
                CliEnvPassthrough::try_new(vec![op.clone()], vec![sec.clone()]).ok()?;
            let codex = build_cli_provider_config(
                CliProviderKind::Codex,
                None,
                CliExecutionMode::ReadOnly,
                &passthrough,
            );
            assert_eq!(codex.provider, CliProviderKind::Codex);
            assert_eq!(codex.program.as_str(), "codex");
            assert_eq!(codex.execution_mode, CliExecutionMode::ReadOnly);
            assert_eq!(codex.model, None);
            assert!(codex.env_policy.allows_any_secret());
            assert!(codex.env_policy.allows_env_var(op.as_env_var_name()));
            assert!(codex.env_policy.allows_env_var(sec.as_env_var_name()));
            let other_secret = EnvVarName::try_new("AWS_SECRET_ACCESS_KEY").ok()?;
            assert!(!codex.env_policy.allows_env_var(&other_secret));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }
}

mod resolve_openresponses_config {
    use super::*;

    #[test]
    fn resolves_flag_and_env_fallbacks_and_redacts_api_key() {
        let env_map = BTreeMap::from([
            ("OPENAI_BASE_URL".to_owned(), "https://openai.example.com/v1".to_owned()),
            ("OPENRESPONSES_MODEL".to_owned(), "gpt-5.4".to_owned()),
            ("OPENAI_API_KEY".to_owned(), "sk-env-secret".to_owned()),
        ]);

        let checked = sample_run_options(ProviderChoice::OpenResponses, None, None).map(|opts| {
            let cfg = resolve_openresponses_config(&opts, |k| env_map.get(k).cloned());
            assert!(cfg.is_ok());
            if let Ok(resolved) = cfg {
                assert_eq!(resolved.base_url().as_str(), "https://openai.example.com/v1");
                assert_eq!(resolved.model.as_str(), "gpt-5.4");
                assert_eq!(
                    resolved.bearer_token().map(BearerToken::expose_secret),
                    Some("sk-env-secret")
                );
                assert!(!format!("{resolved:?}").contains("sk-env-secret"));
            }

            let mut preferred_env = env_map.clone();
            drop(preferred_env.insert(
                "OPENRESPONSES_BASE_URL".to_owned(),
                "https://preferred.example.com/v1".to_owned(),
            ));
            drop(
                preferred_env.insert("OPENRESPONSES_API_KEY".to_owned(), "sk-preferred".to_owned()),
            );
            let preferred = resolve_openresponses_config(&opts, |k| preferred_env.get(k).cloned());
            assert!(preferred.is_ok());
            if let Ok(resolved) = preferred {
                assert_eq!(resolved.base_url().as_str(), "https://preferred.example.com/v1");
                assert_eq!(
                    resolved.bearer_token().map(BearerToken::expose_secret),
                    Some("sk-preferred")
                );
            }
        });
        assert_eq!(checked, Some(()));

        let no_key_checked = sample_run_options(
            ProviderChoice::OpenResponses,
            Some("local-model"),
            Some("http://127.0.0.1:8080"),
        )
        .map(|opts| {
            let resolved = resolve_openresponses_config(&opts, |_| None);
            assert!(resolved.is_ok());
            if let Ok(cfg) = resolved {
                assert_eq!(cfg.base_url().as_str(), "http://127.0.0.1:8080");
                assert_eq!(cfg.model.as_str(), "local-model");
                assert_eq!(cfg.bearer_token(), None);
            }
        });
        assert_eq!(no_key_checked, Some(()));
    }

    #[test]
    fn rejects_missing_or_invalid_url_and_model_from_environment() {
        let checked = sample_run_options(ProviderChoice::OpenResponses, None, None).map(|opts| {
            assert!(matches!(
                resolve_openresponses_config(&opts, |_| None),
                Err(AppError::MissingConfig(_))
            ));
            assert!(matches!(
                resolve_openresponses_config(&opts, |k| {
                    (k == "OPENRESPONSES_BASE_URL").then(|| "https://api.example.com/v1".to_owned())
                }),
                Err(AppError::MissingConfig(_))
            ));
            assert!(matches!(
                resolve_openresponses_config(&opts, |k| match k {
                    "OPENRESPONSES_BASE_URL" => Some("ftp://invalid".to_owned()),
                    "OPENRESPONSES_MODEL" => Some("gpt-5.4".to_owned()),
                    _ => None,
                }),
                Err(AppError::InvalidConfig { field: "base_url", .. })
            ));
            assert!(matches!(
                resolve_openresponses_config(&opts, |k| match k {
                    "OPENRESPONSES_BASE_URL" => Some("https://api.example.com/v1".to_owned()),
                    "OPENRESPONSES_MODEL" => Some("bad model!".to_owned()),
                    _ => None,
                }),
                Err(AppError::InvalidConfig { field: "model", .. })
            ));
            assert!(matches!(
                resolve_openresponses_config(&opts, |k| match k {
                    "OPENRESPONSES_BASE_URL" => Some("https://api.example.com/v1".to_owned()),
                    "OPENRESPONSES_MODEL" => Some("gpt-5.4".to_owned()),
                    "OPENRESPONSES_API_KEY" => Some("sk-bad\r\nX-Inject: 1".to_owned()),
                    _ => None,
                }),
                Err(AppError::InvalidConfig { field: "bearer_token", .. })
            ));
            assert!(matches!(
                resolve_openresponses_config(&opts, |k| match k {
                    "OPENRESPONSES_BASE_URL" => Some("http://api.example.com/v1".to_owned()),
                    "OPENRESPONSES_MODEL" => Some("gpt-5.4".to_owned()),
                    "OPENRESPONSES_API_KEY" => Some("sk-plain-http-secret".to_owned()),
                    _ => None,
                }),
                Err(AppError::InvalidConfig { field: "bearer_token", .. })
            ));
        });
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn rejects_base_url_whose_responses_endpoint_exceeds_bound() {
        let prefix = "https://api.example.com/";
        let near_limit = format!("{prefix}{}", "a".repeat(2_044 - prefix.len()));
        assert_eq!(near_limit.len(), 2_044);

        // Via --base-url CLI option.
        let flag_checked =
            sample_run_options(ProviderChoice::OpenResponses, Some("gpt-5.4"), Some(&near_limit))
                .map(|opts| {
                    assert!(matches!(
                        resolve_openresponses_config(&opts, |_| None),
                        Err(AppError::InvalidConfig { field: "base_url", .. })
                    ));
                });
        assert_eq!(flag_checked, Some(()));

        // Via OPENRESPONSES_BASE_URL environment variable.
        let env_checked = sample_run_options(ProviderChoice::OpenResponses, Some("gpt-5.4"), None)
            .map(|opts| {
                assert!(matches!(
                    resolve_openresponses_config(&opts, |k| {
                        (k == "OPENRESPONSES_BASE_URL").then(|| near_limit.clone())
                    }),
                    Err(AppError::InvalidConfig { field: "base_url", .. })
                ));
            });
        assert_eq!(env_checked, Some(()));
    }
}

mod execute_session_with_worker {
    use std::collections::VecDeque;

    use super::*;

    macro_rules! stateless_test_worker_port_boilerplate {
        () => {
            fn send_cancel(&mut self, _job: JobId, _signal: symbiote_runtime::CancelSignal) {}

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
        };
    }

    struct RejectingWorker;

    impl WorkerPort<String> for RejectingWorker {
        fn producer_provenance(
            &self,
            _job: &DispatchedJob<String>,
        ) -> symbiote_runtime::ProducerProvenance {
            symbiote_runtime::ProducerProvenance::Synthetic
        }

        fn dispatch(&mut self, _job: DispatchedJob<String>) -> Result<(), WorkerError> {
            Err(WorkerError::DispatchRejected("offline".to_owned()))
        }

        fn poll_report(&mut self) -> Option<WorkerReport<String>> {
            None
        }

        stateless_test_worker_port_boilerplate!();
    }

    struct DelayedWorker {
        empty_polls: usize,
        complete_jobs: bool,
        pending: VecDeque<Option<WorkerReport<String>>>,
    }

    impl DelayedWorker {
        const fn new(empty_polls: usize, complete_jobs: bool) -> Self {
            Self { empty_polls, complete_jobs, pending: VecDeque::new() }
        }
    }

    impl WorkerPort<String> for DelayedWorker {
        fn producer_provenance(
            &self,
            _job: &DispatchedJob<String>,
        ) -> symbiote_runtime::ProducerProvenance {
            symbiote_runtime::ProducerProvenance::Synthetic
        }

        fn dispatch(&mut self, job: DispatchedJob<String>) -> Result<(), WorkerError> {
            let job_id = job.job_id;
            let note = if *job.input.capability() == CAP_PLAN {
                "async-plan".to_owned()
            } else {
                "async-verify".to_owned()
            };
            self.pending.push_back(Some(WorkerReport::Started { job: job_id }));
            for _ in 0..self.empty_polls {
                self.pending.push_back(None);
            }
            if self.complete_jobs {
                self.pending.push_back(Some(WorkerReport::Succeeded {
                    job: job_id,
                    outcome: GuardTag::const_new::<1>(),
                    context_delta: vec![note],
                    expansion: None,
                }));
            }
            Ok(())
        }

        fn poll_report(&mut self) -> Option<WorkerReport<String>> {
            self.pending.pop_front().flatten()
        }

        stateless_test_worker_port_boilerplate!();
    }

    struct StuckWorker {
        pending: VecDeque<WorkerReport<String>>,
    }

    impl StuckWorker {
        const fn new() -> Self {
            Self { pending: VecDeque::new() }
        }

        fn guarded_child_workflow() -> Option<WorkflowNet<symbiote_kernel::CapabilityId, GuardTag>>
        {
            let p1 = PlaceId::const_new::<1>();
            let p2 = PlaceId::const_new::<2>();
            let tr = Transition::try_atomic(
                TransitionId::const_new::<1>(),
                vec![InputPort::dependency(p1, Some(GuardTag::const_new::<2>()))],
                vec![p2],
                CAP_REMEDIATE,
            )
            .ok()?;
            let net = PetriNet::try_new(vec![p1, p2], vec![tr]).ok()?;
            WorkflowNet::try_new(net, p1, p2, Vec::new()).ok()
        }
    }

    impl WorkerPort<String> for StuckWorker {
        fn producer_provenance(
            &self,
            _job: &DispatchedJob<String>,
        ) -> symbiote_runtime::ProducerProvenance {
            symbiote_runtime::ProducerProvenance::Synthetic
        }

        fn dispatch(&mut self, job: DispatchedJob<String>) -> Result<(), WorkerError> {
            self.pending.push_back(WorkerReport::Started { job: job.job_id });
            self.pending.push_back(WorkerReport::Succeeded {
                job: job.job_id,
                outcome: GuardTag::const_new::<1>(),
                context_delta: vec!["unmatched".to_owned()],
                expansion: Self::guarded_child_workflow().map(ExpansionProposal::Inline),
            });
            Ok(())
        }

        fn poll_report(&mut self) -> Option<WorkerReport<String>> {
            self.pending.pop_front()
        }

        stateless_test_worker_port_boilerplate!();
    }

    #[test]
    fn runs_agy_and_codex_workers_with_dynamic_splice() {
        let goal = GoalText::from_str("ship verified app").ok();
        let checked = goal.map(|g| {
            let mut agy_runner = FakeProcessRunner::new();
            agy_runner.push_stdout(agy_receipt(&json!({
                "outcome": 1,
                "context_delta": ["plan-ok"],
                "expansion": { "PatternRef": { "id": "remediation", "version": 1 } }
            })));
            agy_runner.push_stdout(agy_receipt(&json!({
                "outcome": 1,
                "context_delta": ["remediated"]
            })));
            agy_runner.push_stdout(agy_receipt(&json!({
                "outcome": 1,
                "context_delta": ["verified"]
            })));
            let agy_worker = CliWorkerPort::new(
                build_cli_provider_config(
                    CliProviderKind::Agy,
                    ModelName::try_new("gemini-3.1-pro".to_owned()).ok(),
                    CliExecutionMode::ReadOnly,
                    &CliEnvPassthrough::empty(),
                ),
                agy_runner,
                starter_catalog_ids(),
            );
            let agy_summary = execute_session_with_worker(
                ProviderChoice::Agy,
                &g,
                MaxTicks::const_new::<64>(),
                agy_worker,
            );
            assert!(agy_summary.is_ok());
            if let Ok(rep) = agy_summary {
                assert_eq!(rep.provider, ProviderChoice::Agy);
                assert_eq!(rep.splices_admitted, EventCount::const_new::<1>());
                assert_eq!(
                    rep.final_context.items(),
                    ["ship verified app", "plan-ok", "remediated", "verified"]
                );
                assert_eq!(rep.scope_rollup.len(), 1);
                assert_eq!(rep.scope_rollup[0].scope_id, ROOT_SCOPE_ID);
                assert_eq!(rep.scope_rollup[0].revision, RevisionId::const_new::<2>());
                assert!(rep.scope_rollup[0].output_state.is_returned());
                assert!(rep.scope_rollup[0].drain_state.is_drained());
            }

            let mut codex_runner = FakeProcessRunner::new();
            codex_runner.push_stdout(codex_jsonl(&json!({
                "outcome": 1,
                "context_delta": ["codex-plan"]
            })));
            codex_runner.push_stdout(codex_jsonl(&json!({
                "outcome": 1,
                "context_delta": ["codex-verify"]
            })));
            let codex_worker = CliWorkerPort::new(
                build_cli_provider_config(
                    CliProviderKind::Codex,
                    ModelName::try_new("gpt-5.4".to_owned()).ok(),
                    CliExecutionMode::ReadOnly,
                    &CliEnvPassthrough::empty(),
                ),
                codex_runner,
                starter_catalog_ids(),
            );
            let codex_summary = execute_session_with_worker(
                ProviderChoice::Codex,
                &g,
                MaxTicks::const_new::<64>(),
                codex_worker,
            );
            assert!(codex_summary.is_ok());
            if let Ok(rep) = codex_summary {
                assert_eq!(rep.provider, ProviderChoice::Codex);
                assert_eq!(rep.splices_admitted, EventCount::const_new::<0>());
                assert_eq!(
                    rep.final_context.items(),
                    ["ship verified app", "codex-plan", "codex-verify"]
                );
            }
        });
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn runs_openresponses_worker_over_fake_http_transport() {
        let goal = GoalText::from_str("ship verified app").ok();
        let opts = sample_run_options(
            ProviderChoice::OpenResponses,
            Some("gpt-5.4"),
            Some("https://api.example.com/v1"),
        );
        let checked = goal.zip(opts).map(|(g, o)| {
            let mut transport = FakeHttpTransport::new();
            if let Ok(body) =
                symbiote_adapter_llm::HttpResponseBody::try_new(openresponses_completed(&json!({
                    "outcome": 1,
                    "context_delta": ["llm-plan"]
                })))
            {
                transport.push_json_ok(body);
            }
            if let Ok(body) =
                symbiote_adapter_llm::HttpResponseBody::try_new(openresponses_completed(&json!({
                    "outcome": 1,
                    "context_delta": ["llm-verify"]
                })))
            {
                transport.push_json_ok(body);
            }
            if let Ok(cfg) = resolve_openresponses_config(&o, |_| None) {
                let llm_worker =
                    OpenResponsesWorkerPort::new(cfg, transport, starter_catalog_ids());
                let llm_summary = execute_session_with_worker(
                    ProviderChoice::OpenResponses,
                    &g,
                    MaxTicks::const_new::<64>(),
                    llm_worker,
                );
                assert!(llm_summary.is_ok());
                if let Ok(rep) = llm_summary {
                    assert_eq!(rep.provider, ProviderChoice::OpenResponses);
                    assert_eq!(
                        rep.final_context.items(),
                        ["ship verified app", "llm-plan", "llm-verify"]
                    );
                }
            }
        });
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn reports_tick_budget_exceeded_and_halted_sessions() {
        let goal = GoalText::from_str("check failure modes").ok();
        let checked = goal.map(|g| {
            // Budget of 2 ticks cannot complete a 2-step workflow.
            let mut fast_runner = FakeProcessRunner::new();
            fast_runner.push_stdout(agy_receipt(&json!({
                "outcome": 1,
                "context_delta": ["plan"]
            })));
            let worker_budget = CliWorkerPort::new(
                build_cli_provider_config(
                    CliProviderKind::Agy,
                    None,
                    CliExecutionMode::ReadOnly,
                    &CliEnvPassthrough::empty(),
                ),
                fast_runner,
                starter_catalog_ids(),
            );
            let budget_res = execute_session_with_worker(
                ProviderChoice::Agy,
                &g,
                MaxTicks::const_new::<2>(),
                worker_budget,
            );
            assert_eq!(
                budget_res,
                Err(AppError::TickBudgetExceeded {
                    limit: MaxTicks::const_new::<2>(),
                    resumability: BudgetStopResumability::Transient,
                })
            );
            assert_eq!(budget_res.err().map(|e| e.exit_code()), Some(EXIT_CODE_FAILURE));
            assert_eq!(
                AppError::TickBudgetExceeded {
                    limit: MaxTicks::const_new::<2>(),
                    resumability: BudgetStopResumability::Resumable,
                }
                .exit_code(),
                EXIT_CODE_RESUMABLE_STOP
            );

            // Non-zero exit fails the Plan job so Session halts in Idle.
            let mut failing_runner = FakeProcessRunner::new();
            failing_runner.push_output(ProcessOutput::new(
                ProcessExit::Exited(ExitCode::const_new::<1>()),
                String::new(),
                "provider failed".to_owned(),
            ));
            let worker_fail = CliWorkerPort::new(
                build_cli_provider_config(
                    CliProviderKind::Agy,
                    None,
                    CliExecutionMode::ReadOnly,
                    &CliEnvPassthrough::empty(),
                ),
                failing_runner,
                starter_catalog_ids(),
            );
            assert_eq!(
                execute_session_with_worker(
                    ProviderChoice::Agy,
                    &g,
                    MaxTicks::const_new::<32>(),
                    worker_fail,
                ),
                Err(AppError::SessionHalted(HaltKind::Idle))
            );

            // Unmatched guarded Token halts immediately with HaltKind::Stuck.
            assert_eq!(
                execute_session_with_worker(
                    ProviderChoice::Agy,
                    &g,
                    MaxTicks::const_new::<32>(),
                    StuckWorker::new(),
                ),
                Err(AppError::SessionHalted(HaltKind::Stuck))
            );

            // Worker dispatch rejection surfaces as AppError::Runtime(RuntimeError::Worker(_)).
            assert_eq!(
                execute_session_with_worker(
                    ProviderChoice::Agy,
                    &g,
                    MaxTicks::const_new::<32>(),
                    RejectingWorker,
                ),
                Err(AppError::Runtime(RuntimeError::Worker(WorkerError::DispatchRejected(
                    "offline".to_owned()
                ))))
            );
        });
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn continues_polling_through_blocked_ticks_until_completion_or_budget() {
        let goal = GoalText::from_str("async work").ok();
        let checked = goal.map(|g| {
            // One or more empty polls between Started and Succeeded complete cleanly.
            for empty_polls in [0usize, 1, 3] {
                let expected_ticks = 9 + 2 * empty_polls;
                let exact_budget = MaxTicks::try_from_usize(expected_ticks);
                let tight_budget = MaxTicks::try_from_usize(expected_ticks - 1);
                assert!(exact_budget.is_some());
                assert!(tight_budget.is_some());

                if let Some(budget) = exact_budget {
                    let result = execute_session_with_worker(
                        ProviderChoice::Codex,
                        &g,
                        budget,
                        DelayedWorker::new(empty_polls, true),
                    );
                    assert!(result.is_ok(), "empty_polls={empty_polls}, result={result:?}");
                    if let Ok(summary) = result {
                        assert_eq!(summary.ticks, budget);
                        assert_eq!(
                            summary.final_context.items(),
                            ["async work", "async-plan", "async-verify"]
                        );
                    }
                }

                if let Some(budget) = tight_budget {
                    let exceeded = execute_session_with_worker(
                        ProviderChoice::Codex,
                        &g,
                        budget,
                        DelayedWorker::new(empty_polls, true),
                    );
                    assert_eq!(
                        exceeded,
                        Err(AppError::TickBudgetExceeded {
                            limit: budget,
                            resumability: BudgetStopResumability::Transient,
                        })
                    );
                }
            }

            // Staying Blocked past max_ticks returns TickBudgetExceeded, not SessionHalted.
            let stalled = execute_session_with_worker(
                ProviderChoice::Codex,
                &g,
                MaxTicks::const_new::<8>(),
                DelayedWorker::new(0, false),
            );
            assert_eq!(
                stalled,
                Err(AppError::TickBudgetExceeded {
                    limit: MaxTicks::const_new::<8>(),
                    resumability: BudgetStopResumability::Transient,
                })
            );
        });
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn propagates_snapshot_load_error_instead_of_silently_defaulting() {
        let state = ExecutionState::new();
        let contexts = ContextStore::new();
        let err = StoreError::Io {
            op: symbiote_runtime::StoreIoOp::ReadFile,
            kind: symbiote_runtime::StoreIoErrorKind::Other,
        };
        let result = summarize_completed_session(
            ProviderChoice::Agy,
            MaxTicks::const_new::<1>(),
            state.view(),
            &contexts,
            &[],
            Err(err),
        );
        assert_eq!(result, Err(AppError::Runtime(RuntimeError::Store(err))));
    }

    struct ForkToExitWorker {
        reports: VecDeque<WorkerReport<String>>,
    }

    impl ForkToExitWorker {
        fn inline_fork_to_exit() -> Option<WorkflowNet<symbiote_kernel::CapabilityId, GuardTag>> {
            let p1 = PlaceId::const_new::<1>();
            let p2 = PlaceId::const_new::<2>();
            let p3 = PlaceId::const_new::<3>();
            let p_exit = PlaceId::const_new::<4>();
            let t1 = Transition::try_atomic(
                TransitionId::const_new::<1>(),
                vec![InputPort::dependency(p1, None)],
                vec![p2, p3],
                symbiote_kernel::CapabilityId::const_new::<10>(),
            )
            .ok()?;
            let t2 = Transition::try_atomic(
                TransitionId::const_new::<2>(),
                vec![InputPort::dependency(p2, None)],
                vec![p_exit],
                symbiote_kernel::CapabilityId::const_new::<11>(),
            )
            .ok()?;
            let t3 = Transition::try_atomic(
                TransitionId::const_new::<3>(),
                vec![InputPort::dependency(p3, None)],
                vec![p_exit],
                symbiote_kernel::CapabilityId::const_new::<12>(),
            )
            .ok()?;
            let net = PetriNet::try_new(vec![p1, p2, p3, p_exit], vec![t1, t2, t3]).ok()?;
            WorkflowNet::try_new(net, p1, p_exit, Vec::new()).ok()
        }
    }

    impl WorkerPort<String> for ForkToExitWorker {
        fn producer_provenance(
            &self,
            _job: &DispatchedJob<String>,
        ) -> symbiote_runtime::ProducerProvenance {
            symbiote_runtime::ProducerProvenance::Synthetic
        }

        fn dispatch(&mut self, job: DispatchedJob<String>) -> Result<(), WorkerError> {
            let cap = *job.input.capability();
            let (delta, expansion) = if cap == CAP_PLAN {
                (vec!["plan-done".to_owned()], None)
            } else if cap == super::super::CAP_VERIFY {
                (
                    vec!["verify-done".to_owned()],
                    Self::inline_fork_to_exit().map(ExpansionProposal::Inline),
                )
            } else if cap == symbiote_kernel::CapabilityId::const_new::<10>() {
                (vec!["fork-done".to_owned()], None)
            } else if cap == symbiote_kernel::CapabilityId::const_new::<11>() {
                (vec!["branch-left".to_owned()], None)
            } else {
                (vec!["branch-right".to_owned()], None)
            };
            self.reports.push_back(WorkerReport::Started { job: job.job_id });
            self.reports.push_back(WorkerReport::Succeeded {
                job: job.job_id,
                outcome: GuardTag::const_new::<1>(),
                context_delta: delta,
                expansion,
            });
            Ok(())
        }

        fn poll_report(&mut self) -> Option<WorkerReport<String>> {
            self.reports.pop_front()
        }

        stateless_test_worker_port_boilerplate!();
    }

    #[test]
    fn joins_all_root_exit_tokens_in_canonical_order() {
        let goal = GoalText::from_str("multi-exit").ok();
        let checked = goal.map(|g| {
            let summary = execute_session_with_worker(
                ProviderChoice::Agy,
                &g,
                MaxTicks::const_new::<64>(),
                ForkToExitWorker { reports: VecDeque::new() },
            );
            assert!(summary.is_ok(), "unexpected error: {summary:?}");
            if let Ok(sum) = summary {
                assert_eq!(
                    sum.final_context.items(),
                    &[
                        "multi-exit".to_owned(),
                        "plan-done".to_owned(),
                        "verify-done".to_owned(),
                        "fork-done".to_owned(),
                        "branch-left".to_owned(),
                        "branch-right".to_owned(),
                    ]
                );
            }
        });
        assert_eq!(checked, Some(()));

        let state = ExecutionState::new();
        let empty_store = ContextStore::new();
        let empty_summary = summarize_completed_session(
            ProviderChoice::Agy,
            MaxTicks::const_new::<1>(),
            state.view(),
            &empty_store,
            &[],
            Ok(symbiote_runtime::EventLogSnapshot::default()),
        );
        assert!(empty_summary.is_ok_and(|s| s.final_context.is_empty()));
    }

    struct ConflictingSeqWorker {
        reports: VecDeque<(Option<symbiote_runtime::JobReportSeq>, WorkerReport<String>)>,
        current: Option<(Option<symbiote_runtime::JobReportSeq>, WorkerReport<String>)>,
    }

    impl WorkerPort<String> for ConflictingSeqWorker {
        fn dispatch(&mut self, job: DispatchedJob<String>) -> Result<(), WorkerError> {
            let s1 = symbiote_runtime::JobReportSeq::INITIAL;
            let s2 = symbiote_runtime::JobReportSeq::const_new::<2>();
            self.reports.push_back((Some(s1), WorkerReport::Started { job: job.job_id }));
            self.reports.push_back((Some(s1), WorkerReport::InDoubt { job: job.job_id }));
            self.reports.push_back((
                Some(s2),
                WorkerReport::Succeeded {
                    job: job.job_id,
                    outcome: GuardTag::const_new::<1>(),
                    context_delta: vec!["done".to_owned()],
                    expansion: None,
                },
            ));
            Ok(())
        }

        fn poll_report(&mut self) -> Option<WorkerReport<String>> {
            self.current = self.reports.pop_front();
            self.current.as_ref().map(|(_, r)| r.clone())
        }

        fn poll_durable_report(&mut self) -> Option<WorkerReport<String>> {
            if let Some((_, r)) = &self.current {
                return Some(r.clone());
            }
            self.poll_report()
        }

        fn acknowledge_report(&mut self, job: symbiote_kernel::JobId) {
            if self.current.as_ref().is_some_and(|(_, r)| r.job_id() == job) {
                self.current = None;
            }
        }

        fn unacknowledged_report(&self) -> Option<WorkerReport<String>> {
            self.current.as_ref().map(|(_, r)| r.clone())
        }

        fn unacknowledged_report_seq(&self) -> Option<symbiote_runtime::JobReportSeq> {
            self.current.as_ref().and_then(|(s, _)| *s)
        }

        fn send_cancel(
            &mut self,
            _job: symbiote_kernel::JobId,
            _signal: symbiote_runtime::CancelSignal,
        ) {
        }

        fn poll_sequenced_report(
            &mut self,
        ) -> Option<symbiote_runtime::SequencedWorkerReport<String>> {
            None
        }

        fn job_ownership(
            &self,
            _job: symbiote_kernel::JobId,
        ) -> symbiote_runtime::WorkerJobOwnership {
            symbiote_runtime::WorkerJobOwnership::Owned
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

        fn retention_state(&self) -> symbiote_runtime::WorkerRetentionState {
            symbiote_runtime::WorkerRetentionState::Clean
        }

        fn session_binding(&self) -> Option<symbiote_runtime::SessionBinding> {
            None
        }

        fn session_initial_context(&self) -> Option<&symbiote_context::Context<String>> {
            None
        }

        fn verify_session_binding(
            &self,
            _expected: symbiote_runtime::SessionBinding,
        ) -> Result<(), symbiote_runtime::WorkerSessionError> {
            Ok(())
        }

        fn bind_session(
            &mut self,
            _binding: symbiote_runtime::SessionBinding,
        ) -> Result<(), symbiote_runtime::WorkerSessionError> {
            Ok(())
        }

        fn verify_session_binding_with_context(
            &self,
            _expected: symbiote_runtime::SessionBinding,
            _initial_context: &symbiote_context::Context<String>,
        ) -> Result<(), symbiote_runtime::WorkerSessionError> {
            Ok(())
        }

        fn bind_session_with_context(
            &mut self,
            _binding: symbiote_runtime::SessionBinding,
            _initial_context: &symbiote_context::Context<String>,
        ) -> Result<(), symbiote_runtime::WorkerSessionError> {
            Ok(())
        }

        fn restore_job_report_cursor(
            &mut self,
            _job: symbiote_kernel::JobId,
            _cursor: symbiote_runtime::JobReportCursor,
        ) {
        }

        fn deliver_steering_guidance(
            &mut self,
            _job: symbiote_kernel::JobId,
            _guidance: &[symbiote_runtime::SteeringGuidance],
        ) {
        }

        fn producer_provenance(
            &self,
            _job: &DispatchedJob<String>,
        ) -> symbiote_runtime::ProducerProvenance {
            symbiote_runtime::ProducerProvenance::Synthetic
        }
    }

    #[test]
    fn warns_to_diagnostics_when_a_worker_report_is_dropped() {
        let goal = GoalText::from_str("warn-dropped").ok();
        let checked = goal.map(|g| {
            let mut diag = Vec::new();
            let summary = super::super::execute_session_with_diagnostics(
                ProviderChoice::Agy,
                &g,
                MaxTicks::const_new::<64>(),
                ConflictingSeqWorker { reports: VecDeque::new(), current: None },
                &mut diag,
            );
            assert!(summary.is_ok(), "unexpected error: {summary:?}");
            let text = String::from_utf8_lossy(&diag);
            assert!(text.contains("dropped a report about job"), "missing warning: {text}");
        });
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn summarize_fails_closed_on_missing_or_overflowing_exit_context() {
        let state = ExecutionState::new();
        let empty_store = ContextStore::new();
        let mut env = symbiote_runtime::DeterministicEnv::new();
        let e1 = symbiote_runtime::RuntimeEnv::next_event_id(
            &mut env,
            symbiote_runtime::COORDINATOR_PRODUCER,
        )
        .ok();
        let e2 = symbiote_runtime::RuntimeEnv::next_event_id(
            &mut env,
            symbiote_runtime::COORDINATOR_PRODUCER,
        )
        .ok();
        let checked_errors = e1.zip(e2).map(|(e1, e2)| {
            let missing_id = symbiote_context::ContextId::const_new::<9>();
            let missing_tok =
                symbiote_kernel::KernelToken::new(e1, missing_id, GuardTag::const_new::<1>());
            let missing_res = summarize_completed_session(
                ProviderChoice::Agy,
                MaxTicks::const_new::<1>(),
                state.view(),
                &empty_store,
                &[missing_tok],
                Ok(symbiote_runtime::EventLogSnapshot::default()),
            );
            assert_eq!(
                missing_res,
                Err(AppError::Runtime(RuntimeError::Kernel(KernelError::MissingContext(
                    missing_id
                ))))
            );

            let mut store = ContextStore::new();
            let left_ctx =
                symbiote_context::Context::try_new((0..150).map(|i| format!("l-{i}")).collect())
                    .ok()
                    .and_then(|c| store.intern(c).ok());
            let right_ctx =
                symbiote_context::Context::try_new((0..150).map(|i| format!("r-{i}")).collect())
                    .ok()
                    .and_then(|c| store.intern(c).ok());
            let overflow_checked = left_ctx.zip(right_ctx).map(|(c1, c2)| {
                let t1 = symbiote_kernel::KernelToken::new(e1, c1, GuardTag::const_new::<1>());
                let t2 = symbiote_kernel::KernelToken::new(e2, c2, GuardTag::const_new::<1>());
                let res = summarize_completed_session(
                    ProviderChoice::Agy,
                    MaxTicks::const_new::<1>(),
                    state.view(),
                    &store,
                    &[t1, t2],
                    Ok(symbiote_runtime::EventLogSnapshot::default()),
                );
                assert_eq!(
                    res,
                    Err(AppError::Runtime(RuntimeError::Context(
                        symbiote_context::ContextError::LimitExceeded
                    )))
                );
            });
            assert_eq!(overflow_checked, Some(()));
        });
        assert_eq!(checked_errors, Some(()));
    }

    #[test]
    fn domain_validation_helpers_propagate_errors_without_fallback() {
        struct FailAfterFmt(usize);
        impl core::fmt::Write for FailAfterFmt {
            fn write_str(&mut self, _s: &str) -> core::fmt::Result {
                if self.0 == 0 {
                    return Err(core::fmt::Error);
                }
                self.0 -= 1;
                Ok(())
            }
        }

        assert!(checked_context(vec!["goal".to_owned()]).is_ok());
        assert_eq!(
            checked_context(vec!["item".to_owned(); symbiote_context::MAX_CONTEXT_ITEMS + 1]),
            Err(AppError::Runtime(RuntimeError::Context(
                symbiote_context::ContextError::LimitExceeded
            )))
        );

        assert_eq!(checked_tick_count(1), Ok(MaxTicks::const_new::<1>()));
        assert!(matches!(
            checked_tick_count(0),
            Err(AppError::InvalidConfig { field: "ticks", .. })
        ));
        assert!(matches!(
            checked_tick_count(usize::from(crate::cli::MAX_SESSION_TICKS) + 1),
            Err(AppError::InvalidConfig { field: "ticks", .. })
        ));
        assert!(matches!(
            checked_tick_count(usize::MAX),
            Err(AppError::InvalidConfig { field: "ticks", .. })
        ));

        assert_eq!(checked_event_count("accepted_events", 0), Ok(EventCount::const_new::<0>()));
        assert_eq!(
            checked_event_count("splices_admitted", 1_000_000),
            Ok(EventCount::const_new::<1_000_000>())
        );
        assert!(matches!(
            checked_event_count("rejected_events", 1_000_001),
            Err(AppError::InvalidConfig { field: "rejected_events", .. })
        ));
        assert!(matches!(
            checked_event_count("rejected_events", usize::MAX),
            Err(AppError::InvalidConfig { field: "rejected_events", .. })
        ));

        assert_eq!(EventCount::from_str("0"), Ok(EventCount::const_new::<0>()));
        assert_eq!(EventCount::from_str("1000000"), Ok(EventCount::const_new::<1_000_000>()));
        assert!(EventCount::from_str("1000001").is_err());
        assert!(EventCount::from_str("bad").is_err());

        assert_eq!(
            super::super::derive_final_context(&ContextStore::new(), &[]),
            Ok(symbiote_context::Context::empty())
        );

        let sample_rollup = ScopeRollup {
            scope_id: ROOT_SCOPE_ID,
            parent: None,
            session_id: None,
            revision: RevisionId::const_new::<1>(),
            open_jobs: 0,
            completed_jobs: 0,
            output_state: symbiote_kernel::ScopeOutputState::Pending,
            drain_state: symbiote_kernel::ScopeDrainState::Drained,
        };
        assert!(super::super::ScopeRollupList::try_new(vec![sample_rollup]).is_ok());
        assert!(
            super::super::ScopeRollupList::try_new(vec![sample_rollup; MAX_SCOPE_ROLLUPS + 1])
                .is_err()
        );

        let ver_err = symbiote_runtime::FormatVersion::decode_optional(
            symbiote_runtime::PersistedArtifactKind::PlanBindings,
            Some(99),
        );
        assert!(ver_err.is_err());
        if let Err(ver_err) = ver_err {
            let app_err = AppError::UnsupportedFormatVersion(ver_err);
            assert_eq!(app_err.exit_code(), EXIT_CODE_FAILURE);
            assert!(app_err.to_string().contains("unsupported format_version 99"));
            assert!(app_err.to_string().contains("plan_bindings.json"));
        }

        let in_doubt_err = AppError::JobsInDoubt(
            crate::plan_runner::InDoubtJobList::try_new(vec![
                crate::plan_runner::InDoubtJobSummary {
                    job_id: JobId::const_new::<1>(),
                    scope_id: ROOT_SCOPE_ID,
                    transition_id: TransitionId::const_new::<1>(),
                    task_id: symbiote_plan::TaskId::try_new("T-1".to_owned()).ok(),
                },
                crate::plan_runner::InDoubtJobSummary {
                    job_id: JobId::const_new::<2>(),
                    scope_id: symbiote_kernel::ScopeInstanceId::const_new::<2>(),
                    transition_id: TransitionId::const_new::<2>(),
                    task_id: None,
                },
            ])
            .unwrap_or_default(),
        );
        for fail_at in 0..32 {
            use core::fmt::Write as _;
            let mut w = FailAfterFmt(fail_at);
            let _ = write!(w, "{in_doubt_err}");
        }
    }

    #[test]
    fn round_trips_session_closed_sets_serde_and_rejects_invalid_or_non_string() {
        for &kind in HaltKind::members() {
            let encoded = serde_json::to_string(&kind);
            assert!(encoded.is_ok());
            if let Ok(json_str) = encoded {
                assert_eq!(serde_json::from_str::<HaltKind>(&json_str).ok(), Some(kind));
            }
        }
        assert!(serde_json::from_str::<HaltKind>("\"blocked\"").is_err());
        assert!(serde_json::from_str::<HaltKind>("123").is_err());

        for &resumability in BudgetStopResumability::members() {
            let encoded = serde_json::to_string(&resumability);
            assert!(encoded.is_ok());
            if let Ok(json_str) = encoded {
                assert_eq!(
                    serde_json::from_str::<BudgetStopResumability>(&json_str).ok(),
                    Some(resumability)
                );
            }
        }
        assert!(serde_json::from_str::<BudgetStopResumability>("\"other\"").is_err());
        assert!(serde_json::from_str::<BudgetStopResumability>("123").is_err());

        for &code in crate::CliExitCode::members() {
            let encoded = serde_json::to_string(&code);
            assert!(encoded.is_ok());
            if let Ok(json_str) = encoded {
                assert_eq!(serde_json::from_str::<crate::CliExitCode>(&json_str).ok(), Some(code));
            }
        }
        assert!(serde_json::from_str::<crate::CliExitCode>("\"bogus\"").is_err());
        assert!(serde_json::from_str::<crate::CliExitCode>("123").is_err());
    }
}

mod derive_final_context {
    use super::*;

    #[test]
    fn rejects_joined_exit_contexts_exceeding_max_context_total_bytes() {
        let mut join_store = ContextStore::new();
        let half_len = symbiote_context::MAX_CONTEXT_TOTAL_BYTES / 2 + 1;
        let left_ctx = symbiote_context::Context::try_new(vec!["a".repeat(half_len)]).ok();
        let right_ctx = symbiote_context::Context::try_new(vec!["b".repeat(half_len)]).ok();
        assert!(left_ctx.is_some() && right_ctx.is_some());
        if let (Some(left_ctx), Some(right_ctx), Some(e1), Some(e2)) = (
            left_ctx,
            right_ctx,
            symbiote_event_log::EventId::try_new(1, 1).ok(),
            symbiote_event_log::EventId::try_new(1, 2).ok(),
        ) {
            let left_id = join_store.intern(left_ctx).ok();
            let right_id = join_store.intern(right_ctx).ok();
            assert!(left_id.is_some() && right_id.is_some());
            if let (Some(left_id), Some(right_id)) = (left_id, right_id) {
                let exit_tokens = [
                    symbiote_kernel::KernelToken::new(e1, left_id, GuardTag::const_new::<1>()),
                    symbiote_kernel::KernelToken::new(e2, right_id, GuardTag::const_new::<1>()),
                ];
                assert!(matches!(
                    super::super::derive_final_context(&join_store, &exit_tokens),
                    Err(AppError::Runtime(symbiote_runtime::RuntimeError::Context(
                        symbiote_context::ContextError::ByteLimitExceeded
                    )))
                ));
            }
        }
    }
}

mod write_soft_limit_warnings {
    #[test]
    fn formats_soft_limit_crossings_and_stays_silent_when_empty() {
        let mut empty_buf = Vec::new();
        symbiote_babl_runner::write_soft_limit_warnings(&[], &mut empty_buf);
        assert_eq!(empty_buf, Vec::<u8>::new());

        let crossing = symbiote_runtime::SoftLimitCrossing::check(
            symbiote_runtime::BoundedResourceKind::TransitionOutputs,
            33,
        );
        assert!(crossing.is_some());
        if let Some(crossing) = crossing {
            let mut buf = Vec::new();
            symbiote_babl_runner::write_soft_limit_warnings(&[crossing], &mut buf);
            let rendered = String::from_utf8_lossy(&buf);
            assert!(rendered.contains("symbiote: warning:"));
            assert!(rendered.contains("transition_outputs"));
        }
    }

    #[test]
    fn logs_refusal_soft_limit_only_when_above_expected_worst_case() {
        let mut quiet = Vec::new();
        super::super::log_refusal_soft_limit(16, &mut quiet);
        assert_eq!(quiet, Vec::<u8>::new());

        let mut warned = Vec::new();
        super::super::log_refusal_soft_limit(17, &mut warned);
        let rendered = String::from_utf8_lossy(&warned);
        assert!(rendered.contains("symbiote: warning:"));
        assert!(rendered.contains("stored_refusals_of_job"));
    }

    #[test]
    fn execute_session_with_worker_fails_closed_when_worker_is_already_bound() {
        use symbiote_adapter_cli::{CliExecutionMode, CliProviderKind, CliWorkerPort};
        use symbiote_runtime::{SessionBinding, SessionOriginDigest, WorkerPort as _};

        use super::{FakeProcessRunner, build_cli_provider_config, starter_catalog_ids};
        use crate::cli::{CliEnvPassthrough, GoalText, MaxTicks, ProviderChoice};

        let checked = (|| -> Option<()> {
            let mut worker = CliWorkerPort::new(
                build_cli_provider_config(
                    CliProviderKind::Agy,
                    None,
                    CliExecutionMode::ReadOnly,
                    &CliEnvPassthrough::empty(),
                ),
                FakeProcessRunner::new(),
                starter_catalog_ids(),
            );
            let foreign = SessionBinding::new(
                symbiote_kernel::SessionId::const_new::<99>(),
                SessionOriginDigest::from_bytes(b"foreign-session"),
            );
            worker.bind_session(foreign).ok()?;
            let goal = GoalText::try_new("hello".to_owned()).ok()?;
            let max_ticks = MaxTicks::const_new::<16>();
            let err = super::super::execute_session_with_worker(
                ProviderChoice::Agy,
                &goal,
                max_ticks,
                worker,
            )
            .err()?;
            assert!(matches!(
                err,
                crate::AppError::Runtime(
                    symbiote_runtime::RuntimeError::WorkerSessionMismatch { .. }
                )
            ));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }
}
