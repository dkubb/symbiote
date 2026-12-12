//! Executable integration scenarios bound 1:1 to `spec/features/adapter-cli.feature`.

#![forbid(unsafe_code)]

use core::str::FromStr;

use symbiote_adapter_cli::{
    CliProviderConfig, CliWorkerPort, CommandArgs, CommandSpec, CommandStdin, ExitCode,
    FakeProcessRunner, ProcessError, ProcessExit, ProcessOutput, ProcessRunner, ProgramName,
    PromptText, StdProcessRunner, build_command_spec, provider_response_json_schema,
    render_job_prompt,
};
use symbiote_atlas::{
    InMemoryPatternCatalog, Pattern, PatternCatalog, PatternId, PatternVersion, sequence,
};
use symbiote_context::{Context, ContextStore, EffectiveInput};
use symbiote_kernel::{
    CapabilityId, Fact, FailureKind, JobId, JobPhase, ROOT_SCOPE_ID, RevisionId, SessionId,
};
use symbiote_petri::{GuardTag, TransitionId, WorkflowNet};
use symbiote_runtime::{
    Coordinator, DeterministicEnv, DispatchedJob, InMemoryEventLogStore, TickOutcome,
};
use symbiote_scheduler::{Capacity, CausalFifoRanker, SchedulerPolicy};

type CliCoordinator = Coordinator<
    String,
    InMemoryEventLogStore,
    InMemoryPatternCatalog<CapabilityId, GuardTag>,
    CliWorkerPort<FakeProcessRunner>,
    DeterministicEnv,
    CausalFifoRanker,
>;

fn build_coordinator(
    config: CliProviderConfig,
    runner: FakeProcessRunner,
    catalog: InMemoryPatternCatalog<CapabilityId, GuardTag>,
    catalog_ids: Vec<PatternId>,
) -> CliCoordinator {
    let worker = CliWorkerPort::new(config, runner, catalog_ids);
    Coordinator::new(
        InMemoryEventLogStore::new(),
        catalog,
        worker,
        DeterministicEnv::new(),
        SchedulerPolicy::new(Capacity::const_new::<4>(), CausalFifoRanker),
        ContextStore::new(),
    )
}

fn drive_until_quiescent(coord: &mut CliCoordinator, max_ticks: usize) -> Option<TickOutcome> {
    for _ in 0..max_ticks {
        let outcome = coord.tick().ok()?;
        match outcome {
            TickOutcome::Progressed(_) | TickOutcome::ReportRefused { .. } => {}
            terminal => return Some(terminal),
        }
    }
    None
}

fn single_step_workflow(cap: CapabilityId) -> Option<WorkflowNet<CapabilityId, GuardTag>> {
    sequence(vec![cap]).ok()
}

