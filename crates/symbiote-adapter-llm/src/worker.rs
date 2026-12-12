//! Anti-Corruption Layer and `WorkerPort` implementation for `OpenResponses` `/responses`.

use std::collections::{BTreeSet, VecDeque};

use symbiote_adapter_cli::{PromptText, parse_provider_response, render_job_prompt};
use symbiote_atlas::PatternId;
use symbiote_kernel::{FailureKind, JobId};
use symbiote_runtime::{DispatchedJob, WorkerError, WorkerPort, WorkerReport};

use crate::config::OpenResponsesConfig;
use crate::gateway::{
    GatewayError, ResponsesResponseDto, build_responses_request, extract_output_text,
};
use crate::transport::{
    HttpBody, HttpHeader, HttpHeaders, HttpRequest, HttpTransport, TransportError,
};

/// [`WorkerPort`] adapter executing atomic `Job`s over an `OpenResponses` `/responses` endpoint.
///
/// Defers HTTP execution until [`WorkerPort::poll_report`] drains the queued
/// `Started` report so pre-execution [`WorkerPort::send_cancel`] calls emit
/// `CancelAcknowledged` and `Failed(Cancelled)` without sending any HTTP request.
#[derive(Debug)]
pub struct OpenResponsesWorkerPort<T> {
    config: OpenResponsesConfig,
    transport: T,
    catalog_ids: Vec<PatternId>,
    pending: VecDeque<DispatchedJob<String>>,
    reports: VecDeque<WorkerReport<String>>,
    cancelled: BTreeSet<JobId>,
}

impl<T> OpenResponsesWorkerPort<T> {
    /// Construct an [`OpenResponsesWorkerPort`] with validated config, transport, and catalog IDs.
    #[must_use]
    pub const fn new(
        config: OpenResponsesConfig,
        transport: T,
        catalog_ids: Vec<PatternId>,
    ) -> Self {
        Self {
            config,
            transport,
            catalog_ids,
            pending: VecDeque::new(),
            reports: VecDeque::new(),
            cancelled: BTreeSet::new(),
        }
    }

    /// Borrow the active [`OpenResponsesConfig`].
    #[inline]
    #[must_use]
    pub const fn config(&self) -> &OpenResponsesConfig {
        &self.config
    }

    /// Borrow the injected [`HttpTransport`].
    #[inline]
    #[must_use]
    pub const fn transport(&self) -> &T {
        &self.transport
    }

    /// Mutably borrow the injected [`HttpTransport`].
    #[inline]
    #[must_use]
    pub const fn transport_mut(&mut self) -> &mut T {
        &mut self.transport
    }

    /// Return the registered `PatternId` list advertised in rendered instructions.
    #[inline]
    #[must_use]
    pub fn catalog_ids(&self) -> &[PatternId] {
        &self.catalog_ids
    }

    /// Replace the advertised `PatternId` list included in subsequent requests.
    pub fn set_catalog_ids(&mut self, catalog_ids: Vec<PatternId>) {
        self.catalog_ids = catalog_ids;
    }

    /// Return the number of dispatched `Job`s still waiting to execute.
    #[inline]
    #[must_use]
    pub fn pending_count(&self) -> usize {
        self.pending.len()
    }
}

