use core::num::NonZeroU16;

use proptest::prelude::*;
use serde_json::json;
use symbiote_context::{Context, EffectiveInput};
use symbiote_kernel::{CapabilityId, FailureKind, JobId, ROOT_SCOPE_ID};
use symbiote_petri::TransitionId;
use symbiote_runtime::{DispatchedJob, WorkerJobOwnership, WorkerPort, WorkerReport};

use super::{ConcurrentOpenResponsesWorkerPort, OpenResponsesWorkerPort};
use crate::config::{EndpointUrl, ModelName, OpenResponsesConfig};
use crate::transport::{FakeHttpTransport, HttpResponse, HttpResponseBody, HttpStatusCode};

mod open_responses_worker_port {
    use super::*;

    proptest! {
        #[test]
        fn reports_interrupted_exchanges_in_doubt_after_confirmation(
            job in 1u64..=1000, retries in 0usize..=4,
        ) {
            super::super::tests::concurrent_open_responses_worker_port::check_interruption(
                JobId::try_from_u64(job).expect("job"), retries,
            );
        }

        #[test]
        fn valid_outcomes_succeed_and_invalid_outcomes_fail_validation(
            raw_outcome in any::<u16>(),
        ) {
            let valid = (1..=1024).contains(&raw_outcome);
            if let (Ok(url), Ok(model)) = (
                EndpointUrl::try_new("https://api.example.com/v1".to_owned()),
                ModelName::try_new("gpt-5.4".to_owned()),
            ) {
                let inner = format!("{{\"outcome\":{raw_outcome},\"context_delta\":[\"p\"]}}");
                let body = json!({
                    "id": "resp_prop",
                    "status": "completed",
                    "output": [{
                        "type": "message",
                        "content": [{"type": "output_text", "text": inner}]
                    }]
                })
                .to_string();

                let mut transport = FakeHttpTransport::new();
                if let Ok(body) = HttpResponseBody::try_new(body) {
                    transport.push_json_ok(body);
                }
                let mut port = OpenResponsesWorkerPort::new(
                    OpenResponsesConfig::new(url, model),
                    transport,
                    Vec::new(),
                );

                let job_id = JobId::const_new::<1>();
                let job = DispatchedJob {
                    job_id,
                    scope: ROOT_SCOPE_ID,
                    transition: TransitionId::const_new::<1>(),
                    input: EffectiveInput::new(
                        CapabilityId::const_new::<1>(),
                        Context::empty(),
                    ),
                    deadline_epoch_ms: None,
                };
                prop_assert_eq!(port.dispatch(job), Ok(()));
                prop_assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: job_id }));

                let second = port.poll_report();
                if valid {
                    let matched = matches!(
                        second,
                        Some(WorkerReport::Succeeded { outcome, .. })
                            if outcome.as_u16() == raw_outcome
                    );
                    prop_assert!(matched);
                } else {
                    prop_assert_eq!(
                        second,
                        Some(WorkerReport::Failed {
                            job: job_id,
                            reason: FailureKind::ValidationRejected,
                        })
                    );
                }
            }
        }

        #[test]
        fn non_2xx_http_status_maps_to_timed_out_for_408_and_capability_error_otherwise(
            raw_status in prop_oneof![
                Just(100u16),
                100u16..=199,
                Just(408u16),
                300u16..=599,
            ],
        ) {
            let url = EndpointUrl::try_new("https://api.example.com/v1".to_owned());
            let model = ModelName::try_new("gpt-5.4".to_owned());
            let status_code = NonZeroU16::new(raw_status)
                .ok_or(())
                .and_then(|nz| HttpStatusCode::try_new(nz).map_err(|_| ()));
            let body = HttpResponseBody::try_new("error".to_owned());
            prop_assert!(url.is_ok());
            prop_assert!(model.is_ok());
            prop_assert!(status_code.is_ok());
            prop_assert!(body.is_ok());
            if let (Ok(url), Ok(model), Ok(status_code), Ok(body)) = (url, model, status_code, body)
            {
                let mut transport = FakeHttpTransport::new();
                transport.push_response(HttpResponse { status_code, body });
                let mut port = OpenResponsesWorkerPort::new(
                    OpenResponsesConfig::new(url, model),
                    transport,
                    Vec::new(),
                );
                let job_id = JobId::const_new::<2>();
                let job = DispatchedJob {
                    job_id,
                    scope: ROOT_SCOPE_ID,
                    transition: TransitionId::const_new::<1>(),
                    input: EffectiveInput::new(
                        CapabilityId::const_new::<1>(),
                        Context::empty(),
                    ),
                    deadline_epoch_ms: None,
                };
                prop_assert_eq!(port.dispatch(job), Ok(()));
                prop_assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: job_id }));
                let expected_reason = if raw_status == 408 {
                    FailureKind::TimedOut
                } else {
                    FailureKind::CapabilityError
                };
                prop_assert_eq!(
                    port.poll_report(),
                    Some(WorkerReport::Failed { job: job_id, reason: expected_reason })
                );
            }
        }

        #[test]
        fn durable_poll_redelivers_until_acknowledged_for_any_job_id(
            raw_job in 1u64..=10_000,
            use_concurrent in any::<bool>(),
        ) {
            if let (Ok(url), Ok(model), Some(job_id)) = (
                EndpointUrl::try_new("https://api.example.com/v1".to_owned()),
                ModelName::try_new("gpt-5.4".to_owned()),
                JobId::try_from_u64(raw_job),
            ) {
                let body = json!({
                    "id": "resp_prop",
                    "status": "completed",
                    "output": [{
                        "type": "message",
                        "content": [{"type": "output_text", "text": "{\"outcome\":1,\"context_delta\":[\"p\"]}"}]
                    }]
                })
                .to_string();
                let mut transport = FakeHttpTransport::new();
                if let Ok(body) = HttpResponseBody::try_new(body) {
                    transport.push_json_ok(body);
                }
                let job = DispatchedJob {
                    job_id,
                    scope: ROOT_SCOPE_ID,
                    transition: TransitionId::const_new::<1>(),
                    input: EffectiveInput::new(
                        CapabilityId::const_new::<1>(),
                        Context::empty(),
                    ),
                    deadline_epoch_ms: None,
                };
                let cfg = OpenResponsesConfig::new(url, model);
                if use_concurrent {
                    let mut port = ConcurrentOpenResponsesWorkerPort::from_transport(
                        cfg,
                        transport,
                        Vec::new(),
                    );
                    prop_assert_eq!(port.dispatch(job), Ok(()));
                    prop_assert_eq!(port.job_ownership(job_id), WorkerJobOwnership::Owned);
                    let first = port.poll_durable_report();
                    prop_assert_eq!(first.clone(), Some(WorkerReport::Started { job: job_id }));
                    prop_assert_eq!(port.poll_durable_report(), first);
                    port.acknowledge_report(job_id);
                    let terminal = loop {
                        if let Some(report) = port.poll_durable_report() {
                            break report;
                        }
                        std::thread::yield_now();
                    };
                    prop_assert_eq!(port.poll_durable_report(), Some(terminal));
                    prop_assert_eq!(port.job_ownership(job_id), WorkerJobOwnership::Owned);
                    port.acknowledge_report(job_id);
                    prop_assert_eq!(port.job_ownership(job_id), WorkerJobOwnership::Unknown);
                } else {
                    let mut port = OpenResponsesWorkerPort::new(cfg, transport, Vec::new());
                    prop_assert_eq!(port.dispatch(job), Ok(()));
                    prop_assert_eq!(port.job_ownership(job_id), WorkerJobOwnership::Owned);
                    let first = port.poll_durable_report();
                    prop_assert_eq!(first.clone(), Some(WorkerReport::Started { job: job_id }));
                    prop_assert_eq!(port.poll_durable_report(), first);
                    port.acknowledge_report(job_id);
                    let terminal = port.poll_durable_report();
                    prop_assert!(terminal.is_some());
                    prop_assert_eq!(port.poll_durable_report(), terminal);
                    prop_assert_eq!(port.job_ownership(job_id), WorkerJobOwnership::Owned);
                    port.acknowledge_report(job_id);
                    prop_assert_eq!(port.job_ownership(job_id), WorkerJobOwnership::Unknown);
                }
            }
        }

        #[test]
        fn both_ports_enforce_write_once_session_binding(
            sid_a_raw in 1u64..=10_000,
            sid_b_raw in 1u64..=10_000,
            digest_a in any::<u128>(),
            digest_b in any::<u128>(),
            use_concurrent in any::<bool>(),
        ) {
            if let (Ok(url), Ok(model), Some(sid_a), Some(sid_b)) = (
                EndpointUrl::try_new("https://api.example.com/v1".to_owned()),
                ModelName::try_new("gpt-5.4".to_owned()),
                symbiote_kernel::SessionId::try_from_u64(sid_a_raw),
                symbiote_kernel::SessionId::try_from_u64(sid_b_raw),
            ) {
                let cfg = OpenResponsesConfig::new(url, model);
                let b_a = symbiote_runtime::SessionBinding::new(
                    sid_a,
                    symbiote_runtime::SessionOriginDigest::from_u128(digest_a),
                );
                let b_b = symbiote_runtime::SessionBinding::new(
                    sid_b,
                    symbiote_runtime::SessionOriginDigest::from_u128(digest_b),
                );
                if use_concurrent {
                    let mut port = ConcurrentOpenResponsesWorkerPort::from_transport(
                        cfg,
                        FakeHttpTransport::new(),
                        Vec::new(),
                    );
                    prop_assert_eq!(port.session_binding(), None);
                    prop_assert_eq!(port.bind_session(b_a), Ok(()));
                    prop_assert_eq!(port.session_binding(), Some(b_a));
                    prop_assert_eq!(port.bind_session(b_a), Ok(()));
                    prop_assert_eq!(
                        port.bind_session(b_b),
                        if b_a == b_b {
                            Ok(())
                        } else {
                            Err(symbiote_runtime::WorkerSessionError::AlreadyBound(b_a))
                        }
                    );
                    prop_assert_eq!(port.session_binding(), Some(b_a));
                } else {
                    let mut port =
                        OpenResponsesWorkerPort::new(cfg, FakeHttpTransport::new(), Vec::new());
                    prop_assert_eq!(port.session_binding(), None);
                    prop_assert_eq!(port.bind_session(b_a), Ok(()));
                    prop_assert_eq!(port.session_binding(), Some(b_a));
                    prop_assert_eq!(port.bind_session(b_a), Ok(()));
                    prop_assert_eq!(
                        port.bind_session(b_b),
                        if b_a == b_b {
                            Ok(())
                        } else {
                            Err(symbiote_runtime::WorkerSessionError::AlreadyBound(b_a))
                        }
                    );
                    prop_assert_eq!(port.session_binding(), Some(b_a));
                }
            }
        }

        #[test]
        fn sync_http_port_always_retains_live_stop_handles(err_kind in 0u8..10) {
            if let (Ok(url), Ok(model)) = (
                EndpointUrl::try_new("https://api.example.com/v1".to_owned()),
                ModelName::try_new("gpt-5.4".to_owned()),
            ) {
                let cfg = OpenResponsesConfig::new(url, model);
                let (err, expected_reason) = prop_transport_error(err_kind);
                let state = std::sync::Arc::new(std::sync::atomic::AtomicU8::new(0));
                let job_id = symbiote_kernel::JobId::const_new::<77>();
                let job = symbiote_runtime::DispatchedJob {
                    job_id,
                    scope: symbiote_kernel::ROOT_SCOPE_ID,
                    transition: symbiote_petri::TransitionId::const_new::<1>(),
                    input: symbiote_context::EffectiveInput::new(
                        symbiote_kernel::CapabilityId::const_new::<1>(),
                        symbiote_context::Context::default(),
                    ),
                    deadline_epoch_ms: None,
                };
                let mut port = OpenResponsesWorkerPort::new(
                    cfg,
                    PropStopHandleTransport { err, state: std::sync::Arc::clone(&state) },
                    Vec::new(),
                );
                prop_assert_eq!(port.dispatch(job), Ok(()));
                prop_assert_eq!(
                    port.poll_report(),
                    Some(symbiote_runtime::WorkerReport::Started { job: job_id })
                );
                prop_assert_eq!(port.poll_report(), None);
                prop_assert_eq!(
                    port.job_ownership(job_id),
                    symbiote_runtime::WorkerJobOwnership::Owned
                );
                prop_assert_eq!(
                    port.retention_state(),
                    symbiote_runtime::WorkerRetentionState::RetainingWork
                );
                state.store(1, std::sync::atomic::Ordering::Release);
                prop_assert_eq!(port.poll_report(), None);
                state.store(2, std::sync::atomic::Ordering::Release);
                prop_assert_eq!(
                    port.poll_report(),
                    Some(symbiote_runtime::WorkerReport::Failed {
                        job: job_id,
                        reason: expected_reason,
                    })
                );
                prop_assert_eq!(
                    port.retention_state(),
                    symbiote_runtime::WorkerRetentionState::Clean
                );
            }
        }
    }
}

