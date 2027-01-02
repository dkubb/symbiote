//! Executable integration scenarios bound 1:1 to `spec/features/adapter-llm.feature`.

#![forbid(unsafe_code)]
#![expect(
    clippy::disallowed_methods,
    reason = "tests exercise real OS clocks, threads, or subprocess fixtures"
)]

use core::num::NonZeroU16;
use core::str::FromStr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::json;
use symbiote_adapter_cli::{
    ChildEnvPolicy, CliProviderConfig, CliWorkerPort, FakeProcessRunner, ProgramName,
    SecretEnvVarName, SharedProcessRunner, StdProcessRunner,
};
use symbiote_adapter_llm::{
    BearerToken, ConcurrentGeminiWorkerPort, ConcurrentOpenResponsesWorkerPort, CostMicros,
    CurlHttpTransport, EndpointUrl, FakeHttpTransport, GeminiApiKey, GeminiCachedContentName,
    GeminiConfig, GeminiWorkerPort, HttpBody, HttpHeader, HttpHeaders, HttpRequest, HttpResponse,
    HttpResponseBody, HttpStatusCode, HttpTransport, HttpTransportSpawner, MicrosPerMillionTokens,
    ModelName, OpenResponsesConfig, OpenResponsesWorkerPort, PROVIDER_RESPONSE_SCHEMA_NAME,
    PromptCacheKey, SpawnedHttpRequest, SystemInstructions, TimeoutSecs, TokenCount, TokenPricing,
    ToolDefinition, ToolDefinitions, ToolDescription, ToolName, TransportError,
};
use symbiote_atlas::{
    InMemoryPatternCatalog, Pattern, PatternCatalog, PatternId, PatternVersion, fan_out_join,
    sequence,
};
use symbiote_context::{Context, ContextStore};
use symbiote_kernel::{CapabilityId, Fact, FailureKind, JobId, JobPhase, RevisionId, SessionId};
use symbiote_petri::{GuardTag, WorkflowNet};
use symbiote_runtime::{Coordinator, DeterministicEnv, InMemoryEventLogStore, TickOutcome};
use symbiote_scheduler::{Capacity, CausalFifoRanker, SchedulerPolicy};

type LlmCoordinator = Coordinator<
    String,
    InMemoryEventLogStore,
    InMemoryPatternCatalog<CapabilityId, GuardTag>,
    OpenResponsesWorkerPort<FakeHttpTransport>,
    DeterministicEnv,
    CausalFifoRanker,
>;

fn default_config() -> Option<OpenResponsesConfig> {
    EndpointUrl::from_str("https://api.example.com/v1/")
        .ok()
        .zip(ModelName::from_str("gpt-5.4").ok())
        .zip(BearerToken::from_str("sk-scenario-secret").ok())
        .zip(SystemInstructions::from_str("Return strict Symbiote JSON.").ok())
        .and_then(|(((url, model), token), instructions)| {
            OpenResponsesConfig::new(url, model)
                .with_bearer_token(token)
                .ok()
                .map(|cfg| cfg.with_instructions(instructions))
        })
}

fn build_coordinator(
    config: OpenResponsesConfig,
    transport: FakeHttpTransport,
    catalog: InMemoryPatternCatalog<CapabilityId, GuardTag>,
    catalog_ids: Vec<PatternId>,
) -> LlmCoordinator {
    let worker = OpenResponsesWorkerPort::new(config, transport, catalog_ids);
    Coordinator::new(
        InMemoryEventLogStore::new(),
        catalog,
        worker,
        DeterministicEnv::new(),
        SchedulerPolicy::new(Capacity::const_new::<4>(), CausalFifoRanker),
        ContextStore::new(),
    )
}