impl<T: HttpTransport> OpenResponsesWorkerPort<T> {
    fn execute_job(&mut self, job: &DispatchedJob<String>) -> WorkerReport<String> {
        let Ok(prompt) = PromptText::try_new(render_job_prompt(job, &self.catalog_ids)) else {
            return WorkerReport::Failed {
                job: job.job_id,
                reason: FailureKind::ValidationRejected,
            };
        };
        let Ok(url) = self.config.base_url.responses_url() else {
            return WorkerReport::Failed { job: job.job_id, reason: FailureKind::CapabilityError };
        };
        let request_dto = build_responses_request(&self.config, &prompt);
        let Ok(body) = HttpBody::try_new(request_dto.to_json_value().to_string()) else {
            return WorkerReport::Failed {
                job: job.job_id,
                reason: FailureKind::ValidationRejected,
            };
        };
        let mut raw_headers = vec![HttpHeader::content_type_json()];
        if let Some(token) = &self.config.bearer_token {
            raw_headers.push(HttpHeader::authorization_bearer(token.clone()));
        }
        let headers = HttpHeaders::try_new(raw_headers).unwrap_or_default();
        let request = HttpRequest { url, headers, body, timeout_secs: self.config.timeout_secs };

        let response = match self.transport.post_json(&request) {
            Ok(resp) => resp,
            Err(TransportError::TimedOut(_)) => {
                return WorkerReport::Failed { job: job.job_id, reason: FailureKind::TimedOut };
            }
            Err(
                TransportError::IoFailed(_)
                | TransportError::InvalidResponse(_)
                | TransportError::NoScriptedResponse,
            ) => {
                return WorkerReport::Failed {
                    job: job.job_id,
                    reason: FailureKind::CapabilityError,
                };
            }
        };

        if response.status_code.is_timeout() {
            return WorkerReport::Failed { job: job.job_id, reason: FailureKind::TimedOut };
        }
        if !response.status_code.is_success() {
            return WorkerReport::Failed { job: job.job_id, reason: FailureKind::CapabilityError };
        }

        let Ok(response_dto) = serde_json::from_str::<ResponsesResponseDto>(&response.body) else {
            return WorkerReport::Failed {
                job: job.job_id,
                reason: FailureKind::ValidationRejected,
            };
        };

        let output_text = match extract_output_text(&response_dto) {
            Ok(text) => text,
            Err(GatewayError::ApiError { .. } | GatewayError::IncompleteStatus(_)) => {
                return WorkerReport::Failed {
                    job: job.job_id,
                    reason: FailureKind::CapabilityError,
                };
            }
            Err(GatewayError::Refusal(_) | GatewayError::MissingOutputText) => {
                return WorkerReport::Failed {
                    job: job.job_id,
                    reason: FailureKind::ValidationRejected,
                };
            }
        };

        match parse_provider_response(&output_text) {
            Ok(parsed) => WorkerReport::Succeeded {
                job: job.job_id,
                outcome: parsed.outcome,
                context_delta: parsed.context_delta.items().to_vec(),
                expansion: parsed.expansion,
            },
            Err(_) => {
                WorkerReport::Failed { job: job.job_id, reason: FailureKind::ValidationRejected }
            }
        }
    }
}

impl<T: HttpTransport> WorkerPort<String> for OpenResponsesWorkerPort<T> {
    fn dispatch(&mut self, job: DispatchedJob<String>) -> Result<(), WorkerError> {
        self.reports.push_back(WorkerReport::Started { job: job.job_id });
        self.pending.push_back(job);
        Ok(())
    }

    fn send_cancel(&mut self, job: JobId) {
        let _inserted = self.cancelled.insert(job);
    }

    fn poll_report(&mut self) -> Option<WorkerReport<String>> {
        if let Some(report) = self.reports.pop_front() {
            return Some(report);
        }

        let job = self.pending.pop_front()?;
        if self.cancelled.remove(&job.job_id) {
            self.reports.push_back(WorkerReport::Failed {
                job: job.job_id,
                reason: FailureKind::Cancelled,
            });
            return Some(WorkerReport::CancelAcknowledged { job: job.job_id });
        }

        Some(self.execute_job(&job))
    }
}

#[cfg(test)]
mod tests {
    use core::str::FromStr;

    use serde_json::json;
    use symbiote_atlas::{PatternId, sequence};
    use symbiote_context::{Context, EffectiveInput};
    use symbiote_kernel::{CapabilityId, FailureKind, JobId, ROOT_SCOPE_ID};
    use symbiote_petri::{GuardTag, TransitionId};
    use symbiote_runtime::{DispatchedJob, ExpansionProposal, WorkerPort, WorkerReport};

    use super::OpenResponsesWorkerPort;
    use crate::config::{BearerToken, EndpointUrl, ModelName, OpenResponsesConfig};
    use crate::transport::{
        FakeHttpTransport, HttpHeaderName, HttpHeaderValue, HttpResponse, HttpStatusCode,
        TransportError,
    };

    fn sample_config(with_token: bool) -> Option<OpenResponsesConfig> {
        EndpointUrl::from_str("https://api.example.com/v1/")
            .ok()
            .zip(ModelName::from_str("gpt-5.4").ok())
            .and_then(|(base_url, model)| {
                let cfg = OpenResponsesConfig::new(base_url, model);
                if with_token {
                    BearerToken::from_str("sk-test-token")
                        .ok()
                        .map(|tok| cfg.with_bearer_token(tok))
                } else {
                    Some(cfg)
                }
            })
    }