/// Bound to `spec/features/adapter-cli.feature` (`@ACLI-01`).
#[test]
fn acli_01_coordinator_drives_agy_session_with_pattern_ref_splice() {
    let setup = PatternId::try_new("core/review".to_owned())
        .ok()
        .zip(single_step_workflow(CapabilityId::const_new::<1>()))
        .zip(single_step_workflow(CapabilityId::const_new::<2>()))
        .zip(Context::try_new(vec!["goal:audit".to_owned()]).ok());

    let checked = setup.and_then(|(((pattern_id, root_wf), child_wf), initial_ctx)| {
        let mut catalog = InMemoryPatternCatalog::new();
        catalog
            .register(Pattern::new(pattern_id.clone(), PatternVersion::const_new::<1>(), child_wf))
            .ok()?;

        let first_receipt = serde_json::json!({
            "status": "SUCCESS",
            "conversation_id": "agy-turn-1",
            "response": "```json\n{\"outcome\":1,\"context_delta\":[\"planned\"],\"expansion\":{\"PatternRef\":{\"id\":\"core/review\",\"version\":1}}}\n```"
        });
        let second_receipt = serde_json::json!({
            "status": "SUCCESS",
            "conversation_id": "agy-turn-2",
            "structured_output": {
                "outcome": 1,
                "context_delta": ["reviewed"],
                "expansion": null
            }
        });

        let mut runner = FakeProcessRunner::new();
        runner.push_stdout(first_receipt.to_string());
        runner.push_stdout(second_receipt.to_string());

        let mut coord = build_coordinator(
            CliProviderConfig::agy(),
            runner,
            catalog,
            vec![pattern_id],
        );
        drop(
            coord
                .start_session(
                    SessionId::const_new::<1>(),
                    root_wf,
                    initial_ctx,
                    GuardTag::const_new::<1>(),
                )
                .ok()?,
        );

        let final_outcome = drive_until_quiescent(&mut coord, 32)?;
        let TickOutcome::Completed(exit_tokens) = final_outcome else {
            return None;
        };
        assert_eq!(exit_tokens.len(), 1);
        let final_ctx = coord.contexts().get(*exit_tokens[0].data())?;
        assert_eq!(final_ctx.items(), &["goal:audit", "planned", "reviewed"]);

        let splice_admitted = coord.view().event_log().accepted().iter().any(|accepted| {
            matches!(
                accepted.payload(),
                Fact::SpliceAdmitted { new_revision, .. } if *new_revision > RevisionId::const_new::<1>()
            )
        });
        assert!(splice_admitted);

        let recorded = coord.worker().runner().recorded();
        assert_eq!(recorded.len(), 2);
        for spec in recorded {
            assert_eq!(spec.program.as_str(), "agy");
            assert!(spec.args.iter().any(|arg| arg == "--sandbox"));
            assert!(spec.args.last().is_some_and(|arg| arg.starts_with("--print=")));
            assert_eq!(spec.stdin.as_str(), "");
        }
        Some(())
    });
    assert_eq!(checked, Some(()));
}

/// Bound to `spec/features/adapter-cli.feature` (`@ACLI-02`).
#[test]
fn acli_02_coordinator_drives_codex_session_with_inline_workflow_splice() {
    let setup = single_step_workflow(CapabilityId::const_new::<10>())
        .zip(single_step_workflow(CapabilityId::const_new::<20>()))
        .zip(Context::try_new(vec!["goal:build".to_owned()]).ok());

    let checked = setup.and_then(|((root_wf, inline_wf), initial_ctx)| {
        let inline_json = serde_json::to_value(&inline_wf).ok()?;
        let first_payload = serde_json::json!({
            "outcome": 1,
            "context_delta": ["drafted"],
            "expansion": { "InlineWorkflow": inline_json }
        });
        let first_stream = format!(
            "{{\"type\":\"thread.started\",\"thread_id\":\"t-1\"}}\n{}\n{{\"type\":\"turn.completed\"}}\n",
            serde_json::json!({
                "type": "item.completed",
                "item": {
                    "id": "m-1",
                    "type": "agent_message",
                    "text": first_payload.to_string()
                }
            })
        );
        let second_stream = format!(
            "{{\"type\":\"thread.started\",\"thread_id\":\"t-2\"}}\n{}\n{{\"type\":\"turn.completed\"}}\n",
            serde_json::json!({
                "type": "item.completed",
                "item": {
                    "id": "m-2",
                    "type": "agent_message",
                    "text": "{\"outcome\":1,\"context_delta\":[\"verified\"]}"
                }
            })
        );

        let mut runner = FakeProcessRunner::new();
        runner.push_stdout(first_stream);
        runner.push_stdout(second_stream);

        let mut coord = build_coordinator(
            CliProviderConfig::codex(),
            runner,
            InMemoryPatternCatalog::new(),
            Vec::new(),
        );
        drop(
            coord
                .start_session(
                    SessionId::const_new::<2>(),
                    root_wf,
                    initial_ctx,
                    GuardTag::const_new::<1>(),
                )
                .ok()?,
        );

        let final_outcome = drive_until_quiescent(&mut coord, 32)?;
        let TickOutcome::Completed(exit_tokens) = final_outcome else {
            return None;
        };
        assert_eq!(exit_tokens.len(), 1);
        let final_ctx = coord.contexts().get(*exit_tokens[0].data())?;
        assert_eq!(final_ctx.items(), &["goal:build", "drafted", "verified"]);

        let recorded = coord.worker().runner().recorded();
        assert_eq!(recorded.len(), 2);
        for spec in recorded {
            assert_eq!(spec.program.as_str(), "codex");
            assert_eq!(spec.args.first().map(String::as_str), Some("exec"));
            assert!(spec.args.iter().any(|arg| arg == "--json"));
            assert_eq!(spec.args.last().map(String::as_str), Some("-"));
            assert!(spec.stdin.contains("CapabilityId:"));
        }
        Some(())
    });
    assert_eq!(checked, Some(()));
}