struct PropGatedHttpHandle(std::sync::Arc<std::sync::atomic::AtomicU8>);

impl crate::transport::SpawnedHttpRequest for PropGatedHttpHandle {
    fn try_poll(
        &mut self,
    ) -> Result<Option<crate::transport::HttpResponse>, crate::transport::TransportError> {
        Ok(None)
    }

    fn cancel(&mut self) -> Result<(), crate::transport::TransportError> {
        Err(crate::transport::TransportError::IoFailed("EPERM".to_owned()))
    }

    fn poll_stop_status(&mut self) -> crate::transport::HttpStopStatus {
        match self.0.load(std::sync::atomic::Ordering::Acquire) {
            0 => crate::transport::HttpStopStatus::StillRunning,
            1 => crate::transport::HttpStopStatus::Inconclusive,
            _ => crate::transport::HttpStopStatus::ConfirmedStopped,
        }
    }
}

fn prop_transport_error(
    kind: u8,
) -> (crate::transport::TransportError, symbiote_kernel::FailureKind) {
    match kind % 5 {
        0 => (
            crate::transport::TransportError::IoFailed("pipe".to_owned()),
            symbiote_kernel::FailureKind::CapabilityError,
        ),
        1 => (
            crate::transport::TransportError::TimedOut("slow".to_owned()),
            symbiote_kernel::FailureKind::TimedOut,
        ),
        2 => (
            crate::transport::TransportError::RequestBodyTooLarge { actual: 10, max: 5 },
            symbiote_kernel::FailureKind::ValidationRejected,
        ),
        3 => (
            crate::transport::TransportError::NoScriptedResponse,
            symbiote_kernel::FailureKind::CapabilityError,
        ),
        _ => (
            crate::transport::TransportError::UnconfirmedTermination("eperm".to_owned()),
            symbiote_kernel::FailureKind::CapabilityError,
        ),
    }
}

struct PropStopHandleTransport {
    err: crate::transport::TransportError,
    state: std::sync::Arc<std::sync::atomic::AtomicU8>,
}

impl crate::transport::HttpTransport for PropStopHandleTransport {
    fn post_json(
        &mut self,
        _req: &crate::transport::HttpRequest,
    ) -> Result<crate::transport::HttpResponse, crate::transport::TransportError> {
        Err(self.err.clone())
    }

    fn post_json_with_stop_handle(
        &mut self,
        _req: &crate::transport::HttpRequest,
        _budget_ms: Option<u64>,
        _cancelled: Option<&std::sync::atomic::AtomicBool>,
    ) -> Result<Option<crate::transport::HttpResponse>, crate::transport::TransportFailure> {
        Err(crate::transport::TransportFailure::with_unconfirmed_stop(
            self.err.clone(),
            crate::transport::BoxedSpawnedHttpRequest::new(Box::new(PropGatedHttpHandle(
                std::sync::Arc::clone(&self.state),
            ))),
        ))
    }
}

mod concurrent_open_responses_worker_port {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU8, Ordering};

    use symbiote_context::{Context, EffectiveInput};
    use symbiote_kernel::{CapabilityId, JobId, ROOT_SCOPE_ID};
    use symbiote_petri::TransitionId;
    use symbiote_runtime::{
        DispatchedJob, WorkerJobOwnership, WorkerPort, WorkerReport, WorkerRetentionState,
    };

    use super::*;
    use crate::transport::{
        BoxedSpawnedHttpRequest, HttpRequest, HttpTransportSpawner, TransportError,
        TransportFailure,
    };

    struct PropStopHandleHttpSpawner {
        err: TransportError,
        state: Arc<AtomicU8>,
    }

    impl HttpTransportSpawner for PropStopHandleHttpSpawner {
        type Handle = PropGatedHttpHandle;

        fn spawn_post_json(&mut self, _req: &HttpRequest) -> Result<Self::Handle, TransportError> {
            Err(self.err.clone())
        }

        fn spawn_post_json_with_stop_handle(
            &mut self,
            _req: &HttpRequest,
            _budget_ms: Option<u64>,
        ) -> Result<Self::Handle, TransportFailure> {
            Err(TransportFailure::with_unconfirmed_stop(
                self.err.clone(),
                BoxedSpawnedHttpRequest::new(Box::new(PropGatedHttpHandle(Arc::clone(
                    &self.state,
                )))),
            ))
        }
    }

    proptest! {
        #[test]
        fn concurrent_http_port_always_retains_live_stop_handles(err_kind in 0u8..10) {
            if let (Ok(url), Ok(model)) = (
                EndpointUrl::try_new("https://api.example.com/v1".to_owned()),
                ModelName::try_new("gpt-5.4".to_owned()),
            ) {
                let cfg = OpenResponsesConfig::new(url, model);
                let (err, expected_reason) = prop_transport_error(err_kind);
                let state = Arc::new(AtomicU8::new(0));
                let job_id = JobId::const_new::<77>();
                let job = DispatchedJob {
                    job_id,
                    scope: ROOT_SCOPE_ID,
                    transition: TransitionId::const_new::<1>(),
                    input: EffectiveInput::new(CapabilityId::const_new::<1>(), Context::default()),
                    deadline_epoch_ms: None,
                };
                let mut port = ConcurrentOpenResponsesWorkerPort::new(
                    cfg,
                    PropStopHandleHttpSpawner { err, state: Arc::clone(&state) },
                    Vec::new(),
                );
                prop_assert_eq!(port.dispatch(job), Ok(()));
                prop_assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: job_id }));
                prop_assert_eq!(port.poll_report(), None);
                prop_assert_eq!(port.job_ownership(job_id), WorkerJobOwnership::Owned);
                prop_assert_eq!(port.retention_state(), WorkerRetentionState::RetainingWork);
                state.store(1, Ordering::Release);
                prop_assert_eq!(port.poll_report(), None);
                state.store(2, Ordering::Release);
                prop_assert_eq!(
                    port.poll_report(),
                    Some(WorkerReport::Failed { job: job_id, reason: expected_reason })
                );
                prop_assert_eq!(port.retention_state(), WorkerRetentionState::Clean);
            }
        }
    }
}

mod full_worker_contracts {
    use core::num::NonZeroU16;
    use std::collections::VecDeque;
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;

    use proptest::prelude::*;
    use serde_json::json;
    use symbiote_adapter_cli::{LastStop, StoppedRun};
    use symbiote_atlas::PatternId;
    use symbiote_context::{Context, EffectiveInput};
    use symbiote_kernel::{CapabilityId, FailureKind, JobId, ROOT_SCOPE_ID, SessionId};
    use symbiote_petri::TransitionId;
    use symbiote_runtime::{
        CancelSignal, ClockPort, DispatchedJob, EpochMillis, EventId, JobDeadlineTarget,
        JobReportCursor, JobReportSeq, ManualClock, MonotonicInstant, SessionBinding,
        SessionOriginDigest, WorkerError, WorkerJobOwnership, WorkerPort, WorkerReport,
        WorkerRetentionState, WorkerSessionError,
    };

    use super::super::{
        ConcurrentGeminiWorkerPort, ConcurrentOpenResponsesWorkerPort, GeminiWorkerPort,
        HttpReportLatch, HttpRunLimits, HttpStopReason, NativeProviderConfig,
        OpenResponsesWorkerPort, StoppingCancelAttempts, TranslatedAccounting, UnconfirmedHttpStop,
        UsageTracker, assemble_open_responses_http_request, complete_stopped_exchange,
        effective_http_timeout, http_budget_ms, http_timeout_ms,
        http_timeout_secs_for_remaining_ms, is_expired, map_gemini_gateway_error,
        map_open_responses_gateway_error, map_transport_error, translate_payload_to_report,
    };
    use crate::accounting::{
        CostMicros, MicrosPerMillionTokens, TokenCount, TokenPricing, TokenUsage, ToolCall,
        ToolCallId, ToolName,
    };
    use crate::config::{
        BearerToken, EndpointUrl, GeminiApiKey, GeminiCachedContentName, GeminiConfig, ModelName,
        OpenResponsesConfig, SystemInstructions, TimeoutSecs,
    };
    use crate::gateway::{GatewayError, PROVIDER_RESPONSE_SCHEMA_NAME};
    use crate::gemini::GeminiGatewayError;
    use crate::transport::{
        BoxedSpawnedHttpRequest, FakeHttpTransport, HttpRequest, HttpResponse, HttpResponseBody,
        HttpStatusCode, HttpStopStatus, HttpTransport, HttpTransportSpawner, SpawnedHttpRequest,
        TransportError, TransportFailure,
    };

