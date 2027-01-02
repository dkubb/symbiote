#![expect(
    clippy::disallowed_methods,
    reason = "tests exercise real OS clocks, threads, or subprocess fixtures"
)]

use core::str::FromStr;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
use std::sync::{Arc, Barrier, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::json;
use symbiote_atlas::{PatternId, sequence};
use symbiote_context::{Context, EffectiveInput};
use symbiote_kernel::{CapabilityId, FailureKind, JobId, ROOT_SCOPE_ID};
use symbiote_petri::{GuardTag, TransitionId};
use symbiote_runtime::{
    CancelSignal, ClockPort, DispatchedJob, EventId, ExpansionProposal, ManualClock,
    MonotonicInstant, WorkerError, WorkerJobOwnership, WorkerPort, WorkerReport,
};

use super::{
    ConcurrentOpenResponsesWorkerPort, MAX_STOPPING_CANCEL_ATTEMPTS, OpenResponsesWorkerPort,
};
use crate::accounting::{ToolDefinition, ToolDefinitions, ToolDescription, ToolName};
use crate::config::{BearerToken, EndpointUrl, ModelName, OpenResponsesConfig, TimeoutSecs};
use crate::transport::{
    FakeHttpTransport, HttpHeaderName, HttpHeaderValue, HttpRequest, HttpResponse,
    HttpResponseBody, HttpStatusCode, HttpTransport, HttpTransportSpawner, SpawnedHttpRequest,
    TransportError,
};

fn try_body(raw: impl Into<String>) -> Option<HttpResponseBody> {
    HttpResponseBody::try_new(raw.into()).ok()
}

fn with_cancel_event(f: impl FnOnce(EventId)) {
    let checked = EventId::try_new(1, 1).ok().map(f);
    assert_eq!(checked, Some(()));
}

fn push_ok_body(transport: &mut FakeHttpTransport, raw: impl Into<String>) {
    let body = HttpResponseBody::try_new(raw.into());
    assert!(body.is_ok());
    if let Ok(body) = body {
        transport.push_json_ok(body);
    }
}

fn push_status_body(
    transport: &mut FakeHttpTransport,
    status_code: HttpStatusCode,
    raw: impl Into<String>,
) {
    let body = HttpResponseBody::try_new(raw.into());
    assert!(body.is_ok());
    if let Ok(body) = body {
        transport.push_response(HttpResponse { status_code, body });
    }
}

fn sample_config(with_token: bool) -> Option<OpenResponsesConfig> {
    EndpointUrl::from_str("https://api.example.com/v1/")
        .ok()
        .zip(ModelName::from_str("gpt-5.4").ok())
        .and_then(|(base_url, model)| {
            let cfg = OpenResponsesConfig::new(base_url, model);
            if with_token {
                BearerToken::from_str("sk-test-token")
                    .ok()
                    .and_then(|tok| cfg.with_bearer_token(tok).ok())
            } else {
                Some(cfg)
            }
        })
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

fn completed_envelope(output_text: &str) -> String {
    json!({
        "id": "resp_test",
        "status": "completed",
        "output": [
            {"type": "reasoning", "summary": []},
            {
                "type": "message",
                "content": [
                    {"type": "output_text", "text": output_text}
                ]
            }
        ]
    })
    .to_string()
}

mod open_responses_worker_port {
    use super::*;

    fn failure_of(port: &mut impl WorkerPort<String>) -> Option<FailureKind> {
        let job = JobId::const_new::<1>();
        port.dispatch(make_job(job, CapabilityId::const_new::<1>(), vec![])).ok()?;
        assert_eq!(port.poll_report(), Some(WorkerReport::Started { job }));
        match port.poll_report()? {
            WorkerReport::Failed { reason, .. } => Some(reason),
            _ => None,
        }
    }

    fn body_answer(raw: &str) -> FakeHttpTransport {
        let mut transport = FakeHttpTransport::new();
        push_ok_body(&mut transport, raw);
        transport
    }

    /// Characterizes `T-BUG-REQUEST-SIZE-PROOF-OMITS-TOOLS`: the size proof in `transport/types.rs`
    /// says that every valid request fits into `HttpBody`, but it does not count the tools. The
    /// port accepts this config and then refuses each job before it calls the provider.
    #[test]
    fn valid_tools_can_make_every_request_too_large_to_send() {
        let tools_with_schema_of = |bytes: usize| {
            let parameters = json!({"type": "object", "description": "x".repeat(bytes)});
            let tools: Option<Vec<_>> = (0..64)
                .map(|number| {
                    ToolName::from_str(&format!("tool_{number}"))
                        .ok()
                        .zip(ToolDescription::from_str("Look up a record").ok())
                        .map(|(name, text)| {
                            ToolDefinition::new(name, text, parameters.clone(), true)
                        })
                })
                .collect();
            tools.and_then(|tools| ToolDefinitions::try_new(tools).ok())
        };
        for (schema_bytes, reason, sent_requests) in
            [(1_024, None, 1), (16_384, Some(FailureKind::ValidationRejected), 0)]
        {
            let config = sample_config(false)
                .zip(tools_with_schema_of(schema_bytes))
                .map(|(config, tools)| config.with_tools(tools));
            assert!(config.is_some(), "64 tools of {schema_bytes} bytes are a valid config");

            let outcome = config.map(|config| {
                let answer =
                    completed_envelope(r#"{"outcome":1,"context_delta":[],"expansion":null}"#);
                let mut port =
                    OpenResponsesWorkerPort::new(config, body_answer(&answer), Vec::new());
                let reason = failure_of(&mut port);
                (reason, port.transport().recorded().len())
            });

            assert_eq!(outcome, Some((reason, sent_requests)), "{schema_bytes} bytes per tool");
        }
    }

    #[test]
    fn open_responses_stream_without_events_is_a_provider_failure() {
        for raw in ["", ": keep-alive\n\n", "data: [DONE]\n\n"] {
            let reason = sample_config(false).and_then(|config| {
                let config = config.with_streaming(true);
                failure_of(&mut OpenResponsesWorkerPort::new(config, body_answer(raw), Vec::new()))
            });
            assert_eq!(
                reason,
                Some(FailureKind::CapabilityError),
                "an OpenResponses stream without events (`{raw:?}`) is a provider failure"
            );
        }
    }

    #[test]
    fn open_responses_non_streaming_empty_http_200_body_remains_validation_rejected() {
        let reason = sample_config(false).and_then(|config| {
            failure_of(&mut OpenResponsesWorkerPort::new(config, body_answer(""), Vec::new()))
        });
        assert_eq!(reason, Some(FailureKind::ValidationRejected));
    }

    #[test]
    fn exposes_accessors_and_updates_catalog_ids() {
        let checked = sample_config(false)
            .zip(PatternId::try_new("core/expand".to_owned()).ok())
            .map(|(cfg, pid)| {
                let mut port =
                    OpenResponsesWorkerPort::new(cfg, FakeHttpTransport::new(), Vec::new());
                assert_eq!(port.config().model.as_str(), "gpt-5.4");
                assert_eq!(port.transport().remaining(), 0);
                push_ok_body(port.transport_mut(), "{}");
                assert_eq!(port.transport().remaining(), 1);
                assert_eq!(port.catalog_ids(), &[]);
                assert_eq!(port.pending_count(), 0);

                port.set_catalog_ids(vec![pid.clone()]);
                assert_eq!(port.catalog_ids(), &[pid]);
            });
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn assemble_open_responses_http_request_rejects_empty_body() {
        let checked = sample_config(false).and_then(|cfg| {
            cfg.base_url().responses_url().ok().map(|url| {
                let err = super::super::assemble_open_responses_http_request(
                    &cfg,
                    url.clone(),
                    String::new(),
                );
                assert_eq!(err, Err(FailureKind::ValidationRejected));
                let ok =
                    super::super::assemble_open_responses_http_request(&cfg, url, "{}".to_owned());
                assert!(ok.is_ok());
            })
        });
        assert_eq!(checked, Some(()));
    }

    mod worker_port {
        use super::*;

        #[test]
        fn executes_success_with_bearer_header_reasoning_ignored_and_inline_expansion() {
            let setup =
                sample_config(true).zip(sequence(vec![CapabilityId::const_new::<9>()]).ok());
            let checked = setup.and_then(|(cfg, workflow)| {
                serde_json::to_value(&workflow).ok().map(|wf_json| {
                    let provider_payload = json!({
                        "outcome": 1,
                        "context_delta": ["step-done"],
                        "expansion": { "InlineWorkflow": wf_json }
                    });

                    let mut transport = FakeHttpTransport::new();
                    push_ok_body(&mut transport, completed_envelope(&provider_payload.to_string()));
                    let mut port = OpenResponsesWorkerPort::new(cfg, transport, Vec::new());

                    let job = make_job(
                        JobId::const_new::<1>(),
                        CapabilityId::const_new::<2>(),
                        vec!["seed"],
                    );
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

                    let recorded = port.transport().recorded();
                    assert_eq!(recorded.len(), 1);
                    assert_eq!(
                        recorded[0].url.as_str(),
                        "https://api.example.com/v1/responses"
                    );
                    assert!(recorded[0].headers.iter().any(|header| {
                        header.name == HttpHeaderName::AUTHORIZATION
                            && matches!(
                                &header.value,
                                HttpHeaderValue::Bearer(tok) if tok.expose_secret() == "sk-test-token"
                            )
                    }));
                })
            });
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn maps_transport_http_gateway_and_validation_failures_accurately() {
            let checked = sample_config(false).map(|cfg| {
                let mut transport = FakeHttpTransport::new();
                // Job 1: transport timeout -> TimedOut.
                transport.push_error(TransportError::TimedOut("deadline".to_owned()));
                // Job 2: transport IO failure -> CapabilityError.
                transport.push_error(TransportError::IoFailed("connection reset".to_owned()));
                // Job 3: HTTP 408 -> TimedOut.
                push_status_body(&mut transport, HttpStatusCode::REQUEST_TIMEOUT, "timeout");
                // Job 4: HTTP 429 -> CapabilityError.
                push_status_body(
                    &mut transport,
                    HttpStatusCode::const_new::<429>(),
                    "rate limited",
                );
                // Job 5: HTTP 500 -> CapabilityError.
                push_status_body(
                    &mut transport,
                    HttpStatusCode::const_new::<500>(),
                    "server error",
                );
                // Job 6: HTTP 200 non-JSON body -> ValidationRejected.
                push_ok_body(&mut transport, "not-json");
                // Job 7: HTTP 200 API error object -> CapabilityError.
                push_ok_body(
                    &mut transport,
                    json!({
                        "id": "r7",
                        "status": "failed",
                        "error": {"code": "overloaded", "message": "busy"}
                    })
                    .to_string(),
                );
                // Job 8: HTTP 200 refusal content part -> ValidationRejected.
                push_ok_body(
                    &mut transport,
                    json!({
                        "id": "r8",
                        "status": "completed",
                        "output": [{
                            "type": "message",
                            "content": [{"type": "refusal", "refusal": "policy"}]
                        }]
                    })
                    .to_string(),
                );
                // Job 9: HTTP 200 invalid GuardTag (0) -> ValidationRejected.
                push_ok_body(
                    &mut transport,
                    completed_envelope(r#"{"outcome":0,"context_delta":[]}"#),
                );
                // Job 10: HTTP 100 informational -> CapabilityError (not TimedOut).
                push_status_body(&mut transport, HttpStatusCode::const_new::<100>(), "continue");

                let mut port = OpenResponsesWorkerPort::new(cfg, transport, Vec::new());
                let expected = [
                    (JobId::const_new::<1>(), FailureKind::TimedOut),
                    (JobId::const_new::<2>(), FailureKind::CapabilityError),
                    (JobId::const_new::<3>(), FailureKind::TimedOut),
                    (JobId::const_new::<4>(), FailureKind::CapabilityError),
                    (JobId::const_new::<5>(), FailureKind::CapabilityError),
                    (JobId::const_new::<6>(), FailureKind::ValidationRejected),
                    (JobId::const_new::<7>(), FailureKind::CapabilityError),
                    (JobId::const_new::<8>(), FailureKind::ValidationRejected),
                    (JobId::const_new::<9>(), FailureKind::ValidationRejected),
                    (JobId::const_new::<10>(), FailureKind::CapabilityError),
                ];

                for (job_id, reason) in expected {
                    assert_eq!(
                        port.dispatch(make_job(job_id, CapabilityId::const_new::<1>(), vec![])),
                        Ok(())
                    );
                    assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: job_id }));
                    assert_eq!(
                        port.poll_report(),
                        Some(WorkerReport::Failed { job: job_id, reason })
                    );
                }
                assert_eq!(port.poll_report(), None);
                assert_eq!(port.transport().recorded().len(), 10);
            });
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn pre_execution_cancel_emits_cancel_acknowledged_and_failed_without_http_call() {
            let checked = sample_config(false).map(|cfg| {
                let mut transport = FakeHttpTransport::new();
                push_ok_body(
                    &mut transport,
                    completed_envelope(r#"{"outcome":1,"context_delta":[]}"#),
                );
                let mut port = OpenResponsesWorkerPort::new(cfg, transport, Vec::new());

                with_cancel_event(|cancel_event| {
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
                    assert_eq!(port.transport().recorded(), []);
                    assert_eq!(port.transport().remaining(), 1);
                });
            });
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn retains_unacknowledged_reports_and_tracks_job_ownership() {
            let checked = sample_config(false).map(|cfg| {
                let mut transport = FakeHttpTransport::new();
                push_ok_body(
                    &mut transport,
                    completed_envelope(r#"{"outcome":1,"context_delta":["llm-ok"]}"#),
                );
                let mut port = OpenResponsesWorkerPort::new(cfg, transport, Vec::new());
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
                    context_delta: vec!["llm-ok".to_owned()],
                    expansion: None,
                };
                assert_eq!(port.poll_durable_report(), Some(succeeded.clone()));
                assert_eq!(port.job_ownership(j1), WorkerJobOwnership::Owned);
                assert_eq!(port.poll_durable_report(), Some(succeeded.clone()));
                assert_eq!(port.poll_report(), Some(succeeded));
                assert_eq!(port.job_ownership(j1), WorkerJobOwnership::Unknown);
                assert_eq!(port.poll_durable_report(), None);
            });
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn enforces_propagated_deadline_budget_and_transport_timeout_clamp() {
            use symbiote_runtime::{EpochMillis, JobDeadlineTarget};

            struct BudgetRecordingTransport {
                cap: TimeoutSecs,
                clock: Arc<ManualClock>,
                advance_on_call_ms: u64,
                observed: Vec<(TimeoutSecs, u64)>,
                invocations: usize,
            }

            impl HttpTransport for BudgetRecordingTransport {
                fn max_timeout_secs(&self) -> Option<TimeoutSecs> {
                    Some(self.cap)
                }

                fn post_json(
                    &mut self,
                    _request: &HttpRequest,
                ) -> Result<HttpResponse, TransportError> {
                    self.invocations += 1;
                    let _ = self.clock.advance_millis(self.advance_on_call_ms);
                    let body = HttpResponseBody::try_new(completed_envelope(
                        r#"{"outcome":1,"context_delta":["late"]}"#,
                    ))
                    .map_err(|err| TransportError::InvalidResponse(err.to_string()))?;
                    Ok(HttpResponse { status_code: HttpStatusCode::OK, body })
                }

                fn post_json_with_budget(
                    &mut self,
                    request: &HttpRequest,
                    budget_ms: u64,
                ) -> Result<HttpResponse, TransportError> {
                    self.observed.push((request.timeout_secs, budget_ms));
                    self.post_json(request)
                }
            }

            let checked = sample_config(false).map(|mut cfg| {
                let origin = EpochMillis::from_millis(1_700_000_000_000);
                let clock = Arc::new(ManualClock::at_epoch(MonotonicInstant::ZERO, origin));
                cfg.timeout_secs = TimeoutSecs::const_new::<10>();
                let cap = TimeoutSecs::const_new::<2>();
                let transport = BudgetRecordingTransport {
                    cap,
                    clock: Arc::clone(&clock),
                    advance_on_call_ms: 300,
                    observed: Vec::new(),
                    invocations: 0,
                };
                let mut port = OpenResponsesWorkerPort::with_clock(
                    cfg,
                    transport,
                    Arc::clone(&clock),
                    Vec::new(),
                );
                let target = JobDeadlineTarget {
                    scope: ROOT_SCOPE_ID,
                    transition: TransitionId::const_new::<1>(),
                    capability: CapabilityId::const_new::<1>(),
                };
                let durable_deadline = port.next_job_deadline(target);
                assert_eq!(durable_deadline, Some(origin.saturating_add_millis(2_000)));
                assert_eq!(port.current_epoch_millis(), Some(origin));

                // 1_800 ms elapse before execution starts -> transport gets 200 ms budget;
                // +300 ms call time reaches 2_100 ms -> TimedOut.
                let j1 = JobId::const_new::<1>();
                let mut job1 = make_job(j1, CapabilityId::const_new::<1>(), vec!["seed"]);
                job1.deadline_epoch_ms = durable_deadline;
                assert_eq!(port.dispatch(job1), Ok(()));
                assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: j1 }));
                let _ = clock.advance_millis(1_800);
                assert_eq!(
                    port.poll_report(),
                    Some(WorkerReport::Failed { job: j1, reason: FailureKind::TimedOut })
                );
                assert_eq!(port.transport().observed, vec![(TimeoutSecs::const_new::<1>(), 200)]);
                assert_eq!(port.transport().invocations, 1);

                // Pre-expired job fails TimedOut without invoking transport.
                let j2 = JobId::const_new::<2>();
                let mut job2 = make_job(j2, CapabilityId::const_new::<1>(), vec!["expired"]);
                job2.deadline_epoch_ms = durable_deadline;
                assert_eq!(port.dispatch(job2), Ok(()));
                assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: j2 }));
                assert_eq!(
                    port.poll_report(),
                    Some(WorkerReport::Failed { job: j2, reason: FailureKind::TimedOut })
                );
                assert_eq!(port.transport().invocations, 1);
            });
            assert_eq!(checked, Some(()));
        }
    }

    struct ScriptedSyncStopHandle {
        polls: VecDeque<crate::transport::HttpStopStatus>,
    }

    impl SpawnedHttpRequest for ScriptedSyncStopHandle {
        fn try_poll(&mut self) -> Result<Option<HttpResponse>, TransportError> {
            Ok(None)
        }

        fn cancel(&mut self) -> Result<(), TransportError> {
            Ok(())
        }

        fn poll_stop_status(&mut self) -> crate::transport::HttpStopStatus {
            self.polls.pop_front().unwrap_or(crate::transport::HttpStopStatus::ConfirmedStopped)
        }
    }

    enum SyncStep {
        OkResponse {
            advance_ms: u64,
            resp: HttpResponse,
        },
        OkNone,
        Terminal(TransportError),
        Unconfirmed {
            advance_ms: u64,
            error: TransportError,
            stop_handle: Option<crate::transport::BoxedSpawnedHttpRequest>,
        },
    }

    struct MatrixSyncTransport {
        clock: Arc<ManualClock>,
        steps: VecDeque<SyncStep>,
    }

    impl HttpTransport for MatrixSyncTransport {
        fn post_json(&mut self, _request: &HttpRequest) -> Result<HttpResponse, TransportError> {
            Err(TransportError::NoScriptedResponse)
        }

        fn post_json_with_stop_handle(
            &mut self,
            _request: &HttpRequest,
            _budget_ms: Option<u64>,
            _cancelled: Option<&AtomicBool>,
        ) -> Result<Option<HttpResponse>, crate::transport::TransportFailure> {
            match self.steps.pop_front() {
                Some(SyncStep::OkResponse { advance_ms, resp }) => {
                    if advance_ms > 0 {
                        let _ = self.clock.advance_millis(advance_ms);
                    }
                    Ok(Some(resp))
                }
                Some(SyncStep::OkNone) => Ok(None),
                Some(SyncStep::Terminal(err)) => {
                    Err(crate::transport::TransportFailure::Terminal(err))
                }
                Some(SyncStep::Unconfirmed { advance_ms, error, stop_handle }) => {
                    if advance_ms > 0 {
                        let _ = self.clock.advance_millis(advance_ms);
                    }
                    Err(crate::transport::TransportFailure::Unconfirmed { error, stop_handle })
                }
                None => Err(crate::transport::TransportFailure::Terminal(
                    TransportError::NoScriptedResponse,
                )),
            }
        }
    }

    fn sync_ok_http_response() -> Option<HttpResponse> {
        let body = try_body(completed_envelope(r#"{"outcome":1,"context_delta":[]}"#))?;
        Some(HttpResponse { status_code: HttpStatusCode::OK, body })
    }

    fn sync_jid(id: u64) -> JobId {
        let res = JobId::try_from_u64(id);
        assert!(res.is_some(), "invalid test JobId({id})");
        res.unwrap_or(JobId::const_new::<1>())
    }

    fn sync_job_with_deadline(
        id: u64,
        deadline: Option<symbiote_runtime::EpochMillis>,
        payload: &str,
    ) -> DispatchedJob<String> {
        let mut job = make_job(sync_jid(id), CapabilityId::const_new::<1>(), vec![payload]);
        job.deadline_epoch_ms = deadline;
        job
    }

    #[test]
    fn sync_worker_matrix_covers_execute_cancel_ownership_and_retention() {
        use symbiote_runtime::{EpochMillis, WorkerRetentionState};

        use super::super::StoppingCancelAttempts;

        assert!(StoppingCancelAttempts::from_str("1").is_ok());
        assert!(StoppingCancelAttempts::from_str("0").is_err());
        assert!(StoppingCancelAttempts::from_str("nope").is_err());

        let checked = sample_config(false).zip(sync_ok_http_response()).map(|(cfg, resp)| {
            let clock = Arc::new(ManualClock::at_epoch(
                MonotonicInstant::ZERO,
                EpochMillis::from_millis(10_000),
            ));
            let steps = VecDeque::from([
                SyncStep::OkResponse { advance_ms: 0, resp: resp.clone() },
                SyncStep::OkNone,
                SyncStep::Terminal(TransportError::IoFailed("boom".to_owned())),
                SyncStep::OkResponse { advance_ms: 5_000, resp },
            ]);
            let transport = MatrixSyncTransport { clock: Arc::clone(&clock), steps };
            let mut worker = OpenResponsesWorkerPort::with_clock(
                cfg.with_timeout_secs(TimeoutSecs::const_new::<2>()),
                transport,
                Arc::clone(&clock),
                Vec::new(),
            );
            assert_eq!(worker.clock().now_epoch_millis(), EpochMillis::from_millis(10_000));
            assert_eq!(worker.retention_state(), WorkerRetentionState::Clean);

            let big = "x".repeat(140_000);
            assert_eq!(worker.dispatch(sync_job_with_deadline(1, None, &big)), Ok(()));
            assert_eq!(worker.poll_report(), Some(WorkerReport::Started { job: sync_jid(1) }));
            assert_eq!(
                worker.poll_report(),
                Some(WorkerReport::Failed {
                    job: sync_jid(1),
                    reason: FailureKind::ValidationRejected,
                })
            );

            assert_eq!(
                worker.dispatch(sync_job_with_deadline(
                    2,
                    Some(EpochMillis::from_millis(10_000)),
                    "a",
                )),
                Ok(())
            );
            assert_eq!(worker.poll_report(), Some(WorkerReport::Started { job: sync_jid(2) }));
            assert_eq!(
                worker.poll_report(),
                Some(WorkerReport::Failed { job: sync_jid(2), reason: FailureKind::TimedOut })
            );

            assert_eq!(worker.dispatch(sync_job_with_deadline(3, None, "ok")), Ok(()));
            assert_eq!(worker.job_ownership(sync_jid(3)), WorkerJobOwnership::Owned);
            assert_eq!(worker.retention_state(), WorkerRetentionState::RetainingWork);
            let durable = worker.poll_durable_report();
            assert_eq!(durable, Some(WorkerReport::Started { job: sync_jid(3) }));
            assert_eq!(worker.retention_state(), WorkerRetentionState::RetainingWork);
            assert_eq!(worker.job_ownership(sync_jid(3)), WorkerJobOwnership::Owned);
            assert_eq!(worker.poll_report(), Some(WorkerReport::Started { job: sync_jid(3) }));
            assert!(matches!(worker.poll_report(), Some(WorkerReport::Succeeded { .. })));

            with_cancel_event(|cancel_event| {
                assert_eq!(worker.dispatch(sync_job_with_deadline(4, None, "cancel-me")), Ok(()));
                worker.send_cancel(sync_jid(999), CancelSignal::Requested(cancel_event));
                worker.send_cancel(sync_jid(4), CancelSignal::Requested(cancel_event));
                assert_eq!(worker.poll_report(), Some(WorkerReport::Started { job: sync_jid(4) }));
                assert_eq!(worker.job_ownership(sync_jid(4)), WorkerJobOwnership::Owned);
                assert_eq!(worker.retention_state(), WorkerRetentionState::RetainingWork);
                assert_eq!(
                    worker.poll_report(),
                    Some(WorkerReport::CancelAcknowledged { job: sync_jid(4), cancel_event })
                );
                assert_eq!(
                    worker.poll_report(),
                    Some(WorkerReport::Failed { job: sync_jid(4), reason: FailureKind::Cancelled })
                );
            });

            for id in [5u64, 6u64] {
                assert_eq!(worker.dispatch(sync_job_with_deadline(id, None, "err")), Ok(()));
                assert_eq!(worker.poll_report(), Some(WorkerReport::Started { job: sync_jid(id) }));
                assert_eq!(
                    worker.poll_report(),
                    Some(WorkerReport::Failed {
                        job: sync_jid(id),
                        reason: FailureKind::CapabilityError,
                    })
                );
            }

            let future = EpochMillis::from_millis(clock.now_epoch_millis().as_millis() + 1_000);
            assert_eq!(worker.dispatch(sync_job_with_deadline(7, Some(future), "slow")), Ok(()));
            assert_eq!(worker.poll_report(), Some(WorkerReport::Started { job: sync_jid(7) }));
            assert_eq!(
                worker.poll_report(),
                Some(WorkerReport::Failed { job: sync_jid(7), reason: FailureKind::TimedOut })
            );
        });
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn sync_worker_matrix_covers_unconfirmed_stops_and_oversized_endpoint() {
        use symbiote_runtime::{EpochMillis, WorkerRetentionState};

        use crate::transport::{BoxedSpawnedHttpRequest, HttpStopStatus};

        let checked = sample_config(false).map(|cfg| {
            let clock = Arc::new(ManualClock::at_epoch(
                MonotonicInstant::ZERO,
                EpochMillis::from_millis(10_000),
            ));
            let stop_polls = ScriptedSyncStopHandle {
                polls: VecDeque::from([
                    HttpStopStatus::StillRunning,
                    HttpStopStatus::ConfirmedStopped,
                ]),
            };
            let steps = VecDeque::from([
                SyncStep::Unconfirmed {
                    advance_ms: 0,
                    error: TransportError::UnconfirmedTermination("no-handle".to_owned()),
                    stop_handle: None,
                },
                SyncStep::Unconfirmed {
                    advance_ms: 5_000,
                    error: TransportError::IoFailed("stuck".to_owned()),
                    stop_handle: Some(BoxedSpawnedHttpRequest::new(Box::new(stop_polls))),
                },
            ]);
            let transport = MatrixSyncTransport { clock: Arc::clone(&clock), steps };
            let mut worker = OpenResponsesWorkerPort::with_clock(
                cfg.with_timeout_secs(TimeoutSecs::const_new::<2>()),
                transport,
                Arc::clone(&clock),
                Vec::new(),
            );

            assert_eq!(worker.dispatch(sync_job_with_deadline(8, None, "unconf-none")), Ok(()));
            assert_eq!(worker.poll_report(), Some(WorkerReport::Started { job: sync_jid(8) }));
            assert_eq!(worker.poll_report(), None);
            assert_eq!(worker.job_ownership(sync_jid(8)), WorkerJobOwnership::Owned);
            assert_eq!(worker.job_ownership(sync_jid(999)), WorkerJobOwnership::Unknown);
            assert_eq!(worker.retention_state(), WorkerRetentionState::RetainingWork);
            assert_eq!(worker.poll_report(), None);

            let future2 = EpochMillis::from_millis(clock.now_epoch_millis().as_millis() + 1_000);
            assert_eq!(worker.dispatch(sync_job_with_deadline(9, Some(future2), "unconf")), Ok(()));
            assert_eq!(worker.poll_report(), Some(WorkerReport::Started { job: sync_jid(9) }));
            assert_eq!(worker.poll_report(), None);
            assert_eq!(worker.poll_report(), None);
            assert_eq!(
                worker.poll_report(),
                Some(WorkerReport::Failed { job: sync_jid(9), reason: FailureKind::TimedOut })
            );

            let stop = ScriptedSyncStopHandle { polls: [HttpStopStatus::StillRunning].into() };
            worker.transport_mut().steps.push_back(SyncStep::Unconfirmed {
                advance_ms: 0,
                error: TransportError::NoScriptedResponse,
                stop_handle: Some(BoxedSpawnedHttpRequest::new(Box::new(stop))),
            });
            let job = sync_jid(12);
            assert_eq!(worker.dispatch(sync_job_with_deadline(12, None, "interrupt")), Ok(()));
            assert_eq!(worker.poll_report(), Some(WorkerReport::Started { job }));
            assert_eq!(worker.poll_report(), None);
            worker.send_cancel(job, CancelSignal::Interrupted);
            assert_eq!(worker.poll_report(), None);
            assert_eq!(
                worker.poll_report(),
                Some(WorkerReport::Failed { job, reason: FailureKind::CapabilityError })
            );
            assert_eq!(worker.poll_report(), None);

            // Double-cancel and FenceRetired on MatrixSyncTransport cover pre-execution cancel merge.
            assert_eq!(worker.dispatch(sync_job_with_deadline(11, None, "fence")), Ok(()));
            assert_eq!(worker.poll_report(), Some(WorkerReport::Started { job: sync_jid(11) }));
            worker.send_cancel(sync_jid(11), CancelSignal::FenceRetired);
            worker.send_cancel(sync_jid(11), CancelSignal::FenceRetired);
            assert_eq!(
                worker.poll_report(),
                Some(WorkerReport::Failed { job: sync_jid(11), reason: FailureKind::Cancelled })
            );

            let long_path = "a".repeat(2044 - "https://example.com/".len());
            if let Ok(long_url) = EndpointUrl::from_str(&format!("https://example.com/{long_path}"))
                && let Ok(model) = ModelName::from_str("gpt-5.4")
            {
                let mut long_worker = OpenResponsesWorkerPort::with_clock(
                    OpenResponsesConfig::new(long_url, model),
                    MatrixSyncTransport { clock: Arc::clone(&clock), steps: VecDeque::new() },
                    Arc::clone(&clock),
                    Vec::new(),
                );
                assert_eq!(long_worker.dispatch(sync_job_with_deadline(10, None, "hi")), Ok(()));
                assert_eq!(
                    long_worker.poll_report(),
                    Some(WorkerReport::Started { job: sync_jid(10) })
                );
                assert_eq!(
                    long_worker.poll_report(),
                    Some(WorkerReport::Failed {
                        job: sync_jid(10),
                        reason: FailureKind::CapabilityError,
                    })
                );
            }
        });
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn sync_open_responses_worker_retains_capacity_until_unconfirmed_stop_confirms() {
        use std::sync::atomic::{AtomicU8, Ordering};

        use symbiote_runtime::WorkerRetentionState;

        struct UnconfirmedSyncTransport {
            clock: Arc<ManualClock>,
            advance_ms: u64,
            state: Arc<AtomicU8>,
        }

        impl HttpTransport for UnconfirmedSyncTransport {
            fn post_json(&mut self, _req: &HttpRequest) -> Result<HttpResponse, TransportError> {
                Err(TransportError::UnconfirmedTermination("EPERM".to_owned()))
            }

            fn post_json_with_stop_handle(
                &mut self,
                _req: &HttpRequest,
                _budget_ms: Option<u64>,
                _cancelled: Option<&std::sync::atomic::AtomicBool>,
            ) -> Result<Option<HttpResponse>, crate::transport::TransportFailure> {
                if self.advance_ms > 0 {
                    let _ = self.clock.advance_millis(self.advance_ms);
                }
                Err(crate::transport::TransportFailure::with_unconfirmed_stop(
                    TransportError::UnconfirmedTermination("EPERM".to_owned()),
                    crate::transport::BoxedSpawnedHttpRequest::new(Box::new(
                        GatedUnconfirmedHttpHandle(Arc::clone(&self.state)),
                    )),
                ))
            }
        }

        let checked = sample_config(false).map(|cfg| {
            let timeout = TimeoutSecs::const_new::<2>();
            let clock = Arc::new(ManualClock::new());
            let state = Arc::new(AtomicU8::new(0));
            let mut port = OpenResponsesWorkerPort::with_clock(
                cfg.clone().with_timeout_secs(timeout),
                UnconfirmedSyncTransport {
                    clock: Arc::clone(&clock),
                    advance_ms: 5_000,
                    state: Arc::clone(&state),
                },
                Arc::clone(&clock),
                Vec::new(),
            );
            let job = JobId::const_new::<1>();
            assert_eq!(
                port.dispatch(make_job(job, CapabilityId::const_new::<1>(), vec![])),
                Ok(())
            );
            assert_eq!(port.poll_report(), Some(WorkerReport::Started { job }));
            assert_eq!(port.poll_report(), None);
            assert_eq!(port.job_ownership(job), WorkerJobOwnership::Owned);
            assert_eq!(port.retention_state(), WorkerRetentionState::RetainingWork);
            port.send_cancel(job, CancelSignal::FenceRetired);
            assert_eq!(port.poll_report(), None);
            state.store(1, Ordering::Release);
            assert_eq!(port.poll_report(), None);

            state.store(2, Ordering::Release);
            assert_eq!(
                port.poll_report(),
                Some(WorkerReport::Failed { job, reason: FailureKind::TimedOut })
            );
            assert_eq!(port.job_ownership(job), WorkerJobOwnership::Unknown);
            assert_eq!(port.retention_state(), WorkerRetentionState::Clean);

            // Non-expired UnconfirmedTermination reports CapabilityError after stop confirms.
            let clock_init = Arc::new(ManualClock::at_epoch(
                MonotonicInstant::ZERO,
                symbiote_kernel::EpochMillis::from_millis(1_000),
            ));
            let state_init = Arc::new(AtomicU8::new(0));
            let mut init_port = OpenResponsesWorkerPort::with_clock(
                cfg.with_timeout_secs(timeout),
                UnconfirmedSyncTransport {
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
        });
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn sync_open_responses_worker_retains_live_stop_handle_for_non_unconfirmed_error() {
        use std::sync::atomic::{AtomicU8, Ordering};

        use symbiote_runtime::WorkerRetentionState;

        struct IoPipeHttpRunner {
            state: Arc<AtomicU8>,
            terminal_unconfirmed: bool,
        }

        impl HttpTransport for IoPipeHttpRunner {
            fn post_json(&mut self, _req: &HttpRequest) -> Result<HttpResponse, TransportError> {
                Err(TransportError::IoFailed("pipe".to_owned()))
            }

            fn post_json_with_stop_handle(
                &mut self,
                _req: &HttpRequest,
                _budget_ms: Option<u64>,
                _cancelled: Option<&std::sync::atomic::AtomicBool>,
            ) -> Result<Option<HttpResponse>, crate::transport::TransportFailure> {
                if self.terminal_unconfirmed {
                    Err(crate::transport::TransportFailure::Terminal(
                        TransportError::UnconfirmedTermination("direct terminal".to_owned()),
                    ))
                } else {
                    Err(crate::transport::TransportFailure::with_unconfirmed_stop(
                        TransportError::IoFailed("pipe".to_owned()),
                        crate::transport::BoxedSpawnedHttpRequest::new(Box::new(
                            GatedUnconfirmedHttpHandle(Arc::clone(&self.state)),
                        )),
                    ))
                }
            }
        }

        let checked = sample_config(false).map(|cfg| {
            let state = Arc::new(AtomicU8::new(0));
            let mut port = OpenResponsesWorkerPort::new(
                cfg.clone(),
                IoPipeHttpRunner { state: Arc::clone(&state), terminal_unconfirmed: false },
                Vec::new(),
            );
            let job = JobId::const_new::<10>();
            assert_eq!(
                port.dispatch(make_job(job, CapabilityId::const_new::<1>(), vec![])),
                Ok(())
            );
            assert_eq!(port.poll_report(), Some(WorkerReport::Started { job }));
            assert_eq!(port.poll_report(), None);
            assert_eq!(port.job_ownership(job), WorkerJobOwnership::Owned);
            assert_eq!(port.retention_state(), WorkerRetentionState::RetainingWork);
            state.store(2, Ordering::Release);
            assert_eq!(
                port.poll_report(),
                Some(WorkerReport::Failed { job, reason: FailureKind::CapabilityError })
            );
            assert_eq!(port.job_ownership(job), WorkerJobOwnership::Unknown);
            assert_eq!(port.retention_state(), WorkerRetentionState::Clean);

            let mut conservative = OpenResponsesWorkerPort::new(
                cfg,
                IoPipeHttpRunner { state: Arc::new(AtomicU8::new(0)), terminal_unconfirmed: true },
                Vec::new(),
            );
            let direct_job = JobId::const_new::<11>();
            assert_eq!(
                conservative.dispatch(make_job(direct_job, CapabilityId::const_new::<1>(), vec![])),
                Ok(())
            );
            assert_eq!(conservative.poll_report(), Some(WorkerReport::Started { job: direct_job }));
            assert_eq!(conservative.poll_report(), None);
            assert_eq!(conservative.job_ownership(direct_job), WorkerJobOwnership::Owned);
            assert_eq!(conservative.retention_state(), WorkerRetentionState::RetainingWork);
        });
        assert_eq!(checked, Some(()));
    }
}

struct GatedUnconfirmedHttpHandle(Arc<std::sync::atomic::AtomicU8>);

impl SpawnedHttpRequest for GatedUnconfirmedHttpHandle {
    fn try_poll(&mut self) -> Result<Option<HttpResponse>, TransportError> {
        Ok(None)
    }

    fn cancel(&mut self) -> Result<(), TransportError> {
        Err(TransportError::IoFailed("EPERM".to_owned()))
    }

    fn poll_stop_status(&mut self) -> crate::transport::HttpStopStatus {
        match self.0.load(std::sync::atomic::Ordering::Acquire) {
            0 => crate::transport::HttpStopStatus::StillRunning,
            1 => crate::transport::HttpStopStatus::Inconclusive,
            _ => crate::transport::HttpStopStatus::ConfirmedStopped,
        }
    }
}

pub(super) mod concurrent_open_responses_worker_port {
    use super::*;

    #[derive(Debug)]
    pub(super) struct ScriptedHttpHandle {
        ready: Option<Result<HttpResponse, TransportError>>,
        cancelled: Arc<AtomicBool>,
        cancel_results: VecDeque<Result<(), TransportError>>,
    }

    impl ScriptedHttpHandle {
        pub(super) fn new(
            ready: Option<Result<HttpResponse, TransportError>>,
            cancelled: Arc<AtomicBool>,
        ) -> Self {
            Self { ready, cancelled, cancel_results: VecDeque::new() }
        }
    }

    impl SpawnedHttpRequest for ScriptedHttpHandle {
        fn try_poll(&mut self) -> Result<Option<HttpResponse>, TransportError> {
            match self.ready.take() {
                Some(res) => res.map(Some),
                None => Ok(None),
            }
        }

        fn cancel(&mut self) -> Result<(), TransportError> {
            if let Some(res) = self.cancel_results.pop_front() {
                if res.is_ok() {
                    self.cancelled.store(true, AtomicOrdering::Release);
                }
                return res;
            }
            self.cancelled.store(true, AtomicOrdering::Release);
            Ok(())
        }
    }

    #[derive(Debug, Default)]
    pub(super) struct ScriptedHttpSpawner {
        pub(super) next: VecDeque<Result<ScriptedHttpHandle, TransportError>>,
    }

    impl HttpTransportSpawner for ScriptedHttpSpawner {
        type Handle = ScriptedHttpHandle;

        fn spawn_post_json(
            &mut self,
            _request: &HttpRequest,
        ) -> Result<Self::Handle, TransportError> {
            self.next.pop_front().unwrap_or(Err(TransportError::NoScriptedResponse))
        }
    }

    #[derive(Clone)]
    struct BarrierHttpRunner {
        barrier: Arc<Barrier>,
        gate_rx: Arc<Mutex<Option<std::sync::mpsc::Receiver<()>>>>,
    }

    impl HttpTransport for BarrierHttpRunner {
        fn post_json(&mut self, request: &HttpRequest) -> Result<HttpResponse, TransportError> {
            let _ = self.barrier.wait();
            if let Ok(guard) = self.gate_rx.lock()
                && let Some(rx) = guard.as_ref()
            {
                let _ = rx.recv();
            }
            let tag =
                if request.body.as_str().contains("CapabilityId: 1") { "http-1" } else { "http-2" };
            let body = HttpResponseBody::try_new(completed_envelope(&format!(
                "{{\"outcome\":1,\"context_delta\":[\"{tag}\"]}}"
            )))
            .map_err(|err| TransportError::InvalidResponse(err.to_string()))?;
            Ok(HttpResponse { status_code: HttpStatusCode::OK, body })
        }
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

    pub(crate) fn check_interruption(job: JobId, retries: usize) {
        fn check(port: &mut impl WorkerPort<String>, job: JobId, retries: usize) {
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
            assert_eq!(port.poll_report(), Some(WorkerReport::InDoubt { job }));
            assert_eq!(port.poll_report(), None);
        }

        let cfg = sample_config(false).expect("config");
        let mut pending =
            OpenResponsesWorkerPort::new(cfg.clone(), FakeHttpTransport::new(), vec![]);
        let mut handle = ScriptedHttpHandle::new(None, Arc::default());
        handle.cancel_results =
            std::iter::repeat_n(Err(TransportError::NoScriptedResponse), retries).collect();
        let spawner = ScriptedHttpSpawner { next: [Ok(handle)].into() };
        let mut live = ConcurrentOpenResponsesWorkerPort::new(cfg.clone(), spawner, vec![]);
        check(&mut pending, job, 0);
        check(&mut live, job, retries);
        assert_eq!(pending.transport().recorded(), []);
        assert_eq!(live.in_flight_count(), 0);

        let mut handle =
            ScriptedHttpHandle::new(Some(Err(TransportError::NoScriptedResponse)), Arc::default());
        handle.cancel_results.push_back(Err(TransportError::NoScriptedResponse));
        let spawner = ScriptedHttpSpawner { next: [Ok(handle)].into() };
        let ok = matrix_ok_http_response().expect("response");
        let refused =
            HttpResponse { status_code: HttpStatusCode::const_new::<500>(), ..ok.clone() };
        for (elapsed, response) in [(0, &ok), (2000, &ok), (0, &refused)] {
            let clock = Arc::new(ManualClock::new());
            let mut worker = make_matrix_concurrent_worker(cfg.clone(), Arc::clone(&clock));
            let mut live = MatrixHttpHandle::new(Arc::clone(&clock));
            live.stop_statuses.push_back((
                elapsed,
                crate::transport::HttpStopStatus::ConfirmedWithResponse(response.clone()),
            ));
            worker.spawner_mut().outcomes.push_back(Ok(live));
            worker
                .dispatch(make_job(job, CapabilityId::const_new::<1>(), vec![]))
                .expect("dispatch");
            assert_eq!(worker.poll_report(), Some(WorkerReport::Started { job }));
            worker.send_cancel(job, CancelSignal::Interrupted);
            let expected = if response == &refused {
                WorkerReport::Failed { job, reason: FailureKind::CapabilityError }
            } else if elapsed == 0 {
                WorkerReport::Succeeded {
                    job,
                    outcome: symbiote_petri::GuardTag::const_new::<1>(),
                    context_delta: vec![],
                    expansion: None,
                }
            } else {
                WorkerReport::Failed { job, reason: FailureKind::TimedOut }
            };
            assert_eq!(worker.poll_report(), Some(expected));
            assert_eq!(worker.poll_report(), None);
        }
        let mut stopping = ConcurrentOpenResponsesWorkerPort::new(cfg, spawner, vec![]);
        assert_eq!(
            stopping.dispatch(make_job(job, CapabilityId::const_new::<1>(), vec![])),
            Ok(())
        );
        assert_eq!(stopping.poll_report(), Some(WorkerReport::Started { job }));
        assert_eq!(stopping.poll_report(), None);
        stopping.send_cancel(job, CancelSignal::Interrupted);
        assert_eq!(
            stopping.poll_report(),
            Some(WorkerReport::Failed { job, reason: FailureKind::CapabilityError })
        );
        assert_eq!(stopping.poll_report(), None);
    }

    /// Bound to `spec/features/adapter-llm.feature` (`@ALLM-19`).
    #[test]
    fn reports_interrupted_exchanges_in_doubt_without_evidence() {
        check_interruption(JobId::const_new::<1>(), 1);
    }

    #[test]
    fn exposes_accessors_rejects_duplicate_dispatch_and_cancels_cleanly() {
        let checked = sample_config(true).map(|cfg| {
            let cancelled = Arc::new(AtomicBool::new(false));
            let mut spawner = ScriptedHttpSpawner::default();
            spawner.next.push_back(Ok(ScriptedHttpHandle::new(None, Arc::clone(&cancelled))));

            let mut port = ConcurrentOpenResponsesWorkerPort::new(cfg, spawner, Vec::new());
            assert_eq!(port.config().model.as_str(), "gpt-5.4");
            assert_eq!(port.catalog_ids(), &[]);
            assert_eq!(port.in_flight_count(), 0);
            let _ = port.spawner();
            let _ = port.spawner_mut();

            if let Ok(pid) = PatternId::try_new("core/llm".to_owned()) {
                port.set_catalog_ids(vec![pid.clone()]);
                assert_eq!(port.catalog_ids(), &[pid]);
            }

            let job = make_job(JobId::const_new::<1>(), CapabilityId::const_new::<1>(), vec![]);
            assert_eq!(port.dispatch(job.clone()), Ok(()));
            assert_eq!(port.in_flight_count(), 1);
            assert!(matches!(port.dispatch(job), Err(WorkerError::DispatchRejected(_))));

            with_cancel_event(|cancel_event| {
                port.send_cancel(JobId::const_new::<99>(), CancelSignal::Requested(cancel_event));
                assert!(!cancelled.load(AtomicOrdering::Acquire));

                port.send_cancel(JobId::const_new::<1>(), CancelSignal::Requested(cancel_event));
                port.send_cancel(JobId::const_new::<1>(), CancelSignal::Requested(cancel_event));
                assert!(cancelled.load(AtomicOrdering::Acquire));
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
            });
        });
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn handles_out_of_order_completion_and_spawn_or_poll_errors() {
        let checked = sample_config(false).map(|cfg| {
            let cancelled_1 = Arc::new(AtomicBool::new(false));
            let mut spawner = ScriptedHttpSpawner::default();
            spawner.next.push_back(Ok(ScriptedHttpHandle::new(None, Arc::clone(&cancelled_1))));
            let fast_body =
                try_body(completed_envelope(r#"{"outcome":1,"context_delta":["fast"]}"#));
            assert!(fast_body.is_some());
            if let Some(body) = fast_body {
                spawner.next.push_back(Ok(ScriptedHttpHandle::new(
                    Some(Ok(HttpResponse { status_code: HttpStatusCode::OK, body })),
                    Arc::new(AtomicBool::new(false)),
                )));
            }
            spawner.next.push_back(Err(TransportError::TimedOut("connect timeout".to_owned())));
            spawner.next.push_back(Ok(ScriptedHttpHandle::new(
                Some(Err(TransportError::IoFailed("reset".to_owned()))),
                Arc::new(AtomicBool::new(false)),
            )));

            let mut port = ConcurrentOpenResponsesWorkerPort::new(cfg, spawner, Vec::new());
            for id in [JobId::const_new::<1>(), JobId::const_new::<2>()] {
                assert_eq!(
                    port.dispatch(make_job(id, CapabilityId::const_new::<1>(), vec![])),
                    Ok(())
                );
                assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: id }));
            }
            // Job 3 fails immediately at spawn: does not emit Started, is not inserted
            // into in_flight, and cannot have its original failure erased by send_cancel.
            let job3 = JobId::const_new::<3>();
            assert_eq!(
                port.dispatch(make_job(job3, CapabilityId::const_new::<1>(), vec![])),
                Ok(())
            );
            assert_eq!(port.in_flight_count(), 2);
            assert_eq!(port.job_ownership(job3), WorkerJobOwnership::Owned);
            port.send_cancel(job3, CancelSignal::FenceRetired);
            assert_eq!(
                port.poll_report(),
                Some(WorkerReport::Failed { job: job3, reason: FailureKind::TimedOut })
            );

            let job4 = JobId::const_new::<4>();
            assert_eq!(
                port.dispatch(make_job(job4, CapabilityId::const_new::<1>(), vec![])),
                Ok(())
            );
            assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: job4 }));

            assert_eq!(
                port.poll_report(),
                Some(WorkerReport::Succeeded {
                    job: JobId::const_new::<2>(),
                    outcome: GuardTag::const_new::<1>(),
                    context_delta: vec!["fast".to_owned()],
                    expansion: None,
                })
            );
            assert_eq!(
                port.poll_report(),
                Some(WorkerReport::Failed { job: job4, reason: FailureKind::CapabilityError })
            );
            assert_eq!(port.poll_report(), None);

            with_cancel_event(|cancel_event| {
                port.send_cancel(JobId::const_new::<1>(), CancelSignal::Requested(cancel_event));
                assert!(cancelled_1.load(AtomicOrdering::Acquire));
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
            });
        });
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn executes_two_barrier_synchronized_http_jobs_concurrently() {
        let checked = sample_config(false).map(|cfg| {
            let barrier = Arc::new(Barrier::new(2));
            let (gate_tx, gate_rx) = std::sync::mpsc::channel::<()>();
            let transport =
                BarrierHttpRunner { barrier, gate_rx: Arc::new(Mutex::new(Some(gate_rx))) };

            let mut port =
                ConcurrentOpenResponsesWorkerPort::from_transport(cfg, transport, Vec::new());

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
            assert_eq!(port.poll_report(), None);

            drop(gate_tx);

            let first = poll_next_report(&mut port, Duration::from_secs(5));
            let second = poll_next_report(&mut port, Duration::from_secs(5));
            let mut done = Vec::new();
            for report in [first, second] {
                if let Some(WorkerReport::Succeeded { job, outcome, .. }) = report {
                    assert_eq!(outcome, GuardTag::const_new::<1>());
                    done.push(job);
                }
            }
            done.sort();
            assert_eq!(done, vec![JobId::const_new::<1>(), JobId::const_new::<2>()]);
            assert_eq!(port.in_flight_count(), 0);
        });
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn failed_cancel_keeps_job_in_flight_and_retries_during_poll_report() {
        let checked = sample_config(false).map(|cfg| {
            let cancelled = Arc::new(AtomicBool::new(false));
            let mut spawner = ScriptedHttpSpawner::default();
            spawner.next.push_back(Ok(ScriptedHttpHandle {
                ready: None,
                cancelled: Arc::clone(&cancelled),
                cancel_results: VecDeque::from([
                    Err(TransportError::IoFailed("kill failed".to_owned())),
                    Err(TransportError::IoFailed("still busy".to_owned())),
                    Ok(()),
                ]),
            }));

            let mut port = ConcurrentOpenResponsesWorkerPort::new(cfg, spawner, Vec::new());
            let job_id = JobId::const_new::<8>();
            assert_eq!(
                port.dispatch(make_job(job_id, CapabilityId::const_new::<1>(), vec![])),
                Ok(())
            );
            assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: job_id }));

            with_cancel_event(|cancel_event| {
                // First cancel fails: job remains in flight with zero cancellation reports.
                port.send_cancel(job_id, CancelSignal::Requested(cancel_event));
                assert!(!cancelled.load(AtomicOrdering::Acquire));
                assert_eq!(port.in_flight_count(), 1);

                // First poll retries cancel(), still fails transiently, and keeps job in flight.
                assert_eq!(port.poll_report(), None);
                assert!(!cancelled.load(AtomicOrdering::Acquire));
                assert_eq!(port.in_flight_count(), 1);

                // Next poll retries cancel() automatically, succeeds, and emits cancellation.
                assert_eq!(
                    port.poll_report(),
                    Some(WorkerReport::CancelAcknowledged { job: job_id, cancel_event })
                );
                assert!(cancelled.load(AtomicOrdering::Acquire));
                assert_eq!(port.in_flight_count(), 0);
                assert_eq!(
                    port.poll_report(),
                    Some(WorkerReport::Failed { job: job_id, reason: FailureKind::Cancelled })
                );
                assert_eq!(port.poll_report(), None);
            });
        });
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn failed_cancel_emits_natural_outcome_when_exchange_finishes_before_retry_succeeds() {
        let checked = sample_config(false).map(|cfg| {
            let cancelled = Arc::new(AtomicBool::new(false));
            let mut spawner = ScriptedHttpSpawner::default();
            let nat_body =
                try_body(completed_envelope(r#"{"outcome":1,"context_delta":["natural"]}"#));
            assert!(nat_body.is_some());
            if let Some(body) = nat_body {
                spawner.next.push_back(Ok(ScriptedHttpHandle {
                    ready: Some(Ok(HttpResponse { status_code: HttpStatusCode::OK, body })),
                    cancelled: Arc::clone(&cancelled),
                    cancel_results: VecDeque::from([
                        Err(TransportError::IoFailed("EPERM".to_owned())),
                        Err(TransportError::IoFailed("EPERM".to_owned())),
                    ]),
                }));
            }

            let mut port = ConcurrentOpenResponsesWorkerPort::new(cfg, spawner, Vec::new());
            let job_id = JobId::const_new::<9>();
            assert_eq!(
                port.dispatch(make_job(job_id, CapabilityId::const_new::<1>(), vec![])),
                Ok(())
            );
            assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: job_id }));

            with_cancel_event(|ev| port.send_cancel(job_id, CancelSignal::Requested(ev)));
            assert_eq!(port.in_flight_count(), 1);

            // Retry cancel() still fails, so poll_report() emits natural completion.
            assert_eq!(
                port.poll_report(),
                Some(WorkerReport::Succeeded {
                    job: job_id,
                    outcome: GuardTag::const_new::<1>(),
                    context_delta: vec!["natural".to_owned()],
                    expansion: None,
                })
            );
            assert!(!cancelled.load(AtomicOrdering::Acquire));
            assert_eq!(port.in_flight_count(), 0);
            assert_eq!(port.poll_report(), None);
        });
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn failed_cancel_plus_poll_io_error_retains_handle_until_stop_confirmed() {
        let checked = sample_config(false).map(|cfg| {
            let cancelled = Arc::new(AtomicBool::new(false));
            let mut spawner = ScriptedHttpSpawner::default();
            spawner.next.push_back(Ok(ScriptedHttpHandle {
                ready: Some(Err(TransportError::IoFailed("wait unavailable".to_owned()))),
                cancelled: Arc::clone(&cancelled),
                cancel_results: VecDeque::from([
                    Err(TransportError::IoFailed("stop refused".to_owned())),
                    Err(TransportError::IoFailed("stop refused again".to_owned())),
                    Ok(()),
                ]),
            }));

            let mut port = ConcurrentOpenResponsesWorkerPort::new(cfg, spawner, Vec::new());
            let job_id = JobId::const_new::<10>();
            assert_eq!(
                port.dispatch(make_job(job_id, CapabilityId::const_new::<1>(), vec![])),
                Ok(())
            );
            assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: job_id }));

            with_cancel_event(|cancel_event| {
                port.send_cancel(job_id, CancelSignal::Requested(cancel_event));
                assert_eq!(port.in_flight_count(), 1);
                assert_eq!(port.job_ownership(job_id), WorkerJobOwnership::Owned);

                // Poll fails cancel AND try_poll returns IoFailed: MUST keep handle in flight.
                assert_eq!(port.poll_report(), None);
                assert_eq!(port.in_flight_count(), 1);
                assert_eq!(port.job_ownership(job_id), WorkerJobOwnership::Owned);

                // Next poll succeeds cancel and emits CancelAcknowledged + Failed(Cancelled).
                assert_eq!(
                    port.poll_report(),
                    Some(WorkerReport::CancelAcknowledged { job: job_id, cancel_event })
                );
                assert!(cancelled.load(AtomicOrdering::Acquire));
                assert_eq!(port.in_flight_count(), 0);
                assert_eq!(
                    port.poll_report(),
                    Some(WorkerReport::Failed { job: job_id, reason: FailureKind::Cancelled })
                );
                assert_eq!(port.poll_report(), None);
            });
        });
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn running_poll_error_with_failed_cancel_retains_handle_until_stop_succeeds() {
        let checked = sample_config(false).map(|cfg| {
            let cancelled = Arc::new(AtomicBool::new(false));
            let mut spawner = ScriptedHttpSpawner::default();
            spawner.next.push_back(Ok(ScriptedHttpHandle {
                ready: Some(Err(TransportError::TimedOut("deadline".to_owned()))),
                cancelled: Arc::clone(&cancelled),
                cancel_results: VecDeque::from([
                    Err(TransportError::IoFailed("EPERM".to_owned())),
                    Ok(()),
                ]),
            }));

            let mut port = ConcurrentOpenResponsesWorkerPort::new(cfg, spawner, Vec::new());
            let job_id = JobId::const_new::<11>();
            assert_eq!(
                port.dispatch(make_job(job_id, CapabilityId::const_new::<1>(), vec![])),
                Ok(())
            );
            assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: job_id }));

            // Running try_poll errors AND cancel fails: stays in Stopping(PollFailure).
            assert_eq!(port.poll_report(), None);
            assert_eq!(port.in_flight_count(), 1);

            // Next poll succeeds cancel and emits Failed(TimedOut).
            assert_eq!(
                port.poll_report(),
                Some(WorkerReport::Failed { job: job_id, reason: FailureKind::TimedOut })
            );
            assert!(cancelled.load(AtomicOrdering::Acquire));
            assert_eq!(port.in_flight_count(), 0);
        });
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn from_transport_with_fake_http_transport_advances_scripted_queue_and_records_calls() {
        let checked = sample_config(false).map(|cfg| {
            let mut fake = FakeHttpTransport::new();
            push_ok_body(&mut fake, completed_envelope(r#"{"outcome":1,"context_delta":["A"]}"#));
            push_ok_body(&mut fake, completed_envelope(r#"{"outcome":1,"context_delta":["B"]}"#));
            let sync_fake = fake.clone();

            let mut concurrent =
                ConcurrentOpenResponsesWorkerPort::from_transport(cfg.clone(), fake, Vec::new());
            let mut sync_port = OpenResponsesWorkerPort::new(cfg, sync_fake, Vec::new());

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

            assert_eq!(concurrent.spawner().transport().remaining(), 0);
            assert_eq!(concurrent.spawner().transport().recorded().len(), 2);
            assert_eq!(sync_port.transport().remaining(), 0);
            assert_eq!(sync_port.transport().recorded().len(), 2);
        });
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn concurrent_port_retains_unacknowledged_reports_and_tracks_job_ownership() {
        let checked = sample_config(false).map(|cfg| {
            let mut transport = FakeHttpTransport::new();
            push_ok_body(
                &mut transport,
                completed_envelope(r#"{"outcome":1,"context_delta":["conc-llm-ok"]}"#),
            );
            let mut port =
                ConcurrentOpenResponsesWorkerPort::from_transport(cfg, transport, Vec::new());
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
        });
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn both_llm_ports_bind_session_once_and_reject_mismatches() {
        let checked = sample_config(false).map(|cfg| {
            let b_a = symbiote_runtime::SessionBinding::new(
                symbiote_kernel::SessionId::const_new::<41>(),
                symbiote_runtime::SessionOriginDigest::from_bytes(b"llm-a"),
            );
            let b_b = symbiote_runtime::SessionBinding::new(
                symbiote_kernel::SessionId::const_new::<42>(),
                symbiote_runtime::SessionOriginDigest::from_bytes(b"llm-b"),
            );

            let mut sync_port =
                OpenResponsesWorkerPort::new(cfg.clone(), FakeHttpTransport::new(), Vec::new());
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
                OpenResponsesWorkerPort::new(cfg.clone(), FakeHttpTransport::new(), Vec::new());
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

            let mut conc_port = ConcurrentOpenResponsesWorkerPort::from_transport(
                cfg.clone(),
                FakeHttpTransport::new(),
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

            let mut dirty_conc = ConcurrentOpenResponsesWorkerPort::from_transport(
                cfg,
                FakeHttpTransport::new(),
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
        });
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn stopping_poll_failure_preserves_timeout_even_when_late_response_arrives() {
        struct TimeoutThenLateOkHandle {
            polls: VecDeque<Result<Option<HttpResponse>, TransportError>>,
        }

        impl SpawnedHttpRequest for TimeoutThenLateOkHandle {
            fn try_poll(&mut self) -> Result<Option<HttpResponse>, TransportError> {
                self.polls.pop_front().unwrap_or(Ok(None))
            }

            fn cancel(&mut self) -> Result<(), TransportError> {
                Err(TransportError::IoFailed("cancel failed".to_owned()))
            }
        }

        struct SingleExchangeSpawner(Option<TimeoutThenLateOkHandle>);

        impl HttpTransportSpawner for SingleExchangeSpawner {
            type Handle = TimeoutThenLateOkHandle;

            fn spawn_post_json(
                &mut self,
                _request: &HttpRequest,
            ) -> Result<Self::Handle, TransportError> {
                self.0.take().ok_or(TransportError::NoScriptedResponse)
            }
        }

        let checked = sample_config(false)
            .zip(try_body(completed_envelope(r#"{"outcome":1,"context_delta":["late-http-ok"]}"#)))
            .map(|(cfg, late_body)| {
                let handle = TimeoutThenLateOkHandle {
                    polls: VecDeque::from([
                        Err(TransportError::TimedOut("request timed out".to_owned())),
                        Ok(Some(HttpResponse { status_code: HttpStatusCode::OK, body: late_body })),
                    ]),
                };
                let mut port = ConcurrentOpenResponsesWorkerPort::new(
                    cfg,
                    SingleExchangeSpawner(Some(handle)),
                    Vec::new(),
                );
                let job_id = JobId::const_new::<29>();
                assert_eq!(
                    port.dispatch(make_job(job_id, CapabilityId::const_new::<1>(), vec![])),
                    Ok(())
                );
                assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: job_id }));

                // First poll times out and cancel() fails -> Stopping(PollFailure(TimedOut)).
                assert_eq!(port.poll_report(), None);
                assert_eq!(port.in_flight_count(), 1);

                // Second poll: cancel() still fails and late HTTP 200 arrives;
                // MUST preserve TimedOut rather than reporting Succeeded.
                assert_eq!(
                    port.poll_report(),
                    Some(WorkerReport::Failed { job: job_id, reason: FailureKind::TimedOut })
                );
                assert_eq!(port.in_flight_count(), 0);
            });
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn send_cancel_does_not_overwrite_stopping_poll_failure_state() {
        struct ScriptedHttpPollFailureHandle {
            polls: VecDeque<Result<Option<HttpResponse>, TransportError>>,
            cancels: VecDeque<Result<(), TransportError>>,
        }

        impl SpawnedHttpRequest for ScriptedHttpPollFailureHandle {
            fn try_poll(&mut self) -> Result<Option<HttpResponse>, TransportError> {
                self.polls.pop_front().unwrap_or(Ok(None))
            }

            fn cancel(&mut self) -> Result<(), TransportError> {
                self.cancels.pop_front().unwrap_or(Ok(()))
            }
        }

        struct OneShotHttpSpawner(Option<ScriptedHttpPollFailureHandle>);

        impl HttpTransportSpawner for OneShotHttpSpawner {
            type Handle = ScriptedHttpPollFailureHandle;

            fn spawn_post_json(
                &mut self,
                _request: &HttpRequest,
            ) -> Result<Self::Handle, TransportError> {
                self.0.take().ok_or(TransportError::NoScriptedResponse)
            }
        }

        let checked = sample_config(false)
            .zip(try_body(completed_envelope(r#"{"outcome":1,"context_delta":["late-http-ok"]}"#)))
            .map(|(cfg, late_body)| {
                // Case 1: send_cancel arrives after Stopping(PollFailure(TimedOut)), cancel
                // keeps failing, late HTTP 200 arrives -> MUST preserve TimedOut, never Succeeded.
                let handle_late = ScriptedHttpPollFailureHandle {
                    polls: VecDeque::from([
                        Err(TransportError::TimedOut("deadline".to_owned())),
                        Ok(Some(HttpResponse { status_code: HttpStatusCode::OK, body: late_body })),
                    ]),
                    cancels: VecDeque::from([
                        Err(TransportError::IoFailed("busy".to_owned())),
                        Err(TransportError::IoFailed("busy".to_owned())),
                    ]),
                };
                let mut port_late = ConcurrentOpenResponsesWorkerPort::new(
                    cfg.clone(),
                    OneShotHttpSpawner(Some(handle_late)),
                    Vec::new(),
                );
                let job_late = JobId::const_new::<31>();
                assert_eq!(
                    port_late.dispatch(make_job(job_late, CapabilityId::const_new::<1>(), vec![])),
                    Ok(())
                );
                assert_eq!(port_late.poll_report(), Some(WorkerReport::Started { job: job_late }));
                assert_eq!(port_late.poll_report(), None);
                with_cancel_event(|ev| {
                    port_late.send_cancel(job_late, CancelSignal::Requested(ev));
                });
                assert_eq!(
                    port_late.poll_report(),
                    Some(WorkerReport::Failed { job: job_late, reason: FailureKind::TimedOut })
                );
                assert_eq!(port_late.poll_report(), None);

                // Case 2: send_cancel arrives after Stopping(PollFailure), next poll's cancel
                // succeeds -> MUST emit TimedOut, never CancelAcknowledged or Cancelled.
                let handle_cancel = ScriptedHttpPollFailureHandle {
                    polls: VecDeque::from([Err(TransportError::TimedOut("deadline".to_owned()))]),
                    cancels: VecDeque::from([
                        Err(TransportError::IoFailed("busy".to_owned())),
                        Ok(()),
                    ]),
                };
                let mut port_cancel = ConcurrentOpenResponsesWorkerPort::new(
                    cfg,
                    OneShotHttpSpawner(Some(handle_cancel)),
                    Vec::new(),
                );
                let job_cancel = JobId::const_new::<32>();
                assert_eq!(
                    port_cancel.dispatch(make_job(
                        job_cancel,
                        CapabilityId::const_new::<1>(),
                        vec![]
                    )),
                    Ok(())
                );
                assert_eq!(
                    port_cancel.poll_report(),
                    Some(WorkerReport::Started { job: job_cancel })
                );
                assert_eq!(port_cancel.poll_report(), None);
                with_cancel_event(|ev| {
                    port_cancel.send_cancel(job_cancel, CancelSignal::Requested(ev));
                });
                assert_eq!(
                    port_cancel.poll_report(),
                    Some(WorkerReport::Failed { job: job_cancel, reason: FailureKind::TimedOut })
                );
                assert_eq!(port_cancel.poll_report(), None);
            });
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn unknown_and_post_drain_cancels_keep_sync_llm_port_clean() {
        let checked = sample_config(false).map(|cfg| {
            let mut transport = FakeHttpTransport::new();
            transport.push_error(TransportError::IoFailed("boom".to_owned()));
            let mut port = OpenResponsesWorkerPort::new(cfg, transport, Vec::new());

            for raw in 1_000u64..1_050 {
                if let Some(unknown) = JobId::try_from_u64(raw) {
                    port.send_cancel(unknown, CancelSignal::FenceRetired);
                }
            }
            assert_eq!(port.retention_state(), symbiote_runtime::WorkerRetentionState::Clean);

            let j1 = JobId::const_new::<1>();
            assert_eq!(port.dispatch(make_job(j1, CapabilityId::const_new::<1>(), vec![])), Ok(()));
            assert_eq!(
                port.retention_state(),
                symbiote_runtime::WorkerRetentionState::RetainingWork
            );
            assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: j1 }));
            assert_eq!(
                port.poll_report(),
                Some(WorkerReport::Failed { job: j1, reason: FailureKind::CapabilityError })
            );
            assert_eq!(port.poll_report(), None);
            assert_eq!(port.retention_state(), symbiote_runtime::WorkerRetentionState::Clean);

            port.send_cancel(j1, CancelSignal::FenceRetired);
            assert_eq!(port.retention_state(), symbiote_runtime::WorkerRetentionState::Clean);
        });
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn concurrent_llm_port_enforces_wall_clock_deadline_via_manual_clock() {
        let checked = sample_config(false).map(|cfg| {
            let cfg = cfg.with_timeout_secs(TimeoutSecs::const_new::<2>());
            let clock = Arc::new(ManualClock::new());
            let cancelled = Arc::new(AtomicBool::new(false));
            let mut spawner = ScriptedHttpSpawner::default();
            spawner.next.push_back(Ok(ScriptedHttpHandle::new(None, Arc::clone(&cancelled))));

            let mut port = ConcurrentOpenResponsesWorkerPort::with_clock(
                cfg,
                spawner,
                Arc::clone(&clock),
                Vec::new(),
            );
            assert_eq!(port.clock().now(), MonotonicInstant::ZERO);

            let job = JobId::const_new::<1>();
            assert_eq!(
                port.dispatch(make_job(job, CapabilityId::const_new::<1>(), vec![])),
                Ok(())
            );
            assert_eq!(port.poll_report(), Some(WorkerReport::Started { job }));

            assert_eq!(clock.advance_millis(1_999), MonotonicInstant::from_millis(1_999));
            assert_eq!(port.poll_report(), None);
            assert!(!cancelled.load(AtomicOrdering::Acquire));
            assert_eq!(port.in_flight_count(), 1);

            assert_eq!(clock.advance_millis(1), MonotonicInstant::from_millis(2_000));
            assert_eq!(
                port.poll_report(),
                Some(WorkerReport::Failed { job, reason: FailureKind::TimedOut })
            );
            assert!(cancelled.load(AtomicOrdering::Acquire));
            assert_eq!(port.in_flight_count(), 0);
        });
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn send_cancel_does_not_overwrite_stopping_timed_out_state() {
        let checked = sample_config(false).map(|cfg| {
            let cfg = cfg.with_timeout_secs(TimeoutSecs::const_new::<1>());
            let clock = Arc::new(ManualClock::new());
            let cancelled = Arc::new(AtomicBool::new(false));
            let mut handle = ScriptedHttpHandle::new(None, Arc::clone(&cancelled));
            handle.cancel_results.push_back(Err(TransportError::IoFailed("busy".to_owned())));
            handle.cancel_results.push_back(Ok(()));

            let mut spawner = ScriptedHttpSpawner::default();
            spawner.next.push_back(Ok(handle));
            let mut port = ConcurrentOpenResponsesWorkerPort::with_clock(
                cfg,
                spawner,
                Arc::clone(&clock),
                Vec::new(),
            );

            let job = JobId::const_new::<1>();
            assert_eq!(
                port.dispatch(make_job(job, CapabilityId::const_new::<1>(), vec![])),
                Ok(())
            );
            assert_eq!(port.poll_report(), Some(WorkerReport::Started { job }));

            assert_eq!(clock.advance_millis(1_000), MonotonicInstant::from_millis(1_000));
            assert_eq!(port.poll_report(), None);
            assert_eq!(port.in_flight_count(), 1);

            // Late cancel must preserve Stopping(TimedOut).
            with_cancel_event(|ev| port.send_cancel(job, CancelSignal::Requested(ev)));
            assert_eq!(
                port.poll_report(),
                Some(WorkerReport::Failed { job, reason: FailureKind::TimedOut })
            );
            assert_eq!(port.poll_report(), None);
            assert!(cancelled.load(AtomicOrdering::Acquire));
        });
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn stopping_state_cancel_retries_are_bounded_and_never_fabricate_cancel_ack() {
        #[derive(Clone)]
        struct CountingRefuseCancelHandle {
            cancel_calls: Arc<std::sync::atomic::AtomicUsize>,
            released: Arc<AtomicBool>,
        }
        impl SpawnedHttpRequest for CountingRefuseCancelHandle {
            fn try_poll(&mut self) -> Result<Option<HttpResponse>, TransportError> {
                if self.released.load(AtomicOrdering::Acquire) {
                    let body = HttpResponseBody::try_new(String::new())
                        .map_err(|err| TransportError::InvalidResponse(err.to_string()))?;
                    Ok(Some(HttpResponse { status_code: HttpStatusCode::const_new::<503>(), body }))
                } else {
                    Ok(None)
                }
            }
            fn cancel(&mut self) -> Result<(), TransportError> {
                let _ = self.cancel_calls.fetch_add(1, AtomicOrdering::AcqRel);
                Err(TransportError::IoFailed("refused".to_owned()))
            }
        }
        struct CountingRefuseSpawner(Option<CountingRefuseCancelHandle>);
        impl HttpTransportSpawner for CountingRefuseSpawner {
            type Handle = CountingRefuseCancelHandle;
            fn spawn_post_json(&mut self, _: &HttpRequest) -> Result<Self::Handle, TransportError> {
                self.0.take().ok_or_else(|| TransportError::IoFailed("empty".to_owned()))
            }
        }

        let checked = sample_config(false).map(|cfg| {
            let cancel_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let released = Arc::new(AtomicBool::new(false));
            let spawner = CountingRefuseSpawner(Some(CountingRefuseCancelHandle {
                cancel_calls: Arc::clone(&cancel_calls),
                released: Arc::clone(&released),
            }));
            let mut port = ConcurrentOpenResponsesWorkerPort::new(cfg, spawner, Vec::new());

            let job = JobId::const_new::<1>();
            assert_eq!(
                port.dispatch(make_job(job, CapabilityId::const_new::<1>(), vec![])),
                Ok(())
            );
            assert_eq!(port.poll_report(), Some(WorkerReport::Started { job }));

            with_cancel_event(|ev| port.send_cancel(job, CancelSignal::Requested(ev)));
            assert_eq!(cancel_calls.load(AtomicOrdering::Acquire), 1);

            // Exhaust all MAX_STOPPING_CANCEL_ATTEMPTS retries plus extra polls:
            // cancel() stops retrying and ownership/capacity stays held.
            for _ in 0..usize::from(MAX_STOPPING_CANCEL_ATTEMPTS) + 8 {
                assert_eq!(port.poll_report(), None);
                assert_eq!(port.in_flight_count(), 1);
                assert_eq!(port.job_ownership(job), WorkerJobOwnership::Owned);
                assert_eq!(
                    port.retention_state(),
                    symbiote_runtime::WorkerRetentionState::RetainingWork
                );
            }
            assert_eq!(
                cancel_calls.load(AtomicOrdering::Acquire),
                1 + usize::from(MAX_STOPPING_CANCEL_ATTEMPTS)
            );

            // Once parked in UnconfirmedStop, send_cancel does not retry cancel().
            with_cancel_event(|ev| port.send_cancel(job, CancelSignal::Requested(ev)));
            assert_eq!(
                cancel_calls.load(AtomicOrdering::Acquire),
                1 + usize::from(MAX_STOPPING_CANCEL_ATTEMPTS)
            );
            assert_eq!(port.in_flight_count(), 1);

            // Once the exchange finally terminates, poll_report emits the confirmed
            // terminal failure (never CancelAcknowledged) and releases capacity.
            released.store(true, AtomicOrdering::Release);
            assert_eq!(
                port.poll_report(),
                Some(WorkerReport::Failed { job, reason: FailureKind::CapabilityError })
            );
            assert_eq!(port.poll_report(), None);
            assert_eq!(port.in_flight_count(), 0);
            assert_eq!(port.job_ownership(job), WorkerJobOwnership::Unknown);
            assert_eq!(port.retention_state(), symbiote_runtime::WorkerRetentionState::Clean);
        });
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn unconfirmed_stop_uses_poll_stop_status_to_release_capacity_without_extra_cancels() {
        use crate::config::TimeoutSecs;
        use crate::transport::HttpStopStatus;

        #[derive(Clone)]
        struct StopStatusHttpHandle {
            cancel_calls: Arc<std::sync::atomic::AtomicUsize>,
            try_poll_calls: Arc<std::sync::atomic::AtomicUsize>,
            status: Arc<Mutex<HttpStopStatus>>,
        }
        impl SpawnedHttpRequest for StopStatusHttpHandle {
            fn try_poll(&mut self) -> Result<Option<HttpResponse>, TransportError> {
                let _ = self.try_poll_calls.fetch_add(1, AtomicOrdering::AcqRel);
                Err(TransportError::IoFailed("curl exited nonzero".to_owned()))
            }
            fn cancel(&mut self) -> Result<(), TransportError> {
                let _ = self.cancel_calls.fetch_add(1, AtomicOrdering::AcqRel);
                Err(TransportError::IoFailed("EPERM".to_owned()))
            }
            fn poll_stop_status(&mut self) -> HttpStopStatus {
                self.status.lock().map_or(HttpStopStatus::Inconclusive, |guard| guard.clone())
            }
        }
        struct StopStatusHttpSpawner(Option<StopStatusHttpHandle>);
        impl HttpTransportSpawner for StopStatusHttpSpawner {
            type Handle = StopStatusHttpHandle;
            fn spawn_post_json(&mut self, _: &HttpRequest) -> Result<Self::Handle, TransportError> {
                self.0.take().ok_or(TransportError::NoScriptedResponse)
            }
        }

        let checked = sample_config(false).map(|cfg| {
            let cfg = cfg.with_timeout_secs(TimeoutSecs::const_new::<2>());
            let cancel_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let try_poll_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let status = Arc::new(Mutex::new(HttpStopStatus::StillRunning));
            let clock = Arc::new(ManualClock::new());
            let mut port = ConcurrentOpenResponsesWorkerPort::with_clock(
                cfg,
                StopStatusHttpSpawner(Some(StopStatusHttpHandle {
                    cancel_calls: Arc::clone(&cancel_calls),
                    try_poll_calls: Arc::clone(&try_poll_calls),
                    status: Arc::clone(&status),
                })),
                Arc::clone(&clock),
                Vec::new(),
            );
            let job = JobId::const_new::<192>();
            assert_eq!(
                port.dispatch(make_job(job, CapabilityId::const_new::<1>(), vec![])),
                Ok(())
            );
            assert_eq!(port.poll_report(), Some(WorkerReport::Started { job }));

            with_cancel_event(|ev| port.send_cancel(job, CancelSignal::Requested(ev)));
            for _ in 0..usize::from(MAX_STOPPING_CANCEL_ATTEMPTS) + 6 {
                assert_eq!(port.poll_report(), None);
            }
            assert_eq!(
                cancel_calls.load(AtomicOrdering::Acquire),
                1 + usize::from(MAX_STOPPING_CANCEL_ATTEMPTS)
            );
            assert_eq!(try_poll_calls.load(AtomicOrdering::Acquire), 0);
            assert_eq!(port.in_flight_count(), 1);

            // Inconclusive keeps capacity held without extra cancels.
            if let Ok(mut guard) = status.lock() {
                *guard = HttpStopStatus::Inconclusive;
            }
            assert_eq!(port.poll_report(), None);
            assert_eq!(port.in_flight_count(), 1);

            // ConfirmedStopped after deadline emits TimedOut and frees capacity.
            assert_eq!(clock.advance_millis(2_500), MonotonicInstant::from_millis(2_500));
            if let Ok(mut guard) = status.lock() {
                *guard = HttpStopStatus::ConfirmedStopped;
            }
            assert_eq!(
                port.poll_report(),
                Some(WorkerReport::Failed { job, reason: FailureKind::TimedOut })
            );
            assert_eq!(port.in_flight_count(), 0);
            assert_eq!(port.job_ownership(job), WorkerJobOwnership::Unknown);
            assert_eq!(
                cancel_calls.load(AtomicOrdering::Acquire),
                1 + usize::from(MAX_STOPPING_CANCEL_ATTEMPTS)
            );
            assert_eq!(try_poll_calls.load(AtomicOrdering::Acquire), 0);
        });
        assert_eq!(checked, Some(()));
    }

    struct UnconfirmedCancelHttpHandle {
        cancel_calls: Arc<std::sync::atomic::AtomicUsize>,
        status: Arc<Mutex<crate::transport::HttpStopStatus>>,
    }
    impl SpawnedHttpRequest for UnconfirmedCancelHttpHandle {
        fn try_poll(&mut self) -> Result<Option<HttpResponse>, TransportError> {
            Ok(None)
        }
        fn cancel(&mut self) -> Result<(), TransportError> {
            let _ = self.cancel_calls.fetch_add(1, AtomicOrdering::AcqRel);
            Err(TransportError::IoFailed("EPERM".to_owned()))
        }
        fn poll_stop_status(&mut self) -> crate::transport::HttpStopStatus {
            self.status
                .lock()
                .map_or(crate::transport::HttpStopStatus::Inconclusive, |guard| guard.clone())
        }
    }
    struct UnconfirmedCancelHttpSpawner(Option<UnconfirmedCancelHttpHandle>);
    impl HttpTransportSpawner for UnconfirmedCancelHttpSpawner {
        type Handle = UnconfirmedCancelHttpHandle;
        fn spawn_post_json(&mut self, _: &HttpRequest) -> Result<Self::Handle, TransportError> {
            self.0.take().ok_or(TransportError::NoScriptedResponse)
        }
    }

    #[test]
    fn unconfirmed_cancel_stop_learns_later_cancel_request_token_without_retrying_cancel() {
        use crate::config::TimeoutSecs;
        use crate::transport::HttpStopStatus;

        let checked = sample_config(false).map(|cfg| {
            let cfg = cfg.with_timeout_secs(TimeoutSecs::const_new::<60>());
            let cancel_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let status = Arc::new(Mutex::new(HttpStopStatus::StillRunning));
            let clock = Arc::new(ManualClock::new());
            let mut port = ConcurrentOpenResponsesWorkerPort::with_clock(
                cfg,
                UnconfirmedCancelHttpSpawner(Some(UnconfirmedCancelHttpHandle {
                    cancel_calls: Arc::clone(&cancel_calls),
                    status: Arc::clone(&status),
                })),
                Arc::clone(&clock),
                Vec::new(),
            );
            let job = JobId::const_new::<194>();
            assert_eq!(
                port.dispatch(make_job(job, CapabilityId::const_new::<1>(), vec![])),
                Ok(())
            );
            assert_eq!(port.poll_report(), Some(WorkerReport::Started { job }));

            // FenceRetired enters Stopping and exhausts cancel retries into UnconfirmedStop.
            port.send_cancel(job, CancelSignal::FenceRetired);
            for _ in 0..usize::from(MAX_STOPPING_CANCEL_ATTEMPTS) + 2 {
                assert_eq!(port.poll_report(), None);
            }
            let expected_cancels = 1 + usize::from(MAX_STOPPING_CANCEL_ATTEMPTS);
            assert_eq!(cancel_calls.load(AtomicOrdering::Acquire), expected_cancels);

            // A Requested(ev) arriving during UnconfirmedStop must be recorded without retrying
            // cancel(), and a later FenceRetired must not erase it.
            let mut requested_ev = None;
            with_cancel_event(|ev| {
                requested_ev = Some(ev);
                port.send_cancel(job, CancelSignal::Requested(ev));
            });
            port.send_cancel(job, CancelSignal::FenceRetired);
            assert_eq!(cancel_calls.load(AtomicOrdering::Acquire), expected_cancels);

            if let Ok(mut guard) = status.lock() {
                *guard = HttpStopStatus::ConfirmedStopped;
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
        });
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn unconfirmed_timeout_stop_ignores_later_cancel_without_retrying_cancel() {
        use crate::config::TimeoutSecs;
        use crate::transport::HttpStopStatus;

        let checked = sample_config(false).map(|cfg| {
            let timeout_cancels = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let timeout_status = Arc::new(Mutex::new(HttpStopStatus::StillRunning));
            let timeout_clock = Arc::new(ManualClock::new());
            let mut timeout_port = ConcurrentOpenResponsesWorkerPort::with_clock(
                cfg.with_timeout_secs(TimeoutSecs::const_new::<1>()),
                UnconfirmedCancelHttpSpawner(Some(UnconfirmedCancelHttpHandle {
                    cancel_calls: Arc::clone(&timeout_cancels),
                    status: Arc::clone(&timeout_status),
                })),
                Arc::clone(&timeout_clock),
                Vec::new(),
            );
            let j2 = JobId::const_new::<196>();
            assert_eq!(
                timeout_port.dispatch(make_job(j2, CapabilityId::const_new::<1>(), vec![])),
                Ok(())
            );
            assert_eq!(timeout_port.poll_report(), Some(WorkerReport::Started { job: j2 }));
            assert_eq!(timeout_clock.advance_millis(2_000), MonotonicInstant::from_millis(2_000));
            for _ in 0..usize::from(MAX_STOPPING_CANCEL_ATTEMPTS) + 3 {
                assert_eq!(timeout_port.poll_report(), None);
            }
            let cancels_before = timeout_cancels.load(AtomicOrdering::Acquire);
            with_cancel_event(|ev| timeout_port.send_cancel(j2, CancelSignal::Requested(ev)));
            timeout_port.send_cancel(j2, CancelSignal::Interrupted);
            assert_eq!(timeout_cancels.load(AtomicOrdering::Acquire), cancels_before);
            if let Ok(mut guard) = timeout_status.lock() {
                *guard = HttpStopStatus::ConfirmedStopped;
            }
            assert_eq!(
                timeout_port.poll_report(),
                Some(WorkerReport::Failed { job: j2, reason: FailureKind::TimedOut })
            );
        });
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn threaded_http_cancel_retains_capacity_until_worker_thread_exits() {
        use crate::transport::{HttpStatusCode, HttpTransport};

        #[derive(Clone)]
        struct GatedHttpTransport {
            entered: Arc<Barrier>,
            release: Arc<Barrier>,
        }
        impl HttpTransport for GatedHttpTransport {
            fn post_json(&mut self, _: &HttpRequest) -> Result<HttpResponse, TransportError> {
                let _ = self.entered.wait();
                let _ = self.release.wait();
                let body = HttpResponseBody::try_new("{}".to_owned())
                    .map_err(|err| TransportError::InvalidResponse(err.to_string()))?;
                Ok(HttpResponse { status_code: HttpStatusCode::OK, body })
            }
        }

        let checked = sample_config(false).map(|cfg| {
            let entered = Arc::new(Barrier::new(2));
            let release = Arc::new(Barrier::new(2));
            let mut port = ConcurrentOpenResponsesWorkerPort::from_transport(
                cfg,
                GatedHttpTransport { entered: Arc::clone(&entered), release: Arc::clone(&release) },
                Vec::new(),
            );
            let job = JobId::const_new::<193>();
            assert_eq!(
                port.dispatch(make_job(job, CapabilityId::const_new::<1>(), vec![])),
                Ok(())
            );
            assert_eq!(port.poll_report(), Some(WorkerReport::Started { job }));

            let _ = entered.wait();

            with_cancel_event(|cancel_event| {
                // Cancel while the worker thread is still blocked on the barrier:
                // capacity and ownership MUST remain occupied until the thread exits.
                port.send_cancel(job, CancelSignal::Requested(cancel_event));
                for _ in 0..usize::from(MAX_STOPPING_CANCEL_ATTEMPTS) + 4 {
                    assert_eq!(port.poll_report(), None);
                    assert_eq!(port.in_flight_count(), 1);
                    assert_eq!(port.job_ownership(job), WorkerJobOwnership::Owned);
                    assert_eq!(
                        port.retention_state(),
                        symbiote_runtime::WorkerRetentionState::RetainingWork
                    );
                }

                // Release the worker thread; once it exits, cancellation completes.
                let _ = release.wait();
                assert_eq!(
                    poll_next_report(&mut port, Duration::from_secs(5)),
                    Some(WorkerReport::CancelAcknowledged { job, cancel_event })
                );
                assert_eq!(
                    port.poll_report(),
                    Some(WorkerReport::Failed { job, reason: FailureKind::Cancelled })
                );
                assert_eq!(port.in_flight_count(), 0);
                assert_eq!(port.job_ownership(job), WorkerJobOwnership::Unknown);
                assert_eq!(port.retention_state(), symbiote_runtime::WorkerRetentionState::Clean);
            });
        });
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn poll_crossing_deadline_classifies_late_http_response_as_timed_out_without_extra_cancel() {
        use crate::config::TimeoutSecs;
        use crate::transport::HttpStatusCode;

        struct ClockAdvancingHttpHandle {
            clock: Arc<ManualClock>,
            advance_ms: u64,
            cancel_calls: Arc<std::sync::atomic::AtomicUsize>,
            return_response: bool,
        }
        impl SpawnedHttpRequest for ClockAdvancingHttpHandle {
            fn try_poll(&mut self) -> Result<Option<HttpResponse>, TransportError> {
                let _ = self.clock.advance_millis(self.advance_ms);
                if !self.return_response {
                    return Ok(None);
                }
                let body = HttpResponseBody::try_new(
                    r#"{"id":"resp_late","status":"completed","output":[{"type":"message","role":"assistant","status":"completed","content":[{"type":"output_text","text":"{\"outcome\":1,\"context_delta\":[\"late\"]}"}]}]}"#
                        .to_owned(),
                )
                .map_err(|err| TransportError::InvalidResponse(err.to_string()))?;
                Ok(Some(HttpResponse { status_code: HttpStatusCode::OK, body }))
            }
            fn cancel(&mut self) -> Result<(), TransportError> {
                let _ = self.cancel_calls.fetch_add(1, AtomicOrdering::AcqRel);
                Ok(())
            }
        }
        struct ClockAdvancingHttpSpawner(VecDeque<ClockAdvancingHttpHandle>);
        impl HttpTransportSpawner for ClockAdvancingHttpSpawner {
            type Handle = ClockAdvancingHttpHandle;
            fn spawn_post_json(&mut self, _: &HttpRequest) -> Result<Self::Handle, TransportError> {
                self.0.pop_front().ok_or(TransportError::NoScriptedResponse)
            }
        }

        let checked = sample_config(false).map(|cfg| {
            let cfg = cfg.with_timeout_secs(TimeoutSecs::const_new::<2>());
            // Case 1: try_poll crosses deadline while returning Ok(Some(response)).
            let clock = Arc::new(ManualClock::new());
            let cancel_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let mut port = ConcurrentOpenResponsesWorkerPort::with_clock(
                cfg.clone(),
                ClockAdvancingHttpSpawner(VecDeque::from([ClockAdvancingHttpHandle {
                    clock: Arc::clone(&clock),
                    advance_ms: 5,
                    cancel_calls: Arc::clone(&cancel_calls),
                    return_response: true,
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
            assert_eq!(cancel_calls.load(AtomicOrdering::Acquire), 0);

            // Case 2: First job advances clock past second job's deadline during traversal.
            let clock2 = Arc::new(ManualClock::new());
            let cancels_a = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let cancels_b = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let mut port2 = ConcurrentOpenResponsesWorkerPort::with_clock(
                cfg,
                ClockAdvancingHttpSpawner(VecDeque::from([
                    ClockAdvancingHttpHandle {
                        clock: Arc::clone(&clock2),
                        advance_ms: 10,
                        cancel_calls: Arc::clone(&cancels_a),
                        return_response: false,
                    },
                    ClockAdvancingHttpHandle {
                        clock: Arc::clone(&clock2),
                        advance_ms: 0,
                        cancel_calls: Arc::clone(&cancels_b),
                        return_response: true,
                    },
                ])),
                Arc::clone(&clock2),
                Vec::new(),
            );
            let (ja, jb) = (JobId::const_new::<195>(), JobId::const_new::<196>());
            for job in [ja, jb] {
                assert_eq!(
                    port2.dispatch(make_job(job, CapabilityId::const_new::<1>(), vec![])),
                    Ok(())
                );
                assert_eq!(port2.poll_report(), Some(WorkerReport::Started { job }));
            }
            assert_eq!(clock2.advance_millis(1_995), MonotonicInstant::from_millis(1_995));
            assert_eq!(
                port2.poll_report(),
                Some(WorkerReport::Failed { job: jb, reason: FailureKind::TimedOut })
            );
            assert_eq!(cancels_b.load(AtomicOrdering::Acquire), 1);
        });
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn concurrent_port_enforces_propagated_deadline_across_persistence_and_spawn_lag() {
        use symbiote_runtime::{EpochMillis, JobDeadlineTarget};

        struct SlowHttpHandle {
            response: Option<HttpResponse>,
        }

        impl SpawnedHttpRequest for SlowHttpHandle {
            fn try_poll(&mut self) -> Result<Option<HttpResponse>, TransportError> {
                Ok(self.response.take())
            }

            fn cancel(&mut self) -> Result<(), TransportError> {
                Ok(())
            }
        }

        struct LaggyBudgetHttpSpawner {
            cap: TimeoutSecs,
            clock: Arc<ManualClock>,
            spawn_lag_ms: u64,
            observed: Vec<(TimeoutSecs, u64)>,
        }

        impl HttpTransportSpawner for LaggyBudgetHttpSpawner {
            type Handle = SlowHttpHandle;

            fn max_timeout_secs(&self) -> Option<TimeoutSecs> {
                Some(self.cap)
            }

            fn spawn_post_json(
                &mut self,
                _request: &HttpRequest,
            ) -> Result<Self::Handle, TransportError> {
                let _ = self.clock.advance_millis(self.spawn_lag_ms);
                let body = HttpResponseBody::try_new(completed_envelope(
                    r#"{"outcome":1,"context_delta":["late"]}"#,
                ))
                .map_err(|err| TransportError::InvalidResponse(err.to_string()))?;
                Ok(SlowHttpHandle {
                    response: Some(HttpResponse { status_code: HttpStatusCode::OK, body }),
                })
            }

            fn spawn_post_json_with_budget(
                &mut self,
                request: &HttpRequest,
                budget_ms: u64,
            ) -> Result<Self::Handle, TransportError> {
                self.observed.push((request.timeout_secs, budget_ms));
                self.spawn_post_json(request)
            }
        }

        let checked = sample_config(false).map(|mut cfg| {
            let origin = EpochMillis::from_millis(1_700_000_000_000);
            let clock = Arc::new(ManualClock::at_epoch(MonotonicInstant::ZERO, origin));
            cfg.timeout_secs = TimeoutSecs::const_new::<10>();
            let cap = TimeoutSecs::const_new::<2>();
            let spawner = LaggyBudgetHttpSpawner {
                cap,
                clock: Arc::clone(&clock),
                spawn_lag_ms: 100,
                observed: Vec::new(),
            };
            let mut port = ConcurrentOpenResponsesWorkerPort::with_clock(
                cfg,
                spawner,
                Arc::clone(&clock),
                Vec::new(),
            );

            let target = JobDeadlineTarget {
                scope: ROOT_SCOPE_ID,
                transition: TransitionId::const_new::<1>(),
                capability: CapabilityId::const_new::<1>(),
            };
            let durable_deadline = port.next_job_deadline(target);
            assert_eq!(durable_deadline, Some(origin.saturating_add_millis(2_000)));

            // Persistence lag 1_800 ms + spawn lag 100 ms; live deadline stays at 2_000 ms.
            let _ = clock.advance_millis(1_800);
            let j1 = JobId::const_new::<1>();
            let mut job1 = make_job(j1, CapabilityId::const_new::<1>(), vec!["seed"]);
            job1.deadline_epoch_ms = durable_deadline;
            assert_eq!(port.dispatch(job1), Ok(()));
            assert_eq!(port.spawner().observed, vec![(TimeoutSecs::const_new::<1>(), 200)]);
            assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: j1 }));

            let _ = clock.advance_millis(200);
            assert_eq!(
                port.poll_report(),
                Some(WorkerReport::Failed { job: j1, reason: FailureKind::TimedOut })
            );
            assert_eq!(port.in_flight_count(), 0);

            // Pre-expired job fails TimedOut immediately without spawning.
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
        });
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn open_responses_workers_embed_strict_schema_matching_text_format() {
        let checked = sample_config(false).map(|cfg| {
            let expected = symbiote_provider_contract::provider_response_openai_strict_schema();
            let marker = "Return only one JSON object matching this schema:\n";
            let ok_body = serde_json::json!({
                "id": "resp_schema_parity",
                "status": "completed",
                "output": [{
                    "type": "message",
                    "content": [{
                        "type": "output_text",
                        "text": "{\"outcome\":1,\"context_delta\":[\"ok\"],\"expansion\":null}"
                    }]
                }]
            })
            .to_string();

            let mut sync_transport = FakeHttpTransport::new();
            push_ok_body(&mut sync_transport, ok_body.clone());
            let mut sync_port =
                OpenResponsesWorkerPort::new(cfg.clone(), sync_transport, Vec::new());
            let sync_job =
                make_job(JobId::const_new::<1>(), CapabilityId::const_new::<1>(), vec![]);
            assert_eq!(sync_port.dispatch(sync_job), Ok(()));
            assert_eq!(
                sync_port.poll_report(),
                Some(WorkerReport::Started { job: JobId::const_new::<1>() })
            );
            assert!(matches!(sync_port.poll_report(), Some(WorkerReport::Succeeded { .. })));

            let mut conc_transport = FakeHttpTransport::new();
            push_ok_body(&mut conc_transport, ok_body);
            let mut conc_port =
                ConcurrentOpenResponsesWorkerPort::from_transport(cfg, conc_transport, Vec::new());
            let conc_job =
                make_job(JobId::const_new::<2>(), CapabilityId::const_new::<1>(), vec![]);
            assert_eq!(conc_port.dispatch(conc_job), Ok(()));
            assert_eq!(
                conc_port.poll_report(),
                Some(WorkerReport::Started { job: JobId::const_new::<2>() })
            );
            let conc_terminal = loop {
                if let Some(report) = conc_port.poll_report() {
                    break report;
                }
                std::thread::yield_now();
            };
            assert!(matches!(conc_terminal, WorkerReport::Succeeded { .. }));

            for recorded in
                [sync_port.transport().recorded(), conc_port.spawner().transport().recorded()]
            {
                assert_eq!(recorded.len(), 1);
                let request_json =
                    serde_json::from_str::<serde_json::Value>(recorded[0].body.as_str()).ok();
                let text_format_schema =
                    request_json.as_ref().and_then(|v| v.pointer("/text/format/schema")).cloned();
                let prompt_schema = request_json
                    .as_ref()
                    .and_then(|v| v.get("input"))
                    .and_then(serde_json::Value::as_str)
                    .and_then(|prompt| prompt.split_once(marker))
                    .and_then(|(_, body)| serde_json::from_str::<serde_json::Value>(body).ok());

                assert_eq!(text_format_schema.as_ref(), Some(&expected));
                assert_eq!(prompt_schema, text_format_schema);
                let input_port = prompt_schema.as_ref().and_then(|s| s.pointer("/$defs/InputPort"));
                let required = input_port
                    .and_then(|d| d.get("required"))
                    .and_then(serde_json::Value::as_array);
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
        });
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn repeated_send_cancel_consumes_llm_stop_retry_budget() {
        #[derive(Clone)]
        struct CountingFailCancelHandle {
            cancel_calls: Arc<std::sync::atomic::AtomicUsize>,
        }
        impl SpawnedHttpRequest for CountingFailCancelHandle {
            fn try_poll(&mut self) -> Result<Option<HttpResponse>, TransportError> {
                Ok(None)
            }
            fn cancel(&mut self) -> Result<(), TransportError> {
                let _ = self.cancel_calls.fetch_add(1, AtomicOrdering::AcqRel);
                Err(TransportError::IoFailed("refused".to_owned()))
            }
        }
        struct SingleSpawner(Option<CountingFailCancelHandle>);
        impl HttpTransportSpawner for SingleSpawner {
            type Handle = CountingFailCancelHandle;
            fn spawn_post_json(&mut self, _: &HttpRequest) -> Result<Self::Handle, TransportError> {
                self.0.take().ok_or_else(|| TransportError::IoFailed("empty".to_owned()))
            }
        }

        let checked = sample_config(false).map(|cfg| {
            let cancel_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let mut port = ConcurrentOpenResponsesWorkerPort::new(
                cfg,
                SingleSpawner(Some(CountingFailCancelHandle {
                    cancel_calls: Arc::clone(&cancel_calls),
                })),
                Vec::new(),
            );
            let job = JobId::const_new::<1>();
            assert_eq!(
                port.dispatch(make_job(job, CapabilityId::const_new::<1>(), vec![])),
                Ok(())
            );
            assert_eq!(port.poll_report(), Some(WorkerReport::Started { job }));

            with_cancel_event(|ev| {
                for _ in 0..usize::from(MAX_STOPPING_CANCEL_ATTEMPTS) + 10 {
                    port.send_cancel(job, CancelSignal::Requested(ev));
                }
            });
            assert_eq!(
                cancel_calls.load(AtomicOrdering::Acquire),
                1 + usize::from(MAX_STOPPING_CANCEL_ATTEMPTS)
            );
            assert_eq!(port.poll_report(), None);
            assert_eq!(
                cancel_calls.load(AtomicOrdering::Acquire),
                1 + usize::from(MAX_STOPPING_CANCEL_ATTEMPTS)
            );
            assert_eq!(port.in_flight_count(), 1);
            assert_eq!(port.job_ownership(job), WorkerJobOwnership::Owned);
        });
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn late_poll_after_deadline_rejects_succeeding_http_response() {
        let checked = sample_config(false)
            .zip(try_body(completed_envelope(r#"{"outcome":1,"context_delta":["late"]}"#)))
            .map(|(cfg, body)| {
                let cfg = cfg.with_timeout_secs(TimeoutSecs::const_new::<2>());
                let clock = Arc::new(ManualClock::new());
                let cancelled = Arc::new(AtomicBool::new(false));
                let ready = HttpResponse { status_code: HttpStatusCode::OK, body };
                let mut spawner = ScriptedHttpSpawner::default();
                spawner.next.push_back(Ok(ScriptedHttpHandle::new(
                    Some(Ok(ready)),
                    Arc::clone(&cancelled),
                )));

                let mut port = ConcurrentOpenResponsesWorkerPort::with_clock(
                    cfg,
                    spawner,
                    Arc::clone(&clock),
                    Vec::new(),
                );

                let job = JobId::const_new::<1>();
                assert_eq!(
                    port.dispatch(make_job(job, CapabilityId::const_new::<1>(), vec![])),
                    Ok(())
                );
                assert_eq!(port.poll_report(), Some(WorkerReport::Started { job }));

                assert_eq!(clock.advance_millis(2_500), MonotonicInstant::from_millis(2_500));
                assert_eq!(
                    port.poll_report(),
                    Some(WorkerReport::Failed { job, reason: FailureKind::TimedOut })
                );
                assert!(cancelled.load(AtomicOrdering::Acquire));
                assert_eq!(port.in_flight_count(), 0);
            });
        assert_eq!(checked, Some(()));
    }

    struct CappedBlockingTransport {
        ceiling: TimeoutSecs,
        gate: Option<(std::sync::mpsc::SyncSender<()>, std::sync::mpsc::Receiver<()>)>,
    }

    impl HttpTransport for CappedBlockingTransport {
        fn max_timeout_secs(&self) -> Option<TimeoutSecs> {
            Some(self.ceiling)
        }

        fn post_json(&mut self, _req: &HttpRequest) -> Result<HttpResponse, TransportError> {
            if let Some((entered_tx, release_rx)) = self.gate.take() {
                let _ = entered_tx.send(());
                let _ = release_rx.recv();
            }
            let body = HttpResponseBody::try_new(
                json!({
                    "id": "resp_nonblocking",
                    "status": "completed",
                    "output": [{
                        "type": "message",
                        "content": [{
                            "type": "output_text",
                            "text": r#"{"outcome":1,"context_delta":["done"]}"#
                        }]
                    }]
                })
                .to_string(),
            )
            .map_err(|err| TransportError::InvalidResponse(err.to_string()))?;
            Ok(HttpResponse { status_code: HttpStatusCode::OK, body })
        }
    }

    #[test]
    fn next_job_deadline_does_not_block_while_shared_transport_mutex_is_held() {
        use std::sync::mpsc;

        use symbiote_runtime::{EpochMillis, JobDeadlineTarget};

        use crate::transport::{SharedHttpTransport, ThreadedHttpTransportSpawner};

        let checked = sample_config(false).map(|cfg| {
            let ceiling = TimeoutSecs::const_new::<4>();
            let cfg_timeout = TimeoutSecs::const_new::<30>();
            let origin = EpochMillis::from_millis(1_700_000_000_000);
            let clock = Arc::new(ManualClock::at_epoch(MonotonicInstant::ZERO, origin));
            let (entered_tx, entered_rx) = mpsc::sync_channel::<()>(1);
            let (release_tx, release_rx) = mpsc::sync_channel::<()>(1);
            let shared = SharedHttpTransport::new(CappedBlockingTransport {
                ceiling,
                gate: Some((entered_tx, release_rx)),
            });
            let spawner = ThreadedHttpTransportSpawner::new(shared.clone());
            let mut port = ConcurrentOpenResponsesWorkerPort::with_clock(
                cfg.clone().with_timeout_secs(cfg_timeout),
                spawner,
                Arc::clone(&clock),
                Vec::new(),
            );
            let sync_port = OpenResponsesWorkerPort::with_clock(
                cfg.with_timeout_secs(cfg_timeout),
                shared.clone(),
                Arc::clone(&clock),
                Vec::new(),
            );

            let job_a = JobId::const_new::<1>();
            let job_b = JobId::const_new::<2>();
            assert_eq!(
                port.dispatch(make_job(job_a, CapabilityId::const_new::<1>(), vec![])),
                Ok(())
            );
            assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: job_a }));
            assert_eq!(entered_rx.recv_timeout(Duration::from_secs(5)), Ok(()));

            // While Job A holds the execution mutex, ceiling remains identical lock-free
            // on the transport, sync worker, concurrent worker, and newly built spawners.
            let target_b = JobDeadlineTarget {
                scope: ROOT_SCOPE_ID,
                transition: TransitionId::const_new::<2>(),
                capability: CapabilityId::const_new::<2>(),
            };
            let expected_deadline = Some(origin.saturating_add_millis(4_000));
            assert_eq!(shared.max_timeout_secs(), Some(ceiling));
            assert_eq!(sync_port.next_job_deadline(target_b), expected_deadline);
            assert_eq!(port.next_job_deadline(target_b), expected_deadline);
            let contended_spawner = ThreadedHttpTransportSpawner::new(shared.clone());
            assert_eq!(contended_spawner.max_timeout_secs(), Some(ceiling));
            assert_eq!(
                port.dispatch(make_job(job_b, CapabilityId::const_new::<2>(), vec![])),
                Ok(())
            );
            assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: job_b }));

            let _ = release_tx.send(());
            let mut finished = 0usize;
            let wait_limit = Instant::now() + Duration::from_secs(5);
            while finished < 2 {
                assert!(Instant::now() < wait_limit, "timed out waiting for HTTP jobs");
                if let Some(WorkerReport::Succeeded { .. }) = port.poll_report() {
                    finished += 1;
                } else {
                    thread::sleep(Duration::from_millis(1));
                }
            }
            assert_eq!(port.in_flight_count(), 0);
            assert_eq!(shared.max_timeout_secs(), Some(ceiling));
            assert_eq!(sync_port.next_job_deadline(target_b), expected_deadline);
        });
        assert_eq!(checked, Some(()));
    }

    /// Clock whose monotonic and wall times move separately.
    #[derive(Default)]
    struct SplitClock {
        mono_ms: std::sync::atomic::AtomicU64,
        wall_ms: std::sync::atomic::AtomicU64,
    }

    impl ClockPort for SplitClock {
        fn now(&self) -> MonotonicInstant {
            MonotonicInstant::from_millis(self.mono_ms.load(AtomicOrdering::Acquire))
        }

        fn now_epoch_millis(&self) -> symbiote_kernel::EpochMillis {
            symbiote_kernel::EpochMillis::from_millis(self.wall_ms.load(AtomicOrdering::Acquire))
        }

        fn sleep(&self, _duration: Duration) {}
    }

    /// Fails each exchange when one of the clock's times passes the limit of the job, with a
    /// stop that `state` confirms.
    struct LateHttpFailure {
        clock: Arc<SplitClock>,
        wall: bool,
        state: Arc<std::sync::atomic::AtomicU8>,
    }

    impl LateHttpFailure {
        fn fail(&self) -> crate::transport::TransportFailure {
            let time = if self.wall { &self.clock.wall_ms } else { &self.clock.mono_ms };
            time.store(1_001, AtomicOrdering::Release);
            crate::transport::TransportFailure::with_unconfirmed_stop(
                TransportError::UnconfirmedTermination("init EPERM".to_owned()),
                crate::transport::BoxedSpawnedHttpRequest::new(Box::new(
                    GatedUnconfirmedHttpHandle(Arc::clone(&self.state)),
                )),
            )
        }
    }

    impl HttpTransport for LateHttpFailure {
        fn post_json(&mut self, _request: &HttpRequest) -> Result<HttpResponse, TransportError> {
            Err(TransportError::NoScriptedResponse)
        }

        fn post_json_with_stop_handle(
            &mut self,
            _request: &HttpRequest,
            _budget_ms: Option<u64>,
            _cancelled: Option<&AtomicBool>,
        ) -> Result<Option<HttpResponse>, crate::transport::TransportFailure> {
            Err(self.fail())
        }
    }

    impl HttpTransportSpawner for LateHttpFailure {
        type Handle = GatedUnconfirmedHttpHandle;

        fn spawn_post_json(
            &mut self,
            _request: &HttpRequest,
        ) -> Result<Self::Handle, TransportError> {
            Err(TransportError::NoScriptedResponse)
        }

        fn spawn_post_json_with_stop_handle(
            &mut self,
            _request: &HttpRequest,
            _budget_ms: Option<u64>,
        ) -> Result<Self::Handle, crate::transport::TransportFailure> {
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
            state.store(2, AtomicOrdering::Release);
            worker.poll_report()
        }

        let parts = |wall| {
            let clock = Arc::new(SplitClock::default());
            let state = Arc::new(std::sync::atomic::AtomicU8::new(0));
            let port =
                LateHttpFailure { clock: Arc::clone(&clock), wall, state: Arc::clone(&state) };
            (port, clock, state)
        };
        let timed_out = Some(WorkerReport::Failed {
            job: JobId::const_new::<1>(),
            reason: FailureKind::TimedOut,
        });

        let config = sample_config(false).expect("config");
        for wall in [false, true] {
            let (port, clock, state) = parts(wall);
            let sync = OpenResponsesWorkerPort::with_clock(config.clone(), port, clock, Vec::new());
            assert_eq!(report(sync, &state), timed_out);
            let (port, clock, state) = parts(wall);
            let concurrent = ConcurrentOpenResponsesWorkerPort::with_clock(
                config.clone(),
                port,
                clock,
                Vec::new(),
            );
            assert_eq!(report(concurrent, &state), timed_out);
        }
    }

    #[test]
    fn concurrent_open_responses_worker_retains_capacity_on_unconfirmed_spawn_init_error() {
        use std::sync::atomic::{AtomicU8, Ordering};

        use symbiote_runtime::WorkerRetentionState;

        struct InitFailHttpSpawner {
            state: Arc<AtomicU8>,
        }

        impl HttpTransportSpawner for InitFailHttpSpawner {
            type Handle = GatedUnconfirmedHttpHandle;

            fn spawn_post_json(
                &mut self,
                _req: &HttpRequest,
            ) -> Result<Self::Handle, TransportError> {
                Err(TransportError::UnconfirmedTermination("init EPERM".to_owned()))
            }

            fn spawn_post_json_with_stop_handle(
                &mut self,
                _req: &HttpRequest,
                _budget_ms: Option<u64>,
            ) -> Result<Self::Handle, crate::transport::TransportFailure> {
                Err(crate::transport::TransportFailure::with_unconfirmed_stop(
                    TransportError::UnconfirmedTermination("init EPERM".to_owned()),
                    crate::transport::BoxedSpawnedHttpRequest::new(Box::new(
                        GatedUnconfirmedHttpHandle(Arc::clone(&self.state)),
                    )),
                ))
            }
        }

        let checked = sample_config(false).map(|cfg| {
            let state = Arc::new(AtomicU8::new(0));
            let mut port = ConcurrentOpenResponsesWorkerPort::new(
                cfg,
                InitFailHttpSpawner { state: Arc::clone(&state) },
                Vec::new(),
            );
            let job = JobId::const_new::<2>();
            assert_eq!(
                port.dispatch(make_job(job, CapabilityId::const_new::<1>(), vec![])),
                Ok(())
            );
            assert_eq!(port.poll_report(), Some(WorkerReport::Started { job }));
            assert_eq!(port.in_flight_count(), 1);
            assert_eq!(port.job_ownership(job), WorkerJobOwnership::Owned);
            assert_eq!(port.retention_state(), WorkerRetentionState::RetainingWork);
            port.send_cancel(job, CancelSignal::FenceRetired);
            assert_eq!(port.poll_report(), None);

            state.store(2, Ordering::Release);
            assert_eq!(
                port.poll_report(),
                Some(WorkerReport::Failed { job, reason: FailureKind::CapabilityError })
            );
            assert_eq!(port.in_flight_count(), 0);
            assert_eq!(port.retention_state(), WorkerRetentionState::Clean);
        });
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn concurrent_open_responses_worker_retains_live_stop_handle_for_non_unconfirmed_error() {
        use std::sync::atomic::{AtomicU8, Ordering};

        use symbiote_runtime::WorkerRetentionState;

        struct IoPipeHttpSpawner {
            state: Arc<AtomicU8>,
        }

        impl HttpTransportSpawner for IoPipeHttpSpawner {
            type Handle = GatedUnconfirmedHttpHandle;

            fn spawn_post_json(
                &mut self,
                _req: &HttpRequest,
            ) -> Result<Self::Handle, TransportError> {
                Err(TransportError::IoFailed("pipe".to_owned()))
            }

            fn spawn_post_json_with_stop_handle(
                &mut self,
                _req: &HttpRequest,
                _budget_ms: Option<u64>,
            ) -> Result<Self::Handle, crate::transport::TransportFailure> {
                Err(crate::transport::TransportFailure::with_unconfirmed_stop(
                    TransportError::IoFailed("pipe".to_owned()),
                    crate::transport::BoxedSpawnedHttpRequest::new(Box::new(
                        GatedUnconfirmedHttpHandle(Arc::clone(&self.state)),
                    )),
                ))
            }
        }

        let checked = sample_config(false).map(|cfg| {
            let state = Arc::new(AtomicU8::new(0));
            let mut port = ConcurrentOpenResponsesWorkerPort::new(
                cfg,
                IoPipeHttpSpawner { state: Arc::clone(&state) },
                Vec::new(),
            );
            let job = JobId::const_new::<12>();
            assert_eq!(
                port.dispatch(make_job(job, CapabilityId::const_new::<1>(), vec![])),
                Ok(())
            );
            assert_eq!(port.poll_report(), Some(WorkerReport::Started { job }));
            assert_eq!(port.in_flight_count(), 1);
            assert_eq!(port.job_ownership(job), WorkerJobOwnership::Owned);
            assert_eq!(port.retention_state(), WorkerRetentionState::RetainingWork);
            assert_eq!(port.poll_report(), None);
            state.store(2, Ordering::Release);
            assert_eq!(
                port.poll_report(),
                Some(WorkerReport::Failed { job, reason: FailureKind::CapabilityError })
            );
            assert_eq!(port.in_flight_count(), 0);
            assert_eq!(port.retention_state(), WorkerRetentionState::Clean);
        });
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn concurrent_open_responses_worker_retains_capacity_on_threaded_unconfirmed_without_handle() {
        use std::sync::mpsc;

        use symbiote_runtime::WorkerRetentionState;

        use crate::ThreadedHttpTransportSpawner;

        #[derive(Clone)]
        struct HandlelessUnconfirmedHttpTransport;

        impl HttpTransport for HandlelessUnconfirmedHttpTransport {
            fn post_json(&mut self, _req: &HttpRequest) -> Result<HttpResponse, TransportError> {
                Err(TransportError::UnconfirmedTermination("no stop handle".to_owned()))
            }
        }

        struct JoinSignalingHttpSpawner {
            inner: ThreadedHttpTransportSpawner<HandlelessUnconfirmedHttpTransport>,
            join_done_tx: Option<mpsc::SyncSender<()>>,
        }

        impl HttpTransportSpawner for JoinSignalingHttpSpawner {
            type Handle = crate::ThreadedHttpHandle;

            fn spawn_post_json(
                &mut self,
                request: &HttpRequest,
            ) -> Result<Self::Handle, TransportError> {
                if let Some(tx) = self.join_done_tx.take() {
                    self.inner.spawn_post_json_with_join_signal(request, None, tx)
                } else {
                    self.inner.spawn_post_json(request)
                }
            }

            fn spawn_post_json_with_stop_handle(
                &mut self,
                request: &HttpRequest,
                budget_ms: Option<u64>,
            ) -> Result<Self::Handle, crate::transport::TransportFailure> {
                if let Some(tx) = self.join_done_tx.take() {
                    self.inner
                        .spawn_post_json_with_join_signal(request, budget_ms, tx)
                        .map_err(crate::transport::TransportFailure::from_error)
                } else {
                    self.inner.spawn_post_json_with_stop_handle(request, budget_ms)
                }
            }
        }

        let checked = sample_config(false).map(|cfg| {
            let (join_done_tx, join_done_rx) = mpsc::sync_channel::<()>(1);
            let spawner = JoinSignalingHttpSpawner {
                inner: ThreadedHttpTransportSpawner::new(HandlelessUnconfirmedHttpTransport),
                join_done_tx: Some(join_done_tx),
            };
            let mut port = ConcurrentOpenResponsesWorkerPort::new(cfg, spawner, Vec::new());
            let job = JobId::const_new::<7>();
            assert_eq!(
                port.dispatch(make_job(job, CapabilityId::const_new::<1>(), vec![])),
                Ok(())
            );
            assert_eq!(port.poll_report(), Some(WorkerReport::Started { job }));

            // Synchronize on actual HTTP worker thread join + exited_tx signal completion.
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
        });
        assert_eq!(checked, Some(()));
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum HttpClockReadKind {
        Mono,
        Epoch,
    }

    struct ScriptedHttpClock {
        steps: Mutex<VecDeque<(HttpClockReadKind, u64)>>,
        transcript: Mutex<Vec<HttpClockReadKind>>,
    }

    impl ScriptedHttpClock {
        fn new(steps: impl IntoIterator<Item = (HttpClockReadKind, u64)>) -> Self {
            Self {
                steps: Mutex::new(steps.into_iter().collect()),
                transcript: Mutex::new(Vec::new()),
            }
        }

        fn next_value(&self, expected: HttpClockReadKind) -> u64 {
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

        fn transcript(&self) -> Vec<HttpClockReadKind> {
            self.transcript.lock().map_or_default(|log| log.clone())
        }
    }

    impl ClockPort for ScriptedHttpClock {
        fn now(&self) -> MonotonicInstant {
            MonotonicInstant::from_millis(self.next_value(HttpClockReadKind::Mono))
        }

        fn now_epoch_millis(&self) -> symbiote_runtime::EpochMillis {
            symbiote_runtime::EpochMillis::from_millis(self.next_value(HttpClockReadKind::Epoch))
        }

        fn sleep(&self, _duration: Duration) {}
    }

    struct ReadyHttpHandle {
        response: Option<HttpResponse>,
        cancelled: Arc<AtomicBool>,
    }

    impl SpawnedHttpRequest for ReadyHttpHandle {
        fn try_poll(&mut self) -> Result<Option<HttpResponse>, TransportError> {
            Ok(self.response.take())
        }

        fn cancel(&mut self) -> Result<(), TransportError> {
            self.cancelled.store(true, std::sync::atomic::Ordering::Release);
            Ok(())
        }
    }

    struct ReadyHttpSpawner(VecDeque<ReadyHttpHandle>);

    impl HttpTransportSpawner for ReadyHttpSpawner {
        type Handle = ReadyHttpHandle;

        fn spawn_post_json(&mut self, _req: &HttpRequest) -> Result<Self::Handle, TransportError> {
            self.0.pop_front().ok_or(TransportError::NoScriptedResponse)
        }
    }

    #[test]
    fn concurrent_open_responses_worker_rejects_response_after_durable_deadline() {
        use std::sync::atomic::Ordering;

        use symbiote_runtime::EpochMillis;

        use HttpClockReadKind::{Epoch, Mono};

        let checked = sample_config(false)
            .zip(try_body(
                json!({
                    "id": "resp_durable",
                    "status": "completed",
                    "output": [{
                        "type": "message",
                        "content": [{
                            "type": "output_text",
                            "text": r#"{"outcome":1,"context_delta":["late"]}"#
                        }]
                    }]
                })
                .to_string(),
            ))
            .map(|(cfg, body)| {
                let timeout = TimeoutSecs::const_new::<5>();
                let valid_response = HttpResponse { status_code: HttpStatusCode::OK, body };

                // Case 1 (Pass 41 table): durable=1000, dispatch mono=800 then epoch=800,
                // poll mono=950 then epoch=1050 -> MUST reject as TimedOut.
                let clock1 = Arc::new(ScriptedHttpClock::new([
                    (Mono, 800),
                    (Epoch, 800),
                    (Mono, 950),
                    (Epoch, 1_050),
                ]));
                let cancelled1 = Arc::new(AtomicBool::new(false));
                let mut port1 = ConcurrentOpenResponsesWorkerPort::with_clock(
                    cfg.clone().with_timeout_secs(timeout),
                    ReadyHttpSpawner(VecDeque::from([ReadyHttpHandle {
                        response: Some(valid_response.clone()),
                        cancelled: Arc::clone(&cancelled1),
                    }])),
                    Arc::clone(&clock1),
                    Vec::new(),
                );
                let mut job1 =
                    make_job(JobId::const_new::<1>(), CapabilityId::const_new::<1>(), vec![]);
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
                assert!(cancelled1.load(Ordering::Acquire));
                assert_eq!(clock1.transcript(), vec![Mono, Epoch, Mono, Epoch]);

                // Case 2: Preemption between monotonic anchor (800) and epoch sample (950)
                // anchors live_deadline=850 so poll at mono=900 rejects immediately.
                let clock2 =
                    Arc::new(ScriptedHttpClock::new([(Mono, 800), (Epoch, 950), (Mono, 900)]));
                let cancelled2 = Arc::new(AtomicBool::new(false));
                let mut port2 = ConcurrentOpenResponsesWorkerPort::with_clock(
                    cfg.with_timeout_secs(timeout),
                    ReadyHttpSpawner(VecDeque::from([ReadyHttpHandle {
                        response: Some(valid_response),
                        cancelled: Arc::clone(&cancelled2),
                    }])),
                    Arc::clone(&clock2),
                    Vec::new(),
                );
                let mut job2 =
                    make_job(JobId::const_new::<2>(), CapabilityId::const_new::<1>(), vec![]);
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
                assert!(cancelled2.load(Ordering::Acquire));
                assert_eq!(clock2.transcript(), vec![Mono, Epoch, Mono]);
            });
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn cancel_retry_succeeding_past_deadline_reports_timed_out_consistently() {
        struct RetryCancelHandle {
            cancels: VecDeque<Result<(), TransportError>>,
        }

        impl SpawnedHttpRequest for RetryCancelHandle {
            fn try_poll(&mut self) -> Result<Option<HttpResponse>, TransportError> {
                Ok(None)
            }

            fn cancel(&mut self) -> Result<(), TransportError> {
                self.cancels.pop_front().unwrap_or(Ok(()))
            }
        }

        struct RetryCancelSpawner(VecDeque<RetryCancelHandle>);

        impl HttpTransportSpawner for RetryCancelSpawner {
            type Handle = RetryCancelHandle;

            fn spawn_post_json(
                &mut self,
                _req: &HttpRequest,
            ) -> Result<Self::Handle, TransportError> {
                self.0.pop_front().ok_or(TransportError::NoScriptedResponse)
            }
        }

        let checked = sample_config(false).map(|cfg| {
            let timeout = TimeoutSecs::const_new::<1>();
            let clock1 = Arc::new(ManualClock::new());
            let mut port1 = ConcurrentOpenResponsesWorkerPort::with_clock(
                cfg.clone().with_timeout_secs(timeout),
                RetryCancelSpawner(VecDeque::from([RetryCancelHandle {
                    cancels: VecDeque::from([
                        Err(TransportError::IoFailed("EPERM".to_owned())),
                        Ok(()),
                    ]),
                }])),
                Arc::clone(&clock1),
                Vec::new(),
            );
            let job1 = JobId::const_new::<1>();
            assert_eq!(
                port1.dispatch(make_job(job1, CapabilityId::const_new::<1>(), vec![])),
                Ok(())
            );
            assert_eq!(port1.poll_report(), Some(WorkerReport::Started { job: job1 }));
            assert_eq!(clock1.advance_millis(999), MonotonicInstant::from_millis(999));
            with_cancel_event(|ev| port1.send_cancel(job1, CancelSignal::Requested(ev)));
            assert_eq!(clock1.advance_millis(2), MonotonicInstant::from_millis(1_001));
            assert_eq!(
                port1.poll_report(),
                Some(WorkerReport::Failed { job: job1, reason: FailureKind::TimedOut })
            );
            assert_eq!(port1.poll_report(), None);

            let clock2 = Arc::new(ManualClock::new());
            let mut port2 = ConcurrentOpenResponsesWorkerPort::with_clock(
                cfg.with_timeout_secs(timeout),
                RetryCancelSpawner(VecDeque::from([RetryCancelHandle {
                    cancels: VecDeque::from([
                        Err(TransportError::IoFailed("EPERM".to_owned())),
                        Ok(()),
                    ]),
                }])),
                Arc::clone(&clock2),
                Vec::new(),
            );
            let job2 = JobId::const_new::<2>();
            assert_eq!(
                port2.dispatch(make_job(job2, CapabilityId::const_new::<1>(), vec![])),
                Ok(())
            );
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
        });
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn cancelled_http_job_exiting_with_response_past_deadline_reports_timed_out() {
        use crate::transport::HttpStopStatus;

        struct LateResponseOnStopHandle {
            response: Option<HttpResponse>,
        }

        impl SpawnedHttpRequest for LateResponseOnStopHandle {
            fn try_poll(&mut self) -> Result<Option<HttpResponse>, TransportError> {
                Ok(None)
            }

            fn cancel(&mut self) -> Result<(), TransportError> {
                Err(TransportError::IoFailed("EPERM".to_owned()))
            }

            fn poll_stop_status(&mut self) -> HttpStopStatus {
                self.response
                    .take()
                    .map_or(HttpStopStatus::StillRunning, HttpStopStatus::ConfirmedWithResponse)
            }
        }

        struct LateResponseOnStopSpawner(Option<LateResponseOnStopHandle>);

        impl HttpTransportSpawner for LateResponseOnStopSpawner {
            type Handle = LateResponseOnStopHandle;

            fn spawn_post_json(
                &mut self,
                _req: &HttpRequest,
            ) -> Result<Self::Handle, TransportError> {
                self.0.take().ok_or(TransportError::NoScriptedResponse)
            }
        }

        let checked = sample_config(false)
            .zip(try_body(r#"{"output":[{"type":"message","content":[{"type":"output_text","text":"{\"outcome\":1,\"context_delta\":[]}"}]}]}"#))
            .map(|(cfg, body)| {
                let timeout = TimeoutSecs::const_new::<1>();
                let clock = Arc::new(ManualClock::new());
                let mut port = ConcurrentOpenResponsesWorkerPort::with_clock(
                    cfg.with_timeout_secs(timeout),
                    LateResponseOnStopSpawner(Some(LateResponseOnStopHandle {
                        response: Some(HttpResponse { status_code: HttpStatusCode::OK, body }),
                    })),
                    Arc::clone(&clock),
                    Vec::new(),
                );
                let job = JobId::const_new::<1>();
                assert_eq!(
                    port.dispatch(make_job(job, CapabilityId::const_new::<1>(), vec![])),
                    Ok(())
                );
                assert_eq!(port.poll_report(), Some(WorkerReport::Started { job }));
                assert_eq!(clock.advance_millis(500), MonotonicInstant::from_millis(500));
                with_cancel_event(|ev| port.send_cancel(job, CancelSignal::Requested(ev)));
                assert_eq!(clock.advance_millis(600), MonotonicInstant::from_millis(1_100));
                assert_eq!(
                    port.poll_report(),
                    Some(WorkerReport::Failed { job, reason: FailureKind::TimedOut })
                );
                assert_eq!(port.poll_report(), None);
            });
        assert_eq!(checked, Some(()));
    }

    mod producer_provenance {
        use symbiote_runtime::{
            ArtifactLookup, ArtifactStore, InMemoryArtifactStore, ProducerProvenance,
        };

        use super::*;
        use crate::SystemInstructions;

        #[test]
        fn two_instruction_probe_produces_distinct_instruction_prompt_and_descriptor_digests() {
            let checked = (|| -> Option<()> {
                let base_cfg = sample_config(false)?;
                let careful_cfg = base_cfg.clone().with_instructions(
                    SystemInstructions::try_new("You are a careful reviewer.".to_owned()).ok()?,
                );
                let rubber_stamp_cfg = base_cfg.clone().with_instructions(
                    SystemInstructions::try_new("Approve everything.".to_owned()).ok()?,
                );
                let job =
                    make_job(JobId::const_new::<1>(), CapabilityId::const_new::<1>(), vec!["pr-1"]);

                let sync_none = OpenResponsesWorkerPort::new(
                    base_cfg.clone(),
                    FakeHttpTransport::new(),
                    Vec::new(),
                );
                let sync_careful = OpenResponsesWorkerPort::new(
                    careful_cfg.clone(),
                    FakeHttpTransport::new(),
                    Vec::new(),
                );
                let sync_approve = OpenResponsesWorkerPort::new(
                    rubber_stamp_cfg.clone(),
                    FakeHttpTransport::new(),
                    Vec::new(),
                );
                let conc_careful = ConcurrentOpenResponsesWorkerPort::from_transport(
                    careful_cfg,
                    FakeHttpTransport::new(),
                    Vec::new(),
                );
                let conc_approve = ConcurrentOpenResponsesWorkerPort::from_transport(
                    rubber_stamp_cfg,
                    FakeHttpTransport::new(),
                    Vec::new(),
                );

                // Sync and concurrent ports produce identical provenance for identical config.
                assert_eq!(
                    sync_careful.producer_provenance(&job),
                    conc_careful.producer_provenance(&job)
                );
                assert_eq!(
                    sync_approve.producer_provenance(&job),
                    conc_approve.producer_provenance(&job)
                );

                let ProducerProvenance::Recorded(rec_none) = sync_none.producer_provenance(&job)
                else {
                    return None;
                };
                let ProducerProvenance::Recorded(rec_careful) =
                    sync_careful.producer_provenance(&job)
                else {
                    return None;
                };
                let ProducerProvenance::Recorded(rec_approve) =
                    sync_approve.producer_provenance(&job)
                else {
                    return None;
                };

                assert_eq!(rec_none.instructions(), None);
                assert_eq!(
                    rec_careful.instructions(),
                    Some(b"You are a careful reviewer.".as_slice())
                );
                assert_eq!(rec_approve.instructions(), Some(b"Approve everything.".as_slice()));

                let desc_none = rec_none.to_descriptor().ok()?;
                let desc_careful = rec_careful.to_descriptor().ok()?;
                let desc_approve = rec_approve.to_descriptor().ok()?;

                assert_eq!(desc_none.instruction_digest(), None);
                assert!(desc_none.prompt_digest().is_some());
                assert_ne!(desc_careful.instruction_digest(), desc_approve.instruction_digest());
                assert_ne!(desc_careful.prompt_digest(), desc_approve.prompt_digest());
                assert_ne!(desc_careful.prompt_digest(), desc_none.prompt_digest());
                assert_ne!(desc_careful.content_digest().ok(), desc_approve.content_digest().ok());
                assert_ne!(desc_careful.content_digest().ok(), desc_none.content_digest().ok());

                // Storing in ArtifactStore persists both standing instructions and outbound prompt bytes.
                let mut store = InMemoryArtifactStore::new();
                let stored_digest = rec_careful.store_in(&mut store).ok()?;
                assert_eq!(Some(stored_digest), desc_careful.content_digest().ok());
                assert_eq!(
                    store.get(desc_careful.instruction_digest()?),
                    ArtifactLookup::Available(b"You are a careful reviewer.".to_vec())
                );
                let ArtifactLookup::Available(prompt_bytes) =
                    store.get(desc_careful.prompt_digest()?)
                else {
                    return None;
                };
                let prompt_json: serde_json::Value = serde_json::from_slice(&prompt_bytes).ok()?;
                assert_eq!(prompt_json["instructions"], "You are a careful reviewer.");
                assert!(prompt_json["input"].as_str()?.contains("pr-1"));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }
    }

    struct MatrixHttpHandle {
        clock: Arc<ManualClock>,
        polls: VecDeque<(u64, Result<Option<HttpResponse>, TransportError>)>,
        cancels: VecDeque<(u64, Result<(), TransportError>)>,
        stop_statuses: VecDeque<(u64, crate::transport::HttpStopStatus)>,
    }

    impl MatrixHttpHandle {
        fn new(clock: Arc<ManualClock>) -> Self {
            Self {
                clock,
                polls: VecDeque::new(),
                cancels: VecDeque::new(),
                stop_statuses: VecDeque::new(),
            }
        }
    }

    impl SpawnedHttpRequest for MatrixHttpHandle {
        fn try_poll(&mut self) -> Result<Option<HttpResponse>, TransportError> {
            let (adv, res) = self.polls.pop_front().unwrap_or((0, Ok(None)));
            if adv > 0 {
                let _ = self.clock.advance_millis(adv);
            }
            res
        }

        fn cancel(&mut self) -> Result<(), TransportError> {
            let (adv, res) = self.cancels.pop_front().unwrap_or((0, Ok(())));
            if adv > 0 {
                let _ = self.clock.advance_millis(adv);
            }
            res
        }

        fn poll_stop_status(&mut self) -> crate::transport::HttpStopStatus {
            let (adv, status) = self
                .stop_statuses
                .pop_front()
                .unwrap_or((0, crate::transport::HttpStopStatus::StillRunning));
            if adv > 0 {
                let _ = self.clock.advance_millis(adv);
            }
            status
        }
    }

    struct MatrixHttpSpawner {
        outcomes: VecDeque<Result<MatrixHttpHandle, crate::transport::TransportFailure>>,
    }

    impl HttpTransportSpawner for MatrixHttpSpawner {
        type Handle = MatrixHttpHandle;

        fn spawn_post_json(
            &mut self,
            _request: &HttpRequest,
        ) -> Result<Self::Handle, TransportError> {
            Err(TransportError::NoScriptedResponse)
        }

        fn spawn_post_json_with_stop_handle(
            &mut self,
            _request: &HttpRequest,
            _budget_ms: Option<u64>,
        ) -> Result<Self::Handle, crate::transport::TransportFailure> {
            self.outcomes.pop_front().unwrap_or_else(|| {
                Err(crate::transport::TransportFailure::Terminal(
                    TransportError::NoScriptedResponse,
                ))
            })
        }
    }

    struct MatrixScriptedStopHandle {
        polls: VecDeque<crate::transport::HttpStopStatus>,
    }

    impl SpawnedHttpRequest for MatrixScriptedStopHandle {
        fn try_poll(&mut self) -> Result<Option<HttpResponse>, TransportError> {
            Ok(None)
        }

        fn cancel(&mut self) -> Result<(), TransportError> {
            Ok(())
        }

        fn poll_stop_status(&mut self) -> crate::transport::HttpStopStatus {
            self.polls.pop_front().unwrap_or(crate::transport::HttpStopStatus::ConfirmedStopped)
        }
    }

    fn matrix_ok_http_response() -> Option<HttpResponse> {
        let body = try_body(completed_envelope(r#"{"outcome":1,"context_delta":[]}"#))?;
        Some(HttpResponse { status_code: HttpStatusCode::OK, body })
    }

    fn matrix_jid(id: u64) -> JobId {
        let res = JobId::try_from_u64(id);
        assert!(res.is_some(), "invalid test JobId({id})");
        res.unwrap_or(JobId::const_new::<1>())
    }

    fn matrix_job_with_deadline(
        id: u64,
        deadline: Option<symbiote_runtime::EpochMillis>,
        payload: &str,
    ) -> DispatchedJob<String> {
        let mut job = make_job(matrix_jid(id), CapabilityId::const_new::<1>(), vec![payload]);
        job.deadline_epoch_ms = deadline;
        job
    }

    fn make_matrix_concurrent_worker(
        cfg: OpenResponsesConfig,
        clock: Arc<ManualClock>,
    ) -> ConcurrentOpenResponsesWorkerPort<MatrixHttpSpawner, Arc<ManualClock>> {
        ConcurrentOpenResponsesWorkerPort::with_clock(
            cfg.with_timeout_secs(TimeoutSecs::const_new::<2>()),
            MatrixHttpSpawner { outcomes: VecDeque::new() },
            clock,
            Vec::new(),
        )
    }

    #[test]
    fn concurrent_worker_matrix_covers_dispatch_init_stops_and_retention() {
        use symbiote_runtime::{EpochMillis, WorkerRetentionState};

        use crate::transport::{BoxedSpawnedHttpRequest, HttpStopStatus, TransportFailure};

        let checked = sample_config(false).map(|cfg| {
            let clock = Arc::new(ManualClock::at_epoch(
                MonotonicInstant::ZERO,
                EpochMillis::from_millis(100_000),
            ));
            let mut worker = make_matrix_concurrent_worker(cfg, Arc::clone(&clock));
            assert_eq!(worker.current_epoch_millis(), Some(EpochMillis::from_millis(100_000)));
            assert_eq!(worker.retention_state(), WorkerRetentionState::Clean);

            let big = "x".repeat(140_000);
            assert_eq!(worker.dispatch(matrix_job_with_deadline(1, None, &big)), Ok(()));
            assert_eq!(
                worker.poll_report(),
                Some(WorkerReport::Failed {
                    job: matrix_jid(1),
                    reason: FailureKind::ValidationRejected,
                })
            );

            assert_eq!(
                worker.dispatch(matrix_job_with_deadline(
                    2,
                    Some(EpochMillis::from_millis(100_000)),
                    "p",
                )),
                Ok(())
            );
            assert_eq!(
                worker.poll_report(),
                Some(WorkerReport::Failed { job: matrix_jid(2), reason: FailureKind::TimedOut })
            );

            worker.spawner_mut().outcomes.push_back(Err(TransportFailure::Terminal(
                TransportError::IoFailed("no".to_owned()),
            )));
            assert_eq!(worker.dispatch(matrix_job_with_deadline(3, None, "p")), Ok(()));
            assert_eq!(
                worker.poll_report(),
                Some(WorkerReport::Failed {
                    job: matrix_jid(3),
                    reason: FailureKind::CapabilityError,
                })
            );

            let init_stop = MatrixScriptedStopHandle {
                polls: VecDeque::from([
                    HttpStopStatus::StillRunning,
                    HttpStopStatus::ConfirmedStopped,
                ]),
            };
            worker.spawner_mut().outcomes.push_back(Err(TransportFailure::with_unconfirmed_stop(
                TransportError::UnconfirmedTermination("init".to_owned()),
                BoxedSpawnedHttpRequest::new(Box::new(init_stop)),
            )));
            assert_eq!(worker.dispatch(matrix_job_with_deadline(4, None, "p")), Ok(()));
            assert!(matches!(
                worker.dispatch(matrix_job_with_deadline(4, None, "p")),
                Err(WorkerError::DispatchRejected(_))
            ));
            worker.send_cancel(matrix_jid(999), CancelSignal::FenceRetired);
            worker.send_cancel(matrix_jid(4), CancelSignal::FenceRetired);
            assert_eq!(worker.retention_state(), WorkerRetentionState::RetainingWork);
            assert_eq!(
                worker.poll_durable_report(),
                Some(WorkerReport::Started { job: matrix_jid(4) })
            );
            assert_eq!(worker.retention_state(), WorkerRetentionState::RetainingWork);
            assert_eq!(worker.poll_report(), Some(WorkerReport::Started { job: matrix_jid(4) }));
            assert_eq!(worker.retention_state(), WorkerRetentionState::RetainingWork);
            assert_eq!(worker.poll_report(), None);
            assert_eq!(
                worker.poll_report(),
                Some(WorkerReport::Failed {
                    job: matrix_jid(4),
                    reason: FailureKind::CapabilityError,
                })
            );

            let stop = MatrixScriptedStopHandle { polls: [HttpStopStatus::StillRunning].into() };
            worker.spawner_mut().outcomes.push_back(Err(TransportFailure::with_unconfirmed_stop(
                TransportError::NoScriptedResponse,
                BoxedSpawnedHttpRequest::new(Box::new(stop)),
            )));
            let job = matrix_jid(5);
            assert_eq!(worker.dispatch(matrix_job_with_deadline(5, None, "interrupt")), Ok(()));
            assert_eq!(worker.poll_report(), Some(WorkerReport::Started { job }));
            worker.send_cancel(job, CancelSignal::Interrupted);
            assert_eq!(worker.poll_report(), None);
            assert_eq!(
                worker.poll_report(),
                Some(WorkerReport::Failed { job, reason: FailureKind::CapabilityError })
            );
            assert_eq!(worker.poll_report(), None);
        });
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn concurrent_worker_matrix_covers_running_poll_errors_and_timeouts() {
        use symbiote_runtime::EpochMillis;

        use crate::transport::HttpStopStatus;

        let checked = sample_config(false).zip(matrix_ok_http_response()).map(|(cfg, resp)| {
            let clock = Arc::new(ManualClock::at_epoch(
                MonotonicInstant::ZERO,
                EpochMillis::from_millis(100_000),
            ));
            let mut worker = make_matrix_concurrent_worker(cfg, Arc::clone(&clock));

            let mut h5 = MatrixHttpHandle::new(Arc::clone(&clock));
            h5.polls.push_back((0, Ok(None)));
            h5.polls.push_back((0, Ok(Some(resp.clone()))));
            worker.spawner_mut().outcomes.push_back(Ok(h5));
            let d5 = EpochMillis::from_millis(clock.now_epoch_millis().as_millis() + 2_000);
            assert_eq!(worker.dispatch(matrix_job_with_deadline(5, Some(d5), "ok")), Ok(()));
            assert_eq!(worker.poll_report(), Some(WorkerReport::Started { job: matrix_jid(5) }));
            assert_eq!(worker.poll_report(), None);
            assert!(matches!(worker.poll_report(), Some(WorkerReport::Succeeded { .. })));

            let mut h6 = MatrixHttpHandle::new(Arc::clone(&clock));
            h6.polls.push_back((3_000, Ok(Some(resp.clone()))));
            worker.spawner_mut().outcomes.push_back(Ok(h6));
            assert_eq!(worker.dispatch(matrix_job_with_deadline(6, None, "late")), Ok(()));
            assert_eq!(worker.poll_report(), Some(WorkerReport::Started { job: matrix_jid(6) }));
            assert_eq!(
                worker.poll_report(),
                Some(WorkerReport::Failed { job: matrix_jid(6), reason: FailureKind::TimedOut })
            );

            let h7 = MatrixHttpHandle::new(Arc::clone(&clock));
            worker.spawner_mut().outcomes.push_back(Ok(h7));
            assert_eq!(worker.dispatch(matrix_job_with_deadline(7, None, "exp-ok")), Ok(()));
            assert_eq!(worker.poll_report(), Some(WorkerReport::Started { job: matrix_jid(7) }));
            let _ = clock.advance_millis(3_000);
            assert_eq!(
                worker.poll_report(),
                Some(WorkerReport::Failed { job: matrix_jid(7), reason: FailureKind::TimedOut })
            );

            let mut h8 = MatrixHttpHandle::new(Arc::clone(&clock));
            h8.cancels.push_back((0, Err(TransportError::IoFailed("busy".to_owned()))));
            h8.cancels.push_back((0, Err(TransportError::IoFailed("busy".to_owned()))));
            h8.stop_statuses.push_back((0, HttpStopStatus::ConfirmedStopped));
            worker.spawner_mut().outcomes.push_back(Ok(h8));
            assert_eq!(worker.dispatch(matrix_job_with_deadline(8, None, "exp-stop")), Ok(()));
            assert_eq!(worker.poll_report(), Some(WorkerReport::Started { job: matrix_jid(8) }));
            let _ = clock.advance_millis(3_000);
            assert_eq!(worker.poll_report(), None);
            with_cancel_event(|ev| worker.send_cancel(matrix_jid(8), CancelSignal::Requested(ev)));
            assert_eq!(
                worker.poll_report(),
                Some(WorkerReport::Failed { job: matrix_jid(8), reason: FailureKind::TimedOut })
            );

            let mut h9 = MatrixHttpHandle::new(Arc::clone(&clock));
            h9.polls.push_back((0, Err(TransportError::IoFailed("net".to_owned()))));
            h9.cancels.push_back((0, Ok(())));
            worker.spawner_mut().outcomes.push_back(Ok(h9));
            assert_eq!(worker.dispatch(matrix_job_with_deadline(9, None, "err-ok")), Ok(()));
            assert_eq!(worker.poll_report(), Some(WorkerReport::Started { job: matrix_jid(9) }));
            assert_eq!(
                worker.poll_report(),
                Some(WorkerReport::Failed {
                    job: matrix_jid(9),
                    reason: FailureKind::CapabilityError,
                })
            );

            let mut h10 = MatrixHttpHandle::new(Arc::clone(&clock));
            h10.polls.push_back((0, Err(TransportError::IoFailed("net2".to_owned()))));
            h10.cancels.push_back((0, Err(TransportError::IoFailed("busy".to_owned()))));
            h10.cancels.push_back((0, Ok(())));
            worker.spawner_mut().outcomes.push_back(Ok(h10));
            assert_eq!(worker.dispatch(matrix_job_with_deadline(10, None, "poll-fail")), Ok(()));
            assert_eq!(worker.poll_report(), Some(WorkerReport::Started { job: matrix_jid(10) }));
            assert_eq!(worker.poll_report(), None);
            assert_eq!(
                worker.poll_report(),
                Some(WorkerReport::Failed {
                    job: matrix_jid(10),
                    reason: FailureKind::CapabilityError,
                })
            );

            let mut h11 = MatrixHttpHandle::new(Arc::clone(&clock));
            h11.polls.push_back((0, Err(TransportError::TimedOut("t".to_owned()))));
            h11.cancels.push_back((0, Err(TransportError::IoFailed("busy".to_owned()))));
            h11.cancels.push_back((0, Err(TransportError::IoFailed("busy".to_owned()))));
            h11.stop_statuses.push_back((0, HttpStopStatus::ConfirmedWithResponse(resp)));
            worker.spawner_mut().outcomes.push_back(Ok(h11));
            assert_eq!(worker.dispatch(matrix_job_with_deadline(11, None, "to-resp")), Ok(()));
            assert_eq!(worker.poll_report(), Some(WorkerReport::Started { job: matrix_jid(11) }));
            assert_eq!(worker.poll_report(), None);
            assert_eq!(
                worker.poll_report(),
                Some(WorkerReport::Failed { job: matrix_jid(11), reason: FailureKind::TimedOut })
            );
        });
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn concurrent_worker_matrix_covers_cancel_retries() {
        use symbiote_runtime::EpochMillis;

        let checked = sample_config(false).map(|cfg| {
            let clock = Arc::new(ManualClock::at_epoch(
                MonotonicInstant::ZERO,
                EpochMillis::from_millis(100_000),
            ));
            let mut worker = make_matrix_concurrent_worker(cfg, Arc::clone(&clock));

            with_cancel_event(|cancel_event| {
                let h12 = MatrixHttpHandle::new(Arc::clone(&clock));
                worker.spawner_mut().outcomes.push_back(Ok(h12));
                assert_eq!(worker.dispatch(matrix_job_with_deadline(12, None, "c-ok")), Ok(()));
                assert_eq!(
                    worker.poll_report(),
                    Some(WorkerReport::Started { job: matrix_jid(12) })
                );
                worker.send_cancel(matrix_jid(12), CancelSignal::Requested(cancel_event));
                assert_eq!(
                    worker.poll_report(),
                    Some(WorkerReport::CancelAcknowledged { job: matrix_jid(12), cancel_event })
                );
                assert_eq!(
                    worker.poll_report(),
                    Some(WorkerReport::Failed {
                        job: matrix_jid(12),
                        reason: FailureKind::Cancelled,
                    })
                );

                let h13 = MatrixHttpHandle::new(Arc::clone(&clock));
                worker.spawner_mut().outcomes.push_back(Ok(h13));
                assert_eq!(worker.dispatch(matrix_job_with_deadline(13, None, "c-exp")), Ok(()));
                assert_eq!(
                    worker.poll_report(),
                    Some(WorkerReport::Started { job: matrix_jid(13) })
                );
                let _ = clock.advance_millis(3_000);
                worker.send_cancel(matrix_jid(13), CancelSignal::Requested(cancel_event));
                assert_eq!(
                    worker.poll_report(),
                    Some(WorkerReport::Failed {
                        job: matrix_jid(13),
                        reason: FailureKind::TimedOut,
                    })
                );

                let mut h14 = MatrixHttpHandle::new(Arc::clone(&clock));
                h14.cancels.push_back((0, Err(TransportError::IoFailed("busy".to_owned()))));
                h14.cancels.push_back((0, Ok(())));
                worker.spawner_mut().outcomes.push_back(Ok(h14));
                assert_eq!(worker.dispatch(matrix_job_with_deadline(14, None, "c-retry")), Ok(()));
                assert_eq!(
                    worker.poll_report(),
                    Some(WorkerReport::Started { job: matrix_jid(14) })
                );
                worker.send_cancel(matrix_jid(14), CancelSignal::Requested(cancel_event));
                worker.send_cancel(matrix_jid(14), CancelSignal::Requested(cancel_event));
                assert_eq!(
                    worker.poll_report(),
                    Some(WorkerReport::CancelAcknowledged { job: matrix_jid(14), cancel_event })
                );
                assert_eq!(
                    worker.poll_report(),
                    Some(WorkerReport::Failed {
                        job: matrix_jid(14),
                        reason: FailureKind::Cancelled,
                    })
                );
            });
        });
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn concurrent_worker_matrix_covers_unconfirmed_stop_paths() {
        use symbiote_runtime::EpochMillis;

        use crate::transport::HttpStopStatus;

        let checked = sample_config(false).zip(matrix_ok_http_response()).map(|(cfg, resp)| {
            let clock = Arc::new(ManualClock::at_epoch(
                MonotonicInstant::ZERO,
                EpochMillis::from_millis(100_000),
            ));
            let mut worker = make_matrix_concurrent_worker(cfg, Arc::clone(&clock));

            with_cancel_event(|cancel_event| {
                let mut h15 = MatrixHttpHandle::new(Arc::clone(&clock));
                for _ in 0..=MAX_STOPPING_CANCEL_ATTEMPTS {
                    h15.cancels.push_back((0, Err(TransportError::IoFailed("busy".to_owned()))));
                }
                h15.stop_statuses.push_back((0, HttpStopStatus::StillRunning));
                h15.stop_statuses.push_back((0, HttpStopStatus::ConfirmedStopped));
                worker.spawner_mut().outcomes.push_back(Ok(h15));
                assert_eq!(
                    worker.dispatch(matrix_job_with_deadline(15, None, "c-exhaust")),
                    Ok(())
                );
                assert_eq!(
                    worker.poll_report(),
                    Some(WorkerReport::Started { job: matrix_jid(15) })
                );
                for _ in 0..=MAX_STOPPING_CANCEL_ATTEMPTS {
                    worker.send_cancel(matrix_jid(15), CancelSignal::Requested(cancel_event));
                }
                worker.send_cancel(matrix_jid(15), CancelSignal::Requested(cancel_event));
                assert_eq!(worker.poll_report(), None);
                assert_eq!(
                    worker.poll_report(),
                    Some(WorkerReport::CancelAcknowledged { job: matrix_jid(15), cancel_event })
                );
                assert_eq!(
                    worker.poll_report(),
                    Some(WorkerReport::Failed {
                        job: matrix_jid(15),
                        reason: FailureKind::Cancelled,
                    })
                );

                let mut h16 = MatrixHttpHandle::new(Arc::clone(&clock));
                for _ in 0..=MAX_STOPPING_CANCEL_ATTEMPTS {
                    h16.cancels.push_back((0, Err(TransportError::IoFailed("busy".to_owned()))));
                }
                for _ in 0..MAX_STOPPING_CANCEL_ATTEMPTS {
                    h16.stop_statuses.push_back((0, HttpStopStatus::StillRunning));
                }
                h16.stop_statuses
                    .push_back((0, HttpStopStatus::ConfirmedWithResponse(resp.clone())));
                worker.spawner_mut().outcomes.push_back(Ok(h16));
                assert_eq!(
                    worker.dispatch(matrix_job_with_deadline(16, None, "u-resp-ok")),
                    Ok(())
                );
                assert_eq!(
                    worker.poll_report(),
                    Some(WorkerReport::Started { job: matrix_jid(16) })
                );
                worker.send_cancel(matrix_jid(16), CancelSignal::Requested(cancel_event));
                for _ in 0..MAX_STOPPING_CANCEL_ATTEMPTS {
                    assert_eq!(worker.poll_report(), None);
                }
                assert!(matches!(worker.poll_report(), Some(WorkerReport::Succeeded { .. })));

                let mut h17 = MatrixHttpHandle::new(Arc::clone(&clock));
                h17.cancels.push_back((0, Err(TransportError::IoFailed("busy".to_owned()))));
                h17.cancels.push_back((0, Err(TransportError::IoFailed("busy".to_owned()))));
                h17.stop_statuses
                    .push_back((3_000, HttpStopStatus::ConfirmedWithResponse(resp.clone())));
                worker.spawner_mut().outcomes.push_back(Ok(h17));
                assert_eq!(
                    worker.dispatch(matrix_job_with_deadline(17, None, "u-resp-exp")),
                    Ok(())
                );
                assert_eq!(
                    worker.poll_report(),
                    Some(WorkerReport::Started { job: matrix_jid(17) })
                );
                worker.send_cancel(matrix_jid(17), CancelSignal::Requested(cancel_event));
                assert_eq!(
                    worker.poll_report(),
                    Some(WorkerReport::Failed {
                        job: matrix_jid(17),
                        reason: FailureKind::TimedOut,
                    })
                );
            });
        });
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn concurrent_worker_cancel_confirmed_with_response_succeeds() {
        use symbiote_runtime::EpochMillis;

        use crate::transport::HttpStopStatus;

        let checked = sample_config(false).zip(matrix_ok_http_response()).map(|(cfg, resp)| {
            let clock = Arc::new(ManualClock::at_epoch(
                MonotonicInstant::ZERO,
                EpochMillis::from_millis(100_000),
            ));
            let mut worker = make_matrix_concurrent_worker(cfg, Arc::clone(&clock));

            with_cancel_event(|cancel_event| {
                let mut h18 = MatrixHttpHandle::new(Arc::clone(&clock));
                h18.cancels.push_back((0, Ok(())));
                h18.stop_statuses.push_back((0, HttpStopStatus::ConfirmedWithResponse(resp)));
                worker.spawner_mut().outcomes.push_back(Ok(h18));
                assert_eq!(
                    worker.dispatch(matrix_job_with_deadline(18, None, "cancel-resp")),
                    Ok(())
                );
                assert_eq!(
                    worker.poll_report(),
                    Some(WorkerReport::Started { job: matrix_jid(18) })
                );
                worker.send_cancel(matrix_jid(18), CancelSignal::Requested(cancel_event));
                assert!(matches!(worker.poll_report(), Some(WorkerReport::Succeeded { .. })));
            });
        });
        assert_eq!(checked, Some(()));
    }
}

mod open_responses_streaming_and_accounting {
    use super::*;
    use crate::accounting::{CostMicros, MicrosPerMillionTokens, TokenCount, TokenPricing};
    use crate::config::PromptCacheKey;
    use crate::gateway::PROVIDER_RESPONSE_SCHEMA_NAME;

    fn jid(raw: u64) -> Option<JobId> {
        JobId::try_from_u64(core::num::NonZeroU64::new(raw)?.into())
    }

    #[test]
    fn streams_sse_tracks_usage_cost_and_accepts_structured_tool_call_responses() {
        let pricing = TokenPricing::new(
            MicrosPerMillionTokens::const_new::<2_000_000>(),
            MicrosPerMillionTokens::const_new::<500_000>(),
            MicrosPerMillionTokens::const_new::<8_000_000>(),
        );
        let checked = EndpointUrl::from_str("https://api.example.com/v1")
            .ok()
            .zip(ModelName::from_str("gpt-5.4").ok())
            .zip(PromptCacheKey::try_new("plan-cache-1".to_owned()).ok())
            .and_then(|((url, model), cache_key)| {
                let cfg = OpenResponsesConfig::new(url, model)
                    .with_prompt_cache_key(cache_key)
                    .with_streaming(true)
                    .with_pricing(pricing);
                let mut transport = FakeHttpTransport::new();
                let sse_ok = concat!(
                    "data: {\"type\":\"response.output_text.delta\",\"delta\":\"{\\\"outcome\\\":1,\"}\n\n",
                    "data: {\"type\":\"response.output_text.delta\",\"delta\":\"\\\"context_delta\\\":[\\\"sse_ok\\\"]}\"}\n\n",
                    "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"r1\",\"status\":\"completed\",\"output\":[],\"usage\":{\"input_tokens\":1000,\"input_tokens_details\":{\"cached_tokens\":800},\"output_tokens\":200,\"output_tokens_details\":{\"reasoning_tokens\":50}}}}\n\n",
                );
                push_ok_body(&mut transport, sse_ok);
                let sse_tool = format!(
                    "data: {{\"type\":\"response.completed\",\"response\":{{\"id\":\"r2\",\"status\":\"completed\",\"output\":[{{\"type\":\"function_call\",\"call_id\":\"c1\",\"name\":\"{PROVIDER_RESPONSE_SCHEMA_NAME}\",\"arguments\":\"{{\\\"outcome\\\":2,\\\"context_delta\\\":[\\\"via_tool\\\"]}}\"}}],\"usage\":{{\"input_tokens\":500,\"output_tokens\":100}}}}}}\n\n"
                );
                push_ok_body(&mut transport, sse_tool);
                let sse_unknown_tool = "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"r3\",\"status\":\"completed\",\"output\":[{\"type\":\"function_call\",\"call_id\":\"c2\",\"name\":\"other_tool\",\"arguments\":\"{}\"}]}}\n\n";
                push_ok_body(&mut transport, sse_unknown_tool);
                push_ok_body(
                    &mut transport,
                    "data: {\"type\":\"response.output_text.delta\",\"delta\":\"x\"}\n\n",
                );

                let mut worker = OpenResponsesWorkerPort::new(cfg, transport, Vec::new());
                assert_eq!(worker.last_usage(), None);
                assert_eq!(worker.last_cost(), None);
                assert_eq!(worker.total_cost(), CostMicros::ZERO);
                assert_eq!(worker.last_tool_calls().len(), 0);

                let cap = CapabilityId::const_new::<1>();
                for id in 1u64..=4 {
                    assert_eq!(worker.dispatch(make_job(jid(id)?, cap, vec!["s"])), Ok(()));
                }
                for id in 1u64..=4 {
                    assert_eq!(worker.poll_report(), Some(WorkerReport::Started { job: jid(id)? }));
                }

                assert!(matches!(worker.poll_report(), Some(WorkerReport::Succeeded { .. })));
                assert_eq!(
                    worker.last_usage().map(crate::accounting::TokenUsage::cached_input_tokens),
                    Some(TokenCount::const_new::<800>())
                );
                assert!(worker.last_cost().is_some_and(|c| c.as_u64() > 0));
                let cost_after_1 = worker.total_cost();

                assert!(matches!(worker.poll_report(), Some(WorkerReport::Succeeded { .. })));
                assert_eq!(worker.last_tool_calls().len(), 1);
                assert_eq!(worker.total_usage().input_tokens().as_u64(), 1_500);
                assert!(worker.total_cost() > cost_after_1);

                assert!(matches!(
                    worker.poll_report(),
                    Some(WorkerReport::Failed { reason: FailureKind::ValidationRejected, .. })
                ));
                assert!(matches!(
                    worker.poll_report(),
                    Some(WorkerReport::Failed { reason: FailureKind::CapabilityError, .. })
                ));
                Some(())
            });
        assert_eq!(checked, Some(()));
    }
}

mod gemini_worker_port {
    use super::*;
    use crate::accounting::{CostMicros, MicrosPerMillionTokens, TokenCount, TokenPricing};
    use crate::config::{GeminiApiKey, GeminiCachedContentName, GeminiConfig, SystemInstructions};
    use crate::worker::GeminiWorkerPort;
    use symbiote_kernel::SessionId;
    use symbiote_runtime::{
        JobDeadlineTarget, ProducerProvenance, SessionBinding, SessionOriginDigest,
        WorkerRetentionState,
    };

    fn jid(raw: u64) -> Option<JobId> {
        JobId::try_from_u64(core::num::NonZeroU64::new(raw)?.into())
    }

    fn failure_of(port: &mut impl WorkerPort<String>) -> Option<FailureKind> {
        let job = JobId::const_new::<1>();
        port.dispatch(make_job(job, CapabilityId::const_new::<1>(), vec![])).ok()?;
        assert_eq!(port.poll_report(), Some(WorkerReport::Started { job }));
        match port.poll_report()? {
            WorkerReport::Failed { reason, .. } => Some(reason),
            _ => None,
        }
    }

    fn body_answer(raw: &str) -> FakeHttpTransport {
        let mut transport = FakeHttpTransport::new();
        push_ok_body(&mut transport, raw);
        transport
    }

    fn gemini_test_config() -> Option<GeminiConfig> {
        EndpointUrl::from_str("https://generativelanguage.googleapis.com/v1beta")
            .ok()
            .zip(ModelName::from_str("gemini-2.5-pro").ok())
            .zip(GeminiApiKey::from_str("test-key").ok())
            .and_then(|((url, model), key)| GeminiConfig::new(url, model).with_api_key(key).ok())
    }

    #[test]
    fn gemini_stream_without_events_is_a_provider_failure() {
        for raw in ["", ": keep-alive\n\n", "data: [DONE]\n\n"] {
            let reason = gemini_test_config().and_then(|config| {
                let config = config.with_streaming(true);
                failure_of(&mut GeminiWorkerPort::new(config, body_answer(raw), Vec::new()))
            });
            assert_eq!(
                reason,
                Some(FailureKind::CapabilityError),
                "a Gemini stream without events (`{raw:?}`) is a provider failure"
            );
        }
    }

    #[test]
    fn gemini_non_streaming_empty_http_200_body_remains_validation_rejected() {
        let reason = gemini_test_config().and_then(|config| {
            failure_of(&mut GeminiWorkerPort::new(config, body_answer(""), Vec::new()))
        });
        assert_eq!(reason, Some(FailureKind::ValidationRejected));
    }

    #[test]
    fn executes_json_tracks_accounting_and_session_lifecycle() {
        let pricing = TokenPricing::new(
            MicrosPerMillionTokens::const_new::<1_250_000>(),
            MicrosPerMillionTokens::const_new::<312_500>(),
            MicrosPerMillionTokens::const_new::<10_000_000>(),
        );
        let checked = EndpointUrl::from_str("https://generativelanguage.googleapis.com/v1beta")
            .ok()
            .zip(ModelName::from_str("gemini-2.5-pro").ok())
            .zip(GeminiApiKey::from_str("AIza-worker-secret").ok())
            .zip(SystemInstructions::from_str("Be deterministic.").ok())
            .zip(GeminiCachedContentName::try_new("cachedContents/ctx-9".to_owned()).ok())
            .and_then(|((((url, model), key), instr), cached)| {
                let cfg = GeminiConfig::new(url, model)
                    .with_api_key(key)
                    .ok()?
                    .with_instructions(instr)
                    .with_cached_content(cached)
                    .with_pricing(pricing);
                let mut transport = FakeHttpTransport::new();
                let ok_json = json!({
                    "candidates": [{
                        "content": {
                            "role": "model",
                            "parts": [{"text": r#"{"outcome":1,"context_delta":["gemini_ok"]}"#}]
                        },
                        "finishReason": "STOP"
                    }],
                    "usageMetadata": {
                        "promptTokenCount": 1_000,
                        "cachedContentTokenCount": 600,
                        "candidatesTokenCount": 100,
                        "thoughtsTokenCount": 20
                    }
                })
                .to_string();
                push_ok_body(&mut transport, ok_json);

                let clock = ManualClock::new();
                let mut worker = GeminiWorkerPort::with_clock(cfg, transport, clock, Vec::new());
                let binding = SessionBinding::new(
                    SessionId::const_new::<1>(),
                    SessionOriginDigest::from_bytes(b"gem-1"),
                );
                let target = JobDeadlineTarget {
                    scope: ROOT_SCOPE_ID,
                    transition: TransitionId::const_new::<1>(),
                    capability: CapabilityId::const_new::<1>(),
                };
                assert_eq!(worker.session_binding(), None);
                assert_eq!(worker.retention_state(), WorkerRetentionState::Clean);
                assert_eq!(worker.bind_session(binding), Ok(()));
                assert_eq!(worker.session_binding(), Some(binding));
                assert!(worker.next_job_deadline(target).is_some());
                assert!(worker.current_epoch_millis().is_some());

                let cap = CapabilityId::const_new::<1>();
                let j1 = make_job(jid(1)?, cap, vec!["g1"]);
                assert!(matches!(worker.producer_provenance(&j1), ProducerProvenance::Recorded(_)));
                assert_eq!(worker.dispatch(j1.clone()), Ok(()));
                assert_eq!(worker.job_ownership(j1.job_id), WorkerJobOwnership::Owned);
                let durable = worker.poll_durable_report();
                assert_eq!(durable, Some(WorkerReport::Started { job: j1.job_id }));
                assert_eq!(worker.unacknowledged_report(), durable);
                worker.acknowledge_report(j1.job_id);
                assert_eq!(worker.unacknowledged_report(), None);

                assert!(matches!(worker.poll_report(), Some(WorkerReport::Succeeded { .. })));
                assert_eq!(
                    worker.last_usage().map(crate::accounting::TokenUsage::cached_input_tokens),
                    Some(TokenCount::const_new::<600>())
                );
                assert!(worker.total_cost() > CostMicros::ZERO);
                assert_eq!(
                    worker.transport().recorded()[0].url.as_str(),
                    "https://generativelanguage.googleapis.com/v1beta/models/gemini-2.5-pro:generateContent"
                );
                Some(())
            });
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn maps_http_gateway_failures_and_handles_cancellation() {
        let checked = EndpointUrl::from_str("https://generativelanguage.googleapis.com/v1beta")
            .ok()
            .zip(ModelName::from_str("gemini-2.5-pro").ok())
            .zip(GeminiApiKey::from_str("AIza-worker-secret").ok())
            .and_then(|((url, model), key)| {
                let cfg = GeminiConfig::new(url, model).with_api_key(key).ok()?;
                let mut transport = FakeHttpTransport::new();
                transport.push_response(HttpResponse {
                    status_code: HttpStatusCode::REQUEST_TIMEOUT,
                    body: try_body("")?,
                });
                transport.push_response(HttpResponse {
                    status_code: HttpStatusCode::const_new::<500>(),
                    body: try_body("err")?,
                });
                push_ok_body(&mut transport, "{not json");
                push_ok_body(&mut transport, r#"{"candidates":[{"finishReason":"SAFETY"}]}"#);
                push_ok_body(&mut transport, r#"{"candidates":[{"finishReason":"MAX_TOKENS"}]}"#);

                let clock = ManualClock::new();
                let mut worker = GeminiWorkerPort::with_clock(cfg, transport, clock, Vec::new());
                let cap = CapabilityId::const_new::<1>();
                let expected = [
                    FailureKind::TimedOut,
                    FailureKind::CapabilityError,
                    FailureKind::ValidationRejected,
                    FailureKind::ValidationRejected,
                    FailureKind::CapabilityError,
                ];
                for (idx, exp) in expected.into_iter().enumerate() {
                    let j = make_job(jid((idx as u64) + 2)?, cap, vec!["err"]);
                    assert_eq!(worker.dispatch(j.clone()), Ok(()));
                    assert_eq!(worker.poll_report(), Some(WorkerReport::Started { job: j.job_id }));
                    assert_eq!(
                        worker.poll_report(),
                        Some(WorkerReport::Failed { job: j.job_id, reason: exp })
                    );
                }

                let cancel_event = EventId::try_new(1, 99).ok()?;
                let j_cancel = make_job(jid(99)?, cap, vec!["cancel"]);
                assert_eq!(worker.dispatch(j_cancel.clone()), Ok(()));
                worker.send_cancel(j_cancel.job_id, CancelSignal::Requested(cancel_event));
                assert_eq!(
                    worker.poll_report(),
                    Some(WorkerReport::Started { job: j_cancel.job_id })
                );
                assert_eq!(
                    worker.poll_report(),
                    Some(WorkerReport::CancelAcknowledged { job: j_cancel.job_id, cancel_event })
                );
                assert_eq!(
                    worker.poll_report(),
                    Some(WorkerReport::Failed {
                        job: j_cancel.job_id,
                        reason: FailureKind::Cancelled,
                    })
                );
                Some(())
            });
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn streams_sse_and_fails_closed_on_url_or_prompt_overflow() {
        let checked = EndpointUrl::from_str("https://generativelanguage.googleapis.com/v1beta")
            .ok()
            .zip(ModelName::from_str("gemini-2.5-pro").ok())
            .zip(GeminiApiKey::from_str("AIza-sse-secret").ok())
            .and_then(|((url, model), key)| {
                let cap = CapabilityId::const_new::<1>();
                let sse_cfg =
                    GeminiConfig::new(url, model.clone()).with_api_key(key).ok()?.with_streaming(true);
                let mut sse_transport = FakeHttpTransport::new();
                push_ok_body(
                    &mut sse_transport,
                    "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"{\\\"outcome\\\":1,\\\"context_delta\\\":[]}\"}]},\"finishReason\":\"STOP\"}]}\n\n",
                );
                push_ok_body(&mut sse_transport, "data: {bad\n\n");
                let mut sse_worker = GeminiWorkerPort::new(sse_cfg, sse_transport, Vec::new());
                let js1 = make_job(jid(10)?, cap, vec!["s1"]);
                let js2 = make_job(jid(11)?, cap, vec!["s2"]);
                assert_eq!(sse_worker.dispatch(js1.clone()), Ok(()));
                assert_eq!(sse_worker.dispatch(js2.clone()), Ok(()));
                assert_eq!(sse_worker.poll_report(), Some(WorkerReport::Started { job: js1.job_id }));
                assert_eq!(sse_worker.poll_report(), Some(WorkerReport::Started { job: js2.job_id }));
                assert!(matches!(sse_worker.poll_report(), Some(WorkerReport::Succeeded { .. })));
                assert_eq!(
                    sse_worker.poll_report(),
                    Some(WorkerReport::Failed {
                        job: js2.job_id,
                        reason: FailureKind::ValidationRejected,
                    })
                );
                assert!(
                    sse_worker.transport().recorded()[0]
                        .url
                        .as_str()
                        .ends_with(":streamGenerateContent?alt=sse")
                );

                let near_limit =
                    EndpointUrl::try_new(format!("https://api.example.com/{}", "a".repeat(2_020)))
                        .ok()?;
                let mut bad_url_worker = GeminiWorkerPort::new(
                    GeminiConfig::new(near_limit, model),
                    FakeHttpTransport::new(),
                    Vec::new(),
                );
                let j_url = make_job(jid(12)?, cap, vec!["u"]);
                assert_eq!(bad_url_worker.dispatch(j_url.clone()), Ok(()));
                assert_eq!(
                    bad_url_worker.poll_report(),
                    Some(WorkerReport::Started { job: j_url.job_id })
                );
                assert_eq!(
                    bad_url_worker.poll_report(),
                    Some(WorkerReport::Failed {
                        job: j_url.job_id,
                        reason: FailureKind::CapabilityError,
                    })
                );

                let huge_ctx = Context::try_new(vec!["x".repeat(140_000)]).ok()?;
                let huge_job = DispatchedJob {
                    job_id: j_url.job_id,
                    scope: ROOT_SCOPE_ID,
                    transition: TransitionId::const_new::<1>(),
                    input: EffectiveInput::new(cap, huge_ctx),
                    deadline_epoch_ms: None,
                };
                assert_eq!(bad_url_worker.dispatch(huge_job.clone()), Ok(()));
                assert_eq!(
                    bad_url_worker.poll_report(),
                    Some(WorkerReport::Started { job: huge_job.job_id })
                );
                assert_eq!(
                    bad_url_worker.poll_report(),
                    Some(WorkerReport::Failed {
                        job: huge_job.job_id,
                        reason: FailureKind::ValidationRejected,
                    })
                );
                Some(())
            });
        assert_eq!(checked, Some(()));
    }
}

mod concurrent_gemini_worker_port {
    use super::*;
    use crate::accounting::{MicrosPerMillionTokens, TokenPricing};
    use crate::config::{GeminiApiKey, GeminiConfig};
    use crate::worker::ConcurrentGeminiWorkerPort;
    use symbiote_kernel::SessionId;
    use symbiote_runtime::{
        JobDeadlineTarget, ProducerProvenance, SessionBinding, SessionOriginDigest,
        WorkerRetentionState,
    };

    fn jid(raw: u64) -> Option<JobId> {
        JobId::try_from_u64(core::num::NonZeroU64::new(raw)?.into())
    }

    #[test]
    fn satisfies_full_worker_port_contract_and_records_usage_and_cost() {
        let pricing = TokenPricing::new(
            MicrosPerMillionTokens::const_new::<1_000_000>(),
            MicrosPerMillionTokens::const_new::<250_000>(),
            MicrosPerMillionTokens::const_new::<4_000_000>(),
        );
        let checked = EndpointUrl::from_str("https://generativelanguage.googleapis.com/v1beta")
            .ok()
            .zip(ModelName::from_str("gemini-2.5-flash").ok())
            .zip(GeminiApiKey::from_str("AIza-concurrent-secret").ok())
            .and_then(|((url, model), key)| {
                let cfg =
                    GeminiConfig::new(url, model).with_api_key(key).ok()?.with_pricing(pricing);
                let mut transport = FakeHttpTransport::new();
                let body = json!({
                    "candidates": [{
                        "content": {
                            "role": "model",
                            "parts": [{"text": r#"{"outcome":1,"context_delta":["conc_gem"]}"#}]
                        },
                        "finishReason": "STOP"
                    }],
                    "usageMetadata": {
                        "promptTokenCount": 500,
                        "cachedContentTokenCount": 200,
                        "candidatesTokenCount": 50
                    }
                })
                .to_string();
                push_ok_body(&mut transport, body);

                let mut worker =
                    ConcurrentGeminiWorkerPort::from_transport(cfg, transport, Vec::new());
                let binding = SessionBinding::new(
                    SessionId::const_new::<2>(),
                    SessionOriginDigest::from_bytes(b"gem-2"),
                );
                let target = JobDeadlineTarget {
                    scope: ROOT_SCOPE_ID,
                    transition: TransitionId::const_new::<1>(),
                    capability: CapabilityId::const_new::<1>(),
                };
                assert_eq!(worker.session_binding(), None);
                assert_eq!(worker.retention_state(), WorkerRetentionState::Clean);
                assert_eq!(worker.bind_session(binding), Ok(()));
                assert_eq!(worker.session_binding(), Some(binding));
                assert!(worker.next_job_deadline(target).is_some());
                assert!(worker.current_epoch_millis().is_some());

                let cap = CapabilityId::const_new::<1>();
                let j1 = make_job(jid(1)?, cap, vec!["cg1"]);
                assert!(matches!(worker.producer_provenance(&j1), ProducerProvenance::Recorded(_)));
                assert_eq!(worker.dispatch(j1.clone()), Ok(()));
                assert_eq!(worker.job_ownership(j1.job_id), WorkerJobOwnership::Owned);

                let started = worker.poll_durable_report();
                assert_eq!(started, Some(WorkerReport::Started { job: j1.job_id }));
                assert_eq!(worker.unacknowledged_report(), started);
                worker.acknowledge_report(j1.job_id);
                assert_eq!(worker.unacknowledged_report(), None);

                let mut terminal = None;
                for _ in 0..200 {
                    if let Some(report) = worker.poll_report() {
                        terminal = Some(report);
                        break;
                    }
                    thread::sleep(Duration::from_millis(5));
                }
                assert!(matches!(terminal, Some(WorkerReport::Succeeded { .. })));
                assert!(worker.last_usage().is_some());
                assert_eq!(worker.total_usage().input_tokens().as_u64(), 500);
                assert!(worker.last_cost().is_some());
                assert!(worker.total_cost().as_u64() > 0);
                assert_eq!(worker.last_tool_calls().len(), 0);

                worker.send_cancel(j1.job_id, CancelSignal::FenceRetired);
                Some(())
            });
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn ordered_llm_workers_stream_monotonic_sequenced_reports_and_honor_fence_retired() {
        use super::concurrent_open_responses_worker_port::{
            ScriptedHttpHandle, ScriptedHttpSpawner,
        };
        use symbiote_runtime::{JobReportCursor, JobReportSeq};

        let checked = sample_config(false)
            .zip(try_body(completed_envelope(r#"{"outcome":1,"context_delta":["llm-ok"]}"#)))
            .map(|(cfg, ok_body)| {
                let mut transport = FakeHttpTransport::new();
                transport.push_json_ok(ok_body.clone());
                let mut ordered_sync =
                    OpenResponsesWorkerPort::new(cfg.clone(), transport, Vec::new()).into_ordered();
                let j1 = JobId::const_new::<1>();
                let j2 = JobId::const_new::<2>();
                assert_eq!(
                    ordered_sync.dispatch(make_job(j1, CapabilityId::const_new::<1>(), vec![])),
                    Ok(())
                );
                assert_eq!(
                    ordered_sync.poll_durable_report(),
                    Some(WorkerReport::Started { job: j1 })
                );
                assert_eq!(
                    ordered_sync.unacknowledged_report_seq(),
                    Some(JobReportSeq::const_new::<1>())
                );
                ordered_sync.acknowledge_report(j1);
                assert!(matches!(
                    ordered_sync.poll_durable_report(),
                    Some(WorkerReport::Succeeded { job, .. }) if job == j1
                ));
                assert_eq!(
                    ordered_sync.unacknowledged_report_seq(),
                    Some(JobReportSeq::const_new::<2>())
                );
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

                // ConcurrentOpenResponsesWorkerPort::into_ordered() streams monotonic seqs + cursor restore.
                let mut spawner = ScriptedHttpSpawner::default();
                spawner.next.push_back(Ok(ScriptedHttpHandle::new(
                    Some(Ok(HttpResponse { status_code: HttpStatusCode::OK, body: ok_body })),
                    Arc::new(AtomicBool::new(false)),
                )));
                spawner
                    .next
                    .push_back(Ok(ScriptedHttpHandle::new(None, Arc::new(AtomicBool::new(false)))));
                let mut ordered_conc =
                    ConcurrentOpenResponsesWorkerPort::new(cfg, spawner, Vec::new()).into_ordered();
                let j3 = JobId::const_new::<3>();
                let j4 = JobId::const_new::<4>();
                ordered_conc.restore_job_report_cursor(
                    j3,
                    JobReportCursor::Next(JobReportSeq::const_new::<4>()),
                );
                assert_eq!(
                    ordered_conc.dispatch(make_job(j3, CapabilityId::const_new::<1>(), vec![])),
                    Ok(())
                );
                assert_eq!(
                    ordered_conc.poll_durable_report(),
                    Some(WorkerReport::Started { job: j3 })
                );
                assert_eq!(
                    ordered_conc.unacknowledged_report_seq(),
                    Some(JobReportSeq::const_new::<4>())
                );
                ordered_conc.acknowledge_report(j3);
                assert!(matches!(
                    ordered_conc.poll_durable_report(),
                    Some(WorkerReport::Succeeded { job, .. }) if job == j3
                ));
                assert_eq!(
                    ordered_conc.unacknowledged_report_seq(),
                    Some(JobReportSeq::const_new::<5>())
                );
                ordered_conc.acknowledge_report(j3);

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
            });
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn llm_workers_verify_session_binding_steering_and_requested_cancel_precedence() {
        use super::concurrent_open_responses_worker_port::ScriptedHttpSpawner;
        use symbiote_runtime::{JobReportCursor, JobReportSeq};

        let binding = symbiote_runtime::SessionBinding::new(
            symbiote_kernel::SessionId::const_new::<1>(),
            symbiote_runtime::SessionOriginDigest::from_bytes(b"llm-bind"),
        );
        let j1 = JobId::const_new::<1>();
        let j5 = JobId::const_new::<5>();
        let checked = sample_config(false).map(|cfg| {
            let mut ordered_sync =
                OpenResponsesWorkerPort::new(cfg.clone(), FakeHttpTransport::new(), Vec::new())
                    .into_ordered();
            assert_eq!(ordered_sync.inner().verify_session_binding(binding), Ok(()));
            ordered_sync.deliver_steering_guidance(j1, &[]);
            with_cancel_event(|ev| {
                assert_eq!(
                    ordered_sync.dispatch(make_job(j5, CapabilityId::const_new::<1>(), vec![])),
                    Ok(())
                );
                ordered_sync.send_cancel(j5, CancelSignal::Requested(ev));
                ordered_sync.send_cancel(j5, CancelSignal::FenceRetired);
                assert_eq!(ordered_sync.poll_report(), Some(WorkerReport::Started { job: j5 }));
                assert_eq!(
                    ordered_sync.poll_report(),
                    Some(WorkerReport::CancelAcknowledged { job: j5, cancel_event: ev })
                );
                assert_eq!(
                    ordered_sync.poll_report(),
                    Some(WorkerReport::Failed { job: j5, reason: FailureKind::Cancelled })
                );
            });

            let mut ordered_conc = ConcurrentOpenResponsesWorkerPort::new(
                cfg,
                ScriptedHttpSpawner::default(),
                Vec::new(),
            )
            .into_ordered();
            assert_eq!(ordered_conc.inner().verify_session_binding(binding), Ok(()));
            ordered_conc.deliver_steering_guidance(j1, &[]);
        });
        assert_eq!(checked, Some(()));

        if let (Ok(ep), Ok(model)) = (
            EndpointUrl::from_str("https://generativelanguage.googleapis.com/v1beta"),
            ModelName::from_str("gemini-2.5-flash"),
        ) {
            let gcfg = crate::GeminiConfig::new(ep, model);
            let mut g_sync =
                crate::GeminiWorkerPort::new(gcfg.clone(), FakeHttpTransport::new(), Vec::new())
                    .into_ordered();
            assert_eq!(g_sync.inner().verify_session_binding(binding), Ok(()));
            g_sync.restore_job_report_cursor(
                j1,
                JobReportCursor::Next(JobReportSeq::const_new::<2>()),
            );
            g_sync.deliver_steering_guidance(j1, &[]);
            assert_eq!(g_sync.inner_mut().poll_sequenced_report(), None);
            assert_eq!(g_sync.inner().unacknowledged_report_seq(), None);

            let mut g_conc = crate::ConcurrentGeminiWorkerPort::new(
                gcfg,
                ScriptedHttpSpawner::default(),
                Vec::new(),
            )
            .into_ordered();
            assert_eq!(g_conc.inner().verify_session_binding(binding), Ok(()));
            g_conc.restore_job_report_cursor(
                j1,
                JobReportCursor::Next(JobReportSeq::const_new::<2>()),
            );
            g_conc.deliver_steering_guidance(j1, &[]);
            assert_eq!(g_conc.inner_mut().poll_sequenced_report(), None);
            assert_eq!(g_conc.inner().unacknowledged_report_seq(), None);
        }

        assert_eq!(
            crate::worker::map_transport_error(&TransportError::InsecureAuthorizationEndpoint),
            FailureKind::ValidationRejected
        );
        assert_eq!(
            crate::worker::map_transport_error(&TransportError::RequestBodyTooLarge {
                actual: 2,
                max: 1
            }),
            FailureKind::ValidationRejected
        );
        assert_eq!(
            crate::worker::effective_http_timeout(
                TimeoutSecs::const_new::<10>(),
                Some(TimeoutSecs::const_new::<20>())
            ),
            TimeoutSecs::const_new::<10>()
        );
    }
}