/// Bound to `spec/features/adapter-cli.feature` (`@ACLI-03`).
#[test]
fn acli_03_malformed_outputs_fail_closed_with_validation_rejected() {
    let invalid_inline_receipt = serde_json::json!({
        "status": "SUCCESS",
        "structured_output": {
            "outcome": 1,
            "context_delta": [],
            "expansion": {
                "InlineWorkflow": {
                    "net": { "places": [1, 2], "transitions": [] },
                    "entry": 1,
                    "exit": 1,
                    "terminals": []
                }
            }
        }
    })
    .to_string();

    let bad_outputs = [
        r#"{"status":"SUCCESS","response":"not-json-at-all"}"#.to_owned(),
        r#"{"status":"SUCCESS","response":"{\"outcome\":0,\"context_delta\":[]}"}"#.to_owned(),
        invalid_inline_receipt,
    ];

    for (idx, bad_stdout) in bad_outputs.into_iter().enumerate() {
        let checked = single_step_workflow(CapabilityId::const_new::<1>()).and_then(|wf| {
            let mut runner = FakeProcessRunner::new();
            runner.push_stdout(bad_stdout);
            let mut coord = build_coordinator(
                CliProviderConfig::agy(),
                runner,
                InMemoryPatternCatalog::new(),
                Vec::new(),
            );
            let session_id = SessionId::try_new((idx as u64) + 10).ok()?;
            drop(
                coord
                    .start_session(session_id, wf, Context::empty(), GuardTag::const_new::<1>())
                    .ok()?,
            );

            let terminal = drive_until_quiescent(&mut coord, 16)?;
            assert_eq!(terminal, TickOutcome::Idle);
            assert!(!coord.view().is_root_exited());
            assert_eq!(
                coord.view().job(JobId::const_new::<1>()).map(|r| r.phase),
                Some(JobPhase::Failed)
            );

            let rejected = coord.view().event_log().accepted().iter().any(|accepted| {
                matches!(
                    accepted.payload(),
                    Fact::JobFailed { reason: FailureKind::ValidationRejected, .. }
                )
            });
            assert!(rejected);
            Some(())
        });
        assert_eq!(checked, Some(()));
    }
}