    fn make_job(job_id: JobId, deadline_epoch_ms: Option<EpochMillis>) -> DispatchedJob<String> {
        DispatchedJob {
            job_id,
            scope: ROOT_SCOPE_ID,
            transition: TransitionId::const_new::<1>(),
            input: EffectiveInput::new(CapabilityId::const_new::<1>(), Context::empty()),
            deadline_epoch_ms,
        }
    }

    fn http_resp(status: u16, body: &str) -> Option<HttpResponse> {
        let status_code =
            NonZeroU16::new(status).and_then(|nz| HttpStatusCode::try_new(nz).ok())?;
        let body = HttpResponseBody::try_new(body.to_owned()).ok()?;
        Some(HttpResponse { status_code, body })
    }

    fn open_responses_ok_json(outcome: u16, include_usage: bool, tool_only: bool) -> String {
        let payload = format!("{{\"outcome\":{outcome},\"context_delta\":[\"p\"]}}");
        let output = if tool_only {
            json!([{
                "type": "function_call",
                "call_id": "call_1",
                "name": PROVIDER_RESPONSE_SCHEMA_NAME,
                "arguments": payload,
                "status": "completed"
            }])
        } else {
            json!([{
                "type": "message",
                "role": "assistant",
                "status": "completed",
                "content": [{"type": "output_text", "text": payload}]
            }])
        };
        if include_usage {
            json!({
                "id": "r1",
                "status": "completed",
                "output": output,
                "usage": {
                    "input_tokens": 100,
                    "input_tokens_details": {"cached_tokens": 20},
                    "output_tokens": 40,
                    "output_tokens_details": {"reasoning_tokens": 10},
                    "total_tokens": 140
                }
            })
            .to_string()
        } else {
            json!({
                "id": "r1",
                "status": "completed",
                "output": output
            })
            .to_string()
        }
    }

    fn gemini_ok_json(outcome: u16, include_usage: bool) -> String {
        let payload = format!("{{\"outcome\":{outcome},\"context_delta\":[\"p\"]}}");
        let mut obj = json!({
            "candidates": [{
                "content": {
                    "role": "model",
                    "parts": [{"text": payload}]
                },
                "finishReason": "STOP"
            }]
        });
        if include_usage && let Some(map) = obj.as_object_mut() {
            drop(map.insert(
                "usageMetadata".to_owned(),
                json!({
                    "promptTokenCount": 100,
                    "cachedContentTokenCount": 20,
                    "candidatesTokenCount": 40,
                    "thoughtsTokenCount": 10,
                    "totalTokenCount": 150
                }),
            ));
        }
        obj.to_string()
    }

    #[derive(Clone)]
    struct ScriptedHandle {
        polls: VecDeque<Result<Option<HttpResponse>, TransportError>>,
        cancels: VecDeque<Result<(), TransportError>>,
        stop_statuses: VecDeque<HttpStopStatus>,
        exhausted_statuses: VecDeque<HttpStopStatus>,
        advance_clock_on_poll: Option<(Arc<ManualClock>, u64)>,
    }

    impl ScriptedHandle {
        fn new() -> Self {
            Self {
                polls: VecDeque::new(),
                cancels: VecDeque::new(),
                stop_statuses: VecDeque::new(),
                exhausted_statuses: VecDeque::new(),
                advance_clock_on_poll: None,
            }
        }
    }

    impl SpawnedHttpRequest for ScriptedHandle {
        fn try_poll(&mut self) -> Result<Option<HttpResponse>, TransportError> {
            if let Some((clock, ms)) = self.advance_clock_on_poll.take() {
                let _ = clock.advance_millis(ms);
            }
            self.polls.pop_front().unwrap_or(Ok(None))
        }

        fn cancel(&mut self) -> Result<(), TransportError> {
            self.cancels.pop_front().unwrap_or(Ok(()))
        }

        fn poll_stop_status(&mut self) -> HttpStopStatus {
            self.stop_statuses.pop_front().unwrap_or(HttpStopStatus::ConfirmedStopped)
        }

        fn poll_stop_status_after_cancel_exhaustion(&mut self) -> HttpStopStatus {
            self.exhausted_statuses.pop_front().unwrap_or(HttpStopStatus::ConfirmedStopped)
        }
    }

    enum SyncStep {
        Resp(Option<HttpResponse>, Option<u64>),
        ConfirmedErr(TransportError),
        UnconfirmedErr(TransportError, ScriptedHandle),
    }

    struct UnifiedSyncTransport {
        steps: VecDeque<SyncStep>,
        max_timeout: Option<TimeoutSecs>,
        clock: Arc<ManualClock>,
    }

    impl HttpTransport for UnifiedSyncTransport {
        fn max_timeout_secs(&self) -> Option<TimeoutSecs> {
            self.max_timeout
        }

        fn post_json(&mut self, _request: &HttpRequest) -> Result<HttpResponse, TransportError> {
            Err(TransportError::NoScriptedResponse)
        }

        fn post_json_with_stop_handle(
            &mut self,
            _request: &HttpRequest,
            _budget_ms: Option<u64>,
            _cancelled: Option<&AtomicBool>,
        ) -> Result<Option<HttpResponse>, TransportFailure> {
            match self.steps.pop_front() {
                Some(SyncStep::Resp(resp, advance_ms)) => {
                    if let Some(ms) = advance_ms {
                        let _ = self.clock.advance_millis(ms);
                    }
                    Ok(resp)
                }
                Some(SyncStep::ConfirmedErr(err)) => Err(TransportFailure::from_error(err)),
                Some(SyncStep::UnconfirmedErr(err, handle)) => {
                    Err(TransportFailure::with_unconfirmed_stop(
                        err,
                        BoxedSpawnedHttpRequest::new(Box::new(handle)),
                    ))
                }
                None => Err(TransportFailure::from_error(TransportError::NoScriptedResponse)),
            }
        }
    }

    enum SpawnStep {
        Live(ScriptedHandle),
        ConfirmedErr(TransportError),
        UnconfirmedErr(TransportError, ScriptedHandle),
    }

    struct UnifiedSpawner {
        steps: VecDeque<SpawnStep>,
        max_timeout: Option<TimeoutSecs>,
    }

    impl HttpTransportSpawner for UnifiedSpawner {
        type Handle = ScriptedHandle;