    fn make_job(
        job_id: JobId,
        capability: CapabilityId,
        items: Vec<&str>,
    ) -> DispatchedJob<String> {
        let ctx = Context::try_new(items.into_iter().map(ToOwned::to_owned).collect())
            .unwrap_or_default();
        DispatchedJob {
            job_id,
            scope: ROOT_SCOPE_ID,
            transition: TransitionId::const_new::<1>(),
            input: EffectiveInput::new(capability, ctx),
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

        #[test]
        fn exposes_accessors_and_updates_catalog_ids() {
            let checked = sample_config(false)
                .zip(PatternId::try_new("core/expand".to_owned()).ok())
                .map(|(cfg, pid)| {
                    let mut port =
                        OpenResponsesWorkerPort::new(cfg, FakeHttpTransport::new(), Vec::new());
                    assert_eq!(port.config().model.as_str(), "gpt-5.4");
                    assert_eq!(port.transport().remaining(), 0);
                    port.transport_mut().push_json_ok("{}");
                    assert_eq!(port.transport().remaining(), 1);
                    assert_eq!(port.catalog_ids(), &[]);
                    assert_eq!(port.pending_count(), 0);

                    port.set_catalog_ids(vec![pid.clone()]);
                    assert_eq!(port.catalog_ids(), &[pid]);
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
                        transport.push_json_ok(completed_envelope(&provider_payload.to_string()));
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
                    transport.push_response(HttpResponse {
                        status_code: HttpStatusCode::REQUEST_TIMEOUT,
                        body: "timeout".to_owned(),
                    });
                    // Job 4: HTTP 429 -> CapabilityError.
                    transport.push_response(HttpResponse {
                        status_code: HttpStatusCode::const_new::<429>(),
                        body: "rate limited".to_owned(),
                    });
                    // Job 5: HTTP 500 -> CapabilityError.
                    transport.push_response(HttpResponse {
                        status_code: HttpStatusCode::const_new::<500>(),
                        body: "server error".to_owned(),
                    });
                    // Job 6: HTTP 200 non-JSON body -> ValidationRejected.
                    transport.push_json_ok("not-json");
                    // Job 7: HTTP 200 API error object -> CapabilityError.
                    transport.push_json_ok(
                        json!({
                            "id": "r7",
                            "status": "failed",
                            "error": {"code": "overloaded", "message": "busy"}
                        })
                        .to_string(),
                    );
                    // Job 8: HTTP 200 refusal content part -> ValidationRejected.
                    transport.push_json_ok(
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
                    transport
                        .push_json_ok(completed_envelope(r#"{"outcome":0,"context_delta":[]}"#));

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
                    assert_eq!(port.transport().recorded().len(), 9);
                });
                assert_eq!(checked, Some(()));
            }

            #[test]
            fn pre_execution_cancel_emits_cancel_acknowledged_and_failed_without_http_call() {
                let checked = sample_config(false).map(|cfg| {
                    let mut transport = FakeHttpTransport::new();
                    transport
                        .push_json_ok(completed_envelope(r#"{"outcome":1,"context_delta":[]}"#));
                    let mut port = OpenResponsesWorkerPort::new(cfg, transport, Vec::new());

                    let job_id = JobId::const_new::<11>();
                    assert_eq!(
                        port.dispatch(make_job(job_id, CapabilityId::const_new::<1>(), vec![])),
                        Ok(())
                    );
                    port.send_cancel(job_id);

                    assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: job_id }));
                    assert_eq!(
                        port.poll_report(),
                        Some(WorkerReport::CancelAcknowledged { job: job_id })
                    );
                    assert_eq!(
                        port.poll_report(),
                        Some(WorkerReport::Failed { job: job_id, reason: FailureKind::Cancelled })
                    );
                    assert_eq!(port.poll_report(), None);
                    assert_eq!(port.transport().recorded(), []);
                    assert_eq!(port.transport().remaining(), 1);
                });
                assert_eq!(checked, Some(()));
            }
        }
    }
}

#[cfg(test)]
mod proptests {
    use proptest::prelude::*;
    use serde_json::json;
    use symbiote_context::{Context, EffectiveInput};
    use symbiote_kernel::{CapabilityId, FailureKind, JobId, ROOT_SCOPE_ID};
    use symbiote_petri::TransitionId;
    use symbiote_runtime::{DispatchedJob, WorkerPort, WorkerReport};

    use super::OpenResponsesWorkerPort;
    use crate::config::{EndpointUrl, ModelName, OpenResponsesConfig};
    use crate::transport::{FakeHttpTransport, HttpResponse, HttpStatusCode};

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
                    transport.push_json_ok(body);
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
                    };
                    prop_assert_eq!(port.dispatch(job), Ok(()));
                    prop_assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: job_id }));

                    let second = port.poll_report();
                    if valid {
                        let matched = matches!(
                            second,
                            Some(WorkerReport::Succeeded { outcome, .. })
                                if outcome.into_inner() == raw_outcome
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
                raw_status in prop_oneof![300u16..=599],
            ) {
                if let (Ok(url), Ok(model), Ok(status_code)) = (
                    EndpointUrl::try_new("https://api.example.com/v1".to_owned()),
                    ModelName::try_new("gpt-5.4".to_owned()),
                    HttpStatusCode::try_new(raw_status),
                ) {
                    let mut transport = FakeHttpTransport::new();
                    transport.push_response(HttpResponse {
                        status_code,
                        body: "error".to_owned(),
                    });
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
                    };
                    prop_assert_eq!(port.dispatch(job), Ok(()));
                    prop_assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: job_id }));
                    let expected_reason = if status_code.is_timeout() {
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
        }
    }
}