/// Bound to `spec/features/adapter-cli.feature` (`@ACLI-04`).
#[test]
fn acli_04_nonzero_exit_spawn_failure_and_provider_error_map_to_capability_error() {
    let cases = [
        Ok(ProcessOutput {
            exit: ProcessExit::Exited(ExitCode::const_new::<42>()),
            stdout: String::new(),
            stderr: "cli crashed".to_owned(),
        }),
        Err(ProcessError::SpawnFailed { program: "codex".to_owned(), detail: "ENOENT".to_owned() }),
        Ok(ProcessOutput {
            exit: ProcessExit::SUCCESS,
            stdout: r#"{"type":"turn.failed","error":{"message":"backend error"}}"#.to_owned(),
            stderr: String::new(),
        }),
    ];

    for (idx, scripted) in cases.into_iter().enumerate() {
        let checked = single_step_workflow(CapabilityId::const_new::<1>()).and_then(|wf| {
            let runner = FakeProcessRunner::with_responses([scripted]);
            let mut coord = build_coordinator(
                CliProviderConfig::codex(),
                runner,
                InMemoryPatternCatalog::new(),
                Vec::new(),
            );
            let session_id = SessionId::try_new((idx as u64) + 20).ok()?;
            drop(
                coord
                    .start_session(session_id, wf, Context::empty(), GuardTag::const_new::<1>())
                    .ok()?,
            );

            let terminal = drive_until_quiescent(&mut coord, 16)?;
            assert_eq!(terminal, TickOutcome::Idle);
            assert_eq!(coord.view().admission_count(), 0);
            assert_eq!(
                coord.view().job(JobId::const_new::<1>()).map(|r| r.phase),
                Some(JobPhase::Failed)
            );

            let cap_err = coord.view().event_log().accepted().iter().any(|accepted| {
                matches!(
                    accepted.payload(),
                    Fact::JobFailed { reason: FailureKind::CapabilityError, .. }
                )
            });
            assert!(cap_err);
            Some(())
        });
        assert_eq!(checked, Some(()));
    }
}

/// Bound to `spec/features/adapter-cli.feature` (`@ACLI-05`).
#[test]
fn acli_05_pre_execution_cancel_avoids_spawning_subprocess() {
    let checked = single_step_workflow(CapabilityId::const_new::<1>()).and_then(|wf| {
        let mut runner = FakeProcessRunner::new();
        runner.push_stdout(
            r#"{"status":"SUCCESS","response":"{\"outcome\":1,\"context_delta\":[]}"}"#,
        );
        let mut coord = build_coordinator(
            CliProviderConfig::agy(),
            runner,
            InMemoryPatternCatalog::new(),
            Vec::new(),
        );
        drop(
            coord
                .start_session(
                    SessionId::const_new::<30>(),
                    wf,
                    Context::empty(),
                    GuardTag::const_new::<1>(),
                )
                .ok()?,
        );

        // Tick 1: CreateJob. Tick 2: SubmitJob + WorkerPort::dispatch (queues Started + pending job).
        drop(coord.tick().ok()?);
        drop(coord.tick().ok()?);
        assert_eq!(
            coord.view().job(JobId::const_new::<1>()).map(|r| r.phase),
            Some(JobPhase::Submitted)
        );

        // Cancel before the subprocess runs.
        drop(coord.request_cancel(JobId::const_new::<1>()).ok()?);

        // Remaining ticks emit Started -> CancelAcknowledged -> Failed(Cancelled) -> Idle.
        let terminal = drive_until_quiescent(&mut coord, 16)?;
        assert_eq!(terminal, TickOutcome::Idle);
        assert_eq!(
            coord.view().job(JobId::const_new::<1>()).map(|r| r.phase),
            Some(JobPhase::Cancelled)
        );
        assert_eq!(coord.worker().runner().recorded(), []);
        assert_eq!(coord.worker().runner().remaining(), 1);
        Some(())
    });
    assert_eq!(checked, Some(()));
}

/// Bound to `spec/features/adapter-cli.feature` (`@ACLI-06`).
#[test]
fn acli_06_command_spec_uses_path_resolved_binaries_and_safe_prompt_delivery() {
    let checked = PromptText::from_str("--help should not run").ok().map(|prompt| {
        let agy_spec = build_command_spec(&CliProviderConfig::agy(), &prompt);
        assert_eq!(agy_spec.program.as_str(), "agy");
        assert_eq!(agy_spec.args.last().map(String::as_str), Some("--print=--help should not run"));
        assert_eq!(agy_spec.stdin.as_str(), "");

        let codex_spec = build_command_spec(&CliProviderConfig::codex(), &prompt);
        assert_eq!(codex_spec.program.as_str(), "codex");
        assert_eq!(codex_spec.args.first().map(String::as_str), Some("exec"));
        assert!(codex_spec.args.iter().any(|arg| arg == "--json"));
        assert!(codex_spec.args.iter().any(|arg| arg == "--ephemeral"));
        assert!(codex_spec.args.iter().any(|arg| arg == "read-only"));
        assert_eq!(codex_spec.args.last().map(String::as_str), Some("-"));
        assert_eq!(codex_spec.stdin.as_str(), "--help should not run");
    });
    assert_eq!(checked, Some(()));
}