        fn max_timeout_secs(&self) -> Option<TimeoutSecs> {
            self.max_timeout
        }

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
        ) -> Result<Self::Handle, TransportFailure> {
            match self.steps.pop_front() {
                Some(SpawnStep::Live(h)) => Ok(h),
                Some(SpawnStep::ConfirmedErr(err)) => Err(TransportFailure::from_error(err)),
                Some(SpawnStep::UnconfirmedErr(err, h)) => {
                    Err(TransportFailure::with_unconfirmed_stop(
                        err,
                        BoxedSpawnedHttpRequest::new(Box::new(h)),
                    ))
                }
                None => Err(TransportFailure::from_error(TransportError::NoScriptedResponse)),
            }
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(16))]

        #[test]
        fn worker_helpers_provider_translation_and_error_maps_preserve_contracts(
            outcome in 1u16..=16,
            now_ms in 1_000u64..100_000,
            delta_ms in 0u64..700_000,
            timeout_raw in 1u16..=120,
            cap_raw in 1u16..=120,
        ) {
            // 1. Timeout / budget / expiry / StoppingCancelAttempts / HttpStopReason pure contracts.
            if let (Some(cfg_t), Some(cap_t)) = (
                NonZeroU16::new(timeout_raw).and_then(|nz| TimeoutSecs::try_new(nz).ok()),
                NonZeroU16::new(cap_raw).and_then(|nz| TimeoutSecs::try_new(nz).ok()),
            ) {
                prop_assert_eq!(effective_http_timeout(cfg_t, None), cfg_t);
                let eff = effective_http_timeout(cfg_t, Some(cap_t));
                prop_assert!(eff.as_u16() <= cfg_t.as_u16() && eff.as_u16() <= cap_t.as_u16());

                let t_ms = http_timeout_ms(cfg_t);
                prop_assert_eq!(t_ms, u64::from(cfg_t.as_u16()) * 1_000);
                prop_assert_eq!(http_budget_ms(now_ms, now_ms, cfg_t), 0);
                let b = http_budget_ms(now_ms, now_ms.saturating_add(delta_ms), cfg_t);
                prop_assert!(b <= t_ms);
                prop_assert_eq!(http_timeout_secs_for_remaining_ms(0, cfg_t).as_u16(), 1);
                prop_assert_eq!(http_timeout_secs_for_remaining_ms(t_ms, cfg_t), cfg_t);
                let sub = http_timeout_secs_for_remaining_ms(delta_ms.min(t_ms.saturating_sub(1)), cfg_t);
                prop_assert!(sub.as_u16() <= cfg_t.as_u16());
            }

            let mut att = Some(StoppingCancelAttempts::MAX);
            let mut steps = 0u8;
            while let Some(cur) = att {
                steps += 1;
                att = cur.decrement();
            }
            prop_assert_eq!(steps, 16);
            if let Some(over) = core::num::NonZeroU8::new(17) {
                prop_assert!(StoppingCancelAttempts::try_new(over).is_err());
            }
            prop_assert_eq!("16".parse::<StoppingCancelAttempts>(), Ok(StoppingCancelAttempts::MAX));
            prop_assert!("0".parse::<StoppingCancelAttempts>().is_err());

            // 2. map_transport_error, map_open_responses_gateway_error, map_gemini_gateway_error.
            prop_assert_eq!(map_transport_error(&TransportError::TimedOut("t".to_owned())), FailureKind::TimedOut);
            prop_assert_eq!(map_transport_error(&TransportError::InsecureAuthorizationEndpoint), FailureKind::ValidationRejected);
            prop_assert_eq!(map_transport_error(&TransportError::RequestBodyTooLarge { actual: 2, max: 1 }), FailureKind::ValidationRejected);
            for cap_err in [
                TransportError::IoFailed("io".to_owned()),
                TransportError::UnconfirmedTermination("uc".to_owned()),
                TransportError::InvalidResponse("inv".to_owned()),
                TransportError::NoScriptedResponse,
                TransportError::TransportPanicked,
            ] {
                prop_assert_eq!(map_transport_error(&cap_err), FailureKind::CapabilityError);
            }

            for gerr in [
                GatewayError::ApiError { code: None, message: "e".to_owned() },
                GatewayError::IncompleteStatus("s".to_owned()),
                GatewayError::IncompleteStream,
            ] {
                prop_assert_eq!(map_open_responses_gateway_error(&gerr), FailureKind::CapabilityError);
            }
            for gerr in [
                GatewayError::Refusal("r".to_owned()),
                GatewayError::MissingOutputText,
                GatewayError::UnexpectedMessageRole("u".to_owned()),
                GatewayError::IncompleteMessageStatus("i".to_owned()),
                GatewayError::IncompleteFunctionCallStatus("i".to_owned()),
                GatewayError::InvalidToolCall("t".to_owned()),
                GatewayError::InvalidUsage("u".to_owned()),
                GatewayError::MalformedStreamEvent("m".to_owned()),
            ] {
                prop_assert_eq!(map_open_responses_gateway_error(&gerr), FailureKind::ValidationRejected);
            }

            for gerr in [
                GeminiGatewayError::ApiError { code: None, status: None, message: "e".to_owned() },
                GeminiGatewayError::IncompleteFinishReason("MAX".to_owned()),
                GeminiGatewayError::IncompleteStream,
            ] {
                prop_assert_eq!(map_gemini_gateway_error(&gerr), FailureKind::CapabilityError);
            }
            for gerr in [
                GeminiGatewayError::PromptBlocked("b".to_owned()),
                GeminiGatewayError::Refusal("r".to_owned()),
                GeminiGatewayError::UnexpectedRole("u".to_owned()),
                GeminiGatewayError::InvalidToolCall("t".to_owned()),
                GeminiGatewayError::InvalidUsage("u".to_owned()),
                GeminiGatewayError::MissingOutput,
                GeminiGatewayError::MalformedStreamEvent("m".to_owned()),
            ] {
                prop_assert_eq!(map_gemini_gateway_error(&gerr), FailureKind::ValidationRejected);
            }

            // 3. UsageTracker + translate_payload_to_report (tool call fallback & non-matching tool call & pricing).
            let mut tracker = UsageTracker::new();
            tracker.record_optional(None);
            tracker.record_optional(Some(&TranslatedAccounting {
                usage: None,
                cost: None,
                tool_calls: Vec::new(),
            }));
            if let (Ok(u), Ok(pricing), Ok(cid), Ok(tn_other), Ok(tn_schema)) = (
                TokenUsage::try_new(
                    TokenCount::const_new::<10>(),
                    TokenCount::const_new::<2>(),
                    TokenCount::const_new::<5>(),
                    TokenCount::const_new::<1>(),
                ),
                Ok::<_, ()>(TokenPricing::new(
                    MicrosPerMillionTokens::const_new::<100>(),
                    MicrosPerMillionTokens::const_new::<50>(),
                    MicrosPerMillionTokens::const_new::<200>(),
                )),
                ToolCallId::try_new("c1".to_owned()),
                ToolName::try_new("other_tool".to_owned()),
                ToolName::try_new(PROVIDER_RESPONSE_SCHEMA_NAME.to_owned()),
            ) {
                let job_id = JobId::const_new::<1>();
                let tc_other = ToolCall {
                    call_id: cid.clone(),
                    name: tn_other,
                    arguments: json!({}),
                };
                let tc_schema = ToolCall {
                    call_id: cid,
                    name: tn_schema,
                    arguments: json!({"outcome": outcome, "context_delta": ["ok"]}),
                };
                let ok_via_tool = translate_payload_to_report(
                    job_id,
                    None,
                    vec![tc_other.clone(), tc_schema],
                    Some(u),
                    Some(pricing),
                );
                prop_assert!(
                    matches!(ok_via_tool.report, WorkerReport::Succeeded { .. }),
                    "tool fallback report must succeed"
                );
                tracker.record_optional(ok_via_tool.accounting.as_ref());
                prop_assert_eq!(tracker.last_usage, Some(u));
                prop_assert_eq!(tracker.total_usage, u);
                prop_assert!(tracker.last_cost.is_some());
                prop_assert_eq!(tracker.total_cost, tracker.last_cost.unwrap_or(CostMicros::ZERO));

                let missing_via_tool = translate_payload_to_report(job_id, None, vec![tc_other], None, None);
                prop_assert_eq!(
                    missing_via_tool.report,
                    WorkerReport::Failed { job: job_id, reason: FailureKind::ValidationRejected }
                );
            }

            // 4. assemble_open_responses_http_request empty body rejection + OpenResponsesConfig & GeminiConfig NativeProviderConfig!
            if let (Ok(url), Ok(model), Ok(instr), Ok(tok), Ok(api_key), Ok(cached)) = (
                EndpointUrl::try_new("https://api.example.com/v1".to_owned()),
                ModelName::try_new("gpt-5.4".to_owned()),
                SystemInstructions::try_new("be concise".to_owned()),
                BearerToken::try_new("tok-secret".to_owned()),
                GeminiApiKey::try_new("key-secret".to_owned()),
                GeminiCachedContentName::try_new("cachedContents/abc".to_owned()),
            ) {
                if let Ok(or_cfg) = OpenResponsesConfig::new(url.clone(), model.clone()).with_bearer_token(tok) {
                    let or_cfg = or_cfg.with_instructions(instr.clone()).with_streaming(true);
                    prop_assert_eq!(
                        assemble_open_responses_http_request(&or_cfg, url.clone(), String::new()).err(),
                        Some(FailureKind::ValidationRejected)
                    );
                    prop_assert_eq!(or_cfg.request_prompt(String::new()).err(), Some(FailureKind::ValidationRejected));
                    // Base URL at 2048 bytes cannot append /responses -> CapabilityError!
                    let long_url_raw = format!("https://a.co/{}", "a".repeat(2048 - 13));
                    if let Ok(long_url) = EndpointUrl::try_new(long_url_raw) {
                        let bad_or = OpenResponsesConfig::new(long_url, model.clone());
                        prop_assert_eq!(bad_or.request_prompt("hello".to_owned()).err(), Some(FailureKind::CapabilityError));
                    }
                    let job_id = JobId::const_new::<1>();
                    // Streaming OpenResponses: valid SSE, invalid SSE, and SSE failing extraction (refusal).
                    let sse_ok = format!(
                        "data: {{\"type\":\"response.completed\",\"response\":{}}}\n\n",
                        open_responses_ok_json(outcome, true, false)
                    );
                    if let Some(r) = http_resp(200, &sse_ok) {
                        prop_assert!(
                            matches!(or_cfg.translate_http_response(job_id, &r).report, WorkerReport::Succeeded { .. }),
                            "streaming openresponses ok"
                        );
                    }
                    if let Some(r) = http_resp(200, "data: {bad\n\n") {
                        prop_assert_eq!(
                            or_cfg.translate_http_response(job_id, &r).report,
                            WorkerReport::Failed { job: job_id, reason: FailureKind::ValidationRejected }
                        );
                    }
                    let sse_refusal = "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"r\",\"status\":\"completed\",\"output\":[{\"type\":\"message\",\"content\":[{\"type\":\"refusal\",\"refusal\":\"no\"}]}]}}\n\n";
                    if let Some(r) = http_resp(200, sse_refusal) {
                        prop_assert_eq!(
                            or_cfg.translate_http_response(job_id, &r).report,
                            WorkerReport::Failed { job: job_id, reason: FailureKind::ValidationRejected }
                        );
                    }
                }
                let job_id = JobId::const_new::<1>();
                let or_nonstream = OpenResponsesConfig::new(url.clone(), model.clone());
                if let Some(r) = http_resp(200, "not-json") {
                    prop_assert_eq!(
                        or_nonstream.translate_http_response(job_id, &r).report,
                        WorkerReport::Failed { job: job_id, reason: FailureKind::ValidationRejected }
                    );
                }

                // GeminiConfig NativeProviderConfig: record_prompt, request_prompt errors, translate_http_response (408, 500, stream ok/err, non-stream ok/bad-json/extract-err).
                if let Ok(gem_stream) = GeminiConfig::new(url.clone(), model.clone()).with_api_key(api_key) {
                    let gem_stream = gem_stream
                        .with_instructions(instr)
                        .with_cached_content(cached)
                        .with_streaming(true);
                    drop(gem_stream.record_prompt("hi"));
                    prop_assert_eq!(gem_stream.request_prompt(String::new()).err(), Some(FailureKind::ValidationRejected));
                    // Base URL at 2048 bytes cannot append Gemini path -> CapabilityError!
                    let long_url_raw = format!("https://a.co/{}", "a".repeat(2048 - 13));
                    if let Ok(long_url) = EndpointUrl::try_new(long_url_raw) {
                        let bad_gem = GeminiConfig::new(long_url, model.clone());
                        prop_assert_eq!(bad_gem.request_prompt("hi".to_owned()).err(), Some(FailureKind::CapabilityError));
                    }
                    if let Some(r) = http_resp(408, "timeout") {
                        prop_assert_eq!(
                            gem_stream.translate_http_response(job_id, &r).report,
                            WorkerReport::Failed { job: job_id, reason: FailureKind::TimedOut }
                        );
                    }
                    if let Some(r) = http_resp(500, "err") {
                        prop_assert_eq!(
                            gem_stream.translate_http_response(job_id, &r).report,
                            WorkerReport::Failed { job: job_id, reason: FailureKind::CapabilityError }
                        );
                    }
                    let gem_sse_ok = format!("data: {}\n\n", gemini_ok_json(outcome, true));
                    if let Some(r) = http_resp(200, &gem_sse_ok) {
                        prop_assert!(
                            matches!(gem_stream.translate_http_response(job_id, &r).report, WorkerReport::Succeeded { .. }),
                            "streaming gemini ok"
                        );
                    }
                    if let Some(r) = http_resp(200, "data: {bad\n\n") {
                        prop_assert_eq!(
                            gem_stream.translate_http_response(job_id, &r).report,
                            WorkerReport::Failed { job: job_id, reason: FailureKind::ValidationRejected }
                        );
                    }
                }
                let gem_nonstream = GeminiConfig::new(url, model);
                if let Some(r) = http_resp(200, &gemini_ok_json(outcome, false)) {
                    prop_assert!(
                        matches!(gem_nonstream.translate_http_response(job_id, &r).report, WorkerReport::Succeeded { .. }),
                        "non-streaming gemini ok"
                    );
                }
                if let Some(r) = http_resp(200, "not-json") {
                    prop_assert_eq!(
                        gem_nonstream.translate_http_response(job_id, &r).report,
                        WorkerReport::Failed { job: job_id, reason: FailureKind::ValidationRejected }
                    );
                }
                let gem_refusal = r#"{"candidates":[{"finishReason":"SAFETY"}]}"#;
                if let Some(r) = http_resp(200, gem_refusal) {
                    prop_assert_eq!(
                        gem_nonstream.translate_http_response(job_id, &r).report,
                        WorkerReport::Failed { job: job_id, reason: FailureKind::ValidationRejected }
                    );
                }

                // 5. HttpRunLimits, is_expired, UnconfirmedHttpStop, HttpReportLatch, HttpStopReason, complete_stopped_exchange!
                let clock = ManualClock::at_epoch(MonotonicInstant::ZERO, EpochMillis::from_millis(10_000));
                let lim_none = HttpRunLimits::starting_now(TimeoutSecs::const_new::<10>(), None, &clock);
                prop_assert!(lim_none.is_some());
                prop_assert!(HttpRunLimits::starting_now(TimeoutSecs::const_new::<10>(), Some(EpochMillis::from_millis(10_000)), &clock).is_none());
                if let Some(lim) = HttpRunLimits::starting_now(TimeoutSecs::const_new::<10>(), Some(EpochMillis::from_millis(15_000)), &clock) {
                    prop_assert!(!is_expired(lim.live_deadline, Some(EpochMillis::from_millis(15_000)), &clock));
                    prop_assert!(!is_expired(lim.live_deadline, None, &clock));
                    let future_mono = clock.now().saturating_add_millis(60_000);
                    prop_assert!(!is_expired(future_mono, Some(EpochMillis::from_millis(15_000)), &clock));
                    let _ = clock.advance_millis(5_000);
                    prop_assert!(is_expired(future_mono, Some(EpochMillis::from_millis(15_000)), &clock));
                    prop_assert!(is_expired(lim.live_deadline, None, &clock));

                    // UnconfirmedHttpStop: expired -> TimedOut, non-expired -> mapped error, poll_confirmed after drop_stopped -> None, ConfirmedWithResponse -> Some.
                    let mut sh1 = ScriptedHandle::new();
                    sh1.exhausted_statuses.push_back(HttpStopStatus::StillRunning);
                    sh1.exhausted_statuses.push_back(HttpStopStatus::Inconclusive);
                    sh1.exhausted_statuses.push_back(HttpStopStatus::ConfirmedStopped);
                    let mut stop1 = UnconfirmedHttpStop::after_failed_exchange(
                        &TransportError::IoFailed("io".to_owned()),
                        LastStop::new(Some(BoxedSpawnedHttpRequest::new(Box::new(sh1)))),
                        lim.live_deadline,
                        None,
                        &clock,
                    );
                    prop_assert_eq!(stop1.poll_confirmed(job_id).map(|done| done.report), None);
                    prop_assert_eq!(stop1.poll_confirmed(job_id).map(|done| done.report), None);
                    prop_assert_eq!(
                        stop1.poll_confirmed(job_id).map(|done| done.report),
                        Some(WorkerReport::Failed { job: job_id, reason: FailureKind::TimedOut })
                    );
                    // Polling again after drop_stopped hits handle.as_mut()? None branch!
                    prop_assert_eq!(stop1.poll_confirmed(job_id).map(|done| done.report), None);

                    if let Some(resp) = http_resp(200, &open_responses_ok_json(outcome, false, false)) {
                        let mut sh2 = ScriptedHandle::new();
                        sh2.exhausted_statuses.push_back(HttpStopStatus::ConfirmedWithResponse(resp.clone()));
                        let future_dl = clock.now().saturating_add_millis(60_000);
                        let mut stop2 = UnconfirmedHttpStop::after_failed_exchange(
                            &TransportError::IoFailed("io".to_owned()),
                            LastStop::new(Some(BoxedSpawnedHttpRequest::new(Box::new(sh2)))),
                            future_dl,
                            None,
                            &clock,
                        );
                        prop_assert_eq!(
                            stop2.poll_confirmed(job_id).map(|done| done.report),
                            Some(WorkerReport::Failed { job: job_id, reason: FailureKind::CapabilityError })
                        );

                        // HttpStopReason::stopped_run, into_confirmed_completion, merge_cancel, complete_stopped_exchange!
                        if let (Ok(e1), Ok(e2)) = (EventId::try_new(1, 1), EventId::try_new(1, 2)) {
                            let mut r_c = HttpStopReason::Cancelled(CancelSignal::Requested(e1));
                            r_c.merge_cancel(CancelSignal::Requested(e2));
                            prop_assert!(matches!(r_c.stopped_run(Some(&resp)), StoppedRun::Finished(_)));
                            prop_assert!(matches!(r_c.stopped_run(None), StoppedRun::Cancelled(_)));
                            drop(r_c.into_confirmed_completion(job_id));
                            drop(HttpStopReason::Cancelled(CancelSignal::FenceRetired).into_confirmed_completion(job_id));
                            let mut r_to = HttpStopReason::TimedOut;
                            r_to.merge_cancel(CancelSignal::FenceRetired);
                            prop_assert!(matches!(r_to.stopped_run(Some(&resp)), StoppedRun::Failed(_)));
                            drop(r_to.into_confirmed_completion(job_id));
                            let mut r_pf = HttpStopReason::PollFailure(FailureKind::CapabilityError);
                            r_pf.merge_cancel(CancelSignal::FenceRetired);
                            prop_assert!(matches!(r_pf.stopped_run(None), StoppedRun::Failed(_)));
                            drop(r_pf.into_confirmed_completion(job_id));
                            let timed = complete_stopped_exchange(job_id, StoppedRun::Finished(&resp), true, &or_nonstream);
                            prop_assert_eq!(timed.report, WorkerReport::Failed { job: job_id, reason: FailureKind::TimedOut });
                        }
                    }
                }

                // HttpReportLatch direct edge paths!
                let mut latch = HttpReportLatch::new();
                latch.register_job(job_id);
                latch.restore_cursor(job_id, JobReportCursor::Next(JobReportSeq::const_new::<1>()));
                prop_assert_eq!(latch.take_unacked(), None);
                latch.acknowledge(job_id);
                drop(latch.latch_next(WorkerReport::Started { job: job_id }));
                prop_assert_eq!(latch.unacked_job(), Some(job_id));
                prop_assert!(latch.peek_unacked().is_some());
                prop_assert!(latch.peek_unacked_seq().is_some());
                prop_assert!(latch.peek_unacked_sequenced().is_some());
                latch.acknowledge(JobId::const_new::<99>());
                prop_assert!(latch.peek_unacked().is_some());
                latch.acknowledge(job_id);
                prop_assert_eq!(latch.peek_unacked(), None);
                drop(latch.consume_next(WorkerReport::Failed { job: job_id, reason: FailureKind::Cancelled }));
            }
        }

        #[test]
        fn sync_worker_ports_for_both_providers_exercise_full_lifecycle_and_contracts(
            outcome in 1u16..=8,
            sid_raw in 1u64..=100,
        ) {
            let setup = (
                EndpointUrl::try_new("https://api.example.com/v1".to_owned()),
                ModelName::try_new("gpt-5.4".to_owned()),
                SessionId::try_from_u64(sid_raw),
                EventId::try_new(1, 1),
                PatternId::try_new("pat_1".to_owned()),
                Context::try_new(vec!["k".to_owned()]),
            );
            prop_assert!(
                matches!(setup, (Ok(_), Ok(_), Some(_), Ok(_), Ok(_), Ok(_))),
                "sync worker test setup must succeed"
            );
            if let (Ok(url), Ok(model), Some(sid), Ok(ev1), Ok(pat_id), Ok(other_ctx)) = setup {
                let pricing = TokenPricing::new(
                    MicrosPerMillionTokens::const_new::<100>(),
                    MicrosPerMillionTokens::const_new::<50>(),
                    MicrosPerMillionTokens::const_new::<200>(),
                );
                let or_cfg = OpenResponsesConfig::new(url.clone(), model.clone()).with_pricing(pricing);
                let gem_cfg = GeminiConfig::new(url.clone(), model.clone()).with_pricing(pricing);
                let binding = SessionBinding::new(sid, SessionOriginDigest::from_u128(1));
                let init_ctx = Context::empty();
                let dl_target = JobDeadlineTarget {
                    scope: ROOT_SCOPE_ID,
                    transition: TransitionId::const_new::<1>(),
                    capability: CapabilityId::const_new::<1>(),
                };

                // Also touch OpenResponsesWorkerPort::new + into_ordered once!
                let ordered_sync = OpenResponsesWorkerPort::new(
                    or_cfg.clone(),
                    FakeHttpTransport::new(),
                    Vec::new(),
                )
                .into_ordered();
                prop_assert_eq!(ordered_sync.inner().pending_count(), 0);

                // Helper exercising EVERY WorkerPort<String> method & execute_job branch on one concrete (UnifiedSyncTransport, Arc<ManualClock>, P)!
                let run_sync_suite = |mut port: OpenResponsesWorkerPort<UnifiedSyncTransport, Arc<ManualClock>, OpenResponsesConfig>, clock: Arc<ManualClock>| {
                    let _ = port.clock();
                    let _ = port.config();
                    let _ = port.transport();
                    let _ = port.transport_mut();
                    let _ = port.catalog_ids();
                    port.set_catalog_ids(vec![pat_id.clone()]);
                    let _ = port.pending_count();
                    let _ = port.last_usage();
                    let _ = port.total_usage();
                    let _ = port.last_cost();
                    let _ = port.total_cost();
                    let _ = port.last_tool_calls();

                    assert!(port.session_initial_context().is_none());
                    assert!(port.verify_session_binding(binding).is_ok());
                    assert!(port.verify_session_binding_with_context(binding, &init_ctx).is_ok());
                    assert!(port.bind_session_with_context(binding, &init_ctx).is_ok());
                    assert!(port.session_initial_context().is_some());
                    assert!(port.verify_session_binding_with_context(binding, &other_ctx).is_err());
                    assert!(port.bind_session(binding).is_ok());
                    assert!(port.session_binding().is_some());
                    assert!(port.next_job_deadline(dl_target).is_some());
                    assert!(port.current_epoch_millis().is_some());

                    let j1 = JobId::const_new::<1>();
                    let j2 = JobId::const_new::<2>();
                    let j3 = JobId::const_new::<3>();
                    let j4 = JobId::const_new::<4>();
                    let j5 = JobId::const_new::<5>();
                    let j6 = JobId::const_new::<6>();
                    let j7 = JobId::const_new::<7>();
                    let j8 = JobId::const_new::<8>();

                    let d1 = make_job(j1, Some(EpochMillis::from_millis(60_000)));
                    drop(port.producer_provenance(&d1));
                    port.deliver_steering_guidance(j1, &[]);
                    assert_eq!(port.dispatch(d1), Ok(()));
                    // Sequenced / durable / unacknowledged / cursor / poll_report taking unacked!
                    let seq1 = port.poll_sequenced_report();
                    assert!(seq1.is_some());
                    assert!(port.unacknowledged_report().is_some());
                    assert!(port.unacknowledged_report_seq().is_some());
                    assert_eq!(port.poll_durable_report(), Some(WorkerReport::Started { job: j1 }));
                    assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: j1 }));
                    assert!(port.poll_report().is_some());
                    port.acknowledge_report(j1);
                    port.restore_job_report_cursor(j1, JobReportCursor::Next(JobReportSeq::const_new::<1>()));

                    // j2: Ok(None) -> CapabilityError! Also inspect job_ownership while j2 is queued in pending!
                    assert_eq!(port.dispatch(make_job(j2, None)), Ok(()));
                    assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: j2 }));
                    assert_eq!(port.job_ownership(j2), WorkerJobOwnership::Owned);
                    assert_eq!(port.poll_report(), Some(WorkerReport::Failed { job: j2, reason: FailureKind::CapabilityError }));

                    // j3: past deadline -> TimedOut without hitting transport!
                    assert_eq!(port.dispatch(make_job(j3, Some(EpochMillis::from_millis(0)))), Ok(()));
                    assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: j3 }));
                    assert_eq!(port.poll_report(), Some(WorkerReport::Failed { job: j3, reason: FailureKind::TimedOut }));

                    // j4: confirmed transport error -> mapped FailureKind!
                    assert_eq!(port.dispatch(make_job(j4, None)), Ok(()));
                    assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: j4 }));
                    assert_eq!(port.poll_report(), Some(WorkerReport::Failed { job: j4, reason: FailureKind::CapabilityError }));

                    // j5: unconfirmed transport error -> retained until confirmed!
                    assert_eq!(port.dispatch(make_job(j5, None)), Ok(()));
                    assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: j5 }));
                    assert_eq!(port.poll_report(), None);
                    assert_eq!(port.job_ownership(j5), WorkerJobOwnership::Owned);
                    port.send_cancel(j5, CancelSignal::FenceRetired);
                    assert_eq!(port.retention_state(), WorkerRetentionState::RetainingWork);
                    assert_eq!(port.poll_report(), None);
                    assert_eq!(port.poll_report(), Some(WorkerReport::Failed { job: j5, reason: FailureKind::CapabilityError }));

                    // j6: pre-execution cancel Requested + merge Requested + non-matching cancel!
                    assert_eq!(port.dispatch(make_job(j6, None)), Ok(()));
                    assert_eq!(port.dispatch(make_job(j7, None)), Ok(()));
                    port.send_cancel(j6, CancelSignal::Requested(ev1));
                    port.send_cancel(j6, CancelSignal::Requested(ev1));
                    port.send_cancel(j7, CancelSignal::FenceRetired);
                    port.send_cancel(JobId::const_new::<99>(), CancelSignal::FenceRetired);
                    assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: j6 }));
                    assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: j7 }));
                    assert_eq!(port.poll_report(), Some(WorkerReport::CancelAcknowledged { job: j6, cancel_event: ev1 }));
                    assert_eq!(port.poll_report(), Some(WorkerReport::Failed { job: j6, reason: FailureKind::Cancelled }));
                    assert_eq!(port.poll_report(), Some(WorkerReport::Failed { job: j7, reason: FailureKind::Cancelled }));

                    // j8: response arrives after deadline expires -> TimedOut!
                    let now_e = clock.now_epoch_millis().as_millis();
                    assert_eq!(port.dispatch(make_job(j8, Some(EpochMillis::from_millis(now_e + 5_000)))), Ok(()));
                    assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: j8 }));
                    assert_eq!(port.poll_report(), Some(WorkerReport::Failed { job: j8, reason: FailureKind::TimedOut }));
                    assert_eq!(port.poll_report(), None);
                    assert_eq!(port.poll_durable_report(), None);
                };

                let clock1 = Arc::new(ManualClock::at_epoch(MonotonicInstant::ZERO, EpochMillis::from_millis(10_000)));
                let mut u_h = ScriptedHandle::new();
                u_h.exhausted_statuses.push_back(HttpStopStatus::StillRunning);
                u_h.exhausted_statuses.push_back(HttpStopStatus::ConfirmedStopped);
                let mut t1 = UnifiedSyncTransport {
                    steps: VecDeque::new(),
                    max_timeout: Some(TimeoutSecs::const_new::<30>()),
                    clock: Arc::clone(&clock1),
                };
                if let Some(ok_r) = http_resp(200, &open_responses_ok_json(outcome, true, true)) {
                    t1.steps.push_back(SyncStep::Resp(Some(ok_r.clone()), None));
                    t1.steps.push_back(SyncStep::Resp(None, None));
                    t1.steps.push_back(SyncStep::ConfirmedErr(TransportError::IoFailed("e".to_owned())));
                    t1.steps.push_back(SyncStep::UnconfirmedErr(TransportError::IoFailed("u".to_owned()), u_h));
                    t1.steps.push_back(SyncStep::Resp(Some(ok_r), Some(10_000)));
                }
                let port1 = OpenResponsesWorkerPort::with_clock(or_cfg, t1, Arc::clone(&clock1), Vec::new());
                run_sync_suite(port1, clock1);

                // Also exercise execute_job request Err(reason) branch on bad endpoint URL!
                let long_url_raw = format!("https://a.co/{}", "a".repeat(2048 - 13));
                if let Ok(long_url) = EndpointUrl::try_new(long_url_raw) {
                    let clock_bad = Arc::new(ManualClock::new());
                    let mut p_bad = OpenResponsesWorkerPort::with_clock(
                        OpenResponsesConfig::new(long_url, model.clone()),
                        UnifiedSyncTransport { steps: VecDeque::new(), max_timeout: None, clock: Arc::clone(&clock_bad) },
                        clock_bad,
                        Vec::new(),
                    );
                    let jb = JobId::const_new::<10>();
                    prop_assert_eq!(p_bad.dispatch(make_job(jb, None)), Ok(()));
                    prop_assert_eq!(p_bad.poll_report(), Some(WorkerReport::Started { job: jb }));
                    prop_assert_eq!(
                        p_bad.poll_report(),
                        Some(WorkerReport::Failed { job: jb, reason: FailureKind::CapabilityError })
                    );
                }

                // GeminiWorkerPort: exercise EVERY WorkerPort<String> method on GeminiConfig!
                let clock_g = Arc::new(ManualClock::at_epoch(MonotonicInstant::ZERO, EpochMillis::from_millis(10_000)));
                let mut tg = UnifiedSyncTransport {
                    steps: VecDeque::new(),
                    max_timeout: None,
                    clock: Arc::clone(&clock_g),
                };
                if let Some(ok_g) = http_resp(200, &gemini_ok_json(outcome, true)) {
                    tg.steps.push_back(SyncStep::Resp(Some(ok_g), None));
                }
                let mut gport: GeminiWorkerPort<UnifiedSyncTransport, Arc<ManualClock>> =
                    OpenResponsesWorkerPort::with_clock(gem_cfg, tg, clock_g, Vec::new());
                prop_assert!(gport.verify_session_binding(binding).is_ok());
                prop_assert!(gport.bind_session(binding).is_ok());
                prop_assert_eq!(gport.session_binding(), Some(binding));
                prop_assert!(gport.session_initial_context().is_none());
                prop_assert!(gport.verify_session_binding_with_context(binding, &init_ctx).is_ok());
                prop_assert!(gport.bind_session_with_context(binding, &init_ctx).is_ok());
                prop_assert!(gport.next_job_deadline(dl_target).is_some());
                prop_assert!(gport.current_epoch_millis().is_some());
                let jg1 = JobId::const_new::<1>();
                let jg2 = JobId::const_new::<2>();
                let dg1 = make_job(jg1, None);
                drop(gport.producer_provenance(&dg1));
                gport.deliver_steering_guidance(jg1, &[]);
                prop_assert_eq!(gport.dispatch(dg1), Ok(()));
                prop_assert!(gport.poll_sequenced_report().is_some());
                prop_assert!(gport.unacknowledged_report().is_some());
                prop_assert!(gport.unacknowledged_report_seq().is_some());
                prop_assert_eq!(gport.poll_durable_report(), Some(WorkerReport::Started { job: jg1 }));
                gport.acknowledge_report(jg1);
                prop_assert!(
                    matches!(gport.poll_report(), Some(WorkerReport::Succeeded { .. })),
                    "gemini sync port succeeded"
                );
                prop_assert_eq!(gport.job_ownership(jg1), WorkerJobOwnership::Unknown);
                prop_assert_eq!(gport.retention_state(), WorkerRetentionState::Clean);
                gport.restore_job_report_cursor(jg1, JobReportCursor::Next(JobReportSeq::const_new::<1>()));
                prop_assert_eq!(gport.dispatch(make_job(jg2, None)), Ok(()));
                gport.send_cancel(jg2, CancelSignal::FenceRetired);
                prop_assert_eq!(gport.poll_report(), Some(WorkerReport::Started { job: jg2 }));
                prop_assert_eq!(gport.poll_report(), Some(WorkerReport::Failed { job: jg2, reason: FailureKind::Cancelled }));
            }
        }

        #[test]
        fn concurrent_worker_ports_exercise_all_live_stopping_unconfirmed_and_provider_paths(
            outcome in 1u16..=8,
            sid_raw in 1u64..=100,
        ) {
            let setup = (
                EndpointUrl::try_new("https://api.example.com/v1".to_owned()),
                ModelName::try_new("gpt-5.4".to_owned()),
                SessionId::try_from_u64(sid_raw),
                EventId::try_new(1, 1),
                PatternId::try_new("pat_1".to_owned()),
            );
            prop_assert!(
                matches!(setup, (Ok(_), Ok(_), Some(_), Ok(_), Ok(_))),
                "concurrent worker test setup must succeed"
            );
            if let (Ok(url), Ok(model), Some(sid), Ok(ev1), Ok(pat_id)) = setup {
                let pricing = TokenPricing::new(
                    MicrosPerMillionTokens::const_new::<100>(),
                    MicrosPerMillionTokens::const_new::<50>(),
                    MicrosPerMillionTokens::const_new::<200>(),
                );
                let or_cfg = OpenResponsesConfig::new(url.clone(), model.clone()).with_pricing(pricing);
                let gem_cfg = GeminiConfig::new(url.clone(), model.clone()).with_pricing(pricing);
                let binding = SessionBinding::new(sid, SessionOriginDigest::from_u128(2));
                let init_ctx = Context::empty();
                let dl_target = JobDeadlineTarget {
                    scope: ROOT_SCOPE_ID,
                    transition: TransitionId::const_new::<1>(),
                    capability: CapabilityId::const_new::<1>(),
                };
                let ok_or = http_resp(200, &open_responses_ok_json(outcome, true, false));
                let ok_gem = http_resp(200, &gemini_ok_json(outcome, true));
                if let (Some(ok_or), Some(ok_gem)) = (ok_or, ok_gem) {
                    // Touch ConcurrentOpenResponsesWorkerPort::new + into_ordered once!
                    let ord_c = ConcurrentOpenResponsesWorkerPort::new(
                        or_cfg.clone(),
                        UnifiedSpawner { steps: VecDeque::new(), max_timeout: None },
                        Vec::new(),
                    )
                    .into_ordered();
                    prop_assert_eq!(ord_c.inner().in_flight_count(), 0);

                    let clock = Arc::new(ManualClock::at_epoch(MonotonicInstant::ZERO, EpochMillis::from_millis(10_000)));
                    let mut sp = UnifiedSpawner {
                        steps: VecDeque::new(),
                        max_timeout: Some(TimeoutSecs::const_new::<30>()),
                    };

                    // Build scripted handles covering EVERY LiveExchange + ConcurrentOpenResponsesWorkerPort path!
                    // H1: Ok(None) then Ok(Some(ok_or)) -> normal completion!
                    let mut h1 = ScriptedHandle::new();
                    h1.polls.push_back(Ok(None));
                    h1.polls.push_back(Ok(Some(ok_or.clone())));
                    sp.steps.push_back(SpawnStep::Live(h1));

                    // H2: spawn confirmed error!
                    sp.steps.push_back(SpawnStep::ConfirmedErr(TransportError::IoFailed("spawn".to_owned())));

                    // H3: spawn unconfirmed error with stop handle (StillRunning -> ConfirmedStopped)!
                    let mut h3_stop = ScriptedHandle::new();
                    h3_stop.exhausted_statuses.push_back(HttpStopStatus::StillRunning);
                    h3_stop.exhausted_statuses.push_back(HttpStopStatus::ConfirmedStopped);
                    sp.steps.push_back(SpawnStep::UnconfirmedErr(TransportError::IoFailed("init".to_owned()), h3_stop));

                    // H4: Running -> send_cancel immediate Ok(None) with Requested!
                    let mut h4 = ScriptedHandle::new();
                    h4.cancels.push_back(Ok(()));
                    h4.stop_statuses.push_back(HttpStopStatus::ConfirmedStopped);
                    sp.steps.push_back(SpawnStep::Live(h4));

                    // H5: Running -> send_cancel immediate Ok(Some(ok_or)) (cancel_and_take_response ConfirmedWithResponse)!
                    let mut h5 = ScriptedHandle::new();
                    h5.cancels.push_back(Ok(()));
                    h5.stop_statuses.push_back(HttpStopStatus::ConfirmedWithResponse(ok_or.clone()));
                    sp.steps.push_back(SpawnStep::Live(h5));

                    // H6: Running -> send_cancel fails -> Stopping(Cancelled) -> second send_cancel succeeds!
                    let mut h6 = ScriptedHandle::new();
                    h6.cancels.push_back(Err(TransportError::IoFailed("c1".to_owned())));
                    h6.cancels.push_back(Ok(()));
                    h6.stop_statuses.push_back(HttpStopStatus::ConfirmedStopped);
                    sp.steps.push_back(SpawnStep::Live(h6));

                    // H7: Running -> send_cancel fails x17 -> Stopping -> UnconfirmedStop -> send_cancel merges -> poll_unconfirmed_stop StillRunning, Inconclusive, ConfirmedWithResponse!
                    let mut h7 = ScriptedHandle::new();
                    for _ in 0..17 {
                        h7.cancels.push_back(Err(TransportError::IoFailed("c".to_owned())));
                    }
                    h7.exhausted_statuses.push_back(HttpStopStatus::StillRunning);
                    h7.exhausted_statuses.push_back(HttpStopStatus::Inconclusive);
                    h7.exhausted_statuses.push_back(HttpStopStatus::ConfirmedWithResponse(ok_or.clone()));
                    sp.steps.push_back(SpawnStep::Live(h7));

                    // H8: Running -> poll_running expired + cancel Ok -> TimedOut!
                    let mut h8 = ScriptedHandle::new();
                    h8.cancels.push_back(Ok(()));
                    sp.steps.push_back(SpawnStep::Live(h8));

                    // H9: Running -> poll_running expired + cancel Err -> Stopping(TimedOut) -> send_cancel ignored -> poll_stopping ConfirmedStopped!
                    let mut h9 = ScriptedHandle::new();
                    h9.cancels.push_back(Err(TransportError::IoFailed("e1".to_owned())));
                    h9.cancels.push_back(Err(TransportError::IoFailed("e2".to_owned())));
                    h9.stop_statuses.push_back(HttpStopStatus::ConfirmedStopped);
                    sp.steps.push_back(SpawnStep::Live(h9));

                    // H10: Running -> poll_running try_poll Err(IoFailed) + cancel Ok -> Failed(CapabilityError)!
                    let mut h10 = ScriptedHandle::new();
                    h10.polls.push_back(Err(TransportError::IoFailed("poll".to_owned())));
                    h10.cancels.push_back(Ok(()));
                    sp.steps.push_back(SpawnStep::Live(h10));

                    // H11: Running -> poll_running try_poll Err(TimedOut) + cancel Err -> Stopping(TimedOut) -> poll_stopping cancel_and_take_response Ok!
                    let mut h11 = ScriptedHandle::new();
                    h11.polls.push_back(Err(TransportError::TimedOut("to".to_owned())));
                    h11.cancels.push_back(Err(TransportError::IoFailed("c".to_owned())));
                    h11.cancels.push_back(Ok(()));
                    h11.stop_statuses.push_back(HttpStopStatus::ConfirmedStopped);
                    sp.steps.push_back(SpawnStep::Live(h11));

                    // H12: Running -> poll_running try_poll Err(IoFailed) + cancel Err -> Stopping(PollFailure) -> poll_stopping ConfirmedWithResponse!
                    let mut h12 = ScriptedHandle::new();
                    h12.polls.push_back(Err(TransportError::IoFailed("pf".to_owned())));
                    h12.cancels.push_back(Err(TransportError::IoFailed("c1".to_owned())));
                    h12.cancels.push_back(Err(TransportError::IoFailed("c2".to_owned())));
                    h12.stop_statuses.push_back(HttpStopStatus::ConfirmedWithResponse(ok_or.clone()));
                    sp.steps.push_back(SpawnStep::Live(h12));

                    // H13: Stopping -> poll_stopping exhausts 16 attempts -> UnconfirmedStop -> poll_unconfirmed_stop ConfirmedStopped!
                    let mut h13 = ScriptedHandle::new();
                    for _ in 0..17 {
                        h13.cancels.push_back(Err(TransportError::IoFailed("c".to_owned())));
                    }
                    for _ in 0..16 {
                        h13.stop_statuses.push_back(HttpStopStatus::StillRunning);
                    }
                    h13.exhausted_statuses.push_back(HttpStopStatus::ConfirmedStopped);
                    sp.steps.push_back(SpawnStep::Live(h13));

                    let mut interrupted = ScriptedHandle::new();
                    interrupted.stop_statuses.push_back(HttpStopStatus::ConfirmedWithResponse(ok_or));
                    sp.steps.push_back(SpawnStep::Live(interrupted));

                    let mut port = ConcurrentOpenResponsesWorkerPort::with_clock(
                        or_cfg,
                        sp,
                        Arc::clone(&clock),
                        Vec::new(),
                    );
                    let _ = port.clock();
                    let _ = port.config();
                    let _ = port.spawner();
                    let _ = port.spawner_mut();
                    let _ = port.catalog_ids();
                    port.set_catalog_ids(vec![pat_id]);
                    let _ = port.in_flight_count();
                    let _ = port.last_usage();
                    let _ = port.total_usage();
                    let _ = port.last_cost();
                    let _ = port.total_cost();
                    let _ = port.last_tool_calls();

                    prop_assert!(port.verify_session_binding(binding).is_ok());
                    prop_assert!(port.bind_session(binding).is_ok());
                    prop_assert_eq!(port.session_binding(), Some(binding));
                    prop_assert!(port.session_initial_context().is_none());
                    prop_assert!(port.verify_session_binding_with_context(binding, &init_ctx).is_ok());
                    prop_assert!(port.bind_session_with_context(binding, &init_ctx).is_ok());
                    prop_assert!(port.next_job_deadline(dl_target).is_some());
                    prop_assert!(port.current_epoch_millis().is_some());

                    // Unknown cancel is no-op.
                    port.send_cancel(JobId::const_new::<999>(), CancelSignal::FenceRetired);

                    // Past-deadline dispatch -> queues Failed(TimedOut) immediately without spawning.
                    let j_past = JobId::const_new::<100>();
                    prop_assert_eq!(port.dispatch(make_job(j_past, Some(EpochMillis::from_millis(0)))), Ok(()));
                    prop_assert_eq!(port.poll_report(), Some(WorkerReport::Failed { job: j_past, reason: FailureKind::TimedOut }));

                    // H1: dispatch + duplicate dispatch rejected + sequenced/durable/unack + completion!
                    let j1 = JobId::const_new::<1>();
                    let d1 = make_job(j1, None);
                    drop(port.producer_provenance(&d1));
                    port.deliver_steering_guidance(j1, &[]);
                    prop_assert_eq!(port.dispatch(d1.clone()), Ok(()));
                    prop_assert!(matches!(port.dispatch(d1), Err(WorkerError::DispatchRejected(_))));
                    prop_assert!(port.poll_sequenced_report().is_some());
                    prop_assert!(port.unacknowledged_report().is_some());
                    prop_assert!(port.unacknowledged_report_seq().is_some());
                    prop_assert_eq!(port.poll_durable_report(), Some(WorkerReport::Started { job: j1 }));
                    prop_assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: j1 }));
                    prop_assert_eq!(port.poll_report(), None);
                    prop_assert!(
                        matches!(port.poll_report(), Some(WorkerReport::Succeeded { .. })),
                        "h1 must succeed"
                    );
                    port.acknowledge_report(j1);
                    port.restore_job_report_cursor(j1, JobReportCursor::Next(JobReportSeq::const_new::<1>()));

                    // H2: confirmed spawn err!
                    let j2 = JobId::const_new::<2>();
                    prop_assert_eq!(port.dispatch(make_job(j2, None)), Ok(()));
                    prop_assert_eq!(port.poll_report(), Some(WorkerReport::Failed { job: j2, reason: FailureKind::CapabilityError }));

                    // H3: unconfirmed init stop + send_cancel on UnconfirmedInitStop ignored + poll confirms!
                    let j3 = JobId::const_new::<3>();
                    prop_assert_eq!(port.dispatch(make_job(j3, None)), Ok(()));
                    port.send_cancel(j3, CancelSignal::FenceRetired);
                    prop_assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: j3 }));
                    prop_assert_eq!(port.poll_report(), None);
                    prop_assert_eq!(port.poll_report(), Some(WorkerReport::Failed { job: j3, reason: FailureKind::CapabilityError }));

                    // H4: Running -> send_cancel immediate Ok(None)!
                    let j4 = JobId::const_new::<4>();
                    prop_assert_eq!(port.dispatch(make_job(j4, None)), Ok(()));
                    prop_assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: j4 }));
                    port.send_cancel(j4, CancelSignal::Requested(ev1));
                    prop_assert_eq!(port.poll_report(), Some(WorkerReport::CancelAcknowledged { job: j4, cancel_event: ev1 }));
                    prop_assert_eq!(port.poll_report(), Some(WorkerReport::Failed { job: j4, reason: FailureKind::Cancelled }));

                    // H5: Running -> send_cancel immediate Ok(Some(ok_or)) -> Succeeded!
                    let j5 = JobId::const_new::<5>();
                    prop_assert_eq!(port.dispatch(make_job(j5, None)), Ok(()));
                    prop_assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: j5 }));
                    port.send_cancel(j5, CancelSignal::FenceRetired);
                    prop_assert!(
                        matches!(port.poll_report(), Some(WorkerReport::Succeeded { .. })),
                        "h5 cancel with late response must succeed"
                    );

                    // H6: Running -> send_cancel fails -> second send_cancel succeeds!
                    let j6 = JobId::const_new::<6>();
                    prop_assert_eq!(port.dispatch(make_job(j6, None)), Ok(()));
                    prop_assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: j6 }));
                    port.send_cancel(j6, CancelSignal::FenceRetired);
                    port.send_cancel(j6, CancelSignal::Requested(ev1));
                    prop_assert_eq!(port.poll_report(), Some(WorkerReport::CancelAcknowledged { job: j6, cancel_event: ev1 }));
                    prop_assert_eq!(port.poll_report(), Some(WorkerReport::Failed { job: j6, reason: FailureKind::Cancelled }));

                    // H7: send_cancel x17 -> UnconfirmedStop -> send_cancel merges -> poll_unconfirmed_stop StillRunning, Inconclusive, ConfirmedWithResponse!
                    let j7 = JobId::const_new::<7>();
                    prop_assert_eq!(port.dispatch(make_job(j7, None)), Ok(()));
                    prop_assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: j7 }));
                    for _ in 0..18 {
                        port.send_cancel(j7, CancelSignal::FenceRetired);
                    }
                    prop_assert_eq!(port.poll_report(), None);
                    prop_assert_eq!(port.poll_report(), None);
                    prop_assert!(
                        matches!(port.poll_report(), Some(WorkerReport::Succeeded { .. })),
                        "h7 unconfirmed stop with late response must succeed"
                    );

                    // H8: expired + cancel Ok!
                    let j8 = JobId::const_new::<8>();
                    let cur_e = clock.now_epoch_millis().as_millis();
                    prop_assert_eq!(port.dispatch(make_job(j8, Some(EpochMillis::from_millis(cur_e + 1_000)))), Ok(()));
                    prop_assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: j8 }));
                    let _ = clock.advance_millis(2_000);
                    prop_assert_eq!(port.poll_report(), Some(WorkerReport::Failed { job: j8, reason: FailureKind::TimedOut }));

                    // H9: expired + cancel Err -> Stopping(TimedOut) -> send_cancel ignored -> poll_stopping ConfirmedStopped!
                    let j9 = JobId::const_new::<9>();
                    let cur_e = clock.now_epoch_millis().as_millis();
                    prop_assert_eq!(port.dispatch(make_job(j9, Some(EpochMillis::from_millis(cur_e + 1_000)))), Ok(()));
                    prop_assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: j9 }));
                    let _ = clock.advance_millis(2_000);
                    prop_assert_eq!(port.poll_report(), None);
                    port.send_cancel(j9, CancelSignal::Interrupted);
                    port.send_cancel(j9, CancelSignal::FenceRetired);
                    prop_assert_eq!(port.poll_report(), Some(WorkerReport::Failed { job: j9, reason: FailureKind::TimedOut }));

                    // H10: poll Err(IoFailed) + cancel Ok!
                    let j10 = JobId::const_new::<10>();
                    prop_assert_eq!(port.dispatch(make_job(j10, None)), Ok(()));
                    prop_assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: j10 }));
                    prop_assert_eq!(port.poll_report(), Some(WorkerReport::Failed { job: j10, reason: FailureKind::CapabilityError }));

                    // H11: poll Err(TimedOut) + cancel Err -> Stopping(TimedOut) -> poll_stopping cancel Ok!
                    let j11 = JobId::const_new::<11>();
                    prop_assert_eq!(port.dispatch(make_job(j11, None)), Ok(()));
                    prop_assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: j11 }));
                    prop_assert_eq!(port.poll_report(), None);
                    prop_assert_eq!(port.poll_report(), Some(WorkerReport::Failed { job: j11, reason: FailureKind::TimedOut }));

                    // H12: poll Err(IoFailed) + cancel Err -> Stopping(PollFailure) -> poll_stopping ConfirmedWithResponse -> Failed(CapabilityError)!
                    let j12 = JobId::const_new::<12>();
                    prop_assert_eq!(port.dispatch(make_job(j12, None)), Ok(()));
                    prop_assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: j12 }));
                    prop_assert_eq!(port.poll_report(), None);
                    port.send_cancel(j12, CancelSignal::Interrupted);
                    prop_assert_eq!(port.poll_report(), Some(WorkerReport::Failed { job: j12, reason: FailureKind::CapabilityError }));

                    // H13: Stopping exhausts 16 poll_stopping attempts -> UnconfirmedStop -> ConfirmedStopped with Requested follow-up!
                    let j13 = JobId::const_new::<13>();
                    prop_assert_eq!(port.dispatch(make_job(j13, None)), Ok(()));
                    prop_assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: j13 }));
                    port.send_cancel(j13, CancelSignal::Requested(ev1));
                    for _ in 0..16 {
                        prop_assert_eq!(port.poll_report(), None);
                    }
                    prop_assert_eq!(
                        port.poll_report(),
                        Some(WorkerReport::CancelAcknowledged { job: j13, cancel_event: ev1 })
                    );
                    prop_assert_eq!(port.poll_report(), Some(WorkerReport::Failed { job: j13, reason: FailureKind::Cancelled }));
                    prop_assert_eq!(port.poll_report(), None);

                    let job = JobId::const_new::<14>();
                    prop_assert_eq!(port.dispatch(make_job(job, None)), Ok(()));
                    prop_assert_eq!(port.poll_report(), Some(WorkerReport::Started { job }));
                    port.send_cancel(job, CancelSignal::Interrupted);
                    prop_assert!(matches!(port.poll_report(), Some(WorkerReport::Succeeded { job: id, .. }) if id == job), "completed response");
                    prop_assert_eq!(port.poll_report(), None);

                    // Bad endpoint URL on ConcurrentOpenResponsesWorkerPort (into_request Err)!
                    let long_url_raw = format!("https://a.co/{}", "a".repeat(2048 - 13));
                    if let Ok(long_url) = EndpointUrl::try_new(long_url_raw) {
                        let mut p_bad = ConcurrentOpenResponsesWorkerPort::with_clock(
                            OpenResponsesConfig::new(long_url, model),
                            UnifiedSpawner { steps: VecDeque::new(), max_timeout: None },
                            Arc::clone(&clock),
                            Vec::new(),
                        );
                        let jb = JobId::const_new::<14>();
                        prop_assert_eq!(p_bad.dispatch(make_job(jb, None)), Ok(()));
                        prop_assert_eq!(
                            p_bad.poll_report(),
                            Some(WorkerReport::Failed { job: jb, reason: FailureKind::CapabilityError })
                        );
                    }

                    // ConcurrentGeminiWorkerPort: exercise EVERY WorkerPort<String> method on GeminiConfig!
                    let mut sp_g = UnifiedSpawner { steps: VecDeque::new(), max_timeout: None };
                    let mut hg = ScriptedHandle::new();
                    hg.polls.push_back(Ok(Some(ok_gem)));
                    sp_g.steps.push_back(SpawnStep::Live(hg));
                    let mut gport: ConcurrentGeminiWorkerPort<UnifiedSpawner, Arc<ManualClock>> =
                        ConcurrentOpenResponsesWorkerPort::with_clock(gem_cfg, sp_g, clock, Vec::new());
                    prop_assert!(gport.verify_session_binding(binding).is_ok());
                    prop_assert!(gport.bind_session(binding).is_ok());
                    prop_assert_eq!(gport.session_binding(), Some(binding));
                    prop_assert!(gport.session_initial_context().is_none());
                    prop_assert!(gport.verify_session_binding_with_context(binding, &init_ctx).is_ok());
                    prop_assert!(gport.bind_session_with_context(binding, &init_ctx).is_ok());
                    prop_assert!(gport.next_job_deadline(dl_target).is_some());
                    prop_assert!(gport.current_epoch_millis().is_some());
                    let jg = JobId::const_new::<1>();
                    let dg = make_job(jg, None);
                    drop(gport.producer_provenance(&dg));
                    gport.deliver_steering_guidance(jg, &[]);
                    prop_assert_eq!(gport.dispatch(dg), Ok(()));
                    prop_assert_eq!(gport.job_ownership(jg), WorkerJobOwnership::Owned);
                    prop_assert_eq!(gport.retention_state(), WorkerRetentionState::RetainingWork);
                    prop_assert!(gport.poll_sequenced_report().is_some());
                    prop_assert!(gport.unacknowledged_report().is_some());
                    prop_assert!(gport.unacknowledged_report_seq().is_some());
                    prop_assert_eq!(gport.poll_durable_report(), Some(WorkerReport::Started { job: jg }));
                    gport.acknowledge_report(jg);
                    prop_assert!(
                        matches!(gport.poll_report(), Some(WorkerReport::Succeeded { .. })),
                        "gemini concurrent port succeeded"
                    );
                    gport.send_cancel(jg, CancelSignal::FenceRetired);
                    gport.restore_job_report_cursor(jg, JobReportCursor::Next(JobReportSeq::const_new::<1>()));
                    // Verify mismatch error type is exercised cleanly.
                    let other_binding = SessionBinding::new(sid, SessionOriginDigest::from_u128(999));
                    prop_assert_eq!(
                        gport.bind_session(other_binding),
                        Err(WorkerSessionError::AlreadyBound(binding))
                    );
                }
            }
        }
    }
}
