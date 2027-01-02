//! Executable integration scenarios bound 1:1 to `spec/features/adapter-cli.feature`.

#![forbid(unsafe_code)]
#![expect(
    clippy::disallowed_methods,
    reason = "tests exercise real OS clocks, threads, or subprocess fixtures"
)]

use core::str::FromStr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use symbiote_adapter_cli::{
    CapabilityTaskRouter, CgroupControlFile, CgroupLeafName, CgroupProcsState, CgroupV2Fs,
    CgroupV2Leaf, CgroupV2Root, ChildEnvPolicy, ChildOutputStream, ChildStdinStream,
    CliExecutionMode, CliFailureClass, CliFailureDiagnostic, CliProviderConfig, CliProviderKind,
    CliTaskRoute, CliTimeoutSecs, CliWorkerPort, CommandArgs, CommandSpec, CommandStdin,
    ConcurrentCliWorkerPort, ConfirmedTermination, ContainmentTier, ExitCode, FakeProcessRunner,
    GroupKillOutcome, GroupProbeStatus, LeaderPollStatus, MAX_COMMAND_STDIN_BYTES,
    MAX_PROMPT_BYTES, ManagedChildPort, OsProcessControl, ProcessControlPort, ProcessError,
    ProcessExit, ProcessFailure, ProcessOutput, ProcessRunner, ProcessSpawner, ProcessStopStatus,
    ProgramName, PromptText, ResponseSchemaProfile, SecretEnvVarName, SessionEscapeStatus,
    SharedProcessRunner, SpawnedProcess, StdProcessRunner, StdSpawnedProcess, StdinDeliveryState,
    SyntheticOutcome, TaskRoute, TaskRouteKey, TerminationProofBasis, WorkingDir,
    build_command_spec, is_delegated_cgroup_v2_root_ready, provider_response_json_schema,
    provider_response_openai_strict_schema, render_job_prompt, render_job_prompt_for_profile,
    render_routed_job_prompt_for_profile,
};
use symbiote_atlas::{
    InMemoryPatternCatalog, Pattern, PatternCatalog, PatternId, PatternVersion, fan_out_join,
    sequence,
};
use symbiote_context::{Context, ContextStore, EffectiveInput};
use symbiote_kernel::{
    CapabilityId, Fact, FailureKind, JobId, JobPhase, ROOT_SCOPE_ID, RevisionId, SessionId,
};
use symbiote_petri::{
    GuardTag, InputPort, PetriNet, PlaceId, Transition, TransitionId, WorkflowNet,
};
use symbiote_runtime::{
    CancelSignal, Coordinator, DeterministicEnv, DispatchedJob, EventId, InMemoryEventLogStore,
    ManualClock, TickOutcome,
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
        let expected_schema = provider_response_json_schema().to_string();
        for spec in recorded {
            assert_eq!(spec.program.as_str(), "agy");
            assert!(spec.args.iter().any(|arg| arg == "--sandbox"));
            assert_eq!(spec.args.get(5).map(symbiote_adapter_cli::CommandArg::as_str), Some("--json-schema"));
            assert_eq!(spec.args.get(6).map(symbiote_adapter_cli::CommandArg::as_str), Some(expected_schema.as_str()));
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
            assert_eq!(spec.args.first().map(symbiote_adapter_cli::CommandArg::as_str), Some("exec"));
            assert!(spec.args.iter().any(|arg| arg == "--json"));
            assert!(
                spec.args
                    .windows(2)
                    .any(|pair| pair[0] == "--output-schema" && !pair[1].is_empty())
            );
            assert_eq!(spec.args.last().map(symbiote_adapter_cli::CommandArg::as_str), Some("-"));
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

    let dup_version_raw = r#"{"outcome":1,"context_delta":[],"expansion":{"PatternRef":{"id":"review","version":1,"version":null}}}"#;
    let dup_version_receipt =
        format!(r#"{{"status":"SUCCESS","structured_output":{dup_version_raw}}}"#);
    let dup_version_stream = format!(r#"{{"event":"result","result":{dup_version_receipt}}}"#);
    let positional_pattern_ref =
        r#"{"outcome":1,"context_delta":[],"expansion":{"PatternRef":["review",1]}}"#;
    let dup_atomic_inline = r#"{"outcome":1,"context_delta":[],"expansion":{"InlineWorkflow":{"net":{"places":[1,2],"transitions":[{"id":1,"inputs":[{"place":1,"kind":"dependency"}],"outputs":[2],"body":{"Atomic":7,"Atomic":8}}]},"entry":1,"exit":2,"terminals":[]}}}"#;

    let bad_outputs = [
        r#"{"status":"SUCCESS","response":"not-json-at-all"}"#.to_owned(),
        r#"{"status":"SUCCESS","response":"{\"outcome\":0,\"context_delta\":[]}"}"#.to_owned(),
        invalid_inline_receipt,
        dup_version_raw.to_owned(),
        dup_version_receipt,
        dup_version_stream,
        positional_pattern_ref.to_owned(),
        dup_atomic_inline.to_owned(),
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
            let session_id = SessionId::try_from_u64((idx as u64) + 10)?;
            drop(
                coord
                    .start_session(session_id, wf, Context::empty(), GuardTag::const_new::<1>())
                    .ok()?,
            );

            let terminal = drive_until_quiescent(&mut coord, 16)?;
            assert_eq!(terminal, TickOutcome::Idle);
            assert!(!coord.view().is_root_exited());
            assert_eq!(coord.view().pending_expansions().len(), 0);
            assert_eq!(
                coord.view().job(JobId::const_new::<1>()).map(symbiote_kernel::JobRecord::phase),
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
        Ok(ProcessOutput::new(
            ProcessExit::Exited(ExitCode::const_new::<42>()),
            String::new(),
            "cli crashed".to_owned(),
        )),
        Err(ProcessError::SpawnFailed { program: "codex".to_owned(), detail: "ENOENT".to_owned() }),
        Ok(ProcessOutput::new(
            ProcessExit::SUCCESS,
            r#"{"type":"turn.failed","error":{"message":"backend error"}}"#,
            String::new(),
        )),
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
            let session_id = SessionId::try_from_u64((idx as u64) + 20)?;
            drop(
                coord
                    .start_session(session_id, wf, Context::empty(), GuardTag::const_new::<1>())
                    .ok()?,
            );

            let terminal = drive_until_quiescent(&mut coord, 16)?;
            assert_eq!(terminal, TickOutcome::Idle);
            assert_eq!(coord.view().admission_count(), 0);
            assert_eq!(
                coord.view().job(JobId::const_new::<1>()).map(symbiote_kernel::JobRecord::phase),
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
            coord.view().job(JobId::const_new::<1>()).map(symbiote_kernel::JobRecord::phase),
            Some(JobPhase::Submitted)
        );

        // Cancel before the subprocess runs.
        drop(coord.request_cancel(JobId::const_new::<1>()).ok()?);

        // Remaining ticks emit Started -> CancelAcknowledged -> Failed(Cancelled) -> Idle.
        let terminal = drive_until_quiescent(&mut coord, 16)?;
        assert_eq!(terminal, TickOutcome::Idle);
        assert_eq!(
            coord.view().job(JobId::const_new::<1>()).map(symbiote_kernel::JobRecord::phase),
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
        let expected_schema = provider_response_json_schema().to_string();
        let agy_spec = build_command_spec(&CliProviderConfig::agy(), &prompt).expect("agy spec");
        assert_eq!(agy_spec.program.as_str(), "agy");
        assert_eq!(
            &agy_spec.args.as_slice()[..7],
            &[
                "--sandbox",
                "--output-format",
                "json",
                "--mode",
                "plan",
                "--json-schema",
                expected_schema.as_str(),
            ]
        );
        assert_eq!(
            agy_spec.args.last().map(symbiote_adapter_cli::CommandArg::as_str),
            Some("--print=--help should not run")
        );
        assert_eq!(agy_spec.stdin.as_str(), "");

        let agy_write = build_command_spec(
            &CliProviderConfig::agy().with_execution_mode(CliExecutionMode::WorkspaceWrite),
            &prompt,
        )
        .expect("agy write spec");
        assert_eq!(
            &agy_write.args.as_slice()[..7],
            &[
                "--sandbox",
                "--output-format",
                "json",
                "--mode",
                "auto",
                "--json-schema",
                expected_schema.as_str(),
            ]
        );
        assert_eq!(agy_write.stdin.as_str(), "");

        let codex_spec =
            build_command_spec(&CliProviderConfig::codex(), &prompt).expect("codex spec");
        assert_eq!(codex_spec.program.as_str(), "codex");
        assert_eq!(
            &codex_spec.args.as_slice()[..7],
            &["exec", "--json", "--ephemeral", "--sandbox", "read-only", "--color", "never"]
        );
        assert_eq!(codex_spec.args.last().map(symbiote_adapter_cli::CommandArg::as_str), Some("-"));
        assert_eq!(codex_spec.stdin.as_str(), "--help should not run");

        let codex_write = build_command_spec(
            &CliProviderConfig::codex().with_execution_mode(CliExecutionMode::WorkspaceWrite),
            &prompt,
        )
        .expect("codex write spec");
        assert_eq!(
            &codex_write.args.as_slice()[..7],
            &["exec", "--json", "--ephemeral", "--sandbox", "workspace-write", "--color", "never"]
        );
        assert_eq!(
            codex_write.args.last().map(symbiote_adapter_cli::CommandArg::as_str),
            Some("-")
        );
        assert_eq!(codex_write.stdin.as_str(), "--help should not run");
    });
    assert_eq!(checked, Some(()));
}

/// Bound to `spec/features/adapter-cli.feature` (`@ACLI-06`).
#[test]
fn acli_06_agy_argv_prompt_enforces_linux_max_arg_strlen_in_utf8_bytes() {
    // Linux MAX_ARG_STRLEN boundary: 131_063 accepted for agy, 131_064 rejected fail-closed,
    // while 131_072 remains accepted on stdin for codex.
    let agy_max = PromptText::try_new("a".repeat(131_063)).expect("131063-byte prompt");
    let agy_over = PromptText::try_new("a".repeat(131_064)).expect("131064-byte prompt");
    let codex_max = PromptText::try_new("a".repeat(131_072)).expect("131072-byte prompt");
    let agy_max_spec = build_command_spec(&CliProviderConfig::agy(), &agy_max)
        .expect("131063-byte agy prompt must fit Linux MAX_ARG_STRLEN");
    assert_eq!(agy_max_spec.args.last().map(|arg| arg.as_str().len()), Some(131_071));
    assert_eq!(
        build_command_spec(&CliProviderConfig::agy(), &agy_over),
        Err(symbiote_adapter_cli::CliCommandSpecError::ArgvPromptTooLarge {
            provider: CliProviderKind::Agy,
            actual: 131_064,
            max: 131_063,
        })
    );
    let codex_max_spec = build_command_spec(&CliProviderConfig::codex(), &codex_max)
        .expect("131072-byte codex prompt must fit stdin");
    assert_eq!(codex_max_spec.stdin.as_str().len(), 131_072);

    // Pinned multibyte UTF-8 exact boundary with identical char count (65_532 chars):
    // 65_531 * 'é' (2B) + 'a' (1B) = 131_063 bytes accepted,
    // 65_532 * 'é' (2B) = 131_064 bytes rejected.
    let mut utf8_exact_raw = "é".repeat(65_531);
    utf8_exact_raw.push('a');
    assert_eq!((utf8_exact_raw.chars().count(), utf8_exact_raw.len()), (65_532, 131_063));
    let utf8_exact = PromptText::try_new(utf8_exact_raw).expect("utf8 131063-byte prompt");
    let utf8_exact_spec = build_command_spec(&CliProviderConfig::agy(), &utf8_exact)
        .expect("utf8 131063-byte agy prompt must fit");
    assert_eq!(utf8_exact_spec.args.last().map(|arg| arg.as_str().len()), Some(131_071));

    let utf8_over_raw = "é".repeat(65_532);
    assert_eq!((utf8_over_raw.chars().count(), utf8_over_raw.len()), (65_532, 131_064));
    let utf8_over = PromptText::try_new(utf8_over_raw).expect("utf8 131064-byte prompt");
    assert_eq!(
        build_command_spec(&CliProviderConfig::agy(), &utf8_over),
        Err(symbiote_adapter_cli::CliCommandSpecError::ArgvPromptTooLarge {
            provider: CliProviderKind::Agy,
            actual: 131_064,
            max: 131_063,
        })
    );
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
    assert_eq!(
        schema.pointer("/properties/outcome/minimum").and_then(serde_json::Value::as_u64),
        Some(1)
    );
    assert_eq!(
        schema.pointer("/properties/outcome/maximum").and_then(serde_json::Value::as_u64),
        Some(1024)
    );
    assert_eq!(
        schema.pointer("/properties/context_delta/maxItems").and_then(serde_json::Value::as_u64),
        Some(256)
    );
    assert_eq!(
        schema
            .pointer("/$defs/ExpansionDto/oneOf/0/properties/PatternRef/properties/id/minLength")
            .and_then(serde_json::Value::as_u64),
        Some(1)
    );
    assert_eq!(
        schema
            .pointer("/$defs/ExpansionDto/oneOf/0/properties/PatternRef/properties/version/minimum")
            .and_then(serde_json::Value::as_u64),
        Some(1)
    );
    assert_eq!(
        schema
            .pointer("/$defs/ExpansionDto/oneOf/1/properties/InlineWorkflow/$ref")
            .and_then(serde_json::Value::as_str),
        Some("#/$defs/WorkflowNet")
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
                deadline_epoch_ms: None,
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
                Ok(ProcessOutput::new(
                    ProcessExit::SUCCESS,
                    "symbiote-roundtrip".to_owned(),
                    String::new()
                )
                .with_stdin_delivery(StdinDeliveryState::Delivered))
            );

            let fail = runner.run(&CommandSpec {
                program: sh,
                args: fail_args,
                stdin: CommandStdin::empty(),
                working_dir: None,
            });
            assert_eq!(
                fail,
                Ok(ProcessOutput::new(
                    ProcessExit::Exited(ExitCode::const_new::<5>()),
                    String::new(),
                    "err".to_owned()
                ))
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

fn drive_concurrent_until_terminal<W: symbiote_runtime::WorkerPort<String>>(
    coord: &mut Coordinator<
        String,
        InMemoryEventLogStore,
        InMemoryPatternCatalog<CapabilityId, GuardTag>,
        W,
        DeterministicEnv,
        CausalFifoRanker,
    >,
    timeout: Duration,
) -> Option<TickOutcome> {
    let deadline = Instant::now() + timeout;
    loop {
        let outcome = coord.tick().ok()?;
        match outcome {
            TickOutcome::Progressed(_) | TickOutcome::ReportRefused { .. } => {}
            TickOutcome::Blocked { .. } => {
                if Instant::now() >= deadline {
                    return None;
                }
                thread::sleep(Duration::from_millis(5));
            }
            terminal => return Some(terminal),
        }
    }
}

fn drive_until_blocked<W: symbiote_runtime::WorkerPort<String>>(
    coord: &mut Coordinator<
        String,
        InMemoryEventLogStore,
        InMemoryPatternCatalog<CapabilityId, GuardTag>,
        W,
        DeterministicEnv,
        CausalFifoRanker,
    >,
    max_ticks: usize,
) -> Option<TickOutcome> {
    for _ in 0..max_ticks {
        let outcome = coord.tick().ok()?;
        match outcome {
            TickOutcome::Progressed(_) | TickOutcome::ReportRefused { .. } => {}
            non_progress => return Some(non_progress),
        }
    }
    None
}

#[derive(Clone)]
struct BarrierParallelRunner {
    barrier: Arc<Barrier>,
    reached_barrier: Arc<AtomicUsize>,
    gate_rx: Arc<Mutex<Option<std::sync::mpsc::Receiver<()>>>>,
}

impl ProcessRunner for BarrierParallelRunner {
    fn run(&mut self, spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
        let _ = self.barrier.wait();
        let _ = self.reached_barrier.fetch_add(1, Ordering::AcqRel);
        if let Ok(guard) = self.gate_rx.lock()
            && let Some(rx) = guard.as_ref()
        {
            let _ = rx.recv();
        }
        let delta = if spec.stdin.contains("CapabilityId: 2") { "branch-a" } else { "branch-b" };
        Ok(ProcessOutput::new(
            ProcessExit::SUCCESS,
            format!(
                "{{\"type\":\"item.completed\",\"item\":{{\"type\":\"agent_message\",\"text\":\"{{\\\"outcome\\\":1,\\\"context_delta\\\":[\\\"{delta}\\\"]}}\"}}}}"
            ),
            String::new(),
        ))
    }
}

/// Bound to `spec/features/adapter-cli.feature` (`@ACLI-09`).
#[test]
fn acli_09_concurrent_cli_worker_executes_parallel_jobs_without_blocking_poll() {
    let checked = fan_out_join(
        CapabilityId::const_new::<1>(),
        vec![CapabilityId::const_new::<2>(), CapabilityId::const_new::<3>()],
        CapabilityId::const_new::<4>(),
    )
    .ok()
    .and_then(|workflow| {
        let mut router = CapabilityTaskRouter::new();
        router
            .insert(
                TaskRouteKey::root(TransitionId::const_new::<1>(), CapabilityId::const_new::<1>()),
                TaskRoute::Synthetic(SyntheticOutcome::empty(GuardTag::const_new::<1>())),
            )
            .ok()?;
        router
            .insert(
                TaskRouteKey::root(TransitionId::const_new::<4>(), CapabilityId::const_new::<4>()),
                TaskRoute::Synthetic(SyntheticOutcome::empty(GuardTag::const_new::<1>())),
            )
            .ok()?;

        let barrier = Arc::new(Barrier::new(2));
        let reached_barrier = Arc::new(AtomicUsize::new(0));
        let (gate_tx, gate_rx) = std::sync::mpsc::channel::<()>();
        let runner = BarrierParallelRunner {
            barrier,
            reached_barrier: Arc::clone(&reached_barrier),
            gate_rx: Arc::new(Mutex::new(Some(gate_rx))),
        };

        let worker =
            ConcurrentCliWorkerPort::from_runner(CliProviderConfig::codex(), runner, Vec::new())
                .with_task_router(router);
        let mut coord = Coordinator::new(
            InMemoryEventLogStore::new(),
            InMemoryPatternCatalog::new(),
            worker,
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
            ContextStore::new(),
        );
        drop(
            coord
                .start_session(
                    SessionId::const_new::<90>(),
                    workflow,
                    Context::empty(),
                    GuardTag::const_new::<1>(),
                )
                .ok()?,
        );

        let blocked = drive_until_blocked(&mut coord, 32)?;
        assert!(matches!(
            blocked,
            TickOutcome::Blocked(counts)
                if counts.admitted().as_usize() == 2 && counts.queued().as_usize() == 0
        ));
        assert_eq!(coord.worker().in_flight_count(), 2);
        assert_eq!(
            coord.view().job(JobId::const_new::<2>()).map(symbiote_kernel::JobRecord::phase),
            Some(JobPhase::Running)
        );
        assert_eq!(
            coord.view().job(JobId::const_new::<3>()).map(symbiote_kernel::JobRecord::phase),
            Some(JobPhase::Running)
        );

        // Wait briefly for both worker threads to pass the two-party barrier concurrently.
        let wait_deadline = Instant::now() + Duration::from_secs(5);
        while reached_barrier.load(Ordering::Acquire) < 2 && Instant::now() < wait_deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(reached_barrier.load(Ordering::Acquire), 2);

        // Release both threads and drive the Session to Completed.
        drop(gate_tx);
        let terminal = drive_concurrent_until_terminal(&mut coord, Duration::from_secs(5))?;
        let TickOutcome::Completed(exit_tokens) = terminal else {
            return None;
        };
        assert_eq!(exit_tokens.len(), 1);
        let final_ctx = coord.contexts().get(*exit_tokens[0].data())?;
        assert!(final_ctx.items().iter().any(|entry| entry == "branch-a"));
        assert!(final_ctx.items().iter().any(|entry| entry == "branch-b"));
        Some(())
    });
    assert_eq!(checked, Some(()));
}

/// Bound to `spec/features/adapter-cli.feature` (`@ACLI-10`).
#[test]
fn acli_10_concurrent_cli_worker_cancels_active_child_while_sibling_succeeds() {
    struct ShellCancelTestSpawner {
        runner: StdProcessRunner,
        /// The sibling ends once this file exists.
        release: PathBuf,
    }

    impl ProcessSpawner for ShellCancelTestSpawner {
        type Handle = StdSpawnedProcess;

        fn spawn(&mut self, spec: &CommandSpec) -> Result<Self::Handle, ProcessError> {
            let script = if spec.stdin.contains("CapabilityId: 2") {
                "exec sleep 30"
            } else {
                "until [ -e \"$0\" ]; do sleep 0.01; done; printf '%s' '{\"type\":\"item.completed\",\"item\":{\"type\":\"agent_message\",\"text\":\"{\\\"outcome\\\":1,\\\"context_delta\\\":[\\\"sibling-ok\\\"]}\"}}'"
            };
            let program = ProgramName::from_str("/bin/sh")
                .map_err(|err| ProcessError::IoFailed(err.to_string()))?;
            let release = self.release.display().to_string();
            let args = CommandArgs::try_new(vec!["-c".to_owned(), script.to_owned(), release])
                .map_err(|err| ProcessError::IoFailed(err.to_string()))?;
            self.runner.spawn(&CommandSpec {
                program,
                args,
                stdin: CommandStdin::empty(),
                working_dir: None,
            })
        }
    }

    let release = std::env::temp_dir().join(format!("symbiote-acli-10-{}", std::process::id()));
    drop(std::fs::remove_file(&release));
    let checked = fan_out_join(
        CapabilityId::const_new::<1>(),
        vec![CapabilityId::const_new::<2>(), CapabilityId::const_new::<3>()],
        CapabilityId::const_new::<4>(),
    )
    .ok()
    .and_then(|workflow| {
        let mut router = CapabilityTaskRouter::new();
        router
            .insert(
                TaskRouteKey::root(TransitionId::const_new::<1>(), CapabilityId::const_new::<1>()),
                TaskRoute::Synthetic(SyntheticOutcome::empty(GuardTag::const_new::<1>())),
            )
            .ok()?;

        let worker = ConcurrentCliWorkerPort::new(
            CliProviderConfig::codex(),
            ShellCancelTestSpawner { runner: StdProcessRunner::new(), release: release.clone() },
            Vec::new(),
        )
        .with_task_router(router);

        let mut coord = Coordinator::new(
            InMemoryEventLogStore::new(),
            InMemoryPatternCatalog::new(),
            worker,
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
            ContextStore::new(),
        );
        drop(
            coord
                .start_session(
                    SessionId::const_new::<100>(),
                    workflow,
                    Context::empty(),
                    GuardTag::const_new::<1>(),
                )
                .ok()?,
        );

        let started = Instant::now();
        let blocked = drive_until_blocked(&mut coord, 32)?;
        assert!(matches!(
            blocked,
            TickOutcome::Blocked(counts)
                if counts.admitted().as_usize() == 2 && counts.queued().as_usize() == 0
        ));
        assert_eq!(
            coord.view().job(JobId::const_new::<2>()).map(symbiote_kernel::JobRecord::phase),
            Some(JobPhase::Running)
        );
        assert_eq!(
            coord.view().job(JobId::const_new::<3>()).map(symbiote_kernel::JobRecord::phase),
            Some(JobPhase::Running)
        );

        // Cancel the `sleep 30` child process while the sibling is still running.
        drop(coord.request_cancel(JobId::const_new::<2>()).ok()?);
        std::fs::write(&release, "").ok()?;

        // Less than the `sleep 30`, so the cancel must have ended it.
        let limit = Duration::from_secs(25);
        let terminal = drive_concurrent_until_terminal(&mut coord, limit)?;
        assert!(started.elapsed() < limit);
        drop(std::fs::remove_file(&release));
        assert_eq!(terminal, TickOutcome::Idle);
        assert_eq!(
            coord.view().job(JobId::const_new::<2>()).map(symbiote_kernel::JobRecord::phase),
            Some(JobPhase::Cancelled)
        );
        assert_eq!(
            coord.view().job(JobId::const_new::<3>()).map(symbiote_kernel::JobRecord::phase),
            Some(JobPhase::Succeeded)
        );
        assert_eq!(coord.view().admission_count(), 0);
        Some(())
    });
    assert_eq!(checked, Some(()));
}

#[derive(Clone)]
struct RecordingConcurrentRunner {
    recorded: Arc<Mutex<Vec<CommandSpec>>>,
}

impl ProcessRunner for RecordingConcurrentRunner {
    fn run(&mut self, spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
        if let Ok(mut guard) = self.recorded.lock() {
            guard.push(spec.clone());
        }
        let tag = if spec.stdin.contains("Task A instructions") { "done-a" } else { "done-b" };
        Ok(ProcessOutput::new(
            ProcessExit::SUCCESS,
            format!(
                "{{\"type\":\"item.completed\",\"item\":{{\"type\":\"agent_message\",\"text\":\"{{\\\"outcome\\\":1,\\\"context_delta\\\":[\\\"{tag}\\\"]}}\"}}}}"
            ),
            String::new(),
        ))
    }
}

/// Bound to `spec/features/adapter-cli.feature` (`@ACLI-11`).
#[test]
fn acli_11_concurrent_cli_worker_routes_task_instructions_working_dirs_and_synthetics() {
    let setup = fan_out_join(
        CapabilityId::const_new::<1>(),
        vec![CapabilityId::const_new::<10>(), CapabilityId::const_new::<20>()],
        CapabilityId::const_new::<2>(),
    )
    .ok()
    .zip(PromptText::from_str("Task A instructions").ok())
    .zip(PromptText::from_str("Task B instructions").ok())
    .zip(WorkingDir::from_str("/workspace/wt-a").ok())
    .zip(WorkingDir::from_str("/workspace/wt-b").ok())
    .zip(Context::try_new(vec!["joined".to_owned()]).ok());

    let checked =
        setup.and_then(|(((((workflow, instr_a), instr_b), dir_a), dir_b), join_delta)| {
            let mut router = CapabilityTaskRouter::new();
            let t1 = TransitionId::const_new::<1>();
            let t2 = TransitionId::const_new::<2>();
            let t3 = TransitionId::const_new::<3>();
            let t4 = TransitionId::const_new::<4>();
            let entries = [
                (
                    TaskRouteKey::root(t1, CapabilityId::const_new::<1>()),
                    TaskRoute::Synthetic(SyntheticOutcome::empty(GuardTag::const_new::<1>())),
                ),
                (
                    TaskRouteKey::root(t4, CapabilityId::const_new::<2>()),
                    TaskRoute::Synthetic(SyntheticOutcome::new(
                        GuardTag::const_new::<1>(),
                        join_delta,
                    )),
                ),
                (
                    TaskRouteKey::root(t2, CapabilityId::const_new::<10>()),
                    TaskRoute::Cli(
                        CliTaskRoute::with_instructions(instr_a)
                            .with_working_dir_override(dir_a.clone()),
                    ),
                ),
                (
                    TaskRouteKey::root(t3, CapabilityId::const_new::<20>()),
                    TaskRoute::Cli(
                        CliTaskRoute::with_instructions(instr_b)
                            .with_working_dir_override(dir_b.clone()),
                    ),
                ),
            ];
            for (key, route) in entries {
                router.insert(key, route).ok()?;
            }

            let recorded = Arc::new(Mutex::new(Vec::new()));
            let worker = ConcurrentCliWorkerPort::from_runner(
                CliProviderConfig::codex(),
                RecordingConcurrentRunner { recorded: Arc::clone(&recorded) },
                Vec::new(),
            )
            .with_task_router(router);

            let mut coord = Coordinator::new(
                InMemoryEventLogStore::new(),
                InMemoryPatternCatalog::new(),
                worker,
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                ContextStore::new(),
            );
            drop(
                coord
                    .start_session(
                        SessionId::const_new::<110>(),
                        workflow,
                        Context::empty(),
                        GuardTag::const_new::<1>(),
                    )
                    .ok()?,
            );

            let terminal = drive_concurrent_until_terminal(&mut coord, Duration::from_secs(5))?;
            let TickOutcome::Completed(exit_tokens) = terminal else {
                return None;
            };
            assert_eq!(exit_tokens.len(), 1);
            let final_ctx = coord.contexts().get(*exit_tokens[0].data())?;
            assert!(final_ctx.items().iter().any(|entry| entry == "done-a"));
            assert!(final_ctx.items().iter().any(|entry| entry == "done-b"));
            assert!(final_ctx.items().iter().any(|entry| entry == "joined"));

            let specs = recorded.lock().ok()?;
            // Only the two routed CLI tasks invoked subprocesses; fork and join were synthetic.
            assert_eq!(specs.len(), 2);
            assert!(
                specs.iter().any(|s| s.working_dir == Some(dir_a.clone())
                    && s.stdin.contains("Task A instructions"))
            );
            assert!(
                specs.iter().any(|s| s.working_dir == Some(dir_b.clone())
                    && s.stdin.contains("Task B instructions"))
            );
            Some(())
        });
    assert_eq!(checked, Some(()));
}

struct FailingKillHandle {
    remaining_kill_failures: usize,
}

impl SpawnedProcess for FailingKillHandle {
    fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
        Ok(None)
    }

    fn kill(&mut self) -> Result<(), ProcessError> {
        if self.remaining_kill_failures > 0 {
            self.remaining_kill_failures -= 1;
            return Err(ProcessError::IoFailed("EPERM".to_owned()));
        }
        Ok(())
    }
}

struct FailingKillSpawner;

impl ProcessSpawner for FailingKillSpawner {
    type Handle = FailingKillHandle;

    fn spawn(&mut self, _spec: &CommandSpec) -> Result<Self::Handle, ProcessError> {
        Ok(FailingKillHandle { remaining_kill_failures: 2 })
    }
}

/// Regression test (`audit_cancellation`): failed `SpawnedProcess::kill` keeps
/// the job tracked and scheduler `admission_count` at 1, and retries purely via
/// `Coordinator::tick()` until termination succeeds.
#[test]
fn failed_kill_keeps_scheduler_admission_count_occupied_until_termination() {
    let checked = sequence(vec![CapabilityId::const_new::<1>()]).ok().and_then(|workflow| {
        let worker =
            ConcurrentCliWorkerPort::new(CliProviderConfig::agy(), FailingKillSpawner, Vec::new());
        let mut coord = Coordinator::new(
            InMemoryEventLogStore::new(),
            InMemoryPatternCatalog::new(),
            worker,
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            ContextStore::new(),
        );
        drop(
            coord
                .start_session(
                    SessionId::const_new::<111>(),
                    workflow,
                    Context::empty(),
                    GuardTag::const_new::<1>(),
                )
                .ok()?,
        );

        let blocked = drive_until_blocked(&mut coord, 32)?;
        assert!(matches!(
            blocked,
            TickOutcome::Blocked(counts)
                if counts.admitted().as_usize() == 1 && counts.queued().as_usize() == 0
        ));
        let job_id = JobId::const_new::<1>();
        assert_eq!(coord.view().admission_count(), 1);
        assert_eq!(
            coord.view().job(job_id).map(symbiote_kernel::JobRecord::phase),
            Some(JobPhase::Running)
        );

        // First cancel and first retry tick fail kill(): capacity stays occupied and Job stays Running.
        drop(coord.request_cancel(job_id).ok()?);
        let still_blocked = coord.tick().ok()?;
        assert!(matches!(
            still_blocked,
            TickOutcome::Blocked(counts) if counts.admitted().as_usize() == 1
        ));
        assert_eq!(coord.view().admission_count(), 1);
        assert_eq!(
            coord.view().job(job_id).map(symbiote_kernel::JobRecord::phase),
            Some(JobPhase::Running)
        );
        assert_eq!(coord.worker().in_flight_count(), 1);

        // Subsequent Coordinator::tick() calls retry kill() automatically until termination succeeds.
        let terminal = drive_concurrent_until_terminal(&mut coord, Duration::from_secs(5))?;
        assert_eq!(terminal, TickOutcome::Idle);
        assert_eq!(coord.view().admission_count(), 0);
        assert_eq!(
            coord.view().job(job_id).map(symbiote_kernel::JobRecord::phase),
            Some(JobPhase::Cancelled)
        );
        Some(())
    });
    assert_eq!(checked, Some(()));
}

#[derive(Clone)]
struct SpliceRoutingRunner {
    comp_val: serde_json::Value,
    flat_val: serde_json::Value,
    recorded: Arc<Mutex<Vec<CommandSpec>>>,
}

impl ProcessRunner for SpliceRoutingRunner {
    fn run(&mut self, spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
        if let Ok(mut guard) = self.recorded.lock() {
            guard.push(spec.clone());
        }
        let payload = if spec.stdin.contains("Root task A only") {
            serde_json::json!({
                "outcome": 1,
                "context_delta": ["root-a"],
                "expansion": { "InlineWorkflow": self.comp_val }
            })
        } else if spec.stdin.contains("Root task B only") {
            serde_json::json!({
                "outcome": 1,
                "context_delta": ["root-b"],
                "expansion": { "InlineWorkflow": self.flat_val }
            })
        } else {
            serde_json::json!({ "outcome": 1, "context_delta": ["spliced-cli-ok"] })
        };
        let stream = serde_json::json!({
            "type": "item.completed",
            "item": { "type": "agent_message", "text": payload.to_string() }
        });
        Ok(ProcessOutput::new(ProcessExit::SUCCESS, stream.to_string(), String::new()))
    }
}

struct Acli12Fixture {
    root_wf: WorkflowNet<CapabilityId, GuardTag>,
    router: CapabilityTaskRouter,
    comp_val: serde_json::Value,
    flat_val: serde_json::Value,
    dir_a: WorkingDir,
    dir_b: WorkingDir,
}

fn build_acli_12_fixture() -> Option<Acli12Fixture> {
    let cap_fork = CapabilityId::const_new::<1>();
    let cap_task_a = CapabilityId::const_new::<10>();
    let cap_task_b = CapabilityId::const_new::<20>();
    let cap_join = CapabilityId::const_new::<2>();
    let root_wf = fan_out_join(cap_fork, vec![cap_task_a, cap_task_b], cap_join).ok()?;
    let instr_a = PromptText::from_str("Root task A only").ok()?;
    let instr_b = PromptText::from_str("Root task B only").ok()?;
    let dir_a = WorkingDir::from_str("/workspace/root-wt-a").ok()?;
    let dir_b = WorkingDir::from_str("/workspace/root-wt-b").ok()?;

    let inner_child = sequence(vec![cap_fork, cap_task_b]).ok()?;
    let p1 = PlaceId::const_new::<1>();
    let p2 = PlaceId::const_new::<2>();
    let t_comp = Transition::try_composite(
        TransitionId::const_new::<1>(),
        vec![InputPort::dependency(p1, None)],
        vec![p2],
        inner_child,
    )
    .ok()?;
    let composite_splice =
        WorkflowNet::try_new(PetriNet::try_new(vec![p1, p2], vec![t_comp]).ok()?, p1, p2, vec![])
            .ok()?;
    let flat_splice = sequence(vec![cap_fork, cap_task_a]).ok()?;

    let mut router = CapabilityTaskRouter::new();
    let entries = [
        (
            TaskRouteKey::root(TransitionId::const_new::<1>(), cap_fork),
            TaskRoute::Synthetic(SyntheticOutcome::empty(GuardTag::const_new::<1>())),
        ),
        (
            TaskRouteKey::root(TransitionId::const_new::<4>(), cap_join),
            TaskRoute::Synthetic(SyntheticOutcome::empty(GuardTag::const_new::<1>())),
        ),
        (
            TaskRouteKey::root(TransitionId::const_new::<2>(), cap_task_a),
            TaskRoute::Cli(
                CliTaskRoute::with_instructions(instr_a).with_working_dir_override(dir_a.clone()),
            ),
        ),
        (
            TaskRouteKey::root(TransitionId::const_new::<3>(), cap_task_b),
            TaskRoute::Cli(
                CliTaskRoute::with_instructions(instr_b).with_working_dir_override(dir_b.clone()),
            ),
        ),
    ];
    for (key, route) in entries {
        router.insert(key, route).ok()?;
    }
    Some(Acli12Fixture {
        root_wf,
        router,
        comp_val: serde_json::to_value(&composite_splice).ok()?,
        flat_val: serde_json::to_value(&flat_splice).ok()?,
        dir_a,
        dir_b,
    })
}

/// Bound to `spec/features/adapter-cli.feature` (`@ACLI-12`).
#[test]
fn acli_12_scoped_router_isolates_child_scope_and_spliced_transitions() {
    let checked = build_acli_12_fixture().and_then(|fixture| {
        let Acli12Fixture { root_wf, router, comp_val, flat_val, dir_a, dir_b } = fixture;
        let recorded_concurrent = Arc::new(Mutex::new(Vec::new()));
        let concurrent_worker = ConcurrentCliWorkerPort::from_runner(
            CliProviderConfig::codex(),
            SpliceRoutingRunner {
                comp_val: comp_val.clone(),
                flat_val: flat_val.clone(),
                recorded: Arc::clone(&recorded_concurrent),
            },
            Vec::new(),
        )
        .with_task_router(router.clone());
        let mut conc_coord = Coordinator::new(
            InMemoryEventLogStore::new(),
            InMemoryPatternCatalog::new(),
            concurrent_worker,
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<4>(), CausalFifoRanker),
            ContextStore::new(),
        );
        drop(
            conc_coord
                .start_session(
                    SessionId::const_new::<120>(),
                    root_wf.clone(),
                    Context::empty(),
                    GuardTag::const_new::<1>(),
                )
                .ok()?,
        );
        assert!(matches!(
            drive_concurrent_until_terminal(&mut conc_coord, Duration::from_secs(5))?,
            TickOutcome::Completed(_)
        ));

        let recorded_sync = Arc::new(Mutex::new(Vec::new()));
        let sync_worker = CliWorkerPort::new(
            CliProviderConfig::codex(),
            SpliceRoutingRunner { comp_val, flat_val, recorded: Arc::clone(&recorded_sync) },
            Vec::new(),
        )
        .with_task_router(router);
        let mut sync_coord = Coordinator::new(
            InMemoryEventLogStore::new(),
            InMemoryPatternCatalog::new(),
            sync_worker,
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<4>(), CausalFifoRanker),
            ContextStore::new(),
        );
        drop(
            sync_coord
                .start_session(
                    SessionId::const_new::<121>(),
                    root_wf,
                    Context::empty(),
                    GuardTag::const_new::<1>(),
                )
                .ok()?,
        );
        assert!(matches!(
            drive_concurrent_until_terminal(&mut sync_coord, Duration::from_secs(5))?,
            TickOutcome::Completed(_)
        ));

        for specs_arc in [recorded_concurrent, recorded_sync] {
            let specs = specs_arc.lock().ok()?;
            assert_eq!(specs.len(), 6);
            let left_routed = specs
                .iter()
                .filter(|s| {
                    s.working_dir == Some(dir_a.clone()) && s.stdin.contains("Root task A only")
                })
                .count();
            let right_routed = specs
                .iter()
                .filter(|s| {
                    s.working_dir == Some(dir_b.clone()) && s.stdin.contains("Root task B only")
                })
                .count();
            let unrouted_spliced = specs
                .iter()
                .filter(|s| {
                    s.working_dir.is_none()
                        && !s.stdin.contains("Root task A only")
                        && !s.stdin.contains("Root task B only")
                })
                .count();
            assert_eq!(left_routed, 1);
            assert_eq!(right_routed, 1);
            assert_eq!(unrouted_spliced, 4);
        }
        Some(())
    });
    assert_eq!(checked, Some(()));
}

fn build_failure_diagnostic_runner() -> FakeProcessRunner {
    let mut runner = FakeProcessRunner::new();
    runner.push_output(ProcessOutput::new(
        ProcessExit::Exited(ExitCode::const_new::<2>()),
        String::new(),
        "bad flag\nsee --help".to_owned(),
    ));
    runner.push_error(ProcessError::SpawnFailed {
        program: "agy".to_owned(),
        detail: "not found".to_owned(),
    });
    runner.push_stdout(r#"{"status":"ERROR","error":"quota exceeded"}"#);
    runner.push_stdout("   ");
    runner.push_stdout("{invalid-json");
    runner.push_stdout(r#"{"status":"SUCCESS","response":"   "}"#);
    runner.push_stdout(r#"{"status":"SUCCESS","response":"plain prose instead of json"}"#);
    runner
}

/// Bound to `spec/features/adapter-cli.feature` (`@ACLI-13`).
#[test]
fn acli_13_cli_workers_record_structured_failure_diagnostics() {
    use symbiote_runtime::{WorkerPort as _, WorkerReport};

    let runner = build_failure_diagnostic_runner();
    let mut sync_port = CliWorkerPort::new(CliProviderConfig::agy(), runner.clone(), Vec::new());
    let mut conc_port =
        ConcurrentCliWorkerPort::from_runner(CliProviderConfig::agy(), runner, Vec::new());

    let cases = [
        (JobId::const_new::<1>(), CliFailureClass::ProcessExit, FailureKind::CapabilityError),
        (JobId::const_new::<2>(), CliFailureClass::SpawnFailed, FailureKind::CapabilityError),
        (JobId::const_new::<3>(), CliFailureClass::ProviderError, FailureKind::CapabilityError),
        (JobId::const_new::<4>(), CliFailureClass::EmptyOutput, FailureKind::ValidationRejected),
        (
            JobId::const_new::<5>(),
            CliFailureClass::MalformedOutput,
            FailureKind::ValidationRejected,
        ),
        (
            JobId::const_new::<6>(),
            CliFailureClass::MissingAssistantText,
            FailureKind::ValidationRejected,
        ),
        (
            JobId::const_new::<7>(),
            CliFailureClass::ValidationRejected,
            FailureKind::ValidationRejected,
        ),
    ];

    for (job_id, expected_class, expected_reason) in cases {
        let job = DispatchedJob {
            job_id,
            scope: ROOT_SCOPE_ID,
            transition: TransitionId::const_new::<1>(),
            input: EffectiveInput::new(CapabilityId::const_new::<1>(), Context::empty()),
            deadline_epoch_ms: None,
        };
        assert_eq!(sync_port.dispatch(job.clone()), Ok(()));
        drop(sync_port.poll_report());
        assert_eq!(
            sync_port.poll_report(),
            Some(WorkerReport::Failed { job: job_id, reason: expected_reason })
        );

        assert_eq!(conc_port.dispatch(job), Ok(()));
        drop(conc_port.poll_report());
        let deadline = Instant::now() + Duration::from_secs(5);
        let conc_rep = loop {
            if let Some(rep) = conc_port.poll_report() {
                break rep;
            }
            assert!(Instant::now() < deadline, "timed out waiting for concurrent failure report");
            thread::sleep(Duration::from_millis(2));
        };
        assert_eq!(conc_rep, WorkerReport::Failed { job: job_id, reason: expected_reason });

        for diag in [sync_port.failure_diagnostic(job_id), conc_port.failure_diagnostic(job_id)] {
            assert_eq!(diag.map(CliFailureDiagnostic::class), Some(expected_class));
            assert_eq!(diag.map(CliFailureDiagnostic::reason), Some(expected_reason));
            assert!(diag.is_some_and(|d| !d.summary().is_empty() && !d.summary().contains('\n')));
        }
    }

    let j1 = sync_port.failure_diagnostic(JobId::const_new::<1>());
    assert_eq!(
        j1.and_then(CliFailureDiagnostic::exit),
        Some(ProcessExit::Exited(ExitCode::const_new::<2>()))
    );
    assert!(
        j1.is_some_and(|d| { d.summary() == "exit code 2" && !d.summary().contains("bad flag") })
    );
    let j3 = sync_port.failure_diagnostic(JobId::const_new::<3>());
    assert!(j3.is_some_and(|d| {
        d.summary() == CliFailureClass::ProviderError.default_summary()
            && !d.summary().contains("quota exceeded")
    }));
    assert!(sync_port.failure_diagnostic(JobId::const_new::<7>()).is_some_and(|d| {
        d.summary().contains("invalid provider response json")
            && d.summary().contains("json syntax error at line 1 column 1")
            && !d.summary().contains("plain prose instead of json")
    }));

    let cancel_job = DispatchedJob {
        job_id: JobId::const_new::<8>(),
        scope: ROOT_SCOPE_ID,
        transition: TransitionId::const_new::<1>(),
        input: EffectiveInput::new(CapabilityId::const_new::<1>(), Context::empty()),
        deadline_epoch_ms: None,
    };
    assert_eq!(sync_port.dispatch(cancel_job), Ok(()));
    let Ok(cancel_event) = EventId::try_new(1, 8) else {
        return;
    };
    sync_port.send_cancel(JobId::const_new::<8>(), CancelSignal::Requested(cancel_event));
    for _ in 0..3 {
        drop(sync_port.poll_report());
    }
    assert_eq!(
        sync_port.failure_diagnostic(JobId::const_new::<8>()).map(CliFailureDiagnostic::class),
        Some(CliFailureClass::Cancelled)
    );
}

/// Regression test (`T-BUG-COORD-CMD-ORDER-AND-CANCEL`): crashing after persisting
/// `Fact::CancelRequested` but before `WorkerPort::send_cancel` notifies a retained
/// `CliWorkerPort` must still cancel queued work on `Coordinator::recover` with zero
/// runner calls across both cut points and repeated restarts.
#[test]
fn recover_redelivers_outstanding_cancel_to_retained_cli_worker_with_zero_runner_calls() {
    let checked = (|| -> Option<()> {
        let workflow = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let session = SessionId::const_new::<42>();
        let job_id = JobId::const_new::<1>();
        let tag = GuardTag::const_new::<1>();
        let goal = Context::try_new(vec!["goal".to_owned()]).ok()?;
        let receipt = r#"{"status":"SUCCESS","structured_output":{"outcome":1,"context_delta":["ran"],"expansion":null}}"#;

        let make_ready = || -> Option<CliCoordinator> {
            let mut runner = FakeProcessRunner::new();
            runner.push_stdout(receipt);
            let mut coord = Coordinator::new(
                InMemoryEventLogStore::new(),
                InMemoryPatternCatalog::new(),
                CliWorkerPort::new(CliProviderConfig::agy(), runner, Vec::new()),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                ContextStore::new(),
            );
            drop(coord.start_session(session, workflow.clone(), goal.clone(), tag).ok()?);
            for _ in 0..3 {
                assert_eq!(
                    coord.tick().map(|o| o.kind()),
                    Ok(symbiote_runtime::TickKind::Progressed)
                );
            }
            assert_eq!(
                coord.view().job(job_id).map(symbiote_kernel::JobRecord::phase),
                Some(JobPhase::Running)
            );
            assert_eq!(coord.worker().pending_count(), 1);
            assert_eq!(coord.worker().runner().recorded().len(), 0);
            Some(coord)
        };

        let mut before = make_ready()?;
        let mut after = make_ready()?;
        drop(after.request_cancel(job_id).ok()?);

        let dummy_port =
            CliWorkerPort::new(CliProviderConfig::agy(), FakeProcessRunner::new(), Vec::new());
        let undelivered_worker = core::mem::replace(before.worker_mut(), dummy_port);
        let dummy_port2 =
            CliWorkerPort::new(CliProviderConfig::agy(), FakeProcessRunner::new(), Vec::new());
        let delivered_worker = core::mem::replace(after.worker_mut(), dummy_port2);

        // Both cut points (undelivered and already-delivered) cancel with zero runner calls.
        for retained in [undelivered_worker, delivered_worker] {
            let mut recovered = Coordinator::recover(
                after.store().clone(),
                InMemoryPatternCatalog::new(),
                retained,
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                after.contexts().clone(),
            )
            .ok()?;
            assert_eq!(
                recovered.tick().map(|o| o.kind()),
                Ok(symbiote_runtime::TickKind::Progressed)
            );
            assert_eq!(
                recovered.tick().map(|o| o.kind()),
                Ok(symbiote_runtime::TickKind::Progressed)
            );
            assert_eq!(
                recovered.view().job(job_id).map(symbiote_kernel::JobRecord::phase),
                Some(JobPhase::Cancelled)
            );
            assert_eq!(recovered.worker().runner().recorded().len(), 0);
        }
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

/// Regression test (`T-BUG-COORD-CMD-ORDER-AND-CANCEL`): recovering Session B with
/// Session A's retained `CliWorkerPort` carrying an unacknowledged `JobId(1)` result
/// must fail closed with `WorkerSessionMismatch` for both distinct and equal `SessionId`s
/// without consuming or acknowledging Session A's report.
#[test]
fn recover_rejects_retained_cli_worker_from_another_session_without_consuming_report() {
    use symbiote_runtime::WorkerPort;

    let checked = (|| -> Option<()> {
        let workflow = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let job_id = JobId::const_new::<1>();
        let tag = GuardTag::const_new::<1>();

        let make_ready_with_result = |session: SessionId,
                                      goal: &str,
                                      delta: &str|
         -> Option<CliCoordinator> {
            let receipt = format!(
                r#"{{"status":"SUCCESS","structured_output":{{"outcome":1,"context_delta":["{delta}"],"expansion":null}}}}"#
            );
            let mut runner = FakeProcessRunner::new();
            runner.push_stdout(receipt);
            let mut coord = Coordinator::new(
                InMemoryEventLogStore::new(),
                InMemoryPatternCatalog::new(),
                CliWorkerPort::new(CliProviderConfig::agy(), runner, Vec::new()),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                ContextStore::new(),
            );
            drop(
                coord
                    .start_session(
                        session,
                        workflow.clone(),
                        Context::try_new(vec![goal.to_owned()]).ok()?,
                        tag,
                    )
                    .ok()?,
            );
            for _ in 0..3 {
                assert_eq!(
                    coord.tick().map(|o| o.kind()),
                    Ok(symbiote_runtime::TickKind::Progressed)
                );
            }
            assert!(matches!(
                coord.worker_mut().poll_durable_report(),
                Some(symbiote_runtime::WorkerReport::Succeeded { job, .. }) if job == job_id
            ));
            Some(coord)
        };

        for session_a in [SessionId::const_new::<41>(), SessionId::const_new::<42>()] {
            let mut a = make_ready_with_result(session_a, "goal-A", "result-A")?;
            let b = make_ready_with_result(SessionId::const_new::<42>(), "goal-B", "result-B")?;
            let binding_a = a.session_binding()?;
            let binding_b = b.session_binding()?;
            assert_ne!(binding_a, binding_b);

            let dummy =
                CliWorkerPort::new(CliProviderConfig::agy(), FakeProcessRunner::new(), Vec::new());
            let worker_a = core::mem::replace(a.worker_mut(), dummy);
            assert_eq!(worker_a.session_binding(), Some(binding_a));

            let mixed = Coordinator::recover(
                b.store().clone(),
                InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                worker_a,
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                b.contexts().clone(),
            );
            assert_eq!(
                mixed.err(),
                Some(symbiote_runtime::RuntimeError::WorkerSessionMismatch {
                    expected: Some(binding_b),
                    actual: binding_a,
                })
            );
        }
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

/// Regression test (`T-BUG-WORKER-POLL-AND-IO-PARITY` + `BUG-008`):
/// synchronous `CliWorkerPort` and concurrent `ConcurrentCliWorkerPort` must
/// agree on exact `MAX_PROCESS_OUTPUT_BYTES` (4 MiB), `MAX_PROCESS_OUTPUT_BYTES + 1`
/// overflow, clean exit `0` after early `BrokenPipe` on closed `stdin`, and
/// non-zero exit after closed `stdin`.
#[test]
fn both_cli_worker_modes_require_delivered_stdin_and_bounded_output() {
    use symbiote_adapter_cli::MAX_PROCESS_OUTPUT_BYTES;
    use symbiote_runtime::WorkerReport;

    struct LocalShell(&'static str);
    impl LocalShell {
        fn command(&self, spec: &CommandSpec) -> Result<CommandSpec, ProcessError> {
            assert!(spec.stdin.len() > 65_536);
            let script = format!(r#"{}; printf '%s' '{{"outcome":1,"context_delta":[]}}'"#, self.0);
            let program = ProgramName::try_new("/bin/sh")
                .map_err(|err| ProcessError::IoFailed(err.to_string()))?;
            let args = CommandArgs::try_new(vec!["-c".to_owned(), script])
                .map_err(|err| ProcessError::IoFailed(err.to_string()))?;
            Ok(CommandSpec { program, args, stdin: spec.stdin.clone(), working_dir: None })
        }
    }
    impl ProcessRunner for LocalShell {
        fn run(&mut self, spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
            let cmd = self.command(spec)?;
            StdProcessRunner::new().run(&cmd)
        }
    }
    impl ProcessSpawner for LocalShell {
        type Handle = StdSpawnedProcess;

        fn spawn(&mut self, spec: &CommandSpec) -> Result<Self::Handle, ProcessError> {
            let cmd = self.command(spec)?;
            StdProcessRunner::new().spawn(&cmd)
        }
    }

    fn run_one(
        mut worker: impl symbiote_runtime::WorkerPort<String>,
    ) -> Option<WorkerReport<String>> {
        let job = JobId::const_new::<1>();
        let ctx = Context::try_new(vec!["x".repeat(98_304)]).ok()?;
        let input = EffectiveInput::new(CapabilityId::const_new::<1>(), ctx);
        worker
            .dispatch(DispatchedJob {
                job_id: job,
                scope: ROOT_SCOPE_ID,
                transition: TransitionId::const_new::<1>(),
                input,
                deadline_epoch_ms: None,
            })
            .ok()?;
        assert_eq!(worker.poll_report(), Some(WorkerReport::Started { job }));
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(report) = worker.poll_report() {
                assert_eq!(worker.poll_report(), None);
                return Some(report);
            }
            if Instant::now() >= deadline {
                return None;
            }
            thread::sleep(Duration::from_millis(1));
        }
    }

    assert_eq!(MAX_PROCESS_OUTPUT_BYTES, 4_194_304);
    let job = JobId::const_new::<1>();
    let success = WorkerReport::Succeeded {
        job,
        outcome: GuardTag::const_new::<1>(),
        context_delta: Vec::new(),
        expansion: None,
    };
    let failure = WorkerReport::Failed { job, reason: FailureKind::CapabilityError };

    for (case, script, expected) in [
        (
            "exact limit",
            "cat >/dev/null; dd if=/dev/zero bs=65536 count=64 >&2 2>/dev/null",
            success.clone(),
        ),
        (
            "overflow",
            "cat >/dev/null; dd if=/dev/zero bs=65536 count=64 >&2 2>/dev/null; printf x >&2",
            failure.clone(),
        ),
        ("closed stdin exit 0", "exec 0<&-", success),
        ("closed stdin exit nonzero", "exec 0<&-; exit 7", failure),
    ] {
        let sync =
            run_one(CliWorkerPort::new(CliProviderConfig::codex(), LocalShell(script), Vec::new()));
        let concurrent = run_one(ConcurrentCliWorkerPort::new(
            CliProviderConfig::codex(),
            LocalShell(script),
            Vec::new(),
        ));
        assert_eq!(sync, Some(expected.clone()), "sync mismatch on {case}");
        assert_eq!(concurrent, Some(expected), "concurrent mismatch on {case}");
    }
}

/// Regression test (`T-BUG-WORKER-POLL-AND-IO-PARITY`, Astra Deep Audit High #3):
/// a failed `kill()` followed by a `try_wait()` I/O error MUST NEVER drop the
/// live handle, emit a premature terminal report, or release scheduler capacity
/// to admit a sibling job while the first physical process may still be alive.
#[test]
fn failed_stop_and_failed_wait_do_not_admit_another_physical_job() {
    #[derive(Clone, Default)]
    struct RefusesStop {
        live: Arc<AtomicUsize>,
        stops: Arc<AtomicUsize>,
        poll_error: bool,
    }

    impl ProcessSpawner for RefusesStop {
        type Handle = Self;

        fn spawn(&mut self, _: &CommandSpec) -> Result<Self, ProcessError> {
            let _ = self.live.fetch_add(1, Ordering::SeqCst);
            Ok(self.clone())
        }
    }

    impl SpawnedProcess for RefusesStop {
        fn kill(&mut self) -> Result<(), ProcessError> {
            let _ = self.stops.fetch_add(1, Ordering::SeqCst);
            Err(ProcessError::IoFailed("stop refused".to_owned()))
        }

        fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
            if self.poll_error && self.stops.load(Ordering::SeqCst) > 0 {
                return Err(ProcessError::IoFailed("wait unavailable".to_owned()));
            }
            Ok(None)
        }
    }

    let fork = CapabilityId::const_new::<1>();
    let guard = GuardTag::const_new::<1>();
    let first = JobId::const_new::<2>();
    let second = JobId::const_new::<3>();

    for poll_error in [false, true] {
        let stub = RefusesStop { poll_error, ..RefusesStop::default() };
        let mut router = CapabilityTaskRouter::new();
        assert_eq!(
            router.insert(
                TaskRouteKey::root(TransitionId::const_new::<1>(), fork),
                TaskRoute::Synthetic(SyntheticOutcome::empty(guard)),
            ),
            Ok(None)
        );
        let worker =
            ConcurrentCliWorkerPort::new(CliProviderConfig::codex(), stub.clone(), Vec::new())
                .with_task_router(router);
        let mut coord = Coordinator::new(
            InMemoryEventLogStore::new(),
            InMemoryPatternCatalog::new(),
            worker,
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            ContextStore::new(),
        );
        let checked = fan_out_join(
            fork,
            vec![CapabilityId::const_new::<2>(), CapabilityId::const_new::<3>()],
            CapabilityId::const_new::<4>(),
        )
        .ok()
        .map(|flow| {
            assert!(
                coord
                    .start_session(SessionId::const_new::<1>(), flow, Context::empty(), guard)
                    .is_ok()
            );
            for _ in 0..20 {
                if matches!(coord.tick(), Ok(TickOutcome::Blocked(_))) {
                    break;
                }
            }
            assert_eq!(
                coord.view().job(first).map(symbiote_kernel::JobRecord::phase),
                Some(JobPhase::Running)
            );
            assert_eq!(
                coord.view().job(second).map(symbiote_kernel::JobRecord::phase),
                Some(JobPhase::Created)
            );
            assert_eq!(stub.live.load(Ordering::SeqCst), 1);

            assert!(coord.request_cancel(first).is_ok());
            for _ in 0..24 {
                assert!(matches!(coord.tick(), Ok(TickOutcome::Blocked(_))));
            }
            assert_eq!(stub.live.load(Ordering::SeqCst), 1, "capacity is one");
            assert_eq!(
                coord.view().job(first).map(symbiote_kernel::JobRecord::phase),
                Some(JobPhase::Running)
            );
            assert_eq!(
                coord.view().job(second).map(symbiote_kernel::JobRecord::phase),
                Some(JobPhase::Created)
            );
            assert_eq!(coord.view().admission_count(), 1);
            assert_eq!(coord.worker().in_flight_count(), 1);
            assert_eq!(stub.stops.load(Ordering::SeqCst), 17);
        });
        assert_eq!(checked, Some(()));
    }
}

/// Bound to `spec/features/adapter-cli.feature` (`@ACLI-14`).
#[test]
fn acli_14_cli_workers_enforce_bounded_wall_clock_timeouts() {
    use symbiote_runtime::{WorkerPort as _, WorkerReport, WorkerRetentionState};

    struct HungShell;
    impl HungShell {
        fn command() -> Result<CommandSpec, ProcessError> {
            let program = ProgramName::try_new("/bin/sh")
                .map_err(|err| ProcessError::IoFailed(err.to_string()))?;
            let args = CommandArgs::try_new(vec!["-c".to_owned(), "sleep 30".to_owned()])
                .map_err(|err| ProcessError::IoFailed(err.to_string()))?;
            Ok(CommandSpec { program, args, stdin: CommandStdin::empty(), working_dir: None })
        }
    }
    impl ProcessRunner for HungShell {
        fn run(&mut self, _spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
            let cmd = Self::command()?;
            StdProcessRunner::new().run(&cmd)
        }

        fn run_with_timeout(
            &mut self,
            _spec: &CommandSpec,
            timeout: CliTimeoutSecs,
        ) -> Result<ProcessOutput, ProcessError> {
            let cmd = Self::command()?;
            StdProcessRunner::new().run_with_timeout(&cmd, timeout)
        }
    }
    impl ProcessSpawner for HungShell {
        type Handle = StdSpawnedProcess;

        fn spawn(&mut self, _spec: &CommandSpec) -> Result<Self::Handle, ProcessError> {
            let cmd = Self::command()?;
            StdProcessRunner::new().spawn(&cmd)
        }

        fn spawn_with_timeout(
            &mut self,
            _spec: &CommandSpec,
            timeout: CliTimeoutSecs,
        ) -> Result<Self::Handle, ProcessError> {
            let cmd = Self::command()?;
            StdProcessRunner::new().spawn_with_timeout(&cmd, timeout)
        }
    }

    let timeout = CliTimeoutSecs::const_new::<1>();
    let cfg = CliProviderConfig::agy().with_timeout_secs(timeout);
    let job = JobId::const_new::<1>();
    let dispatched = DispatchedJob {
        job_id: job,
        scope: ROOT_SCOPE_ID,
        transition: TransitionId::const_new::<1>(),
        input: EffectiveInput::new(CapabilityId::const_new::<1>(), Context::empty()),
        deadline_epoch_ms: None,
    };

    // Synchronous CliWorkerPort enforces CliTimeoutSecs on hung subprocesses.
    let mut sync_port = CliWorkerPort::new(cfg.clone(), HungShell, Vec::new());
    let sync_started = Instant::now();
    assert_eq!(sync_port.dispatch(dispatched.clone()), Ok(()));
    assert_eq!(sync_port.poll_report(), Some(WorkerReport::Started { job }));
    assert_eq!(
        sync_port.poll_report(),
        Some(WorkerReport::Failed { job, reason: FailureKind::TimedOut })
    );
    assert!(sync_started.elapsed() < Duration::from_secs(6));
    assert_eq!(
        sync_port.failure_diagnostic(job).map(CliFailureDiagnostic::class),
        Some(CliFailureClass::TimedOut)
    );
    assert_eq!(sync_port.retention_state(), WorkerRetentionState::Clean);

    // ConcurrentCliWorkerPort enforces CliTimeoutSecs, terminates the child, and releases capacity.
    let mut conc_port = ConcurrentCliWorkerPort::new(cfg, HungShell, Vec::new());
    let conc_started = Instant::now();
    assert_eq!(conc_port.dispatch(dispatched), Ok(()));
    assert_eq!(conc_port.poll_report(), Some(WorkerReport::Started { job }));
    let mut terminal = None;
    while conc_started.elapsed() < Duration::from_secs(6) {
        if let Some(report) = conc_port.poll_report() {
            terminal = Some(report);
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(terminal, Some(WorkerReport::Failed { job, reason: FailureKind::TimedOut }));
    assert_eq!(conc_port.in_flight_count(), 0);
    assert_eq!(
        conc_port.failure_diagnostic(job).map(CliFailureDiagnostic::class),
        Some(CliFailureClass::TimedOut)
    );
    assert_eq!(conc_port.retention_state(), WorkerRetentionState::Clean);
}

#[test]
fn crash_recovery_records_cli_deadline_and_keeps_unowned_expired_job_in_doubt() {
    use symbiote_runtime::{EpochMillis, ManualClock, MonotonicInstant};

    let checked = fan_out_join(
        CapabilityId::const_new::<1>(),
        vec![CapabilityId::const_new::<2>(), CapabilityId::const_new::<3>()],
        CapabilityId::const_new::<4>(),
    )
    .ok()
    .and_then(|workflow| {
        let origin = EpochMillis::from_millis(1_700_000_000_000);
        let cfg = CliProviderConfig::agy().with_timeout_secs(CliTimeoutSecs::const_new::<5>());
        let mut router = CapabilityTaskRouter::new();
        assert_eq!(
            router.insert(
                TaskRouteKey::root(TransitionId::const_new::<1>(), CapabilityId::const_new::<1>()),
                TaskRoute::Synthetic(SyntheticOutcome::empty(GuardTag::const_new::<1>())),
            ),
            Ok(None)
        );
        let worker = ConcurrentCliWorkerPort::with_clock(
            cfg.clone(),
            FailingKillSpawner,
            Arc::new(ManualClock::at_epoch(MonotonicInstant::ZERO, origin)),
            Vec::new(),
        )
        .with_task_router(router.clone());
        let mut coord = Coordinator::new(
            InMemoryEventLogStore::new(),
            InMemoryPatternCatalog::new(),
            worker,
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            ContextStore::new(),
        );
        drop(
            coord
                .start_session(
                    SessionId::const_new::<201>(),
                    workflow,
                    Context::empty(),
                    GuardTag::const_new::<1>(),
                )
                .ok()?,
        );
        for _ in 0..20 {
            if matches!(coord.tick(), Ok(TickOutcome::Blocked(_))) {
                break;
            }
        }

        let first = JobId::const_new::<2>();
        let sibling = JobId::const_new::<3>();
        let expected_deadline = origin.saturating_add_millis(5_000);
        assert_eq!(
            coord.view().job(first).and_then(|rec| rec.deadline_epoch_ms),
            Some(expected_deadline)
        );
        assert_eq!(coord.view().job(sibling).map(symbiote_kernel::JobRecord::phase), Some(JobPhase::Created));
        let store = coord.store().clone();
        let contexts = coord.contexts().clone();

        // Recovering at/after deadline with a fresh unowned CLI worker MUST keep the job
        // InDoubt with admission_count == 1 and NEVER admit the sibling while physical stop
        // of the crashed coordinator's subprocess is unconfirmed.
        let after_worker = ConcurrentCliWorkerPort::with_clock(
            cfg,
            FailingKillSpawner,
            Arc::new(ManualClock::at_epoch(MonotonicInstant::ZERO, expected_deadline)),
            Vec::new(),
        )
        .with_task_router(router);
        let mut rec_after = Coordinator::recover(
            store,
            InMemoryPatternCatalog::new(),
            after_worker,
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            contexts,
        )
        .ok()?;
        let outcome = rec_after.tick().ok()?;
        assert_eq!(rec_after.view().job(first).map(symbiote_kernel::JobRecord::phase), Some(JobPhase::InDoubt));
        assert_eq!(
            rec_after.view().job(first).and_then(|rec| rec.deadline_epoch_ms),
            Some(expected_deadline)
        );
        assert!(matches!(
            outcome,
            TickOutcome::Progressed(acc)
                if matches!(acc.payload(), Fact::JobInDoubt { job: doubted, .. } if *doubted == first)
        ));
        assert!(matches!(rec_after.tick(), Ok(TickOutcome::Blocked(_))));
        assert_eq!(rec_after.view().admission_count(), 1);
        assert_eq!(rec_after.view().job(sibling).map(symbiote_kernel::JobRecord::phase), Some(JobPhase::Created));
        Some(())
    });
    assert_eq!(checked, Some(()));
}

#[derive(Clone)]
struct CodexSchemaObservation {
    stdin: String,
    file_schema: Option<serde_json::Value>,
}

#[derive(Clone)]
struct CodexSchemaCaptureRunner {
    observed: Arc<Mutex<Vec<CodexSchemaObservation>>>,
}

impl ProcessRunner for CodexSchemaCaptureRunner {
    fn run(&mut self, spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
        let file_schema = spec
            .args
            .windows(2)
            .find_map(|pair| (pair[0] == "--output-schema").then(|| pair[1].clone()))
            .and_then(|path| std::fs::read_to_string(path).ok())
            .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok());
        if let Ok(mut guard) = self.observed.lock() {
            guard.push(CodexSchemaObservation {
                stdin: spec.stdin.as_str().to_owned(),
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

fn assert_agy_schema_parity(
    job: &DispatchedJob<String>,
    standard_schema: &serde_json::Value,
    marker: &str,
) {
    use symbiote_runtime::{WorkerPort, WorkerReport};

    let agy_stdout =
        r#"{"status":"SUCCESS","response":"{\"outcome\":1,\"context_delta\":[\"agy-ok\"]}"}"#;
    let mut agy_sync_runner = FakeProcessRunner::new();
    agy_sync_runner.push_stdout(agy_stdout);
    let mut agy_sync = CliWorkerPort::new(CliProviderConfig::agy(), agy_sync_runner, Vec::new());
    assert_eq!(agy_sync.dispatch(job.clone()), Ok(()));
    assert_eq!(agy_sync.poll_report(), Some(WorkerReport::Started { job: job.job_id }));
    assert!(matches!(agy_sync.poll_report(), Some(WorkerReport::Succeeded { .. })));

    let mut agy_conc_runner = FakeProcessRunner::new();
    agy_conc_runner.push_stdout(agy_stdout);
    let mut agy_conc =
        ConcurrentCliWorkerPort::from_runner(CliProviderConfig::agy(), agy_conc_runner, Vec::new());
    let job_2 = DispatchedJob { job_id: JobId::const_new::<2>(), ..job.clone() };
    assert_eq!(agy_conc.dispatch(job_2), Ok(()));
    assert_eq!(
        agy_conc.poll_report(),
        Some(WorkerReport::Started { job: JobId::const_new::<2>() })
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    let agy_conc_terminal = loop {
        if let Some(report) = agy_conc.poll_report() {
            break report;
        }
        assert!(Instant::now() < deadline, "timed out waiting for agy concurrent terminal report");
        thread::yield_now();
    };
    assert!(matches!(agy_conc_terminal, WorkerReport::Succeeded { .. }));

    for recorded in [agy_sync.runner().recorded(), agy_conc.spawner().runner().recorded()] {
        assert_eq!(recorded.len(), 1);
        let spec = &recorded[0];
        let flag_schema = spec
            .args
            .windows(2)
            .find_map(|pair| (pair[0] == "--json-schema").then(|| pair[1].clone()))
            .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok());
        let embedded_schema = spec
            .args
            .iter()
            .find_map(|arg| arg.strip_prefix("--print="))
            .and_then(|body| body.split_once(marker))
            .and_then(|(_, schema_text)| {
                serde_json::from_str::<serde_json::Value>(schema_text).ok()
            });
        assert_eq!(flag_schema.as_ref(), Some(standard_schema));
        assert_eq!(embedded_schema, flag_schema);
        let input_port = embedded_schema.as_ref().and_then(|s| s.pointer("/$defs/InputPort"));
        assert_eq!(
            input_port.and_then(|d| d.get("required")).and_then(serde_json::Value::as_array),
            Some(&vec![serde_json::json!("place"), serde_json::json!("kind")])
        );
        assert_eq!(input_port.and_then(|d| d.pointer("/properties/guard/anyOf")), None);
    }
}

fn assert_codex_schema_parity(
    job: &DispatchedJob<String>,
    strict_schema: &serde_json::Value,
    marker: &str,
) {
    use symbiote_runtime::{WorkerPort, WorkerReport};

    let codex_sync_obs = Arc::new(Mutex::new(Vec::new()));
    let mut codex_sync = CliWorkerPort::new(
        CliProviderConfig::codex(),
        CodexSchemaCaptureRunner { observed: Arc::clone(&codex_sync_obs) },
        Vec::new(),
    );
    let job_3 = DispatchedJob { job_id: JobId::const_new::<3>(), ..job.clone() };
    assert_eq!(codex_sync.dispatch(job_3), Ok(()));
    assert_eq!(
        codex_sync.poll_report(),
        Some(WorkerReport::Started { job: JobId::const_new::<3>() })
    );
    assert!(matches!(codex_sync.poll_report(), Some(WorkerReport::Succeeded { .. })));

    let codex_conc_obs = Arc::new(Mutex::new(Vec::new()));
    let mut codex_conc = ConcurrentCliWorkerPort::from_runner(
        CliProviderConfig::codex(),
        CodexSchemaCaptureRunner { observed: Arc::clone(&codex_conc_obs) },
        Vec::new(),
    );
    let job_4 = DispatchedJob { job_id: JobId::const_new::<4>(), ..job.clone() };
    assert_eq!(codex_conc.dispatch(job_4), Ok(()));
    assert_eq!(
        codex_conc.poll_report(),
        Some(WorkerReport::Started { job: JobId::const_new::<4>() })
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    let codex_conc_terminal = loop {
        if let Some(report) = codex_conc.poll_report() {
            break report;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for codex concurrent terminal report"
        );
        thread::yield_now();
    };
    assert!(matches!(codex_conc_terminal, WorkerReport::Succeeded { .. }));

    for observed_arc in [codex_sync_obs, codex_conc_obs] {
        let captured = observed_arc.lock().ok().map(|g| g.clone());
        assert_eq!(captured.as_ref().map(Vec::len), Some(1));
        if let Some(runs) = captured {
            let entry = &runs[0];
            let embedded_schema = entry.stdin.split_once(marker).and_then(|(_, schema_text)| {
                serde_json::from_str::<serde_json::Value>(schema_text).ok()
            });
            assert_eq!(entry.file_schema.as_ref(), Some(strict_schema));
            assert_eq!(embedded_schema, entry.file_schema);
            let input_port = embedded_schema.as_ref().and_then(|s| s.pointer("/$defs/InputPort"));
            assert_eq!(
                input_port.and_then(|d| d.get("required")).and_then(serde_json::Value::as_array),
                Some(&vec![
                    serde_json::json!("guard"),
                    serde_json::json!("kind"),
                    serde_json::json!("place"),
                ])
            );
            assert!(
                input_port
                    .and_then(|d| d.pointer("/properties/guard/anyOf"))
                    .and_then(serde_json::Value::as_array)
                    .is_some_and(|arms| arms.contains(&serde_json::json!({"type": "null"})))
            );
        }
    }
}

/// Bound to `spec/features/adapter-cli.feature` (`@ACLI-15`).
#[test]
fn acli_15_workers_embed_exact_response_schema_profile() {
    let standard_schema = provider_response_json_schema();
    let strict_schema = provider_response_openai_strict_schema();
    assert_ne!(standard_schema, strict_schema);

    assert_eq!(ResponseSchemaProfile::Standard.as_str(), "standard");
    assert_eq!(ResponseSchemaProfile::OpenAiStrict.as_str(), "openai-strict");
    assert_eq!(ResponseSchemaProfile::parse("standard"), Ok(ResponseSchemaProfile::Standard));
    assert_eq!(
        ResponseSchemaProfile::parse("openai-strict"),
        Ok(ResponseSchemaProfile::OpenAiStrict)
    );
    assert_eq!(ResponseSchemaProfile::Standard.json_schema(), standard_schema);
    assert_eq!(ResponseSchemaProfile::OpenAiStrict.json_schema(), strict_schema);

    assert_eq!(CliProviderKind::Agy.schema_profile(), ResponseSchemaProfile::Standard);
    assert_eq!(CliProviderKind::Codex.schema_profile(), ResponseSchemaProfile::OpenAiStrict);

    let marker = "Return only one JSON object matching this schema:\n";
    let job = DispatchedJob {
        job_id: JobId::const_new::<1>(),
        scope: ROOT_SCOPE_ID,
        transition: TransitionId::const_new::<1>(),
        input: EffectiveInput::new(CapabilityId::const_new::<1>(), Context::empty()),
        deadline_epoch_ms: None,
    };

    let rendered_std = render_job_prompt_for_profile(&job, &[], ResponseSchemaProfile::Standard);
    let rendered_strict =
        render_job_prompt_for_profile(&job, &[], ResponseSchemaProfile::OpenAiStrict);
    assert_eq!(rendered_std, render_job_prompt(&job, &[]));
    assert_ne!(rendered_std, rendered_strict);
    assert_eq!(
        rendered_strict
            .split_once(marker)
            .and_then(|(_, body)| serde_json::from_str::<serde_json::Value>(body).ok()),
        Some(strict_schema.clone())
    );

    let routed_instructions = PromptText::try_new("Verify schema profile.".to_owned()).ok();
    assert!(routed_instructions.is_some());
    if let Some(instructions) = routed_instructions.as_ref() {
        let routed_std = render_routed_job_prompt_for_profile(
            &job,
            &[],
            Some(instructions),
            ResponseSchemaProfile::Standard,
        );
        let routed_strict = render_routed_job_prompt_for_profile(
            &job,
            &[],
            Some(instructions),
            ResponseSchemaProfile::OpenAiStrict,
        );
        assert_eq!(
            routed_std
                .split_once(marker)
                .and_then(|(_, body)| serde_json::from_str::<serde_json::Value>(body).ok()),
            Some(standard_schema.clone())
        );
        assert_eq!(
            routed_strict
                .split_once(marker)
                .and_then(|(_, body)| serde_json::from_str::<serde_json::Value>(body).ok()),
            Some(strict_schema.clone())
        );
    }

    assert_agy_schema_parity(&job, &standard_schema, marker);
    assert_codex_schema_parity(&job, &strict_schema, marker);
}

/// Bound to `spec/features/adapter-cli.feature` (`@ACLI-16`).
#[test]
fn acli_16_default_std_process_runner_strips_secrets_and_keeps_minimal_baseline() {
    use std::process::Command;

    const SECRET_CANARY: &str = "sk-acli16-secret-canary-9182";
    const PROXY_CANARY: &str = "http://user:acli16-proxy-pass@proxy.local:8080";

    if std::env::var_os("SYMBIOTE_ACLI16_CHILD").is_some() {
        let mut runner = StdProcessRunner::new();
        assert_eq!(runner.env_policy(), &ChildEnvPolicy::minimal());

        let spec = ProgramName::from_str("/bin/sh")
            .ok()
            .zip(CommandArgs::try_new(vec!["-c".to_owned(), "printenv".to_owned()]).ok())
            .map(|(program, args)| CommandSpec {
                program,
                args,
                stdin: CommandStdin::empty(),
                working_dir: None,
            });
        assert!(spec.is_some());
        if let Some(spec) = spec {
            let output = runner.run(&spec);
            assert!(output.as_ref().is_ok_and(|o| {
                o.exit.is_success()
                    && o.stdout.contains("PATH=")
                    && !o.stdout.contains("HTTPS_PROXY=")
                    && !o.stdout.contains("SSL_CERT_FILE=")
                    && !o.stdout.contains("OPENAI_API_KEY=")
                    && !o.stdout.contains("ANTHROPIC_API_KEY=")
                    && !o.stdout.contains("OPENRESPONSES_API_KEY=")
                    && !o.stdout.contains("AWS_SECRET_ACCESS_KEY=")
                    && !o.stdout.contains(SECRET_CANARY)
                    && !o.stdout.contains(PROXY_CANARY)
            }));
        }
        return;
    }

    let exe = std::env::current_exe();
    assert!(exe.is_ok());
    if let Ok(exe_path) = exe {
        let status = Command::new(exe_path)
            .args([
                "--exact",
                "acli_16_default_std_process_runner_strips_secrets_and_keeps_minimal_baseline",
            ])
            .env("SYMBIOTE_ACLI16_CHILD", "1")
            .env("HTTPS_PROXY", PROXY_CANARY)
            .env("SSL_CERT_FILE", "/etc/ssl/corp.pem")
            .env("OPENAI_API_KEY", SECRET_CANARY)
            .env("ANTHROPIC_API_KEY", SECRET_CANARY)
            .env("OPENRESPONSES_API_KEY", SECRET_CANARY)
            .env("AWS_SECRET_ACCESS_KEY", SECRET_CANARY)
            .status();
        assert!(status.is_ok_and(|s| s.success()));
    }
}

/// Bound to `spec/features/adapter-cli.feature` (`@ACLI-17`).
#[test]
fn acli_17_operational_policy_forwards_proxy_and_ca_while_stripping_secrets() {
    use std::process::Command;

    const PROXY_CRED_CANARY: &str = "http://corp:acli17-pxy-secret-7711@proxy.local:8443";
    const SECRET_CANARY: &str = "sk-acli17-undeclared-secret-3399";

    if std::env::var_os("SYMBIOTE_ACLI17_CHILD").is_some() {
        let mut runner = StdProcessRunner::new();
        let policy = ChildEnvPolicy::network_proxy_and_ca();

        let spec = ProgramName::from_str("/bin/sh")
            .ok()
            .zip(CommandArgs::try_new(vec!["-c".to_owned(), "printenv".to_owned()]).ok())
            .map(|(program, args)| CommandSpec {
                program,
                args,
                stdin: CommandStdin::empty(),
                working_dir: None,
            });
        assert!(spec.is_some());
        if let Some(spec) = spec {
            let dbg_runner = format!("{runner:?}");
            let dbg_policy = format!("{policy:?}");
            let dbg_spec = format!("{spec:?}");
            for surface in [&dbg_runner, &dbg_policy, &dbg_spec] {
                assert!(!surface.contains(PROXY_CRED_CANARY));
                assert!(!surface.contains(SECRET_CANARY));
            }

            let output = runner.run_with_env_policy(
                &spec,
                &policy,
                Some(CliTimeoutSecs::const_new::<5>()),
                None,
                None,
            );
            assert!(output.as_ref().is_ok_and(|opt| {
                opt.as_ref().is_some_and(|o| {
                    o.exit.is_success()
                        && o.stdout.contains(&format!("HTTPS_PROXY={PROXY_CRED_CANARY}"))
                        && o.stdout.contains(&format!("https_proxy={PROXY_CRED_CANARY}"))
                        && o.stdout.contains("NO_PROXY=localhost,127.0.0.1")
                        && o.stdout.contains("SSL_CERT_FILE=/etc/ssl/corp-ca.pem")
                        && o.stdout.contains("CURL_CA_BUNDLE=/etc/ssl/curl-ca.pem")
                        && !o.stdout.contains("OPENAI_API_KEY=")
                        && !o.stdout.contains("ANTHROPIC_API_KEY=")
                        && !o.stdout.contains("AWS_SECRET_ACCESS_KEY=")
                        && !o.stdout.contains(SECRET_CANARY)
                })
            }));

            // Verify spawn errors also never leak forwarded env values.
            if let Ok(missing_prog) = ProgramName::from_str("symbiote-missing-acli17-bin") {
                let missing_spec = CommandSpec {
                    program: missing_prog,
                    args: CommandArgs::empty(),
                    stdin: CommandStdin::empty(),
                    working_dir: None,
                };
                let err = runner.run_with_env_policy(
                    &missing_spec,
                    &policy,
                    Some(CliTimeoutSecs::const_new::<5>()),
                    None,
                    None,
                );
                assert!(err.is_err());
                if let Err(failure) = err {
                    let dbg_err = format!("{failure:?}");
                    assert!(!dbg_err.contains(PROXY_CRED_CANARY));
                    assert!(!dbg_err.contains(SECRET_CANARY));
                }
            }
        }
        return;
    }

    let exe = std::env::current_exe();
    assert!(exe.is_ok());
    if let Ok(exe_path) = exe {
        let status = Command::new(exe_path)
            .args([
                "--exact",
                "acli_17_operational_policy_forwards_proxy_and_ca_while_stripping_secrets",
            ])
            .env("SYMBIOTE_ACLI17_CHILD", "1")
            .env("HTTPS_PROXY", PROXY_CRED_CANARY)
            .env("https_proxy", PROXY_CRED_CANARY)
            .env("NO_PROXY", "localhost,127.0.0.1")
            .env("SSL_CERT_FILE", "/etc/ssl/corp-ca.pem")
            .env("CURL_CA_BUNDLE", "/etc/ssl/curl-ca.pem")
            .env("OPENAI_API_KEY", SECRET_CANARY)
            .env("ANTHROPIC_API_KEY", SECRET_CANARY)
            .env("AWS_SECRET_ACCESS_KEY", SECRET_CANARY)
            .status();
        assert!(status.is_ok_and(|s| s.success()));
    }
}

#[cfg(unix)]
fn assert_acli_18_failure_diagnostics_clean(
    fail_bin: &std::path::Path,
    shared_runner: SharedProcessRunner<StdProcessRunner>,
    job: DispatchedJob<String>,
    openai_canary: &str,
    proxy_cred_canary: &str,
) {
    use symbiote_runtime::WorkerPort as _;

    if let (Some(sec), Some(fail_prog)) = (
        SecretEnvVarName::try_new("OPENAI_API_KEY").ok(),
        ProgramName::from_str(&fail_bin.to_string_lossy()).ok(),
    ) && let Ok(mut fail_cfg) = CliProviderConfig::codex().try_with_secret_env_var(sec)
    {
        fail_cfg.program = fail_prog;
        let mut fail_port = CliWorkerPort::new(fail_cfg, shared_runner, Vec::new());
        let job_3 = DispatchedJob { job_id: JobId::const_new::<3>(), ..job };
        assert_eq!(fail_port.dispatch(job_3), Ok(()));
        drop(fail_port.poll_report());
        let failed = fail_port.poll_report();
        let diag = fail_port.failure_diagnostic(JobId::const_new::<3>());
        assert!(matches!(failed, Some(symbiote_runtime::WorkerReport::Failed { .. })));
        assert!(diag.is_some());
        let report_dbg = format!("{failed:?}");
        let diag_dbg = format!("{diag:?}");
        let diag_detail =
            diag.and_then(CliFailureDiagnostic::detail).map_or_default(ToString::to_string);
        for surface in [&report_dbg, &diag_dbg, &diag_detail] {
            assert!(!surface.contains(openai_canary));
            assert!(!surface.contains(proxy_cred_canary));
        }
    }
}

#[cfg(unix)]
fn assert_acli_18_captured_envs(
    codex_env_path: &std::path::Path,
    agy_env_path: &std::path::Path,
    proxy_cred_canary: &str,
    openai_canary: &str,
    gemini_canary: &str,
    aws_canary: &str,
) {
    let codex_env = std::fs::read_to_string(codex_env_path).unwrap_or_default();
    assert!(codex_env.contains(&format!("HTTPS_PROXY={proxy_cred_canary}")));
    assert!(codex_env.contains("SSL_CERT_FILE=/etc/ssl/corp-acli18.pem"));
    assert!(codex_env.contains("CODEX_HOME=/tmp/codex-acli18-home"));
    assert!(codex_env.contains(&format!("OPENAI_API_KEY={openai_canary}")));
    assert!(!codex_env.contains("GEMINI_API_KEY="));
    assert!(!codex_env.contains("AWS_SECRET_ACCESS_KEY="));
    assert!(!codex_env.contains(gemini_canary));
    assert!(!codex_env.contains(aws_canary));

    let agy_env = std::fs::read_to_string(agy_env_path).unwrap_or_default();
    assert!(agy_env.contains(&format!("HTTPS_PROXY={proxy_cred_canary}")));
    assert!(agy_env.contains("SSL_CERT_FILE=/etc/ssl/corp-acli18.pem"));
    assert!(!agy_env.contains("CODEX_HOME="));
    assert!(!agy_env.contains("OPENAI_API_KEY="));
    assert!(!agy_env.contains("GEMINI_API_KEY="));
    assert!(!agy_env.contains("AWS_SECRET_ACCESS_KEY="));
    assert!(!agy_env.contains(openai_canary));
    assert!(!agy_env.contains(gemini_canary));
    assert!(!agy_env.contains(aws_canary));
}

#[cfg(unix)]
struct Acli18TempDirGuard(std::path::PathBuf);

#[cfg(unix)]
impl Drop for Acli18TempDirGuard {
    fn drop(&mut self) {
        drop(std::fs::remove_dir_all(&self.0));
    }
}

#[cfg(unix)]
fn run_acli_18_child(
    proxy_cred_canary: &str,
    openai_canary: &str,
    gemini_canary: &str,
    aws_canary: &str,
) {
    use std::fs;
    use std::os::unix::fs::PermissionsExt as _;

    use symbiote_runtime::WorkerPort as _;

    let dir = std::env::temp_dir().join(format!("symbiote-acli18-{}", std::process::id()));
    assert!(fs::create_dir_all(&dir).is_ok());
    let _guard = Acli18TempDirGuard(dir.clone());

    let codex_env_path = dir.join("codex.env");
    let agy_env_path = dir.join("agy.env");
    let codex_bin = dir.join("codex-probe.sh");
    let agy_bin = dir.join("agy-probe.sh");
    let fail_bin = dir.join("fail-probe.sh");

    let codex_script = format!(
        "#!/bin/sh\ncat >/dev/null\nprintenv > '{}'\nprintf '%s\\n' '{{\"type\":\"item.completed\",\"item\":{{\"id\":\"m1\",\"type\":\"agent_message\",\"text\":\"{{\\\"outcome\\\":1,\\\"context_delta\\\":[\\\"codex-ok\\\"]}}\"}}}}'\n",
        codex_env_path.display()
    );
    let agy_script = format!(
        "#!/bin/sh\nprintenv > '{}'\nprintf '%s\\n' '{{\"status\":\"SUCCESS\",\"conversation_id\":\"c1\",\"response\":\"{{\\\"outcome\\\":1,\\\"context_delta\\\":[\\\"agy-ok\\\"]}}\"}}'\n",
        agy_env_path.display()
    );
    let fail_script = "#!/bin/sh\ncat >/dev/null\nprintf 'leaked %s %s\\n' \"$OPENAI_API_KEY\" \"$HTTPS_PROXY\" >&2\nexit 1\n";

    for (path, body) in [
        (&codex_bin, codex_script.as_str()),
        (&agy_bin, agy_script.as_str()),
        (&fail_bin, fail_script),
    ] {
        assert!(fs::write(path, body).is_ok());
        assert!(fs::set_permissions(path, fs::Permissions::from_mode(0o755)).is_ok());
    }

    let shared_runner = SharedProcessRunner::new(StdProcessRunner::new());
    let job = DispatchedJob {
        job_id: JobId::const_new::<1>(),
        scope: ROOT_SCOPE_ID,
        transition: TransitionId::const_new::<1>(),
        input: EffectiveInput::new(CapabilityId::const_new::<1>(), Context::empty()),
        deadline_epoch_ms: None,
    };

    let codex_cfg = SecretEnvVarName::try_new("OPENAI_API_KEY")
        .ok()
        .zip(ProgramName::from_str(&codex_bin.to_string_lossy()).ok())
        .and_then(|(sec, prog)| {
            let mut cfg = CliProviderConfig::codex().try_with_secret_env_var(sec).ok()?;
            cfg.program = prog;
            Some(cfg)
        });
    let agy_cfg = ProgramName::from_str(&agy_bin.to_string_lossy()).ok().map(|prog| {
        let mut cfg = CliProviderConfig::agy();
        cfg.program = prog;
        cfg
    });
    assert!(codex_cfg.is_some());
    assert!(agy_cfg.is_some());

    if let (Some(codex_cfg), Some(agy_cfg)) = (codex_cfg, agy_cfg) {
        let mut codex_port = CliWorkerPort::new(codex_cfg, shared_runner.clone(), Vec::new());
        assert_eq!(codex_port.dispatch(job.clone()), Ok(()));
        assert_eq!(
            codex_port.poll_report(),
            Some(symbiote_runtime::WorkerReport::Started { job: JobId::const_new::<1>() })
        );
        assert!(matches!(
            codex_port.poll_report(),
            Some(symbiote_runtime::WorkerReport::Succeeded { .. })
        ));

        let mut agy_port =
            ConcurrentCliWorkerPort::from_runner(agy_cfg, shared_runner.clone(), Vec::new());
        let job_2 = DispatchedJob { job_id: JobId::const_new::<2>(), ..job.clone() };
        assert_eq!(agy_port.dispatch(job_2), Ok(()));
        assert_eq!(
            agy_port.poll_report(),
            Some(symbiote_runtime::WorkerReport::Started { job: JobId::const_new::<2>() })
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        let agy_terminal = loop {
            if let Some(report) = agy_port.poll_report() {
                break report;
            }
            assert!(Instant::now() < deadline, "timed out waiting for agy terminal report");
            thread::yield_now();
        };
        assert!(matches!(agy_terminal, symbiote_runtime::WorkerReport::Succeeded { .. }));

        assert_acli_18_captured_envs(
            &codex_env_path,
            &agy_env_path,
            proxy_cred_canary,
            openai_canary,
            gemini_canary,
            aws_canary,
        );
    }

    assert_acli_18_failure_diagnostics_clean(
        &fail_bin,
        shared_runner,
        job,
        openai_canary,
        proxy_cred_canary,
    );
}

/// Bound to `spec/features/adapter-cli.feature` (`@ACLI-18`).
#[cfg(unix)]
#[test]
fn acli_18_provider_secret_isolation_and_zero_diagnostic_leakage() {
    use std::process::Command;

    const PROXY_CRED_CANARY: &str = "http://corp:acli18-pxy-canary-5150@proxy.local:8443";
    const OPENAI_CANARY: &str = "sk-acli18-openai-canary-8282";
    const GEMINI_CANARY: &str = "gm-acli18-gemini-canary-9393";
    const AWS_CANARY: &str = "aws-acli18-secret-canary-4747";

    if std::env::var_os("SYMBIOTE_ACLI18_CHILD").is_some() {
        run_acli_18_child(PROXY_CRED_CANARY, OPENAI_CANARY, GEMINI_CANARY, AWS_CANARY);
        return;
    }

    let exe = std::env::current_exe();
    assert!(exe.is_ok());
    if let Ok(exe_path) = exe {
        let status = Command::new(exe_path)
            .args(["--exact", "acli_18_provider_secret_isolation_and_zero_diagnostic_leakage"])
            .env("SYMBIOTE_ACLI18_CHILD", "1")
            .env("HTTPS_PROXY", PROXY_CRED_CANARY)
            .env("SSL_CERT_FILE", "/etc/ssl/corp-acli18.pem")
            .env("CODEX_HOME", "/tmp/codex-acli18-home")
            .env("OPENAI_API_KEY", OPENAI_CANARY)
            .env("GEMINI_API_KEY", GEMINI_CANARY)
            .env("AWS_SECRET_ACCESS_KEY", AWS_CANARY)
            .status();
        assert!(status.is_ok_and(|s| s.success()));
    }
}

/// Bound to `spec/features/adapter-cli.feature` (`@ACLI-19`).
#[cfg(unix)]
#[test]
fn acli_19_stdin_delivery_state_confirmed_termination_and_prompt_to_stdin() {
    const {
        assert!(MAX_PROMPT_BYTES <= MAX_COMMAND_STDIN_BYTES);
    }
    let prompt = PromptText::try_new("hello from validated prompt".to_owned());
    assert!(prompt.is_ok());
    let Ok(prompt) = prompt else {
        return;
    };
    let stdin_from_ref = CommandStdin::from(&prompt);
    let stdin_from_owned = CommandStdin::from_owned_prompt(prompt);
    assert_eq!(stdin_from_ref, stdin_from_owned);

    let mut runner = StdProcessRunner::new();
    let sh = ProgramName::try_new("/bin/sh".to_owned());
    assert!(sh.is_ok());
    let Ok(sh) = sh else {
        return;
    };

    // 1. Empty stdin -> StdinDeliveryState::NotProvided
    let empty_args = CommandArgs::try_new(vec!["-c".to_owned(), "printf ok".to_owned()]);
    assert!(empty_args.is_ok());
    if let Ok(args) = empty_args {
        let out = runner.run(&CommandSpec {
            program: sh.clone(),
            args,
            stdin: CommandStdin::empty(),
            working_dir: None,
        });
        assert_eq!(
            out,
            Ok(ProcessOutput::new(ProcessExit::SUCCESS, "ok", "")
                .with_stdin_delivery(StdinDeliveryState::NotProvided))
        );
    }

    // 2. Consumed stdin -> StdinDeliveryState::Delivered
    let cat_args = CommandArgs::try_new(vec!["-c".to_owned(), "cat".to_owned()]);
    assert!(cat_args.is_ok());
    if let Ok(args) = cat_args {
        let out = runner.run(&CommandSpec {
            program: sh.clone(),
            args,
            stdin: stdin_from_owned,
            working_dir: None,
        });
        assert_eq!(
            out,
            Ok(ProcessOutput::new(ProcessExit::SUCCESS, "hello from validated prompt", "")
                .with_stdin_delivery(StdinDeliveryState::Delivered))
        );
    }

    // 3. Early-exit child closing stdin before reading large payload -> ChildExitedEarly
    let early_args = CommandArgs::try_new(vec!["-c".to_owned(), "exit 0".to_owned()]);
    let big_stdin = CommandStdin::try_new("x".repeat(262_144));
    assert!(early_args.is_ok() && big_stdin.is_ok());
    if let (Ok(args), Ok(stdin)) = (early_args, big_stdin) {
        let out = runner.run(&CommandSpec { program: sh.clone(), args, stdin, working_dir: None });
        assert!(out.is_ok());
        if let Ok(out) = out {
            assert_eq!(out.exit, ProcessExit::SUCCESS);
            assert!(matches!(
                out.stdin_delivery,
                StdinDeliveryState::ChildExitedEarly | StdinDeliveryState::Delivered
            ));
        }
    }

    // 4. Spawned child terminated via kill() yields ConfirmedStopped carrying an OS-group witness.
    let sleep_args = CommandArgs::try_new(vec!["-c".to_owned(), "sleep 30".to_owned()]);
    assert!(sleep_args.is_ok());
    if let Ok(args) = sleep_args {
        let spawned = runner.spawn(&CommandSpec {
            program: sh,
            args,
            stdin: CommandStdin::empty(),
            working_dir: None,
        });
        assert!(spawned.is_ok());
        if let Ok(mut handle) = spawned {
            assert_eq!(handle.poll_stop_status(), ProcessStopStatus::StillRunning);
            assert_eq!(handle.kill(), Ok(()));
            let stop_status = handle.poll_stop_status();
            assert!(stop_status.is_confirmed());
            assert_eq!(
                stop_status.termination().map(ConfirmedTermination::basis),
                Some(TerminationProofBasis::LeaderAndGroupReaped)
            );
            assert_eq!(
                stop_status.termination().map(ConfirmedTermination::is_os_group_confirmed),
                Some(true)
            );
        }
    }
}

struct Acli20Child {
    leader_polls: std::collections::VecDeque<std::io::Result<LeaderPollStatus>>,
    try_wait_outcomes: std::collections::VecDeque<std::io::Result<Option<ProcessExit>>>,
    group_kills: std::collections::VecDeque<std::io::Result<GroupKillOutcome>>,
    direct_kills: std::collections::VecDeque<std::io::Result<()>>,
    zombie_probes: std::collections::VecDeque<std::io::Result<bool>>,
    group_probes: std::collections::VecDeque<std::io::Result<GroupProbeStatus>>,
    absent_probes: std::collections::VecDeque<std::io::Result<bool>>,
    stdin_init_err: Option<String>,
    stdout_init_err: Option<String>,
}

impl Acli20Child {
    fn running() -> Self {
        Self {
            leader_polls: std::collections::VecDeque::new(),
            try_wait_outcomes: std::collections::VecDeque::from([Ok(Some(ProcessExit::Signaled))]),
            group_kills: std::collections::VecDeque::from([Ok(GroupKillOutcome::Signaled)]),
            direct_kills: std::collections::VecDeque::from([Ok(())]),
            zombie_probes: std::collections::VecDeque::new(),
            group_probes: std::collections::VecDeque::from([Ok(GroupProbeStatus::NoLiveMembers)]),
            absent_probes: std::collections::VecDeque::from([Ok(true)]),
            stdin_init_err: None,
            stdout_init_err: None,
        }
    }
}

impl ManagedChildPort for Acli20Child {
    fn poll_leader_state(&mut self) -> std::io::Result<LeaderPollStatus> {
        self.leader_polls.pop_front().unwrap_or(Ok(LeaderPollStatus::Running))
    }

    fn try_wait_exit(&mut self) -> std::io::Result<Option<ProcessExit>> {
        self.try_wait_outcomes.pop_front().unwrap_or(Ok(None))
    }

    fn kill_process_group(&mut self) -> std::io::Result<GroupKillOutcome> {
        self.group_kills.pop_front().unwrap_or(Ok(GroupKillOutcome::Signaled))
    }

    fn kill_direct_child(&mut self) -> std::io::Result<()> {
        self.direct_kills.pop_front().unwrap_or(Ok(()))
    }

    fn probe_group_has_only_zombies(&mut self) -> std::io::Result<bool> {
        self.zombie_probes.pop_front().unwrap_or(Ok(false))
    }

    fn probe_group_stopped(&mut self) -> std::io::Result<GroupProbeStatus> {
        self.group_probes.pop_front().unwrap_or(Ok(GroupProbeStatus::NoLiveMembers))
    }

    fn probe_reaped_group_absent(&mut self) -> std::io::Result<bool> {
        self.absent_probes.pop_front().unwrap_or(Ok(true))
    }

    fn adopt_orphan_on_drop(&self) -> bool {
        false
    }
}

struct Acli20Control {
    queue: std::collections::VecDeque<Acli20Child>,
}

impl ProcessControlPort for Acli20Control {
    type Child = Acli20Child;

    fn spawn_child(
        &mut self,
        _spec: &CommandSpec,
        _env_policy: &ChildEnvPolicy,
    ) -> std::io::Result<Self::Child> {
        self.queue.pop_front().ok_or_else(|| std::io::Error::other("queue empty"))
    }

    fn start_stdin(
        &mut self,
        child: &mut Self::Child,
        stdin: &CommandStdin,
    ) -> std::io::Result<Option<ChildStdinStream>> {
        if let Some(detail) = child.stdin_init_err.take() {
            return Err(std::io::Error::other(detail));
        }
        if stdin.is_empty() { Ok(None) } else { Ok(Some(ChildStdinStream::ready(Ok(())))) }
    }

    fn start_stdout(
        &mut self,
        child: &mut Self::Child,
    ) -> std::io::Result<Option<ChildOutputStream>> {
        if let Some(detail) = child.stdout_init_err.take() {
            return Err(std::io::Error::other(detail));
        }
        Ok(Some(ChildOutputStream::ready(Vec::new())))
    }

    fn start_stderr(
        &mut self,
        _child: &mut Self::Child,
    ) -> std::io::Result<Option<ChildOutputStream>> {
        Ok(Some(ChildOutputStream::ready(Vec::new())))
    }
}

fn build_acli_20_control() -> Acli20Control {
    // 1. Transient kill error followed by zombie-only EPERM -> confirms LeaderAndGroupReaped.
    let mut zombie_eperm = Acli20Child::running();
    zombie_eperm.group_kills = std::collections::VecDeque::from([
        Err(std::io::Error::other("transient kill fail")),
        Ok(GroupKillOutcome::PermissionDenied),
    ]);
    zombie_eperm.zombie_probes = std::collections::VecDeque::from([Ok(true)]);

    // 2. Live-member EPERM -> fails closed and stays active.
    let mut live_eperm = Acli20Child::running();
    live_eperm.group_kills =
        std::collections::VecDeque::from([Ok(GroupKillOutcome::PermissionDenied)]);
    live_eperm.zombie_probes = std::collections::VecDeque::from([Ok(false)]);

    // 3. RestrictedVisibility probe -> leader reaped + absent probe confirms LeaderReapedGroupAbsent.
    let mut restricted = Acli20Child::running();
    restricted.group_probes =
        std::collections::VecDeque::from([Ok(GroupProbeStatus::RestrictedVisibility)]);
    restricted.absent_probes = std::collections::VecDeque::from([Ok(true)]);

    // 4. Inconclusive probe + reap error -> fails closed until next kill.
    let mut probe_and_reap_err = Acli20Child::running();
    probe_and_reap_err.group_probes = std::collections::VecDeque::from([
        Err(std::io::Error::other("inconclusive probe")),
        Ok(GroupProbeStatus::NoLiveMembers),
    ]);
    probe_and_reap_err.try_wait_outcomes = std::collections::VecDeque::from([
        Err(std::io::Error::other("reap io err")),
        Ok(Some(ProcessExit::Signaled)),
    ]);

    // 5. Abort retry exhaustion during run_with_stop_handle -> retains stop handle fail-closed.
    let mut abort_exhausted = Acli20Child::running();
    abort_exhausted.leader_polls = (0..32).map(|_| Ok(LeaderPollStatus::Running)).collect();
    abort_exhausted.group_kills =
        (0..24).map(|_| Err(std::io::Error::other("permanent kill err"))).collect();

    // 6. Stream setup init failure with unconfirmed cleanup -> retains stop handle fail-closed.
    let mut init_unconfirmed = Acli20Child::running();
    init_unconfirmed.stdout_init_err = Some("thread spawn limit".to_owned());
    init_unconfirmed.group_kills =
        (0..24).map(|_| Err(std::io::Error::other("init kill blocked"))).collect();

    Acli20Control {
        queue: std::collections::VecDeque::from([
            zombie_eperm,
            live_eperm,
            restricted,
            probe_and_reap_err,
            abort_exhausted,
            init_unconfirmed,
        ]),
    }
}

/// Bound to `spec/features/adapter-cli.feature` (`@ACLI-20`).
#[test]
fn acli_20_process_control_port_injects_kill_permission_probe_reap_abort_and_init_faults() {
    let clock = Arc::new(ManualClock::new());
    let mut runner = StdProcessRunner::with_clock_control_and_timeout(
        Arc::clone(&clock),
        build_acli_20_control(),
        CliTimeoutSecs::const_new::<1>(),
    );
    let Ok(program) = ProgramName::from_str("sim-cli") else {
        return;
    };
    let spec = CommandSpec {
        program,
        args: CommandArgs::empty(),
        stdin: CommandStdin::empty(),
        working_dir: None,
    };

    // 1. Transient kill error then zombie-only PermissionDenied -> ConfirmedStopped(LeaderAndGroupReaped).
    let spawned = runner.spawn(&spec);
    assert!(spawned.is_ok());
    if let Ok(mut h1) = spawned {
        assert!(h1.kill().is_err());
        assert_eq!(h1.kill(), Ok(()));
        let status = h1.poll_stop_status();
        assert_eq!(
            status.termination().map(ConfirmedTermination::basis),
            Some(TerminationProofBasis::LeaderAndGroupReaped)
        );
    }

    // 2. Live-member PermissionDenied -> stays StillRunning fail-closed.
    let spawned = runner.spawn(&spec);
    assert!(spawned.is_ok());
    if let Ok(mut h2) = spawned {
        assert!(h2.kill().is_err());
        assert_eq!(h2.poll_stop_status(), ProcessStopStatus::StillRunning);
    }

    // 3. RestrictedVisibility -> ConfirmedStopped(LeaderReapedGroupAbsent).
    let spawned = runner.spawn(&spec);
    assert!(spawned.is_ok());
    if let Ok(mut h3) = spawned {
        assert_eq!(h3.kill(), Ok(()));
        assert_eq!(
            h3.poll_stop_status().termination().map(ConfirmedTermination::basis),
            Some(TerminationProofBasis::LeaderReapedGroupAbsent)
        );
    }

    // 4. Inconclusive probe then reap error -> both fail closed, third kill confirms.
    let spawned = runner.spawn(&spec);
    assert!(spawned.is_ok());
    if let Ok(mut h4) = spawned {
        assert!(
            matches!(h4.kill(), Err(ProcessError::IoFailed(ref d)) if d.contains("inconclusive"))
        );
        assert!(
            matches!(h4.kill(), Err(ProcessError::IoFailed(ref d)) if d.contains("reap io err"))
        );
        assert_eq!(h4.kill(), Ok(()));
        assert!(h4.poll_stop_status().is_confirmed());
    }

    // 5. Abort retry exhaustion during run_with_stop_handle -> Unconfirmed + retained handle.
    let exhausted =
        runner.run_with_stop_handle(&spec, Some(CliTimeoutSecs::const_new::<1>()), Some(5), None);
    assert!(matches!(
        exhausted,
        Err(ProcessFailure::Unconfirmed {
            error: ProcessError::UnconfirmedTermination(_),
            stop_handle: Some(_),
        })
    ));

    // 6. Stream init failure with unconfirmed cleanup -> Unconfirmed + retained handle.
    let init_fail =
        runner.spawn_with_stop_handle(&spec, Some(CliTimeoutSecs::const_new::<1>()), None);
    assert!(matches!(
        init_fail,
        Err(ProcessFailure::Unconfirmed {
            error: ProcessError::UnconfirmedTermination(ref d),
            stop_handle: Some(_),
        }) if d.contains("thread spawn limit")
    ));
}

#[derive(Debug, Default)]
struct Acli21CgroupState {
    leaves: std::collections::BTreeMap<std::path::PathBuf, Vec<core::num::NonZeroU32>>,
    kill_writes: usize,
}

#[derive(Debug, Clone)]
struct Acli21CgroupFs {
    state: Arc<Mutex<Acli21CgroupState>>,
}

impl Acli21CgroupFs {
    fn new() -> Self {
        Self { state: Arc::new(Mutex::new(Acli21CgroupState::default())) }
    }
}

impl CgroupV2Fs for Acli21CgroupFs {
    fn create_leaf_dir(&self, leaf_dir: &std::path::Path) -> std::io::Result<()> {
        let mut guard =
            self.state.lock().map_err(|_| std::io::Error::other("acli21 cgroup lock poisoned"))?;
        drop(guard.leaves.insert(leaf_dir.to_path_buf(), Vec::new()));
        Ok(())
    }

    fn remove_leaf_dir(&self, leaf_dir: &std::path::Path) -> std::io::Result<()> {
        let mut guard =
            self.state.lock().map_err(|_| std::io::Error::other("acli21 cgroup lock poisoned"))?;
        drop(guard.leaves.remove(leaf_dir));
        Ok(())
    }

    fn control_file_exists(&self, _leaf_dir: &std::path::Path, _file: CgroupControlFile) -> bool {
        true
    }

    fn write_control_file(
        &self,
        leaf_dir: &std::path::Path,
        file: CgroupControlFile,
        bytes: &[u8],
    ) -> std::io::Result<()> {
        let mut guard =
            self.state.lock().map_err(|_| std::io::Error::other("acli21 cgroup lock poisoned"))?;
        let Some(pids) = guard.leaves.get_mut(leaf_dir) else {
            return Err(std::io::Error::new(std::io::ErrorKind::NotFound, "missing leaf"));
        };
        match file {
            CgroupControlFile::Procs => {
                let text = core::str::from_utf8(bytes)
                    .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
                let pid = text
                    .trim()
                    .parse::<core::num::NonZeroU32>()
                    .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidInput, err))?;
                pids.push(pid);
                Ok(())
            }
            CgroupControlFile::Kill => {
                pids.clear();
                guard.kill_writes += 1;
                Ok(())
            }
        }
    }

    fn read_control_file(
        &self,
        leaf_dir: &std::path::Path,
        file: CgroupControlFile,
    ) -> std::io::Result<String> {
        let guard =
            self.state.lock().map_err(|_| std::io::Error::other("acli21 cgroup lock poisoned"))?;
        match file {
            CgroupControlFile::Procs => {
                let pids = guard.leaves.get(leaf_dir).cloned().unwrap_or_default();
                Ok(pids.iter().map(|p| p.get().to_string()).collect::<Vec<_>>().join("\n"))
            }
            CgroupControlFile::Kill => Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "cgroup.kill is write-only",
            )),
        }
    }
}

struct Acli21CgroupChild {
    leaf: Option<CgroupV2Leaf<Acli21CgroupFs>>,
    reaped: bool,
    exited_once: bool,
}

impl ManagedChildPort for Acli21CgroupChild {
    fn poll_leader_state(&mut self) -> std::io::Result<LeaderPollStatus> {
        if self.exited_once {
            Ok(LeaderPollStatus::ExitedUnreaped)
        } else {
            Ok(LeaderPollStatus::Running)
        }
    }

    fn try_wait_exit(&mut self) -> std::io::Result<Option<ProcessExit>> {
        self.reaped = true;
        Ok(Some(ProcessExit::SUCCESS))
    }

    fn kill_process_group(&mut self) -> std::io::Result<GroupKillOutcome> {
        if let Some(leaf) = self.leaf.as_mut() {
            leaf.kill_cgroup().map_err(symbiote_adapter_cli::CgroupV2Error::into_io_error)?;
        }
        Ok(GroupKillOutcome::Signaled)
    }

    fn kill_direct_child(&mut self) -> std::io::Result<()> {
        Ok(())
    }

    fn probe_group_stopped(&mut self) -> std::io::Result<GroupProbeStatus> {
        if let Some(leaf) = self.leaf.as_ref() {
            let state =
                leaf.probe_empty().map_err(symbiote_adapter_cli::CgroupV2Error::into_io_error)?;
            return Ok(match state {
                CgroupProcsState::Empty => GroupProbeStatus::NoLiveMembers,
                CgroupProcsState::Populated => GroupProbeStatus::LiveMembersRemain,
            });
        }
        Ok(GroupProbeStatus::NoLiveMembers)
    }

    fn adopt_orphan_on_drop(&self) -> bool {
        false
    }

    fn containment_tier(&self) -> ContainmentTier {
        self.leaf.as_ref().map_or(ContainmentTier::ProcessGroupOnly, CgroupV2Leaf::containment_tier)
    }

    fn finalize_containment(&mut self) -> std::io::Result<()> {
        if let Some(leaf) = self.leaf.as_mut() {
            leaf.cleanup_leaf().map_err(symbiote_adapter_cli::CgroupV2Error::into_io_error)?;
        }
        Ok(())
    }
}

struct Acli21Control {
    root: CgroupV2Root,
    fs: Acli21CgroupFs,
    seq: u64,
    exited_once: bool,
}

impl ProcessControlPort for Acli21Control {
    type Child = Acli21CgroupChild;

    fn containment_tier(&self) -> ContainmentTier {
        if is_delegated_cgroup_v2_root_ready(&self.root, &self.fs) {
            ContainmentTier::FullContainment
        } else {
            ContainmentTier::ProcessGroupOnly
        }
    }

    fn spawn_child(
        &mut self,
        _spec: &CommandSpec,
        _env_policy: &ChildEnvPolicy,
    ) -> std::io::Result<Self::Child> {
        let Some(pid) = core::num::NonZeroU32::new(4000) else {
            return Err(std::io::Error::other("invalid pid"));
        };
        let name = CgroupLeafName::for_spawn(pid, self.seq);
        self.seq += 1;
        let mut leaf = CgroupV2Leaf::prepare(&self.root, &name, self.fs.clone())
            .map_err(symbiote_adapter_cli::CgroupV2Error::into_io_error)?;
        leaf.attach_pre_exec_pid(pid)
            .map_err(symbiote_adapter_cli::CgroupV2Error::into_io_error)?;
        if let Ok(mut guard) = self.fs.state.lock()
            && let Some(pids) = guard.leaves.get_mut(leaf.leaf_dir())
            && let Some(setsid_pid) = core::num::NonZeroU32::new(4001)
        {
            pids.push(setsid_pid);
        }
        Ok(Acli21CgroupChild { leaf: Some(leaf), reaped: false, exited_once: self.exited_once })
    }

    fn start_stdin(
        &mut self,
        _child: &mut Self::Child,
        _stdin: &CommandStdin,
    ) -> std::io::Result<Option<ChildStdinStream>> {
        Ok(None)
    }

    fn start_stdout(
        &mut self,
        _child: &mut Self::Child,
    ) -> std::io::Result<Option<ChildOutputStream>> {
        Ok(Some(ChildOutputStream::ready(b"contained-ok".to_vec())))
    }

    fn start_stderr(
        &mut self,
        _child: &mut Self::Child,
    ) -> std::io::Result<Option<ChildOutputStream>> {
        Ok(Some(ChildOutputStream::ready(Vec::new())))
    }
}

/// Bound to `spec/features/adapter-cli.feature` (`@ACLI-21`).
#[test]
fn acli_21_delegated_cgroup_v2_proves_full_containment_while_fallback_stays_honest() {
    let Ok(root) = CgroupV2Root::try_new("/sys/fs/cgroup/symbiote") else {
        return;
    };
    let Ok(program) = ProgramName::from_str("contained-cli") else {
        return;
    };
    let spec = CommandSpec {
        program,
        args: CommandArgs::empty(),
        stdin: CommandStdin::empty(),
        working_dir: None,
    };

    // 1. Delegated cgroup v2 termination proves CgroupV2Empty + FullContainment + Contained.
    let fs = Acli21CgroupFs::new();
    let control = Acli21Control { root: root.clone(), fs: fs.clone(), seq: 0, exited_once: false };
    let mut runner = StdProcessRunner::with_clock_control_and_timeout(
        Arc::new(ManualClock::new()),
        control,
        CliTimeoutSecs::const_new::<5>(),
    );
    assert_eq!(runner.containment_tier(), ContainmentTier::FullContainment);

    let spawned = runner.spawn(&spec);
    assert!(spawned.is_ok());
    if let Ok(mut handle) = spawned {
        assert_eq!(handle.kill(), Ok(()));
        let status = handle.poll_stop_status();
        let witness = status.termination();
        assert_eq!(
            witness.map(ConfirmedTermination::basis),
            Some(TerminationProofBasis::CgroupV2Empty)
        );
        assert_eq!(
            witness.map(ConfirmedTermination::containment_tier),
            Some(ContainmentTier::FullContainment)
        );
        assert_eq!(
            witness.map(ConfirmedTermination::escape_status),
            Some(SessionEscapeStatus::Contained)
        );
        assert_eq!(witness.map(ConfirmedTermination::guarantees_full_tree_containment), Some(true));
    }
    if let Ok(guard) = fs.state.lock() {
        assert_eq!(guard.kill_writes, 1);
        assert!(guard.leaves.is_empty());
    }

    // 2. Completing process under FullContainment surfaces FullContainment on ProcessOutput.
    let fs_done = Acli21CgroupFs::new();
    let control_done = Acli21Control { root, fs: fs_done, seq: 10, exited_once: true };
    let mut done_runner = StdProcessRunner::with_clock_control_and_timeout(
        Arc::new(ManualClock::new()),
        control_done,
        CliTimeoutSecs::const_new::<5>(),
    );
    let out = done_runner.run(&spec);
    assert!(out.is_ok());
    if let Ok(output) = out {
        assert_eq!(output.exit, ProcessExit::SUCCESS);
        assert_eq!(output.stdout, "contained-ok");
        assert_eq!(output.stderr, "");
        assert_eq!(output.stdin_delivery, StdinDeliveryState::NotProvided);
        assert_eq!(output.containment_tier(), ContainmentTier::FullContainment);
    }

    // 3. ProcessGroupOnly fallback never claims Contained.
    assert!(!ContainmentTier::ProcessGroupOnly.guarantees_full_tree_containment());
    assert!(
        !ContainmentTier::ProcessGroupOnly.permits_escape_status(SessionEscapeStatus::Contained)
    );
    assert_eq!(
        ContainmentTier::ProcessGroupOnly.resolve_escape_status(SessionEscapeStatus::Contained),
        (ContainmentTier::ProcessGroupOnly, SessionEscapeStatus::UnverifiedProcessGroupOnly)
    );
    assert_eq!(
        ContainmentTier::ProcessGroupOnly
            .resolve_escape_status(SessionEscapeStatus::EscapeDetected),
        (ContainmentTier::ProcessGroupOnly, SessionEscapeStatus::EscapeDetected)
    );
}

/// A probe that cannot run counts as alive, so it can never hide a survivor.
#[cfg(unix)]
fn process_is_alive(pid: u32) -> bool {
    let target = pid.to_string();
    std::process::Command::new("/bin/kill")
        .env_clear()
        .args(["-0", "--", &target])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map_or(true, |status| status.success())
}

/// Wait until `pid` is gone. A killed orphan stays visible until init reaps it.
#[cfg(unix)]
fn wait_until_gone(pid: u32) -> bool {
    let deadline = Instant::now() + Duration::from_secs(3);
    while process_is_alive(pid) && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    !process_is_alive(pid)
}

/// Removing the directory removes the PID files, and each grandchild exits by
/// itself once its file is gone. No test signals a remembered PID, which another
/// process could have reused.
#[cfg(unix)]
struct SetsidTestCleanupGuard {
    dir: std::path::PathBuf,
    same_group_pid_file: std::path::PathBuf,
    escaped_pid_file: std::path::PathBuf,
}

#[cfg(unix)]
impl Drop for SetsidTestCleanupGuard {
    fn drop(&mut self) {
        drop(std::fs::remove_dir_all(&self.dir));
    }
}

#[cfg(unix)]
fn wait_for_pid_file(path: &std::path::Path, timeout: Duration) -> Option<u32> {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Ok(text) = std::fs::read_to_string(path)
            && let Ok(pid) = text.trim().parse::<u32>()
            && pid > 0
        {
            return Some(pid);
        }
        thread::sleep(Duration::from_millis(10));
    }
    None
}

/// Child that forks a same-group grandchild and a `setsid()` grandchild. Each
/// writes its PID to the file named by its argument; each exits by
/// itself when that file is gone or after 15 seconds.
#[cfg(unix)]
const SETSID_FAMILY_SCRIPT: &str = r#"
use strict;
use warnings;
use POSIX qw(setsid);
my ($same_file, $esc_file) = @ARGV;
my $wait_while = sub { for (1 .. 1500) { last unless -e $_[0]; select undef, undef, undef, 0.01; } };
my $write_atomic = sub {
    my ($path, $pid) = @_;
    my $tmp = "$path.tmp";
    open my $fh, '>', $tmp or die $!;
    print {$fh} "$pid\n";
    close $fh;
    rename $tmp, $path or die $!;
};
my $p1 = fork();
die unless defined $p1;
if ($p1 == 0) {
    open STDIN, '<', '/dev/null';
    open STDOUT, '>', '/dev/null';
    open STDERR, '>', '/dev/null';
    $write_atomic->($same_file, $$);
    $wait_while->($same_file);
    exit 0;
}
my $p2 = fork();
die unless defined $p2;
if ($p2 == 0) {
    setsid() or die $!;
    open STDIN, '<', '/dev/null';
    open STDOUT, '>', '/dev/null';
    open STDERR, '>', '/dev/null';
    $write_atomic->($esc_file, $$);
    $wait_while->($esc_file);
    exit 0;
}
sleep 15;
"#;

/// Run [`SETSID_FAMILY_SCRIPT`] under `runner`, kill it once both grandchildren
/// are ready, and return the stop witness with the same-group and escaped PIDs.
#[cfg(unix)]
fn kill_setsid_family(
    runner: &mut StdProcessRunner,
    label: &str,
) -> Option<(SetsidTestCleanupGuard, ConfirmedTermination, u32, u32)> {
    let dir = std::env::temp_dir().join(format!(
        "symbiote-{label}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    ));
    std::fs::create_dir(&dir).ok()?;
    let guard = SetsidTestCleanupGuard {
        same_group_pid_file: dir.join("same_group.pid"),
        escaped_pid_file: dir.join("escaped.pid"),
        dir,
    };
    let spec = CommandSpec {
        program: ProgramName::from_str("/usr/bin/perl").ok()?,
        args: CommandArgs::try_new(vec![
            "-e".to_owned(),
            SETSID_FAMILY_SCRIPT.to_owned(),
            guard.same_group_pid_file.to_string_lossy().into_owned(),
            guard.escaped_pid_file.to_string_lossy().into_owned(),
        ])
        .ok()?,
        stdin: CommandStdin::empty(),
        working_dir: None,
    };
    let mut handle = runner.spawn(&spec).ok()?;
    let same_pid = wait_for_pid_file(&guard.same_group_pid_file, Duration::from_secs(5))?;
    let esc_pid = wait_for_pid_file(&guard.escaped_pid_file, Duration::from_secs(5))?;
    assert!(process_is_alive(same_pid));
    assert!(process_is_alive(esc_pid));
    assert_eq!(handle.kill(), Ok(()));
    let witness = handle.poll_stop_status().termination()?;
    Some((guard, witness, same_pid, esc_pid))
}

/// Bound to `spec/features/adapter-cli.feature` (`@ACLI-22`).
#[cfg(unix)]
#[test]
fn acli_22_real_unix_setsid_escape_reports_process_group_only_without_leaking() {
    let mut runner = StdProcessRunner::new().with_timeout(CliTimeoutSecs::const_new::<10>());
    assert_eq!(runner.control(), &OsProcessControl::new());
    assert_eq!(runner.containment_tier(), ContainmentTier::ProcessGroupOnly);

    let killed = kill_setsid_family(&mut runner, "acli22-setsid");
    assert!(killed.is_some(), "setsid test family did not start and stop");
    let Some((cleanup_guard, witness, same_pid, esc_pid)) = killed else {
        return;
    };
    assert_eq!(witness.containment_tier(), ContainmentTier::ProcessGroupOnly);
    assert!(!witness.guarantees_full_tree_containment());
    assert_eq!(witness.escape_status(), SessionEscapeStatus::UnverifiedProcessGroupOnly);

    // Same-group grandchild was terminated cleanly by process-group SIGKILL.
    assert!(!process_is_alive(same_pid), "same-group grandchild must be terminated");

    // The setsid()-escaping grandchild left the managed process group; verify
    // it survived process-group kill, then let it exit.
    assert!(
        process_is_alive(esc_pid),
        "setsid grandchild should survive process-group-only kill on macOS / non-cgroup Linux"
    );
    drop(cleanup_guard);
    assert!(wait_until_gone(esc_pid), "escaped grandchild must exit once its PID file is gone");
}

/// Bound to `spec/features/adapter-cli.feature` (`@ACLI-22`).
#[cfg(unix)]
#[test]
fn acli_22_detected_containment_kills_setsid_descendant_or_reports_process_group_only() {
    let _tier = check_detected_containment();
}

/// Bound to `spec/features/adapter-cli.feature` (`@ACLI-22`).
///
/// Run under a delegated Linux cgroup v2 directory with `cgroup.kill`:
/// `systemd-run --user --scope cargo test -p symbiote-adapter-cli --test adapter_cli_scenarios -- --ignored acli_22_delegated_linux_host`.
#[cfg(target_os = "linux")]
#[test]
#[ignore = "needs a delegated Linux cgroup v2 directory with cgroup.kill"]
fn acli_22_delegated_linux_host_requires_full_containment() {
    assert_eq!(check_detected_containment(), Some(ContainmentTier::FullContainment));
}

#[cfg(unix)]
fn check_detected_containment() -> Option<ContainmentTier> {
    let mut runner =
        StdProcessRunner::with_detected_containment(symbiote_runtime::SystemClock::new())
            .with_timeout(CliTimeoutSecs::const_new::<10>());
    let tier = runner.containment_tier();
    if cfg!(not(target_os = "linux")) {
        assert_eq!(tier, ContainmentTier::ProcessGroupOnly);
    }

    let killed = kill_setsid_family(&mut runner, "acli22-detected");
    assert!(killed.is_some(), "setsid test family did not start and stop");
    let (_cleanup_guard, witness, same_pid, esc_pid) = killed?;
    assert_eq!(witness.containment_tier(), tier);
    assert!(wait_until_gone(same_pid), "same-group grandchild survived");
    match tier {
        ContainmentTier::FullContainment => {
            assert!(wait_until_gone(esc_pid), "setsid grandchild survived cgroup.kill");
            assert_eq!(witness.escape_status(), SessionEscapeStatus::Contained);
        }
        ContainmentTier::ProcessGroupOnly => {
            assert_eq!(witness.escape_status(), SessionEscapeStatus::UnverifiedProcessGroupOnly);
        }
    }
    Some(tier)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SpawnAttachEvent {
    ChildSpawned,
    PreAttachSetsidEscaped,
    PostSpawnAttached,
    CgroupKilled,
    LeafCleanedUp,
}

struct Acli23PostSpawnChild {
    leaf: CgroupV2Leaf<Acli21CgroupFs>,
    events: Arc<Mutex<Vec<SpawnAttachEvent>>>,
    escaped_outside_leaf: bool,
}

impl ManagedChildPort for Acli23PostSpawnChild {
    fn poll_leader_state(&mut self) -> std::io::Result<LeaderPollStatus> {
        Ok(LeaderPollStatus::Running)
    }

    fn try_wait_exit(&mut self) -> std::io::Result<Option<ProcessExit>> {
        Ok(Some(ProcessExit::Signaled))
    }

    fn kill_process_group(&mut self) -> std::io::Result<GroupKillOutcome> {
        self.leaf.kill_cgroup().map_err(symbiote_adapter_cli::CgroupV2Error::into_io_error)?;
        if let Ok(mut log) = self.events.lock() {
            log.push(SpawnAttachEvent::CgroupKilled);
        }
        Ok(GroupKillOutcome::Signaled)
    }

    fn kill_direct_child(&mut self) -> std::io::Result<()> {
        Ok(())
    }

    fn probe_group_stopped(&mut self) -> std::io::Result<GroupProbeStatus> {
        match self.leaf.probe_empty().map_err(symbiote_adapter_cli::CgroupV2Error::into_io_error)? {
            CgroupProcsState::Empty => Ok(GroupProbeStatus::NoLiveMembers),
            CgroupProcsState::Populated => Ok(GroupProbeStatus::LiveMembersRemain),
        }
    }

    fn adopt_orphan_on_drop(&self) -> bool {
        false
    }

    fn containment_tier(&self) -> ContainmentTier {
        self.leaf.containment_tier()
    }

    fn session_escape_status(&self) -> SessionEscapeStatus {
        if self.escaped_outside_leaf {
            SessionEscapeStatus::EscapeDetected
        } else {
            SessionEscapeStatus::UnverifiedProcessGroupOnly
        }
    }

    fn finalize_containment(&mut self) -> std::io::Result<()> {
        self.leaf.cleanup_leaf().map_err(symbiote_adapter_cli::CgroupV2Error::into_io_error)?;
        if let Ok(mut log) = self.events.lock() {
            log.push(SpawnAttachEvent::LeafCleanedUp);
        }
        Ok(())
    }
}

struct Acli23PostSpawnControl {
    root: CgroupV2Root,
    fs: Acli21CgroupFs,
    events: Arc<Mutex<Vec<SpawnAttachEvent>>>,
    seq: u64,
}

impl ProcessControlPort for Acli23PostSpawnControl {
    type Child = Acli23PostSpawnChild;

    fn containment_tier(&self) -> ContainmentTier {
        ContainmentTier::ProcessGroupOnly
    }

    fn spawn_child(
        &mut self,
        _spec: &CommandSpec,
        _env_policy: &ChildEnvPolicy,
    ) -> std::io::Result<Self::Child> {
        let Some(pid) = core::num::NonZeroU32::new(5000) else {
            return Err(std::io::Error::other("invalid pid"));
        };
        let name = CgroupLeafName::for_spawn(pid, self.seq);
        self.seq += 1;
        let mut leaf = CgroupV2Leaf::prepare(&self.root, &name, self.fs.clone())
            .map_err(symbiote_adapter_cli::CgroupV2Error::into_io_error)?;

        // Deterministic spawn-to-attach ordering race:
        // 1. Child spawns before cgroup attachment.
        // 2. Child forks a setsid() descendant outside the leaf before attach_pid runs.
        // 3. Parent migrates only the leader PID via post-spawn attach_pid.
        if let Ok(mut log) = self.events.lock() {
            log.push(SpawnAttachEvent::ChildSpawned);
            log.push(SpawnAttachEvent::PreAttachSetsidEscaped);
        }
        leaf.attach_pid(pid).map_err(symbiote_adapter_cli::CgroupV2Error::into_io_error)?;
        if let Ok(mut log) = self.events.lock() {
            log.push(SpawnAttachEvent::PostSpawnAttached);
        }

        assert_eq!(
            leaf.attachment_timing(),
            symbiote_adapter_cli::CgroupAttachmentTiming::PostSpawn
        );
        assert_eq!(leaf.containment_tier(), ContainmentTier::ProcessGroupOnly);

        Ok(Acli23PostSpawnChild {
            leaf,
            events: Arc::clone(&self.events),
            escaped_outside_leaf: true,
        })
    }

    fn start_stdin(
        &mut self,
        _child: &mut Self::Child,
        _stdin: &CommandStdin,
    ) -> std::io::Result<Option<ChildStdinStream>> {
        Ok(None)
    }

    fn start_stdout(
        &mut self,
        _child: &mut Self::Child,
    ) -> std::io::Result<Option<ChildOutputStream>> {
        Ok(Some(ChildOutputStream::ready(Vec::new())))
    }

    fn start_stderr(
        &mut self,
        _child: &mut Self::Child,
    ) -> std::io::Result<Option<ChildOutputStream>> {
        Ok(Some(ChildOutputStream::ready(Vec::new())))
    }
}

/// Bound to `spec/features/adapter-cli.feature` (`@ACLI-23`).
#[test]
fn acli_23_post_spawn_cgroup_attachment_never_claims_full_containment() {
    let Ok(root) = CgroupV2Root::try_new("/sys/fs/cgroup/symbiote") else {
        return;
    };
    let Ok(program) = ProgramName::from_str("post-spawn-cli") else {
        return;
    };
    let spec = CommandSpec {
        program,
        args: CommandArgs::empty(),
        stdin: CommandStdin::empty(),
        working_dir: None,
    };

    // OsProcessControl never claims FullContainment for a cgroup root that does not exist.
    let os_with_root = OsProcessControl::with_cgroup_v2_root(root.clone());
    assert_eq!(os_with_root.containment_tier(), ContainmentTier::ProcessGroupOnly);

    let fs = Acli21CgroupFs::new();
    let events = Arc::new(Mutex::new(Vec::new()));
    let control =
        Acli23PostSpawnControl { root, fs: fs.clone(), events: Arc::clone(&events), seq: 0 };
    let mut runner = StdProcessRunner::with_clock_control_and_timeout(
        Arc::new(ManualClock::new()),
        control,
        CliTimeoutSecs::const_new::<5>(),
    );
    assert_eq!(runner.containment_tier(), ContainmentTier::ProcessGroupOnly);

    let spawned = runner.spawn(&spec);
    assert!(spawned.is_ok());
    if let Ok(mut handle) = spawned {
        assert_eq!(handle.kill(), Ok(()));
        let status = handle.poll_stop_status();
        let witness = status.termination();
        assert_eq!(
            witness.map(ConfirmedTermination::basis),
            Some(TerminationProofBasis::LeaderAndGroupReaped)
        );
        assert_eq!(
            witness.map(ConfirmedTermination::containment_tier),
            Some(ContainmentTier::ProcessGroupOnly)
        );
        assert_eq!(
            witness.map(ConfirmedTermination::escape_status),
            Some(SessionEscapeStatus::EscapeDetected)
        );
        assert_eq!(
            witness.map(ConfirmedTermination::guarantees_full_tree_containment),
            Some(false)
        );
    }

    if let Ok(guard) = fs.state.lock() {
        assert_eq!(guard.kill_writes, 1);
        assert!(guard.leaves.is_empty());
    }
    if let Ok(log) = events.lock() {
        assert_eq!(
            *log,
            vec![
                SpawnAttachEvent::ChildSpawned,
                SpawnAttachEvent::PreAttachSetsidEscaped,
                SpawnAttachEvent::PostSpawnAttached,
                SpawnAttachEvent::CgroupKilled,
                SpawnAttachEvent::LeafCleanedUp,
            ]
        );
    }
}

#[derive(Clone)]
struct Acli24LiveBytesHandle {
    observed_bytes: std::sync::Arc<std::sync::Mutex<u64>>,
    ready_output: std::sync::Arc<std::sync::Mutex<Option<ProcessOutput>>>,
    killed: std::sync::Arc<std::sync::Mutex<bool>>,
}

impl SpawnedProcess for Acli24LiveBytesHandle {
    fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
        Ok(self.ready_output.lock().ok().and_then(|mut g| g.take()))
    }

    fn kill(&mut self) -> Result<(), ProcessError> {
        if let Ok(mut guard) = self.killed.lock() {
            *guard = true;
        }
        Ok(())
    }

    fn observed_output_bytes(&self) -> u64 {
        self.observed_bytes.lock().map_or(0, |g| *g)
    }
}

struct Acli24ScriptedLiveSpawner {
    handles: std::collections::VecDeque<Acli24LiveBytesHandle>,
    seen_specs: Vec<CommandSpec>,
    seen_policies: Vec<symbiote_adapter_cli::ChildEnvPolicy>,
}

impl ProcessSpawner for Acli24ScriptedLiveSpawner {
    type Handle = Acli24LiveBytesHandle;

    fn spawn(&mut self, spec: &CommandSpec) -> Result<Self::Handle, ProcessError> {
        self.seen_specs.push(spec.clone());
        self.handles.pop_front().ok_or(ProcessError::NoScriptedResponse)
    }

    fn spawn_with_env_policy(
        &mut self,
        spec: &CommandSpec,
        env_policy: &symbiote_adapter_cli::ChildEnvPolicy,
        _timeout: Option<CliTimeoutSecs>,
        _budget_ms: Option<u64>,
    ) -> Result<Self::Handle, symbiote_adapter_cli::ProcessFailure> {
        self.seen_policies.push(env_policy.clone());
        self.spawn(spec).map_err(symbiote_adapter_cli::ProcessFailure::from_error)
    }
}

#[cfg(unix)]
fn assert_acli_24_os_build_cache_env(shared_dir: &symbiote_adapter_cli::WorkingDir) -> Option<()> {
    use symbiote_adapter_cli::{
        ChildEnvPolicy, CommandArgs, CommandSpec, CommandStdin, ProcessRunner as _, ProgramName,
        SharedBuildCacheMode, StdProcessRunner,
    };

    let mut os_runner = StdProcessRunner::new();
    let env_spec = CommandSpec {
        program: ProgramName::try_new("/usr/bin/env").ok()?,
        args: CommandArgs::empty(),
        stdin: CommandStdin::empty(),
        working_dir: None,
    };
    let sccache_policy = ChildEnvPolicy::minimal().with_build_cache(SharedBuildCacheMode::Sccache);
    let out =
        os_runner.run_with_env_policy(&env_spec, &sccache_policy, None, None, None).ok()??;
    assert!(out.stdout.lines().any(|line| line == "RUSTC_WRAPPER=sccache"));
    assert!(!out.stdout.lines().any(|line| line.starts_with("OPENAI_API_KEY=")));

    let target_policy = ChildEnvPolicy::minimal()
        .with_build_cache(SharedBuildCacheMode::SharedTargetDir(shared_dir.clone()));
    let out2 =
        os_runner.run_with_env_policy(&env_spec, &target_policy, None, None, None).ok()??;
    let expected = format!("CARGO_TARGET_DIR={}", shared_dir.as_str());
    assert!(out2.stdout.lines().any(|line| line == expected));
    Some(())
}

fn acli_24_dispatch_job(job_id: JobId) -> DispatchedJob<String> {
    DispatchedJob {
        job_id,
        scope: ROOT_SCOPE_ID,
        transition: TransitionId::const_new::<1>(),
        input: EffectiveInput::new(CapabilityId::const_new::<1>(), Context::empty()),
        deadline_epoch_ms: None,
    }
}

// @ACLI-24
#[test]
fn acli_24_liveness_timeout_and_shared_build_cache() {
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};
    use symbiote_adapter_cli::{
        CliFailureClass, CliProviderConfig, CliTimeoutSecs, ConcurrentCliWorkerPort,
        LivenessTimeoutSecs, ProcessExit, ProcessOutput, SharedBuildCacheMode, WorkingDir,
    };
    use symbiote_runtime::{ManualClock, SteeringGuidance, WorkerPort as _, WorkerReport};

    let checked = (|| -> Option<()> {
        let active_bytes = Arc::new(Mutex::new(0u64));
        let active_out = Arc::new(Mutex::new(None));
        let active_killed = Arc::new(Mutex::new(false));
        let stalled_killed = Arc::new(Mutex::new(false));
        let spawner = Acli24ScriptedLiveSpawner {
            handles: VecDeque::from([
                Acli24LiveBytesHandle {
                    observed_bytes: Arc::clone(&active_bytes),
                    ready_output: Arc::clone(&active_out),
                    killed: Arc::clone(&active_killed),
                },
                Acli24LiveBytesHandle {
                    observed_bytes: Arc::new(Mutex::new(0u64)),
                    ready_output: Arc::new(Mutex::new(None)),
                    killed: Arc::clone(&stalled_killed),
                },
            ]),
            seen_specs: Vec::new(),
            seen_policies: Vec::new(),
        };

        let shared_dir = WorkingDir::try_new("/tmp/symbiote-shared-target".to_owned()).ok()?;
        let config = CliProviderConfig::agy()
            .with_timeout_secs(CliTimeoutSecs::const_new::<10>())
            .with_liveness_timeout_secs(Some(LivenessTimeoutSecs::const_new::<2>()))
            .with_build_cache(SharedBuildCacheMode::SharedTargetDir(shared_dir.clone()));
        let mut worker =
            ConcurrentCliWorkerPort::with_clock(config, spawner, ManualClock::new(), Vec::new());

        let j1 = JobId::const_new::<1>();
        let hint = SteeringGuidance::try_new("keep builds cached".to_owned()).ok()?;
        let provenance = worker
            .steered_producer_provenance(&acli_24_dispatch_job(j1), core::slice::from_ref(&hint));
        worker.dispatch_with_guidance(acli_24_dispatch_job(j1), &[hint]).ok()?;
        assert_eq!(worker.poll_report(), Some(WorkerReport::Started { job: j1 }));
        assert!(
            worker.spawner().seen_specs[0].args.iter().any(|a| a.contains("keep builds cached"))
        );
        let sent = worker.spawner().seen_specs[0]
            .args
            .iter()
            .find_map(|arg| arg.strip_prefix("--print="))?;
        assert!(matches!(
            provenance,
            symbiote_runtime::ProducerProvenance::Recorded(recorded)
                if recorded.prompt() == sent.as_bytes()
        ));
        assert_eq!(
            worker.spawner().seen_policies[0].build_cache().injected_env_var(),
            Some(("CARGO_TARGET_DIR", shared_dir.as_str()))
        );

        let _ = worker.clock().advance_millis(1_500);
        if let Ok(mut g) = active_bytes.lock() {
            *g = 128;
        }
        assert_eq!(worker.poll_report(), None);
        let _ = worker.clock().advance_millis(1_500);
        assert!(worker.record_job_heartbeat(j1));
        assert_eq!(worker.poll_report(), None);
        let _ = worker.clock().advance_millis(1_500);
        let active_telem = worker.active_job_telemetry();
        assert_eq!(active_telem.len(), 1);
        assert_eq!(
            (active_telem[0].elapsed_ms, active_telem[0].bytes_observed, active_telem[0].idle_ms),
            (4_500, 128, 1_500)
        );

        let ok_json = r#"{"status":"SUCCESS","response":"{\"outcome\":1,\"context_delta\":[\"active-ok\"],\"expansion\":null}"}"#;
        if let Ok(mut g) = active_out.lock() {
            *g = Some(ProcessOutput::new(ProcessExit::SUCCESS, ok_json, ""));
        }
        assert!(
            matches!(worker.poll_report(), Some(WorkerReport::Succeeded { job, .. }) if job == j1)
        );
        assert_eq!(active_killed.lock().ok().map(|g| *g), Some(false));
        assert!(worker.completed_job_telemetry(j1).is_some_and(|t| t.bytes_observed >= 128));

        let j2 = JobId::const_new::<2>();
        worker.dispatch(acli_24_dispatch_job(j2)).ok()?;
        assert_eq!(worker.poll_report(), Some(WorkerReport::Started { job: j2 }));
        let _ = worker.clock().advance_millis(2_000);
        assert_eq!(
            worker.poll_report(),
            Some(WorkerReport::Failed { job: j2, reason: FailureKind::TimedOut })
        );
        assert_eq!(stalled_killed.lock().ok().map(|g| *g), Some(true));
        let diag = worker.failure_diagnostic(j2)?;
        assert_eq!(diag.class(), CliFailureClass::LivenessTimedOut);
        assert!(diag.summary().contains("2s"));

        #[cfg(unix)]
        assert_acli_24_os_build_cache_env(&shared_dir)?;
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

/// Bound to `spec/features/adapter-cli.feature` (`@ACLI-06`).
#[test]
fn acli_06_extra_cli_arguments_cannot_override_symbiote_owned_settings() {
    use symbiote_adapter_cli::{CliArg, ExtraCliArgs, build_command_spec};

    let cli_arg_err = CliArg::try_new("secret\0arg".to_owned())
        .expect_err("NUL byte in CliArg::try_new must fail closed");
    assert!(!cli_arg_err.to_string().contains("secret"), "{cli_arg_err}");
    let extra_json_ok = serde_json::from_str::<ExtraCliArgs>(r#"["--flag=secretarg"]"#)
        .expect("NUL-free flag in JSON ExtraCliArgs must succeed");
    assert_eq!(extra_json_ok.len(), 1);
    assert_eq!(extra_json_ok[0].as_str(), "--flag=secretarg");
    let extra_json_err = serde_json::from_str::<ExtraCliArgs>(r#"["--flag=secret\u0000arg"]"#)
        .expect_err("NUL byte in JSON ExtraCliArgs must fail closed");
    assert!(!extra_json_err.to_string().contains("secret"), "{extra_json_err}");
    let try_err = CommandArgs::try_new(vec!["--ok".to_owned(), "secret\0arg".to_owned()])
        .expect_err("NUL byte in CommandArgs::try_new must fail closed");
    assert!(!try_err.to_string().contains("secret"), "{try_err}");
    let arr_err = CommandArgs::from_array(["--ok".to_owned(), "secret\0arg".to_owned()])
        .expect_err("NUL byte in CommandArgs::from_array must fail closed");
    assert!(!arr_err.to_string().contains("secret"), "{arr_err}");
    let json_err = serde_json::from_str::<CommandArgs>(r#"["secret\u0000arg"]"#)
        .expect_err("NUL byte in JSON CommandArgs must fail closed");
    assert!(!json_err.to_string().contains("secret"), "{json_err}");
    let prompt_nul_err =
        symbiote_provider_contract::PromptText::try_new("secret\0prompt".to_owned())
            .expect_err("NUL byte in PromptText must fail closed");
    assert!(!prompt_nul_err.to_string().contains("secret"), "{prompt_nul_err}");
    let prompt: symbiote_provider_contract::PromptText = "hi".parse().expect("prompt");
    let mut passed_on: Vec<Vec<String>> = Vec::new();
    for (mut config, extra) in [
        (CliProviderConfig::codex(), vec!["--model", "other-model"]),
        (CliProviderConfig::codex(), vec!["--sandbox", "danger-full-access"]),
        (CliProviderConfig::codex(), vec!["-s", "workspace-write"]),
        (CliProviderConfig::codex(), vec!["-c", "sandbox_mode=\"danger-full-access\""]),
        (CliProviderConfig::codex(), vec!["--dangerously-bypass-approvals-and-sandbox"]),
        (CliProviderConfig::codex(), vec!["--cd", "/elsewhere"]),
        (CliProviderConfig::agy(), vec!["--mode", "auto"]),
        (CliProviderConfig::agy(), vec!["--sandbox=false"]),
        (CliProviderConfig::agy(), vec!["--output-format", "text"]),
        (CliProviderConfig::agy(), vec!["--print=other prompt"]),
    ] {
        let args = extra.iter().map(|arg| arg.parse::<CliArg>().expect("arg")).collect();
        if let Ok(list) = ExtraCliArgs::try_new(args) {
            config.extra_args = list;
            let spec = build_command_spec(&config, &prompt).expect("spec");
            passed_on.push(
                spec.args
                    .iter()
                    .filter(|arg| !arg.starts_with('{'))
                    .map(|arg| arg.as_str().to_owned())
                    .collect(),
            );
        }
    }
    assert_eq!(passed_on, Vec::<Vec<String>>::new(), "passed on");
}

/// Bound to `spec/features/adapter-cli.feature` (`@ACLI-06`).
#[test]
fn acli_06_bounded_probe_helpers_require_validated_program_and_args() {
    use symbiote_adapter_cli::{CommandArgs, ProgramName};

    // NUL-bearing program names and arguments fail closed at construction before execution.
    let prog_err = ProgramName::try_new("/bin/pref\0suff".to_owned())
        .expect_err("NUL byte in ProgramName must fail closed");
    assert!(!prog_err.to_string().contains("pref"), "{prog_err}");
    assert!(!prog_err.to_string().contains("suff"), "{prog_err}");

    let args_err = CommandArgs::try_new(vec!["-c".to_owned(), "echo pref\0suff".to_owned()])
        .expect_err("NUL byte in CommandArgs must fail closed");
    assert!(args_err.to_string().contains("command argument 2"), "{args_err}");
    assert!(!args_err.to_string().contains("pref"), "{args_err}");
    assert!(!args_err.to_string().contains("suff"), "{args_err}");

    #[cfg(unix)]
    {
        use core::time::Duration;

        use symbiote_adapter_cli::{
            ProbeHelperError, probe_helper_exit_code, probe_helper_stdout, static_command_arg,
        };

        type ProbeExitFn =
            fn(&ProgramName, &CommandArgs, Duration) -> Result<Option<i32>, std::io::Error>;
        type ProbeStdoutResult = Result<(Option<i32>, String), ProbeHelperError>;
        type ProbeStdoutFn = fn(&ProgramName, &CommandArgs, Duration) -> ProbeStdoutResult;

        // Compile-time signature check: both helper probes accept only validated ProgramName and CommandArgs.
        let _: ProbeExitFn = probe_helper_exit_code;
        let _: ProbeStdoutFn = probe_helper_stdout;

        let args = CommandArgs::from_validated_array([
            static_command_arg!("-c"),
            static_command_arg!("printf ok"),
        ]);
        let exit = probe_helper_exit_code(&ProgramName::POSIX_SHELL, &args, Duration::from_secs(5))
            .expect("valid probe_helper_exit_code must run");
        assert_eq!(exit, Some(0));

        let (code, stdout) =
            probe_helper_stdout(&ProgramName::POSIX_SHELL, &args, Duration::from_secs(5))
                .expect("valid probe_helper_stdout must run");
        assert_eq!(code, Some(0));
        assert_eq!(stdout, "ok");
    }
}

#[test]
fn recorded_prompt_is_the_prompt_that_was_sent_after_a_catalog_change() {
    use symbiote_kernel::ArtifactDigest;
    use symbiote_runtime::{ManualClock, ProducerDescriptor, ProducerDescriptorLookup};

    let mut runner = FakeProcessRunner::new();
    for _ in 0..2 {
        runner.push_stdout(
            r#"{"status":"SUCCESS","structured_output":{"outcome":1,"context_delta":[],"expansion":null}}"#,
        );
    }
    let worker =
        CliWorkerPort::with_clock(CliProviderConfig::agy(), runner, ManualClock::new(), vec![]);
    let workflow = sequence(vec![CapabilityId::const_new::<1>(), CapabilityId::const_new::<2>()])
        .expect("workflow");
    let mut coord = Coordinator::new(
        InMemoryEventLogStore::new(),
        InMemoryPatternCatalog::new(),
        worker,
        DeterministicEnv::new(),
        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
        ContextStore::new(),
    );
    let tag = GuardTag::const_new::<1>();
    let started = coord.start_session(SessionId::const_new::<1>(), workflow, Context::empty(), tag);
    assert!(started.is_ok());
    for _ in 0..8 {
        if coord.worker().pending_count() == 1 {
            break;
        }
        drop(coord.tick().expect("tick"));
    }
    assert_eq!(coord.worker().pending_count(), 1);

    coord.worker_mut().set_catalog_ids(vec!["core/late".parse().expect("id")]);

    let done = (0..32).any(|_| matches!(coord.tick(), Ok(TickOutcome::Completed(_))));
    assert!(done);
    let prompt = |spec: &symbiote_adapter_cli::CommandSpec| {
        spec.args.iter().find_map(|arg| arg.strip_prefix("--print=")).expect("prompt").to_owned()
    };
    let recorded = coord.worker().runner().recorded();
    let prompts: Vec<String> = recorded.iter().map(prompt).collect();
    assert_eq!(prompts.len(), 2);
    assert!(!prompts[0].contains("core/late"), "{}", prompts[0]);
    assert!(prompts[1].contains("core/late"), "{}", prompts[1]);
    for (job, prompt) in [JobId::const_new::<1>(), JobId::const_new::<2>()].iter().zip(&prompts) {
        let sent = ArtifactDigest::from_bytes(prompt.as_bytes()).expect("digest");
        let record = coord.view().job(*job).expect("job");
        let descriptor = record.producer_descriptor_id.as_ref().expect("descriptor");
        let lookup = ProducerDescriptor::load_from(coord.artifacts(), descriptor);
        assert!(
            matches!(&lookup, ProducerDescriptorLookup::Available(found) if found.prompt_digest() == Some(&sent)),
            "{lookup:?} is not the prompt that was sent, {sent:?}"
        );
    }
}

#[test]
fn recorded_prompt_is_the_prompt_that_was_sent_with_guidance() {
    use symbiote_kernel::ArtifactDigest;
    use symbiote_runtime::{ProducerDescriptor, ProducerDescriptorLookup, SteeringGuidance};

    let mut runner = FakeProcessRunner::new();
    runner.push_stdout(
        r#"{"status":"SUCCESS","structured_output":{"outcome":1,"context_delta":[],"expansion":null}}"#,
    );
    let workflow = single_step_workflow(CapabilityId::const_new::<1>()).expect("workflow");
    let mut coord =
        build_coordinator(CliProviderConfig::agy(), runner, InMemoryPatternCatalog::new(), vec![]);
    drop(
        coord
            .start_session(
                SessionId::const_new::<1>(),
                workflow,
                Context::empty(),
                GuardTag::const_new::<1>(),
            )
            .expect("start"),
    );
    let guidance = SteeringGuidance::try_new("keep the public API".to_owned()).expect("guidance");
    assert!(coord.inject_guidance(guidance).is_ok());

    assert!(matches!(drive_until_quiescent(&mut coord, 32), Some(TickOutcome::Completed(_))));

    let recorded = coord.worker().runner().recorded();
    let prompt = recorded
        .first()
        .and_then(|spec| spec.args.iter().find_map(|arg| arg.strip_prefix("--print=")))
        .expect("the prompt that was sent");
    assert!(prompt.contains("keep the public API"));
    let job = coord.view().job(JobId::const_new::<1>()).expect("job");
    let descriptor_id = job.producer_descriptor_id.as_ref().expect("descriptor id");
    let sent = ArtifactDigest::from_bytes(prompt.as_bytes()).expect("digest");
    let lookup = ProducerDescriptor::load_from(coord.artifacts(), descriptor_id);
    assert!(
        matches!(&lookup, ProducerDescriptorLookup::Available(found) if found.prompt_digest() == Some(&sent)),
        "{lookup:?} does not have the digest of the prompt that was sent, {sent:?}"
    );
}

#[test]
fn guidance_of_a_refused_dispatch_does_not_reach_a_later_job() {
    use symbiote_runtime::{
        ManualClock, SteeringGuidance, WorkerError, WorkerPort as _, WorkerReport,
    };

    let output = r#"{"status":"SUCCESS","structured_output":{"outcome":1,"context_delta":[],"expansion":null}}"#;
    let handle = || Acli24LiveBytesHandle {
        observed_bytes: Arc::new(Mutex::new(0)),
        ready_output: Arc::new(Mutex::new(Some(ProcessOutput::new(
            ProcessExit::SUCCESS,
            output,
            "",
        )))),
        killed: Arc::new(Mutex::new(false)),
    };
    let spawner = Acli24ScriptedLiveSpawner {
        handles: [handle(), handle()].into(),
        seen_specs: Vec::new(),
        seen_policies: Vec::new(),
    };
    let mut worker = ConcurrentCliWorkerPort::with_clock(
        CliProviderConfig::agy(),
        spawner,
        ManualClock::new(),
        Vec::new(),
    );
    let job = JobId::const_new::<1>();
    let guidance = SteeringGuidance::try_new("only for this dispatch".to_owned()).expect("text");

    assert_eq!(worker.dispatch(acli_24_dispatch_job(job)), Ok(()));
    assert!(matches!(
        worker.dispatch_with_guidance(acli_24_dispatch_job(job), &[guidance]),
        Err(WorkerError::DispatchRejected(_))
    ));
    assert_eq!(worker.poll_report(), Some(WorkerReport::Started { job }));
    assert!(matches!(worker.poll_report(), Some(WorkerReport::Succeeded { .. })));
    assert_eq!(worker.dispatch(acli_24_dispatch_job(job)), Ok(()));

    let sent = &worker.spawner().seen_specs;
    assert_eq!(sent.len(), 2);
    assert!(!sent.iter().flat_map(|s| s.args.iter()).any(|a| a.contains("only for this dispatch")));
}

#[test]
fn each_queued_dispatch_keeps_its_own_guidance() {
    use symbiote_runtime::{SteeringGuidance, WorkerPort as _};

    let output = r#"{"status":"SUCCESS","structured_output":{"outcome":1,"context_delta":[],"expansion":null}}"#;
    let mut runner = FakeProcessRunner::new();
    runner.push_stdout(output);
    runner.push_stdout(output);
    let mut worker = CliWorkerPort::new(CliProviderConfig::agy(), runner, Vec::new());
    let texts = ["first hint", "second hint"];
    for text in texts {
        let guidance = SteeringGuidance::try_new(text.to_owned()).expect("text");
        let job = acli_24_dispatch_job(JobId::const_new::<1>());
        assert_eq!(worker.dispatch_with_guidance(job, &[guidance]), Ok(()));
    }

    while worker.poll_report().is_some() {}

    let sent = worker
        .runner()
        .recorded()
        .iter()
        .map(|spec| texts.map(|text| spec.args.iter().any(|arg| arg.contains(text))));
    assert_eq!(sent.collect::<Vec<_>>(), [[true, false], [false, true]]);
}

struct Acli26SlowDescendantChild {
    looks_until_gone: usize,
    kill_error: Option<std::io::ErrorKind>,
}

impl symbiote_adapter_cli::ManagedChildPort for Acli26SlowDescendantChild {
    fn poll_leader_state(&mut self) -> std::io::Result<symbiote_adapter_cli::LeaderPollStatus> {
        Ok(symbiote_adapter_cli::LeaderPollStatus::ExitedUnreaped)
    }

    fn try_wait_exit(&mut self) -> std::io::Result<Option<symbiote_adapter_cli::ProcessExit>> {
        Ok(Some(symbiote_adapter_cli::ProcessExit::SUCCESS))
    }

    fn kill_process_group(&mut self) -> std::io::Result<symbiote_adapter_cli::GroupKillOutcome> {
        if let Some(kind) = self.kill_error {
            return Err(std::io::Error::new(kind, "refused group kill"));
        }
        Ok(symbiote_adapter_cli::GroupKillOutcome::Signaled)
    }

    fn kill_direct_child(&mut self) -> std::io::Result<()> {
        Ok(())
    }

    fn probe_group_stopped(&mut self) -> std::io::Result<symbiote_adapter_cli::GroupProbeStatus> {
        if self.looks_until_gone == 0 {
            return Ok(symbiote_adapter_cli::GroupProbeStatus::NoLiveMembers);
        }
        self.looks_until_gone -= 1;
        Ok(symbiote_adapter_cli::GroupProbeStatus::LiveMembersRemain)
    }

    fn adopt_orphan_on_drop(&self) -> bool {
        false
    }
}

struct Acli26SlowDescendantControl {
    children: std::collections::VecDeque<(
        usize,
        Option<std::io::ErrorKind>,
        symbiote_adapter_cli::ChildOutputStream,
    )>,
}

impl symbiote_adapter_cli::ProcessControlPort for Acli26SlowDescendantControl {
    type Child = Acli26SlowDescendantChild;

    fn spawn_child(
        &mut self,
        _spec: &symbiote_adapter_cli::CommandSpec,
        _env_policy: &symbiote_adapter_cli::ChildEnvPolicy,
    ) -> std::io::Result<Self::Child> {
        let (looks_until_gone, kill_error) = self
            .children
            .front()
            .map(|(looks, err, _)| (*looks, *err))
            .ok_or_else(|| std::io::Error::other("no scripted child"))?;
        Ok(Acli26SlowDescendantChild { looks_until_gone, kill_error })
    }

    fn start_stdin(
        &mut self,
        _child: &mut Self::Child,
        _stdin: &symbiote_adapter_cli::CommandStdin,
    ) -> std::io::Result<Option<symbiote_adapter_cli::ChildStdinStream>> {
        Ok(None)
    }

    fn start_stdout(
        &mut self,
        _child: &mut Self::Child,
    ) -> std::io::Result<Option<symbiote_adapter_cli::ChildOutputStream>> {
        Ok(self.children.pop_front().map(|(_, _, stdout)| stdout))
    }

    fn start_stderr(
        &mut self,
        _child: &mut Self::Child,
    ) -> std::io::Result<Option<symbiote_adapter_cli::ChildOutputStream>> {
        Ok(None)
    }
}

fn acli_26_assert_runner_and_refused_kill(ok_json: &str) {
    use std::collections::VecDeque;
    use std::io;
    use std::sync::Arc;

    use symbiote_adapter_cli::{
        ChildOutputStream, CommandArgs, CommandSpec, CommandStdin, ProcessError,
        ProcessRunner as _, ProgramName, StdProcessRunner,
    };
    use symbiote_runtime::ManualClock;

    let spec = CommandSpec {
        program: ProgramName::AGY,
        args: CommandArgs::empty(),
        stdin: CommandStdin::empty(),
        working_dir: None,
    };
    let sync_control = Acli26SlowDescendantControl {
        children: VecDeque::from([(
            110,
            None,
            ChildOutputStream::ready(ok_json.as_bytes().to_vec()),
        )]),
    };
    let mut sync_runner =
        StdProcessRunner::with_clock_and_control(Arc::new(ManualClock::new()), sync_control);
    assert_eq!(sync_runner.run(&spec).as_ref().map(|o| o.stdout.as_str()), Ok(ok_json));

    let refused_control = Acli26SlowDescendantControl {
        children: VecDeque::from([(
            0,
            Some(io::ErrorKind::PermissionDenied),
            ChildOutputStream::ready(ok_json.as_bytes().to_vec()),
        )]),
    };
    let mut refused_runner =
        StdProcessRunner::with_clock_and_control(Arc::new(ManualClock::new()), refused_control);
    let refused_spawn = refused_runner.spawn(&spec);
    assert!(refused_spawn.is_ok());
    if let Ok(mut refused_handle) = refused_spawn {
        assert!(matches!(refused_handle.try_wait(), Err(ProcessError::IoFailed(_))));
    }
}

/// Bound to `spec/features/adapter-cli.feature` (`@ACLI-26`).
#[test]
fn acli_26_slow_descendant_preserves_answer_without_liveness_timeout() {
    use std::collections::VecDeque;
    use std::sync::Arc;

    use symbiote_adapter_cli::{
        ChildOutputStream, CliFailureClass, CliFailureDiagnostic, CliProviderConfig,
        CliTimeoutSecs, ConcurrentCliWorkerPort, LivenessTimeoutSecs,
        MAX_POST_EXIT_GROUP_REAP_RETRIES, StdProcessRunner,
    };
    use symbiote_runtime::{ManualClock, WorkerPort as _, WorkerReport};

    let ok_json = r#"{"status":"SUCCESS","response":"{\"outcome\":1,\"context_delta\":[\"paid-answer\"],\"expansion\":null}"}"#;
    acli_26_assert_runner_and_refused_kill(ok_json);

    let clock = Arc::new(ManualClock::new());
    let worker_control = Acli26SlowDescendantControl {
        children: VecDeque::from([
            (110, None, ChildOutputStream::ready(ok_json.as_bytes().to_vec())),
            (160, None, ChildOutputStream::ready(ok_json.as_bytes().to_vec())),
            (950, None, ChildOutputStream::ready(ok_json.as_bytes().to_vec())),
            (
                60,
                None,
                ChildOutputStream::ready_error("process output stream exceeded 4194304 byte limit"),
            ),
        ]),
    };
    let spawner = StdProcessRunner::with_clock_and_control(Arc::clone(&clock), worker_control);
    let config = CliProviderConfig::agy()
        .with_timeout_secs(CliTimeoutSecs::const_new::<30>())
        .with_liveness_timeout_secs(Some(LivenessTimeoutSecs::const_new::<2>()));
    let mut worker =
        ConcurrentCliWorkerPort::with_clock(config, spawner, Arc::clone(&clock), Vec::new());

    let j1 = JobId::const_new::<1>();
    assert_eq!(worker.dispatch(acli_24_dispatch_job(j1)), Ok(()));
    assert_eq!(worker.poll_report(), Some(WorkerReport::Started { job: j1 }));
    assert_eq!(worker.poll_report(), None);
    let _ = clock.advance_millis(3_000);
    assert_eq!(worker.poll_report(), None);
    let _ = clock.advance_millis(3_000);
    assert!(matches!(
        worker.poll_report(),
        Some(WorkerReport::Succeeded { job, context_delta, .. })
            if job == j1 && context_delta.as_slice() == ["paid-answer"]
    ));

    let j2 = JobId::const_new::<2>();
    assert_eq!(worker.dispatch(acli_24_dispatch_job(j2)), Ok(()));
    assert_eq!(worker.poll_report(), Some(WorkerReport::Started { job: j2 }));
    assert_eq!(worker.poll_report(), None);
    let _ = clock.advance_millis(30_000);
    assert_eq!(worker.poll_report(), None);
    assert_eq!(
        worker.held_failure_diagnostic(j2).map(|d| d.class()),
        Some(CliFailureClass::TimedOut)
    );
    let j2_report = (0..150).find_map(|_| worker.poll_report());
    assert_eq!(j2_report, Some(WorkerReport::Failed { job: j2, reason: FailureKind::TimedOut }));
    assert_eq!(
        worker.failure_diagnostic(j2).map(CliFailureDiagnostic::class),
        Some(CliFailureClass::TimedOut)
    );

    let j3 = JobId::const_new::<3>();
    assert_eq!(worker.dispatch(acli_24_dispatch_job(j3)), Ok(()));
    assert_eq!(worker.poll_report(), Some(WorkerReport::Started { job: j3 }));
    for _ in 0..usize::from(MAX_POST_EXIT_GROUP_REAP_RETRIES) {
        assert_eq!(worker.poll_report(), None);
        assert_eq!(worker.held_failure_diagnostic(j3), None);
    }
    assert_eq!(worker.poll_report(), None);
    assert_eq!(
        worker.held_failure_diagnostic(j3).map(|d| d.class()),
        Some(CliFailureClass::PollFailed)
    );
    let j3_report = (0..150).find_map(|_| worker.poll_report());
    assert_eq!(
        j3_report,
        Some(WorkerReport::Failed { job: j3, reason: FailureKind::CapabilityError })
    );

    let j4 = JobId::const_new::<4>();
    assert_eq!(worker.dispatch(acli_24_dispatch_job(j4)), Ok(()));
    assert_eq!(worker.poll_report(), Some(WorkerReport::Started { job: j4 }));
    assert_eq!(
        worker.poll_report(),
        Some(WorkerReport::Failed { job: j4, reason: FailureKind::CapabilityError })
    );
    assert_eq!(
        worker.failure_diagnostic(j4).map(CliFailureDiagnostic::class),
        Some(CliFailureClass::PollFailed)
    );
}

/// Known flaw: `T-BUG-CORRECTION-LOSES-OUTPUT-COUNT`. Remove `should_panic` with the fix.
#[test]
#[should_panic(expected = "job telemetry must count both answers")]
fn corrected_job_counts_output_from_both_asks() {
    use symbiote_adapter_cli::AnswerRule;
    use symbiote_runtime::{WorkerPort as _, WorkerReport};

    let first =
        r#"{"status":"SUCCESS","structured_output":{"outcome":9,"context_delta":["said-9"]}}"#;
    let second =
        r#"{"status":"SUCCESS","structured_output":{"outcome":1,"context_delta":["said-1"]}}"#;
    let handle = |output: &str| Acli24LiveBytesHandle {
        observed_bytes: Arc::new(Mutex::new(0)),
        ready_output: Arc::new(Mutex::new(Some(ProcessOutput::new(
            ProcessExit::SUCCESS,
            output,
            "",
        )))),
        killed: Arc::new(Mutex::new(false)),
    };
    let spawner = Acli24ScriptedLiveSpawner {
        handles: [handle(first), handle(second)].into(),
        seen_specs: Vec::new(),
        seen_policies: Vec::new(),
    };
    let job = JobId::const_new::<1>();
    let dispatch = acli_24_dispatch_job(job);
    let route = CliTaskRoute::new(None, None).with_answer_rule(AnswerRule::DoneOrNotDone);
    let mut router = CapabilityTaskRouter::new();
    assert_eq!(router.insert(TaskRouteKey::for_job(&dispatch), TaskRoute::Cli(route)), Ok(None));
    let mut worker = ConcurrentCliWorkerPort::with_clock(
        CliProviderConfig::agy(),
        spawner,
        ManualClock::new(),
        Vec::new(),
    )
    .with_task_router(router);

    assert_eq!(worker.dispatch(dispatch), Ok(()));
    assert_eq!(worker.poll_report(), Some(WorkerReport::Started { job }));
    let _ = worker.clock().advance_millis(100);
    assert_eq!(worker.poll_report(), None);
    assert_eq!(worker.spawner().seen_specs.len(), 2);
    let _ = worker.clock().advance_millis(100);
    assert!(matches!(worker.poll_report(), Some(WorkerReport::Succeeded { .. })));

    let progress = worker.completed_job_telemetry(job);
    assert_eq!(progress.map(|p| p.elapsed_ms), Some(200));
    assert_eq!(
        progress.and_then(|p| usize::try_from(p.bytes_observed).ok()),
        Some(first.len() + second.len()),
        "job telemetry must count both answers"
    );
}

/// Bound to `spec/features/adapter-cli.feature` (`@ACLI-27`).
#[test]
fn acli_27_worker_quotes_control_steering_guidance_uniformly() {
    use symbiote_runtime::WorkerPort as _;

    let job = DispatchedJob {
        job_id: JobId::const_new::<1>(),
        scope: ROOT_SCOPE_ID,
        transition: TransitionId::const_new::<1>(),
        input: EffectiveInput::new(CapabilityId::const_new::<1>(), Context::empty()),
        deadline_epoch_ms: None,
    };
    let plain = symbiote_runtime::SteeringGuidance::try_new(r"Keep a\0b literal".to_owned())
        .expect("plain steering");
    let ctrl =
        symbiote_runtime::SteeringGuidance::try_new("Handle a\0b and \\0 and \x1b".to_owned())
            .expect("control steering");
    let raw_nul = symbiote_runtime::SteeringGuidance::try_new("\0".to_owned()).expect("raw nul");
    let plain_quoted_like =
        symbiote_runtime::SteeringGuidance::try_new(r#"(quoted) "\0""#.to_owned())
            .expect("plain quoted prefix");
    let multiline_forged =
        symbiote_runtime::SteeringGuidance::try_new("a\n* (quoted) \"\\0\"".to_owned())
            .expect("multiline forged");
    let guidance = [plain, ctrl, raw_nul.clone(), plain_quoted_like, multiline_forged.clone()];

    let mut agy_runner = FakeProcessRunner::new();
    agy_runner.push_stdout(
        r#"{"status":"SUCCESS","structured_output":{"outcome":1,"context_delta":[]}}"#,
    );
    let mut agy_worker = CliWorkerPort::new(CliProviderConfig::agy(), agy_runner, Vec::new());
    assert_eq!(agy_worker.dispatch_with_guidance(job.clone(), &guidance), Ok(()));
    assert!(agy_worker.poll_report().is_some());
    assert!(agy_worker.poll_report().is_some());
    let agy_spec = &agy_worker.runner().recorded()[0];
    for arg in agy_spec.args.as_slice() {
        assert!(!arg.contains('\0'), "agy argv must not contain raw NUL: {arg:?}");
    }
    let agy_prompt = agy_spec
        .args
        .as_slice()
        .iter()
        .find_map(|arg| arg.strip_prefix("--print="))
        .expect("agy --print= prompt");

    let mut codex_runner = FakeProcessRunner::new();
    codex_runner.push_stdout(
        r#"{"type":"item.completed","item":{"id":"m1","type":"agent_message","text":"{\"outcome\":1,\"context_delta\":[]}"}}"#,
    );
    let mut codex_worker = CliWorkerPort::new(CliProviderConfig::codex(), codex_runner, Vec::new());
    assert_eq!(codex_worker.dispatch_with_guidance(job.clone(), &guidance), Ok(()));
    assert!(codex_worker.poll_report().is_some());
    assert!(codex_worker.poll_report().is_some());
    let codex_prompt = codex_worker.runner().recorded()[0].stdin.as_str();

    let expected_tail = "\n\n## Operator Steering Guidance\n- Keep a\\0b literal\n* (quoted) \"Handle a\\0b and \\\\0 and \\u{001b}\"\n* (quoted) \"\\0\"\n- (quoted) \"\\0\"\n* (quoted) \"a\\n* (quoted) \\\"\\\\0\\\"\"\n";
    assert!(agy_prompt.ends_with(expected_tail), "{agy_prompt}");
    assert!(codex_prompt.ends_with(expected_tail), "{codex_prompt}");
    assert!(!agy_prompt.contains('\0'));
    assert!(!codex_prompt.contains('\0'));

    // Explicitly verify ["a", "\0"] and ["a\n* (quoted) \"\\0\""] stay distinct on both providers.
    let entry_a = symbiote_runtime::SteeringGuidance::try_new("a".to_owned()).expect("a");
    let pair = [entry_a, raw_nul];
    let single = [multiline_forged];
    let mut agy_cmp = FakeProcessRunner::new();
    for _ in 0..2 {
        agy_cmp.push_stdout(
            r#"{"status":"SUCCESS","structured_output":{"outcome":1,"context_delta":[]}}"#,
        );
    }
    let mut agy_cmp_worker = CliWorkerPort::new(CliProviderConfig::agy(), agy_cmp, Vec::new());
    assert_eq!(agy_cmp_worker.dispatch_with_guidance(job.clone(), &pair), Ok(()));
    assert!(agy_cmp_worker.poll_report().is_some());
    assert!(agy_cmp_worker.poll_report().is_some());
    assert_eq!(agy_cmp_worker.dispatch_with_guidance(job.clone(), &single), Ok(()));
    assert!(agy_cmp_worker.poll_report().is_some());
    assert!(agy_cmp_worker.poll_report().is_some());
    assert_ne!(
        agy_cmp_worker.runner().recorded()[0].args,
        agy_cmp_worker.runner().recorded()[1].args
    );

    let mut codex_cmp = FakeProcessRunner::new();
    for _ in 0..2 {
        codex_cmp.push_stdout(
            r#"{"type":"item.completed","item":{"id":"m1","type":"agent_message","text":"{\"outcome\":1,\"context_delta\":[]}"}}"#,
        );
    }
    let mut codex_cmp_worker =
        CliWorkerPort::new(CliProviderConfig::codex(), codex_cmp, Vec::new());
    assert_eq!(codex_cmp_worker.dispatch_with_guidance(job.clone(), &pair), Ok(()));
    assert!(codex_cmp_worker.poll_report().is_some());
    assert!(codex_cmp_worker.poll_report().is_some());
    assert_eq!(codex_cmp_worker.dispatch_with_guidance(job, &single), Ok(()));
    assert!(codex_cmp_worker.poll_report().is_some());
    assert!(codex_cmp_worker.poll_report().is_some());
    assert_ne!(
        codex_cmp_worker.runner().recorded()[0].stdin,
        codex_cmp_worker.runner().recorded()[1].stdin
    );
}