fn drive_until_quiescent(coord: &mut LlmCoordinator, max_ticks: usize) -> Option<TickOutcome> {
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

fn response_body(raw: impl Into<String>) -> Option<HttpResponseBody> {
    HttpResponseBody::try_new(raw.into()).ok()
}

fn completed_response_json(output_text: &str) -> String {
    json!({
        "id": "resp_scenario",
        "object": "response",
        "status": "completed",
        "output": [
            {
                "id": "rs_1",
                "type": "reasoning",
                "summary": [{"type": "summary_text", "text": "chain of thought"}]
            },
            {
                "id": "msg_1",
                "type": "message",
                "role": "assistant",
                "content": [
                    {"type": "output_text", "text": output_text}
                ]
            }
        ]
    })
    .to_string()
}

/// Bound to `spec/features/adapter-llm.feature` (`@ALLM-01`).
#[test]
fn allm_01_coordinator_drives_open_responses_session_with_pattern_ref_splice() {
    let setup = default_config()
        .zip(PatternId::try_new("core/review".to_owned()).ok())
        .zip(single_step_workflow(CapabilityId::const_new::<1>()))
        .zip(single_step_workflow(CapabilityId::const_new::<2>()))
        .zip(Context::try_new(vec!["goal:audit".to_owned()]).ok());

    let checked = setup.and_then(|((((cfg, pattern_id), root_wf), child_wf), initial_ctx)| {
        let mut catalog = InMemoryPatternCatalog::new();
        catalog
            .register(Pattern::new(pattern_id.clone(), PatternVersion::const_new::<1>(), child_wf))
            .ok()?;

        let mut transport = FakeHttpTransport::new();
        transport.push_json_ok(response_body(completed_response_json(
            r#"{"outcome":1,"context_delta":["planned"],"expansion":{"PatternRef":{"id":"core/review","version":1}}}"#,
        ))?);
        transport.push_json_ok(response_body(completed_response_json(
            r#"{"outcome":1,"context_delta":["reviewed"],"expansion":null}"#,
        ))?);

        let mut coord = build_coordinator(cfg, transport, catalog, vec![pattern_id]);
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

        let recorded = coord.worker().transport().recorded();
        assert_eq!(recorded.len(), 2);
        for req in recorded {
            assert_eq!(req.url.as_str(), "https://api.example.com/v1/responses");
            let wire: serde_json::Value = serde_json::from_str(req.body.as_str()).ok()?;
            assert_eq!(
                wire.pointer("/text/format/type").and_then(serde_json::Value::as_str),
                Some("json_schema")
            );
            assert_eq!(
                wire.pointer("/text/format/name").and_then(serde_json::Value::as_str),
                Some(PROVIDER_RESPONSE_SCHEMA_NAME)
            );
            assert_eq!(
                wire.pointer("/text/format/strict").and_then(serde_json::Value::as_bool),
                Some(true)
            );
            assert!(wire.pointer("/text/format/schema/$defs/WorkflowNet").is_some());
        }
        Some(())
    });
    assert_eq!(checked, Some(()));
}

/// Bound to `spec/features/adapter-llm.feature` (`@ALLM-02`).
#[test]
fn allm_02_coordinator_drives_open_responses_session_with_inline_workflow_splice() {
    let setup = default_config()
        .zip(single_step_workflow(CapabilityId::const_new::<10>()))
        .zip(single_step_workflow(CapabilityId::const_new::<20>()))
        .zip(Context::try_new(vec!["goal:build".to_owned()]).ok());

    let checked = setup.and_then(|(((cfg, root_wf), inline_wf), initial_ctx)| {
        let inline_json = serde_json::to_value(&inline_wf).ok()?;
        let first_payload = json!({
            "outcome": 1,
            "context_delta": ["drafted"],
            "expansion": { "InlineWorkflow": inline_json }
        });

        let mut transport = FakeHttpTransport::new();
        transport.push_json_ok(response_body(completed_response_json(&first_payload.to_string()))?);
        transport.push_json_ok(response_body(completed_response_json(
            r#"{"outcome":1,"context_delta":["verified"]}"#,
        ))?);

        let mut coord =
            build_coordinator(cfg, transport, InMemoryPatternCatalog::new(), Vec::new());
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
        assert_eq!(coord.worker().transport().recorded().len(), 2);
        Some(())
    });
    assert_eq!(checked, Some(()));
}

fn malformed_open_responses_bodies() -> Vec<String> {
    let invalid_inline = json!({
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
    })
    .to_string();

    let refusal_body = json!({
        "id": "resp_refusal",
        "status": "completed",
        "output": [{
            "type": "message",
            "content": [{"type": "refusal", "refusal": "disallowed request"}]
        }]
    })
    .to_string();

    let positional_outer = json!([
        "resp_pos",
        "completed",
        [{
            "type": "message",
            "role": "assistant",
            "status": "completed",
            "content": [{"type": "output_text", "text": r#"{"outcome":1,"context_delta":["accepted"]}"#}]
        }],
        null
    ])
    .to_string();
    let user_role_body = json!({
        "id": "resp_user",
        "status": "completed",
        "output": [{
            "type": "message",
            "role": "user",
            "status": "completed",
            "content": [{"type": "output_text", "text": r#"{"outcome":1,"context_delta":["accepted"]}"#}]
        }]
    })
    .to_string();
    let incomplete_msg_body = json!({
        "id": "resp_msg_inc",
        "status": "completed",
        "output": [{
            "type": "message",
            "role": "assistant",
            "status": "incomplete",
            "content": [{"type": "output_text", "text": r#"{"outcome":1,"context_delta":["accepted"]}"#}]
        }]
    })
    .to_string();
    let dup_key_body = r#"{"id":"resp_dup","status":"completed","output":[{"type":"message","role":"user","role":"assistant","status":"completed","content":[{"type":"output_text","text":"{\"outcome\":1,\"context_delta\":[\"accepted\"]}"}]}]}"#.to_owned();

    vec![
        String::new(),
        "not-json-at-all".to_owned(),
        completed_response_json(r#"{"outcome":0,"context_delta":[]}"#),
        completed_response_json(&invalid_inline),
        refusal_body,
        positional_outer,
        completed_response_json(r#"[1,["accepted"],null]"#),
        user_role_body,
        incomplete_msg_body,
        dup_key_body,
    ]
}

/// Bound to `spec/features/adapter-llm.feature` (`@ALLM-03`).
#[test]
fn allm_03_malformed_and_refused_outputs_fail_closed_with_validation_rejected() {
    for (idx, body) in malformed_open_responses_bodies().into_iter().enumerate() {
        let checked = default_config()
            .zip(single_step_workflow(CapabilityId::const_new::<1>()))
            .and_then(|(cfg, wf)| {
                let mut transport = FakeHttpTransport::new();
                transport.push_json_ok(response_body(body)?);
                let mut coord =
                    build_coordinator(cfg, transport, InMemoryPatternCatalog::new(), Vec::new());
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
                    coord
                        .view()
                        .job(JobId::const_new::<1>())
                        .map(symbiote_kernel::JobRecord::phase),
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

/// Bound to `spec/features/adapter-llm.feature` (`@ALLM-04`).
#[test]
fn allm_04_rate_limit_server_transport_and_api_errors_map_to_capability_error() {
    let cases = [
        response_body("rate limited")
            .map(|body| Ok(HttpResponse { status_code: HttpStatusCode::const_new::<429>(), body })),
        response_body("internal error")
            .map(|body| Ok(HttpResponse { status_code: HttpStatusCode::const_new::<500>(), body })),
        Some(Err(TransportError::IoFailed("connection refused".to_owned()))),
        response_body(
            json!({
                "id": "resp_err",
                "status": "failed",
                "error": {"code": "server_error", "message": "upstream overloaded"}
            })
            .to_string(),
        )
        .map(|body| Ok(HttpResponse { status_code: HttpStatusCode::OK, body })),
    ];

    for (idx, scripted) in cases.into_iter().enumerate() {
        let checked = scripted
            .zip(default_config())
            .zip(single_step_workflow(CapabilityId::const_new::<1>()))
            .and_then(|((scripted, cfg), wf)| {
                let transport = FakeHttpTransport::with_responses([scripted]);
                let mut coord =
                    build_coordinator(cfg, transport, InMemoryPatternCatalog::new(), Vec::new());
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
                    coord
                        .view()
                        .job(JobId::const_new::<1>())
                        .map(symbiote_kernel::JobRecord::phase),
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

/// Bound to `spec/features/adapter-llm.feature` (`@ALLM-05`).
#[test]
fn allm_05_http_408_and_transport_timeout_map_to_timed_out() {
    let cases = [
        response_body("request timeout")
            .map(|body| Ok(HttpResponse { status_code: HttpStatusCode::REQUEST_TIMEOUT, body })),
        Some(Err(TransportError::TimedOut("deadline exceeded".to_owned()))),
    ];

    for (idx, scripted) in cases.into_iter().enumerate() {
        let checked = scripted
            .zip(default_config())
            .zip(single_step_workflow(CapabilityId::const_new::<1>()))
            .and_then(|((scripted, cfg), wf)| {
                let transport = FakeHttpTransport::with_responses([scripted]);
                let mut coord =
                    build_coordinator(cfg, transport, InMemoryPatternCatalog::new(), Vec::new());
                let session_id = SessionId::try_from_u64((idx as u64) + 30)?;
                drop(
                    coord
                        .start_session(session_id, wf, Context::empty(), GuardTag::const_new::<1>())
                        .ok()?,
                );

                let terminal = drive_until_quiescent(&mut coord, 16)?;
                assert_eq!(terminal, TickOutcome::Idle);
                assert_eq!(coord.view().admission_count(), 0);
                assert_eq!(
                    coord
                        .view()
                        .job(JobId::const_new::<1>())
                        .map(symbiote_kernel::JobRecord::phase),
                    Some(JobPhase::Failed)
                );

                let timed_out = coord.view().event_log().accepted().iter().any(|accepted| {
                    matches!(
                        accepted.payload(),
                        Fact::JobFailed { reason: FailureKind::TimedOut, .. }
                    )
                });
                assert!(timed_out);
                Some(())
            });
        assert_eq!(checked, Some(()));
    }
}

/// Bound to `spec/features/adapter-llm.feature` (`@ALLM-06`).
#[test]
fn allm_06_pre_execution_cancel_avoids_sending_http_request() {
    let checked = default_config()
        .zip(single_step_workflow(CapabilityId::const_new::<1>()))
        .and_then(|(cfg, wf)| {
            let mut transport = FakeHttpTransport::new();
            transport.push_json_ok(response_body(completed_response_json(
                r#"{"outcome":1,"context_delta":[]}"#,
            ))?);
            let mut coord =
                build_coordinator(cfg, transport, InMemoryPatternCatalog::new(), Vec::new());
            drop(
                coord
                    .start_session(
                        SessionId::const_new::<40>(),
                        wf,
                        Context::empty(),
                        GuardTag::const_new::<1>(),
                    )
                    .ok()?,
            );

            // Tick 1: CreateJob. Tick 2: SubmitJob + dispatch (queues Started + pending job).
            drop(coord.tick().ok()?);
            drop(coord.tick().ok()?);
            assert_eq!(
                coord.view().job(JobId::const_new::<1>()).map(symbiote_kernel::JobRecord::phase),
                Some(JobPhase::Submitted)
            );

            drop(coord.request_cancel(JobId::const_new::<1>()).ok()?);

            let terminal = drive_until_quiescent(&mut coord, 16)?;
            assert_eq!(terminal, TickOutcome::Idle);
            assert_eq!(
                coord.view().job(JobId::const_new::<1>()).map(symbiote_kernel::JobRecord::phase),
                Some(JobPhase::Cancelled)
            );
            assert_eq!(coord.worker().transport().recorded(), []);
            assert_eq!(coord.worker().transport().remaining(), 1);
            Some(())
        });
    assert_eq!(checked, Some(()));
}

/// Bound to `spec/features/adapter-llm.feature` (`@ALLM-07`).
#[test]
fn allm_07_credentials_redacted_in_debug_and_isolated_from_curl_argv() {
    let checked = default_config().and_then(|cfg| {
        let cfg_debug = format!("{cfg:?}");
        assert!(cfg_debug.contains("BearerToken(<redacted>)"));
        assert!(!cfg_debug.contains("sk-scenario-secret"));

        let url = cfg.base_url().responses_url().ok()?;
        let token = cfg.bearer_token()?.clone();
        let headers = HttpHeaders::try_new(vec![
            HttpHeader::content_type_json(),
            HttpHeader::authorization_bearer(token),
        ])
        .ok()?;
        let body = HttpBody::from_str(r#"{"model":"gpt-5.4","input":"hello"}"#).ok()?;
        let req = HttpRequest { url, headers, body, timeout_secs: cfg.timeout_secs };
        let req_debug = format!("{req:?}");
        assert!(req_debug.contains("<redacted>"));
        assert!(!req_debug.contains("sk-scenario-secret"));

        let mut runner = FakeProcessRunner::new();
        runner.push_stdout("{\"id\":\"r1\",\"status\":\"completed\"}\n200");
        let mut transport = CurlHttpTransport::new(runner);
        assert_eq!(
            transport.post_json(&req),
            Ok(HttpResponse {
                status_code: HttpStatusCode::OK,
                body: response_body("{\"id\":\"r1\",\"status\":\"completed\"}")?,
            })
        );

        let spec = &transport.runner().recorded()[0];
        assert_eq!(spec.program.as_str(), "curl");
        assert!(spec.args.iter().any(|arg| arg == "-K"));
        assert!(spec.args.iter().any(|arg| arg == "-"));
        assert!(!spec.args.iter().any(|arg| arg.contains("sk-scenario-secret")));
        assert!(!spec.args.iter().any(|arg| arg.contains("Authorization")));
        assert!(spec.stdin.contains("header = \"Authorization: Bearer sk-scenario-secret\""));
        assert!(!spec.stdin.contains('\0'));

        let nul_body_err = HttpBody::try_new("{\"secret\":\"hidden\0tail\"}".to_owned());
        assert_eq!(
            nul_body_err,
            Err(symbiote_adapter_llm::HttpBodyError::EmbeddedNul { byte_offset: 17 })
        );
        if let Err(err) = nul_body_err {
            assert!(!err.to_string().contains("hidden"));
            assert!(!err.to_string().contains("tail"));
        }
        let nul_json_err = serde_json::from_str::<HttpBody>("\"secret-json\\u0000tail\"");
        assert!(nul_json_err.is_err());
        if let Err(err) = nul_json_err {
            assert!(!err.to_string().contains("secret-json"));
            assert!(!err.to_string().contains("tail"));
        }
        Some(())
    });
    assert_eq!(checked, Some(()));
}

/// Bound to `spec/features/adapter-llm.feature` (`@ALLM-08`).
#[test]
fn allm_08_validated_config_types_enforce_bounds_and_normalize_responses_url() {
    let url = EndpointUrl::try_new("  http://127.0.0.1:8080/v1///  ".to_owned());
    assert_eq!(
        url.and_then(|u| u.responses_url()).as_ref().map(EndpointUrl::as_str),
        Ok("http://127.0.0.1:8080/v1/responses")
    );
    let query_url = EndpointUrl::try_new("https://api.example.com/v1?tenant=t".to_owned());
    assert_eq!(
        query_url.and_then(|u| u.responses_url()).as_ref().map(EndpointUrl::as_str),
        Ok("https://api.example.com/v1/responses?tenant=t")
    );
    assert!(EndpointUrl::try_new("ftp://127.0.0.1:8080".to_owned()).is_err());
    assert!(EndpointUrl::try_new("https://example.com/bad space".to_owned()).is_err());
    assert!(EndpointUrl::try_new("https:///foo".to_owned()).is_err());
    assert!(EndpointUrl::try_new("https://?q=1".to_owned()).is_err());
    assert!(EndpointUrl::try_new("https://:8080/v1".to_owned()).is_err());
    assert!(EndpointUrl::try_new("https://example.com/v1#frag".to_owned()).is_err());

    let model = ModelName::try_new("  openai/gpt-5.4:2026_12-01  ".to_owned());
    assert_eq!(model.as_ref().map(ModelName::as_str), Ok("openai/gpt-5.4:2026_12-01"));
    assert!(ModelName::try_new("   ".to_owned()).is_err());
    assert!(ModelName::try_new("bad model!".to_owned()).is_err());

    assert_eq!(
        NonZeroU16::new(1).and_then(|nz| TimeoutSecs::try_new(nz).ok()).map(TimeoutSecs::as_u16),
        Some(1)
    );
    assert_eq!(
        NonZeroU16::new(600).and_then(|nz| TimeoutSecs::try_new(nz).ok()).map(TimeoutSecs::as_u16),
        Some(600)
    );
    assert!(NonZeroU16::new(601).is_some_and(|nz| TimeoutSecs::try_new(nz).is_err()));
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
struct BarrierParallelHttpTransport {
    barrier: Arc<Barrier>,
    reached_barrier: Arc<AtomicUsize>,
    gate_rx: Arc<Mutex<Option<std::sync::mpsc::Receiver<()>>>>,
}

impl HttpTransport for BarrierParallelHttpTransport {
    fn post_json(&mut self, request: &HttpRequest) -> Result<HttpResponse, TransportError> {
        let body = request.body.as_str();
        if body.contains("CapabilityId: 1\\n") || body.contains("CapabilityId: 4\\n") {
            let resp_body = HttpResponseBody::try_new(completed_response_json(
                r#"{"outcome":1,"context_delta":[]}"#,
            ))
            .map_err(|err| TransportError::InvalidResponse(err.to_string()))?;
            return Ok(HttpResponse { status_code: HttpStatusCode::OK, body: resp_body });
        }
        let _ = self.barrier.wait();
        let _ = self.reached_barrier.fetch_add(1, Ordering::AcqRel);
        if let Ok(guard) = self.gate_rx.lock()
            && let Some(rx) = guard.as_ref()
        {
            let _ = rx.recv();
        }
        let delta = if body.contains("CapabilityId: 2\\n") { "http-a" } else { "http-b" };
        let resp_body = HttpResponseBody::try_new(completed_response_json(&format!(
            "{{\"outcome\":1,\"context_delta\":[\"{delta}\"]}}"
        )))
        .map_err(|err| TransportError::InvalidResponse(err.to_string()))?;
        Ok(HttpResponse { status_code: HttpStatusCode::OK, body: resp_body })
    }
}

/// Bound to `spec/features/adapter-llm.feature` (`@ALLM-09`).
#[test]
fn allm_09_concurrent_open_responses_worker_executes_parallel_jobs_without_blocking() {
    let setup = default_config().zip(
        fan_out_join(
            CapabilityId::const_new::<1>(),
            vec![CapabilityId::const_new::<2>(), CapabilityId::const_new::<3>()],
            CapabilityId::const_new::<4>(),
        )
        .ok(),
    );

    let checked = setup.and_then(|(cfg, workflow)| {
        let barrier = Arc::new(Barrier::new(2));
        let reached_barrier = Arc::new(AtomicUsize::new(0));
        let (gate_tx, gate_rx) = std::sync::mpsc::channel::<()>();
        let transport = BarrierParallelHttpTransport {
            barrier,
            reached_barrier: Arc::clone(&reached_barrier),
            gate_rx: Arc::new(Mutex::new(Some(gate_rx))),
        };

        let worker = ConcurrentOpenResponsesWorkerPort::from_transport(cfg, transport, Vec::new());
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

        // Drive past the starter transition until both parallel branches are Running and Blocked.
        let deadline = Instant::now() + Duration::from_secs(5);
        while coord.worker().in_flight_count() < 2 && Instant::now() < deadline {
            let outcome = coord.tick().ok()?;
            if matches!(outcome, TickOutcome::Blocked { .. }) {
                thread::sleep(Duration::from_millis(5));
            }
        }
        let blocked = drive_until_blocked(&mut coord, 16)?;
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

        while reached_barrier.load(Ordering::Acquire) < 2 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(reached_barrier.load(Ordering::Acquire), 2);

        drop(gate_tx);
        let terminal = drive_concurrent_until_terminal(&mut coord, Duration::from_secs(5))?;
        let TickOutcome::Completed(exit_tokens) = terminal else {
            return None;
        };
        assert_eq!(exit_tokens.len(), 1);
        let final_ctx = coord.contexts().get(*exit_tokens[0].data())?;
        assert!(final_ctx.items().iter().any(|entry| entry == "http-a"));
        assert!(final_ctx.items().iter().any(|entry| entry == "http-b"));
        Some(())
    });
    assert_eq!(checked, Some(()));
}

struct ControllableHttpHandle {
    ready: Arc<AtomicBool>,
    response: Option<HttpResponse>,
    cancelled: Arc<AtomicBool>,
}

impl SpawnedHttpRequest for ControllableHttpHandle {
    fn try_poll(&mut self) -> Result<Option<HttpResponse>, TransportError> {
        if self.ready.load(Ordering::Acquire) {
            return Ok(self.response.take());
        }
        Ok(None)
    }

    fn cancel(&mut self) -> Result<(), TransportError> {
        self.cancelled.store(true, Ordering::Release);
        Ok(())
    }
}

struct CancelScenarioHttpSpawner {
    held_cancelled: Arc<AtomicBool>,
    sibling_ready: Arc<AtomicBool>,
}

impl HttpTransportSpawner for CancelScenarioHttpSpawner {
    type Handle = ControllableHttpHandle;

    fn spawn_post_json(&mut self, request: &HttpRequest) -> Result<Self::Handle, TransportError> {
        let body = request.body.as_str();
        if body.contains("CapabilityId: 1\\n") {
            let resp_body = HttpResponseBody::try_new(completed_response_json(
                r#"{"outcome":1,"context_delta":[]}"#,
            ))
            .map_err(|err| TransportError::InvalidResponse(err.to_string()))?;
            return Ok(ControllableHttpHandle {
                ready: Arc::new(AtomicBool::new(true)),
                response: Some(HttpResponse { status_code: HttpStatusCode::OK, body: resp_body }),
                cancelled: Arc::new(AtomicBool::new(false)),
            });
        }
        if body.contains("CapabilityId: 2\\n") {
            return Ok(ControllableHttpHandle {
                ready: Arc::new(AtomicBool::new(false)),
                response: None,
                cancelled: Arc::clone(&self.held_cancelled),
            });
        }
        let resp_body = HttpResponseBody::try_new(completed_response_json(
            r#"{"outcome":1,"context_delta":["sibling-http"]}"#,
        ))
        .map_err(|err| TransportError::InvalidResponse(err.to_string()))?;
        Ok(ControllableHttpHandle {
            ready: Arc::clone(&self.sibling_ready),
            response: Some(HttpResponse { status_code: HttpStatusCode::OK, body: resp_body }),
            cancelled: Arc::new(AtomicBool::new(false)),
        })
    }
}

/// Bound to `spec/features/adapter-llm.feature` (`@ALLM-10`).
#[test]
fn allm_10_concurrent_open_responses_worker_cancels_active_job_while_sibling_succeeds() {
    let setup = default_config().zip(
        fan_out_join(
            CapabilityId::const_new::<1>(),
            vec![CapabilityId::const_new::<2>(), CapabilityId::const_new::<3>()],
            CapabilityId::const_new::<4>(),
        )
        .ok(),
    );

    let checked = setup.and_then(|(cfg, workflow)| {
        let held_cancelled = Arc::new(AtomicBool::new(false));
        let sibling_ready = Arc::new(AtomicBool::new(false));
        let spawner = CancelScenarioHttpSpawner {
            held_cancelled: Arc::clone(&held_cancelled),
            sibling_ready: Arc::clone(&sibling_ready),
        };
        let worker = ConcurrentOpenResponsesWorkerPort::new(cfg, spawner, Vec::new());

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

        // Cancel Job 2 while both HTTP exchanges are Running, then release sibling Job 3.
        drop(coord.request_cancel(JobId::const_new::<2>()).ok()?);
        assert!(held_cancelled.load(Ordering::Acquire));
        sibling_ready.store(true, Ordering::Release);

        let terminal = drive_concurrent_until_terminal(&mut coord, Duration::from_secs(5))?;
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

struct FailingCancelHttpHandle {
    remaining_cancel_failures: usize,
}

impl SpawnedHttpRequest for FailingCancelHttpHandle {
    fn try_poll(&mut self) -> Result<Option<HttpResponse>, TransportError> {
        Ok(None)
    }

    fn cancel(&mut self) -> Result<(), TransportError> {
        if self.remaining_cancel_failures > 0 {
            self.remaining_cancel_failures -= 1;
            return Err(TransportError::IoFailed("EPERM".to_owned()));
        }
        Ok(())
    }
}

struct FailingCancelHttpSpawner;

impl HttpTransportSpawner for FailingCancelHttpSpawner {
    type Handle = FailingCancelHttpHandle;

    fn spawn_post_json(&mut self, _request: &HttpRequest) -> Result<Self::Handle, TransportError> {
        Ok(FailingCancelHttpHandle { remaining_cancel_failures: 2 })
    }
}

/// Regression test (`audit_cancellation`): failed `SpawnedHttpRequest::cancel`
/// keeps the job tracked and scheduler `admission_count` at 1, and retries
/// purely via `Coordinator::tick()` until cancellation succeeds.
#[test]
fn failed_cancel_keeps_scheduler_admission_count_occupied_until_termination() {
    let checked = default_config()
        .zip(sequence(vec![CapabilityId::const_new::<1>()]).ok())
        .and_then(|(cfg, workflow)| {
            let worker =
                ConcurrentOpenResponsesWorkerPort::new(cfg, FailingCancelHttpSpawner, Vec::new());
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
                        SessionId::const_new::<101>(),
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

            // First cancel and first retry tick fail: capacity stays occupied and Job stays Running.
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

            // Subsequent Coordinator::tick() calls retry cancel() automatically until termination succeeds.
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

/// Regression test (`T-BUG-COORD-CMD-ORDER-AND-CANCEL`): recovering Session B with
/// Session A's retained `OpenResponsesWorkerPort` fails closed with `WorkerSessionMismatch`
/// for both distinct and equal `SessionId`s without consuming Session A's report.
#[test]
fn recover_rejects_retained_llm_worker_from_another_session() {
    use symbiote_runtime::WorkerPort;

    let checked = (|| -> Option<()> {
        let cfg = default_config()?;
        let workflow = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let job_id = JobId::const_new::<1>();
        let tag = GuardTag::const_new::<1>();

        let make_ready = |session: SessionId, goal: &str, delta: &str| -> Option<LlmCoordinator> {
            let mut transport = FakeHttpTransport::new();
            let payload = format!(r#"{{"outcome":1,"context_delta":["{delta}"]}}"#);
            transport.push_json_ok(response_body(completed_response_json(&payload))?);
            let mut coord = Coordinator::new(
                InMemoryEventLogStore::new(),
                InMemoryPatternCatalog::new(),
                OpenResponsesWorkerPort::new(cfg.clone(), transport, Vec::new()),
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
            let mut a = make_ready(session_a, "goal-A", "result-A")?;
            let b = make_ready(SessionId::const_new::<42>(), "goal-B", "result-B")?;
            let binding_a = a.session_binding()?;
            let binding_b = b.session_binding()?;
            assert_ne!(binding_a, binding_b);

            let dummy =
                OpenResponsesWorkerPort::new(cfg.clone(), FakeHttpTransport::new(), Vec::new());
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

#[test]
fn failed_cancel_and_failed_poll_do_not_admit_another_http_job() {
    #[derive(Clone, Default)]
    struct RefusesCancel {
        live: Arc<AtomicUsize>,
        stops: Arc<AtomicUsize>,
        poll_error: bool,
    }

    impl HttpTransportSpawner for RefusesCancel {
        type Handle = Self;

        fn spawn_post_json(&mut self, request: &HttpRequest) -> Result<Self, TransportError> {
            if request.body.as_str().contains("CapabilityId: 1\\n") {
                return Ok(Self { live: Arc::new(AtomicUsize::new(0)), ..Self::default() });
            }
            let _ = self.live.fetch_add(1, Ordering::SeqCst);
            Ok(self.clone())
        }
    }

    impl SpawnedHttpRequest for RefusesCancel {
        fn try_poll(&mut self) -> Result<Option<HttpResponse>, TransportError> {
            if self.live.load(Ordering::SeqCst) == 0 {
                let resp_body = HttpResponseBody::try_new(completed_response_json(
                    r#"{"outcome":1,"context_delta":[]}"#,
                ))
                .map_err(|err| TransportError::InvalidResponse(err.to_string()))?;
                return Ok(Some(HttpResponse { status_code: HttpStatusCode::OK, body: resp_body }));
            }
            if self.poll_error && self.stops.load(Ordering::SeqCst) > 0 {
                return Err(TransportError::IoFailed("poll unavailable".to_owned()));
            }
            Ok(None)
        }

        fn cancel(&mut self) -> Result<(), TransportError> {
            let _ = self.stops.fetch_add(1, Ordering::SeqCst);
            Err(TransportError::IoFailed("cancel refused".to_owned()))
        }
    }

    let fork = CapabilityId::const_new::<1>();
    let guard = GuardTag::const_new::<1>();
    let first = JobId::const_new::<2>();
    let second = JobId::const_new::<3>();

    for poll_error in [false, true] {
        let stub = RefusesCancel { poll_error, ..RefusesCancel::default() };
        let checked = default_config()
            .zip(
                fan_out_join(
                    fork,
                    vec![CapabilityId::const_new::<2>(), CapabilityId::const_new::<3>()],
                    CapabilityId::const_new::<4>(),
                )
                .ok(),
            )
            .map(|(cfg, flow)| {
                let worker = ConcurrentOpenResponsesWorkerPort::new(cfg, stub.clone(), Vec::new());
                let mut coord = Coordinator::new(
                    InMemoryEventLogStore::new(),
                    InMemoryPatternCatalog::new(),
                    worker,
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    ContextStore::new(),
                );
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

struct PendingHttpHandle;

impl SpawnedHttpRequest for PendingHttpHandle {
    fn try_poll(&mut self) -> Result<Option<HttpResponse>, TransportError> {
        Ok(None)
    }

    fn cancel(&mut self) -> Result<(), TransportError> {
        Ok(())
    }
}

struct PendingHttpSpawner;

impl HttpTransportSpawner for PendingHttpSpawner {
    type Handle = PendingHttpHandle;

    fn spawn_post_json(&mut self, _request: &HttpRequest) -> Result<Self::Handle, TransportError> {
        Ok(PendingHttpHandle)
    }
}

#[test]
fn crash_recovery_records_llm_deadline_and_keeps_unowned_expired_job_in_doubt() {
    use symbiote_runtime::{EpochMillis, ManualClock, MonotonicInstant};

    let checked = default_config()
        .zip(single_step_workflow(CapabilityId::const_new::<1>()))
        .and_then(|(base_cfg, workflow)| {
            let origin = EpochMillis::from_millis(1_700_000_000_000);
            let cfg = base_cfg.with_timeout_secs(TimeoutSecs::const_new::<5>());
            let worker = ConcurrentOpenResponsesWorkerPort::with_clock(
                cfg.clone(),
                PendingHttpSpawner,
                Arc::new(ManualClock::at_epoch(MonotonicInstant::ZERO, origin)),
                Vec::new(),
            );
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
                        SessionId::const_new::<202>(),
                        workflow,
                        Context::empty(),
                        GuardTag::const_new::<1>(),
                    )
                    .ok()?,
            );
            // Tick 1: CreateJob, Tick 2: SubmitJob (records durable deadline_epoch_ms = origin + 5_000).
            drop(coord.tick().ok()?);
            drop(coord.tick().ok()?);

            let job = JobId::const_new::<1>();
            let expected_deadline = origin.saturating_add_millis(5_000);
            assert_eq!(
                coord.view().job(job).and_then(|rec| rec.deadline_epoch_ms),
                Some(expected_deadline)
            );
            let store = coord.store().clone();
            let contexts = coord.contexts().clone();

            // Recovering at/after deadline with a fresh unowned LLM worker preserves the
            // recorded deadline and keeps the job InDoubt so capacity is never released
            // without physical stop confirmation.
            let after_worker = ConcurrentOpenResponsesWorkerPort::with_clock(
                cfg,
                PendingHttpSpawner,
                Arc::new(ManualClock::at_epoch(MonotonicInstant::ZERO, expected_deadline)),
                Vec::new(),
            );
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
            assert_eq!(rec_after.view().job(job).map(symbiote_kernel::JobRecord::phase), Some(JobPhase::InDoubt));
            assert_eq!(
                rec_after.view().job(job).and_then(|rec| rec.deadline_epoch_ms),
                Some(expected_deadline)
            );
            assert_eq!(rec_after.view().admission_count(), 1);
            assert!(matches!(
                outcome,
                TickOutcome::Progressed(acc)
                    if matches!(acc.payload(), Fact::JobInDoubt { job: doubted, .. } if *doubted == job)
            ));
            Some(())
        });
    assert_eq!(checked, Some(()));
}

/// Bound to `spec/features/adapter-llm.feature` (`@ALLM-11`).
#[test]
fn allm_11_workers_embed_openai_strict_schema_matching_text_format() {
    use symbiote_context::EffectiveInput;
    use symbiote_kernel::ROOT_SCOPE_ID;
    use symbiote_petri::TransitionId;
    use symbiote_runtime::{DispatchedJob, WorkerPort, WorkerReport};

    let expected = symbiote_provider_contract::provider_response_openai_strict_schema();
    let marker = "Return only one JSON object matching this schema:\n";
    let ok_body = response_body(completed_response_json(
        r#"{"outcome":1,"context_delta":["llm-ok"],"expansion":null}"#,
    ));

    let checked = default_config().zip(ok_body).map(|(cfg, ok_body)| {
        let mut sync_transport = FakeHttpTransport::new();
        sync_transport.push_json_ok(ok_body.clone());
        let mut sync_port = OpenResponsesWorkerPort::new(cfg.clone(), sync_transport, Vec::new());
        let job_1 = DispatchedJob {
            job_id: JobId::const_new::<1>(),
            scope: ROOT_SCOPE_ID,
            transition: TransitionId::const_new::<1>(),
            input: EffectiveInput::new(CapabilityId::const_new::<1>(), Context::empty()),
            deadline_epoch_ms: None,
        };
        assert_eq!(sync_port.dispatch(job_1.clone()), Ok(()));
        assert_eq!(
            sync_port.poll_report(),
            Some(WorkerReport::Started { job: JobId::const_new::<1>() })
        );
        assert!(matches!(sync_port.poll_report(), Some(WorkerReport::Succeeded { .. })));

        let mut conc_transport = FakeHttpTransport::new();
        conc_transport.push_json_ok(ok_body);
        let mut conc_port =
            ConcurrentOpenResponsesWorkerPort::from_transport(cfg, conc_transport, Vec::new());
        let job_2 = DispatchedJob { job_id: JobId::const_new::<2>(), ..job_1 };
        assert_eq!(conc_port.dispatch(job_2), Ok(()));
        assert_eq!(
            conc_port.poll_report(),
            Some(WorkerReport::Started { job: JobId::const_new::<2>() })
        );
        let conc_terminal = loop {
            if let Some(report) = conc_port.poll_report() {
                break report;
            }
            thread::yield_now();
        };
        assert!(matches!(conc_terminal, WorkerReport::Succeeded { .. }));

        for recorded in
            [sync_port.transport().recorded(), conc_port.spawner().transport().recorded()]
        {
            assert_eq!(recorded.len(), 1);
            let body: Option<serde_json::Value> =
                serde_json::from_str(recorded[0].body.as_str()).ok();
            let text_format_strict = body
                .as_ref()
                .and_then(|v| v.pointer("/text/format/strict"))
                .and_then(serde_json::Value::as_bool);
            assert_eq!(text_format_strict, Some(true));

            let format_schema =
                body.as_ref().and_then(|v| v.pointer("/text/format/schema")).cloned();
            let embedded_schema = body
                .as_ref()
                .and_then(|v| v.get("input"))
                .and_then(serde_json::Value::as_str)
                .and_then(|input| input.split_once(marker))
                .and_then(|(_, schema_text)| {
                    serde_json::from_str::<serde_json::Value>(schema_text).ok()
                });

            assert_eq!(format_schema.as_ref(), Some(&expected));
            assert_eq!(embedded_schema, format_schema);

            let input_port = embedded_schema.as_ref().and_then(|s| s.pointer("/$defs/InputPort"));
            assert_eq!(
                input_port.and_then(|d| d.get("required")).and_then(serde_json::Value::as_array),
                Some(&vec![json!("guard"), json!("kind"), json!("place")])
            );
            assert!(
                input_port
                    .and_then(|d| d.pointer("/properties/guard/anyOf"))
                    .and_then(serde_json::Value::as_array)
                    .is_some_and(|arms| arms.contains(&json!({"type": "null"})))
            );
        }
    });
    assert_eq!(checked, Some(()));
}

#[cfg(unix)]
struct Allm12TempDirGuard(std::path::PathBuf);

#[cfg(unix)]
impl Drop for Allm12TempDirGuard {
    fn drop(&mut self) {
        drop(std::fs::remove_dir_all(&self.0));
    }
}

#[cfg(unix)]
fn assert_allm_12_curl_error_clean(
    fail_curl_bin: &std::path::Path,
    shared_runner: SharedProcessRunner<StdProcessRunner>,
    proxy_cred_canary: &str,
    bearer_canary: &str,
    openai_canary: &str,
) {
    let setup = ProgramName::from_str(&fail_curl_bin.to_string_lossy())
        .ok()
        .zip(EndpointUrl::from_str("https://api.example.com/v1/responses").ok())
        .zip(BearerToken::from_str(bearer_canary).ok())
        .zip(HttpBody::from_str("{\"ok\":true}").ok());
    assert!(setup.is_some());
    if let Some((((prog, url), token), body)) = setup {
        let mut transport = CurlHttpTransport::with_program(prog, shared_runner);
        let req = HttpRequest {
            url,
            headers: HttpHeaders::for_json_request(Some(token)),
            body,
            timeout_secs: TimeoutSecs::const_new::<5>(),
        };
        let err = transport.post_json(&req);
        assert!(err.is_err());
        if let Err(transport_err) = err {
            let dbg = format!("{transport_err:?}");
            let disp = transport_err.to_string();
            for surface in [&dbg, &disp] {
                assert!(!surface.contains(proxy_cred_canary));
                assert!(!surface.contains(bearer_canary));
                assert!(!surface.contains(openai_canary));
            }
        }
    }
}

#[cfg(unix)]
fn assert_allm_12_captured_envs(
    curl_env_path: &std::path::Path,
    codex_env_path: &std::path::Path,
    proxy_cred_canary: &str,
    openai_canary: &str,
    aws_canary: &str,
) {
    let curl_env = std::fs::read_to_string(curl_env_path).unwrap_or_default();
    assert!(curl_env.contains(&format!("HTTPS_PROXY={proxy_cred_canary}")));
    assert!(curl_env.contains(&format!("https_proxy={proxy_cred_canary}")));
    assert!(curl_env.contains("NO_PROXY=localhost,127.0.0.1"));
    assert!(curl_env.contains("SSL_CERT_FILE=/etc/ssl/corp-allm12.pem"));
    assert!(curl_env.contains("CURL_CA_BUNDLE=/etc/ssl/curl-allm12.pem"));
    assert!(!curl_env.contains("CODEX_HOME="));
    assert!(!curl_env.contains("OPENAI_API_KEY="));
    assert!(!curl_env.contains("AWS_SECRET_ACCESS_KEY="));
    assert!(!curl_env.contains(openai_canary));
    assert!(!curl_env.contains(aws_canary));

    let codex_env = std::fs::read_to_string(codex_env_path).unwrap_or_default();
    assert!(codex_env.contains(&format!("OPENAI_API_KEY={openai_canary}")));
    assert!(codex_env.contains("CODEX_HOME=/tmp/codex-allm12-home"));
    assert!(!codex_env.contains(aws_canary));
}

#[cfg(unix)]
fn run_allm_12_child(
    proxy_cred_canary: &str,
    bearer_canary: &str,
    openai_canary: &str,
    aws_canary: &str,
) {
    use std::fs;
    use std::os::unix::fs::PermissionsExt as _;

    use symbiote_context::EffectiveInput;
    use symbiote_petri::TransitionId;
    use symbiote_runtime::{DispatchedJob, WorkerPort as _, WorkerReport};

    let dir = std::env::temp_dir().join(format!("symbiote-allm12-{}", std::process::id()));
    assert!(fs::create_dir_all(&dir).is_ok());
    let _guard = Allm12TempDirGuard(dir.clone());

    let curl_env_path = dir.join("curl.env");
    let codex_env_path = dir.join("codex.env");
    let curl_bin = dir.join("curl-probe.sh");
    let codex_bin = dir.join("codex-probe.sh");
    let fail_curl_bin = dir.join("curl-fail.sh");

    let curl_script = format!(
        "#!/bin/sh\ncat >/dev/null\nprintenv > '{}'\nprintf '{{\"id\":\"resp_1\",\"status\":\"completed\"}}\\n200'\n",
        curl_env_path.display()
    );
    let codex_script = format!(
        "#!/bin/sh\ncat >/dev/null\nprintenv > '{}'\nprintf '%s\\n' '{{\"type\":\"item.completed\",\"item\":{{\"id\":\"m1\",\"type\":\"agent_message\",\"text\":\"{{\\\"outcome\\\":1,\\\"context_delta\\\":[\\\"codex-ok\\\"]}}\"}}}}'\n",
        codex_env_path.display()
    );
    let fail_curl_script = "#!/bin/sh\ncat >/dev/null\nprintf 'curl err %s %s\\n' \"$HTTPS_PROXY\" \"$OPENAI_API_KEY\" >&2\nexit 56\n";

    for (path, body) in [
        (&curl_bin, curl_script.as_str()),
        (&codex_bin, codex_script.as_str()),
        (&fail_curl_bin, fail_curl_script),
    ] {
        assert!(fs::write(path, body).is_ok());
        assert!(fs::set_permissions(path, fs::Permissions::from_mode(0o755)).is_ok());
    }

    let shared_runner = SharedProcessRunner::new(StdProcessRunner::new());

    let codex_cfg = SecretEnvVarName::try_new("OPENAI_API_KEY")
        .ok()
        .zip(ProgramName::from_str(&codex_bin.to_string_lossy()).ok())
        .and_then(|(sec, prog)| {
            let mut cfg = CliProviderConfig::codex().try_with_secret_env_var(sec).ok()?;
            cfg.program = prog;
            Some(cfg)
        });
    assert!(codex_cfg.is_some());
    if let Some(cfg) = codex_cfg {
        let mut port = CliWorkerPort::new(cfg, shared_runner.clone(), Vec::new());
        let job = DispatchedJob {
            job_id: JobId::const_new::<1>(),
            scope: symbiote_kernel::ROOT_SCOPE_ID,
            transition: TransitionId::const_new::<1>(),
            input: EffectiveInput::new(CapabilityId::const_new::<1>(), Context::empty()),
            deadline_epoch_ms: None,
        };
        assert_eq!(port.dispatch(job), Ok(()));
        drop(port.poll_report());
        assert!(matches!(port.poll_report(), Some(WorkerReport::Succeeded { .. })));
    }

    let curl_setup = ProgramName::from_str(&curl_bin.to_string_lossy())
        .ok()
        .zip(EndpointUrl::from_str("https://api.example.com/v1/responses").ok())
        .zip(BearerToken::from_str(bearer_canary).ok())
        .zip(HttpBody::from_str("{\"ok\":true}").ok());
    assert!(curl_setup.is_some());
    if let Some((((prog, url), token), body)) = curl_setup {
        let mut transport = CurlHttpTransport::with_program(prog, shared_runner.clone());
        assert_eq!(transport.env_policy(), ChildEnvPolicy::network_proxy_and_ca());
        let req = HttpRequest {
            url,
            headers: HttpHeaders::for_json_request(Some(token)),
            body,
            timeout_secs: TimeoutSecs::const_new::<5>(),
        };
        assert!(transport.post_json(&req).is_ok());
    }

    assert_allm_12_captured_envs(
        &curl_env_path,
        &codex_env_path,
        proxy_cred_canary,
        openai_canary,
        aws_canary,
    );
    assert_allm_12_curl_error_clean(
        &fail_curl_bin,
        shared_runner,
        proxy_cred_canary,
        bearer_canary,
        openai_canary,
    );
}

/// Bound to `spec/features/adapter-llm.feature` (`@ALLM-12`).
#[cfg(unix)]
#[test]
fn allm_12_curl_transport_forwards_proxy_and_ca_while_isolating_provider_secrets() {
    use std::process::Command;

    const PROXY_CRED_CANARY: &str = "http://corp:allm12-pxy-canary-6161@proxy.local:8443";
    const BEARER_CANARY: &str = "sk-allm12-bearer-canary-9090";
    const OPENAI_CANARY: &str = "sk-allm12-openai-canary-2424";
    const AWS_CANARY: &str = "aws-allm12-secret-canary-7878";

    if std::env::var_os("SYMBIOTE_ALLM12_CHILD").is_some() {
        run_allm_12_child(PROXY_CRED_CANARY, BEARER_CANARY, OPENAI_CANARY, AWS_CANARY);
        return;
    }

    let exe = std::env::current_exe();
    assert!(exe.is_ok());
    if let Ok(exe_path) = exe {
        let status = Command::new(exe_path)
            .args([
                "--exact",
                "allm_12_curl_transport_forwards_proxy_and_ca_while_isolating_provider_secrets",
            ])
            .env("SYMBIOTE_ALLM12_CHILD", "1")
            .env("HTTPS_PROXY", PROXY_CRED_CANARY)
            .env("https_proxy", PROXY_CRED_CANARY)
            .env("NO_PROXY", "localhost,127.0.0.1")
            .env("SSL_CERT_FILE", "/etc/ssl/corp-allm12.pem")
            .env("CURL_CA_BUNDLE", "/etc/ssl/curl-allm12.pem")
            .env("CODEX_HOME", "/tmp/codex-allm12-home")
            .env("OPENAI_API_KEY", OPENAI_CANARY)
            .env("AWS_SECRET_ACCESS_KEY", AWS_CANARY)
            .status();
        assert!(status.is_ok_and(|s| s.success()));
    }
}

#[test]
fn shared_http_transport_executes_request_with_production_instant_anchor() {
    use symbiote_adapter_llm::SharedHttpTransport;

    let checked = EndpointUrl::from_str("https://api.example.com/v1/responses")
        .ok()
        .zip(HttpBody::try_new(r#"{"ping":true}"#.to_owned()).ok())
        .zip(response_body(r#"{"ok":true}"#))
        .map(|((url, body), resp_body)| {
            let mut fake = FakeHttpTransport::new();
            fake.push_json_ok(resp_body);
            let mut shared = SharedHttpTransport::new(fake);
            let req = HttpRequest {
                url,
                headers: HttpHeaders::for_json_request(None),
                body,
                timeout_secs: TimeoutSecs::const_new::<10>(),
            };
            let resp = shared.post_json(&req);
            assert_eq!(resp.as_ref().map(|r| r.body.as_str()), Ok(r#"{"ok":true}"#));
        });
    assert_eq!(checked, Some(()));
}

fn default_gemini_config() -> Option<GeminiConfig> {
    EndpointUrl::from_str("https://generativelanguage.googleapis.com/v1beta/")
        .ok()
        .zip(ModelName::from_str("gemini-2.5-pro").ok())
        .zip(GeminiApiKey::from_str("AIza-scenario-secret-key").ok())
        .zip(SystemInstructions::from_str("Return strict Symbiote JSON.").ok())
        .and_then(|(((url, model), key), instructions)| {
            GeminiConfig::new(url, model)
                .with_api_key(key)
                .ok()
                .map(|cfg| cfg.with_instructions(instructions))
        })
}

fn sample_pricing() -> TokenPricing {
    TokenPricing::new(
        MicrosPerMillionTokens::const_new::<2_000_000>(),
        MicrosPerMillionTokens::const_new::<500_000>(),
        MicrosPerMillionTokens::const_new::<10_000_000>(),
    )
}

fn sample_tool_definitions() -> Option<ToolDefinitions> {
    let inspect = ToolDefinition::new(
        ToolName::from_str("inspect_context").ok()?,
        ToolDescription::from_str("Inspect context entries.").ok()?,
        json!({"type": "object", "properties": {"key": {"type": "string"}}, "required": ["key"]}),
        true,
    );
    let provider_tool = ToolDefinition::new(
        ToolName::from_str(PROVIDER_RESPONSE_SCHEMA_NAME).ok()?,
        ToolDescription::from_str("Emit the structured provider response.").ok()?,
        json!({"type": "object", "properties": {"outcome": {"type": "integer"}}, "required": ["outcome"]}),
        true,
    );
    ToolDefinitions::try_new(vec![inspect, provider_tool]).ok()
}

fn drive_any_until_quiescent<W: symbiote_runtime::WorkerPort<String>>(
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
            terminal => return Some(terminal),
        }
    }
    None
}

/// Assert that an `OpenResponses` stream closing before completion fails its `Job`
/// with [`FailureKind::CapabilityError`] and records no usage.
fn assert_incomplete_open_responses_stream_fails_job(
    cfg: OpenResponsesConfig,
    wf: WorkflowNet<CapabilityId, GuardTag>,
    initial_ctx: Context<String>,
    incomplete_sse: String,
    session_id: SessionId,
) -> Option<()> {
    let mut transport = FakeHttpTransport::new();
    transport.push_json_ok(response_body(incomplete_sse)?);
    let mut coord = build_coordinator(cfg, transport, InMemoryPatternCatalog::new(), Vec::new());
    drop(coord.start_session(session_id, wf, initial_ctx, GuardTag::const_new::<1>()).ok()?);
    assert_eq!(drive_until_quiescent(&mut coord, 16)?, TickOutcome::Idle);
    assert!(coord.view().event_log().accepted().iter().any(|event| matches!(
        event.payload(),
        Fact::JobFailed { reason: FailureKind::CapabilityError, .. }
    )));
    assert_eq!(coord.worker().last_usage(), None);
    Some(())
}

/// Bound to `spec/features/adapter-llm.feature` (`@ALLM-13`).
#[test]
fn allm_13_open_responses_sse_streaming_prompt_cache_and_token_cost_accounting() {
    let checked = default_config()
        .zip(PromptCacheKey::from_str("symbiote-stream-cache-v1").ok())
        .zip(single_step_workflow(CapabilityId::const_new::<1>()))
        .zip(Context::try_new(vec!["goal:stream".to_owned()]).ok())
        .and_then(|(((base_cfg, cache_key), wf), initial_ctx)| {
            let cfg = base_cfg
                .with_prompt_cache_key(cache_key)
                .with_streaming(true)
                .with_pricing(sample_pricing());
            assert_incomplete_open_responses_stream_fails_job(
                cfg.clone(),
                wf.clone(),
                initial_ctx.clone(),
                String::new(),
                SessionId::const_new::<131>(),
            )?;
            assert_incomplete_open_responses_stream_fails_job(
                cfg.clone(),
                wf.clone(),
                initial_ctx.clone(),
                "event: response.created\ndata: {\"type\":\"response.created\"}\n\n".to_owned(),
                SessionId::const_new::<132>(),
            )?;
            let completed = json!({
                "type": "response.completed",
                "response": {
                    "id": "resp_sse_13",
                    "status": "completed",
                    "output": [{
                        "type": "message",
                        "role": "assistant",
                        "status": "completed",
                        "content": [{"type": "output_text", "text": r#"{"outcome":1,"context_delta":["streamed_ok"]}"#}]
                    }],
                    "usage": {
                        "input_tokens": 1_000,
                        "input_tokens_details": {"cached_tokens": 600},
                        "output_tokens": 200,
                        "output_tokens_details": {"reasoning_tokens": 50}
                    }
                }
            });
            let sse = format!(
                "event: response.output_text.delta\ndata: {{\"type\":\"response.output_text.delta\",\"delta\":\"{{\\\"outcome\\\":1\"}}\n\nevent: response.completed\ndata: {completed}\n\ndata: [DONE]\n\n"
            );
            let mut transport = FakeHttpTransport::new();
            transport.push_json_ok(response_body(sse)?);

            let mut coord =
                build_coordinator(cfg, transport, InMemoryPatternCatalog::new(), Vec::new());
            drop(
                coord
                    .start_session(
                        SessionId::const_new::<13>(),
                        wf,
                        initial_ctx,
                        GuardTag::const_new::<1>(),
                    )
                    .ok()?,
            );

            let TickOutcome::Completed(exit_tokens) = drive_until_quiescent(&mut coord, 16)? else {
                return None;
            };
            let final_ctx = coord.contexts().get(*exit_tokens[0].data())?;
            assert_eq!(final_ctx.items(), &["goal:stream", "streamed_ok"]);

            let recorded = coord.worker().transport().recorded();
            assert_eq!(recorded.len(), 1);
            let wire: serde_json::Value = serde_json::from_str(recorded[0].body.as_str()).ok()?;
            assert_eq!(wire.get("stream").and_then(serde_json::Value::as_bool), Some(true));
            assert_eq!(
                wire.get("prompt_cache_key").and_then(serde_json::Value::as_str),
                Some("symbiote-stream-cache-v1")
            );

            let usage = coord.worker().last_usage()?;
            assert_eq!(usage.input_tokens(), TokenCount::const_new::<1_000>());
            assert_eq!(usage.cached_input_tokens(), TokenCount::const_new::<600>());
            assert_eq!(usage.output_tokens(), TokenCount::const_new::<200>());
            assert_eq!(usage.reasoning_tokens(), TokenCount::const_new::<50>());
            assert_eq!(coord.worker().total_usage(), usage);
            // 400 uncached * 2 + 600 cached * 0.5 + 200 out * 10 = 800 + 300 + 2000 = 3100 micros.
            assert_eq!(coord.worker().last_cost(), Some(CostMicros::const_new::<3_100>()));
            assert_eq!(coord.worker().total_cost(), CostMicros::const_new::<3_100>());
            Some(())
        });
    assert_eq!(checked, Some(()));
}

/// Bound to `spec/features/adapter-llm.feature` (`@ALLM-14`).
#[test]
fn allm_14_open_responses_structured_tool_call_execution_and_validation() {
    let checked = default_config()
        .zip(sample_tool_definitions())
        .zip(single_step_workflow(CapabilityId::const_new::<1>()))
        .zip(Context::try_new(vec!["goal:tool".to_owned()]).ok())
        .and_then(|(((base_cfg, tools), wf), initial_ctx)| {
            let cfg = base_cfg.with_tools(tools);
            let body = json!({
                "id": "resp_tool_14",
                "status": "completed",
                "output": [
                    {
                        "type": "function_call",
                        "call_id": "call_aux_1",
                        "name": "inspect_context",
                        "status": "completed",
                        "arguments": "{\"key\":\"goal:tool\"}"
                    },
                    {
                        "type": "function_call",
                        "call_id": "call_resp_2",
                        "name": PROVIDER_RESPONSE_SCHEMA_NAME,
                        "status": "completed",
                        "arguments": "{\"outcome\":1,\"context_delta\":[\"tool_driven\"]}"
                    }
                ]
            })
            .to_string();
            let mut transport = FakeHttpTransport::new();
            transport.push_json_ok(response_body(body)?);

            let mut coord =
                build_coordinator(cfg, transport, InMemoryPatternCatalog::new(), Vec::new());
            drop(
                coord
                    .start_session(
                        SessionId::const_new::<14>(),
                        wf,
                        initial_ctx,
                        GuardTag::const_new::<1>(),
                    )
                    .ok()?,
            );

            let TickOutcome::Completed(exit_tokens) = drive_until_quiescent(&mut coord, 16)? else {
                return None;
            };
            let final_ctx = coord.contexts().get(*exit_tokens[0].data())?;
            assert_eq!(final_ctx.items(), &["goal:tool", "tool_driven"]);

            let wire: serde_json::Value =
                serde_json::from_str(coord.worker().transport().recorded()[0].body.as_str())
                    .ok()?;
            assert_eq!(
                wire.pointer("/tools/0/type").and_then(serde_json::Value::as_str),
                Some("function")
            );
            assert_eq!(
                wire.pointer("/tools/0/name").and_then(serde_json::Value::as_str),
                Some("inspect_context")
            );
            assert_eq!(coord.worker().last_tool_calls().len(), 2);
            assert_eq!(coord.worker().last_tool_calls()[0].name.as_str(), "inspect_context");
            assert_eq!(coord.worker().last_tool_calls()[0].arguments, json!({"key": "goal:tool"}));
            Some(())
        });
    assert_eq!(checked, Some(()));
}

fn gemini_text_response_json(
    text: &str,
    prompt_tokens: u64,
    cached_tokens: u64,
    candidates_tokens: u64,
    thoughts_tokens: u64,
) -> String {
    json!({
        "candidates": [{
            "content": { "role": "model", "parts": [{"text": text}] },
            "finishReason": "STOP"
        }],
        "usageMetadata": {
            "promptTokenCount": prompt_tokens,
            "cachedContentTokenCount": cached_tokens,
            "candidatesTokenCount": candidates_tokens,
            "thoughtsTokenCount": thoughts_tokens
        }
    })
    .to_string()
}

/// Bound to `spec/features/adapter-llm.feature` (`@ALLM-15`).
#[test]
fn allm_15_native_gemini_generate_content_session_with_cache_splice_and_accounting() {
    let checked = default_gemini_config()
        .zip(GeminiCachedContentName::try_new("cachedContents/symbiote-15".to_owned()).ok())
        .zip(PatternId::try_new("core/gemini_verify".to_owned()).ok())
        .zip(single_step_workflow(CapabilityId::const_new::<1>()))
        .zip(single_step_workflow(CapabilityId::const_new::<2>()))
        .zip(Context::try_new(vec!["goal:gemini".to_owned()]).ok())
        .and_then(|(((((base_cfg, cached), pattern_id), root_wf), child_wf), initial_ctx)| {
            let cfg = base_cfg.with_cached_content(cached).with_pricing(sample_pricing());
            let mut catalog = InMemoryPatternCatalog::new();
            catalog
                .register(Pattern::new(pattern_id.clone(), PatternVersion::const_new::<1>(), child_wf))
                .ok()?;

            let step1 = gemini_text_response_json(
                r#"{"outcome":1,"context_delta":["gem_plan"],"expansion":{"PatternRef":{"id":"core/gemini_verify","version":1}}}"#,
                1_000,
                800,
                100,
                50,
            );
            let step2 = gemini_text_response_json(
                r#"{"outcome":1,"context_delta":["gem_done"],"expansion":null}"#,
                500,
                200,
                50,
                0,
            );

            let mut transport = FakeHttpTransport::new();
            transport.push_json_ok(response_body(step1)?);
            transport.push_json_ok(response_body(step2)?);

            let worker = GeminiWorkerPort::new(cfg, transport, vec![pattern_id]);
            let mut coord = Coordinator::new(
                InMemoryEventLogStore::new(),
                catalog,
                worker,
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<4>(), CausalFifoRanker),
                ContextStore::new(),
            );
            drop(
                coord
                    .start_session(
                        SessionId::const_new::<15>(),
                        root_wf,
                        initial_ctx,
                        GuardTag::const_new::<1>(),
                    )
                    .ok()?,
            );

            let TickOutcome::Completed(exit_tokens) = drive_any_until_quiescent(&mut coord, 32)? else {
                return None;
            };
            let final_ctx = coord.contexts().get(*exit_tokens[0].data())?;
            assert_eq!(final_ctx.items(), &["goal:gemini", "gem_plan", "gem_done"]);

            let spliced = coord.view().event_log().accepted().iter().any(|accepted| {
                matches!(
                    accepted.payload(),
                    Fact::SpliceAdmitted { new_revision, .. } if *new_revision > RevisionId::const_new::<1>()
                )
            });
            assert!(spliced);

            let recorded = coord.worker().transport().recorded();
            assert_eq!(recorded.len(), 2);
            for req in recorded {
                assert_eq!(
                    req.url.as_str(),
                    "https://generativelanguage.googleapis.com/v1beta/models/gemini-2.5-pro:generateContent"
                );
                assert!(req.headers.iter().any(|h| h.name.as_str() == "x-goog-api-key"));
                let wire: serde_json::Value = serde_json::from_str(req.body.as_str()).ok()?;
                assert_eq!(
                    wire.get("cachedContent").and_then(serde_json::Value::as_str),
                    Some("cachedContents/symbiote-15")
                );
                assert_eq!(
                    wire.pointer("/generationConfig/responseMimeType")
                        .and_then(serde_json::Value::as_str),
                    Some("application/json")
                );
                assert!(wire.pointer("/generationConfig/responseSchema").is_some());
            }

            let totals = coord.worker().total_usage();
            assert_eq!(totals.input_tokens(), TokenCount::const_new::<1_500>());
            assert_eq!(totals.cached_input_tokens(), TokenCount::const_new::<1_000>());
            assert_eq!(totals.output_tokens(), TokenCount::const_new::<200>());
            assert_eq!(totals.reasoning_tokens(), TokenCount::const_new::<50>());
            assert!(coord.worker().total_cost() > CostMicros::ZERO);
            Some(())
        });
    assert_eq!(checked, Some(()));
}

/// Assert that incomplete Gemini streams (empty or carrying model output after
/// `STOP`) fail their `Job` with [`FailureKind::CapabilityError`].
fn assert_incomplete_gemini_streams_fail_job(
    cfg: &GeminiConfig,
    wf: &WorkflowNet<CapabilityId, GuardTag>,
    initial_ctx: &Context<String>,
    incomplete_streams: &[String],
) -> Option<()> {
    for bad_sse in incomplete_streams {
        let mut transport = FakeHttpTransport::new();
        transport.push_json_ok(response_body(bad_sse.clone())?);
        let mut coord = Coordinator::new(
            InMemoryEventLogStore::new(),
            InMemoryPatternCatalog::new(),
            GeminiWorkerPort::new(cfg.clone(), transport, Vec::new()),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<4>(), CausalFifoRanker),
            ContextStore::new(),
        );
        let tag = GuardTag::const_new::<1>();
        drop(
            coord
                .start_session(SessionId::const_new::<15>(), wf.clone(), initial_ctx.clone(), tag)
                .ok()?,
        );
        assert_eq!(drive_any_until_quiescent(&mut coord, 16)?, TickOutcome::Idle);
        assert!(coord.view().event_log().accepted().iter().any(|event| matches!(
            event.payload(),
            Fact::JobFailed { reason: FailureKind::CapabilityError, .. }
        )));
        assert_eq!(coord.worker().last_usage(), None);
        assert_eq!(coord.worker().last_tool_calls(), &[]);
    }
    Some(())
}

/// Bound to `spec/features/adapter-llm.feature` (`@ALLM-16`).
#[test]
fn allm_16_native_gemini_sse_streaming_and_function_call_execution() {
    let checked = default_gemini_config()
        .zip(sample_tool_definitions())
        .zip(single_step_workflow(CapabilityId::const_new::<1>()))
        .zip(Context::try_new(vec!["goal:gem-sse".to_owned()]).ok())
        .and_then(|(((base_cfg, tools), wf), initial_ctx)| {
            let cfg = base_cfg.with_streaming(true).with_tools(tools).with_pricing(sample_pricing());
            let chunk1 = json!({
                "candidates": [{
                    "content": {
                        "role": "model",
                        "parts": [{
                            "functionCall": {
                                "id": "fc_1",
                                "name": "inspect_context",
                                "args": {"key": "goal:gem-sse"}
                            }
                        }]
                    }
                }]
            });
            let chunk2 = json!({
                "candidates": [{
                    "content": {
                        "role": "model",
                        "parts": [{
                            "functionCall": {
                                "id": "fc_2",
                                "name": PROVIDER_RESPONSE_SCHEMA_NAME,
                                "args": {"outcome": 1, "context_delta": ["gem_stream_tool"]}
                            }
                        }]
                    },
                    "finishReason": "STOP"
                }],
                "usageMetadata": {
                    "promptTokenCount": 400,
                    "cachedContentTokenCount": 100,
                    "candidatesTokenCount": 80
                }
            });
            let usage_only = json!({
                "usageMetadata": {
                    "promptTokenCount": 400,
                    "cachedContentTokenCount": 120,
                    "candidatesTokenCount": 80
                }
            });
            let sse = format!("data: {chunk1}\n\ndata: {chunk2}\n\ndata: {usage_only}\n\n");
            let incomplete = [String::new(), format!("{sse}data: {chunk1}\n\n")];
            assert_incomplete_gemini_streams_fail_job(&cfg, &wf, &initial_ctx, &incomplete)?;
            let mut transport = FakeHttpTransport::new();
            transport.push_json_ok(response_body(sse)?);

            let worker = GeminiWorkerPort::new(cfg, transport, Vec::new());
            let mut coord = Coordinator::new(
                InMemoryEventLogStore::new(),
                InMemoryPatternCatalog::new(),
                worker,
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<4>(), CausalFifoRanker),
                ContextStore::new(),
            );
            drop(
                coord
                    .start_session(
                        SessionId::const_new::<16>(),
                        wf,
                        initial_ctx,
                        GuardTag::const_new::<1>(),
                    )
                    .ok()?,
            );

            let TickOutcome::Completed(exit_tokens) = drive_any_until_quiescent(&mut coord, 16)? else {
                return None;
            };
            let final_ctx = coord.contexts().get(*exit_tokens[0].data())?;
            assert_eq!(final_ctx.items(), &["goal:gem-sse", "gem_stream_tool"]);

            let recorded = coord.worker().transport().recorded();
            assert_eq!(
                recorded[0].url.as_str(),
                "https://generativelanguage.googleapis.com/v1beta/models/gemini-2.5-pro:streamGenerateContent?alt=sse"
            );
            let wire: serde_json::Value = serde_json::from_str(recorded[0].body.as_str()).ok()?;
            assert_eq!(
                wire.pointer("/tools/0/functionDeclarations/0/name")
                    .and_then(serde_json::Value::as_str),
                Some("inspect_context")
            );
            assert_eq!(coord.worker().last_tool_calls().len(), 2);
            assert_eq!(
                coord.worker().last_usage().map(symbiote_adapter_llm::TokenUsage::cached_input_tokens),
                Some(TokenCount::const_new::<120>())
            );
            Some(())
        });
    assert_eq!(checked, Some(()));
}

/// Bound to `spec/features/adapter-llm.feature` (`@ALLM-17`).
#[test]
fn allm_17_gemini_api_key_redacted_isolated_in_curl_stdin_and_rejected_on_plaintext_remote() {
    let checked = default_gemini_config().and_then(|cfg| {
        let cfg_debug = format!("{cfg:?}");
        assert!(cfg_debug.contains("GeminiApiKey(<redacted>)"));
        assert!(!cfg_debug.contains("AIza-scenario-secret-key"));

        let url = cfg.validate_endpoint().ok()?;
        assert!(!url.as_str().contains("AIza-scenario-secret-key"));
        let key = cfg.api_key()?.clone();
        let headers = HttpHeaders::for_gemini_json_request(Some(key.clone()));
        let body =
            HttpBody::from_str(r#"{"contents":[{"role":"user","parts":[{"text":"hi"}]}]}"#).ok()?;
        let req = HttpRequest { url, headers, body, timeout_secs: cfg.timeout_secs };
        let req_debug = format!("{req:?}");
        assert!(req_debug.contains("<redacted>"));
        assert!(!req_debug.contains("AIza-scenario-secret-key"));

        let mut runner = FakeProcessRunner::new();
        runner.push_stdout("{\"candidates\":[]}\n200");
        let mut transport = CurlHttpTransport::new(runner);
        assert_eq!(
            transport.post_json(&req),
            Ok(HttpResponse {
                status_code: HttpStatusCode::OK,
                body: response_body("{\"candidates\":[]}")?,
            })
        );

        let spec = &transport.runner().recorded()[0];
        assert_eq!(spec.program.as_str(), "curl");
        assert!(spec.args.iter().any(|arg| arg == "-K"));
        assert!(spec.args.iter().any(|arg| arg == "-"));
        assert!(!spec.args.iter().any(|arg| arg.contains("AIza-scenario-secret-key")));
        assert!(!spec.args.iter().any(|arg| arg.contains("x-goog-api-key")));
        assert!(spec.stdin.contains("header = \"x-goog-api-key: AIza-scenario-secret-key\""));

        let remote_http = EndpointUrl::from_str("http://api.example.com/v1beta").ok()?;
        let model = ModelName::from_str("gemini-2.5-pro").ok()?;
        assert!(GeminiConfig::new(remote_http, model).with_api_key(key).is_err());
        Some(())
    });
    assert_eq!(checked, Some(()));
}

struct GeminiCancelScenarioSpawner {
    held_cancelled: Arc<AtomicBool>,
    sibling_ready: Arc<AtomicBool>,
}

impl HttpTransportSpawner for GeminiCancelScenarioSpawner {
    type Handle = ControllableHttpHandle;

    fn spawn_post_json(&mut self, request: &HttpRequest) -> Result<Self::Handle, TransportError> {
        let body = request.body.as_str();
        if body.contains("CapabilityId: 1\\n") {
            let resp_body = HttpResponseBody::try_new(
                json!({
                    "candidates": [{
                        "content": {
                            "role": "model",
                            "parts": [{"text": r#"{"outcome":1,"context_delta":[]}"#}]
                        },
                        "finishReason": "STOP"
                    }]
                })
                .to_string(),
            )
            .map_err(|err| TransportError::InvalidResponse(err.to_string()))?;
            return Ok(ControllableHttpHandle {
                ready: Arc::new(AtomicBool::new(true)),
                response: Some(HttpResponse { status_code: HttpStatusCode::OK, body: resp_body }),
                cancelled: Arc::new(AtomicBool::new(false)),
            });
        }
        if body.contains("CapabilityId: 2\\n") {
            return Ok(ControllableHttpHandle {
                ready: Arc::new(AtomicBool::new(false)),
                response: None,
                cancelled: Arc::clone(&self.held_cancelled),
            });
        }
        let resp_body = HttpResponseBody::try_new(
            json!({
                "candidates": [{
                    "content": {
                        "role": "model",
                        "parts": [{"text": r#"{"outcome":1,"context_delta":["gemini-sibling"]}"#}]
                    },
                    "finishReason": "STOP"
                }],
                "usageMetadata": {
                    "promptTokenCount": 300,
                    "cachedContentTokenCount": 150,
                    "candidatesTokenCount": 40
                }
            })
            .to_string(),
        )
        .map_err(|err| TransportError::InvalidResponse(err.to_string()))?;
        Ok(ControllableHttpHandle {
            ready: Arc::clone(&self.sibling_ready),
            response: Some(HttpResponse { status_code: HttpStatusCode::OK, body: resp_body }),
            cancelled: Arc::new(AtomicBool::new(false)),
        })
    }
}

/// Bound to `spec/features/adapter-llm.feature` (`@ALLM-18`).
#[test]
fn allm_18_concurrent_gemini_worker_cancels_in_flight_job_while_sibling_succeeds() {
    let checked = default_gemini_config()
        .zip(
            fan_out_join(
                CapabilityId::const_new::<1>(),
                vec![CapabilityId::const_new::<2>(), CapabilityId::const_new::<3>()],
                CapabilityId::const_new::<4>(),
            )
            .ok(),
        )
        .and_then(|(base_cfg, workflow)| {
            let cfg = base_cfg.with_pricing(sample_pricing());
            let held_cancelled = Arc::new(AtomicBool::new(false));
            let sibling_ready = Arc::new(AtomicBool::new(false));
            let spawner = GeminiCancelScenarioSpawner {
                held_cancelled: Arc::clone(&held_cancelled),
                sibling_ready: Arc::clone(&sibling_ready),
            };

            let worker = ConcurrentGeminiWorkerPort::new(cfg, spawner, Vec::new());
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
                        SessionId::const_new::<18>(),
                        workflow,
                        Context::empty(),
                        GuardTag::const_new::<1>(),
                    )
                    .ok()?,
            );

            let blocked = drive_until_blocked(&mut coord, 32)?;
            assert!(matches!(
                blocked,
                TickOutcome::Blocked(counts) if counts.admitted().as_usize() == 2
            ));
            assert_eq!(coord.worker().in_flight_count(), 2);

            let held_job = JobId::const_new::<2>();
            let sibling_job = JobId::const_new::<3>();
            drop(coord.request_cancel(held_job).ok()?);
            drop(drive_until_blocked(&mut coord, 16)?);
            assert!(held_cancelled.load(Ordering::Acquire));
            assert_eq!(
                coord.view().job(held_job).map(symbiote_kernel::JobRecord::phase),
                Some(JobPhase::Cancelled)
            );

            sibling_ready.store(true, Ordering::Release);
            let terminal = drive_concurrent_until_terminal(&mut coord, Duration::from_secs(5))?;
            assert_eq!(terminal, TickOutcome::Idle);
            assert_eq!(
                coord.view().job(sibling_job).map(symbiote_kernel::JobRecord::phase),
                Some(JobPhase::Succeeded)
            );
            assert_eq!(
                coord
                    .worker()
                    .last_usage()
                    .map(symbiote_adapter_llm::TokenUsage::cached_input_tokens),
                Some(TokenCount::const_new::<150>())
            );
            assert!(coord.worker().total_cost() > CostMicros::ZERO);
            Some(())
        });
    assert_eq!(checked, Some(()));
}

#[test]
fn recorded_prompt_is_the_prompt_that_was_sent_after_a_catalog_change() {
    use symbiote_kernel::ArtifactDigest;
    use symbiote_runtime::{ProducerDescriptor, ProducerDescriptorLookup};

    let mut transport = FakeHttpTransport::new();
    for _ in 0..2 {
        let reply = completed_response_json(r#"{"outcome":1,"context_delta":[],"expansion":null}"#);
        transport.push_json_ok(response_body(reply).expect("body"));
    }
    let config = default_config().expect("config");
    let clock = symbiote_runtime::ManualClock::new();
    let worker = OpenResponsesWorkerPort::with_clock(config, transport, clock, vec![]);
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
    let prompt = |request: &HttpRequest| {
        let sent: serde_json::Value = serde_json::from_str(request.body.as_str()).expect("json");
        json!({"instructions": sent["instructions"], "input": sent["input"]}).to_string()
    };
    let recorded = coord.worker().transport().recorded();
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
fn gemini_recorded_prompt_is_the_prompt_that_was_sent_after_a_catalog_change() {
    use symbiote_kernel::ArtifactDigest;
    use symbiote_runtime::{ProducerDescriptor, ProducerDescriptorLookup};

    let mut transport = FakeHttpTransport::new();
    for _ in 0..2 {
        let reply = gemini_text_response_json(
            r#"{"outcome":1,"context_delta":[],"expansion":null}"#,
            100,
            0,
            20,
            0,
        );
        transport.push_json_ok(response_body(reply).expect("body"));
    }
    let config = default_gemini_config().expect("config");
    let clock = symbiote_runtime::ManualClock::new();
    let worker = GeminiWorkerPort::with_clock(config, transport, clock, vec![]);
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
    let started = coord.start_session(SessionId::const_new::<2>(), workflow, Context::empty(), tag);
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
    let prompt = |request: &HttpRequest| {
        let sent: serde_json::Value = serde_json::from_str(request.body.as_str()).expect("json");
        let sys = sent.pointer("/systemInstruction/parts/0/text").cloned().unwrap_or(json!(null));
        let cached = sent.get("cachedContent").cloned().unwrap_or(json!(null));
        let input = sent.pointer("/contents/0/parts/0/text").cloned().unwrap_or(json!(null));
        json!({"systemInstruction": sys, "cachedContent": cached, "input": input}).to_string()
    };
    let recorded = coord.worker().transport().recorded();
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

fn remaining_server_budget(deadline: Instant) -> Result<Duration, String> {
    deadline
        .checked_duration_since(Instant::now())
        .filter(|remaining| !remaining.is_zero())
        .ok_or_else(|| "loopback server deadline reached".to_owned())
}

fn read_single_http_request_target(
    stream: &mut std::net::TcpStream,
    deadline: Instant,
) -> Result<String, String> {
    use std::io::Read as _;

    let mut buf = Vec::new();
    let mut chunk = [0u8; 1024];
    let header_end = loop {
        let remaining = remaining_server_budget(deadline)?;
        stream
            .set_read_timeout(Some(remaining))
            .map_err(|err| format!("loopback set_read_timeout failed: {err}"))?;
        let read =
            stream.read(&mut chunk).map_err(|err| format!("loopback header read failed: {err}"))?;
        if read == 0 {
            return Err(format!(
                "loopback received premature EOF before HTTP header terminator after {} bytes",
                buf.len()
            ));
        }
        buf.extend_from_slice(&chunk[..read]);
        if let Some(pos) = buf.windows(4).position(|window| window == b"\r\n\r\n") {
            break pos + 4;
        }
        if buf.len() > 65_536 {
            return Err(format!("loopback HTTP headers exceeded 65536 bytes ({})", buf.len()));
        }
    };

    let header_text = core::str::from_utf8(&buf[..header_end])
        .map_err(|err| format!("loopback HTTP headers were not valid UTF-8: {err}"))?;
    let request_line = header_text
        .lines()
        .next()
        .ok_or_else(|| "loopback HTTP request missing request line".to_owned())?;
    let mut parts = request_line.split_whitespace();
    let method = parts
        .next()
        .ok_or_else(|| format!("loopback HTTP request line missing method: {request_line:?}"))?;
    let target = parts
        .next()
        .ok_or_else(|| format!("loopback HTTP request line missing target: {request_line:?}"))?;
    let method_and_target = format!("{method} {target}");
    let mut content_length = 0usize;
    for line in header_text.lines().skip(1) {
        if let Some((name, value)) = line.split_once(':')
            && name.eq_ignore_ascii_case("content-length")
        {
            content_length = value
                .trim()
                .parse::<usize>()
                .map_err(|err| format!("loopback invalid Content-Length {value:?}: {err}"))?;
        }
    }
    let expected_total = header_end
        .checked_add(content_length)
        .ok_or_else(|| "loopback Content-Length overflow".to_owned())?;
    while buf.len() < expected_total {
        let remaining = remaining_server_budget(deadline)?;
        stream
            .set_read_timeout(Some(remaining))
            .map_err(|err| format!("loopback body set_read_timeout failed: {err}"))?;
        let read =
            stream.read(&mut chunk).map_err(|err| format!("loopback body read failed: {err}"))?;
        if read == 0 {
            return Err(format!(
                "loopback received premature EOF in request body: got {} of {content_length} bytes",
                buf.len().saturating_sub(header_end)
            ));
        }
        buf.extend_from_slice(&chunk[..read]);
    }
    Ok(method_and_target)
}

fn spawn_loopback_recorder(
    listener: std::net::TcpListener,
    response_body: &'static str,
    recorded: Arc<Mutex<Vec<String>>>,
    stop: Arc<AtomicBool>,
) -> thread::JoinHandle<Result<(), String>> {
    use std::io::Write as _;

    thread::spawn(move || -> Result<(), String> {
        let accept_deadline = Instant::now() + Duration::from_secs(15);
        while !stop.load(Ordering::Acquire) {
            if Instant::now() >= accept_deadline {
                return Err("loopback server timed out waiting for shutdown".to_owned());
            }
            match listener.accept() {
                Ok((mut stream, _)) => {
                    stream
                        .set_nonblocking(false)
                        .map_err(|err| format!("accepted stream set_nonblocking failed: {err}"))?;
                    let method_and_target =
                        read_single_http_request_target(&mut stream, accept_deadline)?;
                    recorded
                        .lock()
                        .map_err(|_| "recorded request mutex poisoned".to_owned())?
                        .push(method_and_target);
                    let reply = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response_body}",
                        response_body.len()
                    );
                    let write_budget = remaining_server_budget(accept_deadline)?;
                    stream
                        .set_write_timeout(Some(write_budget))
                        .map_err(|err| format!("loopback set_write_timeout failed: {err}"))?;
                    stream
                        .write_all(reply.as_bytes())
                        .map_err(|err| format!("loopback reply write failed: {err}"))?;
                    stream.flush().map_err(|err| format!("loopback reply flush failed: {err}"))?;
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(2));
                }
                Err(err) => return Err(format!("loopback accept failed: {err}")),
            }
        }
        Ok(())
    })
}

fn run_allm_20_child() {
    use std::net::TcpListener;

    const RESPONSE_BODY: &str = r#"{"ok":true}"#;

    for literal_target in ["/v1/responses?region={us,eu}", "/v1/items/[0-2]"] {
        let listener = TcpListener::bind("127.0.0.1:0");
        assert!(listener.is_ok(), "loopback TcpListener bind failed: {listener:?}");
        let Ok(listener) = listener else {
            return;
        };
        let nonblocking = listener.set_nonblocking(true);
        assert!(nonblocking.is_ok(), "set_nonblocking failed: {nonblocking:?}");
        let addr = listener.local_addr();
        assert!(addr.is_ok(), "local_addr failed: {addr:?}");
        let Ok(addr) = addr else {
            return;
        };

        let recorded = Arc::new(Mutex::new(Vec::<String>::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let server = spawn_loopback_recorder(
            listener,
            RESPONSE_BODY,
            Arc::clone(&recorded),
            Arc::clone(&stop),
        );

        let url_str = format!("http://{addr}{literal_target}");
        let checked = EndpointUrl::from_str(&url_str)
            .ok()
            .zip(HttpBody::from_str(r#"{"ping":true}"#).ok())
            .map(|(url, body)| {
                let req = HttpRequest {
                    url,
                    headers: HttpHeaders::for_json_request(None),
                    body,
                    timeout_secs: TimeoutSecs::const_new::<10>(),
                };
                let mut real_transport = CurlHttpTransport::new(StdProcessRunner::new());
                let response = real_transport.post_json(&req);

                let mut fake_runner = FakeProcessRunner::new();
                fake_runner.push_stdout(format!("{RESPONSE_BODY}\n200"));
                let mut fake_transport = CurlHttpTransport::new(fake_runner);
                assert!(fake_transport.post_json(&req).is_ok());
                let fake_spec = &fake_transport.runner().recorded()[0];
                (response, fake_spec.clone())
            });

        stop.store(true, Ordering::Release);
        let server_result = server.join();
        assert!(server_result.is_ok(), "loopback server thread panicked: {server_result:?}");
        if let Ok(inner_result) = server_result {
            assert_eq!(inner_result, Ok(()), "loopback server error: {inner_result:?}");
        }

        let seen = recorded.lock().map_or_default(|guard| guard.clone());
        assert_eq!(
            seen,
            vec![format!("POST {literal_target}")],
            "curl must send exactly one literal POST without glob expansion"
        );
        assert!(checked.is_some());
        if let Some((response, fake_spec)) = checked {
            assert_eq!(
                response.as_ref().map(|r| (r.status_code, r.body.as_str())),
                Ok((HttpStatusCode::OK, RESPONSE_BODY)),
                "real curl response for {url_str}: {response:?}"
            );
            assert!(
                fake_spec.args.iter().any(|arg| arg == "--globoff"),
                "curl argv must include --globoff: {:?}",
                fake_spec.args
            );
        }
    }
}

/// Bound to `spec/features/adapter-llm.feature` (`@ALLM-20`).
#[test]
fn allm_20_curl_disables_url_globbing_for_single_literal_target() {
    use std::process::Command;

    if std::env::var_os("SYMBIOTE_ALLM20_CHILD").is_some() {
        run_allm_20_child();
        return;
    }

    let exe = std::env::current_exe();
    assert!(exe.is_ok());
    if let Ok(exe_path) = exe {
        let output = Command::new(exe_path)
            .args([
                "--exact",
                "allm_20_curl_disables_url_globbing_for_single_literal_target",
                "--nocapture",
            ])
            .env("SYMBIOTE_ALLM20_CHILD", "1")
            .env_remove("HTTP_PROXY")
            .env_remove("http_proxy")
            .env_remove("HTTPS_PROXY")
            .env_remove("https_proxy")
            .env_remove("ALL_PROXY")
            .env_remove("all_proxy")
            .env("NO_PROXY", "127.0.0.1,localhost")
            .env("no_proxy", "127.0.0.1,localhost")
            .output();
        assert!(output.is_ok());
        if let Ok(output) = output {
            assert!(
                output.status.success(),
                "ALLM-20 child failed:\nstdout:\n{}\nstderr:\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }
}
