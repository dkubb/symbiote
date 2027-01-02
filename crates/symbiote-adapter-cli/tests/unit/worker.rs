#![expect(
    clippy::disallowed_methods,
    reason = "tests exercise real OS clocks, threads, or subprocess fixtures"
)]

use core::str::FromStr;
use std::collections::VecDeque;
use std::sync::{Arc, Barrier, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use symbiote_atlas::{PatternId, sequence};
use symbiote_context::{Context, EffectiveInput};
use symbiote_kernel::{CapabilityId, FailureKind, JobId, ROOT_SCOPE_ID, ScopeInstanceId};
use symbiote_petri::{GuardTag, TransitionId};
use symbiote_runtime::{
    CancelSignal, ClockPort, DispatchedJob, EventId, ExpansionProposal, ManualClock,
    MonotonicInstant, WorkerError, WorkerJobOwnership, WorkerPort, WorkerReport,
};

use super::{
    CliFailureClass, CliFailureDiagnostic, CliFailureSummary, CliWorkerPort,
    ConcurrentCliWorkerPort, MAX_FAILURE_SUMMARY_BYTES, MAX_STOPPING_KILL_ATTEMPTS,
};
use crate::provider::{CliProviderConfig, CliProviderKind};
use crate::routing::{
    CapabilityTaskRouter, CliTaskRoute, SyntheticOutcome, TaskRoute, TaskRouteKey,
    UnroutedJobPolicy,
};
use crate::runner::{
    CliTimeoutSecs, CommandSpec, ExitCode, FakeProcessRunner, ProcessError, ProcessExit,
    ProcessOutput, ProcessRunner, ProcessSpawner, SpawnedProcess, WorkingDir,
};
use symbiote_provider_contract::PromptText;

mod cli_failure_class {
    use verin::ClosedSet;

    use super::*;

    #[test]
    fn round_trips_closed_set_failure_kind_and_default_summaries() {
        assert_eq!(CliFailureClass::members().len(), 13);
        for (idx, &class) in CliFailureClass::members().iter().enumerate() {
            assert_eq!(class.index(), idx);
            assert_eq!(*class.refined_index().as_inner(), idx);
            assert_eq!(CliFailureClass::verus_from_index(idx), Some(class));
            assert_eq!(CliFailureClass::verus_parse_bytes(class.as_str().as_bytes()), Some(class));
            assert_eq!(CliFailureClass::parse(class.as_str()), Ok(class));
            assert_eq!(CliFailureClass::from_str(class.as_str()), Ok(class));
            assert_eq!(class.to_string(), class.as_str());
            assert_ne!(class.default_summary(), "");
            assert!(!class.default_summary().contains('\n'));
        }
        assert_eq!(CliFailureClass::SpawnFailed.failure_kind(), FailureKind::CapabilityError);
        assert_eq!(CliFailureClass::PollFailed.failure_kind(), FailureKind::CapabilityError);
        assert_eq!(CliFailureClass::ProcessExit.failure_kind(), FailureKind::CapabilityError);
        assert_eq!(CliFailureClass::ProviderError.failure_kind(), FailureKind::CapabilityError);
        assert_eq!(CliFailureClass::UnroutedJob.failure_kind(), FailureKind::ValidationRejected);
        assert_eq!(CliFailureClass::PromptTooLarge.failure_kind(), FailureKind::ValidationRejected);
        assert_eq!(CliFailureClass::EmptyOutput.failure_kind(), FailureKind::ValidationRejected);
        assert_eq!(
            CliFailureClass::MalformedOutput.failure_kind(),
            FailureKind::ValidationRejected
        );
        assert_eq!(
            CliFailureClass::MissingAssistantText.failure_kind(),
            FailureKind::ValidationRejected
        );
        assert_eq!(
            CliFailureClass::ValidationRejected.failure_kind(),
            FailureKind::ValidationRejected
        );
        assert_eq!(CliFailureClass::Cancelled.failure_kind(), FailureKind::Cancelled);
        assert_eq!(CliFailureClass::TimedOut.failure_kind(), FailureKind::TimedOut);
        assert_eq!(CliFailureClass::LivenessTimedOut.failure_kind(), FailureKind::TimedOut);
        assert_eq!(CliFailureClass::verus_from_index(13), None);
        assert!(CliFailureClass::parse("unknown").is_err());
        assert!(serde_json::from_str::<CliFailureClass>("123").is_err());
    }
}

mod cli_failure_diagnostic {
    use super::*;

    #[test]
    fn exposes_accessors_and_falls_back_to_default_summary() {
        let empty_diag = CliFailureDiagnostic::try_new(CliFailureClass::EmptyOutput, None, None);
        assert!(empty_diag.is_ok());
        if let Ok(empty_diag) = empty_diag {
            assert_eq!(empty_diag.class(), CliFailureClass::EmptyOutput);
            assert_eq!(empty_diag.reason(), FailureKind::ValidationRejected);
            assert_eq!(empty_diag.exit(), None);
            assert_eq!(empty_diag.failed_exit(), None);
            assert_eq!(empty_diag.detail(), None);
            assert_eq!(empty_diag.summary(), CliFailureClass::EmptyOutput.default_summary());
        }

        // Contradictory (class, exit) states must be rejected by try_new.
        assert_eq!(
            CliFailureDiagnostic::try_new(CliFailureClass::ProcessExit, None, None),
            Err(super::super::CliFailureDiagnosticError::MissingFailedProcessExit)
        );
        assert_eq!(
            CliFailureDiagnostic::try_new(
                CliFailureClass::ProcessExit,
                Some(ProcessExit::SUCCESS),
                None,
            ),
            Err(super::super::CliFailureDiagnosticError::SuccessfulProcessExit)
        );
    }

    #[test]
    fn rejects_contradictory_class_exit_combinations_and_displays_errors() {
        for class in CliFailureClass::members() {
            if *class == CliFailureClass::ProcessExit {
                continue;
            }
            for exit in [
                ProcessExit::SUCCESS,
                ProcessExit::Exited(ExitCode::const_new::<1>()),
                ProcessExit::Signaled,
            ] {
                assert_eq!(
                    CliFailureDiagnostic::try_new(*class, Some(exit), None),
                    Err(super::super::CliFailureDiagnosticError::UnexpectedProcessExit(*class))
                );
            }
            assert!(CliFailureDiagnostic::try_new(*class, None, None).is_ok());
        }
        for err in [
            super::super::CliFailureDiagnosticError::MissingFailedProcessExit,
            super::super::CliFailureDiagnosticError::SuccessfulProcessExit,
            super::super::CliFailureDiagnosticError::UnexpectedProcessExit(
                CliFailureClass::Cancelled,
            ),
        ] {
            assert_ne!(err.to_string(), "");
            let dyn_err: &dyn core::error::Error = &err;
            assert_eq!(dyn_err.to_string(), err.to_string());
        }
    }

    #[test]
    fn validates_summary_lines_and_process_exit_accessors() {
        let detail = CliFailureSummary::try_new("  exit code 2: unknown flag  ".to_owned());
        assert_eq!(detail.as_ref().map(CliFailureSummary::as_str), Ok("exit code 2: unknown flag"));
        assert!(CliFailureSummary::try_new(String::new()).is_err());
        assert!(CliFailureSummary::try_new("x".repeat(MAX_FAILURE_SUMMARY_BYTES + 1)).is_err());
        for bad in [
            "line1\nline2",
            "line1\rline2",
            "line1\r\nline2",
            "tab\tinside",
            "nel\u{0085}line",
            "lsep\u{2028}line",
            "psep\u{2029}line",
            "nul\0inside",
        ] {
            let err = CliFailureSummary::try_new(bad.to_owned());
            assert!(err.as_ref().is_err_and(|e| !e.to_string().is_empty()));
            if let Err(e) = err {
                let dyn_err: &dyn core::error::Error = &e;
                assert_eq!(dyn_err.to_string(), e.to_string());
            }
        }
        assert_eq!(
            CliFailureSummary::try_new("invalid token ‘foo’".to_owned())
                .as_ref()
                .map(CliFailureSummary::as_str),
            Ok("invalid token ‘foo’")
        );
        let single_err = super::super::SingleLineSummaryError;
        let dyn_single_err: &dyn core::error::Error = &single_err;
        assert_eq!(dyn_single_err.to_string(), single_err.to_string());
        if let Ok(summary) = detail {
            let diag = CliFailureDiagnostic::try_new(
                CliFailureClass::ProcessExit,
                Some(ProcessExit::Exited(ExitCode::const_new::<2>())),
                Some(summary.clone()),
            );
            assert!(diag.is_ok());
            if let Ok(diag) = diag {
                assert_eq!(diag.class(), CliFailureClass::ProcessExit);
                assert_eq!(diag.reason(), FailureKind::CapabilityError);
                assert_eq!(diag.exit(), Some(ProcessExit::Exited(ExitCode::const_new::<2>())));
                assert_eq!(
                    diag.failed_exit(),
                    Some(crate::runner::FailedProcessExit::Exited(
                        crate::runner::NonZeroExitCode::const_new::<2>()
                    ))
                );
                assert_eq!(diag.detail(), Some(&summary));
                assert_eq!(diag.summary(), "exit code 2: unknown flag");
            }
            let sig_diag = CliFailureDiagnostic::process_exit(
                crate::runner::FailedProcessExit::Signaled,
                None,
            );
            assert_eq!(sig_diag.class(), CliFailureClass::ProcessExit);
            assert_eq!(sig_diag.exit(), Some(ProcessExit::Signaled));
            assert_eq!(sig_diag.failed_exit(), Some(crate::runner::FailedProcessExit::Signaled));
        }
    }
}

mod cli_failure_summary {
    use super::*;

    mod try_new {
        use super::*;

        #[test]
        fn trims_ascii_whitespace_and_rejects_empty_or_multiline_inputs() {
            let parsed = CliFailureSummary::try_new("  ok summary  ".to_owned());
            assert_eq!(parsed.as_ref().map(CliFailureSummary::as_str), Ok("ok summary"));
            assert!(CliFailureSummary::try_new(String::new()).is_err());
            assert!(CliFailureSummary::try_new("bad\nline".to_owned()).is_err());
            assert!(CliFailureSummary::try_new("bad\rline".to_owned()).is_err());
        }
    }

    mod as_str {
        use super::*;

        #[test]
        fn returns_validated_summary_slice() {
            let summary = CliFailureSummary::try_new("  ok summary  ".to_owned());
            assert_eq!(summary.as_ref().map(CliFailureSummary::as_str), Ok("ok summary"));
        }
    }

    mod as_inner {
        use super::*;

        #[test]
        fn borrows_underlying_validated_string() {
            let summary = CliFailureSummary::try_new("  ok summary  ".to_owned());
            assert_eq!(summary.as_ref().map(|item| item.as_inner().as_str()), Ok("ok summary"));
        }
    }

    mod into_inner {
        use super::*;

        #[test]
        fn returns_owned_validated_string() {
            let summary = CliFailureSummary::try_new("  ok summary  ".to_owned());
            assert_eq!(summary.map(CliFailureSummary::into_inner), Ok("ok summary".to_owned()));
        }
    }

    mod as_ref {
        use super::*;

        mod str {
            use super::*;

            #[test]
            fn returns_validated_str_reference() {
                let summary = CliFailureSummary::try_new("  ok summary  ".to_owned());
                assert_eq!(summary.as_ref().map(AsRef::as_ref), Ok("ok summary"));
            }
        }
    }

    mod core {
        use super::*;

        mod str {
            use super::*;

            mod from_str {
                use super::*;

                #[test]
                fn parses_trimmed_single_line_and_rejects_invalid_strings() {
                    let parsed = "  ok summary  ".parse::<CliFailureSummary>();
                    assert_eq!(parsed.as_ref().map(CliFailureSummary::as_str), Ok("ok summary"));
                    assert!(CliFailureSummary::from_str("").is_err());
                    assert!(CliFailureSummary::from_str("bad\nline").is_err());
                }
            }
        }

        mod fmt {
            use super::*;

            mod display {
                use super::*;

                mod fmt {
                    use super::*;

                    #[test]
                    fn formats_validated_summary_text() {
                        let summary = CliFailureSummary::try_new("  ok summary  ".to_owned());
                        assert_eq!(
                            summary.as_ref().map(ToString::to_string),
                            Ok("ok summary".to_owned())
                        );
                    }
                }
            }
        }
    }

    mod try_from {
        use super::*;

        mod str {
            use super::*;

            #[test]
            fn converts_str_inputs_with_validation() {
                let from_ref = CliFailureSummary::try_from("  from str  ");
                assert_eq!(from_ref.as_ref().map(CliFailureSummary::as_str), Ok("from str"));
                assert!(CliFailureSummary::try_from("").is_err());
            }
        }

        mod string {
            use super::*;

            #[test]
            fn converts_string_inputs_with_validation() {
                let from_owned = CliFailureSummary::try_from("  from string  ".to_owned());
                assert_eq!(from_owned.as_ref().map(CliFailureSummary::as_str), Ok("from string"));
                assert!(CliFailureSummary::try_from("bad\rline".to_owned()).is_err());

                if let Err(err) = CliFailureSummary::try_new(String::new()) {
                    assert!(err.to_string().contains("is outside 1..="));
                }
                assert!(
                    serde_json::from_str::<crate::worker::BoundedSummaryText>("\"ok\"").is_ok()
                );
                assert!(serde_json::from_str::<crate::worker::BoundedSummaryText>("123").is_err());
                assert_eq!(crate::worker::sanitize_single_line("\x01a\tb c", 16), "a b c");
                assert_eq!(crate::worker::sanitize_single_line("abcdef", 3), "abc");
            }
        }
    }
}

fn test_job_id(raw: u64) -> JobId {
    let res = JobId::try_from_u64(raw);
    assert!(res.is_some(), "invalid test JobId({raw})");
    res.unwrap_or(JobId::const_new::<1>())
}

fn with_cancel_event(f: impl FnOnce(EventId)) {
    let checked = EventId::try_new(1, 1).ok().map(f);
    assert_eq!(checked, Some(()));
}

fn make_job(job_id: JobId, capability: CapabilityId, items: Vec<&str>) -> DispatchedJob<String> {
    let ctx_res = Context::try_new(items.into_iter().map(ToOwned::to_owned).collect());
    assert!(ctx_res.is_ok(), "invalid test Context items: {ctx_res:?}");
    let ctx = match ctx_res {
        Ok(val) => val,
        Err(_) => Context::empty(),
    };
    DispatchedJob {
        job_id,
        scope: ROOT_SCOPE_ID,
        transition: TransitionId::const_new::<1>(),
        input: EffectiveInput::new(capability, ctx),
        deadline_epoch_ms: None,
    }
}

mod cli_worker_port {
    use super::*;

    #[test]
    fn exposes_accessors_and_updates_catalog_ids() {
        let mut port =
            CliWorkerPort::new(CliProviderConfig::agy(), FakeProcessRunner::new(), Vec::new());
        assert_eq!(port.config().provider, CliProviderKind::Agy);
        assert_eq!(port.runner().remaining(), 0);
        port.runner_mut().push_stdout("ok");
        assert_eq!(port.runner().remaining(), 1);
        assert_eq!(port.catalog_ids(), &[]);
        assert_eq!(port.pending_count(), 0);

        if let Ok(pid) = PatternId::try_new("core/expand".to_owned()) {
            port.set_catalog_ids(vec![pid.clone()]);
            assert_eq!(port.catalog_ids(), &[pid]);
        }
    }

    mod worker_port {
        use super::*;

        #[test]
        fn executes_agy_and_codex_success_with_inline_expansion() {
            let wf = sequence(vec![CapabilityId::const_new::<9>()]);
            let checked = wf.ok().and_then(|workflow| {
                let wf_json = serde_json::to_value(&workflow).ok()?;
                let payload = serde_json::json!({
                    "outcome": 1,
                    "context_delta": ["step-done"],
                    "expansion": { "InlineWorkflow": wf_json }
                });
                let agy_receipt = serde_json::json!({
                    "status": "SUCCESS",
                    "conversation_id": "conv-1",
                    "structured_output": payload
                });

                let mut runner = FakeProcessRunner::new();
                runner.push_stdout(agy_receipt.to_string());
                let mut port = CliWorkerPort::new(CliProviderConfig::agy(), runner, Vec::new());

                let job =
                    make_job(JobId::const_new::<1>(), CapabilityId::const_new::<2>(), vec!["seed"]);
                assert_eq!(port.dispatch(job), Ok(()));
                assert_eq!(port.pending_count(), 1);
                assert_eq!(
                    port.poll_report(),
                    Some(WorkerReport::Started { job: JobId::const_new::<1>() })
                );
                assert_eq!(
                    port.poll_report(),
                    Some(WorkerReport::Succeeded {
                        job: JobId::const_new::<1>(),
                        outcome: GuardTag::const_new::<1>(),
                        context_delta: vec!["step-done".to_owned()],
                        expansion: Some(ExpansionProposal::Inline(workflow)),
                    })
                );
                assert_eq!(port.poll_report(), None);
                assert_eq!(port.runner().recorded().len(), 1);
                Some(())
            });
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn parses_fenced_json_inside_agy_receipt_response_end_to_end() {
            let agy_receipt = serde_json::json!({
                "status": "SUCCESS",
                "conversation_id": "conv-fenced",
                "response": "Completed edits.\n```json\n{\"outcome\":1,\"context_delta\":[\"edited-ok\"]}\n```"
            });
            let mut runner = FakeProcessRunner::new();
            runner.push_stdout(agy_receipt.to_string());
            let mut port = CliWorkerPort::new(
                CliProviderConfig::agy()
                    .with_execution_mode(crate::provider::CliExecutionMode::WorkspaceWrite),
                runner,
                Vec::new(),
            );

            let job = make_job(JobId::const_new::<7>(), CapabilityId::const_new::<2>(), vec![]);
            assert_eq!(port.dispatch(job), Ok(()));
            assert_eq!(
                port.poll_report(),
                Some(WorkerReport::Started { job: JobId::const_new::<7>() })
            );
            assert_eq!(
                port.poll_report(),
                Some(WorkerReport::Succeeded {
                    job: JobId::const_new::<7>(),
                    outcome: GuardTag::const_new::<1>(),
                    context_delta: vec!["edited-ok".to_owned()],
                    expansion: None,
                })
            );
            assert_eq!(port.runner().recorded().len(), 1);
            assert_eq!(
                &port.runner().recorded()[0].args.as_slice()[..5],
                &["--sandbox", "--output-format", "json", "--mode", "auto"]
            );
        }

        #[test]
        fn maps_spawn_nonzero_provider_error_and_validation_failures_accurately() {
            let mut runner = FakeProcessRunner::new();
            // Job 1: spawn failure -> CapabilityError.
            runner.push_error(ProcessError::SpawnFailed {
                program: "codex".to_owned(),
                detail: "missing".to_owned(),
            });
            // Job 2: non-zero exit -> CapabilityError.
            runner.push_output(ProcessOutput::new(
                ProcessExit::Exited(ExitCode::const_new::<1>()),
                String::new(),
                "failed".to_owned(),
            ));
            // Job 3: provider-reported error in JSONL -> CapabilityError.
            runner.push_stdout(r#"{"type":"error","message":"quota exceeded"}"#);
            // Job 4: empty stdout -> ValidationRejected.
            runner.push_stdout("   ");
            // Job 5: malformed ProviderResponseDto JSON -> ValidationRejected.
            runner.push_stdout(
                r#"{"type":"item.completed","item":{"type":"agent_message","text":"{\"outcome\":0,\"context_delta\":[]}"}}"#,
            );

            let mut port = CliWorkerPort::new(CliProviderConfig::codex(), runner, Vec::new());
            let expected = [
                (JobId::const_new::<1>(), FailureKind::CapabilityError),
                (JobId::const_new::<2>(), FailureKind::CapabilityError),
                (JobId::const_new::<3>(), FailureKind::CapabilityError),
                (JobId::const_new::<4>(), FailureKind::ValidationRejected),
                (JobId::const_new::<5>(), FailureKind::ValidationRejected),
            ];

            for (job_id, reason) in expected {
                assert_eq!(
                    port.dispatch(make_job(job_id, CapabilityId::const_new::<1>(), vec![])),
                    Ok(())
                );
                assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: job_id }));
                assert_eq!(port.poll_report(), Some(WorkerReport::Failed { job: job_id, reason }));
            }
            assert_eq!(port.poll_report(), None);
            assert_eq!(port.runner().recorded().len(), 5);
            assert_eq!(
                port.failure_diagnostic(JobId::const_new::<1>()).map(CliFailureDiagnostic::class),
                Some(CliFailureClass::SpawnFailed)
            );
            assert_eq!(
                port.failure_diagnostic(JobId::const_new::<2>()).map(CliFailureDiagnostic::class),
                Some(CliFailureClass::ProcessExit)
            );
            assert_eq!(
                port.failure_diagnostic(JobId::const_new::<2>())
                    .and_then(CliFailureDiagnostic::exit),
                Some(ProcessExit::Exited(ExitCode::const_new::<1>()))
            );
            assert!(port.failure_diagnostic(JobId::const_new::<2>()).is_some_and(|d| {
                d.summary() == "exit code 1" && !d.summary().contains("failed")
            }));
            assert_eq!(
                port.failure_diagnostic(JobId::const_new::<3>()).map(CliFailureDiagnostic::class),
                Some(CliFailureClass::ProviderError)
            );
            assert!(port.failure_diagnostic(JobId::const_new::<3>()).is_some_and(|d| {
                d.summary() == CliFailureClass::ProviderError.default_summary()
                    && !d.summary().contains("quota exceeded")
            }));
            assert_eq!(
                port.failure_diagnostic(JobId::const_new::<4>()).map(CliFailureDiagnostic::class),
                Some(CliFailureClass::EmptyOutput)
            );
            assert_eq!(
                port.failure_diagnostic(JobId::const_new::<5>()).map(CliFailureDiagnostic::class),
                Some(CliFailureClass::ValidationRejected)
            );
        }

        #[test]
        fn records_detailed_diagnostics_for_exit_gateway_prompt_limit_and_eviction() {
            let mut runner = FakeProcessRunner::new();
            // Job 1: signaled exit with empty stderr falls back to stdout excerpt.
            runner.push_output(ProcessOutput::new(
                ProcessExit::Signaled,
                "  killed\nby\tsignal  ".to_owned(),
                "   ".to_owned(),
            ));
            // Job 2: non-zero exit with empty stdout and stderr uses exit display.
            runner.push_output(ProcessOutput::new(
                ProcessExit::Exited(ExitCode::const_new::<42>()),
                String::new(),
                String::new(),
            ));
            // Job 3: malformed JSON receipt.
            runner.push_stdout("{not-json");
            // Job 4: missing assistant text.
            runner.push_stdout(r#"{"status":"SUCCESS","response":"   "}"#);
            // Job 5: rejected payload containing sensitive text reports structured error without echoing raw payload.
            let secret_marker = "TOKEN=super-secret-payload-value";
            let long_prose = format!("line1\n{secret_marker}\t{}", "z".repeat(400));
            runner.push_stdout(
                serde_json::json!({ "status": "SUCCESS", "response": long_prose }).to_string(),
            );

            let mut port = CliWorkerPort::new(CliProviderConfig::agy(), runner, Vec::new());
            let cases = [
                (JobId::const_new::<1>(), CliFailureClass::ProcessExit),
                (JobId::const_new::<2>(), CliFailureClass::ProcessExit),
                (JobId::const_new::<3>(), CliFailureClass::MalformedOutput),
                (JobId::const_new::<4>(), CliFailureClass::MissingAssistantText),
                (JobId::const_new::<5>(), CliFailureClass::ValidationRejected),
            ];
            for (job_id, expected_class) in cases {
                assert_eq!(
                    port.dispatch(make_job(job_id, CapabilityId::const_new::<1>(), vec![])),
                    Ok(())
                );
                drop(port.poll_report());
                let rep = port.poll_report();
                assert!(matches!(rep, Some(WorkerReport::Failed { job, .. }) if job == job_id));
                let diag = port.failure_diagnostic(job_id);
                assert_eq!(diag.map(CliFailureDiagnostic::class), Some(expected_class));
                assert!(diag.is_some_and(|d| !d.summary().contains('\n')));
            }
            assert!(port.failure_diagnostic(JobId::const_new::<5>()).is_some_and(|d| {
                d.summary().contains("json syntax error at line 1 column 1")
                    && !d.summary().contains(secret_marker)
                    && !d.summary().contains("TOKEN=")
            }));
            assert!(port.failure_diagnostic(JobId::const_new::<1>()).is_some_and(|d| {
                d.summary() == "terminated by signal" && !d.summary().contains("killed by signal")
            }));
            assert!(
                port.failure_diagnostic(JobId::const_new::<2>())
                    .is_some_and(|d| d.summary() == "exit code 42")
            );

            // Job 6: oversized context triggers PromptTooLarge without invoking runner.
            let huge = "x".repeat(symbiote_provider_contract::MAX_PROMPT_BYTES + 16);
            let huge_job = make_job(
                JobId::const_new::<6>(),
                CapabilityId::const_new::<1>(),
                vec![huge.as_str()],
            );
            assert_eq!(port.dispatch(huge_job), Ok(()));
            drop(port.poll_report());
            assert_eq!(
                port.poll_report(),
                Some(WorkerReport::Failed {
                    job: JobId::const_new::<6>(),
                    reason: FailureKind::ValidationRejected,
                })
            );
            assert_eq!(
                port.failure_diagnostic(JobId::const_new::<6>()).map(CliFailureDiagnostic::class),
                Some(CliFailureClass::PromptTooLarge)
            );

            // Bounded retention evicts oldest diagnostic past 256 failed jobs.
            for raw in 10u64..=270 {
                if let Some(job_id) = JobId::try_from_u64(raw) {
                    let job = make_job(job_id, CapabilityId::const_new::<1>(), vec![huge.as_str()]);
                    assert_eq!(port.dispatch(job), Ok(()));
                    drop(port.poll_report());
                    drop(port.poll_report());
                }
            }
            assert_eq!(port.failure_diagnostic(JobId::const_new::<1>()), None);
            assert_eq!(
                port.failure_diagnostic(JobId::const_new::<270>()).map(CliFailureDiagnostic::class),
                Some(CliFailureClass::PromptTooLarge)
            );
        }

        #[test]
        fn validation_diagnostics_redact_raw_json_values_and_pattern_ids() {
            let secret = "TOKEN=super-secret-payload-value";
            let mut runner = FakeProcessRunner::new();
            runner.push_stdout(
                serde_json::json!({
                    "status": "SUCCESS",
                    "response": format!(r#"{{"outcome":"{secret}","context_delta":[]}}"#)
                })
                .to_string(),
            );
            runner.push_stdout(
                serde_json::json!({
                    "status": "SUCCESS",
                    "response": format!(
                        r#"{{"outcome":1,"context_delta":[],"expansion":{{"PatternRef":{{"id":"{secret}"}}}}}}"#
                    )
                })
                .to_string(),
            );
            let mut port = CliWorkerPort::new(CliProviderConfig::agy(), runner, Vec::new());
            for (job_id, expected_fragment) in [
                (JobId::const_new::<1>(), "json data error at line 1 column"),
                (JobId::const_new::<2>(), "invalid pattern identifier"),
            ] {
                assert_eq!(
                    port.dispatch(make_job(job_id, CapabilityId::const_new::<1>(), vec![])),
                    Ok(())
                );
                drop(port.poll_report());
                assert_eq!(
                    port.poll_report(),
                    Some(WorkerReport::Failed {
                        job: job_id,
                        reason: FailureKind::ValidationRejected,
                    })
                );
                let diag = port.failure_diagnostic(job_id);
                assert_eq!(
                    diag.map(CliFailureDiagnostic::class),
                    Some(CliFailureClass::ValidationRejected)
                );
                assert!(diag.is_some_and(|d| {
                    d.summary().contains(expected_fragment)
                        && !d.summary().contains(secret)
                        && !d.summary().contains("TOKEN=")
                }));
            }
        }

        #[test]
        fn fail_closed_unrouted_policy_rejects_unmatched_jobs_without_spawning() {
            let router =
                CapabilityTaskRouter::new().with_unrouted_policy(UnroutedJobPolicy::FailClosed);

            let mut sync_port =
                CliWorkerPort::new(CliProviderConfig::agy(), FakeProcessRunner::new(), Vec::new())
                    .with_task_router(router.clone());
            let job = make_job(JobId::const_new::<41>(), CapabilityId::const_new::<7>(), vec![]);
            assert_eq!(sync_port.dispatch(job.clone()), Ok(()));
            assert_eq!(
                sync_port.poll_report(),
                Some(WorkerReport::Started { job: JobId::const_new::<41>() })
            );
            assert_eq!(
                sync_port.poll_report(),
                Some(WorkerReport::Failed {
                    job: JobId::const_new::<41>(),
                    reason: FailureKind::ValidationRejected,
                })
            );
            assert_eq!(sync_port.runner().recorded(), []);
            assert_eq!(
                sync_port
                    .failure_diagnostic(JobId::const_new::<41>())
                    .map(CliFailureDiagnostic::class),
                Some(CliFailureClass::UnroutedJob)
            );

            let mut conc_port = ConcurrentCliWorkerPort::from_runner(
                CliProviderConfig::agy(),
                FakeProcessRunner::new(),
                Vec::new(),
            )
            .with_task_router(router);
            assert_eq!(conc_port.dispatch(job), Ok(()));
            assert_eq!(
                conc_port.poll_report(),
                Some(WorkerReport::Failed {
                    job: JobId::const_new::<41>(),
                    reason: FailureKind::ValidationRejected,
                })
            );
            assert_eq!(
                conc_port
                    .failure_diagnostic(JobId::const_new::<41>())
                    .map(CliFailureDiagnostic::class),
                Some(CliFailureClass::UnroutedJob)
            );
        }

        #[test]
        fn evicts_failure_diagnostics_in_fifo_order_not_lowest_job_id() {
            let huge = "x".repeat(symbiote_provider_contract::MAX_PROMPT_BYTES + 16);
            let mut sync_port =
                CliWorkerPort::new(CliProviderConfig::agy(), FakeProcessRunner::new(), vec![]);
            let mut conc_port = ConcurrentCliWorkerPort::from_runner(
                CliProviderConfig::agy(),
                FakeProcessRunner::new(),
                vec![],
            );

            // Record 2..=256 (255 entries), then 1 (256th), then 257 (257th -> evicts 2).
            let sequence: Vec<u64> = (2u64..=256).chain([1u64, 257u64]).collect();
            for raw in sequence {
                if let Some(job_id) = JobId::try_from_u64(raw) {
                    let job = make_job(job_id, CapabilityId::const_new::<1>(), vec![huge.as_str()]);
                    assert_eq!(sync_port.dispatch(job.clone()), Ok(()));
                    drop(sync_port.poll_report());
                    drop(sync_port.poll_report());

                    assert_eq!(conc_port.dispatch(job), Ok(()));
                    drop(conc_port.poll_report());
                    drop(conc_port.poll_report());
                }
            }

            // Oldest recorded JobId (2) must be evicted while later-recorded JobId (1) survives.
            assert_eq!(sync_port.failure_diagnostic(JobId::const_new::<2>()), None);
            assert_eq!(
                sync_port
                    .failure_diagnostic(JobId::const_new::<1>())
                    .map(CliFailureDiagnostic::class),
                Some(CliFailureClass::PromptTooLarge)
            );
            assert_eq!(
                sync_port
                    .failure_diagnostic(JobId::const_new::<3>())
                    .map(CliFailureDiagnostic::class),
                Some(CliFailureClass::PromptTooLarge)
            );
            assert_eq!(
                sync_port
                    .failure_diagnostic(JobId::const_new::<257>())
                    .map(CliFailureDiagnostic::class),
                Some(CliFailureClass::PromptTooLarge)
            );

            assert_eq!(conc_port.failure_diagnostic(JobId::const_new::<2>()), None);
            assert_eq!(
                conc_port
                    .failure_diagnostic(JobId::const_new::<1>())
                    .map(CliFailureDiagnostic::class),
                Some(CliFailureClass::PromptTooLarge)
            );
            assert_eq!(
                conc_port
                    .failure_diagnostic(JobId::const_new::<3>())
                    .map(CliFailureDiagnostic::class),
                Some(CliFailureClass::PromptTooLarge)
            );
            assert_eq!(
                conc_port
                    .failure_diagnostic(JobId::const_new::<257>())
                    .map(CliFailureDiagnostic::class),
                Some(CliFailureClass::PromptTooLarge)
            );

            // Re-recording JobId 3 refreshes its recency so 4 becomes oldest next.
            let refresh_job = make_job(
                JobId::const_new::<3>(),
                CapabilityId::const_new::<1>(),
                vec![huge.as_str()],
            );
            assert_eq!(sync_port.dispatch(refresh_job), Ok(()));
            drop(sync_port.poll_report());
            drop(sync_port.poll_report());

            let next_job = make_job(
                JobId::const_new::<258>(),
                CapabilityId::const_new::<1>(),
                vec![huge.as_str()],
            );
            assert_eq!(sync_port.dispatch(next_job), Ok(()));
            drop(sync_port.poll_report());
            drop(sync_port.poll_report());

            assert_eq!(sync_port.failure_diagnostic(JobId::const_new::<4>()), None);
            assert_eq!(
                sync_port
                    .failure_diagnostic(JobId::const_new::<3>())
                    .map(CliFailureDiagnostic::class),
                Some(CliFailureClass::PromptTooLarge)
            );
        }

        #[test]
        fn pre_execution_cancel_emits_cancel_acknowledged_and_failed_without_spawning() {
            with_cancel_event(|cancel_event| {
                let mut runner = FakeProcessRunner::new();
                runner.push_stdout(
                    r#"{"status":"SUCCESS","response":"{\"outcome\":1,\"context_delta\":[]}"}"#,
                );
                let mut port = CliWorkerPort::new(CliProviderConfig::agy(), runner, Vec::new());

                let job_id = JobId::const_new::<11>();
                assert_eq!(
                    port.dispatch(make_job(job_id, CapabilityId::const_new::<1>(), vec![])),
                    Ok(())
                );
                port.send_cancel(job_id, CancelSignal::Requested(cancel_event));

                assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: job_id }));
                assert_eq!(
                    port.poll_report(),
                    Some(WorkerReport::CancelAcknowledged { job: job_id, cancel_event })
                );
                assert_eq!(
                    port.poll_report(),
                    Some(WorkerReport::Failed { job: job_id, reason: FailureKind::Cancelled })
                );
                assert_eq!(port.poll_report(), None);
                assert_eq!(port.runner().recorded(), []);
                assert_eq!(port.runner().remaining(), 1);
            });
        }

        #[test]
        fn applies_per_capability_cli_routes_and_synthetic_outcomes() {
            let setup = PromptText::from_str("Work in task worktree A.")
                .ok()
                .zip(WorkingDir::from_str("/workspace/wt-task-a").ok())
                .zip(Context::try_new(vec!["joined-ok".to_owned()]).ok());

            let checked = setup.map(|((instr, dir), delta)| {
                let mut router = CapabilityTaskRouter::new();
                assert_eq!(
                    router.insert(
                        TaskRouteKey::root(
                            TransitionId::const_new::<1>(),
                            CapabilityId::const_new::<10>(),
                        ),
                        TaskRoute::Cli(
                            CliTaskRoute::with_instructions(instr)
                                .with_working_dir_override(dir.clone()),
                        ),
                    ),
                    Ok(None)
                );
                assert_eq!(
                    router.insert(
                        TaskRouteKey::root(
                            TransitionId::const_new::<1>(),
                            CapabilityId::const_new::<20>(),
                        ),
                        TaskRoute::Synthetic(SyntheticOutcome::new(
                            GuardTag::const_new::<3>(),
                            delta,
                        )),
                    ),
                    Ok(None)
                );

                let mut runner = FakeProcessRunner::new();
                runner.push_stdout(
                    r#"{"type":"item.completed","item":{"type":"agent_message","text":"{\"outcome\":1,\"context_delta\":[\"cli-done\"]}"}}"#,
                );
                let mut port = CliWorkerPort::new(CliProviderConfig::codex(), runner, Vec::new())
                    .with_task_router(router);
                assert_eq!(port.task_router().len(), 2);
                assert_eq!(port.task_router_mut().len(), 2);

                // Routed CLI capability gets custom instructions and WorkingDir override.
                let cli_job = make_job(
                    JobId::const_new::<1>(),
                    CapabilityId::const_new::<10>(),
                    vec!["seed"],
                );
                assert_eq!(port.dispatch(cli_job), Ok(()));
                assert_eq!(
                    port.poll_report(),
                    Some(WorkerReport::Started { job: JobId::const_new::<1>() })
                );
                assert_eq!(
                    port.poll_report(),
                    Some(WorkerReport::Succeeded {
                        job: JobId::const_new::<1>(),
                        outcome: GuardTag::const_new::<1>(),
                        context_delta: vec!["cli-done".to_owned()],
                        expansion: None,
                    })
                );

                // Routed Synthetic capability resolves without spawning any process.
                let syn_job = make_job(
                    JobId::const_new::<2>(),
                    CapabilityId::const_new::<20>(),
                    vec![],
                );
                assert_eq!(port.dispatch(syn_job), Ok(()));
                assert_eq!(
                    port.poll_report(),
                    Some(WorkerReport::Started { job: JobId::const_new::<2>() })
                );
                assert_eq!(
                    port.poll_report(),
                    Some(WorkerReport::Succeeded {
                        job: JobId::const_new::<2>(),
                        outcome: GuardTag::const_new::<3>(),
                        context_delta: vec!["joined-ok".to_owned()],
                        expansion: None,
                    })
                );
                assert_eq!(port.poll_report(), None);

                let recorded = port.runner().recorded();
                assert_eq!(recorded.len(), 1);
                assert_eq!(recorded[0].working_dir, Some(dir));
                assert!(recorded[0].stdin.contains("Work in task worktree A."));
                assert!(recorded[0].stdin.contains("seed"));
            });
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn isolates_root_routes_from_child_scopes_and_spliced_transitions() {
            let setup = PromptText::from_str("Work in task worktree A.")
                .ok()
                .zip(WorkingDir::from_str("/workspace/wt-task-a").ok())
                .zip(Context::try_new(vec!["joined-ok".to_owned()]).ok());

            let checked = setup.map(|((instr, dir), delta)| {
                let mut router = CapabilityTaskRouter::new();
                assert_eq!(
                    router.insert(
                        TaskRouteKey::root(
                            TransitionId::const_new::<1>(),
                            CapabilityId::const_new::<10>(),
                        ),
                        TaskRoute::Cli(
                            CliTaskRoute::with_instructions(instr)
                                .with_working_dir_override(dir),
                        ),
                    ),
                    Ok(None)
                );
                assert_eq!(
                    router.insert(
                        TaskRouteKey::root(
                            TransitionId::const_new::<1>(),
                            CapabilityId::const_new::<20>(),
                        ),
                        TaskRoute::Synthetic(SyntheticOutcome::new(
                            GuardTag::const_new::<3>(),
                            delta,
                        )),
                    ),
                    Ok(None)
                );

                let mut runner = FakeProcessRunner::new();
                runner.push_stdout(
                    r#"{"type":"item.completed","item":{"type":"agent_message","text":"{\"outcome\":1,\"context_delta\":[\"child-cli\"]}"}}"#,
                );
                runner.push_stdout(
                    r#"{"type":"item.completed","item":{"type":"agent_message","text":"{\"outcome\":1,\"context_delta\":[\"spliced-cli\"]}"}}"#,
                );
                let mut port = CliWorkerPort::new(CliProviderConfig::codex(), runner, Vec::new())
                    .with_task_router(router);

                // Child-scope job with colliding synthetic capability must NOT forge synthetic outcome.
                let child_syn_collide = DispatchedJob {
                    job_id: JobId::const_new::<3>(),
                    scope: ScopeInstanceId::const_new::<2>(),
                    transition: TransitionId::const_new::<1>(),
                    input: EffectiveInput::new(
                        CapabilityId::const_new::<20>(),
                        Context::empty(),
                    ),
                    deadline_epoch_ms: None,
                };
                assert_eq!(port.dispatch(child_syn_collide), Ok(()));
                assert_eq!(
                    port.poll_report(),
                    Some(WorkerReport::Started { job: JobId::const_new::<3>() })
                );
                assert_eq!(
                    port.poll_report(),
                    Some(WorkerReport::Succeeded {
                        job: JobId::const_new::<3>(),
                        outcome: GuardTag::const_new::<1>(),
                        context_delta: vec!["child-cli".to_owned()],
                        expansion: None,
                    })
                );

                // Root-spliced transition with colliding CLI capability must NOT hijack worktree/instructions.
                let spliced_cli_collide = DispatchedJob {
                    job_id: JobId::const_new::<4>(),
                    scope: ROOT_SCOPE_ID,
                    transition: TransitionId::const_new::<9>(),
                    input: EffectiveInput::new(
                        CapabilityId::const_new::<10>(),
                        Context::empty(),
                    ),
                    deadline_epoch_ms: None,
                };
                assert_eq!(port.dispatch(spliced_cli_collide), Ok(()));
                assert_eq!(
                    port.poll_report(),
                    Some(WorkerReport::Started { job: JobId::const_new::<4>() })
                );
                assert_eq!(
                    port.poll_report(),
                    Some(WorkerReport::Succeeded {
                        job: JobId::const_new::<4>(),
                        outcome: GuardTag::const_new::<1>(),
                        context_delta: vec!["spliced-cli".to_owned()],
                        expansion: None,
                    })
                );
                assert_eq!(port.poll_report(), None);

                let recorded = port.runner().recorded();
                assert_eq!(recorded.len(), 2);
                for spec in recorded {
                    assert_eq!(spec.working_dir, None);
                    assert!(!spec.stdin.contains("Work in task worktree A."));
                }
            });
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn retains_unacknowledged_reports_and_tracks_job_ownership() {
            let mut runner = FakeProcessRunner::new();
            runner.push_stdout(
                r#"{"status":"SUCCESS","response":"{\"outcome\":1,\"context_delta\":[\"cli-ok\"]}"}"#,
            );
            let mut port = CliWorkerPort::new(CliProviderConfig::agy(), runner, Vec::new());
            let j1 = JobId::const_new::<1>();
            let other = JobId::const_new::<99>();

            assert_eq!(port.job_ownership(j1), WorkerJobOwnership::Unknown);
            assert_eq!(port.poll_durable_report(), None);
            port.acknowledge_report(j1);

            assert_eq!(
                port.dispatch(make_job(j1, CapabilityId::const_new::<1>(), vec!["seed"])),
                Ok(())
            );
            assert_eq!(port.job_ownership(j1), WorkerJobOwnership::Owned);
            assert_eq!(port.job_ownership(other), WorkerJobOwnership::Unknown);

            let started = WorkerReport::Started { job: j1 };
            assert_eq!(port.poll_durable_report(), Some(started.clone()));
            assert_eq!(port.poll_durable_report(), Some(started.clone()));
            port.acknowledge_report(other);
            assert_eq!(port.poll_durable_report(), Some(started));
            port.acknowledge_report(j1);
            assert_eq!(port.job_ownership(j1), WorkerJobOwnership::Owned);

            let succeeded = WorkerReport::Succeeded {
                job: j1,
                outcome: GuardTag::const_new::<1>(),
                context_delta: vec!["cli-ok".to_owned()],
                expansion: None,
            };
            assert_eq!(port.poll_durable_report(), Some(succeeded.clone()));
            assert_eq!(port.job_ownership(j1), WorkerJobOwnership::Owned);
            assert_eq!(port.poll_durable_report(), Some(succeeded.clone()));
            // Direct poll_report drains any unacknowledged report cleanly.
            assert_eq!(port.poll_report(), Some(succeeded));
            assert_eq!(port.job_ownership(j1), WorkerJobOwnership::Unknown);
            assert_eq!(port.poll_durable_report(), None);
            assert_eq!(port.runner().recorded().len(), 1);
        }

        #[test]
        fn enforces_propagated_deadline_budget_and_runner_timeout_clamp() {
            use symbiote_runtime::{EpochMillis, JobDeadlineTarget};

            struct BudgetRecordingRunner {
                cap: Option<CliTimeoutSecs>,
                clock: Arc<ManualClock>,
                advance_on_run_ms: u64,
                observed_budgets: Vec<(CliTimeoutSecs, u64)>,
                invocations: usize,
            }

            impl ProcessRunner for BudgetRecordingRunner {
                fn max_timeout(&self) -> Option<CliTimeoutSecs> {
                    self.cap
                }

                fn run(&mut self, _spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
                    self.invocations += 1;
                    let _ = self.clock.advance_millis(self.advance_on_run_ms);
                    Ok(ProcessOutput::new(
                        ProcessExit::SUCCESS,
                        r#"{"status":"SUCCESS","response":"{\"outcome\":1,\"context_delta\":[\"late\"]}"}"#,
                        String::new(),
                    ))
                }

                fn run_with_budget(
                    &mut self,
                    spec: &CommandSpec,
                    timeout: CliTimeoutSecs,
                    budget_ms: u64,
                ) -> Result<ProcessOutput, ProcessError> {
                    self.observed_budgets.push((timeout, budget_ms));
                    self.run(spec)
                }
            }

            let origin = EpochMillis::from_millis(1_700_000_000_000);
            let clock = Arc::new(ManualClock::at_epoch(MonotonicInstant::ZERO, origin));
            let mut config = CliProviderConfig::agy();
            config.timeout_secs = CliTimeoutSecs::const_new::<10>();
            let cap = CliTimeoutSecs::const_new::<1>();
            let runner = BudgetRecordingRunner {
                cap: Some(cap),
                clock: Arc::clone(&clock),
                advance_on_run_ms: 300,
                observed_budgets: Vec::new(),
                invocations: 0,
            };
            let mut port =
                CliWorkerPort::with_clock(config, runner, Arc::clone(&clock), Vec::new());
            let target = JobDeadlineTarget {
                scope: ROOT_SCOPE_ID,
                transition: TransitionId::const_new::<1>(),
                capability: CapabilityId::const_new::<1>(),
            };
            // Durable deadline clamps 10 s config against 1 s runner cap -> origin + 1_000 ms.
            let durable_deadline = port.next_job_deadline(target);
            assert_eq!(durable_deadline, Some(origin.saturating_add_millis(1_000)));
            assert_eq!(port.current_epoch_millis(), Some(origin));

            // 800 ms elapse before execution starts -> runner gets 200 ms remaining budget;
            // returning after +300 ms (1_100 ms total) crosses deadline -> TimedOut.
            let j1 = JobId::const_new::<1>();
            let mut job1 = make_job(j1, CapabilityId::const_new::<1>(), vec!["seed"]);
            job1.deadline_epoch_ms = durable_deadline;
            assert_eq!(port.dispatch(job1), Ok(()));
            assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: j1 }));
            let _ = clock.advance_millis(800);
            assert_eq!(
                port.poll_report(),
                Some(WorkerReport::Failed { job: j1, reason: FailureKind::TimedOut })
            );
            assert_eq!(port.runner().observed_budgets, vec![(cap, 200)]);
            assert_eq!(port.runner().invocations, 1);

            // Already-expired deadline at execution time fails TimedOut without running.
            let j2 = JobId::const_new::<2>();
            let mut job2 = make_job(j2, CapabilityId::const_new::<1>(), vec!["expired"]);
            job2.deadline_epoch_ms = Some(origin.saturating_add_millis(1_000));
            assert_eq!(port.dispatch(job2), Ok(()));
            assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: j2 }));
            assert_eq!(
                port.poll_report(),
                Some(WorkerReport::Failed { job: j2, reason: FailureKind::TimedOut })
            );
            assert_eq!(port.runner().invocations, 1);
        }

        struct MatrixSyncStop(
            std::sync::Arc<
                std::sync::Mutex<std::collections::VecDeque<crate::runner::ProcessStopStatus>>,
            >,
        );

        impl crate::runner::SpawnedProcess for MatrixSyncStop {
            fn try_wait(
                &mut self,
            ) -> Result<Option<crate::runner::ProcessOutput>, crate::runner::ProcessError>
            {
                Ok(None)
            }

            fn kill(&mut self) -> Result<(), crate::runner::ProcessError> {
                Err(crate::runner::ProcessError::IoFailed("busy".to_owned()))
            }

            fn poll_stop_status(&mut self) -> crate::runner::ProcessStopStatus {
                self.0
                    .lock()
                    .ok()
                    .and_then(|mut q| q.pop_front())
                    .unwrap_or(crate::runner::ProcessStopStatus::StillRunning)
            }
        }

        enum SyncCliStep {
            OkSome {
                advance_ms: u64,
                stdout: String,
            },
            OkNone,
            Terminal(crate::runner::ProcessError),
            Unconfirmed {
                advance_ms: u64,
                err: crate::runner::ProcessError,
                statuses: Option<
                    std::sync::Arc<
                        std::sync::Mutex<
                            std::collections::VecDeque<crate::runner::ProcessStopStatus>,
                        >,
                    >,
                >,
            },
        }

        struct MatrixCliRunner {
            clock: std::sync::Arc<symbiote_runtime::ManualClock>,
            steps: std::collections::VecDeque<SyncCliStep>,
        }

        impl crate::runner::ProcessRunner for MatrixCliRunner {
            fn run(
                &mut self,
                _spec: &crate::runner::CommandSpec,
            ) -> Result<crate::runner::ProcessOutput, crate::runner::ProcessError> {
                Err(crate::runner::ProcessError::NoScriptedResponse)
            }

            fn run_with_env_policy(
                &mut self,
                _spec: &crate::runner::CommandSpec,
                _env_policy: &crate::ChildEnvPolicy,
                _timeout: Option<CliTimeoutSecs>,
                _budget_ms: Option<u64>,
                _cancelled: Option<&std::sync::atomic::AtomicBool>,
            ) -> Result<Option<crate::runner::ProcessOutput>, crate::runner::ProcessFailure>
            {
                match self.steps.pop_front() {
                    Some(SyncCliStep::OkSome { advance_ms, stdout }) => {
                        if advance_ms > 0 {
                            let _ = self.clock.advance_millis(advance_ms);
                        }
                        Ok(Some(crate::runner::ProcessOutput::new(
                            crate::runner::ProcessExit::SUCCESS,
                            stdout,
                            "",
                        )))
                    }
                    Some(SyncCliStep::OkNone) => Ok(None),
                    Some(SyncCliStep::Terminal(err)) => {
                        Err(crate::runner::ProcessFailure::Terminal(err))
                    }
                    Some(SyncCliStep::Unconfirmed { advance_ms, err, statuses }) => {
                        if advance_ms > 0 {
                            let _ = self.clock.advance_millis(advance_ms);
                        }
                        Err(crate::runner::ProcessFailure::Unconfirmed {
                            error: err,
                            stop_handle: statuses.map(|s| {
                                crate::runner::BoxedSpawnedProcess::new(Box::new(MatrixSyncStop(s)))
                            }),
                        })
                    }
                    None => Err(crate::runner::ProcessFailure::Terminal(
                        crate::runner::ProcessError::NoScriptedResponse,
                    )),
                }
            }
        }

        fn build_sync_matrix_port(
            clock: &std::sync::Arc<symbiote_runtime::ManualClock>,
            steps: std::collections::VecDeque<SyncCliStep>,
        ) -> CliWorkerPort<MatrixCliRunner, std::sync::Arc<symbiote_runtime::ManualClock>> {
            use crate::routing::UnroutedJobPolicy;

            let mut router =
                CapabilityTaskRouter::new().with_unrouted_policy(UnroutedJobPolicy::FailClosed);
            drop(router.insert(
                TaskRouteKey::root(TransitionId::const_new::<1>(), CapabilityId::const_new::<90>()),
                TaskRoute::Synthetic(SyntheticOutcome::empty(GuardTag::const_new::<1>())),
            ));
            drop(router.insert(
                TaskRouteKey::root(TransitionId::const_new::<1>(), CapabilityId::const_new::<1>()),
                TaskRoute::Cli(CliTaskRoute::new(None, None)),
            ));
            drop(
                router.insert(
                    TaskRouteKey::root(
                        TransitionId::const_new::<1>(),
                        CapabilityId::const_new::<2>(),
                    ),
                    TaskRoute::Cli(
                        CliTaskRoute::new(None, None)
                            .with_answer_rule(crate::AnswerRule::DoneOrNotDone),
                    ),
                ),
            );
            let mut config = CliProviderConfig::agy();
            config.timeout_secs = CliTimeoutSecs::const_new::<1>();
            CliWorkerPort::with_clock(
                config,
                MatrixCliRunner { clock: std::sync::Arc::clone(clock), steps },
                std::sync::Arc::clone(clock),
                Vec::new(),
            )
            .with_task_router(router)
        }

        #[test]
        fn covers_sync_worker_matrix_second_ask_paths() {
            use std::collections::VecDeque;
            use std::sync::{Arc, Mutex};

            use symbiote_runtime::{EpochMillis, ManualClock, MonotonicInstant};

            use crate::runner::{ConfirmedTermination, ProcessError, ProcessStopStatus};

            let origin = EpochMillis::from_millis(20_000);
            let clock = Arc::new(ManualClock::at_epoch(MonotonicInstant::ZERO, origin));
            let refused_stdout = serde_json::json!({
                "status": "SUCCESS",
                "structured_output": { "outcome": 9, "context_delta": ["bad"] }
            })
            .to_string();
            let ok_stdout = serde_json::json!({
                "status": "SUCCESS",
                "structured_output": { "outcome": 1, "context_delta": ["good"] }
            })
            .to_string();
            let confirmed_stop = ProcessStopStatus::ConfirmedStopped(
                ConfirmedTermination::from_threaded_worker_exit(
                    crate::runner::RunStopped::for_test(),
                ),
            );
            let steps = VecDeque::from([
                SyncCliStep::OkSome { advance_ms: 100, stdout: refused_stdout.clone() },
                SyncCliStep::OkSome { advance_ms: 100, stdout: ok_stdout },
                SyncCliStep::OkSome { advance_ms: 100, stdout: refused_stdout },
                SyncCliStep::Unconfirmed {
                    advance_ms: 0,
                    err: ProcessError::UnconfirmedTermination("busy".to_owned()),
                    statuses: Some(Arc::new(Mutex::new(VecDeque::from([confirmed_stop])))),
                },
            ]);
            let mut port = build_sync_matrix_port(&clock, steps);
            let rule_cap = CapabilityId::const_new::<2>();

            let j1 = JobId::const_new::<101>();
            assert_eq!(port.dispatch(make_job(j1, rule_cap, vec!["a"])), Ok(()));
            assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: j1 }));
            assert!(matches!(
                port.poll_report(),
                Some(WorkerReport::Succeeded { job, .. }) if job == j1
            ));

            let j2 = JobId::const_new::<102>();
            assert_eq!(port.dispatch(make_job(j2, rule_cap, vec!["b"])), Ok(()));
            assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: j2 }));
            assert_eq!(port.poll_report(), None);
            assert_eq!(
                port.poll_report(),
                Some(WorkerReport::Failed { job: j2, reason: FailureKind::CapabilityError })
            );

            // FenceRetired cancellation on MatrixCliRunner covers pre-execution cancel arm.
            let j3 = JobId::const_new::<103>();
            assert_eq!(port.dispatch(make_job(j3, rule_cap, vec!["c"])), Ok(()));
            assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: j3 }));
            port.send_cancel(j3, CancelSignal::FenceRetired);
            assert_eq!(
                port.poll_report(),
                Some(WorkerReport::Failed { job: j3, reason: FailureKind::Cancelled })
            );
        }

        #[test]
        fn covers_schema_dir_parsers_and_unconfirmed_slot_helpers() {
            use std::fs;
            use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};

            use super::super::super::{
                CliFailureKind, CodexSchemaTempFile, SchemaSweepCursor, UnconfirmedCliStop,
                effective_cli_timeout, is_ascii_digits, parse_codex_schema_dir_pid,
                sweep_stale_schema_dirs_with_cursor, try_remove_stale_schema_dir,
            };

            static TEMP_COUNTER: AtomicU64 = AtomicU64::new(1);

            assert!(!is_ascii_digits(""));
            assert_eq!(parse_codex_schema_dir_pid("symbiote-codex-schema-123"), None);
            assert_eq!(parse_codex_schema_dir_pid("symbiote-codex-schema-1-2-3-4"), None);
            assert_eq!(parse_codex_schema_dir_pid("symbiote-codex-schema-abc-1"), None);
            assert_eq!(
                effective_cli_timeout(
                    CliTimeoutSecs::const_new::<10>(),
                    Some(CliTimeoutSecs::const_new::<20>())
                ),
                CliTimeoutSecs::const_new::<10>()
            );

            let root = std::env::temp_dir().join(format!(
                "symbiote-cli-worker-cov-a-{}-{}",
                std::process::id(),
                TEMP_COUNTER.fetch_add(1, AtomicOrdering::Relaxed)
            ));
            let created = fs::create_dir_all(&root).is_ok();
            assert!(created);
            if created {
                assert!(!try_remove_stale_schema_dir(&root.join("missing")));
                let regular = root.join("regular-file");
                assert!(fs::write(&regular, b"x").is_ok());
                assert!(!try_remove_stale_schema_dir(&regular));

                let empty_dir = root.join("empty-dir");
                assert!(fs::create_dir(&empty_dir).is_ok());
                assert!(try_remove_stale_schema_dir(&empty_dir));

                let dir_subdir = root.join("dir-subdir-schema");
                assert!(
                    fs::create_dir_all(dir_subdir.join("provider-response.schema.json")).is_ok()
                );
                assert!(!try_remove_stale_schema_dir(&dir_subdir));

                let cursor = SchemaSweepCursor::new();
                let missing_stats = sweep_stale_schema_dirs_with_cursor(
                    &root.join("does-not-exist"),
                    std::process::id(),
                    &cursor,
                );
                assert_eq!(missing_stats.scanned, 0);

                let temp_id = symbiote_runtime::ManualTempIdPort::new(
                    root.join("no-such-parent"),
                    core::num::NonZeroU32::MIN.saturating_add(std::process::id().saturating_sub(1)),
                )
                .with_nonce_base(1);
                assert!(
                    CodexSchemaTempFile::create_in_with_temp_id(
                        &root.join("no-such-parent"),
                        "{}",
                        &temp_id,
                    )
                    .is_err()
                );

                drop(fs::remove_dir_all(&root));
            }

            let mut stop_none = UnconfirmedCliStop {
                handle: crate::LastStop::new(None),
                reason: crate::worker::StopReason::PollFailure(CliFailureDiagnostic::from_kind(
                    CliFailureKind::PollFailed,
                    None,
                )),
                _schema_file: None,
            };
            assert_eq!(stop_none.poll_confirmed(), None);
        }

        #[cfg(unix)]
        #[test]
        fn only_a_missing_process_is_dead() {
            use super::super::super::{Answer, says_that_process_is_dead};

            for (succeeded, text, is_dead) in [
                (true, "", false),
                (false, "kill: 999: No such process\n", true),
                (false, "kill: 1: Operation not permitted\n", false),
            ] {
                let answer = Answer { succeeded, text: text.to_owned() };
                assert_eq!(says_that_process_is_dead(&answer), is_dead, "{text}");
            }
        }

        /// Each question without an answer can take seconds; stop on the first error and
        /// continue behind that folder on the next sweep without treating it as dead.
        #[test]
        fn sweep_ends_at_the_first_question_without_an_answer_and_goes_on_behind_it() {
            use std::collections::BTreeMap;
            use std::fs;
            use std::io;
            use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};

            use super::super::super::{
                CODEX_SCHEMA_DIR_PREFIX, SchemaSweepStats, sweep_stale_schema_entries,
            };

            static COUNTER: AtomicU64 = AtomicU64::new(1);
            let root = std::env::temp_dir().join(format!(
                "symbiote-cli-sweep-timeout-{}-{}",
                std::process::id(),
                COUNTER.fetch_add(1, AtomicOrdering::Relaxed)
            ));
            assert!(fs::create_dir_all(&root).is_ok());

            let dirs: Vec<_> = [11u32, 12, 13]
                .into_iter()
                .map(|pid| {
                    let name = format!("{CODEX_SCHEMA_DIR_PREFIX}{pid}-1");
                    let path = root.join(&name);
                    assert!(fs::create_dir(&path).is_ok());
                    (name, path)
                })
                .collect();
            let dir_11 = dirs[0].1.clone();
            let dir_12 = dirs[1].1.clone();
            let dir_13 = dirs[2].1.clone();

            let mut entries = dirs.into_iter().map(|(name, path)| Ok((name.into(), path)));
            let mut asked = Vec::new();
            let mut stats = SchemaSweepStats::default();
            for (at_the_end, total) in [(false, 2), (true, 3)] {
                let ended = sweep_stale_schema_entries(
                    &mut entries,
                    1,
                    16,
                    &mut |pid| {
                        asked.push(pid.as_u32());
                        if pid.as_u32() == 12 {
                            Err(io::ErrorKind::TimedOut.into())
                        } else {
                            Ok(true)
                        }
                    },
                    &mut BTreeMap::new(),
                    &mut stats,
                );
                assert_eq!((ended, asked.len()), (at_the_end, total));
            }
            assert_eq!(asked, [11, 12, 13]);
            assert!(!dir_11.exists(), "dead PID 11 directory should be removed");
            assert!(dir_12.exists(), "timed-out PID 12 probe must never treat the process as dead");
            assert!(!dir_13.exists(), "next sweep should resume past PID 12 and remove PID 13");
            assert_eq!(stats.removed, 2);

            drop(fs::remove_dir_all(&root));
        }

        #[test]
        fn sweep_stale_schema_entries_preserves_live_other_pid_directories() {
            use std::collections::BTreeMap;
            use std::fs;
            use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};

            use super::super::super::{
                CODEX_SCHEMA_DIR_PREFIX, SchemaSweepStats, sweep_stale_schema_entries,
            };

            static COUNTER: AtomicU64 = AtomicU64::new(1);
            let root = std::env::temp_dir().join(format!(
                "symbiote-cli-sweep-live-pid-{}-{}",
                std::process::id(),
                COUNTER.fetch_add(1, AtomicOrdering::Relaxed)
            ));
            assert!(fs::create_dir_all(&root).is_ok());

            let live_one_name = format!("{CODEX_SCHEMA_DIR_PREFIX}42-1");
            let live_two_name = format!("{CODEX_SCHEMA_DIR_PREFIX}42-2");
            let live_one_dir = root.join(&live_one_name);
            let live_two_dir = root.join(&live_two_name);
            assert!(fs::create_dir(&live_one_dir).is_ok());
            assert!(fs::create_dir(&live_two_dir).is_ok());

            let mut entries = vec![
                Ok((live_one_name.into(), live_one_dir.clone())),
                Ok((live_two_name.into(), live_two_dir.clone())),
            ]
            .into_iter();
            let mut probes = Vec::new();
            let mut cache = BTreeMap::new();
            let mut stats = SchemaSweepStats::default();

            let hit_eof = sweep_stale_schema_entries(
                &mut entries,
                1,
                16,
                &mut |pid| {
                    probes.push(pid.as_u32());
                    Ok(false)
                },
                &mut cache,
                &mut stats,
            );

            assert!(hit_eof);
            assert_eq!(probes, [42], "second entry for the same live PID must hit cache");
            assert_eq!(stats.scanned, 2);
            assert_eq!(stats.inspected, 2);
            assert_eq!(stats.removed, 0);
            assert!(live_one_dir.exists(), "live foreign PID directory must not be removed");
            assert!(live_two_dir.exists(), "cached live foreign PID directory must not be removed");

            drop(fs::remove_dir_all(&root));
        }

        #[test]
        fn sweep_stale_schema_dirs_with_cursor_returns_empty_stats_when_mutex_is_poisoned() {
            use std::sync::Arc;
            use std::thread;

            use super::super::super::{
                SchemaSweepCursor, SchemaSweepStats, sweep_stale_schema_dirs_with_cursor,
            };

            let cursor = Arc::new(SchemaSweepCursor::new());
            let poison_ref = Arc::clone(&cursor);
            drop(
                thread::spawn(move || {
                    let guard = poison_ref.state.lock();
                    assert!(guard.is_ok());
                    assert_eq!(0usize, 1usize);
                })
                .join(),
            );

            let stats = sweep_stale_schema_dirs_with_cursor(
                &std::env::temp_dir(),
                std::process::id(),
                &cursor,
            );
            assert_eq!(stats, SchemaSweepStats::default());
        }

        #[test]
        fn sweep_stale_schema_dirs_with_cursor_resets_when_base_directory_changes_mid_sweep() {
            use std::fs;
            use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};

            use super::super::super::{
                MAX_STALE_SCHEMA_SWEEP_ENTRIES, SchemaSweepCursor,
                sweep_stale_schema_dirs_with_cursor,
            };

            static COUNTER: AtomicU64 = AtomicU64::new(1);
            let root = std::env::temp_dir().join(format!(
                "symbiote-cli-sweep-base-switch-{}-{}",
                std::process::id(),
                COUNTER.fetch_add(1, AtomicOrdering::Relaxed)
            ));
            let dir_a = root.join("a");
            let dir_b = root.join("b");
            drop(fs::remove_dir_all(&root));
            assert!(fs::create_dir_all(&dir_a).is_ok());
            assert!(fs::create_dir_all(&dir_b).is_ok());
            for idx in 0..=(MAX_STALE_SCHEMA_SWEEP_ENTRIES + 4) {
                assert!(fs::write(dir_a.join(format!("entry-{idx}")), b"").is_ok());
            }
            assert!(fs::write(dir_b.join("only-b"), b"").is_ok());

            let cursor = SchemaSweepCursor::new();
            let first = sweep_stale_schema_dirs_with_cursor(&dir_a, std::process::id(), &cursor);
            assert_eq!(first.scanned, MAX_STALE_SCHEMA_SWEEP_ENTRIES);

            // Switching to a different base resets the active cursor instead of continuing `dir_a`.
            let switched = sweep_stale_schema_dirs_with_cursor(&dir_b, std::process::id(), &cursor);
            assert_eq!(switched.scanned, 1);

            drop(fs::remove_dir_all(&root));
        }

        #[test]
        fn codex_schema_temp_file_cleans_up_on_canonicalize_write_flush_and_exhaustion_errors() {
            use std::fs;
            use std::io::{self, Write as _};
            use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};

            use super::super::super::CodexSchemaTempFile;

            static TEMP_COUNTER: AtomicU64 = AtomicU64::new(1);

            struct FailingWriter {
                fail_on_write: bool,
            }

            impl io::Write for FailingWriter {
                fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                    if self.fail_on_write {
                        Err(io::Error::other("write-failed"))
                    } else {
                        Ok(buf.len())
                    }
                }

                fn flush(&mut self) -> io::Result<()> {
                    Err(io::Error::other("flush-failed"))
                }
            }

            let root = std::env::temp_dir().join(format!(
                "symbiote-cli-worker-schema-errs-{}-{}",
                std::process::id(),
                TEMP_COUNTER.fetch_add(1, AtomicOrdering::Relaxed)
            ));
            assert!(fs::create_dir_all(&root).is_ok());

            let owner =
                core::num::NonZeroU32::MIN.saturating_add(std::process::id().saturating_sub(1));
            // 1. Canonicalize error removes the newly created directory.
            let canon_temp_id = symbiote_runtime::ManualTempIdPort::new(&root, owner)
                .with_nonce_base(0x1111_2222_3333_4444);
            let canon_err = CodexSchemaTempFile::create_in_with_hooks(
                &root,
                "{}",
                &canon_temp_id,
                1,
                &mut |_| Err(io::Error::other("canonicalize-failed")),
            );
            assert!(canon_err.is_err());
            assert_eq!(fs::read_dir(&root).ok().map(Iterator::count), Some(0));

            // 2. Exhausted allocation attempts return AlreadyExists.
            let exhaust_temp_id = symbiote_runtime::ManualTempIdPort::new(&root, owner)
                .with_nonce_base(0x5555_6666_7777_8888);
            let exhaust_err = CodexSchemaTempFile::create_in_with_hooks(
                &root,
                "{}",
                &exhaust_temp_id,
                0,
                &mut |path| fs::canonicalize(path),
            );
            assert_eq!(exhaust_err.err().map(|err| err.kind()), Some(io::ErrorKind::AlreadyExists));

            // 3. write_exclusive error inside create_in_with_temp_id removes canonical_dir.
            let bad_base = root.join("bad\nbase");
            assert!(fs::create_dir(&bad_base).is_ok());
            let write_temp_id = symbiote_runtime::ManualTempIdPort::new(&bad_base, owner)
                .with_nonce_base(0x9999_aaaa_bbbb_cccc);
            let write_err =
                CodexSchemaTempFile::create_in_with_temp_id(&bad_base, "{}", &write_temp_id);
            assert!(write_err.is_err());
            assert_eq!(fs::read_dir(&bad_base).ok().map(Iterator::count), Some(0));

            // 4. write_all and flush errors propagate and remove the created file.
            let write_target = root.join("write-err.json");
            let write_fail = CodexSchemaTempFile::write_exclusive_with_writer(
                root.clone(),
                write_target.clone(),
                "{}",
                &mut |path| {
                    let mut created = fs::File::create(path)?;
                    created.write_all(b"")?;
                    Ok(Box::new(FailingWriter { fail_on_write: true }) as Box<dyn io::Write>)
                },
            );
            assert!(write_fail.is_err());
            assert!(!write_target.exists());

            let flush_target = root.join("flush-err.json");
            let flush_fail = CodexSchemaTempFile::write_exclusive_with_writer(
                root.clone(),
                flush_target.clone(),
                "{}",
                &mut |path| {
                    let mut created = fs::File::create(path)?;
                    created.write_all(b"")?;
                    Ok(Box::new(FailingWriter { fail_on_write: false }) as Box<dyn io::Write>)
                },
            );
            assert!(flush_fail.is_err());
            assert!(!flush_target.exists());

            drop(fs::remove_dir_all(&root));
        }

        #[test]
        fn prepare_cli_job_maps_codex_schema_creation_error_to_poll_failed_diagnostic() {
            use std::io;

            use super::super::super::{PreparedPrompt, RenderedCliJob, prepare_cli_job};

            let config = CliProviderConfig::codex();
            let prompt = PromptText::try_new("hi".to_owned()).ok();
            let checked = prompt.map(|prompt| {
                let rendered = RenderedCliJob::Prompt {
                    prepared: PreparedPrompt::Codex { prompt, working_dir: None },
                    instructions: None,
                    answer_rule: crate::AnswerRule::AnyOutcome,
                };
                let result =
                    prepare_cli_job(&config, rendered, &mut || Err(io::Error::other("disk-full")));
                assert_eq!(
                    result.err().map(|diag| diag.class()),
                    Some(CliFailureClass::PollFailed)
                );

                // Worker-level NUL-bearing context and steering guidance render into a valid
                // NUL-free CommandSpec without failing or leaking raw NUL bytes to the CLI.
                let nul_job = make_job(
                    JobId::const_new::<2>(),
                    CapabilityId::const_new::<1>(),
                    vec!["ctx-left\0ctx-right"],
                );
                let nul_steering = symbiote_runtime::SteeringGuidance::try_new(
                    "steer-left\0steer-right".to_owned(),
                )
                .expect("steering");
                let mut runner = FakeProcessRunner::new();
                runner.push_stdout(
                    r#"{"status":"SUCCESS","structured_output":{"outcome":1,"context_delta":[]}}"#,
                );
                let mut worker = CliWorkerPort::new(CliProviderConfig::agy(), runner, Vec::new());
                assert_eq!(
                    worker.dispatch_with_guidance(nul_job, core::slice::from_ref(&nul_steering)),
                    Ok(())
                );
                assert_eq!(
                    worker.poll_report(),
                    Some(WorkerReport::Started { job: JobId::const_new::<2>() })
                );
                assert!(matches!(
                    worker.poll_report(),
                    Some(WorkerReport::Succeeded { job, .. }) if job == JobId::const_new::<2>()
                ));
                let recorded = worker.runner().recorded();
                assert_eq!(recorded.len(), 1);
                assert!(recorded[0].args.iter().all(|arg| !arg.as_str().contains('\0')));
                let sent_prompt = recorded[0]
                    .args
                    .iter()
                    .find_map(|arg| arg.as_str().strip_prefix("--print="))
                    .expect("agy prompt arg");
                assert!(sent_prompt.contains(r#""ctx-left\u0000ctx-right""#));
                assert!(sent_prompt.contains(r#""steer-left\0steer-right""#));
            });
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn covers_schema_sweep_unix_symlink_and_entry_budget_edges() {
            use std::collections::BTreeMap;
            use std::fs;
            use std::io;
            use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};

            use super::super::super::{
                CodexSchemaTempFile, SchemaSweepStats, is_process_dead, sweep_stale_schema_entries,
                try_remove_stale_schema_dir,
            };

            static TEMP_COUNTER: AtomicU64 = AtomicU64::new(1);

            let root = std::env::temp_dir().join(format!(
                "symbiote-cli-worker-cov-b-{}-{}",
                std::process::id(),
                TEMP_COUNTER.fetch_add(1, AtomicOrdering::Relaxed)
            ));
            let created = fs::create_dir_all(&root).is_ok();
            assert!(created);
            if created {
                let regular = root.join("regular-file");
                assert!(fs::write(&regular, b"x").is_ok());

                #[cfg(unix)]
                {
                    use std::os::unix::ffi::OsStringExt as _;
                    use std::os::unix::fs::symlink;

                    let sym = root.join("symlink-dir");
                    assert!(symlink(&regular, &sym).is_ok());
                    assert!(!try_remove_stale_schema_dir(&sym));

                    let dir_sym_schema = root.join("dir-sym-schema");
                    assert!(fs::create_dir(&dir_sym_schema).is_ok());
                    assert!(
                        symlink(&regular, dir_sym_schema.join("provider-response.schema.json"))
                            .is_ok()
                    );
                    assert!(!try_remove_stale_schema_dir(&dir_sym_schema));
                    drop(fs::remove_file(dir_sym_schema.join("provider-response.schema.json")));
                    drop(fs::remove_dir(&dir_sym_schema));

                    let stale_name = "symbiote-codex-schema-999999-1";
                    let stale_dir = root.join(stale_name);
                    assert!(fs::create_dir(&stale_dir).is_ok());
                    let unremovable_stale_name = "symbiote-codex-schema-999999-2";
                    let unremovable_stale_dir = root.join(unremovable_stale_name);
                    assert!(fs::create_dir(&unremovable_stale_dir).is_ok());
                    assert!(fs::write(unremovable_stale_dir.join("keep.txt"), b"x").is_ok());
                    let bad_name = std::ffi::OsString::from_vec(vec![0xff]);
                    let mut iter = vec![
                        Err(io::Error::other("read-dir-err")),
                        Ok((bad_name, root.join("bad-utf8"))),
                        Ok((std::ffi::OsString::from("unrelated"), root.join("unrelated"))),
                        Ok((
                            std::ffi::OsString::from(format!(
                                "symbiote-codex-schema-{}-1",
                                std::process::id()
                            )),
                            root.join("own"),
                        )),
                        Ok((std::ffi::OsString::from(stale_name), stale_dir)),
                        Ok((
                            std::ffi::OsString::from(unremovable_stale_name),
                            unremovable_stale_dir.clone(),
                        )),
                        Ok((std::ffi::OsString::from("extra"), root.join("extra"))),
                    ]
                    .into_iter();
                    let mut cache = BTreeMap::new();
                    let mut stats = SchemaSweepStats::default();
                    assert!(!sweep_stale_schema_entries(
                        &mut iter,
                        std::process::id(),
                        6,
                        &mut is_process_dead,
                        &mut cache,
                        &mut stats,
                    ));
                    assert_eq!(stats.scanned, 6);
                    assert_eq!(stats.inspected, 5);
                    assert_eq!(stats.removed, 1);
                    assert!(unremovable_stale_dir.exists());
                    assert!(sweep_stale_schema_entries(
                        &mut iter,
                        std::process::id(),
                        16,
                        &mut is_process_dead,
                        &mut cache,
                        &mut stats,
                    ));

                    let non_utf8_dir = root.join("non-utf8-case");
                    assert!(fs::create_dir(&non_utf8_dir).is_ok());
                    let non_utf8_file =
                        non_utf8_dir.join(std::ffi::OsString::from_vec(vec![b'a', 0xff]));
                    let write_res = CodexSchemaTempFile::write_exclusive(
                        non_utf8_dir.clone(),
                        non_utf8_file,
                        "{}",
                    );
                    assert!(write_res.is_err());
                    drop(fs::remove_dir(&non_utf8_dir));
                }

                drop(fs::remove_dir_all(&root));
            }
        }

        #[test]
        fn covers_sync_worker_matrix_metadata_synthetic_and_pre_dispatch() {
            use std::collections::VecDeque;
            use std::sync::Arc;

            use symbiote_kernel::SessionId;
            use symbiote_runtime::{
                EpochMillis, JobDeadlineTarget, ManualClock, MonotonicInstant, SessionBinding,
                SessionOriginDigest, WorkerJobOwnership, WorkerRetentionState,
            };

            let origin = EpochMillis::from_millis(10_000);
            let clock = Arc::new(ManualClock::at_epoch(MonotonicInstant::ZERO, origin));
            let mut port = build_sync_matrix_port(&clock, VecDeque::new());
            let syn_cap = CapabilityId::const_new::<90>();
            let cli_cap = CapabilityId::const_new::<1>();
            let unrouted_cap = CapabilityId::const_new::<91>();
            let jid = test_job_id;

            assert_eq!(port.clock().now(), MonotonicInstant::ZERO);
            assert_eq!(port.retention_state(), WorkerRetentionState::Clean);
            assert_eq!(port.job_ownership(JobId::const_new::<99>()), WorkerJobOwnership::Unknown);
            assert_eq!(
                port.next_job_deadline(JobDeadlineTarget {
                    scope: ROOT_SCOPE_ID,
                    transition: TransitionId::const_new::<1>(),
                    capability: syn_cap,
                }),
                None
            );
            assert!(
                port.next_job_deadline(JobDeadlineTarget {
                    scope: ROOT_SCOPE_ID,
                    transition: TransitionId::const_new::<1>(),
                    capability: cli_cap,
                })
                .is_some()
            );
            let binding = SessionBinding::new(
                SessionId::const_new::<1>(),
                SessionOriginDigest::from_bytes(b"cli-1"),
            );
            assert_eq!(port.bind_session(binding), Ok(()));
            assert_eq!(port.session_binding(), Some(binding));
            assert_eq!(port.current_epoch_millis(), Some(origin));

            let j_syn = jid(1);
            assert_eq!(port.dispatch(make_job(j_syn, syn_cap, vec!["s"])), Ok(()));
            assert_eq!(port.job_ownership(j_syn), WorkerJobOwnership::Owned);
            assert_eq!(port.retention_state(), WorkerRetentionState::RetainingWork);
            let started_syn = port.poll_durable_report();
            assert_eq!(started_syn, Some(WorkerReport::Started { job: j_syn }));
            assert_eq!(port.unacknowledged_report(), started_syn);
            assert_eq!(port.poll_durable_report(), started_syn);
            assert_eq!(port.retention_state(), WorkerRetentionState::RetainingWork);
            assert_eq!(port.job_ownership(j_syn), WorkerJobOwnership::Owned);
            port.acknowledge_report(jid(999));
            assert!(port.unacknowledged_report().is_some());
            port.acknowledge_report(j_syn);
            assert_eq!(port.unacknowledged_report(), None);
            assert!(
                matches!(port.poll_report(), Some(WorkerReport::Succeeded { job, .. }) if job == j_syn)
            );

            let job = jid(10);
            assert_eq!(port.dispatch(make_job(job, syn_cap, vec![])), Ok(()));
            port.send_cancel(job, CancelSignal::Interrupted);
            assert_eq!(port.poll_report(), Some(WorkerReport::Started { job }));
            assert_eq!(port.poll_report(), Some(WorkerReport::InDoubt { job }));
            assert_eq!(port.poll_report(), None);

            let j_unr = jid(2);
            assert_eq!(port.dispatch(make_job(j_unr, unrouted_cap, vec!["u"])), Ok(()));
            assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: j_unr }));
            assert_eq!(
                port.poll_report(),
                Some(WorkerReport::Failed { job: j_unr, reason: FailureKind::ValidationRejected })
            );

            let j_pre = jid(3);
            let mut job_pre = make_job(j_pre, cli_cap, vec!["p"]);
            job_pre.deadline_epoch_ms = Some(origin);
            assert_eq!(port.dispatch(job_pre), Ok(()));
            assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: j_pre }));
            assert_eq!(
                port.poll_report(),
                Some(WorkerReport::Failed { job: j_pre, reason: FailureKind::TimedOut })
            );
        }

        #[test]
        fn covers_sync_worker_matrix_cancel_and_outcome_paths() {
            use std::collections::VecDeque;
            use std::sync::Arc;

            use symbiote_runtime::{
                EpochMillis, ManualClock, MonotonicInstant, WorkerJobOwnership,
                WorkerRetentionState,
            };

            use crate::runner::ProcessError;

            let origin = EpochMillis::from_millis(10_000);
            let clock = Arc::new(ManualClock::at_epoch(MonotonicInstant::ZERO, origin));
            let ok_receipt = serde_json::json!({
                "status": "SUCCESS",
                "structured_output": { "outcome": 1, "context_delta": ["ok"], "expansion": null }
            })
            .to_string();
            let steps = VecDeque::from([
                SyncCliStep::OkSome { advance_ms: 0, stdout: ok_receipt.clone() },
                SyncCliStep::OkSome { advance_ms: 0, stdout: "not-json".to_owned() },
                SyncCliStep::OkSome { advance_ms: 2_000, stdout: ok_receipt },
                SyncCliStep::OkNone,
                SyncCliStep::Terminal(ProcessError::IoFailed("term".to_owned())),
            ]);
            let mut port = build_sync_matrix_port(&clock, steps);
            let cli_cap = CapabilityId::const_new::<1>();
            let jid = test_job_id;

            let j_keep = jid(4);
            let j_can = jid(5);
            assert_eq!(port.dispatch(make_job(j_keep, cli_cap, vec!["k"])), Ok(()));
            assert_eq!(port.dispatch(make_job(j_can, cli_cap, vec!["c"])), Ok(()));
            let cancel_res = EventId::try_new(1, 5);
            assert!(cancel_res.is_ok());
            if let Ok(cancel_event) = cancel_res {
                port.send_cancel(j_can, CancelSignal::Requested(cancel_event));
                assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: j_keep }));
                assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: j_can }));
                assert_eq!(port.job_ownership(j_keep), WorkerJobOwnership::Owned);
                assert_eq!(port.retention_state(), WorkerRetentionState::RetainingWork);
                assert!(
                    matches!(port.poll_report(), Some(WorkerReport::Succeeded { job, .. }) if job == j_keep)
                );
                assert_eq!(
                    port.poll_report(),
                    Some(WorkerReport::CancelAcknowledged { job: j_can, cancel_event })
                );
                assert_eq!(
                    port.poll_report(),
                    Some(WorkerReport::Failed { job: j_can, reason: FailureKind::Cancelled })
                );
            }

            for (id, deadline_opt, expected_reason) in [
                (6, None, FailureKind::ValidationRejected),
                (
                    7,
                    Some(clock.now_epoch_millis().saturating_add_millis(500)),
                    FailureKind::TimedOut,
                ),
                (8, None, FailureKind::CapabilityError),
                (9, None, FailureKind::CapabilityError),
            ] {
                let job_id = jid(id);
                let mut job = make_job(job_id, cli_cap, vec!["x"]);
                job.deadline_epoch_ms = deadline_opt;
                assert_eq!(port.dispatch(job), Ok(()));
                assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: job_id }));
                assert_eq!(
                    port.poll_report(),
                    Some(WorkerReport::Failed { job: job_id, reason: expected_reason })
                );
            }
        }

        #[test]
        fn covers_sync_worker_matrix_unconfirmed_stops_and_unacked_drain() {
            use std::collections::VecDeque;
            use std::sync::{Arc, Mutex};

            use symbiote_runtime::{
                EpochMillis, ManualClock, MonotonicInstant, WorkerJobOwnership,
                WorkerRetentionState,
            };

            use crate::runner::{ConfirmedTermination, ProcessError, ProcessStopStatus};

            let origin = EpochMillis::from_millis(10_000);
            let clock = Arc::new(ManualClock::at_epoch(MonotonicInstant::ZERO, origin));
            let s_non_exp = Arc::new(Mutex::new(VecDeque::from([
                ProcessStopStatus::StillRunning,
                ProcessStopStatus::ConfirmedStopped(
                    ConfirmedTermination::from_threaded_worker_exit(
                        crate::runner::RunStopped::for_test(),
                    ),
                ),
            ])));
            let s_exp =
                Arc::new(Mutex::new(VecDeque::from([ProcessStopStatus::ConfirmedStopped(
                    ConfirmedTermination::from_threaded_worker_exit(
                        crate::runner::RunStopped::for_test(),
                    ),
                )])));
            let steps = VecDeque::from([
                SyncCliStep::Unconfirmed {
                    advance_ms: 0,
                    err: ProcessError::IoFailed("unconf-nonexp".to_owned()),
                    statuses: Some(s_non_exp),
                },
                SyncCliStep::Unconfirmed {
                    advance_ms: 2_000,
                    err: ProcessError::IoFailed("unconf-exp".to_owned()),
                    statuses: Some(s_exp),
                },
            ]);
            let mut port = build_sync_matrix_port(&clock, steps);
            let syn_cap = CapabilityId::const_new::<90>();
            let cli_cap = CapabilityId::const_new::<1>();
            let jid = test_job_id;

            let j_non_exp = jid(10);
            assert_eq!(port.dispatch(make_job(j_non_exp, cli_cap, vec!["u1"])), Ok(()));
            assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: j_non_exp }));
            assert_eq!(port.poll_report(), None);
            assert_eq!(port.job_ownership(j_non_exp), WorkerJobOwnership::Owned);
            port.send_cancel(j_non_exp, CancelSignal::FenceRetired);
            let held = port.held_failure_diagnostic(j_non_exp).map(|held| held.class());
            assert_eq!(held, Some(CliFailureClass::PollFailed));
            assert_eq!(port.held_failure_diagnostic(jid(11)), None);
            assert_eq!(port.retention_state(), WorkerRetentionState::RetainingWork);
            assert_eq!(port.poll_report(), None);
            assert_eq!(
                port.poll_report(),
                Some(WorkerReport::Failed { job: j_non_exp, reason: FailureKind::CapabilityError })
            );

            let j_exp = jid(11);
            let mut job_exp = make_job(j_exp, cli_cap, vec!["u2"]);
            job_exp.deadline_epoch_ms = Some(clock.now_epoch_millis().saturating_add_millis(500));
            assert_eq!(port.dispatch(job_exp), Ok(()));
            assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: j_exp }));
            assert_eq!(port.poll_report(), None);
            assert_eq!(
                port.poll_report(),
                Some(WorkerReport::Failed { job: j_exp, reason: FailureKind::TimedOut })
            );

            let j_unack = jid(12);
            assert_eq!(port.dispatch(make_job(j_unack, syn_cap, vec!["u3"])), Ok(()));
            assert_eq!(port.poll_durable_report(), Some(WorkerReport::Started { job: j_unack }));
            assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: j_unack }));
            assert!(
                matches!(port.poll_report(), Some(WorkerReport::Succeeded { job, .. }) if job == j_unack)
            );
            assert_eq!(port.poll_report(), None);
            assert_eq!(port.retention_state(), WorkerRetentionState::Clean);
        }
    }

    #[test]
    fn sync_cli_worker_retains_capacity_until_unconfirmed_stop_confirms() {
        use std::sync::atomic::{AtomicU8, Ordering};

        use symbiote_runtime::WorkerRetentionState;

        struct UnconfirmedSyncRunner {
            clock: Arc<ManualClock>,
            advance_ms: u64,
            state: Arc<AtomicU8>,
        }

        impl ProcessRunner for UnconfirmedSyncRunner {
            fn run(&mut self, _spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
                Err(ProcessError::UnconfirmedTermination("EPERM".to_owned()))
            }

            fn run_with_stop_handle(
                &mut self,
                _spec: &CommandSpec,
                _timeout: Option<CliTimeoutSecs>,
                _budget_ms: Option<u64>,
                _cancelled: Option<&std::sync::atomic::AtomicBool>,
            ) -> Result<Option<ProcessOutput>, crate::runner::ProcessFailure> {
                if self.advance_ms > 0 {
                    let _ = self.clock.advance_millis(self.advance_ms);
                }
                Err(crate::runner::ProcessFailure::with_unconfirmed_stop(
                    ProcessError::UnconfirmedTermination("EPERM".to_owned()),
                    crate::runner::BoxedSpawnedProcess::new(Box::new(GatedUnconfirmedHandle(
                        Arc::clone(&self.state),
                    ))),
                ))
            }
        }

        let clock = Arc::new(ManualClock::new());
        let state = Arc::new(AtomicU8::new(0));
        let runner = UnconfirmedSyncRunner {
            clock: Arc::clone(&clock),
            advance_ms: 5_000,
            state: Arc::clone(&state),
        };
        let mut sync_port = CliWorkerPort::with_clock(
            CliProviderConfig::agy().with_timeout_secs(CliTimeoutSecs::const_new::<2>()),
            runner,
            Arc::clone(&clock),
            Vec::new(),
        );
        let job = JobId::const_new::<1>();
        assert_eq!(
            sync_port.dispatch(make_job(job, CapabilityId::const_new::<1>(), vec![])),
            Ok(())
        );
        assert_eq!(sync_port.poll_report(), Some(WorkerReport::Started { job }));
        assert_eq!(sync_port.poll_report(), None);
        assert_eq!(sync_port.job_ownership(job), WorkerJobOwnership::Owned);
        assert_eq!(sync_port.retention_state(), WorkerRetentionState::RetainingWork);
        sync_port.send_cancel(job, CancelSignal::FenceRetired);
        assert_eq!(sync_port.poll_report(), None);
        state.store(1, Ordering::Release);
        assert_eq!(sync_port.poll_report(), None);
        assert_eq!(sync_port.job_ownership(job), WorkerJobOwnership::Owned);

        state.store(2, Ordering::Release);
        assert_eq!(
            sync_port.poll_report(),
            Some(WorkerReport::Failed { job, reason: FailureKind::TimedOut })
        );
        assert_eq!(sync_port.job_ownership(job), WorkerJobOwnership::Unknown);
        assert_eq!(sync_port.retention_state(), WorkerRetentionState::Clean);

        // Non-expired UnconfirmedTermination (e.g., init cleanup failure) reports CapabilityError.
        let state_init = Arc::new(AtomicU8::new(0));
        let clock_init = Arc::new(ManualClock::at_epoch(
            MonotonicInstant::ZERO,
            symbiote_kernel::EpochMillis::from_millis(1_000),
        ));
        let mut init_port = CliWorkerPort::with_clock(
            CliProviderConfig::agy().with_timeout_secs(CliTimeoutSecs::const_new::<2>()),
            UnconfirmedSyncRunner {
                clock: Arc::clone(&clock_init),
                advance_ms: 0,
                state: Arc::clone(&state_init),
            },
            Arc::clone(&clock_init),
            Vec::new(),
        );
        let job2 = JobId::const_new::<2>();
        let mut dispatched2 = make_job(job2, CapabilityId::const_new::<1>(), vec![]);
        dispatched2.deadline_epoch_ms = Some(symbiote_kernel::EpochMillis::from_millis(3_000));
        assert_eq!(init_port.dispatch(dispatched2), Ok(()));
        assert_eq!(init_port.poll_report(), Some(WorkerReport::Started { job: job2 }));
        assert_eq!(init_port.poll_report(), None);
        state_init.store(2, Ordering::Release);
        assert_eq!(
            init_port.poll_report(),
            Some(WorkerReport::Failed { job: job2, reason: FailureKind::CapabilityError })
        );
        assert_eq!(init_port.retention_state(), WorkerRetentionState::Clean);
    }

    #[test]
    fn sync_cli_worker_retains_live_stop_handle_for_non_unconfirmed_error() {
        use std::sync::atomic::{AtomicU8, Ordering};

        use symbiote_runtime::WorkerRetentionState;

        struct IoPipeWithHandleRunner {
            state: Arc<AtomicU8>,
            terminal_unconfirmed: bool,
        }

        impl ProcessRunner for IoPipeWithHandleRunner {
            fn run(&mut self, _spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
                Err(ProcessError::IoFailed("pipe".to_owned()))
            }

            fn run_with_stop_handle(
                &mut self,
                _spec: &CommandSpec,
                _timeout: Option<CliTimeoutSecs>,
                _budget_ms: Option<u64>,
                _cancelled: Option<&std::sync::atomic::AtomicBool>,
            ) -> Result<Option<ProcessOutput>, crate::runner::ProcessFailure> {
                if self.terminal_unconfirmed {
                    Err(crate::runner::ProcessFailure::Terminal(
                        ProcessError::UnconfirmedTermination("direct terminal".to_owned()),
                    ))
                } else {
                    Err(crate::runner::ProcessFailure::with_unconfirmed_stop(
                        ProcessError::IoFailed("pipe".to_owned()),
                        crate::runner::BoxedSpawnedProcess::new(Box::new(GatedUnconfirmedHandle(
                            Arc::clone(&self.state),
                        ))),
                    ))
                }
            }
        }

        let sync_state = Arc::new(AtomicU8::new(0));
        let mut sync_port = CliWorkerPort::new(
            CliProviderConfig::agy(),
            IoPipeWithHandleRunner { state: Arc::clone(&sync_state), terminal_unconfirmed: false },
            Vec::new(),
        );
        let sync_job = JobId::const_new::<10>();
        assert_eq!(
            sync_port.dispatch(make_job(sync_job, CapabilityId::const_new::<1>(), vec![])),
            Ok(())
        );
        assert_eq!(sync_port.poll_report(), Some(WorkerReport::Started { job: sync_job }));
        assert_eq!(sync_port.poll_report(), None);
        assert_eq!(sync_port.job_ownership(sync_job), WorkerJobOwnership::Owned);
        assert_eq!(sync_port.retention_state(), WorkerRetentionState::RetainingWork);
        sync_state.store(2, Ordering::Release);
        assert_eq!(
            sync_port.poll_report(),
            Some(WorkerReport::Failed { job: sync_job, reason: FailureKind::CapabilityError })
        );
        assert_eq!(sync_port.job_ownership(sync_job), WorkerJobOwnership::Unknown);
        assert_eq!(sync_port.retention_state(), WorkerRetentionState::Clean);

        let mut conservative_sync = CliWorkerPort::new(
            CliProviderConfig::agy(),
            IoPipeWithHandleRunner {
                state: Arc::new(AtomicU8::new(0)),
                terminal_unconfirmed: true,
            },
            Vec::new(),
        );
        let direct_job = JobId::const_new::<11>();
        assert_eq!(
            conservative_sync.dispatch(make_job(
                direct_job,
                CapabilityId::const_new::<1>(),
                vec![]
            )),
            Ok(())
        );
        assert_eq!(
            conservative_sync.poll_report(),
            Some(WorkerReport::Started { job: direct_job })
        );
        assert_eq!(conservative_sync.poll_report(), None);
        assert_eq!(conservative_sync.job_ownership(direct_job), WorkerJobOwnership::Owned);
        assert_eq!(conservative_sync.retention_state(), WorkerRetentionState::RetainingWork);
    }
}

struct GatedUnconfirmedHandle(Arc<std::sync::atomic::AtomicU8>);

impl SpawnedProcess for GatedUnconfirmedHandle {
    fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
        Ok(None)
    }

    fn kill(&mut self) -> Result<(), ProcessError> {
        Err(ProcessError::IoFailed("EPERM".to_owned()))
    }

    fn poll_stop_status(&mut self) -> crate::runner::ProcessStopStatus {
        match self.0.load(std::sync::atomic::Ordering::Acquire) {
            0 => crate::runner::ProcessStopStatus::StillRunning,
            1 => crate::runner::ProcessStopStatus::Inconclusive,
            _ => crate::runner::ProcessStopStatus::ConfirmedStopped(
                crate::runner::ConfirmedTermination::from_reaped_group(
                    crate::runner::ContainmentTier::ProcessGroupOnly,
                    crate::runner::SessionEscapeStatus::UnverifiedProcessGroupOnly,
                ),
            ),
        }
    }
}

pub(super) mod concurrent_cli_worker_port {
    use super::*;

    #[derive(Clone)]
    struct BarrierCliRunner {
        barrier: Arc<Barrier>,
        gate_rx: Arc<Mutex<Option<std::sync::mpsc::Receiver<()>>>>,
    }

    impl ProcessRunner for BarrierCliRunner {
        fn run(&mut self, spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
            let _ = self.barrier.wait();
            if let Ok(guard) = self.gate_rx.lock()
                && let Some(rx) = guard.as_ref()
            {
                let _ = rx.recv();
            }
            let tag = if spec.stdin.contains("CapabilityId: 1") { "job-1" } else { "job-2" };
            Ok(ProcessOutput::new(
                ProcessExit::SUCCESS,
                format!(
                    "{{\"type\":\"item.completed\",\"item\":{{\"type\":\"agent_message\",\"text\":\"{{\\\"outcome\\\":1,\\\"context_delta\\\":[\\\"{tag}\\\"]}}\"}}}}"
                ),
                String::new(),
            ))
        }
    }

    #[derive(Debug)]
    struct ScriptedHandle {
        ready: Option<Result<ProcessOutput, ProcessError>>,
        killed: Arc<std::sync::atomic::AtomicBool>,
        kill_results: VecDeque<Result<(), ProcessError>>,
    }

    impl ScriptedHandle {
        fn new(
            ready: Option<Result<ProcessOutput, ProcessError>>,
            killed: Arc<std::sync::atomic::AtomicBool>,
        ) -> Self {
            Self { ready, killed, kill_results: VecDeque::new() }
        }
    }

    impl SpawnedProcess for ScriptedHandle {
        fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
            match self.ready.take() {
                Some(res) => res.map(Some),
                None => Ok(None),
            }
        }

        fn kill(&mut self) -> Result<(), ProcessError> {
            if let Some(res) = self.kill_results.pop_front() {
                if res.is_ok() {
                    self.killed.store(true, std::sync::atomic::Ordering::Release);
                }
                return res;
            }
            self.killed.store(true, std::sync::atomic::Ordering::Release);
            Ok(())
        }

        fn poll_stop_status(&mut self) -> crate::runner::ProcessStopStatus {
            match self.try_wait() {
                Ok(Some(output)) => crate::runner::ProcessStopStatus::confirmed_with_output(output),
                Ok(None) => crate::runner::ProcessStopStatus::StillRunning,
                Err(_) => crate::runner::ProcessStopStatus::Inconclusive,
            }
        }
    }

    #[derive(Debug, Default)]
    struct ScriptedSpawner {
        next: VecDeque<Result<ScriptedHandle, ProcessError>>,
    }

    impl ProcessSpawner for ScriptedSpawner {
        type Handle = ScriptedHandle;

        fn spawn(&mut self, _spec: &CommandSpec) -> Result<Self::Handle, ProcessError> {
            self.next.pop_front().unwrap_or(Err(ProcessError::NoScriptedResponse))
        }
    }

    // A start or poll failed and the worker is still waiting for the program to stop.
    fn interrupt_during_stop(
        mut worker: impl WorkerPort<String>,
        job: JobId,
        confirmation: Option<&std::sync::atomic::AtomicU8>,
    ) -> Vec<WorkerReport<String>> {
        use std::sync::atomic::Ordering;

        if let Some(state) = confirmation {
            state.store(0, Ordering::Release);
        }
        assert_eq!(worker.dispatch(make_job(job, CapabilityId::const_new::<1>(), vec![])), Ok(()));
        assert_eq!(worker.poll_report(), Some(WorkerReport::Started { job }));
        assert_eq!(worker.poll_report(), None);

        worker.send_cancel(job, CancelSignal::Interrupted);

        if let Some(state) = confirmation {
            assert_eq!(worker.poll_report(), None);
            assert_eq!(worker.job_ownership(job), WorkerJobOwnership::Owned);
            state.store(2, Ordering::Release);
        }
        core::iter::from_fn(|| worker.poll_report()).collect()
    }

    fn scripted_worker(
        config: CliProviderConfig,
        handle: ScriptedHandle,
    ) -> ConcurrentCliWorkerPort<ScriptedSpawner, ManualClock> {
        let spawner = ScriptedSpawner { next: [Ok(handle)].into() };
        ConcurrentCliWorkerPort::with_clock(config, spawner, ManualClock::new(), Vec::new())
    }

    fn check_not_done_at_interruption(job: JobId) {
        for (elapsed, expected) in [
            (0, WorkerReport::NotDone { job }),
            (1_000, WorkerReport::Failed { job, reason: FailureKind::TimedOut }),
        ] {
            let output = ProcessOutput::new(
                ProcessExit::SUCCESS,
                r#"{"status":"SUCCESS","structured_output":{"outcome":2,"context_delta":[]}}"#,
                "",
            );
            let mut handle = ScriptedHandle::new(Some(Ok(output)), Arc::default());
            handle.kill_results.push_back(Err(ProcessError::NoScriptedResponse));
            let config =
                CliProviderConfig::agy().with_timeout_secs(CliTimeoutSecs::const_new::<1>());
            let mut worker = scripted_worker(config, handle);
            let task = make_job(job, CapabilityId::const_new::<2>(), vec![]);
            let route =
                CliTaskRoute::new(None, None).with_answer_rule(crate::AnswerRule::DoneOrNotDone);
            assert_eq!(
                worker
                    .task_router_mut()
                    .insert(TaskRouteKey::for_job(&task), TaskRoute::Cli(route)),
                Ok(None)
            );
            worker.dispatch(task).expect("dispatch");
            assert_eq!(worker.poll_report(), Some(WorkerReport::Started { job }));

            worker.send_cancel(job, CancelSignal::Interrupted);
            let _ = worker.clock().advance_millis(elapsed);

            assert_eq!(worker.poll_report(), Some(expected));
            assert_eq!(worker.poll_report(), None);
        }
    }

    pub(crate) fn check_interruption(job: JobId, retries: usize) {
        use crate::CliExecutionMode::{ReadOnly, WorkspaceWrite};
        use symbiote_kernel::{RetrySafetyEvidence, RetryWitnessId};

        fn interrupt(
            port: &mut impl WorkerPort<String>,
            job: JobId,
            retries: usize,
        ) -> Vec<WorkerReport<String>> {
            assert_eq!(
                port.dispatch(make_job(job, CapabilityId::const_new::<1>(), vec![])),
                Ok(())
            );
            assert_eq!(port.poll_report(), Some(WorkerReport::Started { job }));

            port.send_cancel(job, CancelSignal::Interrupted);

            for _ in 1..retries {
                assert_eq!(port.poll_report(), None);
                assert_eq!(port.job_ownership(job), WorkerJobOwnership::Owned);
            }
            core::iter::from_fn(|| port.poll_report()).collect()
        }

        check_not_done_at_interruption(job);
        for mode in [ReadOnly, WorkspaceWrite] {
            let config = CliProviderConfig::agy().with_execution_mode(mode);
            let mut expected = vec![WorkerReport::InDoubt { job }];
            if mode == ReadOnly {
                expected.push(WorkerReport::RetryEvidence {
                    job,
                    evidence: RetrySafetyEvidence::typed_semantics(RetryWitnessId::from(job)),
                });
            }
            let mut pending = CliWorkerPort::new(config.clone(), FakeProcessRunner::new(), vec![]);
            assert_eq!(interrupt(&mut pending, job, 0), expected);
            assert_eq!(pending.runner().recorded(), []);
            assert_eq!(pending.failure_diagnostic(job), None);

            let router = CapabilityTaskRouter::new()
                .with_unrouted_policy(crate::UnroutedJobPolicy::FailClosed);
            let mut refused = CliWorkerPort::new(config.clone(), FakeProcessRunner::new(), vec![])
                .with_task_router(router);
            assert_eq!(interrupt(&mut refused, job, 0), expected);
            assert_eq!(refused.runner().recorded(), []);

            let failed = [WorkerReport::Failed { job, reason: FailureKind::CapabilityError }];
            let state = Arc::new(std::sync::atomic::AtomicU8::new(0));
            let failure = || LateFailure {
                clock: Arc::new(SplitClock::default()),
                wall: false,
                state: Arc::clone(&state),
            };
            let sync = CliWorkerPort::new(config.clone(), failure(), vec![]);
            let concurrent = ConcurrentCliWorkerPort::new(config.clone(), failure(), vec![]);
            assert_eq!(interrupt_during_stop(sync, job, Some(&state)), failed);
            assert_eq!(interrupt_during_stop(concurrent, job, Some(&state)), failed);

            let mut handle =
                ScriptedHandle::new(Some(Err(ProcessError::RunnerPanicked)), Arc::default());
            handle.kill_results.push_back(Err(ProcessError::RunnerPanicked));
            let stopping = scripted_worker(config.clone(), handle);
            assert_eq!(interrupt_during_stop(stopping, job, None), failed);

            for output in [
                None,
                Some(ProcessOutput::new(ProcessExit::SUCCESS, "{", "")),
                Some(matrix_ok_output()),
            ] {
                let valid = output == Some(matrix_ok_output());
                let retries = if output.is_some() { retries.min(1) } else { retries };
                let mut handle = ScriptedHandle::new(output.map(Ok), Arc::default());
                handle.kill_results =
                    std::iter::repeat_n(Err(ProcessError::RunnerPanicked), retries).collect();
                let mut live = scripted_worker(config.clone(), handle);
                let reports = interrupt(&mut live, job, retries);
                if valid {
                    assert_eq!(
                        reports,
                        [WorkerReport::Succeeded {
                            job,
                            outcome: GuardTag::const_new::<1>(),
                            context_delta: vec!["ok".to_owned()],
                            expansion: None,
                        }]
                    );
                } else {
                    assert_eq!(reports, expected);
                }
                assert_eq!(live.in_flight_count(), 0);
                assert_eq!(live.failure_diagnostic(job), None);
                assert!(live.completed_job_telemetry(job).is_some());
            }
        }
    }

    /// Bound to `spec/features/adapter-cli.feature` (`@ACLI-28`).
    #[test]
    fn interruption_preserves_success_and_only_read_only_retries() {
        check_interruption(JobId::const_new::<7>(), 0);
        check_interruption(JobId::const_new::<8>(), 3);
    }

    pub(crate) fn check_stop_error(last: ProcessError, expected: &str) {
        let mut handle = ScriptedHandle::new(None, Arc::default());
        handle.kill_results = std::iter::repeat_n(
            Err(ProcessError::IoFailed("private provider text".to_owned())),
            usize::from(MAX_STOPPING_KILL_ATTEMPTS),
        )
        .collect();
        handle.kill_results.push_back(Err(last));
        let mut worker = ConcurrentCliWorkerPort::with_clock(
            CliProviderConfig::agy(),
            ScriptedSpawner { next: [Ok(handle)].into() },
            ManualClock::new(),
            Vec::new(),
        );
        let job = JobId::const_new::<1>();
        assert_eq!(worker.unconfirmed_stop(job), None);
        assert_eq!(worker.dispatch(make_job(job, CapabilityId::const_new::<1>(), vec![])), Ok(()));
        assert_eq!(worker.poll_report(), Some(WorkerReport::Started { job }));
        worker.send_cancel(job, CancelSignal::FenceRetired);
        for _ in 0..MAX_STOPPING_KILL_ATTEMPTS {
            assert_eq!(worker.unconfirmed_stop(job), None);
            assert_eq!(worker.poll_report(), None);
        }
        let stop = worker.unconfirmed_stop(job).expect("retries exhausted");
        assert_eq!(stop.reason.class(), CliFailureClass::Cancelled);
        assert_eq!(stop.last_error, expected);
        assert!(!stop.answer_held);
        assert_eq!(worker.in_flight_count(), 1);
    }

    #[test]
    fn unconfirmed_stop_reports_only_recognized_system_errors() {
        let denied = std::io::Error::from_raw_os_error(1).to_string();
        check_stop_error(ProcessError::IoFailed(denied.clone()), &denied);
        let fixed = "process group kill not permitted";
        check_stop_error(ProcessError::IoFailed(fixed.to_owned()), fixed);
        for raw in ["secret\n", "secret)", "secret (os error x)", "secret (os error 1)"] {
            check_stop_error(ProcessError::IoFailed(raw.to_owned()), "process stop I/O failed");
        }
        check_stop_error(ProcessError::RunnerPanicked, "process runner panicked");
    }

    fn poll_next_report<W: WorkerPort<String>>(
        port: &mut W,
        timeout: Duration,
    ) -> Option<WorkerReport<String>> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(report) = port.poll_report() {
                return Some(report);
            }
            if Instant::now() >= deadline {
                return None;
            }
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn exposes_accessors_and_rejects_duplicate_in_flight_job_id() {
        let killed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut spawner = ScriptedSpawner::default();
        spawner.next.push_back(Ok(ScriptedHandle::new(None, Arc::clone(&killed))));

        let mut port = ConcurrentCliWorkerPort::new(CliProviderConfig::agy(), spawner, Vec::new());
        assert_eq!(port.config().provider, CliProviderKind::Agy);
        assert_eq!(port.catalog_ids(), &[]);
        assert_eq!(port.task_router().len(), 0);
        assert_eq!(port.task_router_mut().len(), 0);
        assert_eq!(port.in_flight_count(), 0);
        let _ = port.spawner();
        let _ = port.spawner_mut();

        if let Ok(pid) = PatternId::try_new("core/async".to_owned()) {
            port.set_catalog_ids(vec![pid.clone()]);
            assert_eq!(port.catalog_ids(), &[pid]);
        }

        let job = make_job(JobId::const_new::<1>(), CapabilityId::const_new::<1>(), vec![]);
        assert_eq!(port.dispatch(job.clone()), Ok(()));
        assert_eq!(port.in_flight_count(), 1);
        assert!(matches!(port.dispatch(job), Err(WorkerError::DispatchRejected(_))));

        with_cancel_event(|cancel_event| {
            // Cancel unknown job is a no-op.
            port.send_cancel(JobId::const_new::<99>(), CancelSignal::Requested(cancel_event));
            assert!(!killed.load(std::sync::atomic::Ordering::Acquire));

            // Cancel active job calls kill() and duplicate cancel is a no-op.
            port.send_cancel(JobId::const_new::<1>(), CancelSignal::Requested(cancel_event));
            port.send_cancel(JobId::const_new::<1>(), CancelSignal::Requested(cancel_event));
            assert!(killed.load(std::sync::atomic::Ordering::Acquire));
            assert_eq!(port.in_flight_count(), 0);

            assert_eq!(
                port.poll_report(),
                Some(WorkerReport::Started { job: JobId::const_new::<1>() })
            );
            assert_eq!(
                port.poll_report(),
                Some(WorkerReport::CancelAcknowledged {
                    job: JobId::const_new::<1>(),
                    cancel_event,
                })
            );
            assert_eq!(
                port.poll_report(),
                Some(WorkerReport::Failed {
                    job: JobId::const_new::<1>(),
                    reason: FailureKind::Cancelled,
                })
            );
            assert_eq!(port.poll_report(), None);
            assert_eq!(
                port.failure_diagnostic(JobId::const_new::<1>()).map(CliFailureDiagnostic::class),
                Some(CliFailureClass::Cancelled)
            );
        });
    }

    #[test]
    fn completes_jobs_out_of_order_and_cancels_remaining_in_flight_job() {
        let mut spawner = ScriptedSpawner::default();
        let killed_1 = Arc::new(std::sync::atomic::AtomicBool::new(false));
        spawner.next.push_back(Ok(ScriptedHandle::new(None, Arc::clone(&killed_1))));
        spawner.next.push_back(Ok(ScriptedHandle::new(
            Some(Ok(ProcessOutput::new(
                ProcessExit::SUCCESS,
                r#"{"status":"SUCCESS","response":"{\"outcome\":1,\"context_delta\":[\"second-first\"]}"}"#,
                String::new(),
            ))),
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
        )));

        let mut port = ConcurrentCliWorkerPort::new(CliProviderConfig::agy(), spawner, Vec::new());

        assert_eq!(
            port.dispatch(make_job(
                JobId::const_new::<1>(),
                CapabilityId::const_new::<1>(),
                vec![]
            )),
            Ok(())
        );
        assert_eq!(
            port.dispatch(make_job(
                JobId::const_new::<2>(),
                CapabilityId::const_new::<1>(),
                vec![]
            )),
            Ok(())
        );
        assert_eq!(
            port.poll_report(),
            Some(WorkerReport::Started { job: JobId::const_new::<1>() })
        );
        assert_eq!(
            port.poll_report(),
            Some(WorkerReport::Started { job: JobId::const_new::<2>() })
        );
        assert_eq!(
            port.poll_report(),
            Some(WorkerReport::Succeeded {
                job: JobId::const_new::<2>(),
                outcome: GuardTag::const_new::<1>(),
                context_delta: vec!["second-first".to_owned()],
                expansion: None,
            })
        );
        assert_eq!(port.poll_report(), None);

        with_cancel_event(|cancel_event| {
            port.send_cancel(JobId::const_new::<1>(), CancelSignal::Requested(cancel_event));
            assert!(killed_1.load(std::sync::atomic::Ordering::Acquire));
            assert_eq!(
                port.poll_report(),
                Some(WorkerReport::CancelAcknowledged {
                    job: JobId::const_new::<1>(),
                    cancel_event,
                })
            );
            assert_eq!(
                port.poll_report(),
                Some(WorkerReport::Failed {
                    job: JobId::const_new::<1>(),
                    reason: FailureKind::Cancelled,
                })
            );
        });
        assert_eq!(port.poll_report(), None);
        assert_eq!(
            port.failure_diagnostic(JobId::const_new::<1>()).map(CliFailureDiagnostic::class),
            Some(CliFailureClass::Cancelled)
        );
    }

    #[test]
    fn handles_spawn_error_poll_error_and_synthetic_route() {
        let mut spawner = ScriptedSpawner::default();
        spawner.next.push_back(Err(ProcessError::SpawnFailed {
            program: "agy".to_owned(),
            detail: "missing".to_owned(),
        }));
        spawner.next.push_back(Ok(ScriptedHandle::new(
            Some(Err(ProcessError::IoFailed("pipe broken".to_owned()))),
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
        )));

        let mut router = CapabilityTaskRouter::new();
        assert_eq!(
            router.insert(
                TaskRouteKey::root(
                    TransitionId::const_new::<1>(),
                    CapabilityId::const_new::<50>(),
                ),
                TaskRoute::Synthetic(SyntheticOutcome::empty(GuardTag::const_new::<2>())),
            ),
            Ok(None)
        );

        let mut port = ConcurrentCliWorkerPort::new(CliProviderConfig::agy(), spawner, Vec::new())
            .with_task_router(router);

        // Job 3 fails during spawn: emits Failed directly without a spurious Started report.
        assert_eq!(
            port.dispatch(make_job(
                JobId::const_new::<3>(),
                CapabilityId::const_new::<1>(),
                vec![]
            )),
            Ok(())
        );
        assert_eq!(
            port.poll_report(),
            Some(WorkerReport::Failed {
                job: JobId::const_new::<3>(),
                reason: FailureKind::CapabilityError,
            })
        );
        for (job_id, cap_id) in [
            (JobId::const_new::<4>(), CapabilityId::const_new::<1>()),
            (JobId::const_new::<5>(), CapabilityId::const_new::<50>()),
        ] {
            assert_eq!(port.dispatch(make_job(job_id, cap_id, vec![])), Ok(()));
            assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: job_id }));
        }
        assert_eq!(
            port.poll_report(),
            Some(WorkerReport::Failed {
                job: JobId::const_new::<4>(),
                reason: FailureKind::CapabilityError,
            })
        );
        assert_eq!(
            port.poll_report(),
            Some(WorkerReport::Succeeded {
                job: JobId::const_new::<5>(),
                outcome: GuardTag::const_new::<2>(),
                context_delta: Vec::new(),
                expansion: None,
            })
        );
        assert_eq!(port.poll_report(), None);
        assert_eq!(
            port.failure_diagnostic(JobId::const_new::<3>()).map(CliFailureDiagnostic::class),
            Some(CliFailureClass::SpawnFailed)
        );
        assert_eq!(
            port.failure_diagnostic(JobId::const_new::<4>()).map(CliFailureDiagnostic::class),
            Some(CliFailureClass::PollFailed)
        );
        assert_eq!(port.failure_diagnostic(JobId::const_new::<5>()), None);
    }

    #[test]
    fn classifies_process_errors_identically_across_sync_threaded_and_spawner_ports() {
        let errors = [
            (
                JobId::const_new::<1>(),
                ProcessError::SpawnFailed {
                    program: "codex".to_owned(),
                    detail: "missing sk-spawn-secret".to_owned(),
                },
                CliFailureClass::SpawnFailed,
            ),
            (
                JobId::const_new::<2>(),
                ProcessError::IoFailed("broken pipe Bearer sk-io-secret".to_owned()),
                CliFailureClass::PollFailed,
            ),
            (
                JobId::const_new::<3>(),
                ProcessError::NoScriptedResponse,
                CliFailureClass::PollFailed,
            ),
            (JobId::const_new::<5>(), ProcessError::TooManyOrphans, CliFailureClass::SpawnFailed),
            (
                JobId::const_new::<4>(),
                ProcessError::IncompleteOutput("stdout".to_owned()),
                CliFailureClass::PollFailed,
            ),
        ];
        let panicked = crate::worker::diagnostic_from_process_error(&ProcessError::RunnerPanicked);
        assert_eq!(panicked.summary(), "process runner panicked");

        let mut sync_runner = FakeProcessRunner::new();
        let mut threaded_runner = FakeProcessRunner::new();
        let mut direct_spawner = ScriptedSpawner::default();
        for (_, err, _) in &errors {
            sync_runner.push_error(err.clone());
            threaded_runner.push_error(err.clone());
            direct_spawner.next.push_back(Err(err.clone()));
        }

        let mut sync_port = CliWorkerPort::new(CliProviderConfig::codex(), sync_runner, Vec::new());
        let mut threaded_port = ConcurrentCliWorkerPort::from_runner(
            CliProviderConfig::codex(),
            threaded_runner,
            Vec::new(),
        );
        let mut spawner_port =
            ConcurrentCliWorkerPort::new(CliProviderConfig::codex(), direct_spawner, Vec::new());

        for (job_id, err, expected_class) in &errors {
            let job = make_job(*job_id, CapabilityId::const_new::<1>(), vec![]);

            assert_eq!(sync_port.dispatch(job.clone()), Ok(()));
            assert_eq!(sync_port.poll_report(), Some(WorkerReport::Started { job: *job_id }));
            assert_eq!(
                sync_port.poll_report(),
                Some(WorkerReport::Failed { job: *job_id, reason: FailureKind::CapabilityError })
            );

            assert_eq!(threaded_port.dispatch(job.clone()), Ok(()));
            assert_eq!(threaded_port.poll_report(), Some(WorkerReport::Started { job: *job_id }));
            assert_eq!(
                poll_next_report(&mut threaded_port, Duration::from_secs(5)),
                Some(WorkerReport::Failed { job: *job_id, reason: FailureKind::CapabilityError })
            );

            assert_eq!(spawner_port.dispatch(job), Ok(()));
            assert_eq!(
                spawner_port.poll_report(),
                Some(WorkerReport::Failed { job: *job_id, reason: FailureKind::CapabilityError })
            );

            let sync_diag = sync_port.failure_diagnostic(*job_id);
            let threaded_diag = threaded_port.failure_diagnostic(*job_id);
            let spawner_diag = spawner_port.failure_diagnostic(*job_id);
            assert_eq!(sync_diag.map(CliFailureDiagnostic::class), Some(*expected_class));
            let detail = match err {
                ProcessError::IncompleteOutput(_) => Some("process output is incomplete"),
                ProcessError::TooManyOrphans => Some(
                    "no process was started: too many earlier ones can't be confirmed as stopped",
                ),
                _ => None,
            };
            let shown = sync_diag.and_then(CliFailureDiagnostic::detail);
            assert_eq!(shown.map(CliFailureSummary::as_str), detail);
            assert_eq!(
                sync_diag.map(CliFailureDiagnostic::summary),
                Some(detail.unwrap_or(expected_class.default_summary()))
            );
            assert!(sync_diag.is_some_and(|d| {
                !d.summary().contains("sk-spawn-secret") && !d.summary().contains("sk-io-secret")
            }));
            assert_eq!(sync_diag, threaded_diag);
            assert_eq!(sync_diag, spawner_diag);
        }
    }

    #[test]
    fn executes_two_barrier_synchronized_jobs_concurrently_without_blocking_poll() {
        let barrier = Arc::new(Barrier::new(2));
        let (gate_tx, gate_rx) = std::sync::mpsc::channel::<()>();
        let runner = BarrierCliRunner { barrier, gate_rx: Arc::new(Mutex::new(Some(gate_rx))) };

        let mut port =
            ConcurrentCliWorkerPort::from_runner(CliProviderConfig::codex(), runner, Vec::new());

        assert_eq!(
            port.dispatch(make_job(
                JobId::const_new::<1>(),
                CapabilityId::const_new::<1>(),
                vec![]
            )),
            Ok(())
        );
        assert_eq!(
            port.dispatch(make_job(
                JobId::const_new::<2>(),
                CapabilityId::const_new::<2>(),
                vec![]
            )),
            Ok(())
        );

        assert_eq!(
            port.poll_report(),
            Some(WorkerReport::Started { job: JobId::const_new::<1>() })
        );
        assert_eq!(
            port.poll_report(),
            Some(WorkerReport::Started { job: JobId::const_new::<2>() })
        );
        assert_eq!(port.in_flight_count(), 2);
        // Non-blocking poll returns None while both jobs remain gated.
        assert_eq!(port.poll_report(), None);

        // Release gate: both threads already met at the 2-party barrier.
        drop(gate_tx);

        let first = poll_next_report(&mut port, Duration::from_secs(5));
        let second = poll_next_report(&mut port, Duration::from_secs(5));
        let mut finished_jobs = Vec::new();
        for report in [first, second] {
            if let Some(WorkerReport::Succeeded { job, outcome, .. }) = report {
                assert_eq!(outcome, GuardTag::const_new::<1>());
                finished_jobs.push(job);
            }
        }
        finished_jobs.sort();
        assert_eq!(finished_jobs, vec![JobId::const_new::<1>(), JobId::const_new::<2>()]);
        assert_eq!(port.in_flight_count(), 0);
        assert_eq!(port.poll_report(), None);
    }

    #[test]
    fn failed_kill_keeps_job_in_flight_and_retries_during_poll_report() {
        let killed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut spawner = ScriptedSpawner::default();
        spawner.next.push_back(Ok(ScriptedHandle {
            ready: None,
            killed: Arc::clone(&killed),
            kill_results: VecDeque::from([
                Err(ProcessError::IoFailed("permission denied".to_owned())),
                Err(ProcessError::IoFailed("still busy".to_owned())),
                Ok(()),
            ]),
        }));

        let mut port = ConcurrentCliWorkerPort::new(CliProviderConfig::agy(), spawner, Vec::new());
        let job_id = JobId::const_new::<7>();
        assert_eq!(port.dispatch(make_job(job_id, CapabilityId::const_new::<1>(), vec![])), Ok(()));
        assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: job_id }));

        with_cancel_event(|cancel_event| {
            // First cancel fails kill(): job remains in flight and no cancellation is emitted.
            port.send_cancel(job_id, CancelSignal::Requested(cancel_event));
            assert!(!killed.load(std::sync::atomic::Ordering::Acquire));
            assert_eq!(port.in_flight_count(), 1);

            // First poll retries kill(), still fails transiently, and keeps job in flight.
            assert_eq!(port.poll_report(), None);
            assert!(!killed.load(std::sync::atomic::Ordering::Acquire));
            assert_eq!(port.in_flight_count(), 1);

            // Next poll retries kill() without another send_cancel(), succeeds, and emits cancellation.
            assert_eq!(
                port.poll_report(),
                Some(WorkerReport::CancelAcknowledged { job: job_id, cancel_event })
            );
            assert!(killed.load(std::sync::atomic::Ordering::Acquire));
            assert_eq!(port.in_flight_count(), 0);
            assert_eq!(
                port.poll_report(),
                Some(WorkerReport::Failed { job: job_id, reason: FailureKind::Cancelled })
            );
            assert_eq!(port.poll_report(), None);
            assert_eq!(
                port.failure_diagnostic(job_id).map(CliFailureDiagnostic::class),
                Some(CliFailureClass::Cancelled)
            );
        });
    }

    #[test]
    fn failed_kill_emits_natural_outcome_when_child_exits_before_retry_succeeds() {
        let killed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut spawner = ScriptedSpawner::default();
        spawner.next.push_back(Ok(ScriptedHandle {
            ready: Some(Ok(ProcessOutput::new(
                ProcessExit::SUCCESS,
                r#"{"status":"SUCCESS","response":"{\"outcome\":1,\"context_delta\":[\"natural\"]}"}"#,
                String::new(),
            ))),
            killed: Arc::clone(&killed),
            kill_results: VecDeque::from([
                Err(ProcessError::IoFailed("EPERM".to_owned())),
                Err(ProcessError::IoFailed("EPERM".to_owned())),
            ]),
        }));

        let mut port = ConcurrentCliWorkerPort::new(CliProviderConfig::agy(), spawner, Vec::new());
        let job_id = JobId::const_new::<8>();
        assert_eq!(port.dispatch(make_job(job_id, CapabilityId::const_new::<1>(), vec![])), Ok(()));
        assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: job_id }));

        with_cancel_event(|cancel_event| {
            port.send_cancel(job_id, CancelSignal::Requested(cancel_event));
            assert_eq!(port.in_flight_count(), 1);
        });

        // Retry kill() still fails, so poll_report() observes natural completion.
        assert_eq!(
            port.poll_report(),
            Some(WorkerReport::Succeeded {
                job: job_id,
                outcome: GuardTag::const_new::<1>(),
                context_delta: vec!["natural".to_owned()],
                expansion: None,
            })
        );
        assert!(!killed.load(std::sync::atomic::Ordering::Acquire));
        assert_eq!(port.in_flight_count(), 0);
        assert_eq!(port.poll_report(), None);
        assert_eq!(port.failure_diagnostic(job_id), None);
    }

    #[test]
    fn failed_kill_plus_poll_io_error_retains_handle_until_termination_confirmed() {
        let killed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut spawner = ScriptedSpawner::default();
        spawner.next.push_back(Ok(ScriptedHandle {
            ready: Some(Err(ProcessError::IoFailed("wait unavailable".to_owned()))),
            killed: Arc::clone(&killed),
            kill_results: VecDeque::from([
                Err(ProcessError::IoFailed("stop refused".to_owned())),
                Err(ProcessError::IoFailed("stop refused again".to_owned())),
                Ok(()),
            ]),
        }));

        let mut port =
            ConcurrentCliWorkerPort::new(CliProviderConfig::codex(), spawner, Vec::new());
        let job_id = JobId::const_new::<9>();
        assert_eq!(port.dispatch(make_job(job_id, CapabilityId::const_new::<1>(), vec![])), Ok(()));
        assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: job_id }));

        // First cancel fails kill(): handle enters Stopping(Cancelled).
        with_cancel_event(|cancel_event| {
            port.send_cancel(job_id, CancelSignal::Requested(cancel_event));
            assert_eq!(port.in_flight_count(), 1);
            assert_eq!(port.job_ownership(job_id), WorkerJobOwnership::Owned);

            // First poll fails kill() AND try_wait() returns IoFailed: MUST NOT emit terminal Failed!
            assert_eq!(port.poll_report(), None);
            assert_eq!(port.in_flight_count(), 1);
            assert_eq!(port.job_ownership(job_id), WorkerJobOwnership::Owned);
            assert_eq!(port.failure_diagnostic(job_id), None);

            // Second poll retries kill(), succeeds, and only then emits CancelAcknowledged + Failed.
            assert_eq!(
                port.poll_report(),
                Some(WorkerReport::CancelAcknowledged { job: job_id, cancel_event })
            );
            assert!(killed.load(std::sync::atomic::Ordering::Acquire));
            assert_eq!(port.in_flight_count(), 0);
            assert_eq!(
                port.poll_report(),
                Some(WorkerReport::Failed { job: job_id, reason: FailureKind::Cancelled })
            );
            assert_eq!(port.poll_report(), None);
            assert_eq!(
                port.failure_diagnostic(job_id).map(CliFailureDiagnostic::class),
                Some(CliFailureClass::Cancelled)
            );
        });
    }

    #[test]
    fn running_poll_io_error_with_failed_kill_retains_handle_until_stop_succeeds() {
        let killed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut spawner = ScriptedSpawner::default();
        spawner.next.push_back(Ok(ScriptedHandle {
            ready: Some(Err(ProcessError::IoFailed("transient wait error".to_owned()))),
            killed: Arc::clone(&killed),
            kill_results: VecDeque::from([
                Err(ProcessError::IoFailed("EPERM".to_owned())),
                Err(ProcessError::IoFailed("EPERM".to_owned())),
                Ok(()),
            ]),
        }));

        let mut port =
            ConcurrentCliWorkerPort::new(CliProviderConfig::codex(), spawner, Vec::new());
        let job_id = JobId::const_new::<10>();
        assert_eq!(port.dispatch(make_job(job_id, CapabilityId::const_new::<1>(), vec![])), Ok(()));
        assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: job_id }));

        // Running try_wait() errors AND cleanup kill() fails: transitions to Stopping(PollFailure).
        assert_eq!(port.poll_report(), None);
        assert_eq!(port.in_flight_count(), 1);
        assert_eq!(port.failure_diagnostic(job_id), None);

        // Next poll still fails kill(): stays in flight.
        assert_eq!(port.poll_report(), None);
        assert_eq!(port.in_flight_count(), 1);

        // Third poll succeeds kill(): now confirms termination and emits Failed(PollFailed).
        assert_eq!(
            port.poll_report(),
            Some(WorkerReport::Failed { job: job_id, reason: FailureKind::CapabilityError })
        );
        assert!(killed.load(std::sync::atomic::Ordering::Acquire));
        assert_eq!(port.in_flight_count(), 0);
        assert_eq!(
            port.failure_diagnostic(job_id).map(CliFailureDiagnostic::class),
            Some(CliFailureClass::PollFailed)
        );
    }

    #[test]
    fn stopping_poll_failure_preserves_failure_even_when_late_output_arrives() {
        struct PollErrorThenLateSuccessHandle {
            polls: VecDeque<Result<Option<ProcessOutput>, ProcessError>>,
        }

        impl SpawnedProcess for PollErrorThenLateSuccessHandle {
            fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
                self.polls.pop_front().unwrap_or(Ok(None))
            }

            fn kill(&mut self) -> Result<(), ProcessError> {
                Err(ProcessError::IoFailed("EPERM".to_owned()))
            }

            fn poll_stop_status(&mut self) -> crate::runner::ProcessStopStatus {
                match self.try_wait() {
                    Ok(Some(output)) => {
                        crate::runner::ProcessStopStatus::confirmed_with_output(output)
                    }
                    Ok(None) => crate::runner::ProcessStopStatus::StillRunning,
                    Err(_) => crate::runner::ProcessStopStatus::Inconclusive,
                }
            }
        }

        struct SingleHandleSpawner(Option<PollErrorThenLateSuccessHandle>);

        impl ProcessSpawner for SingleHandleSpawner {
            type Handle = PollErrorThenLateSuccessHandle;

            fn spawn(&mut self, _spec: &CommandSpec) -> Result<Self::Handle, ProcessError> {
                self.0.take().ok_or(ProcessError::NoScriptedResponse)
            }
        }

        let handle = PollErrorThenLateSuccessHandle {
            polls: VecDeque::from([
                Err(ProcessError::IoFailed("stream exceeded byte limit".to_owned())),
                Ok(Some(ProcessOutput::new(
                    ProcessExit::SUCCESS,
                    r#"{"status":"SUCCESS","response":"{\"outcome\":1,\"context_delta\":[\"late\"]}"}"#,
                    String::new(),
                ))),
            ]),
        };
        let mut port = ConcurrentCliWorkerPort::new(
            CliProviderConfig::agy(),
            SingleHandleSpawner(Some(handle)),
            Vec::new(),
        );
        let job_id = JobId::const_new::<19>();
        assert_eq!(port.dispatch(make_job(job_id, CapabilityId::const_new::<1>(), vec![])), Ok(()));
        assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: job_id }));

        // First poll hits IoFailed and kill() fails -> Stopping(PollFailure).
        assert_eq!(port.poll_report(), None);
        assert_eq!(port.in_flight_count(), 1);

        // Second poll: kill() still fails, late Ok(Some(output)) arrives,
        // MUST preserve PollFailure rather than returning Succeeded.
        assert_eq!(
            port.poll_report(),
            Some(WorkerReport::Failed { job: job_id, reason: FailureKind::CapabilityError })
        );
        assert_eq!(port.in_flight_count(), 0);
        assert_eq!(
            port.failure_diagnostic(job_id).map(CliFailureDiagnostic::class),
            Some(CliFailureClass::PollFailed)
        );
    }

    #[test]
    fn send_cancel_does_not_overwrite_stopping_poll_failure_state() {
        struct ScriptedPollFailureHandle {
            polls: VecDeque<Result<Option<ProcessOutput>, ProcessError>>,
            kills: VecDeque<Result<(), ProcessError>>,
        }

        impl SpawnedProcess for ScriptedPollFailureHandle {
            fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
                self.polls.pop_front().unwrap_or(Ok(None))
            }

            fn kill(&mut self) -> Result<(), ProcessError> {
                self.kills.pop_front().unwrap_or(Ok(()))
            }

            fn poll_stop_status(&mut self) -> crate::runner::ProcessStopStatus {
                match self.try_wait() {
                    Ok(Some(output)) => {
                        crate::runner::ProcessStopStatus::confirmed_with_output(output)
                    }
                    Ok(None) => crate::runner::ProcessStopStatus::StillRunning,
                    Err(_) => crate::runner::ProcessStopStatus::Inconclusive,
                }
            }
        }

        struct OneShotSpawner(Option<ScriptedPollFailureHandle>);

        impl ProcessSpawner for OneShotSpawner {
            type Handle = ScriptedPollFailureHandle;

            fn spawn(&mut self, _spec: &CommandSpec) -> Result<Self::Handle, ProcessError> {
                self.0.take().ok_or(ProcessError::NoScriptedResponse)
            }
        }

        // Case 1: send_cancel arrives after Stopping(PollFailure), kill keeps failing,
        // late Ok(Some(output)) arrives -> MUST still emit PollFailure, never Succeeded.
        let handle_late = ScriptedPollFailureHandle {
            polls: VecDeque::from([
                Err(ProcessError::IoFailed("stream exceeded byte limit".to_owned())),
                Ok(Some(ProcessOutput::new(
                    ProcessExit::SUCCESS,
                    r#"{"status":"SUCCESS","response":"{\"outcome\":1,\"context_delta\":[\"late\"]}"}"#,
                    String::new(),
                ))),
            ]),
            kills: VecDeque::from([
                Err(ProcessError::IoFailed("EPERM".to_owned())),
                Err(ProcessError::IoFailed("EPERM".to_owned())),
            ]),
        };
        let mut port_late = ConcurrentCliWorkerPort::new(
            CliProviderConfig::agy(),
            OneShotSpawner(Some(handle_late)),
            Vec::new(),
        );
        let job_late = JobId::const_new::<21>();
        assert_eq!(
            port_late.dispatch(make_job(job_late, CapabilityId::const_new::<1>(), vec![])),
            Ok(())
        );
        assert_eq!(port_late.poll_report(), Some(WorkerReport::Started { job: job_late }));
        assert_eq!(port_late.poll_report(), None);
        with_cancel_event(|ev| port_late.send_cancel(job_late, CancelSignal::Requested(ev)));
        assert_eq!(
            port_late.poll_report(),
            Some(WorkerReport::Failed { job: job_late, reason: FailureKind::CapabilityError })
        );
        assert_eq!(port_late.poll_report(), None);
        assert_eq!(
            port_late.failure_diagnostic(job_late).map(CliFailureDiagnostic::class),
            Some(CliFailureClass::PollFailed)
        );

        // Case 2: send_cancel arrives after Stopping(PollFailure), next poll's kill succeeds
        // -> MUST emit PollFailure, never CancelAcknowledged or Cancelled.
        let handle_kill = ScriptedPollFailureHandle {
            polls: VecDeque::from([Err(ProcessError::IoFailed("pipe error".to_owned()))]),
            kills: VecDeque::from([Err(ProcessError::IoFailed("EPERM".to_owned())), Ok(())]),
        };
        let mut port_kill = ConcurrentCliWorkerPort::new(
            CliProviderConfig::agy(),
            OneShotSpawner(Some(handle_kill)),
            Vec::new(),
        );
        let job_kill = JobId::const_new::<22>();
        assert_eq!(
            port_kill.dispatch(make_job(job_kill, CapabilityId::const_new::<1>(), vec![])),
            Ok(())
        );
        assert_eq!(port_kill.poll_report(), Some(WorkerReport::Started { job: job_kill }));
        assert_eq!(port_kill.poll_report(), None);
        with_cancel_event(|ev| port_kill.send_cancel(job_kill, CancelSignal::Requested(ev)));
        assert_eq!(
            port_kill.poll_report(),
            Some(WorkerReport::Failed { job: job_kill, reason: FailureKind::CapabilityError })
        );
        assert_eq!(port_kill.poll_report(), None);
        assert_eq!(
            port_kill.failure_diagnostic(job_kill).map(CliFailureDiagnostic::class),
            Some(CliFailureClass::PollFailed)
        );
    }

    #[test]
    fn codex_sync_worker_writes_and_cleans_exclusive_output_schema() {
        struct SchemaInspectingRunner {
            observed_path: Arc<Mutex<Option<std::path::PathBuf>>>,
            observed_schema: Arc<Mutex<Option<serde_json::Value>>>,
        }

        impl ProcessRunner for SchemaInspectingRunner {
            fn run(&mut self, spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
                let schema_path = spec
                    .args
                    .windows(2)
                    .find_map(|pair| (pair[0] == "--output-schema").then(|| pair[1].clone()));
                if let Some(raw_path) = schema_path {
                    let path = std::path::PathBuf::from(raw_path.as_str());
                    if let Ok(text) = std::fs::read_to_string(&path)
                        && let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&text)
                        && let Ok(mut guard) = self.observed_schema.lock()
                    {
                        *guard = Some(parsed);
                    }
                    if let Ok(mut guard) = self.observed_path.lock() {
                        *guard = Some(path);
                    }
                }
                Ok(ProcessOutput::new(
                    ProcessExit::SUCCESS,
                    r#"{"outcome":1,"context_delta":["schema-ok"],"expansion":null}"#,
                    String::new(),
                ))
            }
        }

        let expected_schema = symbiote_provider_contract::provider_response_openai_strict_schema();
        let sync_path = Arc::new(Mutex::new(None));
        let sync_schema = Arc::new(Mutex::new(None));
        let mut sync_port = CliWorkerPort::new(
            CliProviderConfig::codex(),
            SchemaInspectingRunner {
                observed_path: Arc::clone(&sync_path),
                observed_schema: Arc::clone(&sync_schema),
            },
            Vec::new(),
        );
        let job1 = make_job(JobId::const_new::<1>(), CapabilityId::const_new::<1>(), vec![]);
        assert_eq!(sync_port.dispatch(job1), Ok(()));
        assert_eq!(
            sync_port.poll_report(),
            Some(WorkerReport::Started { job: JobId::const_new::<1>() })
        );
        assert!(matches!(sync_port.poll_report(), Some(WorkerReport::Succeeded { .. })));
        assert_eq!(sync_schema.lock().ok().and_then(|g| g.clone()), Some(expected_schema));
        let captured_sync_path = sync_path.lock().ok().and_then(|g| g.clone());
        assert!(captured_sync_path.is_some());
        if let Some(path) = captured_sync_path {
            assert!(!path.exists(), "sync temp schema file must be cleaned up");
            assert!(
                path.parent().is_some_and(|dir| !dir.exists()),
                "sync temp schema directory must be cleaned up"
            );
        }
    }

    #[test]
    fn codex_concurrent_worker_retains_output_schema_until_exit_and_never_clobbers() {
        struct HoldingSchemaSpawner {
            observed_path: Arc<Mutex<Option<std::path::PathBuf>>>,
            ready: Arc<std::sync::atomic::AtomicBool>,
        }
        struct HoldingHandle {
            ready: Arc<std::sync::atomic::AtomicBool>,
        }
        impl SpawnedProcess for HoldingHandle {
            fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
                if self.ready.load(std::sync::atomic::Ordering::Acquire) {
                    Ok(Some(ProcessOutput::new(
                        ProcessExit::SUCCESS,
                        r#"{"outcome":1,"context_delta":["conc-schema"],"expansion":null}"#,
                        String::new(),
                    )))
                } else {
                    Ok(None)
                }
            }
            fn kill(&mut self) -> Result<(), ProcessError> {
                Ok(())
            }
        }
        impl ProcessSpawner for HoldingSchemaSpawner {
            type Handle = HoldingHandle;
            fn spawn(&mut self, spec: &CommandSpec) -> Result<Self::Handle, ProcessError> {
                if let Some(raw) = spec
                    .args
                    .windows(2)
                    .find_map(|pair| (pair[0] == "--output-schema").then(|| pair[1].clone()))
                    && let Ok(mut guard) = self.observed_path.lock()
                {
                    *guard = Some(std::path::PathBuf::from(raw.as_str()));
                }
                Ok(HoldingHandle { ready: Arc::clone(&self.ready) })
            }
        }

        let expected_schema = symbiote_provider_contract::provider_response_openai_strict_schema();
        let conc_path = Arc::new(Mutex::new(None));
        let ready = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut conc_port = ConcurrentCliWorkerPort::new(
            CliProviderConfig::codex(),
            HoldingSchemaSpawner {
                observed_path: Arc::clone(&conc_path),
                ready: Arc::clone(&ready),
            },
            Vec::new(),
        );
        let job2 = make_job(JobId::const_new::<2>(), CapabilityId::const_new::<1>(), vec![]);
        assert_eq!(conc_port.dispatch(job2), Ok(()));
        assert_eq!(
            conc_port.poll_report(),
            Some(WorkerReport::Started { job: JobId::const_new::<2>() })
        );
        assert_eq!(conc_port.poll_report(), None);

        let captured_conc_path = conc_path.lock().ok().and_then(|g| g.clone());
        assert!(captured_conc_path.is_some());
        if let Some(path) = captured_conc_path {
            assert!(path.is_file());
            let parsed = std::fs::read_to_string(&path)
                .ok()
                .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok());
            assert_eq!(parsed, Some(expected_schema));

            ready.store(true, std::sync::atomic::Ordering::Release);
            assert!(matches!(conc_port.poll_report(), Some(WorkerReport::Succeeded { .. })));
            assert!(!path.exists(), "concurrent temp schema file must be cleaned up");
            assert!(
                path.parent().is_some_and(|dir| !dir.exists()),
                "concurrent temp schema directory must be cleaned up"
            );
        }

        // Exclusive creation never overwrites or deletes a pre-existing file.
        let os_temp_id = symbiote_runtime::OsTempIdPort::new();
        let collision_base = super::super::CodexSchemaTempFile::create_with_temp_id(&os_temp_id);
        assert!(collision_base.is_ok());
        if let Ok(guard) = collision_base {
            let existing_file = guard.file.clone();
            let original = std::fs::read_to_string(&existing_file).ok();
            let collision = super::super::CodexSchemaTempFile::write_exclusive(
                guard.dir.clone(),
                existing_file.clone(),
                "{\"clobber\":true}",
            );
            assert!(collision.is_err());
            assert!(existing_file.is_file(), "pre-existing file must not be deleted");
            assert_eq!(std::fs::read_to_string(&existing_file).ok(), original);
        }
    }

    #[test]
    fn cli_workers_expose_injected_temp_id_port() {
        let manual_temp_id = symbiote_runtime::ManualTempIdPort::new(
            std::env::temp_dir(),
            core::num::NonZeroU32::MIN.saturating_add(77),
        );
        let sync_worker = CliWorkerPort::with_clock_and_temp_id(
            CliProviderConfig::codex(),
            FakeProcessRunner::new(),
            symbiote_runtime::ManualClock::new(),
            manual_temp_id,
            Vec::new(),
        );
        assert_eq!(symbiote_runtime::TempIdPort::owner_id(sync_worker.temp_id()).get(), 78);

        let concurrent_temp_id = symbiote_runtime::ManualTempIdPort::new(
            std::env::temp_dir(),
            core::num::NonZeroU32::MIN.saturating_add(88),
        );
        let concurrent_worker = ConcurrentCliWorkerPort::with_clock_and_temp_id(
            CliProviderConfig::codex(),
            crate::runner::ThreadedProcessSpawner::new(FakeProcessRunner::new()),
            symbiote_runtime::ManualClock::new(),
            concurrent_temp_id,
            Vec::new(),
        );
        assert_eq!(symbiote_runtime::TempIdPort::owner_id(concurrent_worker.temp_id()).get(), 89);
    }

    #[test]
    fn codex_schema_temp_file_canonicalizes_relative_base_and_guards_cleanup() {
        use std::path::{Component, Path, PathBuf};

        // Build a genuinely relative path pointing at std::env::temp_dir() so
        // no temporary directory is created inside the repository worktree.
        let checked = std::env::current_dir()
            .ok()
            .zip(std::fs::canonicalize(std::env::temp_dir()).ok())
            .map(|(cwd, abs_tmp)| {
                let mut rel_base = PathBuf::new();
                for comp in cwd.components() {
                    if matches!(comp, Component::Normal(_)) {
                        rel_base.push("..");
                    }
                }
                for comp in abs_tmp.components() {
                    if let Component::Normal(seg) = comp {
                        rel_base.push(seg);
                    }
                }
                assert!(!rel_base.is_absolute());

                let os_temp_id = symbiote_runtime::OsTempIdPort::new();
                let created = super::super::CodexSchemaTempFile::create_in_with_temp_id(
                    &rel_base,
                    r#"{"type":"object"}"#,
                    &os_temp_id,
                );
                assert!(created.is_ok());
                if let Ok(guard) = created {
                    let arg_path = Path::new(guard.arg().as_str());
                    assert!(arg_path.is_absolute(), "schema arg path must be absolute");
                    assert!(arg_path.is_file());
                    let owned_dir = guard.dir.clone();
                    let owned_file = guard.file.clone();
                    drop(guard);
                    assert!(!owned_file.exists());
                    assert!(!owned_dir.exists());
                }

                // If write_exclusive fails AFTER exclusive file creation (e.g. newline
                // rejected by OutputSchemaPath), it cleans up the newly created file.
                let scratch = super::super::CodexSchemaTempFile::create_with_temp_id(&os_temp_id);
                assert!(scratch.is_ok());
                if let Ok(holder) = scratch {
                    let base = holder.dir.join("Müller");
                    assert!(std::fs::create_dir(&base).is_ok());
                    let unicode = super::super::CodexSchemaTempFile::create_in_with_temp_id(
                        &base,
                        "{}",
                        &os_temp_id,
                    );
                    assert!(unicode.is_ok_and(|file| file.arg().as_str().contains("/Müller/")));
                    assert!(std::fs::remove_dir(&base).is_ok());

                    let bad_name = holder.dir.join("bad\nschema.json");
                    let err = super::super::CodexSchemaTempFile::write_exclusive(
                        holder.dir.clone(),
                        bad_name.clone(),
                        "{}",
                    );
                    assert!(err.is_err());
                    assert!(!bad_name.exists(), "exclusively created file must be cleaned up");
                    assert!(holder.file.is_file(), "sibling file must remain untouched");
                }
            });
        assert_eq!(checked, Some(()));
    }

    #[cfg(unix)]
    #[test]
    fn codex_schema_temp_file_sweeps_stale_dead_pid_dirs_and_preserves_live_or_unrelated_dirs() {
        use std::process::Command;

        // Obtain a guaranteed-dead PID by spawning and reaping a trivial child.
        let dead_pid =
            Command::new("/bin/sh").args(["-c", "exit 0"]).spawn().ok().and_then(|mut child| {
                let pid = child.id();
                child.wait().ok().map(|_| pid)
            });
        assert!(dead_pid.is_some());
        if let Some(dead_pid) = dead_pid {
            let os_temp_id = symbiote_runtime::OsTempIdPort::new();
            let sandbox = std::env::temp_dir().join(format!(
                "symbiote-schema-sweep-test-{}-{}",
                std::process::id(),
                symbiote_runtime::TempIdPort::next_seq(&os_temp_id)
            ));
            assert!(std::fs::create_dir(&sandbox).is_ok());

            let stale_new = sandbox.join(format!("symbiote-codex-schema-{dead_pid}-1"));
            let stale_legacy = sandbox.join(format!("symbiote-codex-schema-{dead_pid}-2-999"));
            let stale_extra = sandbox.join(format!("symbiote-codex-schema-{dead_pid}-3"));
            let live_dir =
                sandbox.join(format!("symbiote-codex-schema-{}-999999", std::process::id()));
            let unrelated_dir = sandbox.join("other-dir");

            for dir in [&stale_new, &stale_legacy, &stale_extra, &live_dir, &unrelated_dir] {
                assert!(std::fs::create_dir(dir).is_ok());
            }
            assert!(std::fs::write(stale_new.join("provider-response.schema.json"), "{}").is_ok());
            assert!(
                std::fs::write(stale_legacy.join("provider-response.schema.json"), "{}").is_ok()
            );
            assert!(
                std::fs::write(stale_extra.join("provider-response.schema.json"), "{}").is_ok()
            );
            assert!(std::fs::write(stale_extra.join("keep-me.txt"), "keep").is_ok());
            assert!(std::fs::write(live_dir.join("provider-response.schema.json"), "{}").is_ok());

            let created = super::super::CodexSchemaTempFile::create_in_with_temp_id(
                &sandbox,
                r#"{"type":"object"}"#,
                &os_temp_id,
            );
            assert!(created.is_ok());
            assert!(!stale_new.exists(), "dead-PID schema dir must be swept");
            assert!(!stale_legacy.exists(), "legacy dead-PID schema dir must be swept");
            assert!(
                stale_extra.join("keep-me.txt").is_file(),
                "unexpected file inside stale dir must never be deleted"
            );
            assert!(
                live_dir.join("provider-response.schema.json").is_file(),
                "live current-PID schema dir must never be swept"
            );
            assert!(unrelated_dir.is_dir(), "unrelated dir must never be swept");

            drop(created);
            drop(std::fs::remove_dir_all(&sandbox));
        }
    }

    #[test]
    fn codex_schema_temp_file_survives_pid_reuse_with_70_stale_dirs() {
        let os_temp_id = symbiote_runtime::OsTempIdPort::new();
        let pid = std::process::id();
        let nonce = 0xdead_beef_cafe_babe_u64;
        let sandbox = std::env::temp_dir().join(format!(
            "symbiote-schema-pid-reuse-test-{pid}-{}",
            symbiote_runtime::TempIdPort::next_seq(&os_temp_id)
        ));
        assert!(std::fs::create_dir(&sandbox).is_ok());

        // Pre-populate 70 stale legacy directories AND pre-collide the next
        // sequence values for `nonce` under the exact same PID.
        let owner = core::num::NonZeroU32::MIN.saturating_add(pid.saturating_sub(1));
        let manual_temp_id = symbiote_runtime::ManualTempIdPort::new(&sandbox, owner)
            .with_initial_seq(1)
            .with_nonce_base(nonce);
        let next_seq = manual_temp_id.peek_next_seq();
        for offset in 0..70u64 {
            assert!(
                std::fs::create_dir(
                    sandbox.join(format!("symbiote-codex-schema-{pid}-{}", offset + 1))
                )
                .is_ok()
            );
            assert!(
                std::fs::create_dir(sandbox.join(format!(
                    "symbiote-codex-schema-{pid}-{nonce:016x}-{}",
                    next_seq + offset
                )))
                .is_ok()
            );
        }

        // Parser accepts new hex-nonce format as well as legacy formats.
        assert_eq!(
            super::super::parse_codex_schema_dir_pid(&format!(
                "symbiote-codex-schema-{pid}-{nonce:016x}-1"
            )),
            crate::runner::PosixPid::try_from_u32(pid)
        );
        assert_eq!(
            super::super::parse_codex_schema_dir_pid(&format!("symbiote-codex-schema-{pid}-1")),
            crate::runner::PosixPid::try_from_u32(pid)
        );
        assert_eq!(
            super::super::parse_codex_schema_dir_pid("symbiote-codex-schema-42-nothex-1"),
            None
        );
        assert_eq!(
            super::super::parse_codex_schema_dir_pid(&format!(
                "symbiote-codex-schema-{}-1",
                u32::MAX
            )),
            None
        );

        let created = super::super::CodexSchemaTempFile::create_in_with_temp_id(
            &sandbox,
            r#"{"type":"object"}"#,
            &manual_temp_id,
        );
        assert!(created.is_ok(), "PID reuse with 70 stale dirs must never exhaust startup");
        drop(created);
        drop(std::fs::remove_dir_all(&sandbox));
    }

    #[cfg(unix)]
    #[test]
    fn codex_schema_sweep_bounds_total_entries_and_rotates_past_256_live_dirs() {
        use std::process::Command;

        let dead_pid =
            Command::new("/bin/sh").args(["-c", "exit 0"]).spawn().ok().and_then(|mut child| {
                let pid = child.id();
                child.wait().ok().map(|_| pid)
            });
        assert!(dead_pid.is_some());
        if let Some(dead_pid) = dead_pid {
            let os_temp_id = symbiote_runtime::OsTempIdPort::new();
            let current_pid = std::process::id();
            let sandbox = std::env::temp_dir().join(format!(
                "symbiote-schema-bounded-sweep-{current_pid}-{}",
                symbiote_runtime::TempIdPort::next_seq(&os_temp_id)
            ));
            assert!(std::fs::create_dir(&sandbox).is_ok());

            // Populate 270 live current-PID dirs + 130 unrelated files + 6 stale dead-PID dirs.
            for idx in 0..270u64 {
                assert!(
                    std::fs::create_dir(
                        sandbox.join(format!("symbiote-codex-schema-{current_pid}-{idx}"))
                    )
                    .is_ok()
                );
            }
            for idx in 0..130u64 {
                assert!(std::fs::write(sandbox.join(format!("unrelated-{idx}.tmp")), "x").is_ok());
            }
            let mut stale_dirs = Vec::new();
            for idx in 0..6u64 {
                let stale = sandbox.join(format!("symbiote-codex-schema-{dead_pid}-{idx}"));
                assert!(std::fs::create_dir(&stale).is_ok());
                assert!(std::fs::write(stale.join("provider-response.schema.json"), "{}").is_ok());
                stale_dirs.push(stale);
            }

            let cursor = super::super::SchemaSweepCursor::new();
            // First sweep scans at most MAX_STALE_SCHEMA_SWEEP_ENTRIES (256) total entries.
            let first =
                super::super::sweep_stale_schema_dirs_with_cursor(&sandbox, current_pid, &cursor);
            assert_eq!(first.scanned, super::super::MAX_STALE_SCHEMA_SWEEP_ENTRIES);
            assert_eq!(first.inspected, super::super::MAX_STALE_SCHEMA_SWEEP_ENTRIES);

            // Subsequent bounded sweeps advance through the remaining entries and remove
            // all 6 stale directories without starvation behind the 270 live entries.
            for _ in 0..4 {
                let step = super::super::sweep_stale_schema_dirs_with_cursor(
                    &sandbox,
                    current_pid,
                    &cursor,
                );
                assert!(step.scanned <= super::super::MAX_STALE_SCHEMA_SWEEP_ENTRIES);
                assert!(step.inspected <= super::super::MAX_STALE_SCHEMA_SWEEP_ENTRIES);
            }
            for stale in &stale_dirs {
                assert!(
                    !stale.exists(),
                    "persistent bounded sweep must eventually remove stale dir {}",
                    stale.display()
                );
            }

            drop(std::fs::remove_dir_all(&sandbox));
        }
    }

    #[cfg(unix)]
    #[test]
    fn codex_schema_sweep_reaches_entries_past_4096_and_counts_iterator_errors() {
        use std::collections::BTreeMap;
        use std::ffi::OsString;
        use std::io;
        use std::process::Command;

        let dead_pid =
            Command::new("/bin/sh").args(["-c", "exit 0"]).spawn().ok().and_then(|mut child| {
                let pid = child.id();
                child.wait().ok().map(|_| pid)
            });
        assert!(dead_pid.is_some());
        if let Some(dead_pid) = dead_pid {
            let os_temp_id = symbiote_runtime::OsTempIdPort::new();
            let current_pid = std::process::id();
            let sandbox = std::env::temp_dir().join(format!(
                "symbiote-schema-sweep-over-4096-{current_pid}-{}",
                symbiote_runtime::TempIdPort::next_seq(&os_temp_id)
            ));
            assert!(std::fs::create_dir(&sandbox).is_ok());

            // Build an iterator with 4,150 unrelated entries + 4 injected read errors
            // followed by a real stale directory at index 4,154 (past the old 4,096 wrap).
            let stale = sandbox.join(format!("symbiote-codex-schema-{dead_pid}-99"));
            assert!(std::fs::create_dir(&stale).is_ok());
            assert!(std::fs::write(stale.join("provider-response.schema.json"), "{}").is_ok());

            let mut synthetic_entries: Vec<io::Result<(OsString, std::path::PathBuf)>> =
                Vec::with_capacity(4_155);
            for idx in 0..4_150usize {
                if idx % 1_000 == 0 && idx > 0 {
                    synthetic_entries.push(Err(io::Error::other("simulated readdir error")));
                }
                let name = format!("unrelated-{idx}.tmp");
                synthetic_entries.push(Ok((OsString::from(&name), sandbox.join(&name))));
            }
            synthetic_entries.push(Ok((
                OsString::from(format!("symbiote-codex-schema-{dead_pid}-99")),
                stale.clone(),
            )));

            let mut iter = synthetic_entries.into_iter();
            let mut total_scanned = 0usize;
            let mut total_inspected = 0usize;
            let mut total_removed = 0usize;
            let mut hit_eof = false;
            for _ in 0..20 {
                let mut stats = super::super::SchemaSweepStats::default();
                let mut cache = BTreeMap::new();
                hit_eof = super::super::sweep_stale_schema_entries(
                    &mut iter,
                    current_pid,
                    super::super::MAX_STALE_SCHEMA_SWEEP_ENTRIES,
                    &mut super::super::is_process_dead,
                    &mut cache,
                    &mut stats,
                );
                assert!(stats.scanned <= super::super::MAX_STALE_SCHEMA_SWEEP_ENTRIES);
                assert!(stats.inspected <= stats.scanned);
                total_scanned += stats.scanned;
                total_inspected += stats.inspected;
                total_removed += stats.removed;
                if hit_eof {
                    break;
                }
            }
            assert!(hit_eof, "bounded traversal must reach EOF past 4,096 entries");
            assert_eq!(total_scanned, 4_155);
            assert_eq!(total_inspected, 4_151);
            assert_eq!(total_removed, 1);
            assert!(!stale.exists(), "stale schema dir past 4,096 must be removed");

            // Also verify real ReadDir cursor persistence across multiple bounded pages.
            let paged_sandbox = std::env::temp_dir().join(format!(
                "symbiote-schema-fs-paged-{current_pid}-{}",
                symbiote_runtime::TempIdPort::next_seq(&os_temp_id)
            ));
            assert!(std::fs::create_dir(&paged_sandbox).is_ok());
            for idx in 0..600usize {
                assert!(std::fs::write(paged_sandbox.join(format!("u-{idx:04}")), b"").is_ok());
            }
            let fs_stale = paged_sandbox.join(format!("symbiote-codex-schema-{dead_pid}-600"));
            assert!(std::fs::create_dir(&fs_stale).is_ok());
            assert!(std::fs::write(fs_stale.join("provider-response.schema.json"), "{}").is_ok());

            let cursor = super::super::SchemaSweepCursor::new();
            for _ in 0..5 {
                let step = super::super::sweep_stale_schema_dirs_with_cursor(
                    &paged_sandbox,
                    current_pid,
                    &cursor,
                );
                assert!(step.scanned <= super::super::MAX_STALE_SCHEMA_SWEEP_ENTRIES);
                if !fs_stale.exists() {
                    break;
                }
            }
            assert!(
                !fs_stale.exists(),
                "persistent ReadDir cursor must sweep stale dir across bounded pages"
            );

            drop(std::fs::remove_dir_all(&sandbox));
            drop(std::fs::remove_dir_all(&paged_sandbox));
        }
    }

    #[test]
    fn codex_threaded_cancel_keeps_output_schema_alive_until_worker_thread_exits() {
        use std::path::PathBuf;

        #[derive(Clone)]
        struct GatedSchemaRunner {
            entered: Arc<Barrier>,
            release: Arc<Barrier>,
            captured: Arc<Mutex<Option<PathBuf>>>,
            existed_at_end: Arc<std::sync::atomic::AtomicBool>,
        }

        impl ProcessRunner for GatedSchemaRunner {
            fn run(&mut self, spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
                let schema_path = spec.args.windows(2).find_map(|pair| {
                    (pair[0] == "--output-schema").then(|| PathBuf::from(&pair[1]))
                });
                if let Ok(mut guard) = self.captured.lock() {
                    *guard = schema_path.clone();
                }
                let _ = self.entered.wait();
                let _ = self.release.wait();
                if let Some(path) = schema_path {
                    self.existed_at_end.store(path.is_file(), std::sync::atomic::Ordering::Release);
                }
                Ok(ProcessOutput::new(ProcessExit::SUCCESS, String::new(), String::new()))
            }
        }

        let entered = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let captured = Arc::new(Mutex::new(None));
        let existed_at_end = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let runner = GatedSchemaRunner {
            entered: Arc::clone(&entered),
            release: Arc::clone(&release),
            captured: Arc::clone(&captured),
            existed_at_end: Arc::clone(&existed_at_end),
        };

        let mut port =
            ConcurrentCliWorkerPort::from_runner(CliProviderConfig::codex(), runner, Vec::new());
        let job_id = JobId::const_new::<88>();
        assert_eq!(port.dispatch(make_job(job_id, CapabilityId::const_new::<1>(), vec![])), Ok(()));
        assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: job_id }));

        // Wait until the worker thread is actively inside runner.run().
        let _ = entered.wait();

        with_cancel_event(|cancel_event| {
            // Cancel while the background thread is still executing: capacity and
            // ownership MUST stay held and no CancelAcknowledged/Failed may be emitted
            // until the worker thread actually exits.
            port.send_cancel(job_id, CancelSignal::Requested(cancel_event));
            for _ in 0..usize::from(MAX_STOPPING_KILL_ATTEMPTS) + 4 {
                assert_eq!(port.poll_report(), None);
                assert_eq!(port.in_flight_count(), 1);
                assert_eq!(port.job_ownership(job_id), WorkerJobOwnership::Owned);
                assert_eq!(
                    port.retention_state(),
                    symbiote_runtime::WorkerRetentionState::RetainingWork
                );
            }

            // Schema file MUST still exist on disk while the worker thread is running.
            let schema_path = captured.lock().ok().and_then(|g| g.clone());
            assert!(schema_path.as_ref().is_some_and(|p| p.is_file()));

            // Release the worker thread: once it exits, cancellation completes and
            // releases capacity, and the retained schema file/directory are already gone.
            let _ = release.wait();
            assert_eq!(
                poll_next_report(&mut port, Duration::from_secs(5)),
                Some(WorkerReport::CancelAcknowledged { job: job_id, cancel_event })
            );
            assert_eq!(
                port.poll_report(),
                Some(WorkerReport::Failed { job: job_id, reason: FailureKind::Cancelled })
            );
            assert_eq!(port.in_flight_count(), 0);
            assert_eq!(port.job_ownership(job_id), WorkerJobOwnership::Unknown);
            assert_eq!(port.retention_state(), symbiote_runtime::WorkerRetentionState::Clean);
            if let Some(path) = schema_path {
                assert!(existed_at_end.load(std::sync::atomic::Ordering::Acquire));
                assert!(!path.exists());
                assert!(path.parent().is_some_and(|dir| !dir.exists()));
            }
        });
    }

    #[test]
    fn from_runner_with_fake_process_runner_advances_scripted_queue_and_records_calls() {
        let mut fake = FakeProcessRunner::new();
        fake.push_stdout(
            r#"{"status":"SUCCESS","response":"{\"outcome\":1,\"context_delta\":[\"A\"]}"}"#,
        );
        fake.push_stdout(
            r#"{"status":"SUCCESS","response":"{\"outcome\":1,\"context_delta\":[\"B\"]}"}"#,
        );
        let sync_fake = fake.clone();

        let mut concurrent =
            ConcurrentCliWorkerPort::from_runner(CliProviderConfig::agy(), fake, Vec::new());
        let mut sync_port = CliWorkerPort::new(CliProviderConfig::agy(), sync_fake, Vec::new());

        for (job_id, expected_item) in
            [(JobId::const_new::<1>(), "A"), (JobId::const_new::<2>(), "B")]
        {
            let job = make_job(job_id, CapabilityId::const_new::<1>(), vec![]);

            assert_eq!(concurrent.dispatch(job.clone()), Ok(()));
            assert_eq!(concurrent.poll_report(), Some(WorkerReport::Started { job: job_id }));
            assert_eq!(
                poll_next_report(&mut concurrent, Duration::from_secs(5)),
                Some(WorkerReport::Succeeded {
                    job: job_id,
                    outcome: GuardTag::const_new::<1>(),
                    context_delta: vec![expected_item.to_owned()],
                    expansion: None,
                })
            );

            assert_eq!(sync_port.dispatch(job), Ok(()));
            assert_eq!(sync_port.poll_report(), Some(WorkerReport::Started { job: job_id }));
            assert_eq!(
                sync_port.poll_report(),
                Some(WorkerReport::Succeeded {
                    job: job_id,
                    outcome: GuardTag::const_new::<1>(),
                    context_delta: vec![expected_item.to_owned()],
                    expansion: None,
                })
            );
        }

        assert_eq!(concurrent.spawner().runner().remaining(), 0);
        assert_eq!(concurrent.spawner().runner().recorded().len(), 2);
        assert_eq!(sync_port.runner().remaining(), 0);
        assert_eq!(sync_port.runner().recorded().len(), 2);
    }

    #[test]
    fn concurrent_port_retains_unacknowledged_reports_and_tracks_job_ownership() {
        let mut runner = FakeProcessRunner::new();
        runner.push_stdout(
            r#"{"status":"SUCCESS","response":"{\"outcome\":1,\"context_delta\":[\"conc-ok\"]}"}"#,
        );
        let mut port =
            ConcurrentCliWorkerPort::from_runner(CliProviderConfig::agy(), runner, Vec::new());
        let j1 = JobId::const_new::<1>();
        let other = JobId::const_new::<77>();

        assert_eq!(port.job_ownership(j1), WorkerJobOwnership::Unknown);
        assert_eq!(port.poll_durable_report(), None);
        port.acknowledge_report(j1);

        assert_eq!(
            port.dispatch(make_job(j1, CapabilityId::const_new::<1>(), vec!["seed"])),
            Ok(())
        );
        assert_eq!(port.job_ownership(j1), WorkerJobOwnership::Owned);
        assert_eq!(port.job_ownership(other), WorkerJobOwnership::Unknown);

        let started = WorkerReport::Started { job: j1 };
        assert_eq!(port.poll_durable_report(), Some(started.clone()));
        assert_eq!(port.poll_durable_report(), Some(started.clone()));
        port.acknowledge_report(other);
        assert_eq!(port.poll_durable_report(), Some(started));
        port.acknowledge_report(j1);
        assert_eq!(port.job_ownership(j1), WorkerJobOwnership::Owned);

        let deadline = Instant::now() + Duration::from_secs(5);
        let terminal = loop {
            if let Some(report) = port.poll_durable_report() {
                break report;
            }
            assert!(Instant::now() < deadline, "timed out waiting for concurrent report");
            thread::sleep(Duration::from_millis(5));
        };
        assert!(matches!(terminal, WorkerReport::Succeeded { job, .. } if job == j1));
        assert_eq!(port.job_ownership(j1), WorkerJobOwnership::Owned);
        assert_eq!(port.poll_durable_report(), Some(terminal.clone()));
        assert_eq!(port.poll_report(), Some(terminal));
        assert_eq!(port.job_ownership(j1), WorkerJobOwnership::Unknown);
        assert_eq!(port.poll_durable_report(), None);
    }

    #[test]
    fn both_cli_ports_bind_session_once_and_reject_mismatches() {
        let b_a = symbiote_runtime::SessionBinding::new(
            symbiote_kernel::SessionId::const_new::<41>(),
            symbiote_runtime::SessionOriginDigest::from_bytes(b"cli-a"),
        );
        let b_b = symbiote_runtime::SessionBinding::new(
            symbiote_kernel::SessionId::const_new::<42>(),
            symbiote_runtime::SessionOriginDigest::from_bytes(b"cli-b"),
        );

        let mut sync_port =
            CliWorkerPort::new(CliProviderConfig::agy(), FakeProcessRunner::new(), Vec::new());
        assert_eq!(sync_port.session_binding(), None);
        assert_eq!(sync_port.bind_session(b_a), Ok(()));
        assert_eq!(sync_port.session_binding(), Some(b_a));
        assert_eq!(sync_port.bind_session(b_a), Ok(()));
        assert_eq!(
            sync_port.bind_session(b_b),
            Err(symbiote_runtime::WorkerSessionError::AlreadyBound(b_a))
        );
        assert_eq!(sync_port.session_binding(), Some(b_a));

        let mut dirty_sync =
            CliWorkerPort::new(CliProviderConfig::agy(), FakeProcessRunner::new(), Vec::new());
        assert_eq!(
            dirty_sync.dispatch(make_job(
                JobId::const_new::<1>(),
                CapabilityId::const_new::<1>(),
                vec![]
            )),
            Ok(())
        );
        assert_eq!(
            dirty_sync.bind_session(b_a),
            Err(symbiote_runtime::WorkerSessionError::DirtyUnbound)
        );
        assert_eq!(dirty_sync.session_binding(), None);

        let mut conc_port = ConcurrentCliWorkerPort::from_runner(
            CliProviderConfig::agy(),
            FakeProcessRunner::new(),
            Vec::new(),
        );
        assert_eq!(conc_port.session_binding(), None);
        assert_eq!(conc_port.bind_session(b_a), Ok(()));
        assert_eq!(conc_port.session_binding(), Some(b_a));
        assert_eq!(conc_port.bind_session(b_a), Ok(()));
        assert_eq!(
            conc_port.bind_session(b_b),
            Err(symbiote_runtime::WorkerSessionError::AlreadyBound(b_a))
        );
        assert_eq!(conc_port.session_binding(), Some(b_a));

        let mut dirty_conc = ConcurrentCliWorkerPort::from_runner(
            CliProviderConfig::agy(),
            FakeProcessRunner::new(),
            Vec::new(),
        );
        assert_eq!(
            dirty_conc.dispatch(make_job(
                JobId::const_new::<1>(),
                CapabilityId::const_new::<1>(),
                vec![]
            )),
            Ok(())
        );
        assert_eq!(
            dirty_conc.bind_session(b_a),
            Err(symbiote_runtime::WorkerSessionError::DirtyUnbound)
        );
        assert_eq!(dirty_conc.session_binding(), None);
    }

    #[test]
    fn drained_cli_ports_report_clean_after_failures_and_unknown_cancels() {
        let mut sync_runner = FakeProcessRunner::new();
        sync_runner.push_error(ProcessError::IoFailed("boom".to_owned()));
        let mut sync_port = CliWorkerPort::new(CliProviderConfig::agy(), sync_runner, Vec::new());

        // Unknown cancels must not dirty retention_state or accumulate unbounded state.
        for raw in 1_000u64..1_050 {
            if let Some(unknown) = JobId::try_from_u64(raw) {
                sync_port.send_cancel(unknown, CancelSignal::FenceRetired);
            }
        }
        assert_eq!(sync_port.retention_state(), symbiote_runtime::WorkerRetentionState::Clean);

        // Failed job leaves diagnostic cached, but once drained retention_state is Clean.
        let j1 = JobId::const_new::<1>();
        assert_eq!(
            sync_port.dispatch(make_job(j1, CapabilityId::const_new::<1>(), vec![])),
            Ok(())
        );
        assert_eq!(
            sync_port.retention_state(),
            symbiote_runtime::WorkerRetentionState::RetainingWork
        );
        assert_eq!(sync_port.poll_report(), Some(WorkerReport::Started { job: j1 }));
        assert_eq!(
            sync_port.poll_report(),
            Some(WorkerReport::Failed { job: j1, reason: FailureKind::CapabilityError })
        );
        assert_eq!(sync_port.poll_report(), None);
        assert!(sync_port.failure_diagnostic(j1).is_some());
        assert_eq!(sync_port.retention_state(), symbiote_runtime::WorkerRetentionState::Clean);

        // Post-completion cancel is also ignored and keeps retention_state Clean.
        sync_port.send_cancel(j1, CancelSignal::FenceRetired);
        assert_eq!(sync_port.retention_state(), symbiote_runtime::WorkerRetentionState::Clean);

        // Concurrent port likewise reports Clean after draining failed/cancelled jobs.
        let mut spawner = ScriptedSpawner::default();
        spawner.next.push_back(Err(ProcessError::SpawnFailed {
            program: "agy".to_owned(),
            detail: "missing".to_owned(),
        }));
        let mut conc_port =
            ConcurrentCliWorkerPort::new(CliProviderConfig::agy(), spawner, Vec::new());
        let j2 = JobId::const_new::<2>();
        assert_eq!(
            conc_port.dispatch(make_job(j2, CapabilityId::const_new::<1>(), vec![])),
            Ok(())
        );
        assert_eq!(
            conc_port.poll_report(),
            Some(WorkerReport::Failed { job: j2, reason: FailureKind::CapabilityError })
        );
        assert_eq!(conc_port.poll_report(), None);
        assert!(conc_port.failure_diagnostic(j2).is_some());
        assert_eq!(conc_port.retention_state(), symbiote_runtime::WorkerRetentionState::Clean);
    }

    #[test]
    fn sync_and_concurrent_ports_report_timed_out_class_and_kill_at_deadline() {
        let timeout = CliTimeoutSecs::const_new::<2>();

        // Sync port maps ProcessError::TimedOut to FailureKind::TimedOut + CliFailureClass::TimedOut.
        let mut runner = FakeProcessRunner::new();
        runner.push_error(ProcessError::TimedOut { timeout });
        let mut sync_port = CliWorkerPort::new(
            CliProviderConfig::agy().with_timeout_secs(timeout),
            runner,
            Vec::new(),
        );
        let j1 = JobId::const_new::<1>();
        assert_eq!(
            sync_port.dispatch(make_job(j1, CapabilityId::const_new::<1>(), vec![])),
            Ok(())
        );
        assert_eq!(sync_port.poll_report(), Some(WorkerReport::Started { job: j1 }));
        assert_eq!(
            sync_port.poll_report(),
            Some(WorkerReport::Failed { job: j1, reason: FailureKind::TimedOut })
        );
        assert_eq!(
            sync_port.failure_diagnostic(j1).map(CliFailureDiagnostic::class),
            Some(CliFailureClass::TimedOut)
        );

        // Concurrent port enforces wall-clock deadline deterministically via ManualClock.
        let clock = Arc::new(ManualClock::new());
        let killed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut spawner = ScriptedSpawner::default();
        spawner.next.push_back(Ok(ScriptedHandle::new(None, Arc::clone(&killed))));
        let mut conc_port = ConcurrentCliWorkerPort::with_clock(
            CliProviderConfig::agy().with_timeout_secs(timeout),
            spawner,
            Arc::clone(&clock),
            Vec::new(),
        );
        assert_eq!(conc_port.clock().now(), MonotonicInstant::ZERO);

        let j2 = JobId::const_new::<2>();
        assert_eq!(
            conc_port.dispatch(make_job(j2, CapabilityId::const_new::<1>(), vec![])),
            Ok(())
        );
        assert_eq!(conc_port.poll_report(), Some(WorkerReport::Started { job: j2 }));

        assert_eq!(clock.advance_millis(1_999), MonotonicInstant::from_millis(1_999));
        assert_eq!(conc_port.poll_report(), None);
        assert!(!killed.load(std::sync::atomic::Ordering::Acquire));
        assert_eq!(conc_port.in_flight_count(), 1);

        assert_eq!(clock.advance_millis(1), MonotonicInstant::from_millis(2_000));
        assert_eq!(
            conc_port.poll_report(),
            Some(WorkerReport::Failed { job: j2, reason: FailureKind::TimedOut })
        );
        assert!(killed.load(std::sync::atomic::Ordering::Acquire));
        assert_eq!(conc_port.in_flight_count(), 0);
        assert_eq!(
            conc_port.failure_diagnostic(j2).map(CliFailureDiagnostic::class),
            Some(CliFailureClass::TimedOut)
        );
    }

    #[test]
    fn send_cancel_does_not_overwrite_stopping_timed_out_state() {
        let timeout = CliTimeoutSecs::const_new::<1>();
        let clock = Arc::new(ManualClock::new());
        let killed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut handle = ScriptedHandle::new(None, Arc::clone(&killed));
        handle.kill_results.push_back(Err(ProcessError::IoFailed("EPERM".to_owned())));
        handle.kill_results.push_back(Ok(()));

        let mut spawner = ScriptedSpawner::default();
        spawner.next.push_back(Ok(handle));
        let mut port = ConcurrentCliWorkerPort::with_clock(
            CliProviderConfig::agy().with_timeout_secs(timeout),
            spawner,
            Arc::clone(&clock),
            Vec::new(),
        );

        let job = JobId::const_new::<1>();
        assert_eq!(port.dispatch(make_job(job, CapabilityId::const_new::<1>(), vec![])), Ok(()));
        assert_eq!(port.poll_report(), Some(WorkerReport::Started { job }));

        // Timeout fires and initial kill fails -> Stopping(TimedOut).
        assert_eq!(clock.advance_millis(1_000), MonotonicInstant::from_millis(1_000));
        assert_eq!(port.poll_report(), None);
        assert_eq!(port.in_flight_count(), 1);

        // Late cancel MUST NOT overwrite Stopping(TimedOut) with Cancelled.
        with_cancel_event(|ev| port.send_cancel(job, CancelSignal::Requested(ev)));
        assert_eq!(
            port.poll_report(),
            Some(WorkerReport::Failed { job, reason: FailureKind::TimedOut })
        );
        assert_eq!(port.poll_report(), None);
        assert!(killed.load(std::sync::atomic::Ordering::Acquire));
        assert_eq!(
            port.failure_diagnostic(job).map(CliFailureDiagnostic::class),
            Some(CliFailureClass::TimedOut)
        );
    }

    #[test]
    fn unconfirmed_stop_uses_poll_stop_status_to_release_capacity_without_extra_kills() {
        use crate::runner::{CliTimeoutSecs, ProcessStopStatus};

        #[derive(Clone)]
        struct StopStatusHandle {
            kill_calls: Arc<std::sync::atomic::AtomicUsize>,
            try_wait_calls: Arc<std::sync::atomic::AtomicUsize>,
            status: Arc<Mutex<ProcessStopStatus>>,
        }
        impl SpawnedProcess for StopStatusHandle {
            fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
                let _ = self.try_wait_calls.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                Err(ProcessError::TimedOut { timeout: CliTimeoutSecs::const_new::<2>() })
            }
            fn kill(&mut self) -> Result<(), ProcessError> {
                let _ = self.kill_calls.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                Err(ProcessError::IoFailed("EPERM".to_owned()))
            }
            fn poll_stop_status(&mut self) -> ProcessStopStatus {
                self.status.lock().map_or(ProcessStopStatus::Inconclusive, |guard| guard.clone())
            }
        }
        struct StopStatusSpawner(Option<StopStatusHandle>);
        impl ProcessSpawner for StopStatusSpawner {
            type Handle = StopStatusHandle;
            fn spawn(&mut self, _: &CommandSpec) -> Result<Self::Handle, ProcessError> {
                self.0.take().ok_or(ProcessError::NoScriptedResponse)
            }
        }

        let kill_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let try_wait_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let status = Arc::new(Mutex::new(ProcessStopStatus::StillRunning));
        let clock = Arc::new(ManualClock::new());
        let mut port = ConcurrentCliWorkerPort::with_clock(
            CliProviderConfig::agy().with_timeout_secs(CliTimeoutSecs::const_new::<2>()),
            StopStatusSpawner(Some(StopStatusHandle {
                kill_calls: Arc::clone(&kill_calls),
                try_wait_calls: Arc::clone(&try_wait_calls),
                status: Arc::clone(&status),
            })),
            Arc::clone(&clock),
            Vec::new(),
        );

        let job = JobId::const_new::<191>();
        assert_eq!(port.dispatch(make_job(job, CapabilityId::const_new::<1>(), vec![])), Ok(()));
        assert_eq!(port.poll_report(), Some(WorkerReport::Started { job }));

        // Exhaust 1 + MAX_STOPPING_KILL_ATTEMPTS kill failures and enter UnconfirmedStop.
        with_cancel_event(|ev| port.send_cancel(job, CancelSignal::Requested(ev)));
        for _ in 0..usize::from(MAX_STOPPING_KILL_ATTEMPTS) + 6 {
            assert_eq!(port.poll_report(), None);
        }
        assert_eq!(
            kill_calls.load(std::sync::atomic::Ordering::Acquire),
            1 + usize::from(MAX_STOPPING_KILL_ATTEMPTS)
        );
        assert_eq!(
            try_wait_calls.load(std::sync::atomic::Ordering::Acquire),
            0,
            "Stopping and UnconfirmedStop must inspect poll_stop_status instead of try_wait"
        );
        assert_eq!(port.in_flight_count(), 1);

        // Inconclusive inspection keeps capacity held without extra kills.
        if let Ok(mut guard) = status.lock() {
            *guard = ProcessStopStatus::Inconclusive;
        }
        assert_eq!(port.poll_report(), None);
        assert_eq!(port.in_flight_count(), 1);
        assert_eq!(
            kill_calls.load(std::sync::atomic::Ordering::Acquire),
            1 + usize::from(MAX_STOPPING_KILL_ATTEMPTS)
        );

        // Advance past deadline and mark confirmed stopped (e.g. reaped TimedOut):
        // UnconfirmedStop recognizes ConfirmedStopped, emits TimedOut, and frees capacity.
        assert_eq!(clock.advance_millis(2_500), MonotonicInstant::from_millis(2_500));
        if let Ok(mut guard) = status.lock() {
            *guard = ProcessStopStatus::ConfirmedStopped(
                crate::runner::ConfirmedTermination::from_reaped_group(
                    crate::runner::ContainmentTier::ProcessGroupOnly,
                    crate::runner::SessionEscapeStatus::UnverifiedProcessGroupOnly,
                ),
            );
        }
        assert_eq!(
            port.poll_report(),
            Some(WorkerReport::Failed { job, reason: FailureKind::TimedOut })
        );
        assert_eq!(port.in_flight_count(), 0);
        assert_eq!(port.job_ownership(job), WorkerJobOwnership::Unknown);
        assert_eq!(
            kill_calls.load(std::sync::atomic::Ordering::Acquire),
            1 + usize::from(MAX_STOPPING_KILL_ATTEMPTS)
        );
        assert_eq!(try_wait_calls.load(std::sync::atomic::Ordering::Acquire), 0);
    }

    struct UnconfirmedCancelHandle {
        kill_calls: Arc<std::sync::atomic::AtomicUsize>,
        status: Arc<Mutex<crate::runner::ProcessStopStatus>>,
    }
    impl SpawnedProcess for UnconfirmedCancelHandle {
        fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
            Ok(None)
        }
        fn kill(&mut self) -> Result<(), ProcessError> {
            let _ = self.kill_calls.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
            Err(ProcessError::IoFailed("EPERM".to_owned()))
        }
        fn poll_stop_status(&mut self) -> crate::runner::ProcessStopStatus {
            self.status
                .lock()
                .map_or(crate::runner::ProcessStopStatus::Inconclusive, |guard| guard.clone())
        }
    }
    struct UnconfirmedCancelSpawner(Option<UnconfirmedCancelHandle>);
    impl ProcessSpawner for UnconfirmedCancelSpawner {
        type Handle = UnconfirmedCancelHandle;
        fn spawn(&mut self, _: &CommandSpec) -> Result<Self::Handle, ProcessError> {
            self.0.take().ok_or(ProcessError::NoScriptedResponse)
        }
    }

    #[test]
    fn unconfirmed_cancel_stop_learns_later_cancel_request_token_without_retrying_kill() {
        use crate::runner::ProcessStopStatus;

        let kill_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let status = Arc::new(Mutex::new(ProcessStopStatus::StillRunning));
        let clock = Arc::new(ManualClock::new());
        let mut port = ConcurrentCliWorkerPort::with_clock(
            CliProviderConfig::agy().with_timeout_secs(CliTimeoutSecs::const_new::<60>()),
            UnconfirmedCancelSpawner(Some(UnconfirmedCancelHandle {
                kill_calls: Arc::clone(&kill_calls),
                status: Arc::clone(&status),
            })),
            Arc::clone(&clock),
            Vec::new(),
        );

        let job = JobId::const_new::<193>();
        assert_eq!(port.dispatch(make_job(job, CapabilityId::const_new::<1>(), vec![])), Ok(()));
        assert_eq!(port.poll_report(), Some(WorkerReport::Started { job }));

        // FenceRetired enters Stopping and exhausts kill retries into UnconfirmedStop.
        port.send_cancel(job, CancelSignal::FenceRetired);
        for _ in 0..usize::from(MAX_STOPPING_KILL_ATTEMPTS) + 2 {
            assert_eq!(port.poll_report(), None);
        }
        let expected_kills = 1 + usize::from(MAX_STOPPING_KILL_ATTEMPTS);
        assert_eq!(kill_calls.load(std::sync::atomic::Ordering::Acquire), expected_kills);

        // A Requested(ev) arriving during UnconfirmedStop must be recorded without retrying
        // kill(), and a later FenceRetired must not erase it.
        let mut requested_ev = None;
        with_cancel_event(|ev| {
            requested_ev = Some(ev);
            port.send_cancel(job, CancelSignal::Requested(ev));
        });
        port.send_cancel(job, CancelSignal::FenceRetired);
        assert_eq!(kill_calls.load(std::sync::atomic::Ordering::Acquire), expected_kills);

        if let Ok(mut guard) = status.lock() {
            *guard = ProcessStopStatus::ConfirmedStopped(
                crate::runner::ConfirmedTermination::from_reaped_group(
                    crate::runner::ContainmentTier::ProcessGroupOnly,
                    crate::runner::SessionEscapeStatus::UnverifiedProcessGroupOnly,
                ),
            );
        }
        let ev = requested_ev.expect("cancel event");
        assert_eq!(
            port.poll_report(),
            Some(WorkerReport::CancelAcknowledged { job, cancel_event: ev })
        );
        assert_eq!(
            port.poll_report(),
            Some(WorkerReport::Failed { job, reason: FailureKind::Cancelled })
        );
        assert_eq!(port.poll_report(), None);
    }

    #[test]
    fn unconfirmed_timeout_stop_ignores_later_cancel_without_retrying_kill() {
        use crate::runner::ProcessStopStatus;

        let timeout_kills = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let timeout_status = Arc::new(Mutex::new(ProcessStopStatus::StillRunning));
        let timeout_clock = Arc::new(ManualClock::new());
        let mut timeout_port = ConcurrentCliWorkerPort::with_clock(
            CliProviderConfig::agy().with_timeout_secs(CliTimeoutSecs::const_new::<1>()),
            UnconfirmedCancelSpawner(Some(UnconfirmedCancelHandle {
                kill_calls: Arc::clone(&timeout_kills),
                status: Arc::clone(&timeout_status),
            })),
            Arc::clone(&timeout_clock),
            Vec::new(),
        );
        let j2 = JobId::const_new::<195>();
        assert_eq!(
            timeout_port.dispatch(make_job(j2, CapabilityId::const_new::<1>(), vec![])),
            Ok(())
        );
        assert_eq!(timeout_port.poll_report(), Some(WorkerReport::Started { job: j2 }));
        assert_eq!(timeout_clock.advance_millis(2_000), MonotonicInstant::from_millis(2_000));
        for _ in 0..usize::from(MAX_STOPPING_KILL_ATTEMPTS) + 3 {
            assert_eq!(timeout_port.poll_report(), None);
        }
        let kills_before = timeout_kills.load(std::sync::atomic::Ordering::Acquire);
        with_cancel_event(|ev| timeout_port.send_cancel(j2, CancelSignal::Requested(ev)));
        timeout_port.send_cancel(j2, CancelSignal::Interrupted);
        assert_eq!(timeout_kills.load(std::sync::atomic::Ordering::Acquire), kills_before);
        if let Ok(mut guard) = timeout_status.lock() {
            *guard = ProcessStopStatus::ConfirmedStopped(
                crate::runner::ConfirmedTermination::from_reaped_group(
                    crate::runner::ContainmentTier::ProcessGroupOnly,
                    crate::runner::SessionEscapeStatus::UnverifiedProcessGroupOnly,
                ),
            );
        }
        assert_eq!(
            timeout_port.poll_report(),
            Some(WorkerReport::Failed { job: j2, reason: FailureKind::TimedOut })
        );
    }

    #[test]
    fn poll_crossing_deadline_classifies_late_cli_output_as_timed_out_without_extra_kill() {
        use crate::runner::CliTimeoutSecs;

        struct ClockAdvancingHandle {
            clock: Arc<ManualClock>,
            advance_ms: u64,
            kill_calls: Arc<std::sync::atomic::AtomicUsize>,
            return_output: bool,
        }
        impl SpawnedProcess for ClockAdvancingHandle {
            fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
                let _ = self.clock.advance_millis(self.advance_ms);
                if self.return_output {
                    Ok(Some(ProcessOutput::new(
                        ProcessExit::SUCCESS,
                        r#"{"status":"SUCCESS","response":"{\"outcome\":1,\"context_delta\":[\"late\"]}"}"#,
                        String::new(),
                    )))
                } else {
                    Ok(None)
                }
            }
            fn kill(&mut self) -> Result<(), ProcessError> {
                let _ = self.kill_calls.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                Ok(())
            }
        }
        struct ClockAdvancingSpawner(VecDeque<ClockAdvancingHandle>);
        impl ProcessSpawner for ClockAdvancingSpawner {
            type Handle = ClockAdvancingHandle;
            fn spawn(&mut self, _: &CommandSpec) -> Result<Self::Handle, ProcessError> {
                self.0.pop_front().ok_or(ProcessError::NoScriptedResponse)
            }
        }

        // Case 1: try_wait starts 1ms before deadline and crosses deadline while returning
        // Ok(Some(output)) -> classifies as TimedOut without invoking kill().
        let clock = Arc::new(ManualClock::new());
        let kill_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut port = ConcurrentCliWorkerPort::with_clock(
            CliProviderConfig::agy().with_timeout_secs(CliTimeoutSecs::const_new::<2>()),
            ClockAdvancingSpawner(VecDeque::from([ClockAdvancingHandle {
                clock: Arc::clone(&clock),
                advance_ms: 5,
                kill_calls: Arc::clone(&kill_calls),
                return_output: true,
            }])),
            Arc::clone(&clock),
            Vec::new(),
        );
        let j1 = JobId::const_new::<194>();
        assert_eq!(port.dispatch(make_job(j1, CapabilityId::const_new::<1>(), vec![])), Ok(()));
        assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: j1 }));
        assert_eq!(clock.advance_millis(1_999), MonotonicInstant::from_millis(1_999));
        assert_eq!(
            port.poll_report(),
            Some(WorkerReport::Failed { job: j1, reason: FailureKind::TimedOut })
        );
        assert_eq!(port.in_flight_count(), 0);
        assert_eq!(kill_calls.load(std::sync::atomic::Ordering::Acquire), 0);

        // Case 2: First in-flight job advances clock across second job's deadline during
        // poll_report traversal -> second job sees fresh clock and times out immediately.
        let clock2 = Arc::new(ManualClock::new());
        let kills_a = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let kills_b = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut port2 = ConcurrentCliWorkerPort::with_clock(
            CliProviderConfig::agy().with_timeout_secs(CliTimeoutSecs::const_new::<2>()),
            ClockAdvancingSpawner(VecDeque::from([
                ClockAdvancingHandle {
                    clock: Arc::clone(&clock2),
                    advance_ms: 10,
                    kill_calls: Arc::clone(&kills_a),
                    return_output: false,
                },
                ClockAdvancingHandle {
                    clock: Arc::clone(&clock2),
                    advance_ms: 0,
                    kill_calls: Arc::clone(&kills_b),
                    return_output: true,
                },
            ])),
            Arc::clone(&clock2),
            Vec::new(),
        );
        let ja = JobId::const_new::<195>();
        let jb = JobId::const_new::<196>();
        assert_eq!(port2.dispatch(make_job(ja, CapabilityId::const_new::<1>(), vec![])), Ok(()));
        assert_eq!(port2.dispatch(make_job(jb, CapabilityId::const_new::<1>(), vec![])), Ok(()));
        assert_eq!(port2.poll_report(), Some(WorkerReport::Started { job: ja }));
        assert_eq!(port2.poll_report(), Some(WorkerReport::Started { job: jb }));
        assert_eq!(clock2.advance_millis(1_995), MonotonicInstant::from_millis(1_995));
        assert_eq!(
            port2.poll_report(),
            Some(WorkerReport::Failed { job: jb, reason: FailureKind::TimedOut })
        );
        assert_eq!(kills_b.load(std::sync::atomic::Ordering::Acquire), 1);
    }

    #[test]
    fn next_job_deadline_returns_none_for_synthetic_routes_and_some_for_cli_routes() {
        use symbiote_kernel::EpochMillis;

        use crate::runner::CliTimeoutSecs;

        let syn_transition = TransitionId::const_new::<1>();
        let syn_cap = CapabilityId::const_new::<1>();
        let cli_transition = TransitionId::const_new::<2>();
        let cli_cap = CapabilityId::const_new::<2>();

        let mut router = CapabilityTaskRouter::new();
        assert_eq!(
            router.insert(
                TaskRouteKey::root(syn_transition, syn_cap),
                TaskRoute::Synthetic(SyntheticOutcome::empty(GuardTag::const_new::<1>())),
            ),
            Ok(None)
        );
        assert_eq!(
            router.insert(
                TaskRouteKey::root(cli_transition, cli_cap),
                TaskRoute::Cli(CliTaskRoute::new(None, None)),
            ),
            Ok(None)
        );

        let syn_target = symbiote_runtime::JobDeadlineTarget {
            scope: ROOT_SCOPE_ID,
            transition: syn_transition,
            capability: syn_cap,
        };
        let cli_target = symbiote_runtime::JobDeadlineTarget {
            scope: ROOT_SCOPE_ID,
            transition: cli_transition,
            capability: cli_cap,
        };

        let cfg = CliProviderConfig::agy().with_timeout_secs(CliTimeoutSecs::const_new::<5>());
        let sync_port = CliWorkerPort::new(cfg.clone(), FakeProcessRunner::new(), Vec::new())
            .with_task_router(router.clone());
        assert_eq!(sync_port.next_job_deadline(syn_target), None);
        assert!(sync_port.next_job_deadline(cli_target).is_some());

        let origin = EpochMillis::from_millis(1_700_000_000_000);
        let clock = Arc::new(ManualClock::at_epoch(MonotonicInstant::ZERO, origin));
        let conc_port = ConcurrentCliWorkerPort::with_clock(
            cfg,
            crate::runner::ThreadedProcessSpawner::new(FakeProcessRunner::new()),
            clock,
            Vec::new(),
        )
        .with_task_router(router);
        assert_eq!(conc_port.next_job_deadline(syn_target), None);
        assert_eq!(
            conc_port.next_job_deadline(cli_target),
            Some(origin.saturating_add_millis(5_000))
        );
    }

    #[test]
    fn concurrent_port_enforces_propagated_deadline_across_persistence_and_spawn_lag() {
        use symbiote_kernel::EpochMillis;
        use symbiote_runtime::JobDeadlineTarget;

        use crate::runner::CliTimeoutSecs;

        struct SlowSpawnHandle {
            output: Option<ProcessOutput>,
            killed: bool,
        }

        impl SpawnedProcess for SlowSpawnHandle {
            fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
                Ok(self.output.take())
            }

            fn kill(&mut self) -> Result<(), ProcessError> {
                self.killed = true;
                Ok(())
            }
        }

        struct LaggyBudgetSpawner {
            cap: CliTimeoutSecs,
            clock: Arc<ManualClock>,
            spawn_lag_ms: u64,
            observed: Vec<(CliTimeoutSecs, u64)>,
        }

        impl ProcessSpawner for LaggyBudgetSpawner {
            type Handle = SlowSpawnHandle;

            fn max_timeout(&self) -> Option<CliTimeoutSecs> {
                Some(self.cap)
            }

            fn spawn(&mut self, _spec: &CommandSpec) -> Result<Self::Handle, ProcessError> {
                let _ = self.clock.advance_millis(self.spawn_lag_ms);
                Ok(SlowSpawnHandle {
                    output: Some(ProcessOutput::new(
                        ProcessExit::SUCCESS,
                        r#"{"status":"SUCCESS","response":"{\"outcome\":1,\"context_delta\":[\"late\"]}"}"#,
                        String::new(),
                    )),
                    killed: false,
                })
            }

            fn spawn_with_budget(
                &mut self,
                spec: &CommandSpec,
                timeout: CliTimeoutSecs,
                budget_ms: u64,
            ) -> Result<Self::Handle, ProcessError> {
                self.observed.push((timeout, budget_ms));
                self.spawn(spec)
            }
        }

        let origin = EpochMillis::from_millis(1_700_000_000_000);
        let clock = Arc::new(ManualClock::at_epoch(MonotonicInstant::ZERO, origin));
        let cfg = CliProviderConfig::agy().with_timeout_secs(CliTimeoutSecs::const_new::<10>());
        let cap = CliTimeoutSecs::const_new::<1>();
        let spawner = LaggyBudgetSpawner {
            cap,
            clock: Arc::clone(&clock),
            spawn_lag_ms: 100,
            observed: Vec::new(),
        };
        let mut port =
            ConcurrentCliWorkerPort::with_clock(cfg, spawner, Arc::clone(&clock), Vec::new());

        // T = 0 ms: durable deadline clamps 10 s config against 1 s spawner cap -> 1_000 ms.
        let target = JobDeadlineTarget {
            scope: ROOT_SCOPE_ID,
            transition: TransitionId::const_new::<1>(),
            capability: CapabilityId::const_new::<1>(),
        };
        let durable_deadline = port.next_job_deadline(target);
        assert_eq!(durable_deadline, Some(origin.saturating_add_millis(1_000)));

        // T = 800 ms: persistence lag leaves 200 ms budget; spawn takes +100 ms (to 900 ms)
        // without pushing live_deadline past 1_000 ms.
        let _ = clock.advance_millis(800);
        let j1 = JobId::const_new::<1>();
        let mut job1 = make_job(j1, CapabilityId::const_new::<1>(), vec!["seed"]);
        job1.deadline_epoch_ms = durable_deadline;
        assert_eq!(port.dispatch(job1), Ok(()));
        assert_eq!(port.spawner().observed, vec![(cap, 200)]);
        assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: j1 }));

        // T = 1_100 ms: past durable deadline (1_000 ms) -> TimedOut, never Succeeded.
        let _ = clock.advance_millis(200);
        assert_eq!(
            port.poll_report(),
            Some(WorkerReport::Failed { job: j1, reason: FailureKind::TimedOut })
        );
        assert_eq!(port.in_flight_count(), 0);

        // Already-expired dispatch fails TimedOut immediately without spawning.
        let j2 = JobId::const_new::<2>();
        let mut job2 = make_job(j2, CapabilityId::const_new::<1>(), vec!["expired"]);
        job2.deadline_epoch_ms = durable_deadline;
        assert_eq!(port.dispatch(job2), Ok(()));
        assert_eq!(port.spawner().observed.len(), 1);
        assert_eq!(
            port.poll_report(),
            Some(WorkerReport::Failed { job: j2, reason: FailureKind::TimedOut })
        );
        assert_eq!(port.in_flight_count(), 0);
    }

    #[test]
    fn stopping_state_kill_retries_are_bounded_and_never_fabricate_cancel_ack() {
        // Persistent kill failure on cancel stops retrying kill() after
        // MAX_STOPPING_KILL_ATTEMPTS while retaining ownership and capacity
        // until the underlying process actually exits.
        #[derive(Clone)]
        struct CountingRefuseStopHandle {
            kill_calls: Arc<std::sync::atomic::AtomicUsize>,
            released: Arc<std::sync::atomic::AtomicBool>,
        }
        impl SpawnedProcess for CountingRefuseStopHandle {
            fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
                if self.released.load(std::sync::atomic::Ordering::Acquire) {
                    Ok(Some(ProcessOutput::new(
                        ProcessExit::Signaled,
                        String::new(),
                        String::new(),
                    )))
                } else {
                    Ok(None)
                }
            }
            fn kill(&mut self) -> Result<(), ProcessError> {
                let _ = self.kill_calls.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                Err(ProcessError::IoFailed("EPERM".to_owned()))
            }
            fn poll_stop_status(&mut self) -> crate::runner::ProcessStopStatus {
                match self.try_wait() {
                    Ok(Some(output)) => {
                        crate::runner::ProcessStopStatus::confirmed_with_output(output)
                    }
                    Ok(None) => crate::runner::ProcessStopStatus::StillRunning,
                    Err(_) => crate::runner::ProcessStopStatus::Inconclusive,
                }
            }
        }
        struct CountingRefuseSpawner(Option<CountingRefuseStopHandle>);
        impl ProcessSpawner for CountingRefuseSpawner {
            type Handle = CountingRefuseStopHandle;
            fn spawn(&mut self, _: &CommandSpec) -> Result<Self::Handle, ProcessError> {
                self.0.take().ok_or(ProcessError::NoScriptedResponse)
            }
        }

        let kill_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let released = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let spawner = CountingRefuseSpawner(Some(CountingRefuseStopHandle {
            kill_calls: Arc::clone(&kill_calls),
            released: Arc::clone(&released),
        }));
        let mut port = ConcurrentCliWorkerPort::new(CliProviderConfig::agy(), spawner, Vec::new());

        let job = JobId::const_new::<1>();
        assert_eq!(port.dispatch(make_job(job, CapabilityId::const_new::<1>(), vec![])), Ok(()));
        assert_eq!(port.poll_report(), Some(WorkerReport::Started { job }));

        // Initial send_cancel fails kill() and enters Stopping.
        with_cancel_event(|ev| port.send_cancel(job, CancelSignal::Requested(ev)));
        assert_eq!(kill_calls.load(std::sync::atomic::Ordering::Acquire), 1);

        // Exhaust all MAX_STOPPING_KILL_ATTEMPTS poll retries plus extra polls:
        // kill() stops retrying at 1 + MAX_STOPPING_KILL_ATTEMPTS, and ownership
        // stays held without emitting a premature failure or CancelAcknowledged.
        for _ in 0..usize::from(MAX_STOPPING_KILL_ATTEMPTS) + 8 {
            assert_eq!(port.poll_report(), None);
            assert_eq!(port.in_flight_count(), 1);
            assert_eq!(port.job_ownership(job), WorkerJobOwnership::Owned);
            assert_eq!(
                port.retention_state(),
                symbiote_runtime::WorkerRetentionState::RetainingWork
            );
        }
        assert_eq!(
            kill_calls.load(std::sync::atomic::Ordering::Acquire),
            1 + usize::from(MAX_STOPPING_KILL_ATTEMPTS)
        );

        // Once parked in UnconfirmedStop, send_cancel does not retry kill().
        with_cancel_event(|ev| port.send_cancel(job, CancelSignal::Requested(ev)));
        assert_eq!(
            kill_calls.load(std::sync::atomic::Ordering::Acquire),
            1 + usize::from(MAX_STOPPING_KILL_ATTEMPTS)
        );
        assert_eq!(port.in_flight_count(), 1);

        // Once the process actually exits, poll_report emits the confirmed terminal
        // report (never CancelAcknowledged) and releases capacity.
        released.store(true, std::sync::atomic::Ordering::Release);
        assert_eq!(
            port.poll_report(),
            Some(WorkerReport::Failed { job, reason: FailureKind::CapabilityError })
        );
        assert_eq!(port.poll_report(), None);
        assert_eq!(port.in_flight_count(), 0);
        assert_eq!(port.job_ownership(job), WorkerJobOwnership::Unknown);
        assert_eq!(port.retention_state(), symbiote_runtime::WorkerRetentionState::Clean);
    }

    #[test]
    fn agy_workers_embed_standard_schema_matching_json_schema_flag() {
        let expected = symbiote_provider_contract::provider_response_json_schema();
        let marker = "Return only one JSON object matching this schema:\n";
        let ok_stdout =
            r#"{"status":"SUCCESS","response":"{\"outcome\":1,\"context_delta\":[\"agy-ok\"]}"}"#;

        let mut sync_runner = FakeProcessRunner::new();
        sync_runner.push_stdout(ok_stdout);
        let mut sync_port = CliWorkerPort::new(CliProviderConfig::agy(), sync_runner, Vec::new());
        let sync_job = make_job(JobId::const_new::<1>(), CapabilityId::const_new::<1>(), vec![]);
        assert_eq!(sync_port.dispatch(sync_job), Ok(()));
        assert_eq!(
            sync_port.poll_report(),
            Some(WorkerReport::Started { job: JobId::const_new::<1>() })
        );
        assert!(matches!(sync_port.poll_report(), Some(WorkerReport::Succeeded { .. })));

        let mut conc_runner = FakeProcessRunner::new();
        conc_runner.push_stdout(ok_stdout);
        let mut conc_port =
            ConcurrentCliWorkerPort::from_runner(CliProviderConfig::agy(), conc_runner, Vec::new());
        let conc_job = make_job(JobId::const_new::<2>(), CapabilityId::const_new::<1>(), vec![]);
        assert_eq!(conc_port.dispatch(conc_job), Ok(()));
        assert_eq!(
            conc_port.poll_report(),
            Some(WorkerReport::Started { job: JobId::const_new::<2>() })
        );
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let conc_terminal = loop {
            if let Some(report) = conc_port.poll_report() {
                break report;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for concurrent terminal report"
            );
            std::thread::yield_now();
        };
        assert!(matches!(conc_terminal, WorkerReport::Succeeded { .. }));

        for recorded in [sync_port.runner().recorded(), conc_port.spawner().runner().recorded()] {
            assert_eq!(recorded.len(), 1);
            let spec = &recorded[0];
            let flag_schema = spec
                .args
                .windows(2)
                .find_map(|pair| (pair[0] == "--json-schema").then(|| pair[1].clone()))
                .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok());
            let prompt_schema = spec
                .args
                .iter()
                .find_map(|arg| arg.strip_prefix("--print="))
                .and_then(|prompt| prompt.split_once(marker))
                .and_then(|(_, body)| serde_json::from_str::<serde_json::Value>(body).ok());

            assert_eq!(flag_schema.as_ref(), Some(&expected));
            assert_eq!(prompt_schema, flag_schema);
            let input_port = prompt_schema.as_ref().and_then(|s| s.pointer("/$defs/InputPort"));
            let required =
                input_port.and_then(|d| d.get("required")).and_then(serde_json::Value::as_array);
            assert_eq!(
                required,
                Some(&vec![serde_json::json!("place"), serde_json::json!("kind")])
            );
            assert_eq!(
                input_port
                    .and_then(|d| d.pointer("/properties/guard/anyOf"))
                    .and_then(serde_json::Value::as_array),
                None
            );
        }
    }

    #[test]
    fn codex_workers_embed_strict_schema_matching_output_schema_file() {
        #[derive(Clone)]
        struct ObservedCodexRun {
            prompt: String,
            file_schema: Option<serde_json::Value>,
        }

        #[derive(Clone)]
        struct PromptAndSchemaRunner {
            observed: Arc<Mutex<Vec<ObservedCodexRun>>>,
        }

        impl ProcessRunner for PromptAndSchemaRunner {
            fn run(&mut self, spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
                let file_schema = spec
                    .args
                    .windows(2)
                    .find_map(|pair| (pair[0] == "--output-schema").then(|| pair[1].clone()))
                    .and_then(|path| std::fs::read_to_string(path).ok())
                    .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok());
                if let Ok(mut guard) = self.observed.lock() {
                    guard.push(ObservedCodexRun {
                        prompt: spec.stdin.as_str().to_owned(),
                        file_schema,
                    });
                }
                Ok(ProcessOutput::new(
                    ProcessExit::SUCCESS,
                    r#"{"outcome":1,"context_delta":["codex-ok"],"expansion":null}"#,
                    String::new(),
                ))
            }
        }

        let expected = symbiote_provider_contract::provider_response_openai_strict_schema();
        let marker = "Return only one JSON object matching this schema:\n";

        let sync_observed = Arc::new(Mutex::new(Vec::new()));
        let mut sync_port = CliWorkerPort::new(
            CliProviderConfig::codex(),
            PromptAndSchemaRunner { observed: Arc::clone(&sync_observed) },
            Vec::new(),
        );
        let sync_job = make_job(JobId::const_new::<1>(), CapabilityId::const_new::<1>(), vec![]);
        assert_eq!(sync_port.dispatch(sync_job), Ok(()));
        assert_eq!(
            sync_port.poll_report(),
            Some(WorkerReport::Started { job: JobId::const_new::<1>() })
        );
        assert!(matches!(sync_port.poll_report(), Some(WorkerReport::Succeeded { .. })));

        let conc_observed = Arc::new(Mutex::new(Vec::new()));
        let mut conc_port = ConcurrentCliWorkerPort::from_runner(
            CliProviderConfig::codex(),
            PromptAndSchemaRunner { observed: Arc::clone(&conc_observed) },
            Vec::new(),
        );
        let conc_job = make_job(JobId::const_new::<2>(), CapabilityId::const_new::<1>(), vec![]);
        assert_eq!(conc_port.dispatch(conc_job), Ok(()));
        assert_eq!(
            conc_port.poll_report(),
            Some(WorkerReport::Started { job: JobId::const_new::<2>() })
        );
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let conc_terminal = loop {
            if let Some(report) = conc_port.poll_report() {
                break report;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for concurrent terminal report"
            );
            std::thread::yield_now();
        };
        assert!(matches!(conc_terminal, WorkerReport::Succeeded { .. }));

        for bucket in [sync_observed, conc_observed] {
            let entries = bucket.lock().ok().map_or_default(|g| g.clone());
            assert_eq!(entries.len(), 1);
            let run = &entries[0];
            let prompt_schema = run
                .prompt
                .split_once(marker)
                .and_then(|(_, body)| serde_json::from_str::<serde_json::Value>(body).ok());

            assert_eq!(run.file_schema.as_ref(), Some(&expected));
            assert_eq!(prompt_schema, run.file_schema);
            let input_port = prompt_schema.as_ref().and_then(|s| s.pointer("/$defs/InputPort"));
            let required =
                input_port.and_then(|d| d.get("required")).and_then(serde_json::Value::as_array);
            assert!(required.is_some_and(|req| req.contains(&serde_json::json!("guard"))));
            assert!(
                input_port
                    .and_then(|d| d.pointer("/properties/guard/anyOf"))
                    .and_then(serde_json::Value::as_array)
                    .is_some_and(|variants| {
                        variants.iter().any(|v| v == &serde_json::json!({"type": "null"}))
                    })
            );
        }
    }

    #[test]
    fn repeated_send_cancel_consumes_cli_stop_retry_budget() {
        #[derive(Clone)]
        struct CountingFailKillHandle {
            kill_calls: Arc<std::sync::atomic::AtomicUsize>,
        }
        impl SpawnedProcess for CountingFailKillHandle {
            fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
                Ok(None)
            }
            fn kill(&mut self) -> Result<(), ProcessError> {
                let _ = self.kill_calls.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                Err(ProcessError::IoFailed("EPERM".to_owned()))
            }
        }
        struct SingleSpawner(Option<CountingFailKillHandle>);
        impl ProcessSpawner for SingleSpawner {
            type Handle = CountingFailKillHandle;
            fn spawn(&mut self, _: &CommandSpec) -> Result<Self::Handle, ProcessError> {
                self.0.take().ok_or(ProcessError::NoScriptedResponse)
            }
        }

        let kill_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut port = ConcurrentCliWorkerPort::new(
            CliProviderConfig::agy(),
            SingleSpawner(Some(CountingFailKillHandle { kill_calls: Arc::clone(&kill_calls) })),
            Vec::new(),
        );
        let job = JobId::const_new::<1>();
        assert_eq!(port.dispatch(make_job(job, CapabilityId::const_new::<1>(), vec![])), Ok(()));
        assert_eq!(port.poll_report(), Some(WorkerReport::Started { job }));

        with_cancel_event(|ev| {
            for _ in 0..usize::from(MAX_STOPPING_KILL_ATTEMPTS) + 10 {
                port.send_cancel(job, CancelSignal::Requested(ev));
            }
        });
        assert_eq!(
            kill_calls.load(std::sync::atomic::Ordering::Acquire),
            1 + usize::from(MAX_STOPPING_KILL_ATTEMPTS)
        );
        assert_eq!(port.poll_report(), None);
        assert_eq!(
            kill_calls.load(std::sync::atomic::Ordering::Acquire),
            1 + usize::from(MAX_STOPPING_KILL_ATTEMPTS)
        );
        assert_eq!(port.in_flight_count(), 1);
        assert_eq!(port.job_ownership(job), WorkerJobOwnership::Owned);
    }

    #[test]
    fn late_poll_after_deadline_rejects_succeeding_cli_output() {
        let timeout = CliTimeoutSecs::const_new::<2>();
        let clock = Arc::new(ManualClock::new());
        let killed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let ready_output = ProcessOutput::new(
            ProcessExit::SUCCESS,
            serde_json::json!({
                "status": "SUCCESS",
                "conversation_id": "conv-late",
                "structured_output": { "outcome": 1, "context_delta": ["late"] }
            })
            .to_string(),
            String::new(),
        );
        let mut spawner = ScriptedSpawner::default();
        spawner
            .next
            .push_back(Ok(ScriptedHandle::new(Some(Ok(ready_output)), Arc::clone(&killed))));
        let mut port = ConcurrentCliWorkerPort::with_clock(
            CliProviderConfig::agy().with_timeout_secs(timeout),
            spawner,
            Arc::clone(&clock),
            Vec::new(),
        );

        let job = JobId::const_new::<1>();
        assert_eq!(port.dispatch(make_job(job, CapabilityId::const_new::<1>(), vec![])), Ok(()));
        assert_eq!(port.poll_report(), Some(WorkerReport::Started { job }));

        // Advance past deadline before polling: even though try_wait would return
        // a valid exit-0 receipt, hard deadline wins and kills the handle.
        assert_eq!(clock.advance_millis(2_500), MonotonicInstant::from_millis(2_500));
        assert_eq!(
            port.poll_report(),
            Some(WorkerReport::Failed { job, reason: FailureKind::TimedOut })
        );
        assert!(killed.load(std::sync::atomic::Ordering::Acquire));
        assert_eq!(
            port.failure_diagnostic(job).map(CliFailureDiagnostic::class),
            Some(CliFailureClass::TimedOut)
        );
        assert_eq!(port.in_flight_count(), 0);
    }

    #[test]
    fn next_job_deadline_does_not_block_while_shared_runner_mutex_is_held() {
        use std::sync::mpsc;

        use symbiote_runtime::{EpochMillis, JobDeadlineTarget};

        use crate::runner::{SharedProcessRunner, ThreadedProcessSpawner};

        struct CappedBlockingRunner {
            ceiling: CliTimeoutSecs,
            gate: Option<(mpsc::SyncSender<()>, mpsc::Receiver<()>)>,
        }

        impl ProcessRunner for CappedBlockingRunner {
            fn max_timeout(&self) -> Option<CliTimeoutSecs> {
                Some(self.ceiling)
            }

            fn run(&mut self, _spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
                if let Some((entered_tx, release_rx)) = self.gate.take() {
                    let _ = entered_tx.send(());
                    let _ = release_rx.recv();
                }
                Ok(ProcessOutput::new(
                    ProcessExit::SUCCESS,
                    serde_json::json!({
                        "status": "SUCCESS",
                        "conversation_id": "conv-nonblocking",
                        "structured_output": { "outcome": 1, "context_delta": ["done"] }
                    })
                    .to_string(),
                    String::new(),
                ))
            }
        }

        let origin = EpochMillis::from_millis(1_700_000_000_000);
        let clock = Arc::new(ManualClock::at_epoch(MonotonicInstant::ZERO, origin));
        let (entered_tx, entered_rx) = mpsc::sync_channel::<()>(1);
        let (release_tx, release_rx) = mpsc::sync_channel::<()>(1);
        let shared = SharedProcessRunner::new(CappedBlockingRunner {
            ceiling: CliTimeoutSecs::const_new::<3>(),
            gate: Some((entered_tx, release_rx)),
        });
        let spawner = ThreadedProcessSpawner::new(shared.clone());
        let mut port = ConcurrentCliWorkerPort::with_clock(
            CliProviderConfig::agy().with_timeout_secs(CliTimeoutSecs::const_new::<30>()),
            spawner,
            Arc::clone(&clock),
            Vec::new(),
        );
        let sync_port = CliWorkerPort::with_clock(
            CliProviderConfig::agy().with_timeout_secs(CliTimeoutSecs::const_new::<30>()),
            shared.clone(),
            Arc::clone(&clock),
            Vec::new(),
        );

        let job_a = JobId::const_new::<1>();
        let job_b = JobId::const_new::<2>();
        assert_eq!(port.dispatch(make_job(job_a, CapabilityId::const_new::<1>(), vec![])), Ok(()));
        assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: job_a }));
        assert_eq!(entered_rx.recv_timeout(Duration::from_secs(5)), Ok(()));

        // While Job A holds the shared execution mutex, timeout ceiling remains identical
        // lock-free on the runner, synchronous worker, concurrent worker, and newly
        // constructed threaded spawners.
        let target_b = JobDeadlineTarget {
            scope: ROOT_SCOPE_ID,
            transition: TransitionId::const_new::<2>(),
            capability: CapabilityId::const_new::<2>(),
        };
        let expected_deadline = Some(origin.saturating_add_millis(3_000));
        assert_eq!(shared.max_timeout(), Some(CliTimeoutSecs::const_new::<3>()));
        assert_eq!(sync_port.next_job_deadline(target_b), expected_deadline);
        assert_eq!(port.next_job_deadline(target_b), expected_deadline);
        let contended_spawner = ThreadedProcessSpawner::new(shared.clone());
        assert_eq!(contended_spawner.max_timeout(), Some(CliTimeoutSecs::const_new::<3>()));
        assert_eq!(port.dispatch(make_job(job_b, CapabilityId::const_new::<2>(), vec![])), Ok(()));
        assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: job_b }));

        let _ = release_tx.send(());
        let mut finished = 0usize;
        let wait_limit = Instant::now() + Duration::from_secs(5);
        while finished < 2 {
            assert!(Instant::now() < wait_limit, "timed out waiting for jobs A and B");
            if let Some(WorkerReport::Succeeded { .. }) = port.poll_report() {
                finished += 1;
            } else {
                thread::sleep(Duration::from_millis(1));
            }
        }
        // Ceiling stays identical after releasing the execution mutex too.
        assert_eq!(shared.max_timeout(), Some(CliTimeoutSecs::const_new::<3>()));
        assert_eq!(sync_port.next_job_deadline(target_b), expected_deadline);
        assert_eq!(port.in_flight_count(), 0);
    }

    /// Clock whose monotonic and wall times move separately.
    #[derive(Default)]
    struct SplitClock {
        mono_ms: std::sync::atomic::AtomicU64,
        wall_ms: std::sync::atomic::AtomicU64,
    }

    impl ClockPort for SplitClock {
        fn now(&self) -> MonotonicInstant {
            MonotonicInstant::from_millis(self.mono_ms.load(std::sync::atomic::Ordering::Acquire))
        }

        fn now_epoch_millis(&self) -> symbiote_kernel::EpochMillis {
            let wall_ms = self.wall_ms.load(std::sync::atomic::Ordering::Acquire);
            symbiote_kernel::EpochMillis::from_millis(wall_ms)
        }

        fn sleep(&self, _duration: Duration) {}
    }

    /// Fails each run when one of the clock's times passes the limit of the job, with a stop
    /// that `state` confirms.
    struct LateFailure {
        clock: Arc<SplitClock>,
        wall: bool,
        state: Arc<std::sync::atomic::AtomicU8>,
    }

    impl LateFailure {
        fn fail(&self) -> crate::runner::ProcessFailure {
            let time = if self.wall { &self.clock.wall_ms } else { &self.clock.mono_ms };
            time.store(1_001, std::sync::atomic::Ordering::Release);
            crate::runner::ProcessFailure::with_unconfirmed_stop(
                ProcessError::UnconfirmedTermination("init EPERM".to_owned()),
                crate::runner::BoxedSpawnedProcess::new(Box::new(GatedUnconfirmedHandle(
                    Arc::clone(&self.state),
                ))),
            )
        }
    }

    impl ProcessRunner for LateFailure {
        fn run(&mut self, _spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
            Err(ProcessError::NoScriptedResponse)
        }

        fn run_with_stop_handle(
            &mut self,
            _spec: &CommandSpec,
            _timeout: Option<CliTimeoutSecs>,
            _budget_ms: Option<u64>,
            _cancelled: Option<&std::sync::atomic::AtomicBool>,
        ) -> Result<Option<ProcessOutput>, crate::runner::ProcessFailure> {
            Err(self.fail())
        }
    }

    impl ProcessSpawner for LateFailure {
        type Handle = GatedUnconfirmedHandle;

        fn spawn(&mut self, _spec: &CommandSpec) -> Result<Self::Handle, ProcessError> {
            Err(ProcessError::NoScriptedResponse)
        }

        fn spawn_with_stop_handle(
            &mut self,
            _spec: &CommandSpec,
            _timeout: Option<CliTimeoutSecs>,
            _budget_ms: Option<u64>,
        ) -> Result<Self::Handle, crate::runner::ProcessFailure> {
            Err(self.fail())
        }
    }

    #[test]
    fn both_workers_report_a_start_that_fails_after_the_time_limit_as_timed_out() {
        fn report<W: WorkerPort<String>>(
            mut worker: W,
            state: &std::sync::atomic::AtomicU8,
        ) -> Option<WorkerReport<String>> {
            let job = JobId::const_new::<1>();
            let mut dispatched = make_job(job, CapabilityId::const_new::<1>(), vec![]);
            dispatched.deadline_epoch_ms = Some(symbiote_kernel::EpochMillis::from_millis(1_000));
            assert_eq!(worker.dispatch(dispatched), Ok(()));
            assert_eq!(worker.poll_report(), Some(WorkerReport::Started { job }));
            assert_eq!(worker.poll_report(), None);
            state.store(2, std::sync::atomic::Ordering::Release);
            worker.poll_report()
        }

        let parts = |wall| {
            let clock = Arc::new(SplitClock::default());
            let state = Arc::new(std::sync::atomic::AtomicU8::new(0));
            let port = LateFailure { clock: Arc::clone(&clock), wall, state: Arc::clone(&state) };
            (port, clock, state)
        };
        let timed_out = Some(WorkerReport::Failed {
            job: JobId::const_new::<1>(),
            reason: FailureKind::TimedOut,
        });

        let config = CliProviderConfig::agy().with_timeout_secs(CliTimeoutSecs::const_new::<2>());
        for wall in [false, true] {
            let (port, clock, state) = parts(wall);
            let sync = CliWorkerPort::with_clock(config.clone(), port, clock, Vec::new());
            assert_eq!(report(sync, &state), timed_out);
            let (port, clock, state) = parts(wall);
            let concurrent =
                ConcurrentCliWorkerPort::with_clock(config.clone(), port, clock, Vec::new());
            assert_eq!(report(concurrent, &state), timed_out);
        }
    }

    #[test]
    fn concurrent_cli_worker_retains_capacity_on_unconfirmed_spawn_init_error() {
        use std::sync::atomic::{AtomicU8, Ordering};

        use symbiote_runtime::WorkerRetentionState;

        struct InitFailSpawner {
            state: Arc<AtomicU8>,
        }

        impl ProcessSpawner for InitFailSpawner {
            type Handle = GatedUnconfirmedHandle;

            fn spawn(&mut self, _spec: &CommandSpec) -> Result<Self::Handle, ProcessError> {
                Err(ProcessError::UnconfirmedTermination("init EPERM".to_owned()))
            }

            fn spawn_with_stop_handle(
                &mut self,
                _spec: &CommandSpec,
                _timeout: Option<CliTimeoutSecs>,
                _budget_ms: Option<u64>,
            ) -> Result<Self::Handle, crate::runner::ProcessFailure> {
                Err(crate::runner::ProcessFailure::with_unconfirmed_stop(
                    ProcessError::UnconfirmedTermination("init EPERM".to_owned()),
                    crate::runner::BoxedSpawnedProcess::new(Box::new(GatedUnconfirmedHandle(
                        Arc::clone(&self.state),
                    ))),
                ))
            }
        }

        let init_state = Arc::new(AtomicU8::new(0));
        let mut conc_port = ConcurrentCliWorkerPort::new(
            CliProviderConfig::agy(),
            InitFailSpawner { state: Arc::clone(&init_state) },
            Vec::new(),
        );
        let init_job = JobId::const_new::<2>();
        assert_eq!(
            conc_port.dispatch(make_job(init_job, CapabilityId::const_new::<1>(), vec![])),
            Ok(())
        );
        assert_eq!(conc_port.poll_report(), Some(WorkerReport::Started { job: init_job }));
        assert_eq!(conc_port.in_flight_count(), 1);
        assert_eq!(conc_port.job_ownership(init_job), WorkerJobOwnership::Owned);
        assert_eq!(conc_port.retention_state(), WorkerRetentionState::RetainingWork);
        conc_port.send_cancel(init_job, CancelSignal::FenceRetired);
        assert_eq!(conc_port.poll_report(), None);

        init_state.store(2, Ordering::Release);
        assert_eq!(
            conc_port.poll_report(),
            Some(WorkerReport::Failed { job: init_job, reason: FailureKind::CapabilityError })
        );
        assert_eq!(conc_port.in_flight_count(), 0);
        assert_eq!(conc_port.retention_state(), WorkerRetentionState::Clean);
    }

    #[test]
    fn concurrent_cli_worker_retains_live_stop_handle_for_non_unconfirmed_error() {
        use std::sync::atomic::{AtomicU8, Ordering};

        use symbiote_runtime::WorkerRetentionState;

        struct IoPipeWithHandleSpawner {
            state: Arc<AtomicU8>,
        }

        impl ProcessSpawner for IoPipeWithHandleSpawner {
            type Handle = GatedUnconfirmedHandle;

            fn spawn(&mut self, _spec: &CommandSpec) -> Result<Self::Handle, ProcessError> {
                Err(ProcessError::IoFailed("pipe".to_owned()))
            }

            fn spawn_with_stop_handle(
                &mut self,
                _spec: &CommandSpec,
                _timeout: Option<CliTimeoutSecs>,
                _budget_ms: Option<u64>,
            ) -> Result<Self::Handle, crate::runner::ProcessFailure> {
                Err(crate::runner::ProcessFailure::with_unconfirmed_stop(
                    ProcessError::IoFailed("pipe".to_owned()),
                    crate::runner::BoxedSpawnedProcess::new(Box::new(GatedUnconfirmedHandle(
                        Arc::clone(&self.state),
                    ))),
                ))
            }
        }

        let conc_state = Arc::new(AtomicU8::new(0));
        let mut conc_port = ConcurrentCliWorkerPort::new(
            CliProviderConfig::agy(),
            IoPipeWithHandleSpawner { state: Arc::clone(&conc_state) },
            Vec::new(),
        );
        let conc_job = JobId::const_new::<12>();
        assert_eq!(
            conc_port.dispatch(make_job(conc_job, CapabilityId::const_new::<1>(), vec![])),
            Ok(())
        );
        assert_eq!(conc_port.poll_report(), Some(WorkerReport::Started { job: conc_job }));
        assert_eq!(conc_port.in_flight_count(), 1);
        assert_eq!(conc_port.job_ownership(conc_job), WorkerJobOwnership::Owned);
        assert_eq!(conc_port.retention_state(), WorkerRetentionState::RetainingWork);
        assert_eq!(conc_port.poll_report(), None);
        conc_state.store(2, Ordering::Release);
        assert_eq!(
            conc_port.poll_report(),
            Some(WorkerReport::Failed { job: conc_job, reason: FailureKind::CapabilityError })
        );
        assert_eq!(conc_port.in_flight_count(), 0);
        assert_eq!(conc_port.retention_state(), WorkerRetentionState::Clean);
    }

    #[test]
    fn concurrent_cli_worker_retains_capacity_on_threaded_unconfirmed_without_handle() {
        use std::sync::mpsc;

        use symbiote_runtime::WorkerRetentionState;

        use crate::ThreadedProcessSpawner;

        #[derive(Clone)]
        struct HandlelessUnconfirmedRunner;

        impl ProcessRunner for HandlelessUnconfirmedRunner {
            fn run(&mut self, _spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
                Err(ProcessError::UnconfirmedTermination("no stop handle".to_owned()))
            }
        }

        struct JoinSignalingCliSpawner {
            inner: ThreadedProcessSpawner<HandlelessUnconfirmedRunner>,
            join_done_tx: Option<mpsc::SyncSender<()>>,
        }

        impl ProcessSpawner for JoinSignalingCliSpawner {
            type Handle = crate::ThreadedProcessHandle;

            fn spawn(&mut self, spec: &CommandSpec) -> Result<Self::Handle, ProcessError> {
                if let Some(tx) = self.join_done_tx.take() {
                    self.inner.spawn_with_join_signal(spec, None, None, None, tx)
                } else {
                    self.inner.spawn(spec)
                }
            }

            fn spawn_with_env_policy(
                &mut self,
                spec: &CommandSpec,
                env_policy: &crate::ChildEnvPolicy,
                timeout: Option<CliTimeoutSecs>,
                budget_ms: Option<u64>,
            ) -> Result<Self::Handle, crate::runner::ProcessFailure> {
                if let Some(tx) = self.join_done_tx.take() {
                    self.inner
                        .spawn_with_join_signal(spec, Some(env_policy), timeout, budget_ms, tx)
                        .map_err(crate::runner::ProcessFailure::from_error)
                } else {
                    self.inner.spawn_with_env_policy(spec, env_policy, timeout, budget_ms)
                }
            }
        }

        let (join_done_tx, join_done_rx) = mpsc::sync_channel::<()>(1);
        let spawner = JoinSignalingCliSpawner {
            inner: ThreadedProcessSpawner::new(HandlelessUnconfirmedRunner),
            join_done_tx: Some(join_done_tx),
        };
        let mut port = ConcurrentCliWorkerPort::new(CliProviderConfig::agy(), spawner, Vec::new());
        let job = JobId::const_new::<7>();
        assert_eq!(port.dispatch(make_job(job, CapabilityId::const_new::<1>(), vec![])), Ok(()));
        assert_eq!(port.poll_report(), Some(WorkerReport::Started { job }));

        // Synchronize on actual worker thread join + exited_tx signal completion.
        assert_eq!(join_done_rx.recv_timeout(Duration::from_secs(5)), Ok(()));
        assert_eq!(port.poll_report(), None);
        assert_eq!(port.poll_report(), None);
        assert_eq!(port.job_ownership(job), WorkerJobOwnership::Owned);
        assert_eq!(port.retention_state(), WorkerRetentionState::RetainingWork);
        assert_eq!(port.in_flight_count(), 1);

        port.send_cancel(job, CancelSignal::FenceRetired);
        assert_eq!(port.poll_report(), None);
        assert_eq!(port.job_ownership(job), WorkerJobOwnership::Owned);
        assert_eq!(port.retention_state(), WorkerRetentionState::RetainingWork);
        assert_eq!(port.in_flight_count(), 1);
    }

    struct RestrictedProcChild {
        reaps: Arc<std::sync::atomic::AtomicUsize>,
        kills: Arc<std::sync::atomic::AtomicUsize>,
        descendant_alive: Arc<std::sync::atomic::AtomicBool>,
        reaped: bool,
    }

    impl crate::ManagedChildPort for RestrictedProcChild {
        fn poll_leader_state(&mut self) -> std::io::Result<crate::LeaderPollStatus> {
            if self.reaped {
                Ok(crate::LeaderPollStatus::Reaped(crate::ProcessExit::Signaled))
            } else {
                Ok(crate::LeaderPollStatus::ExitedUnreaped)
            }
        }

        fn try_wait_exit(&mut self) -> std::io::Result<Option<crate::ProcessExit>> {
            self.reaps.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
            self.reaped = true;
            Ok(Some(crate::ProcessExit::Signaled))
        }

        fn kill_process_group(&mut self) -> std::io::Result<crate::GroupKillOutcome> {
            self.kills.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
            Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied, "EPERM"))
        }

        fn kill_direct_child(&mut self) -> std::io::Result<()> {
            Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied, "EPERM"))
        }

        fn probe_group_stopped(&mut self) -> std::io::Result<crate::GroupProbeStatus> {
            Ok(crate::GroupProbeStatus::RestrictedVisibility)
        }

        fn probe_reaped_group_absent(&mut self) -> std::io::Result<bool> {
            Ok(!self.descendant_alive.load(std::sync::atomic::Ordering::Acquire))
        }

        fn adopt_orphan_on_drop(&self) -> bool {
            false
        }
    }

    struct RestrictedProcControl {
        reaps: Arc<std::sync::atomic::AtomicUsize>,
        kills: Arc<std::sync::atomic::AtomicUsize>,
        descendant_alive: Arc<std::sync::atomic::AtomicBool>,
    }

    impl crate::ProcessControlPort for RestrictedProcControl {
        type Child = RestrictedProcChild;

        fn spawn_child(
            &mut self,
            _spec: &CommandSpec,
            _env_policy: &crate::ChildEnvPolicy,
        ) -> std::io::Result<Self::Child> {
            Ok(RestrictedProcChild {
                reaps: Arc::clone(&self.reaps),
                kills: Arc::clone(&self.kills),
                descendant_alive: Arc::clone(&self.descendant_alive),
                reaped: false,
            })
        }

        fn start_stdin(
            &mut self,
            _child: &mut Self::Child,
            _stdin: &crate::CommandStdin,
        ) -> std::io::Result<Option<crate::ChildStdinStream>> {
            Ok(None)
        }

        fn start_stdout(
            &mut self,
            _child: &mut Self::Child,
        ) -> std::io::Result<Option<crate::ChildOutputStream>> {
            Ok(None)
        }

        fn start_stderr(
            &mut self,
            _child: &mut Self::Child,
        ) -> std::io::Result<Option<crate::ChildOutputStream>> {
            Ok(None)
        }
    }

    #[test]
    fn concurrent_cli_worker_confirms_restricted_proc_exited_leader_after_kill_exhaustion() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        use symbiote_runtime::WorkerRetentionState;

        use crate::StdProcessRunner;

        let reaps = Arc::new(AtomicUsize::new(0));
        let kills = Arc::new(AtomicUsize::new(0));
        let descendant_alive = Arc::new(AtomicBool::new(true));
        let clock = Arc::new(ManualClock::new());
        let spawner = StdProcessRunner::with_clock_and_control(
            Arc::clone(&clock),
            RestrictedProcControl {
                reaps: Arc::clone(&reaps),
                kills: Arc::clone(&kills),
                descendant_alive: Arc::clone(&descendant_alive),
            },
        );
        let mut port = ConcurrentCliWorkerPort::with_clock(
            CliProviderConfig::agy(),
            spawner,
            clock,
            Vec::new(),
        );
        let job = JobId::const_new::<8>();
        assert_eq!(port.dispatch(make_job(job, CapabilityId::const_new::<1>(), vec![])), Ok(()));
        assert_eq!(port.poll_report(), Some(WorkerReport::Started { job }));

        with_cancel_event(|cancel_event| {
            // Cancel triggers initial kill + MAX_STOPPING_KILL_ATTEMPTS retries.
            port.send_cancel(job, CancelSignal::Requested(cancel_event));
            for _ in 0..super::super::MAX_STOPPING_KILL_ATTEMPTS {
                assert_eq!(port.poll_report(), None);
            }
            assert_eq!(
                kills.load(Ordering::Acquire),
                1 + usize::from(super::super::MAX_STOPPING_KILL_ATTEMPTS)
            );
            assert_eq!(reaps.load(Ordering::Acquire), 0);

            // First post-exhaustion poll reaps the exited leader and retains capacity while
            // the descendant remains alive, issuing zero additional kills.
            assert_eq!(port.poll_report(), None);
            assert_eq!(reaps.load(Ordering::Acquire), 1);
            assert_eq!(
                kills.load(Ordering::Acquire),
                1 + usize::from(super::super::MAX_STOPPING_KILL_ATTEMPTS)
            );
            assert_eq!(port.in_flight_count(), 1);
            assert_eq!(port.retention_state(), WorkerRetentionState::RetainingWork);

            // Once the descendant exits (ESRCH), the next poll confirms stop and releases capacity.
            // The leader had exited before the first kill, so its own empty output is the result.
            descendant_alive.store(false, Ordering::Release);
            assert_eq!(
                port.poll_report(),
                Some(WorkerReport::Failed { job, reason: FailureKind::CapabilityError })
            );
            assert_eq!(port.in_flight_count(), 0);
            assert_eq!(port.retention_state(), WorkerRetentionState::Clean);
            assert_eq!(
                kills.load(Ordering::Acquire),
                1 + usize::from(super::super::MAX_STOPPING_KILL_ATTEMPTS)
            );
        });
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum ClockReadKind {
        Mono,
        Epoch,
    }

    struct ScriptedClock {
        steps: Mutex<VecDeque<(ClockReadKind, u64)>>,
        transcript: Mutex<Vec<ClockReadKind>>,
    }

    impl ScriptedClock {
        fn new(steps: impl IntoIterator<Item = (ClockReadKind, u64)>) -> Self {
            Self {
                steps: Mutex::new(steps.into_iter().collect()),
                transcript: Mutex::new(Vec::new()),
            }
        }

        fn next_value(&self, expected: ClockReadKind) -> u64 {
            if let Ok(mut log) = self.transcript.lock() {
                log.push(expected);
            }
            self.steps
                .lock()
                .ok()
                .and_then(|mut q| {
                    let (kind, value) = q.front().copied()?;
                    if kind != expected {
                        return None;
                    }
                    if q.len() > 1 {
                        let _ = q.pop_front();
                    }
                    Some(value)
                })
                .unwrap_or(0)
        }

        fn transcript(&self) -> Vec<ClockReadKind> {
            self.transcript.lock().map_or_default(|log| log.clone())
        }
    }

    impl ClockPort for ScriptedClock {
        fn now(&self) -> MonotonicInstant {
            MonotonicInstant::from_millis(self.next_value(ClockReadKind::Mono))
        }

        fn now_epoch_millis(&self) -> symbiote_runtime::EpochMillis {
            symbiote_runtime::EpochMillis::from_millis(self.next_value(ClockReadKind::Epoch))
        }

        fn sleep(&self, _duration: Duration) {}
    }

    #[test]
    fn concurrent_cli_worker_rejects_result_after_durable_deadline_and_anchors_monotonic_first() {
        use std::sync::atomic::{AtomicBool, Ordering};

        use symbiote_runtime::EpochMillis;

        let valid_output = ProcessOutput::new(
            ProcessExit::SUCCESS,
            serde_json::json!({
                "status": "SUCCESS",
                "conversation_id": "conv-durable",
                "structured_output": { "outcome": 1, "context_delta": ["late"] }
            })
            .to_string(),
            String::new(),
        );

        // Case 1 (Pass 41 table): durable=1000, dispatch mono=800 then epoch=800,
        // poll mono=950 then epoch=1050 -> MUST reject as TimedOut even though mono < 1000.
        let clock1 = Arc::new(ScriptedClock::new([
            (ClockReadKind::Mono, 800),
            (ClockReadKind::Epoch, 800),
            (ClockReadKind::Mono, 950),
            (ClockReadKind::Epoch, 1_050),
        ]));
        let killed1 = Arc::new(AtomicBool::new(false));
        let mut spawner1 = ScriptedSpawner::default();
        spawner1.next.push_back(Ok(ScriptedHandle::new(
            Some(Ok(valid_output.clone())),
            Arc::clone(&killed1),
        )));
        let mut port1 = ConcurrentCliWorkerPort::with_clock(
            CliProviderConfig::agy().with_timeout_secs(CliTimeoutSecs::const_new::<5>()),
            spawner1,
            Arc::clone(&clock1),
            Vec::new(),
        );
        let mut job1 = make_job(JobId::const_new::<1>(), CapabilityId::const_new::<1>(), vec![]);
        job1.deadline_epoch_ms = Some(EpochMillis::from_millis(1_000));
        assert_eq!(port1.dispatch(job1), Ok(()));
        assert_eq!(
            port1.poll_report(),
            Some(WorkerReport::Started { job: JobId::const_new::<1>() })
        );
        assert_eq!(
            port1.poll_report(),
            Some(WorkerReport::Failed {
                job: JobId::const_new::<1>(),
                reason: FailureKind::TimedOut,
            })
        );
        assert!(killed1.load(Ordering::Acquire));
        assert_eq!(
            clock1.transcript(),
            vec![
                ClockReadKind::Mono,
                ClockReadKind::Epoch,
                ClockReadKind::Mono,
                ClockReadKind::Epoch,
            ]
        );

        // Case 2: Preemption between monotonic anchor (800) and epoch sample (950) with
        // durable=1000 anchors live_deadline=850 (800 + 50), so poll at mono=900
        // rejects immediately on the monotonic deadline and proves monotonic-before-epoch order.
        let clock2 = Arc::new(ScriptedClock::new([
            (ClockReadKind::Mono, 800),
            (ClockReadKind::Epoch, 950),
            (ClockReadKind::Mono, 900),
        ]));
        let killed2 = Arc::new(AtomicBool::new(false));
        let mut spawner2 = ScriptedSpawner::default();
        spawner2
            .next
            .push_back(Ok(ScriptedHandle::new(Some(Ok(valid_output)), Arc::clone(&killed2))));
        let mut port2 = ConcurrentCliWorkerPort::with_clock(
            CliProviderConfig::agy().with_timeout_secs(CliTimeoutSecs::const_new::<5>()),
            spawner2,
            Arc::clone(&clock2),
            Vec::new(),
        );
        let mut job2 = make_job(JobId::const_new::<2>(), CapabilityId::const_new::<1>(), vec![]);
        job2.deadline_epoch_ms = Some(EpochMillis::from_millis(1_000));
        assert_eq!(port2.dispatch(job2), Ok(()));
        assert_eq!(
            port2.poll_report(),
            Some(WorkerReport::Started { job: JobId::const_new::<2>() })
        );
        assert_eq!(
            port2.poll_report(),
            Some(WorkerReport::Failed {
                job: JobId::const_new::<2>(),
                reason: FailureKind::TimedOut,
            })
        );
        assert!(killed2.load(Ordering::Acquire));
        assert_eq!(
            clock2.transcript(),
            vec![ClockReadKind::Mono, ClockReadKind::Epoch, ClockReadKind::Mono]
        );
    }

    #[test]
    fn cancel_retry_succeeding_past_deadline_reports_timed_out_consistently() {
        struct RetryKillHandle {
            kills: VecDeque<Result<(), ProcessError>>,
        }

        impl SpawnedProcess for RetryKillHandle {
            fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
                Ok(None)
            }

            fn kill(&mut self) -> Result<(), ProcessError> {
                self.kills.pop_front().unwrap_or(Ok(()))
            }
        }

        struct RetryKillSpawner(VecDeque<RetryKillHandle>);

        impl ProcessSpawner for RetryKillSpawner {
            type Handle = RetryKillHandle;

            fn spawn(&mut self, _spec: &CommandSpec) -> Result<Self::Handle, ProcessError> {
                self.0.pop_front().ok_or(ProcessError::NoScriptedResponse)
            }
        }

        // Case 1: poll_stopping retry succeeds at 1,001 ms (deadline 1,000 ms) -> TimedOut.
        let clock1 = Arc::new(ManualClock::new());
        let mut port1 = ConcurrentCliWorkerPort::with_clock(
            CliProviderConfig::agy().with_timeout_secs(CliTimeoutSecs::const_new::<1>()),
            RetryKillSpawner(VecDeque::from([RetryKillHandle {
                kills: VecDeque::from([Err(ProcessError::IoFailed("EPERM".to_owned())), Ok(())]),
            }])),
            Arc::clone(&clock1),
            Vec::new(),
        );
        let job1 = JobId::const_new::<1>();
        assert_eq!(port1.dispatch(make_job(job1, CapabilityId::const_new::<1>(), vec![])), Ok(()));
        assert_eq!(port1.poll_report(), Some(WorkerReport::Started { job: job1 }));
        assert_eq!(clock1.advance_millis(999), MonotonicInstant::from_millis(999));
        with_cancel_event(|ev| port1.send_cancel(job1, CancelSignal::Requested(ev)));
        assert_eq!(clock1.advance_millis(2), MonotonicInstant::from_millis(1_001));
        assert_eq!(
            port1.poll_report(),
            Some(WorkerReport::Failed { job: job1, reason: FailureKind::TimedOut })
        );
        assert_eq!(port1.poll_report(), None);

        // Case 2: send_cancel retry succeeds at 1,001 ms (deadline 1,000 ms) -> TimedOut.
        let clock2 = Arc::new(ManualClock::new());
        let mut port2 = ConcurrentCliWorkerPort::with_clock(
            CliProviderConfig::agy().with_timeout_secs(CliTimeoutSecs::const_new::<1>()),
            RetryKillSpawner(VecDeque::from([RetryKillHandle {
                kills: VecDeque::from([Err(ProcessError::IoFailed("EPERM".to_owned())), Ok(())]),
            }])),
            Arc::clone(&clock2),
            Vec::new(),
        );
        let job2 = JobId::const_new::<2>();
        assert_eq!(port2.dispatch(make_job(job2, CapabilityId::const_new::<1>(), vec![])), Ok(()));
        assert_eq!(port2.poll_report(), Some(WorkerReport::Started { job: job2 }));
        assert_eq!(clock2.advance_millis(999), MonotonicInstant::from_millis(999));
        with_cancel_event(|ev| {
            port2.send_cancel(job2, CancelSignal::Requested(ev));
            assert_eq!(clock2.advance_millis(2), MonotonicInstant::from_millis(1_001));
            port2.send_cancel(job2, CancelSignal::Requested(ev));
        });
        assert_eq!(
            port2.poll_report(),
            Some(WorkerReport::Failed { job: job2, reason: FailureKind::TimedOut })
        );
        assert_eq!(port2.poll_report(), None);
    }

    #[test]
    fn queued_sync_cli_job_preserves_dispatched_route_across_router_mutation() {
        use symbiote_runtime::{EpochMillis, JobDeadlineTarget};

        use crate::routing::{
            CapabilityTaskRouter, CliTaskRoute, SyntheticOutcome, TaskRoute, TaskRouteKey,
        };

        let origin = EpochMillis::from_millis(1_700_000_000_000);
        let clock = Arc::new(ManualClock::at_epoch(MonotonicInstant::ZERO, origin));
        let key_syn = TaskRouteKey::new(
            ROOT_SCOPE_ID,
            TransitionId::const_new::<1>(),
            CapabilityId::const_new::<1>(),
        );
        let key_cli = TaskRouteKey::new(
            ROOT_SCOPE_ID,
            TransitionId::const_new::<2>(),
            CapabilityId::const_new::<2>(),
        );
        let Some(syn_ctx) = Context::try_singleton("syn-ok".to_owned()).ok() else {
            return;
        };
        let syn_outcome = SyntheticOutcome::new(GuardTag::const_new::<7>(), syn_ctx);
        let mut router = CapabilityTaskRouter::new();
        drop(router.insert(key_syn, TaskRoute::Synthetic(syn_outcome.clone())));
        drop(router.insert(key_cli, TaskRoute::Cli(CliTaskRoute::new(None, None))));

        let mut port = CliWorkerPort::with_clock(
            CliProviderConfig::agy().with_timeout_secs(CliTimeoutSecs::const_new::<2>()),
            FakeProcessRunner::new(),
            Arc::clone(&clock),
            Vec::new(),
        )
        .with_task_router(router);

        let syn_deadline = port.next_job_deadline(JobDeadlineTarget {
            scope: key_syn.scope(),
            transition: key_syn.transition(),
            capability: key_syn.capability(),
        });
        assert_eq!(syn_deadline, None);
        let mut job_syn = make_job(JobId::const_new::<1>(), CapabilityId::const_new::<1>(), vec![]);
        job_syn.transition = TransitionId::const_new::<1>();
        job_syn.deadline_epoch_ms = syn_deadline;
        assert_eq!(port.dispatch(job_syn), Ok(()));

        let cli_deadline = port.next_job_deadline(JobDeadlineTarget {
            scope: key_cli.scope(),
            transition: key_cli.transition(),
            capability: key_cli.capability(),
        });
        assert_eq!(cli_deadline, Some(origin.saturating_add_millis(2_000)));
        let mut job_cli = make_job(JobId::const_new::<2>(), CapabilityId::const_new::<2>(), vec![]);
        job_cli.transition = TransitionId::const_new::<2>();
        job_cli.deadline_epoch_ms = cli_deadline;
        assert_eq!(port.dispatch(job_cli), Ok(()));

        // Swap both routes after dispatch and advance past the CLI deadline.
        drop(port.task_router_mut().insert(key_syn, TaskRoute::Cli(CliTaskRoute::new(None, None))));
        drop(port.task_router_mut().insert(key_cli, TaskRoute::Synthetic(syn_outcome)));
        assert_eq!(clock.advance_millis(3_000), MonotonicInstant::from_millis(3_000));

        assert_eq!(
            port.poll_report(),
            Some(WorkerReport::Started { job: JobId::const_new::<1>() })
        );
        assert_eq!(
            port.poll_report(),
            Some(WorkerReport::Started { job: JobId::const_new::<2>() })
        );
        // Job 1 still resolves synthetically without invoking the runner.
        assert_eq!(
            port.poll_report(),
            Some(WorkerReport::Succeeded {
                job: JobId::const_new::<1>(),
                outcome: GuardTag::const_new::<7>(),
                context_delta: vec!["syn-ok".to_owned()],
                expansion: None,
            })
        );
        // Job 2 still executes as its originally dispatched CLI route and times out.
        assert_eq!(
            port.poll_report(),
            Some(WorkerReport::Failed {
                job: JobId::const_new::<2>(),
                reason: FailureKind::TimedOut,
            })
        );
        assert_eq!(port.runner().recorded(), []);
    }

    #[test]
    fn cancelled_cli_job_exiting_with_output_past_deadline_reports_timed_out() {
        use crate::runner::ProcessStopStatus;

        struct LateExitOnStopHandle {
            output: Option<ProcessOutput>,
        }

        impl SpawnedProcess for LateExitOnStopHandle {
            fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
                Ok(None)
            }

            fn kill(&mut self) -> Result<(), ProcessError> {
                Err(ProcessError::IoFailed("EPERM".to_owned()))
            }

            fn poll_stop_status(&mut self) -> ProcessStopStatus {
                self.output.take().map_or(
                    ProcessStopStatus::StillRunning,
                    ProcessStopStatus::confirmed_with_output,
                )
            }
        }

        struct LateExitOnStopSpawner(Option<LateExitOnStopHandle>);

        impl ProcessSpawner for LateExitOnStopSpawner {
            type Handle = LateExitOnStopHandle;

            fn spawn(&mut self, _spec: &CommandSpec) -> Result<Self::Handle, ProcessError> {
                self.0.take().ok_or(ProcessError::NoScriptedResponse)
            }
        }

        let clock = Arc::new(ManualClock::new());
        let mut port = ConcurrentCliWorkerPort::with_clock(
            CliProviderConfig::agy().with_timeout_secs(CliTimeoutSecs::const_new::<1>()),
            LateExitOnStopSpawner(Some(LateExitOnStopHandle {
                output: Some(ProcessOutput::new(
                    ProcessExit::SUCCESS,
                    r#"{"status":"SUCCESS","conversation_id":"c1","structured_output":{"outcome":1,"context_delta":[]}}"#,
                    String::new(),
                )),
            })),
            Arc::clone(&clock),
            Vec::new(),
        );
        let job = JobId::const_new::<1>();
        assert_eq!(port.dispatch(make_job(job, CapabilityId::const_new::<1>(), vec![])), Ok(()));
        assert_eq!(port.poll_report(), Some(WorkerReport::Started { job }));
        assert_eq!(clock.advance_millis(500), MonotonicInstant::from_millis(500));
        with_cancel_event(|ev| port.send_cancel(job, CancelSignal::Requested(ev)));
        assert_eq!(clock.advance_millis(600), MonotonicInstant::from_millis(1_100));
        assert_eq!(
            port.poll_report(),
            Some(WorkerReport::Failed { job, reason: FailureKind::TimedOut })
        );
        assert_eq!(port.poll_report(), None);
    }

    mod producer_provenance {
        use symbiote_runtime::ProducerProvenance;

        use super::*;

        #[test]
        fn separates_standing_route_instructions_from_prompt_and_classifies_synthetic_and_unrouted()
        {
            let checked = (|| -> Option<()> {
                let cap_with_instr = CapabilityId::const_new::<1>();
                let cap_no_instr = CapabilityId::const_new::<2>();
                let cap_synthetic = CapabilityId::const_new::<3>();
                let cap_unrouted = CapabilityId::const_new::<4>();

                let mut router =
                    CapabilityTaskRouter::new().with_unrouted_policy(UnroutedJobPolicy::FailClosed);
                let instr =
                    PromptText::try_new("Review strictly for soundness.".to_owned()).ok()?;
                drop(
                    router
                        .insert(
                            TaskRouteKey::root(TransitionId::const_new::<1>(), cap_with_instr),
                            TaskRoute::Cli(CliTaskRoute::with_instructions(instr)),
                        )
                        .ok()?,
                );
                drop(
                    router
                        .insert(
                            TaskRouteKey::root(TransitionId::const_new::<1>(), cap_no_instr),
                            TaskRoute::Cli(CliTaskRoute::new(None, None)),
                        )
                        .ok()?,
                );
                drop(
                    router
                        .insert(
                            TaskRouteKey::root(TransitionId::const_new::<1>(), cap_synthetic),
                            TaskRoute::Synthetic(SyntheticOutcome::empty(
                                GuardTag::const_new::<1>(),
                            )),
                        )
                        .ok()?,
                );

                let mut cfg = CliProviderConfig::codex();
                cfg.model = Some(symbiote_atlas::ModelName::try_new("gpt-5".to_owned()).ok()?);
                let sync_port =
                    CliWorkerPort::new(cfg.clone(), FakeProcessRunner::new(), Vec::new())
                        .with_task_router(router.clone());
                let conc_port =
                    ConcurrentCliWorkerPort::from_runner(cfg, FakeProcessRunner::new(), Vec::new())
                        .with_task_router(router);

                let j_instr = make_job(JobId::const_new::<1>(), cap_with_instr, vec!["ctx-1"]);
                let j_no_instr = make_job(JobId::const_new::<2>(), cap_no_instr, vec!["ctx-1"]);
                let j_synth = make_job(JobId::const_new::<3>(), cap_synthetic, vec!["ctx-1"]);
                let j_unrouted = make_job(JobId::const_new::<4>(), cap_unrouted, vec!["ctx-1"]);

                for job in [&j_instr, &j_no_instr, &j_synth, &j_unrouted] {
                    assert_eq!(
                        sync_port.producer_provenance(job),
                        conc_port.producer_provenance(job)
                    );
                }

                // Routed CLI with standing instructions records both instruction_digest and prompt_digest.
                let ProducerProvenance::Recorded(rec_instr) =
                    sync_port.producer_provenance(&j_instr)
                else {
                    return None;
                };
                assert_eq!(
                    rec_instr.instructions(),
                    Some(b"Review strictly for soundness.".as_slice())
                );
                let desc_instr = rec_instr.to_descriptor().ok()?;
                assert_eq!(desc_instr.provider().as_str(), "codex");
                assert!(desc_instr.instruction_digest().is_some());
                assert!(desc_instr.prompt_digest().is_some());
                assert_ne!(desc_instr.instruction_digest(), desc_instr.prompt_digest());

                // Routed CLI without standing instructions records instruction_digest=None and prompt_digest=Some.
                let ProducerProvenance::Recorded(rec_no_instr) =
                    sync_port.producer_provenance(&j_no_instr)
                else {
                    return None;
                };
                assert_eq!(rec_no_instr.instructions(), None);
                let desc_no_instr = rec_no_instr.to_descriptor().ok()?;
                assert_eq!(desc_no_instr.instruction_digest(), None);
                assert!(desc_no_instr.prompt_digest().is_some());
                assert_ne!(desc_instr.prompt_digest(), desc_no_instr.prompt_digest());

                // Synthetic route and FailClosed unrouted job classify explicitly as Synthetic.
                assert_eq!(sync_port.producer_provenance(&j_synth), ProducerProvenance::Synthetic);
                assert_eq!(
                    sync_port.producer_provenance(&j_unrouted),
                    ProducerProvenance::Synthetic
                );
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn enforces_exact_max_prompt_bytes_boundary_in_producer_provenance() {
            let checked = (|| -> Option<()> {
                let cap = CapabilityId::const_new::<1>();
                let mut router = CapabilityTaskRouter::new();
                let instr = PromptText::try_new("Standing review instructions.".to_owned()).ok()?;
                drop(
                    router
                        .insert(
                            TaskRouteKey::root(TransitionId::const_new::<1>(), cap),
                            TaskRoute::Cli(CliTaskRoute::with_instructions(instr)),
                        )
                        .ok()?,
                );
                let mut cfg = CliProviderConfig::codex();
                cfg.model = Some(symbiote_atlas::ModelName::try_new("gpt-5".to_owned()).ok()?);
                let sync_port =
                    CliWorkerPort::new(cfg.clone(), FakeProcessRunner::new(), Vec::new())
                        .with_task_router(router.clone());
                let conc_port =
                    ConcurrentCliWorkerPort::from_runner(cfg, FakeProcessRunner::new(), Vec::new())
                        .with_task_router(router);

                let probe_job = make_job(JobId::const_new::<1>(), cap, vec![""]);
                let overhead = match sync_port.producer_provenance(&probe_job) {
                    ProducerProvenance::Recorded(rec) => rec.prompt().len(),
                    ProducerProvenance::Synthetic => return None,
                };
                let exact_fill = "a"
                    .repeat(symbiote_provider_contract::MAX_PROMPT_BYTES.saturating_sub(overhead));
                let exact_job = make_job(JobId::const_new::<2>(), cap, vec![exact_fill.as_str()]);
                let exact_prov = sync_port.producer_provenance(&exact_job);
                assert_eq!(exact_prov, conc_port.producer_provenance(&exact_job));
                assert!(matches!(
                    exact_prov,
                    ProducerProvenance::Recorded(ref rec)
                        if rec.prompt().len() == symbiote_provider_contract::MAX_PROMPT_BYTES
                ));

                let oversize_fill = "a".repeat(
                    symbiote_provider_contract::MAX_PROMPT_BYTES.saturating_sub(overhead) + 1,
                );
                let oversize_job =
                    make_job(JobId::const_new::<3>(), cap, vec![oversize_fill.as_str()]);
                assert_eq!(
                    sync_port.producer_provenance(&oversize_job),
                    ProducerProvenance::Synthetic
                );
                assert_eq!(
                    conc_port.producer_provenance(&oversize_job),
                    ProducerProvenance::Synthetic
                );
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn coordinator_skips_artifact_writes_and_fails_validation_rejected_for_oversize_prompt() {
            use symbiote_atlas::InMemoryPatternCatalog;
            use symbiote_context::{Context, ContextStore};
            use symbiote_kernel::{Fact, JobPhase, SessionId};
            use symbiote_runtime::{
                Coordinator, DeterministicEnv, InMemoryArtifactStore, InMemoryEventLogStore,
            };
            use symbiote_scheduler::{Capacity, CausalFifoRanker, SchedulerPolicy};

            let checked = (|| -> Option<()> {
                let cap = CapabilityId::const_new::<1>();
                let mut router = CapabilityTaskRouter::new();
                let instr = PromptText::try_new("Standing review instructions.".to_owned()).ok()?;
                drop(
                    router
                        .insert(
                            TaskRouteKey::root(TransitionId::const_new::<1>(), cap),
                            TaskRoute::Cli(CliTaskRoute::with_instructions(instr)),
                        )
                        .ok()?,
                );
                let mut cfg = CliProviderConfig::codex();
                cfg.model = Some(symbiote_atlas::ModelName::try_new("gpt-5".to_owned()).ok()?);
                let worker = CliWorkerPort::new(cfg, FakeProcessRunner::new(), Vec::new())
                    .with_task_router(router);
                let mut coord = Coordinator::new(
                    InMemoryEventLogStore::new(),
                    InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                    worker,
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    ContextStore::new(),
                )
                .with_artifact_store(InMemoryArtifactStore::with_max_bytes(
                    symbiote_provider_contract::MAX_PROMPT_BYTES,
                ));
                let wf = symbiote_atlas::sequence(vec![cap]).ok()?;
                let huge = "a".repeat(symbiote_provider_contract::MAX_PROMPT_BYTES + 32);
                let init_ctx = Context::try_new(vec![huge]).ok()?;
                drop(
                    coord
                        .start_session(
                            SessionId::const_new::<1>(),
                            wf,
                            init_ctx,
                            GuardTag::const_new::<1>(),
                        )
                        .ok()?,
                );
                drop(coord.tick().ok()?);
                drop(coord.tick().ok()?);
                assert!(coord.artifacts().is_empty());
                assert!(coord.view().event_log().accepted().iter().any(|ev| matches!(
                    ev.payload(),
                    Fact::JobSubmitted { producer_descriptor_id: None, .. }
                )));
                drop(coord.tick().ok()?);
                drop(coord.tick().ok()?);
                assert_eq!(
                    coord
                        .view()
                        .job(JobId::const_new::<1>())
                        .map(symbiote_kernel::JobRecord::phase),
                    Some(JobPhase::Failed)
                );
                assert_eq!(
                    coord
                        .worker()
                        .failure_diagnostic(JobId::const_new::<1>())
                        .map(CliFailureDiagnostic::class),
                    Some(CliFailureClass::PromptTooLarge)
                );
                assert!(coord.artifacts().is_empty());
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }
    }

    struct MatrixHandleState {
        clock: std::sync::Arc<symbiote_runtime::ManualClock>,
        waits: std::collections::VecDeque<(
            u64,
            Result<Option<crate::runner::ProcessOutput>, crate::runner::ProcessError>,
        )>,
        kills: std::collections::VecDeque<Result<(), crate::runner::ProcessError>>,
        stops: std::collections::VecDeque<crate::runner::ProcessStopStatus>,
    }

    impl MatrixHandleState {
        fn new(clock: std::sync::Arc<symbiote_runtime::ManualClock>) -> Self {
            Self {
                clock,
                waits: std::collections::VecDeque::new(),
                kills: std::collections::VecDeque::new(),
                stops: std::collections::VecDeque::new(),
            }
        }
    }

    struct MatrixCliHandle(std::sync::Arc<std::sync::Mutex<MatrixHandleState>>);

    impl crate::runner::SpawnedProcess for MatrixCliHandle {
        fn try_wait(
            &mut self,
        ) -> Result<Option<crate::runner::ProcessOutput>, crate::runner::ProcessError> {
            let step = self.0.lock().ok().and_then(|mut s| {
                s.waits.pop_front().map(|(adv, res)| {
                    if adv > 0 {
                        let _ = s.clock.advance_millis(adv);
                    }
                    res
                })
            });
            step.unwrap_or(Ok(None))
        }

        fn kill(&mut self) -> Result<(), crate::runner::ProcessError> {
            let step = self.0.lock().ok().and_then(|mut s| s.kills.pop_front());
            step.unwrap_or(Ok(()))
        }

        fn poll_stop_status(&mut self) -> crate::runner::ProcessStopStatus {
            let step = self.0.lock().ok().and_then(|mut s| s.stops.pop_front());
            step.unwrap_or(crate::runner::ProcessStopStatus::StillRunning)
        }
    }

    struct ScriptedInitStop(
        std::sync::Arc<
            std::sync::Mutex<std::collections::VecDeque<crate::runner::ProcessStopStatus>>,
        >,
    );

    impl crate::runner::SpawnedProcess for ScriptedInitStop {
        fn try_wait(
            &mut self,
        ) -> Result<Option<crate::runner::ProcessOutput>, crate::runner::ProcessError> {
            Ok(None)
        }

        fn kill(&mut self) -> Result<(), crate::runner::ProcessError> {
            Err(crate::runner::ProcessError::IoFailed("busy".to_owned()))
        }

        fn poll_stop_status(&mut self) -> crate::runner::ProcessStopStatus {
            self.0
                .lock()
                .ok()
                .and_then(|mut q| q.pop_front())
                .unwrap_or(crate::runner::ProcessStopStatus::StillRunning)
        }
    }

    enum SpawnStep {
        Handle(MatrixCliHandle),
        Terminal(crate::runner::ProcessError),
        UnconfirmedInit(
            std::sync::Arc<
                std::sync::Mutex<std::collections::VecDeque<crate::runner::ProcessStopStatus>>,
            >,
        ),
    }

    struct MatrixCliSpawner {
        steps: std::collections::VecDeque<SpawnStep>,
    }

    impl crate::runner::ProcessSpawner for MatrixCliSpawner {
        type Handle = MatrixCliHandle;

        fn spawn(
            &mut self,
            _spec: &crate::runner::CommandSpec,
        ) -> Result<Self::Handle, crate::runner::ProcessError> {
            Err(crate::runner::ProcessError::NoScriptedResponse)
        }

        fn spawn_with_env_policy(
            &mut self,
            _spec: &crate::runner::CommandSpec,
            _env_policy: &crate::ChildEnvPolicy,
            _timeout: Option<CliTimeoutSecs>,
            _budget_ms: Option<u64>,
        ) -> Result<Self::Handle, crate::runner::ProcessFailure> {
            match self.steps.pop_front() {
                Some(SpawnStep::Handle(h)) => Ok(h),
                Some(SpawnStep::Terminal(err)) => Err(crate::runner::ProcessFailure::Terminal(err)),
                Some(SpawnStep::UnconfirmedInit(statuses)) => {
                    Err(crate::runner::ProcessFailure::with_unconfirmed_stop(
                        crate::runner::ProcessError::UnconfirmedTermination(
                            "init-unconf".to_owned(),
                        ),
                        crate::runner::BoxedSpawnedProcess::new(Box::new(ScriptedInitStop(
                            statuses,
                        ))),
                    ))
                }
                None => Err(crate::runner::ProcessFailure::Terminal(
                    crate::runner::ProcessError::NoScriptedResponse,
                )),
            }
        }
    }

    fn build_concurrent_matrix_port(
        clock: &std::sync::Arc<symbiote_runtime::ManualClock>,
    ) -> ConcurrentCliWorkerPort<MatrixCliSpawner, std::sync::Arc<symbiote_runtime::ManualClock>>
    {
        use crate::routing::UnroutedJobPolicy;

        let mut router =
            CapabilityTaskRouter::new().with_unrouted_policy(UnroutedJobPolicy::FailClosed);
        drop(router.insert(
            TaskRouteKey::root(TransitionId::const_new::<1>(), CapabilityId::const_new::<80>()),
            TaskRoute::Synthetic(SyntheticOutcome::empty(GuardTag::const_new::<1>())),
        ));
        drop(router.insert(
            TaskRouteKey::root(TransitionId::const_new::<1>(), CapabilityId::const_new::<1>()),
            TaskRoute::Cli(CliTaskRoute::new(None, None)),
        ));
        drop(router.insert(
            TaskRouteKey::root(TransitionId::const_new::<1>(), CapabilityId::const_new::<2>()),
            TaskRoute::Cli(
                CliTaskRoute::new(None, None).with_answer_rule(crate::AnswerRule::DoneOrNotDone),
            ),
        ));
        let mut config = CliProviderConfig::agy();
        config.timeout_secs = CliTimeoutSecs::const_new::<1>();
        ConcurrentCliWorkerPort::with_clock(
            config,
            MatrixCliSpawner { steps: std::collections::VecDeque::new() },
            std::sync::Arc::clone(clock),
            Vec::new(),
        )
        .with_task_router(router)
    }

    fn matrix_ok_output() -> crate::runner::ProcessOutput {
        let receipt = serde_json::json!({
            "status": "SUCCESS",
            "structured_output": { "outcome": 1, "context_delta": ["ok"], "expansion": null }
        })
        .to_string();
        crate::runner::ProcessOutput::new(crate::runner::ProcessExit::SUCCESS, receipt, "")
    }

    fn push_matrix_handle(
        port: &mut ConcurrentCliWorkerPort<
            MatrixCliSpawner,
            std::sync::Arc<symbiote_runtime::ManualClock>,
        >,
        st: MatrixHandleState,
    ) {
        port.spawner_mut().steps.push_back(SpawnStep::Handle(MatrixCliHandle(
            std::sync::Arc::new(std::sync::Mutex::new(st)),
        )));
    }

    #[test]
    fn covers_concurrent_worker_matrix_second_ask_paths() {
        use std::collections::VecDeque;
        use std::sync::Arc;

        use symbiote_runtime::{EpochMillis, ManualClock, MonotonicInstant};

        use crate::runner::ProcessError;

        let origin = EpochMillis::from_millis(50_000);
        let clock = Arc::new(ManualClock::at_epoch(MonotonicInstant::ZERO, origin));
        let mut port = build_concurrent_matrix_port(&clock);
        let rule_cap = CapabilityId::const_new::<2>();
        let refused_output = crate::runner::ProcessOutput::new(
            crate::runner::ProcessExit::SUCCESS,
            serde_json::json!({
                "status": "SUCCESS",
                "structured_output": { "outcome": 9, "context_delta": ["bad"], "expansion": null }
            })
            .to_string(),
            "",
        );

        let j1 = test_job_id(201);
        push_matrix_handle(
            &mut port,
            MatrixHandleState {
                clock: Arc::clone(&clock),
                waits: VecDeque::from([(0, Ok(Some(refused_output.clone())))]),
                kills: VecDeque::new(),
                stops: VecDeque::new(),
            },
        );
        push_matrix_handle(
            &mut port,
            MatrixHandleState {
                clock: Arc::clone(&clock),
                waits: VecDeque::from([(0, Ok(Some(matrix_ok_output())))]),
                kills: VecDeque::new(),
                stops: VecDeque::new(),
            },
        );
        assert_eq!(port.dispatch(make_job(j1, rule_cap, vec!["a"])), Ok(()));
        assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: j1 }));
        assert_eq!(port.poll_report(), None);
        assert!(matches!(
            port.poll_report(),
            Some(WorkerReport::Succeeded { job, .. }) if job == j1
        ));

        let j2 = test_job_id(202);
        push_matrix_handle(
            &mut port,
            MatrixHandleState {
                clock: Arc::clone(&clock),
                waits: VecDeque::from([(0, Ok(Some(refused_output)))]),
                kills: VecDeque::new(),
                stops: VecDeque::new(),
            },
        );
        port.spawner_mut()
            .steps
            .push_back(SpawnStep::Terminal(ProcessError::IoFailed("enoent".to_owned())));
        assert_eq!(port.dispatch(make_job(j2, rule_cap, vec!["b"])), Ok(()));
        assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: j2 }));
        assert_eq!(
            port.poll_report(),
            Some(WorkerReport::Failed { job: j2, reason: FailureKind::CapabilityError })
        );
    }

    #[test]
    fn covers_concurrent_worker_matrix_liveness_timeout_paths() {
        use std::collections::VecDeque;
        use std::sync::Arc;

        use symbiote_runtime::{EpochMillis, ManualClock, MonotonicInstant};

        use crate::runner::ProcessError;

        let origin = EpochMillis::from_millis(50_000);
        let clock = Arc::new(ManualClock::at_epoch(MonotonicInstant::ZERO, origin));
        let rule_cap = CapabilityId::const_new::<2>();
        let live_cfg = CliProviderConfig::agy()
            .with_timeout_secs(CliTimeoutSecs::const_new::<5>())
            .with_liveness_timeout_secs(Some(crate::runner::LivenessTimeoutSecs::const_new::<1>()));
        let mut live_router = CapabilityTaskRouter::new();
        drop(live_router.insert(
            TaskRouteKey::root(TransitionId::const_new::<1>(), rule_cap),
            TaskRoute::Cli(
                CliTaskRoute::new(None, None).with_answer_rule(crate::AnswerRule::DoneOrNotDone),
            ),
        ));
        let mut live_port = ConcurrentCliWorkerPort::with_clock(
            live_cfg,
            MatrixCliSpawner { steps: VecDeque::new() },
            Arc::clone(&clock),
            Vec::new(),
        )
        .with_task_router(live_router);

        let j3 = test_job_id(203);
        push_matrix_handle(
            &mut live_port,
            MatrixHandleState {
                clock: Arc::clone(&clock),
                waits: VecDeque::from([(0, Ok(None))]),
                kills: VecDeque::from([Ok(())]),
                stops: VecDeque::new(),
            },
        );
        assert_eq!(live_port.dispatch(make_job(j3, rule_cap, vec!["l1"])), Ok(()));
        assert_eq!(live_port.poll_report(), Some(WorkerReport::Started { job: j3 }));
        let _ = clock.advance_millis(1_000);
        assert_eq!(
            live_port.poll_report(),
            Some(WorkerReport::Failed { job: j3, reason: FailureKind::TimedOut })
        );

        let j4 = test_job_id(204);
        push_matrix_handle(
            &mut live_port,
            MatrixHandleState {
                clock: Arc::clone(&clock),
                waits: VecDeque::from([(0, Ok(None))]),
                kills: VecDeque::from([Err(ProcessError::IoFailed("busy".to_owned())), Ok(())]),
                stops: VecDeque::new(),
            },
        );
        assert_eq!(live_port.dispatch(make_job(j4, rule_cap, vec!["l2"])), Ok(()));
        assert_eq!(live_port.poll_report(), Some(WorkerReport::Started { job: j4 }));
        let _ = clock.advance_millis(1_000);
        assert_eq!(live_port.poll_report(), None);
        live_port.send_cancel(j4, CancelSignal::Interrupted);
        assert_eq!(
            live_port.poll_report(),
            Some(WorkerReport::Failed { job: j4, reason: FailureKind::TimedOut })
        );
    }

    #[test]
    fn covers_concurrent_worker_matrix_metadata_and_synthetic_jobs() {
        use std::sync::Arc;

        use symbiote_kernel::SessionId;
        use symbiote_runtime::{
            EpochMillis, JobDeadlineTarget, ManualClock, MonotonicInstant, SessionBinding,
            SessionOriginDigest, WorkerError, WorkerJobOwnership, WorkerRetentionState,
        };

        let origin = EpochMillis::from_millis(50_000);
        let clock = Arc::new(ManualClock::at_epoch(MonotonicInstant::ZERO, origin));
        let mut port = build_concurrent_matrix_port(&clock);
        let syn_cap = CapabilityId::const_new::<80>();
        let cli_cap = CapabilityId::const_new::<1>();
        let jid = test_job_id;

        assert_eq!(port.current_epoch_millis(), Some(origin));
        assert_eq!(port.retention_state(), WorkerRetentionState::Clean);
        assert_eq!(port.job_ownership(jid(999)), WorkerJobOwnership::Unknown);
        assert_eq!(
            port.next_job_deadline(JobDeadlineTarget {
                scope: ROOT_SCOPE_ID,
                transition: TransitionId::const_new::<1>(),
                capability: syn_cap,
            }),
            None
        );
        assert!(
            port.next_job_deadline(JobDeadlineTarget {
                scope: ROOT_SCOPE_ID,
                transition: TransitionId::const_new::<1>(),
                capability: cli_cap,
            })
            .is_some()
        );
        let binding = SessionBinding::new(
            SessionId::const_new::<2>(),
            SessionOriginDigest::from_bytes(b"cli-2"),
        );
        assert_eq!(port.bind_session(binding), Ok(()));
        assert_eq!(port.session_binding(), Some(binding));

        let j_syn_c = jid(1);
        assert_eq!(port.dispatch(make_job(j_syn_c, syn_cap, vec!["sc"])), Ok(()));
        assert!(matches!(
            port.dispatch(make_job(j_syn_c, syn_cap, vec!["dup"])),
            Err(WorkerError::DispatchRejected(_))
        ));
        with_cancel_event(|cancel_event| {
            port.send_cancel(j_syn_c, CancelSignal::Requested(cancel_event));
            assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: j_syn_c }));
            assert_eq!(
                port.poll_report(),
                Some(WorkerReport::CancelAcknowledged { job: j_syn_c, cancel_event })
            );
            assert_eq!(
                port.poll_report(),
                Some(WorkerReport::Failed { job: j_syn_c, reason: FailureKind::Cancelled })
            );
        });

        let j_syn = jid(2);
        assert_eq!(port.dispatch(make_job(j_syn, syn_cap, vec!["s"])), Ok(()));
        let dur_syn = port.poll_durable_report();
        assert_eq!(dur_syn, Some(WorkerReport::Started { job: j_syn }));
        assert_eq!(port.unacknowledged_report(), dur_syn);
        assert_eq!(port.poll_durable_report(), dur_syn);
        assert_eq!(port.retention_state(), WorkerRetentionState::RetainingWork);
        assert_eq!(port.job_ownership(j_syn), WorkerJobOwnership::Owned);
        port.acknowledge_report(jid(999));
        assert!(port.unacknowledged_report().is_some());
        port.acknowledge_report(j_syn);
        assert!(
            matches!(port.poll_report(), Some(WorkerReport::Succeeded { job, .. }) if job == j_syn)
        );

        let j_unack = jid(20);
        assert_eq!(port.dispatch(make_job(j_unack, syn_cap, vec!["ua"])), Ok(()));
        assert_eq!(port.poll_durable_report(), Some(WorkerReport::Started { job: j_unack }));
        assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: j_unack }));
        assert!(
            matches!(port.poll_report(), Some(WorkerReport::Succeeded { job, .. }) if job == j_unack)
        );
        assert_eq!(port.poll_report(), None);
        assert_eq!(port.retention_state(), WorkerRetentionState::Clean);
    }

    #[test]
    fn covers_concurrent_worker_matrix_dispatch_errors_and_init_stops() {
        use std::collections::VecDeque;
        use std::sync::{Arc, Mutex};

        use symbiote_runtime::{EpochMillis, ManualClock, MonotonicInstant};

        use crate::runner::{ConfirmedTermination, ProcessError, ProcessStopStatus};

        let origin = EpochMillis::from_millis(50_000);
        let clock = Arc::new(ManualClock::at_epoch(MonotonicInstant::ZERO, origin));
        let mut port = build_concurrent_matrix_port(&clock);
        let cli_cap = CapabilityId::const_new::<1>();
        let unrouted_cap = CapabilityId::const_new::<81>();
        let jid = test_job_id;
        let confirmed_stop = ProcessStopStatus::ConfirmedStopped(
            ConfirmedTermination::from_threaded_worker_exit(crate::runner::RunStopped::for_test()),
        );

        let j_unr = jid(3);
        assert_eq!(port.dispatch(make_job(j_unr, unrouted_cap, vec!["u"])), Ok(()));
        assert_eq!(
            port.poll_report(),
            Some(WorkerReport::Failed { job: j_unr, reason: FailureKind::ValidationRejected })
        );

        let j_pre = jid(4);
        let mut job_pre = make_job(j_pre, cli_cap, vec!["p"]);
        job_pre.deadline_epoch_ms = Some(clock.now_epoch_millis());
        assert_eq!(port.dispatch(job_pre), Ok(()));
        assert_eq!(
            port.poll_report(),
            Some(WorkerReport::Failed { job: j_pre, reason: FailureKind::TimedOut })
        );

        let j_term = jid(5);
        port.spawner_mut()
            .steps
            .push_back(SpawnStep::Terminal(ProcessError::IoFailed("spawn-err".to_owned())));
        assert_eq!(port.dispatch(make_job(j_term, cli_cap, vec!["t"])), Ok(()));
        assert_eq!(
            port.poll_report(),
            Some(WorkerReport::Failed { job: j_term, reason: FailureKind::CapabilityError })
        );

        let j_init = jid(6);
        let init_statuses =
            Arc::new(Mutex::new(VecDeque::from([ProcessStopStatus::StillRunning, confirmed_stop])));
        port.spawner_mut().steps.push_back(SpawnStep::UnconfirmedInit(init_statuses));
        assert_eq!(port.dispatch(make_job(j_init, cli_cap, vec!["i"])), Ok(()));
        port.send_cancel(j_init, CancelSignal::FenceRetired);
        port.send_cancel(jid(9999), CancelSignal::FenceRetired);
        assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: j_init }));
        assert_eq!(port.poll_report(), None);
        assert_eq!(
            port.poll_report(),
            Some(WorkerReport::Failed { job: j_init, reason: FailureKind::CapabilityError })
        );
    }

    #[test]
    fn covers_concurrent_worker_matrix_running_and_deadline_timeouts() {
        use std::sync::Arc;

        use symbiote_runtime::{EpochMillis, ManualClock, MonotonicInstant, WorkerRetentionState};

        use crate::runner::{
            ConfirmedTermination, ContainmentTier, ProcessError, ProcessStopStatus,
        };

        let origin = EpochMillis::from_millis(50_000);
        let clock = Arc::new(ManualClock::at_epoch(MonotonicInstant::ZERO, origin));
        let mut port = build_concurrent_matrix_port(&clock);
        let cli_cap = CapabilityId::const_new::<1>();
        let jid = test_job_id;
        let ok_output = matrix_ok_output();
        let confirmed_with_out = ProcessStopStatus::ConfirmedWithOutput {
            output: ok_output.clone(),
            termination: ConfirmedTermination::from_output_reaped(
                ContainmentTier::ProcessGroupOnly,
            ),
        };

        let mut st_ok = MatrixHandleState::new(Arc::clone(&clock));
        st_ok.waits.push_back((0, Ok(None)));
        st_ok.waits.push_back((0, Ok(Some(ok_output.clone()))));
        push_matrix_handle(&mut port, st_ok);
        let j_ok = jid(7);
        let mut job_ok = make_job(j_ok, cli_cap, vec!["ok"]);
        job_ok.deadline_epoch_ms = Some(clock.now_epoch_millis().saturating_add_millis(5_000));
        assert_eq!(port.dispatch(job_ok), Ok(()));
        assert_eq!(port.retention_state(), WorkerRetentionState::RetainingWork);
        assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: j_ok }));
        assert_eq!(port.retention_state(), WorkerRetentionState::RetainingWork);
        assert_eq!(port.poll_report(), None);
        assert!(
            matches!(port.poll_report(), Some(WorkerReport::Succeeded { job, .. }) if job == j_ok)
        );

        let mut st_late = MatrixHandleState::new(Arc::clone(&clock));
        st_late.waits.push_back((2_000, Ok(Some(ok_output))));
        push_matrix_handle(&mut port, st_late);
        let j_late = jid(8);
        assert_eq!(port.dispatch(make_job(j_late, cli_cap, vec!["late"])), Ok(()));
        assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: j_late }));
        assert_eq!(
            port.poll_report(),
            Some(WorkerReport::Failed { job: j_late, reason: FailureKind::TimedOut })
        );

        push_matrix_handle(&mut port, MatrixHandleState::new(Arc::clone(&clock)));
        let j_exp_ok = jid(9);
        assert_eq!(port.dispatch(make_job(j_exp_ok, cli_cap, vec!["eo"])), Ok(()));
        assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: j_exp_ok }));
        let _ = clock.advance_millis(2_000);
        assert_eq!(
            port.poll_report(),
            Some(WorkerReport::Failed { job: j_exp_ok, reason: FailureKind::TimedOut })
        );

        let mut st_exp_err = MatrixHandleState::new(Arc::clone(&clock));
        st_exp_err.kills.push_back(Err(ProcessError::IoFailed("busy".to_owned())));
        st_exp_err.kills.push_back(Err(ProcessError::IoFailed("busy".to_owned())));
        st_exp_err.stops.push_back(confirmed_with_out);
        push_matrix_handle(&mut port, st_exp_err);
        let j_exp_err = jid(10);
        assert_eq!(port.dispatch(make_job(j_exp_err, cli_cap, vec!["ee"])), Ok(()));
        assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: j_exp_err }));
        let _ = clock.advance_millis(2_000);
        assert_eq!(port.poll_report(), None);
        with_cancel_event(|ev| port.send_cancel(j_exp_err, CancelSignal::Requested(ev)));
        assert_eq!(
            port.poll_report(),
            Some(WorkerReport::Failed { job: j_exp_err, reason: FailureKind::TimedOut })
        );
    }

    #[test]
    fn covers_concurrent_worker_matrix_poll_errors() {
        use std::sync::Arc;

        use symbiote_runtime::{EpochMillis, ManualClock, MonotonicInstant};

        use crate::runner::{ConfirmedTermination, ProcessError, ProcessStopStatus};

        let origin = EpochMillis::from_millis(50_000);
        let clock = Arc::new(ManualClock::at_epoch(MonotonicInstant::ZERO, origin));
        let mut port = build_concurrent_matrix_port(&clock);
        let cli_cap = CapabilityId::const_new::<1>();
        let jid = test_job_id;
        let confirmed_stop = ProcessStopStatus::ConfirmedStopped(
            ConfirmedTermination::from_threaded_worker_exit(crate::runner::RunStopped::for_test()),
        );

        let mut st_io_ok = MatrixHandleState::new(Arc::clone(&clock));
        st_io_ok.waits.push_back((0, Err(ProcessError::IoFailed("poll-err".to_owned()))));
        push_matrix_handle(&mut port, st_io_ok);
        let j_io_ok = jid(11);
        assert_eq!(port.dispatch(make_job(j_io_ok, cli_cap, vec!["io"])), Ok(()));
        assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: j_io_ok }));
        assert_eq!(
            port.poll_report(),
            Some(WorkerReport::Failed { job: j_io_ok, reason: FailureKind::CapabilityError })
        );

        let mut st_poll_fail = MatrixHandleState::new(Arc::clone(&clock));
        st_poll_fail.waits.push_back((0, Err(ProcessError::IoFailed("poll-err-2".to_owned()))));
        st_poll_fail.kills.push_back(Err(ProcessError::IoFailed("busy".to_owned())));
        st_poll_fail.kills.push_back(Err(ProcessError::IoFailed("busy".to_owned())));
        st_poll_fail.stops.push_back(confirmed_stop);
        push_matrix_handle(&mut port, st_poll_fail);
        let j_poll_fail = jid(12);
        assert_eq!(port.dispatch(make_job(j_poll_fail, cli_cap, vec!["ie"])), Ok(()));
        assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: j_poll_fail }));
        assert_eq!(port.poll_report(), None);
        assert_eq!(
            port.poll_report(),
            Some(WorkerReport::Failed { job: j_poll_fail, reason: FailureKind::CapabilityError })
        );

        let mut st_timed_out = MatrixHandleState::new(Arc::clone(&clock));
        st_timed_out.waits.push_back((
            0,
            Err(ProcessError::TimedOut { timeout: CliTimeoutSecs::const_new::<1>() }),
        ));
        st_timed_out.kills.push_back(Err(ProcessError::IoFailed("busy".to_owned())));
        st_timed_out.kills.push_back(Ok(()));
        push_matrix_handle(&mut port, st_timed_out);
        let j_timed_out = jid(13);
        assert_eq!(port.dispatch(make_job(j_timed_out, cli_cap, vec!["te"])), Ok(()));
        assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: j_timed_out }));
        assert_eq!(port.poll_report(), None);
        assert_eq!(
            port.poll_report(),
            Some(WorkerReport::Failed { job: j_timed_out, reason: FailureKind::TimedOut })
        );
    }

    #[test]
    fn covers_concurrent_worker_matrix_cancel_and_retry_paths() {
        use std::sync::Arc;

        use symbiote_runtime::{EpochMillis, ManualClock, MonotonicInstant};

        use crate::runner::ProcessError;

        let origin = EpochMillis::from_millis(50_000);
        let clock = Arc::new(ManualClock::at_epoch(MonotonicInstant::ZERO, origin));
        let mut port = build_concurrent_matrix_port(&clock);
        let cli_cap = CapabilityId::const_new::<1>();
        let jid = test_job_id;

        with_cancel_event(|cancel_event| {
            push_matrix_handle(&mut port, MatrixHandleState::new(Arc::clone(&clock)));
            let j_cancel_ok = jid(14);
            assert_eq!(port.dispatch(make_job(j_cancel_ok, cli_cap, vec!["co"])), Ok(()));
            port.send_cancel(j_cancel_ok, CancelSignal::Requested(cancel_event));
            assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: j_cancel_ok }));
            assert_eq!(
                port.poll_report(),
                Some(WorkerReport::CancelAcknowledged { job: j_cancel_ok, cancel_event })
            );
            assert_eq!(
                port.poll_report(),
                Some(WorkerReport::Failed { job: j_cancel_ok, reason: FailureKind::Cancelled })
            );

            push_matrix_handle(&mut port, MatrixHandleState::new(Arc::clone(&clock)));
            let j_cancel_expired = jid(15);
            assert_eq!(port.dispatch(make_job(j_cancel_expired, cli_cap, vec!["ce"])), Ok(()));
            assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: j_cancel_expired }));
            let _ = clock.advance_millis(2_000);
            port.send_cancel(j_cancel_expired, CancelSignal::Requested(cancel_event));
            assert_eq!(
                port.poll_report(),
                Some(WorkerReport::Failed { job: j_cancel_expired, reason: FailureKind::TimedOut })
            );

            let mut st_retry = MatrixHandleState::new(Arc::clone(&clock));
            st_retry.kills.push_back(Err(ProcessError::IoFailed("busy".to_owned())));
            st_retry.kills.push_back(Ok(()));
            push_matrix_handle(&mut port, st_retry);
            let j_retry = jid(16);
            assert_eq!(port.dispatch(make_job(j_retry, cli_cap, vec!["cr"])), Ok(()));
            assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: j_retry }));
            port.send_cancel(j_retry, CancelSignal::Requested(cancel_event));
            port.send_cancel(j_retry, CancelSignal::Requested(cancel_event));
            assert_eq!(
                port.poll_report(),
                Some(WorkerReport::CancelAcknowledged { job: j_retry, cancel_event })
            );
            assert_eq!(
                port.poll_report(),
                Some(WorkerReport::Failed { job: j_retry, reason: FailureKind::Cancelled })
            );
        });
    }

    #[test]
    fn covers_concurrent_worker_matrix_retry_exhaustion_and_late_output() {
        use std::sync::Arc;

        use symbiote_runtime::{EpochMillis, ManualClock, MonotonicInstant};

        use crate::runner::{
            ConfirmedTermination, ContainmentTier, ProcessError, ProcessStopStatus,
        };

        let origin = EpochMillis::from_millis(50_000);
        let clock = Arc::new(ManualClock::at_epoch(MonotonicInstant::ZERO, origin));
        let mut port = build_concurrent_matrix_port(&clock);
        let cli_cap = CapabilityId::const_new::<1>();
        let jid = test_job_id;
        let confirmed_stop = ProcessStopStatus::ConfirmedStopped(
            ConfirmedTermination::from_threaded_worker_exit(crate::runner::RunStopped::for_test()),
        );
        let confirmed_with_out = ProcessStopStatus::ConfirmedWithOutput {
            output: matrix_ok_output(),
            termination: ConfirmedTermination::from_output_reaped(
                ContainmentTier::ProcessGroupOnly,
            ),
        };

        with_cancel_event(|cancel_event| {
            let mut st_exhaust_cancel = MatrixHandleState::new(Arc::clone(&clock));
            for _ in 0..20 {
                st_exhaust_cancel.kills.push_back(Err(ProcessError::IoFailed("busy".to_owned())));
            }
            st_exhaust_cancel.stops.push_back(ProcessStopStatus::StillRunning);
            st_exhaust_cancel.stops.push_back(confirmed_stop);
            push_matrix_handle(&mut port, st_exhaust_cancel);
            let j_exhaust_cancel = jid(17);
            assert_eq!(port.dispatch(make_job(j_exhaust_cancel, cli_cap, vec!["cx"])), Ok(()));
            assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: j_exhaust_cancel }));
            port.send_cancel(j_exhaust_cancel, CancelSignal::Requested(cancel_event));
            for _ in 0..16 {
                port.send_cancel(j_exhaust_cancel, CancelSignal::Requested(cancel_event));
            }
            port.send_cancel(j_exhaust_cancel, CancelSignal::Requested(cancel_event));
            assert_eq!(port.poll_report(), None);
            assert_eq!(
                port.poll_report(),
                Some(WorkerReport::CancelAcknowledged { job: j_exhaust_cancel, cancel_event })
            );
            assert_eq!(
                port.poll_report(),
                Some(WorkerReport::Failed {
                    job: j_exhaust_cancel,
                    reason: FailureKind::Cancelled
                })
            );

            let mut st_exhaust_poll = MatrixHandleState::new(Arc::clone(&clock));
            for _ in 0..20 {
                st_exhaust_poll.kills.push_back(Err(ProcessError::IoFailed("busy".to_owned())));
            }
            for _ in 0..16 {
                st_exhaust_poll.stops.push_back(ProcessStopStatus::StillRunning);
            }
            st_exhaust_poll.stops.push_back(confirmed_with_out.clone());
            push_matrix_handle(&mut port, st_exhaust_poll);
            let j_exhaust_poll = jid(18);
            assert_eq!(port.dispatch(make_job(j_exhaust_poll, cli_cap, vec!["px"])), Ok(()));
            assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: j_exhaust_poll }));
            port.send_cancel(j_exhaust_poll, CancelSignal::Requested(cancel_event));
            for _ in 0..16 {
                assert_eq!(port.poll_report(), None);
            }
            assert!(
                matches!(port.poll_report(), Some(WorkerReport::Succeeded { job, .. }) if job == j_exhaust_poll)
            );

            let mut st_late_out = MatrixHandleState::new(Arc::clone(&clock));
            st_late_out.kills.push_back(Err(ProcessError::IoFailed("busy".to_owned())));
            st_late_out.kills.push_back(Err(ProcessError::IoFailed("busy".to_owned())));
            st_late_out.stops.push_back(confirmed_with_out);
            push_matrix_handle(&mut port, st_late_out);
            let j_late_out = jid(19);
            assert_eq!(port.dispatch(make_job(j_late_out, cli_cap, vec!["cl"])), Ok(()));
            assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: j_late_out }));
            port.send_cancel(j_late_out, CancelSignal::Requested(cancel_event));
            let _ = clock.advance_millis(2_000);
            assert_eq!(
                port.poll_report(),
                Some(WorkerReport::Failed { job: j_late_out, reason: FailureKind::TimedOut })
            );
        });
    }

    struct FlakyLivenessKillHandle {
        kills: std::collections::VecDeque<Result<(), ProcessError>>,
        stops: std::collections::VecDeque<crate::runner::ProcessStopStatus>,
    }

    impl SpawnedProcess for FlakyLivenessKillHandle {
        fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
            Ok(None)
        }

        fn kill(&mut self) -> Result<(), ProcessError> {
            self.kills.pop_front().unwrap_or(Ok(()))
        }

        fn poll_stop_status(&mut self) -> crate::runner::ProcessStopStatus {
            self.stops.pop_front().unwrap_or(crate::runner::ProcessStopStatus::StillRunning)
        }
    }

    struct FlakyLivenessSpawner(std::collections::VecDeque<FlakyLivenessKillHandle>);

    impl ProcessSpawner for FlakyLivenessSpawner {
        type Handle = FlakyLivenessKillHandle;

        fn spawn(&mut self, _spec: &CommandSpec) -> Result<Self::Handle, ProcessError> {
            self.0.pop_front().ok_or(ProcessError::NoScriptedResponse)
        }
    }

    #[test]
    fn covers_sync_steering_and_completed_telemetry_cache() {
        use symbiote_runtime::{SteeringGuidance, WorkerPort as _};

        use crate::worker::{
            CliFailureClass, CliFailureDiagnostic, CompletedTelemetryCache,
            MAX_RETAINED_FAILURE_DIAGNOSTICS, WorkerProgressTelemetry,
        };

        let mut runner = FakeProcessRunner::new();
        runner.push_output(ProcessOutput::new(
            ProcessExit::SUCCESS,
            r#"{"status":"SUCCESS","response":"{\"outcome\":1,\"context_delta\":[\"ok\"],\"expansion\":null}"}"#,
            "",
        ));
        let mut sync_port = CliWorkerPort::new(CliProviderConfig::agy(), runner, Vec::new());
        let j1 = JobId::const_new::<1>();
        let hint = SteeringGuidance::try_new("focus on liveness".to_owned()).expect("guidance");
        sync_port.deliver_steering_guidance(j1, &[]);
        assert_eq!(
            sync_port.dispatch_with_guidance(
                make_job(j1, CapabilityId::const_new::<1>(), vec![]),
                &[hint]
            ),
            Ok(())
        );
        assert_eq!(sync_port.poll_report(), Some(WorkerReport::Started { job: j1 }));
        assert!(
            matches!(sync_port.poll_report(), Some(WorkerReport::Succeeded { job, .. }) if job == j1)
        );
        assert!(
            sync_port.runner().recorded()[0].args.iter().any(|a| a.contains("focus on liveness"))
        );

        let mut cache = CompletedTelemetryCache::new();
        for id in 1..=(MAX_RETAINED_FAILURE_DIAGNOSTICS as u64 + 2) {
            if let Some(job_id) = JobId::try_from_u64(id) {
                cache.record(WorkerProgressTelemetry {
                    job_id,
                    elapsed_ms: id,
                    bytes_observed: id * 10,
                    idle_ms: 0,
                });
            }
        }
        cache.record(WorkerProgressTelemetry {
            job_id: JobId::const_new::<10>(),
            elapsed_ms: 999,
            bytes_observed: 42,
            idle_ms: 1,
        });
        assert_eq!(cache.get(JobId::const_new::<10>()).map(|t| t.elapsed_ms), Some(999));

        assert_eq!(CliFailureClass::LivenessTimedOut.failure_kind(), FailureKind::TimedOut);
        assert!(CliFailureClass::LivenessTimedOut.default_summary().contains("liveness"));
        assert!(
            CliFailureDiagnostic::try_new(CliFailureClass::LivenessTimedOut, None, None).is_ok()
        );
        assert!(
            CliFailureDiagnostic::try_new(
                CliFailureClass::LivenessTimedOut,
                Some(ProcessExit::SUCCESS),
                None,
            )
            .is_err()
        );
    }

    #[test]
    fn covers_liveness_stopping_retry_and_heartbeat_edges() {
        use std::collections::VecDeque;
        use symbiote_runtime::{ManualClock, WorkerPort as _};

        use crate::runner::{LivenessTimeoutSecs, ProcessStopStatus};
        use crate::worker::{CliFailureClass, CliFailureDiagnostic};

        let handle = FlakyLivenessKillHandle {
            kills: VecDeque::from([
                Err(ProcessError::IoFailed("busy-1".to_owned())),
                Err(ProcessError::IoFailed("busy-2".to_owned())),
                Ok(()),
            ]),
            stops: VecDeque::from([ProcessStopStatus::StillRunning]),
        };
        let cfg = CliProviderConfig::agy()
            .with_timeout_secs(CliTimeoutSecs::const_new::<20>())
            .with_liveness_timeout_secs(Some(LivenessTimeoutSecs::const_new::<2>()));
        let mut conc = ConcurrentCliWorkerPort::with_clock(
            cfg,
            FlakyLivenessSpawner(VecDeque::from([handle])),
            ManualClock::new(),
            Vec::new(),
        );
        let j2 = JobId::const_new::<2>();
        assert!(!conc.record_job_heartbeat(j2));
        conc.deliver_steering_guidance(j2, &[]);
        assert_eq!(conc.dispatch(make_job(j2, CapabilityId::const_new::<1>(), vec![])), Ok(()));
        assert_eq!(conc.poll_report(), Some(WorkerReport::Started { job: j2 }));
        assert_eq!(conc.active_job_telemetry().len(), 1);
        assert!(conc.record_job_heartbeat(j2));
        let _ = conc.clock().advance_millis(2_000);
        assert_eq!(conc.poll_report(), None);
        assert!(!conc.record_job_heartbeat(j2));
        conc.send_cancel(j2, CancelSignal::FenceRetired);
        assert_eq!(conc.poll_report(), None);
        assert_eq!(
            conc.poll_report(),
            Some(WorkerReport::Failed { job: j2, reason: FailureKind::TimedOut })
        );
        assert_eq!(
            conc.failure_diagnostic(j2).map(CliFailureDiagnostic::class),
            Some(CliFailureClass::LivenessTimedOut)
        );
        assert!(conc.completed_job_telemetry(j2).is_some());

        // Synthetic in-flight jobs are excluded from active process telemetry snapshots.
        let j3 = JobId::const_new::<3>();
        let synth_job = make_job(j3, CapabilityId::const_new::<9>(), vec![]);
        let mut router = crate::routing::CapabilityTaskRouter::new();
        assert!(
            router
                .insert(
                    crate::routing::TaskRouteKey::for_job(&synth_job),
                    crate::routing::TaskRoute::Synthetic(crate::routing::SyntheticOutcome::empty(
                        GuardTag::const_new::<1>(),
                    )),
                )
                .is_ok()
        );
        let mut synth_worker = ConcurrentCliWorkerPort::with_clock(
            CliProviderConfig::agy(),
            FlakyLivenessSpawner(VecDeque::new()),
            ManualClock::new(),
            Vec::new(),
        )
        .with_task_router(router);
        assert_eq!(synth_worker.dispatch(synth_job), Ok(()));
        assert_eq!(synth_worker.active_job_telemetry(), Vec::new());
    }

    #[test]
    fn completed_telemetry_and_failure_diagnostic_caches_replace_and_evict_bounded_entries() {
        let mut telemetry_cache = super::super::CompletedTelemetryCache::new();
        let mut diagnostic_cache = super::super::FailureDiagnosticCache::new();
        let cap = super::super::MAX_RETAINED_FAILURE_DIAGNOSTICS;
        let first_id = JobId::const_new::<1>();

        // Fill up to capacity + 1 to trigger oldest-entry eviction.
        for raw in 1..=(cap as u64 + 1) {
            if let Some(job_id) =
                core::num::NonZeroU64::new(raw).and_then(|nz| JobId::try_new(nz).ok())
            {
                telemetry_cache.record(super::super::WorkerProgressTelemetry {
                    job_id,
                    elapsed_ms: raw,
                    bytes_observed: raw * 2,
                    idle_ms: 0,
                });
                diagnostic_cache.record(
                    job_id,
                    CliFailureDiagnostic::from_kind(super::super::CliFailureKind::TimedOut, None),
                );
            }
        }
        assert_eq!(telemetry_cache.get(first_id), None);
        assert_eq!(diagnostic_cache.get(first_id), None);

        // Overwrite an existing retained entry to cover the in-place replacement branch.
        let retained_id = JobId::const_new::<2>();
        let updated = super::super::WorkerProgressTelemetry {
            job_id: retained_id,
            elapsed_ms: 999,
            bytes_observed: 42,
            idle_ms: 7,
        };
        telemetry_cache.record(updated);
        assert_eq!(telemetry_cache.get(retained_id), Some(updated));
        diagnostic_cache.record(
            retained_id,
            CliFailureDiagnostic::from_kind(super::super::CliFailureKind::Cancelled, None),
        );
        assert_eq!(
            diagnostic_cache.get(retained_id).map(CliFailureDiagnostic::class),
            Some(CliFailureClass::Cancelled)
        );
    }

    #[test]
    fn ordered_cli_workers_stream_monotonic_sequenced_reports_and_honor_fence_retired() {
        use symbiote_runtime::{JobReportCursor, JobReportSeq};

        let mut runner = FakeProcessRunner::new();
        runner.push_stdout(
            r#"{"status":"SUCCESS","response":"{\"outcome\":1,\"context_delta\":[\"sync-ok\"]}"}"#,
        );
        let mut ordered_sync =
            CliWorkerPort::new(CliProviderConfig::agy(), runner, Vec::new()).into_ordered();
        let j1 = JobId::const_new::<1>();
        let j2 = JobId::const_new::<2>();
        assert_eq!(
            ordered_sync.dispatch(make_job(j1, CapabilityId::const_new::<1>(), vec![])),
            Ok(())
        );
        assert_eq!(ordered_sync.poll_durable_report(), Some(WorkerReport::Started { job: j1 }));
        assert_eq!(ordered_sync.unacknowledged_report_seq(), Some(JobReportSeq::const_new::<1>()));
        ordered_sync.acknowledge_report(j1);
        assert_eq!(ordered_sync.unacknowledged_report_seq(), None);
        assert!(matches!(
            ordered_sync.poll_durable_report(),
            Some(WorkerReport::Succeeded { job, .. }) if job == j1
        ));
        assert_eq!(ordered_sync.unacknowledged_report_seq(), Some(JobReportSeq::const_new::<2>()));
        ordered_sync.acknowledge_report(j1);

        // FenceRetired suppresses CancelAcknowledged and emits only Failed(Cancelled).
        assert_eq!(
            ordered_sync.dispatch(make_job(j2, CapabilityId::const_new::<1>(), vec![])),
            Ok(())
        );
        ordered_sync.send_cancel(j2, CancelSignal::FenceRetired);
        assert_eq!(ordered_sync.poll_report(), Some(WorkerReport::Started { job: j2 }));
        assert_eq!(
            ordered_sync.poll_report(),
            Some(WorkerReport::Failed { job: j2, reason: FailureKind::Cancelled })
        );
        assert_eq!(ordered_sync.poll_report(), None);

        // ConcurrentCliWorkerPort::into_ordered() streams monotonic sequences and honors cursor restore.
        let mut spawner = ScriptedSpawner::default();
        spawner.next.push_back(Ok(ScriptedHandle::new(
            Some(Ok(ProcessOutput::new(
                ProcessExit::SUCCESS,
                r#"{"status":"SUCCESS","response":"{\"outcome\":1,\"context_delta\":[\"conc-ok\"]}"}"#,
                String::new(),
            ))),
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
        )));
        spawner.next.push_back(Ok(ScriptedHandle::new(
            None,
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
        )));
        let mut ordered_conc =
            ConcurrentCliWorkerPort::new(CliProviderConfig::agy(), spawner, Vec::new())
                .into_ordered();
        let j3 = JobId::const_new::<3>();
        let j4 = JobId::const_new::<4>();
        ordered_conc
            .restore_job_report_cursor(j3, JobReportCursor::Next(JobReportSeq::const_new::<5>()));
        assert_eq!(
            ordered_conc.dispatch(make_job(j3, CapabilityId::const_new::<1>(), vec![])),
            Ok(())
        );
        assert_eq!(ordered_conc.poll_durable_report(), Some(WorkerReport::Started { job: j3 }));
        assert_eq!(ordered_conc.unacknowledged_report_seq(), Some(JobReportSeq::const_new::<5>()));
        ordered_conc.acknowledge_report(j3);
        assert!(matches!(
            ordered_conc.poll_durable_report(),
            Some(WorkerReport::Succeeded { job, .. }) if job == j3
        ));
        assert_eq!(ordered_conc.unacknowledged_report_seq(), Some(JobReportSeq::const_new::<6>()));
        ordered_conc.acknowledge_report(j3);

        // FenceRetired on concurrent worker emits Failed(Cancelled) without CancelAcknowledged.
        assert_eq!(
            ordered_conc.dispatch(make_job(j4, CapabilityId::const_new::<1>(), vec![])),
            Ok(())
        );
        ordered_conc.send_cancel(j4, CancelSignal::FenceRetired);
        assert_eq!(ordered_conc.poll_report(), Some(WorkerReport::Started { job: j4 }));
        assert_eq!(
            ordered_conc.poll_report(),
            Some(WorkerReport::Failed { job: j4, reason: FailureKind::Cancelled })
        );
        assert_eq!(ordered_conc.poll_report(), None);
    }

    #[test]
    fn cli_workers_verify_session_binding_and_preserve_requested_cancel_over_fence_retired() {
        let binding = symbiote_runtime::SessionBinding::new(
            symbiote_kernel::SessionId::const_new::<1>(),
            symbiote_runtime::SessionOriginDigest::from_bytes(b"cli-verify-binding"),
        );
        let cancel_ev = symbiote_runtime::EventId::try_new(1, 7);
        assert!(cancel_ev.is_ok());
        let Ok(cancel_ev) = cancel_ev else {
            return;
        };

        let mut sync_worker =
            CliWorkerPort::new(CliProviderConfig::agy(), FakeProcessRunner::new(), Vec::new());
        assert_eq!(sync_worker.verify_session_binding(binding), Ok(()));
        assert_eq!(sync_worker.bind_session(binding), Ok(()));
        assert_eq!(sync_worker.verify_session_binding(binding), Ok(()));
        let j_sync = JobId::const_new::<9>();
        assert_eq!(
            sync_worker.dispatch(make_job(j_sync, CapabilityId::const_new::<1>(), vec![])),
            Ok(())
        );
        sync_worker.send_cancel(j_sync, CancelSignal::Requested(cancel_ev));
        // Follow-up FenceRetired while queued must preserve the held Requested(cancel_ev).
        sync_worker.send_cancel(j_sync, CancelSignal::FenceRetired);
        assert_eq!(sync_worker.poll_report(), Some(WorkerReport::Started { job: j_sync }));
        assert_eq!(
            sync_worker.poll_report(),
            Some(WorkerReport::CancelAcknowledged { job: j_sync, cancel_event: cancel_ev })
        );
        assert_eq!(
            sync_worker.poll_report(),
            Some(WorkerReport::Failed { job: j_sync, reason: FailureKind::Cancelled })
        );

        let mut spawner = ScriptedSpawner::default();
        spawner.next.push_back(Ok(ScriptedHandle::new(
            None,
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
        )));
        let mut conc_worker =
            ConcurrentCliWorkerPort::new(CliProviderConfig::agy(), spawner, Vec::new());
        assert_eq!(conc_worker.verify_session_binding(binding), Ok(()));
        assert_eq!(conc_worker.bind_session(binding), Ok(()));
        assert_eq!(conc_worker.verify_session_binding(binding), Ok(()));

        let j1 = JobId::const_new::<1>();
        assert_eq!(
            conc_worker.dispatch(make_job(j1, CapabilityId::const_new::<1>(), vec![])),
            Ok(())
        );
        conc_worker.send_cancel(j1, CancelSignal::Requested(cancel_ev));
        // A follow-up FenceRetired must preserve the held Requested(cancel_ev) correlation.
        conc_worker.send_cancel(j1, CancelSignal::FenceRetired);
        assert_eq!(conc_worker.poll_report(), Some(WorkerReport::Started { job: j1 }));
        assert_eq!(
            conc_worker.poll_report(),
            Some(WorkerReport::CancelAcknowledged { job: j1, cancel_event: cancel_ev })
        );
        assert_eq!(
            conc_worker.poll_report(),
            Some(WorkerReport::Failed { job: j1, reason: FailureKind::Cancelled })
        );
    }

    #[test]
    fn recorded_producer_is_what_was_sent_for_both_providers() {
        use symbiote_runtime::ProducerProvenance;

        let instructions = PromptText::try_new("Review for soundness.".to_owned()).expect("text");
        let capability = CapabilityId::const_new::<1>();
        let mut router = CapabilityTaskRouter::new();
        let key = TaskRouteKey::root(TransitionId::const_new::<1>(), capability);
        let route = TaskRoute::Cli(CliTaskRoute::with_instructions(instructions.clone()));
        assert!(router.insert(key, route).is_ok());

        for (mut config, name) in
            [(CliProviderConfig::agy(), "agy"), (CliProviderConfig::codex(), "codex")]
        {
            config.model =
                Some(symbiote_atlas::ModelName::try_new("m-1".to_owned()).expect("model"));
            let mut port = CliWorkerPort::new(config, FakeProcessRunner::new(), Vec::new())
                .with_task_router(router.clone());
            let job = make_job(JobId::const_new::<1>(), capability, vec!["ctx"]);
            let recorded = match port.producer_provenance(&job) {
                ProducerProvenance::Recorded(recorded) => Some(recorded),
                ProducerProvenance::Synthetic => None,
            };
            let recorded = recorded.expect("a job with a prompt has a recorded producer");

            assert_eq!(port.dispatch(job), Ok(()));
            while port.poll_report().is_some() {}

            let sent = port.runner().recorded().first().cloned().expect("one command");
            let prompt = sent.args.iter().find_map(|arg| arg.strip_prefix("--print="));
            let prompt = if name == "agy" { prompt } else { Some(sent.stdin.as_str()) };
            let prompt = prompt.expect("the prompt that was sent");
            assert_eq!(recorded.provider().as_str(), name);
            assert_eq!(sent.program.as_str(), name);
            let model = sent.args.windows(2).find(|pair| pair[0] == "--model").map(|pair| &pair[1]);
            assert_eq!(recorded.prompt(), prompt.as_bytes());
            assert_eq!(
                recorded.model().map(symbiote_provider_contract::ModelName::as_str),
                model.map(crate::runner::CommandArg::as_str)
            );
            assert_eq!(model.map(crate::runner::CommandArg::as_str), Some("m-1"));
            assert_eq!(recorded.instructions(), Some(instructions.as_str().as_bytes()));
            assert!(prompt.contains(instructions.as_str()));
        }
    }

    #[test]
    fn codex_schema_file_stays_while_the_stop_of_a_failed_run_is_not_confirmed() {
        /// The run fails, and its process is stopped only when `gate` says so.
        #[derive(Clone)]
        struct UnstoppedRunner {
            gate: Arc<std::sync::atomic::AtomicU8>,
            schema: Arc<Mutex<Option<std::path::PathBuf>>>,
        }

        impl ProcessRunner for UnstoppedRunner {
            fn run(&mut self, _spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
                Err(ProcessError::NoScriptedResponse)
            }

            fn run_with_env_policy(
                &mut self,
                spec: &CommandSpec,
                _env_policy: &crate::env_policy::ChildEnvPolicy,
                _timeout: Option<CliTimeoutSecs>,
                _budget_ms: Option<u64>,
                _cancelled: Option<&std::sync::atomic::AtomicBool>,
            ) -> Result<Option<ProcessOutput>, crate::runner::ProcessFailure> {
                let schema = spec.args.windows(2).find(|pair| pair[0] == "--output-schema");
                *self.schema.lock().expect("lock") =
                    schema.map(|pair| std::path::PathBuf::from(pair[1].as_str()));
                let handle = GatedUnconfirmedHandle(Arc::clone(&self.gate));
                Err(crate::runner::ProcessFailure::with_unconfirmed_stop(
                    ProcessError::IoFailed("pipe".to_owned()),
                    crate::runner::BoxedSpawnedProcess::new(Box::new(handle)),
                ))
            }
        }

        let gate = Arc::new(std::sync::atomic::AtomicU8::new(0));
        let schema = Arc::new(Mutex::new(None));
        let runner = UnstoppedRunner { gate: Arc::clone(&gate), schema: Arc::clone(&schema) };
        let mut port = CliWorkerPort::new(CliProviderConfig::codex(), runner, Vec::new());
        let job = JobId::const_new::<1>();
        assert_eq!(port.dispatch(make_job(job, CapabilityId::const_new::<1>(), vec![])), Ok(()));
        assert_eq!(port.poll_report(), Some(WorkerReport::Started { job }));
        assert_eq!(port.poll_report(), None);

        let path = schema.lock().expect("lock").clone().expect("codex gets a schema file");
        assert!(path.is_file(), "the process may still read its schema file");
        for not_confirmed in [0, 1] {
            gate.store(not_confirmed, std::sync::atomic::Ordering::Release);
            assert_eq!(port.poll_report(), None);
            assert!(path.is_file());
        }

        gate.store(2, std::sync::atomic::Ordering::Release);
        assert!(matches!(port.poll_report(), Some(WorkerReport::Failed { .. })));
        assert!(!path.exists());
    }
}

#[path = "worker_second_ask.rs"]
mod second_ask;
