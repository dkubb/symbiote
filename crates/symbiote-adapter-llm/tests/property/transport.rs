use core::num::NonZeroU16;
use core::str::FromStr;

use proptest::prelude::*;
use symbiote_adapter_cli::FakeProcessRunner;

use super::{
    CurlHttpTransport, FakeHttpTransport, HttpBody, HttpHeader, HttpHeaders, HttpRequest,
    HttpResponse, HttpResponseBody, HttpStatusCode, HttpTransport, TransportError,
};
use crate::config::{BearerToken, EndpointUrl, TimeoutSecs};

mod http_status_code {
    use super::*;

    proptest! {
        #[test]
        fn try_new_and_classification_match_http_ranges(raw in any::<u16>()) {
            let parsed = NonZeroU16::new(raw).and_then(|nz| HttpStatusCode::try_new(nz).ok());
            prop_assert_eq!(parsed.is_some(), (100..=599).contains(&raw));
            if let Some(code) = parsed {
                prop_assert_eq!(code.as_u16(), raw);
                prop_assert_eq!(code.is_success(), (200..=299).contains(&raw));
                prop_assert_eq!(code.is_timeout(), raw == 408);
            }
        }
    }
}

mod fake_http_transport {
    use super::*;

    mod push_json_ok {
        use super::*;

        proptest! {
            #[test]
            fn enqueues_http_200_preserving_any_bounded_body(raw in "[a-zA-Z0-9{}:\", _-]{0,64}") {
                if let (Ok(url), Ok(req_body), Ok(resp_body)) = (
                    EndpointUrl::from_str("https://api.example.com/responses"),
                    HttpBody::from_str("{}"),
                    HttpResponseBody::try_new(raw),
                ) {
                    let mut transport = FakeHttpTransport::new();
                    transport.push_json_ok(resp_body.clone());
                    prop_assert_eq!(transport.remaining(), 1);
                    let req = HttpRequest {
                        url,
                        headers: HttpHeaders::empty(),
                        body: req_body,
                        timeout_secs: TimeoutSecs::const_new::<10>(),
                    };
                    prop_assert_eq!(
                        transport.post_json(&req),
                        Ok(HttpResponse { status_code: HttpStatusCode::OK, body: resp_body })
                    );
                }
            }
        }
    }

    proptest! {
        #[test]
        fn replays_all_responses_in_fifo_order(
            raw_statuses in prop::collection::vec(100u16..=599, 0..=8)
        ) {
            if let (Ok(url), Ok(body)) = (
                EndpointUrl::from_str("https://api.example.com/responses"),
                HttpBody::from_str("{}"),
            ) {
                let mut transport = FakeHttpTransport::new();
                let statuses: Vec<HttpStatusCode> = raw_statuses
                    .into_iter()
                    .filter_map(|raw| NonZeroU16::new(raw).and_then(|nz| HttpStatusCode::try_new(nz).ok()))
                    .collect();
                for &status_code in &statuses {
                    if let Ok(resp_body) =
                        HttpResponseBody::try_new(format!("status-{}", status_code.as_u16()))
                    {
                        transport.push_response(HttpResponse { status_code, body: resp_body });
                    }
                }
                prop_assert_eq!(transport.remaining(), statuses.len());

                for &status_code in &statuses {
                    let req = HttpRequest {
                        url: url.clone(),
                        headers: HttpHeaders::empty(),
                        body: body.clone(),
                        timeout_secs: TimeoutSecs::const_new::<10>(),
                    };
                    if let Ok(expected_body) =
                        HttpResponseBody::try_new(format!("status-{}", status_code.as_u16()))
                    {
                        prop_assert_eq!(
                            transport.post_json(&req),
                            Ok(HttpResponse { status_code, body: expected_body })
                        );
                    }
                }

                let extra_req = HttpRequest {
                    url,
                    headers: HttpHeaders::empty(),
                    body,
                    timeout_secs: TimeoutSecs::const_new::<10>(),
                };
                prop_assert_eq!(
                    transport.post_json(&extra_req),
                    Err(TransportError::NoScriptedResponse)
                );
                prop_assert_eq!(transport.recorded().len(), statuses.len() + 1);
            }
        }
    }
}

mod curl_http_transport {
    use symbiote_adapter_cli::{ChildEnvPolicy, ProgramName};

    use super::*;

    mod env_policy {
        use super::*;

        proptest! {
            #[test]
            fn returns_network_proxy_and_ca_without_secrets_for_any_program(
                suffix in "[a-z0-9_-]{1,12}",
            ) {
                let raw = format!("curl-{suffix}");
                if let Ok(program) = ProgramName::from_str(&raw) {
                    let transport = CurlHttpTransport::with_program(program, FakeProcessRunner::new());
                    let policy = transport.env_policy();
                    prop_assert_eq!(policy.clone(), ChildEnvPolicy::network_proxy_and_ca());
                    prop_assert!(!policy.allows_any_secret());
                }
            }
        }
    }

