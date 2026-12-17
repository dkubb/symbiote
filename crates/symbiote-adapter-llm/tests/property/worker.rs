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