/// Bound to `spec/features/adapter-cli.feature` (`@ACLI-07`).
#[test]
fn acli_07_schema_and_prompt_export_closed_definitions_deterministically() {
    let schema = provider_response_json_schema();
    assert_eq!(schema.get("type").and_then(serde_json::Value::as_str), Some("object"));
    assert_eq!(
        schema.get("additionalProperties").and_then(serde_json::Value::as_bool),
        Some(false)
    );
    assert!(
        schema.get("$defs").and_then(serde_json::Value::as_object).is_some_and(|defs| {
            defs.contains_key("Pattern") && defs.contains_key("WorkflowNet")
        })
    );

    let checked = Context::try_new(vec!["fact-1".to_owned()])
        .ok()
        .zip(PatternId::try_new("core/split".to_owned()).ok())
        .map(|(ctx, pid)| {
            let job = DispatchedJob {
                job_id: JobId::const_new::<4>(),
                scope: ROOT_SCOPE_ID,
                transition: TransitionId::const_new::<2>(),
                input: EffectiveInput::new(CapabilityId::const_new::<8>(), ctx),
            };
            let first = render_job_prompt(&job, std::slice::from_ref(&pid));
            let second = render_job_prompt(&job, std::slice::from_ref(&pid));
            assert_eq!(first, second);
            assert!(first.contains("CapabilityId: 8"));
            assert!(first.contains("fact-1"));
            assert!(first.contains("core/split"));
            assert!(first.contains("\"WorkflowNet\""));
        });
    assert_eq!(checked, Some(()));
}

/// Bound to `spec/features/adapter-cli.feature` (`@ACLI-08`).
#[test]
fn acli_08_std_process_runner_handles_stdin_exit_codes_and_spawn_errors() {
    let mut runner = StdProcessRunner::new();

    let checked = ProgramName::from_str("/bin/sh")
        .ok()
        .zip(CommandArgs::try_new(vec!["-c".to_owned(), "cat".to_owned()]).ok())
        .zip(CommandStdin::from_str("symbiote-roundtrip").ok())
        .zip(CommandArgs::try_new(vec!["-c".to_owned(), "printf err >&2; exit 5".to_owned()]).ok())
        .zip(ProgramName::from_str("symbiote-missing-binary-acli-08").ok())
        .map(|((((sh, cat_args), stdin), fail_args), missing_prog)| {
            let echo = runner.run(&CommandSpec {
                program: sh.clone(),
                args: cat_args,
                stdin,
                working_dir: None,
            });
            assert_eq!(
                echo,
                Ok(ProcessOutput {
                    exit: ProcessExit::SUCCESS,
                    stdout: "symbiote-roundtrip".to_owned(),
                    stderr: String::new(),
                })
            );

            let fail = runner.run(&CommandSpec {
                program: sh,
                args: fail_args,
                stdin: CommandStdin::empty(),
                working_dir: None,
            });
            assert_eq!(
                fail,
                Ok(ProcessOutput {
                    exit: ProcessExit::Exited(ExitCode::const_new::<5>()),
                    stdout: String::new(),
                    stderr: "err".to_owned(),
                })
            );

            let missing = runner.run(&CommandSpec {
                program: missing_prog,
                args: CommandArgs::empty(),
                stdin: CommandStdin::empty(),
                working_dir: None,
            });
            assert!(matches!(missing, Err(ProcessError::SpawnFailed { .. })));
        });
    assert_eq!(checked, Some(()));
}