    proptest! {
        #[test]
        fn never_places_authorization_secret_in_argv_and_parses_valid_status(
            secret in "tok-[A-Za-z0-9]{8,24}",
            raw_status in 100u16..=599,
            body in "[a-zA-Z0-9_{}\":, \\n-]{0,32}",
        ) {
            if let (Ok(url), Ok(token), Ok(req_body), Some(status_code), Ok(expected_body)) = (
                EndpointUrl::from_str("https://api.example.com/v1/responses"),
                BearerToken::try_new(secret.clone()),
                HttpBody::from_str("{\"ok\":true}"),
                NonZeroU16::new(raw_status).and_then(|nz| HttpStatusCode::try_new(nz).ok()),
                HttpResponseBody::try_new(body.clone()),
            ) && let Ok(headers) = HttpHeaders::try_new(vec![HttpHeader::authorization_bearer(token)])
            {
                let mut runner = FakeProcessRunner::new();
                runner.push_stdout(format!("{body}\n{raw_status}"));
                let mut transport = CurlHttpTransport::new(runner);

                let req = HttpRequest {
                    url,
                    headers,
                    body: req_body,
                    timeout_secs: TimeoutSecs::const_new::<15>(),
                };
                let resp = transport.post_json(&req);
                prop_assert_eq!(resp, Ok(HttpResponse { status_code, body: expected_body }));

                let spec = &transport.runner().recorded()[0];
                prop_assert!(!spec.args.iter().any(|arg| arg.contains(&secret)));
                prop_assert!(spec.stdin.contains(&secret));
                prop_assert_eq!(
                    transport.runner().recorded_env_policies(),
                    &[ChildEnvPolicy::network_proxy_and_ca()]
                );
                let dbg_transport = format!("{transport:?}");
                let dbg_req = format!("{req:?}");
                prop_assert!(!dbg_transport.contains(&secret));
                prop_assert!(!dbg_req.contains(&secret));
            }
        }
    }
}

mod boxed_spawned_http_request {
    use super::super::{BoxedSpawnedHttpRequest, HttpStopStatus, SpawnedHttpRequest};
    use super::*;

    struct PropHttpHandle {
        body: String,
        cancel_ok: bool,
        status_idx: u8,
    }

    impl SpawnedHttpRequest for PropHttpHandle {
        fn try_poll(&mut self) -> Result<Option<HttpResponse>, TransportError> {
            let body = HttpResponseBody::try_new(self.body.clone())
                .map_err(|err| TransportError::InvalidResponse(err.to_string()))?;
            Ok(Some(HttpResponse { status_code: HttpStatusCode::OK, body }))
        }

        fn cancel(&mut self) -> Result<(), TransportError> {
            if self.cancel_ok {
                Ok(())
            } else {
                Err(TransportError::IoFailed("blocked".to_owned()))
            }
        }

        fn poll_stop_status(&mut self) -> HttpStopStatus {
            match self.status_idx % 3 {
                0 => HttpStopStatus::StillRunning,
                1 => HttpStopStatus::Inconclusive,
                _ => HttpStopStatus::ConfirmedStopped,
            }
        }
    }

    mod new {
        use super::*;

        proptest! {
            #[test]
            fn wraps_any_handle_and_formats_debug(body in "[a-z0-9]{0,16}") {
                let boxed = BoxedSpawnedHttpRequest::new(Box::new(PropHttpHandle {
                    body,
                    cancel_ok: true,
                    status_idx: 0,
                }));
                let debug_text = format!("{boxed:?}");
                prop_assert!(debug_text.contains("BoxedSpawnedHttpRequest"));
            }
        }
    }

    mod spawned_http_request {
        use super::*;

        mod try_poll {
            use super::*;

            proptest! {
                #[test]
                fn forwards_try_poll_response(body in "[a-z0-9]{0,16}") {
                    let mut boxed = BoxedSpawnedHttpRequest::new(Box::new(PropHttpHandle {
                        body: body.clone(),
                        cancel_ok: true,
                        status_idx: 0,
                    }));
                    let polled = boxed.try_poll();
                    prop_assert_eq!(
                        polled.as_ref().ok().and_then(|r| r.as_ref()).map(|r| r.body.as_str()),
                        Some(body.as_str())
                    );
                }
            }
        }

        mod cancel {
            use super::*;

            proptest! {
                #[test]
                fn forwards_cancel_outcome(cancel_ok in any::<bool>()) {
                    let mut boxed = BoxedSpawnedHttpRequest::new(Box::new(PropHttpHandle {
                        body: String::new(),
                        cancel_ok,
                        status_idx: 0,
                    }));
                    prop_assert_eq!(boxed.cancel().is_ok(), cancel_ok);
                }
            }
        }

        mod poll_stop_status {
            use super::*;

            proptest! {
                #[test]
                fn forwards_stop_status(status_idx in 0u8..9) {
                    let mut boxed = BoxedSpawnedHttpRequest::new(Box::new(PropHttpHandle {
                        body: String::new(),
                        cancel_ok: true,
                        status_idx,
                    }));
                    let expected_status = match status_idx % 3 {
                        0 => HttpStopStatus::StillRunning,
                        1 => HttpStopStatus::Inconclusive,
                        _ => HttpStopStatus::ConfirmedStopped,
                    };
                    prop_assert_eq!(boxed.poll_stop_status(), expected_status);
                }
            }
        }

        mod poll_stop_status_after_cancel_exhaustion {
            use super::*;

            proptest! {
                #[test]
                fn forwards_post_exhaustion_stop_status(confirmed in any::<bool>()) {
                    struct PropDistinctHttpExhaustion(bool);
                    impl SpawnedHttpRequest for PropDistinctHttpExhaustion {
                        fn try_poll(&mut self) -> Result<Option<HttpResponse>, TransportError> {
                            Ok(None)
                        }
                        fn cancel(&mut self) -> Result<(), TransportError> {
                            Ok(())
                        }
                        fn poll_stop_status(&mut self) -> HttpStopStatus {
                            HttpStopStatus::Inconclusive
                        }
                        fn poll_stop_status_after_cancel_exhaustion(&mut self) -> HttpStopStatus {
                            if self.0 {
                                HttpStopStatus::ConfirmedStopped
                            } else {
                                HttpStopStatus::StillRunning
                            }
                        }
                    }

                    let mut boxed =
                        BoxedSpawnedHttpRequest::new(Box::new(PropDistinctHttpExhaustion(confirmed)));
                    prop_assert_eq!(boxed.poll_stop_status(), HttpStopStatus::Inconclusive);
                    let expected = if confirmed {
                        HttpStopStatus::ConfirmedStopped
                    } else {
                        HttpStopStatus::StillRunning
                    };
                    prop_assert_eq!(boxed.poll_stop_status_after_cancel_exhaustion(), expected);
                }
            }
        }
    }
}

mod transport_failure {
    use super::super::{BoxedSpawnedHttpRequest, SpawnedHttpRequest, TransportFailure};
    use super::*;

    struct NoopPropHttpHandle;

    impl SpawnedHttpRequest for NoopPropHttpHandle {
        fn try_poll(&mut self) -> Result<Option<HttpResponse>, TransportError> {
            Ok(None)
        }

        fn cancel(&mut self) -> Result<(), TransportError> {
            Ok(())
        }
    }

    mod from_error {
        use super::*;

        proptest! {
            #[test]
            fn preserves_error_and_omits_stop_handle(
                detail in "[a-z0-9 ]{0,24}",
                is_unconfirmed in any::<bool>(),
            ) {
                if is_unconfirmed {
                    let err = TransportError::UnconfirmedTermination(detail);
                    let failure = TransportFailure::from_error(err.clone());
                    let is_unconfirmed_failure = matches!(
                        failure,
                        TransportFailure::Unconfirmed { error, stop_handle: None }
                            if error == err
                    );
                    prop_assert!(is_unconfirmed_failure);
                } else {
                    let err = TransportError::IoFailed(detail);
                    let failure = TransportFailure::from_error(err.clone());
                    let is_terminal = matches!(
                        failure,
                        TransportFailure::Terminal(error) if error == err
                    );
                    prop_assert!(is_terminal);
                }
            }
        }
    }

    mod with_unconfirmed_stop {
        use super::*;

        proptest! {
            #[test]
            fn preserves_error_and_retains_stop_handle(
                detail in "[a-z0-9 ]{0,24}",
                is_io in any::<bool>(),
            ) {
                let err = if is_io {
                    TransportError::IoFailed(detail)
                } else {
                    TransportError::UnconfirmedTermination(detail)
                };
                let failure = TransportFailure::with_unconfirmed_stop(
                    err.clone(),
                    BoxedSpawnedHttpRequest::new(Box::new(NoopPropHttpHandle)),
                );
                let retains_handle = matches!(
                    failure,
                    TransportFailure::Unconfirmed { error, stop_handle: Some(_) }
                        if error == err
                );
                prop_assert!(retains_handle);
            }
        }
    }
}

mod shared_http_transport {
    use std::sync::atomic::AtomicBool;

    use super::super::SharedHttpTransport;
    use super::*;

    struct PropCappedTransport {
        ceiling: Option<TimeoutSecs>,
        inner: FakeHttpTransport,
    }

    impl HttpTransport for PropCappedTransport {
        fn max_timeout_secs(&self) -> Option<TimeoutSecs> {
            self.ceiling
        }

        fn post_json(&mut self, request: &HttpRequest) -> Result<HttpResponse, TransportError> {
            self.inner.post_json(request)
        }
    }

    fn prop_http_request() -> Option<HttpRequest> {
        let url = EndpointUrl::from_str("https://api.example.com/v1/responses").ok()?;
        let body = HttpBody::from_str("{}").ok()?;
        Some(HttpRequest {
            url,
            headers: HttpHeaders::empty(),
            body,
            timeout_secs: TimeoutSecs::const_new::<10>(),
        })
    }

    mod new {
        use super::*;

        proptest! {
            #[test]
            fn ceiling_matches_while_mutex_held_or_released(raw in prop::option::of(1u16..=600)) {
                let ceiling = raw.and_then(|v| NonZeroU16::new(v).and_then(|nz| TimeoutSecs::try_new(nz).ok()));
                let shared = SharedHttpTransport::new(PropCappedTransport {
                    ceiling,
                    inner: FakeHttpTransport::new(),
                });
                let clone = shared.clone();
                prop_assert_eq!(shared.inspect(|_| clone.max_timeout_secs()), Ok(ceiling));
                prop_assert_eq!(clone.max_timeout_secs(), ceiling);
            }
        }
    }

    mod inspect {
        use super::*;

        proptest! {
            #[test]
            fn observes_queued_response_count_read_only(count in 0usize..=8) {
                let mut fake = FakeHttpTransport::new();
                for idx in 0..count {
                    if let Ok(body) = HttpResponseBody::try_new(format!(r#"{{"i":{idx}}}"#)) {
                        fake.push_json_ok(body);
                    }
                }
                let shared = SharedHttpTransport::new(fake);
                prop_assert_eq!(shared.inspect(FakeHttpTransport::remaining), Ok(count));
            }
        }
    }

    mod clone {
        use super::*;

        proptest! {
            #[test]
            fn preserves_immutable_ceiling_across_clones(raw in prop::option::of(1u16..=600)) {
                let ceiling = raw.and_then(|v| NonZeroU16::new(v).and_then(|nz| TimeoutSecs::try_new(nz).ok()));
                let shared = SharedHttpTransport::new(PropCappedTransport {
                    ceiling,
                    inner: FakeHttpTransport::new(),
                });
                let cloned = shared.clone();
                prop_assert_eq!(cloned.max_timeout_secs(), ceiling);
            }
        }
    }

    struct PropRecordingBudgetTransport {
        ceiling: Option<TimeoutSecs>,
        body: HttpResponseBody,
        recorded_budget_ms: Option<u64>,
        calls: usize,
    }

    impl HttpTransport for PropRecordingBudgetTransport {
        fn max_timeout_secs(&self) -> Option<TimeoutSecs> {
            self.ceiling
        }

        fn post_json(&mut self, _request: &HttpRequest) -> Result<HttpResponse, TransportError> {
            self.calls += 1;
            Ok(HttpResponse { status_code: HttpStatusCode::OK, body: self.body.clone() })
        }

        fn post_json_with_budget(
            &mut self,
            _request: &HttpRequest,
            budget_ms: u64,
        ) -> Result<HttpResponse, TransportError> {
            self.calls += 1;
            self.recorded_budget_ms = Some(budget_ms);
            Ok(HttpResponse { status_code: HttpStatusCode::OK, body: self.body.clone() })
        }

        fn post_json_with_stop_handle(
            &mut self,
            _request: &HttpRequest,
            budget_ms: Option<u64>,
            _cancelled: Option<&AtomicBool>,
        ) -> Result<Option<HttpResponse>, crate::transport::TransportFailure> {
            self.calls += 1;
            self.recorded_budget_ms = budget_ms;
            Ok(Some(HttpResponse { status_code: HttpStatusCode::OK, body: self.body.clone() }))
        }
    }

    mod http_transport {
        use super::*;

        mod max_timeout_secs {
            use super::*;

            proptest! {
                #[test]
                fn returns_captured_ceiling_for_any_timeout(raw in prop::option::of(1u16..=600)) {
                    let ceiling = raw.and_then(|v| NonZeroU16::new(v).and_then(|nz| TimeoutSecs::try_new(nz).ok()));
                    let shared = SharedHttpTransport::new(PropCappedTransport {
                        ceiling,
                        inner: FakeHttpTransport::new(),
                    });
                    prop_assert_eq!(shared.max_timeout_secs(), ceiling);
                }
            }
        }

        mod post_json {
            use super::*;

            proptest! {
                #[test]
                fn delegates_post_json_response(payload in "[a-z0-9]{0,16}") {
                    if let (Some(req), Ok(body)) = (
                        prop_http_request(),
                        HttpResponseBody::try_new(format!(r#"{{"v":"{payload}"}}"#)),
                    ) {
                        let mut fake = FakeHttpTransport::new();
                        fake.push_json_ok(body.clone());
                        let mut shared = SharedHttpTransport::new(fake);
                        let resp = shared.post_json(&req);
                        prop_assert_eq!(resp.as_ref().map(|r| r.body.as_str()), Ok(body.as_str()));
                    }
                }
            }
        }

        mod post_json_with_budget {
            use std::sync::Arc;

            use symbiote_runtime::ManualClock;

            use super::*;

            proptest! {
                #[test]
                fn rejects_zero_budget_and_forwards_clamped_budget_with_injected_clock(
                    payload in "[a-z0-9]{0,16}",
                    ceiling_secs in prop::option::of(1u16..=6),
                    budget_ms in 0u64..=12_000,
                ) {
                    if let (Some(req), Ok(body)) = (
                        prop_http_request(),
                        HttpResponseBody::try_new(format!(r#"{{"v":"{payload}"}}"#)),
                    ) {
                        let ceiling = ceiling_secs
                            .and_then(NonZeroU16::new)
                            .and_then(|nz| TimeoutSecs::try_new(nz).ok());
                        let clock = Arc::new(ManualClock::new());
                        let mut shared = SharedHttpTransport::with_clock(
                            PropRecordingBudgetTransport {
                                ceiling,
                                body: body.clone(),
                                recorded_budget_ms: None,
                                calls: 0,
                            },
                            clock,
                        );
                        let req_ms = u64::from(req.timeout_secs.as_u16()) * 1_000;
                        let cap_ms = ceiling.map_or(req_ms, |c| u64::from(c.as_u16()) * 1_000);
                        let expected_budget = req_ms.min(cap_ms).min(budget_ms);
                        let resp = shared.post_json_with_budget(&req, budget_ms);
                        if budget_ms == 0 {
                            let is_timeout = matches!(resp, Err(TransportError::TimedOut(_)));
                            prop_assert!(is_timeout);
                            prop_assert_eq!(shared.inspect(|t| t.calls), Ok(0));
                        } else {
                            prop_assert_eq!(resp.as_ref().map(|r| r.body.as_str()), Ok(body.as_str()));
                            prop_assert_eq!(
                                shared.inspect(|t| (t.calls, t.recorded_budget_ms)),
                                Ok((1, Some(expected_budget)))
                            );
                        }
                    }
                }
            }
        }

        mod post_json_cancellable {
            use super::*;

            proptest! {
                #[test]
                fn honors_cancellation_flag(
                    payload in "[a-z0-9]{0,16}",
                    is_cancelled in any::<bool>(),
                ) {
                    if let (Some(req), Ok(body)) = (
                        prop_http_request(),
                        HttpResponseBody::try_new(format!(r#"{{"v":"{payload}"}}"#)),
                    ) {
                        let mut fake = FakeHttpTransport::new();
                        fake.push_json_ok(body.clone());
                        let mut shared = SharedHttpTransport::new(fake);
                        let resp = shared.post_json_cancellable(&req, &AtomicBool::new(is_cancelled));
                        if is_cancelled {
                            prop_assert_eq!(resp, Ok(None));
                        } else {
                            prop_assert_eq!(
                                resp.as_ref().map(|r| r.as_ref().map(|v| v.body.as_str())),
                                Ok(Some(body.as_str()))
                            );
                        }
                    }
                }
            }
        }

        mod post_json_cancellable_with_budget {
            use std::sync::Arc;

            use symbiote_runtime::ManualClock;

            use super::*;

            proptest! {
                #[test]
                fn enforces_zero_budget_and_cancellation_with_injected_clock(
                    payload in "[a-z0-9]{0,16}",
                    ceiling_secs in prop::option::of(1u16..=6),
                    budget_ms in 0u64..=12_000,
                    is_cancelled in any::<bool>(),
                ) {
                    if let (Some(req), Ok(body)) = (
                        prop_http_request(),
                        HttpResponseBody::try_new(format!(r#"{{"v":"{payload}"}}"#)),
                    ) {
                        let ceiling = ceiling_secs
                            .and_then(NonZeroU16::new)
                            .and_then(|nz| TimeoutSecs::try_new(nz).ok());
                        let clock = Arc::new(ManualClock::new());
                        let mut shared = SharedHttpTransport::with_clock(
                            PropRecordingBudgetTransport {
                                ceiling,
                                body: body.clone(),
                                recorded_budget_ms: None,
                                calls: 0,
                            },
                            clock,
                        );
                        let req_ms = u64::from(req.timeout_secs.as_u16()) * 1_000;
                        let cap_ms = ceiling.map_or(req_ms, |c| u64::from(c.as_u16()) * 1_000);
                        let expected_budget = req_ms.min(cap_ms).min(budget_ms);
                        let resp = shared.post_json_cancellable_with_budget(
                            &req,
                            budget_ms,
                            &AtomicBool::new(is_cancelled),
                        );
                        if is_cancelled {
                            prop_assert_eq!(resp, Ok(None));
                            prop_assert_eq!(shared.inspect(|t| t.calls), Ok(0));
                        } else if budget_ms == 0 {
                            let is_timeout = matches!(resp, Err(TransportError::TimedOut(_)));
                            prop_assert!(is_timeout);
                            prop_assert_eq!(shared.inspect(|t| t.calls), Ok(0));
                        } else {
                            prop_assert_eq!(
                                resp.as_ref().map(|r| r.as_ref().map(|v| v.body.as_str())),
                                Ok(Some(body.as_str()))
                            );
                            prop_assert_eq!(
                                shared.inspect(|t| (t.calls, t.recorded_budget_ms)),
                                Ok((1, Some(expected_budget)))
                            );
                        }
                    }
                }
            }
        }

        mod post_json_with_stop_handle {
            use std::sync::Arc;

            use symbiote_runtime::ManualClock;

            use super::*;

            proptest! {
                #[test]
                fn enforces_zero_budget_and_cancellation_with_injected_clock(
                    payload in "[a-z0-9]{0,16}",
                    ceiling_secs in prop::option::of(1u16..=6),
                    budget_ms in prop::option::of(0u64..=12_000),
                    is_cancelled in any::<bool>(),
                ) {
                    if let (Some(req), Ok(body)) = (
                        prop_http_request(),
                        HttpResponseBody::try_new(format!(r#"{{"v":"{payload}"}}"#)),
                    ) {
                        let ceiling = ceiling_secs
                            .and_then(NonZeroU16::new)
                            .and_then(|nz| TimeoutSecs::try_new(nz).ok());
                        let clock = Arc::new(ManualClock::new());
                        let mut shared = SharedHttpTransport::with_clock(
                            PropRecordingBudgetTransport {
                                ceiling,
                                body: body.clone(),
                                recorded_budget_ms: None,
                                calls: 0,
                            },
                            clock,
                        );
                        let req_ms = u64::from(req.timeout_secs.as_u16()) * 1_000;
                        let cap_ms = ceiling.map_or(req_ms, |c| u64::from(c.as_u16()) * 1_000);
                        let base_ms = req_ms.min(cap_ms);
                        let expected_budget = budget_ms.map_or(base_ms, |ms| base_ms.min(ms));
                        let flag = AtomicBool::new(is_cancelled);
                        let resp = shared.post_json_with_stop_handle(
                            &req,
                            budget_ms,
                            Some(&flag),
                        );
                        if is_cancelled {
                            let is_none = matches!(resp, Ok(None));
                            prop_assert!(is_none);
                            prop_assert_eq!(shared.inspect(|t| t.calls), Ok(0));
                        } else if budget_ms == Some(0) {
                            let is_timeout = matches!(
                                resp,
                                Err(crate::transport::TransportFailure::Terminal(
                                    TransportError::TimedOut(_)
                                ))
                            );
                            prop_assert!(is_timeout);
                            prop_assert_eq!(shared.inspect(|t| t.calls), Ok(0));
                        } else {
                            prop_assert_eq!(
                                resp.as_ref().ok().and_then(|o| o.as_ref()).map(|v| v.body.as_str()),
                                Some(body.as_str())
                            );
                            prop_assert_eq!(
                                shared.inspect(|t| (t.calls, t.recorded_budget_ms)),
                                Ok((1, Some(expected_budget)))
                            );
                        }
                    }
                }
            }
        }
    }
}

mod threaded_http_handle {
    use std::sync::atomic::AtomicBool;
    use std::sync::{Arc, Mutex, mpsc};
    use std::time::{Duration, Instant};

    use super::super::{
        HttpStopStatus, HttpTransportSpawner as _, SpawnedHttpRequest as _, ThreadedHttpHandle,
        ThreadedHttpTransportSpawner, TransportFailure,
    };
    use super::*;

    fn prop_transport_error(kind: u8) -> TransportError {
        match kind % 5 {
            0 => TransportError::TimedOut("timeout".to_owned()),
            1 => TransportError::IoFailed("io".to_owned()),
            2 => TransportError::InvalidResponse("invalid".to_owned()),
            3 => TransportError::NoScriptedResponse,
            _ => TransportError::UnconfirmedTermination("unconfirmed".to_owned()),
        }
    }

    #[derive(Clone)]
    struct PropGatedHandlelessUnconfirmedHttpTransport {
        error: TransportError,
        entered_tx: Option<mpsc::SyncSender<()>>,
        release_rx: Option<Arc<Mutex<Option<mpsc::Receiver<()>>>>>,
    }

    impl HttpTransport for PropGatedHandlelessUnconfirmedHttpTransport {
        fn post_json(&mut self, _request: &HttpRequest) -> Result<HttpResponse, TransportError> {
            Err(self.error.clone())
        }

        fn post_json_with_stop_handle(
            &mut self,
            _request: &HttpRequest,
            _budget_ms: Option<u64>,
            _cancelled: Option<&AtomicBool>,
        ) -> Result<Option<HttpResponse>, TransportFailure> {
            if let Some(tx) = self.entered_tx.take() {
                let _ = tx.send(());
            }
            if let Some(rx_holder) = self.release_rx.take()
                && let Ok(mut guard) = rx_holder.lock()
                && let Some(rx) = guard.take()
            {
                let _ = rx.recv_timeout(Duration::from_secs(5));
            }
            Err(TransportFailure::Unconfirmed { error: self.error.clone(), stop_handle: None })
        }
    }

    fn spawn_handleless_unconfirmed(
        error: TransportError,
    ) -> Option<(ThreadedHttpHandle, mpsc::Receiver<()>, mpsc::SyncSender<()>)> {
        let (entered_tx, entered_rx) = mpsc::sync_channel::<()>(1);
        let (release_tx, release_rx) = mpsc::sync_channel::<()>(1);
        let transport = PropGatedHandlelessUnconfirmedHttpTransport {
            error,
            entered_tx: Some(entered_tx),
            release_rx: Some(Arc::new(Mutex::new(Some(release_rx)))),
        };
        let mut spawner = ThreadedHttpTransportSpawner::new(transport);
        let url = EndpointUrl::from_str("https://api.example.com/v1/responses").ok()?;
        let body = HttpBody::from_str("{}").ok()?;
        let req = HttpRequest {
            url,
            headers: HttpHeaders::empty(),
            body,
            timeout_secs: TimeoutSecs::const_new::<10>(),
        };
        let handle = spawner.spawn_post_json(&req).ok()?;
        Some((handle, entered_rx, release_tx))
    }

    mod spawned_http_request {
        use super::*;

        mod try_poll {
            use super::*;

            proptest! {
                #![proptest_config(ProptestConfig::with_cases(8))]

                #[test]
                fn preserves_handleless_unconfirmed_across_error_variants(err_kind in 0u8..5) {
                    #[derive(Clone)]
                    struct PropSilentHttpTransport;
                    impl HttpTransport for PropSilentHttpTransport {
                        fn post_json(
                            &mut self,
                            _req: &HttpRequest,
                        ) -> Result<HttpResponse, TransportError> {
                            Err(TransportError::NoScriptedResponse)
                        }
                        fn post_json_with_stop_handle(
                            &mut self,
                            _req: &HttpRequest,
                            _budget_ms: Option<u64>,
                            _cancelled: Option<&AtomicBool>,
                        ) -> Result<Option<HttpResponse>, TransportFailure> {
                            Ok(None)
                        }
                    }

                    let expected = prop_transport_error(err_kind);
                    if let Some((mut handle, entered_rx, release_tx)) =
                        spawn_handleless_unconfirmed(expected.clone())
                    {
                        prop_assert_eq!(entered_rx.recv_timeout(Duration::from_secs(5)), Ok(()));
                        prop_assert_eq!(handle.try_poll(), Ok(None));
                        prop_assert_eq!(release_tx.send(()), Ok(()));
                        let deadline = Instant::now() + Duration::from_secs(5);
                        let mut observed = None;
                        while Instant::now() < deadline {
                            match handle.try_poll() {
                                Ok(None) => std::thread::sleep(Duration::from_millis(1)),
                                Ok(Some(_)) => break,
                                Err(err) => {
                                    observed = Some(err);
                                    break;
                                }
                            }
                        }
                        prop_assert_eq!(observed, Some(expected));
                        let repoll_unconfirmed = matches!(
                            handle.try_poll(),
                            Err(TransportError::UnconfirmedTermination(_))
                        );
                        prop_assert!(repoll_unconfirmed);
                        prop_assert_eq!(handle.poll_stop_status(), HttpStopStatus::Inconclusive);
                    }

                    if let (Ok(url), Ok(body)) = (
                        EndpointUrl::from_str("https://api.example.com/v1/responses"),
                        HttpBody::from_str("{}"),
                    ) {
                        let req = HttpRequest {
                            url,
                            headers: HttpHeaders::empty(),
                            body,
                            timeout_secs: TimeoutSecs::const_new::<10>(),
                        };
                        let mut silent_spawner =
                            ThreadedHttpTransportSpawner::new(PropSilentHttpTransport);
                        if let Ok(mut silent) = silent_spawner.spawn_post_json(&req) {
                            let deadline = Instant::now() + Duration::from_secs(5);
                            let mut observed = None;
                            while Instant::now() < deadline {
                                match silent.try_poll() {
                                    Ok(None) => std::thread::sleep(Duration::from_millis(1)),
                                    Ok(Some(_)) => break,
                                    Err(err) => {
                                        observed = Some(err);
                                        break;
                                    }
                                }
                            }
                            prop_assert_eq!(
                                observed,
                                Some(TransportError::IoFailed(
                                    "HTTP worker thread exited without response".to_owned()
                                ))
                            );
                            prop_assert_eq!(
                                silent.try_poll(),
                                Err(TransportError::IoFailed(
                                    "HTTP handle already completed".to_owned()
                                ))
                            );
                        }
                    }
                }
            }
        }

        mod cancel {
            use super::*;

            proptest! {
                #![proptest_config(ProptestConfig::with_cases(8))]

                #[test]
                fn cancelled_handleless_unconfirmed_never_confirms(err_kind in 0u8..5) {
                    if let Some((mut handle, entered_rx, release_tx)) =
                        spawn_handleless_unconfirmed(prop_transport_error(err_kind))
                    {
                        prop_assert_eq!(entered_rx.recv_timeout(Duration::from_secs(5)), Ok(()));
                        prop_assert!(handle.cancel().is_err());
                        prop_assert_eq!(release_tx.send(()), Ok(()));
                        let deadline = Instant::now() + Duration::from_secs(5);
                        while handle.poll_stop_status() == HttpStopStatus::StillRunning {
                            prop_assert!(Instant::now() < deadline);
                            std::thread::sleep(Duration::from_millis(1));
                        }
                        prop_assert_eq!(handle.poll_stop_status(), HttpStopStatus::Inconclusive);
                        let is_unconfirmed = matches!(
                            handle.cancel(),
                            Err(TransportError::UnconfirmedTermination(_))
                        );
                        prop_assert!(is_unconfirmed);
                    }
                }
            }
        }

        mod poll_stop_status {
            use super::*;

            proptest! {
                #![proptest_config(ProptestConfig::with_cases(8))]

                #[test]
                fn stays_inconclusive_for_handleless_unconfirmed(
                    err_kind in 0u8..5,
                    cancel_first in any::<bool>(),
                ) {
                    if let Some((mut handle, entered_rx, release_tx)) =
                        spawn_handleless_unconfirmed(prop_transport_error(err_kind))
                    {
                        prop_assert_eq!(entered_rx.recv_timeout(Duration::from_secs(5)), Ok(()));
                        if cancel_first {
                            prop_assert!(handle.cancel().is_err());
                        }
                        prop_assert_eq!(release_tx.send(()), Ok(()));
                        let deadline = Instant::now() + Duration::from_secs(5);
                        while handle.poll_stop_status() == HttpStopStatus::StillRunning {
                            prop_assert!(Instant::now() < deadline);
                            std::thread::sleep(Duration::from_millis(1));
                        }
                        prop_assert_eq!(handle.poll_stop_status(), HttpStopStatus::Inconclusive);
                    }
                }
            }
        }

        mod poll_stop_status_after_cancel_exhaustion {
            use crate::{BoxedSpawnedHttpRequest, SpawnedHttpRequest};

            use super::*;

            proptest! {
                #![proptest_config(ProptestConfig::with_cases(8))]

                #[test]
                fn delegates_post_exhaustion_poll_for_retained_handle(confirm_after in any::<bool>()) {
                    struct PropHttpExhaustionHandle(bool);
                    impl SpawnedHttpRequest for PropHttpExhaustionHandle {
                        fn try_poll(&mut self) -> Result<Option<HttpResponse>, TransportError> {
                            Ok(None)
                        }
                        fn cancel(&mut self) -> Result<(), TransportError> {
                            Err(TransportError::IoFailed("EPERM".to_owned()))
                        }
                        fn poll_stop_status(&mut self) -> HttpStopStatus {
                            HttpStopStatus::Inconclusive
                        }
                        fn poll_stop_status_after_cancel_exhaustion(&mut self) -> HttpStopStatus {
                            if self.0 {
                                HttpStopStatus::ConfirmedStopped
                            } else {
                                HttpStopStatus::StillRunning
                            }
                        }
                    }

                    #[derive(Clone)]
                    struct PropHttpExhaustionTransport(bool);
                    impl HttpTransport for PropHttpExhaustionTransport {
                        fn post_json(
                            &mut self,
                            _req: &HttpRequest,
                        ) -> Result<HttpResponse, TransportError> {
                            Err(TransportError::UnconfirmedTermination("EPERM".to_owned()))
                        }
                        fn post_json_with_stop_handle(
                            &mut self,
                            _req: &HttpRequest,
                            _budget_ms: Option<u64>,
                            _cancelled: Option<&AtomicBool>,
                        ) -> Result<Option<HttpResponse>, TransportFailure> {
                            Err(TransportFailure::with_unconfirmed_stop(
                                TransportError::UnconfirmedTermination("EPERM".to_owned()),
                                BoxedSpawnedHttpRequest::new(Box::new(PropHttpExhaustionHandle(
                                    self.0,
                                ))),
                            ))
                        }
                    }

                    if let (Ok(url), Ok(body)) = (
                        EndpointUrl::from_str("https://api.example.com/v1/responses"),
                        HttpBody::from_str("{}"),
                    ) {
                        let req = HttpRequest {
                            url,
                            headers: HttpHeaders::empty(),
                            body,
                            timeout_secs: TimeoutSecs::const_new::<10>(),
                        };
                        let mut spawner = ThreadedHttpTransportSpawner::new(
                            PropHttpExhaustionTransport(confirm_after),
                        );
                        if let Ok(mut handle) = spawner.spawn_post_json(&req) {
                            let deadline = Instant::now() + Duration::from_secs(5);
                            while handle.poll_stop_status() == HttpStopStatus::StillRunning {
                                prop_assert!(Instant::now() < deadline);
                                std::thread::sleep(Duration::from_millis(1));
                            }
                            prop_assert_eq!(handle.poll_stop_status(), HttpStopStatus::Inconclusive);
                            let expected = if confirm_after {
                                HttpStopStatus::ConfirmedStopped
                            } else {
                                HttpStopStatus::StillRunning
                            };
                            prop_assert_eq!(
                                handle.poll_stop_status_after_cancel_exhaustion(),
                                expected
                            );
                        }
                    }
                }
            }
        }
    }
}

mod curl_spawned_request {
    use symbiote_adapter_cli::{
        CommandSpec, ProcessError, ProcessOutput, ProcessSpawner, ProcessStopStatus, SpawnedProcess,
    };

    use super::super::{
        CurlHttpTransport, HttpStopStatus, HttpTransportSpawner as _, SpawnedHttpRequest as _,
    };
    use super::*;

    mod spawned_http_request {
        use super::*;

        mod poll_stop_status_after_cancel_exhaustion {
            use super::*;

            proptest! {
                #[test]
                fn forwards_post_exhaustion_poll_to_underlying_process_handle(running in any::<bool>()) {
                    struct PropCurlProcessHandle(bool);
                    impl SpawnedProcess for PropCurlProcessHandle {
                        fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
                            Ok(None)
                        }
                        fn kill(&mut self) -> Result<(), ProcessError> {
                            Err(ProcessError::IoFailed("EPERM".to_owned()))
                        }
                        fn poll_stop_status(&mut self) -> ProcessStopStatus {
                            ProcessStopStatus::Inconclusive
                        }
                        fn poll_stop_status_after_kill_exhaustion(&mut self) -> ProcessStopStatus {
                            if self.0 {
                                ProcessStopStatus::StillRunning
                            } else {
                                ProcessStopStatus::Inconclusive
                            }
                        }
                    }

                    struct PropCurlSpawner(bool);
                    impl ProcessSpawner for PropCurlSpawner {
                        type Handle = PropCurlProcessHandle;
                        fn spawn(&mut self, _spec: &CommandSpec) -> Result<Self::Handle, ProcessError> {
                            Ok(PropCurlProcessHandle(self.0))
                        }
                    }

                    if let (Ok(url), Ok(body)) = (
                        EndpointUrl::from_str("https://api.example.com/v1/responses"),
                        HttpBody::from_str("{}"),
                    ) {
                        let req = HttpRequest {
                            url,
                            headers: HttpHeaders::empty(),
                            body,
                            timeout_secs: TimeoutSecs::const_new::<10>(),
                        };
                        let mut curl = CurlHttpTransport::new(PropCurlSpawner(running));
                        if let Ok(mut handle) = curl.spawn_post_json(&req) {
                            prop_assert_eq!(handle.poll_stop_status(), HttpStopStatus::Inconclusive);
                            let expected = if running {
                                HttpStopStatus::StillRunning
                            } else {
                                HttpStopStatus::Inconclusive
                            };
                            prop_assert_eq!(
                                handle.poll_stop_status_after_cancel_exhaustion(),
                                expected
                            );
                        }
                    }
                }
            }
        }
    }
}

mod spawned_http_request {
    use super::super::{HttpStopStatus, SpawnedHttpRequest};
    use super::*;

    mod poll_stop_status_after_cancel_exhaustion {
        use super::*;

        proptest! {
            #[test]
            fn default_delegates_to_poll_stop_status(running in any::<bool>()) {
                struct PropCustomHttpPoll(bool);
                impl SpawnedHttpRequest for PropCustomHttpPoll {
                    fn try_poll(&mut self) -> Result<Option<HttpResponse>, TransportError> {
                        Ok(None)
                    }
                    fn cancel(&mut self) -> Result<(), TransportError> {
                        Ok(())
                    }
                    fn poll_stop_status(&mut self) -> HttpStopStatus {
                        if self.0 {
                            HttpStopStatus::StillRunning
                        } else {
                            HttpStopStatus::Inconclusive
                        }
                    }
                }

                let mut handle = PropCustomHttpPoll(running);
                let expected = if running {
                    HttpStopStatus::StillRunning
                } else {
                    HttpStopStatus::Inconclusive
                };
                prop_assert_eq!(handle.poll_stop_status_after_cancel_exhaustion(), expected);
            }
        }
    }
}
