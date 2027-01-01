#![expect(
    clippy::disallowed_methods,
    reason = "tests exercise real OS clocks, threads, or subprocess fixtures"
)]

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

mod full_transport_contracts {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::Hasher as _;
    use std::io;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
    use std::sync::mpsc;
    use std::thread;

    use symbiote_adapter_cli::{
        ChildEnvPolicy, CliTimeoutSecs, CommandSpec, ExitCode, FailedTries, FakeProcessRunner,
        MAX_COMMAND_STDIN_BYTES, Orphan as _, ProcessError, ProcessExit, ProcessFailure,
        ProcessOutput, ProcessRunner, ProcessSpawner, ProcessStopStatus, ProgramName,
        SpawnedProcess,
    };
    use symbiote_runtime::{ClockPort as _, ManualClock};

    use super::super::curl_codec::{
        CurlConfigValue, build_curl_command_spec, build_curl_command_spec_with_limit,
        build_curl_stdin_config, encode_curl_stdin_with_limit, escape_curl_config_value,
        interpret_curl_output, map_curl_stop_status, map_process_error, parse_curl_stdout,
        prepare_curl_dispatch_with_clock_and_limit, validate_transport_security,
    };
    use super::super::ports::adopt_transport_failure_stop_handle;
    use super::super::{
        BoxedSpawnedHttpRequest, CurlHttpTransport, CurlSpawnedRequest, FakeHttpTransport,
        HttpBody, HttpHeader, HttpHeaderName, HttpHeaderPlainValue, HttpHeaderValue, HttpHeaders,
        HttpRequest, HttpResponse, HttpResponseBody, HttpStatusCode, HttpStopStatus, HttpTransport,
        HttpTransportSpawner, MAX_HTTP_HEADERS, MAX_HTTP_RESPONSE_BODY_BYTES, SharedHttpTransport,
        SpawnedHttpRequest, ThreadedHttpTransportSpawner, TransportError, TransportFailure,
        map_process_failure, reap_joined_http_worker, reap_joined_http_worker_with_signal,
    };
    use super::*;
    use crate::config::{GeminiApiKey, TimeoutSecs};

    fn hash_of<T: core::hash::Hash>(val: &T) -> u64 {
        let mut h = DefaultHasher::new();
        val.hash(&mut h);
        h.finish()
    }

    struct MinimalHttpTransport {
        body: HttpResponseBody,
    }

    impl HttpTransport for MinimalHttpTransport {
        fn post_json(&mut self, _request: &HttpRequest) -> Result<HttpResponse, TransportError> {
            Ok(HttpResponse { status_code: HttpStatusCode::OK, body: self.body.clone() })
        }
    }

    struct MinimalStopPoll {
        mode: u8,
        body: HttpResponseBody,
    }

    impl SpawnedHttpRequest for MinimalStopPoll {
        fn try_poll(&mut self) -> Result<Option<HttpResponse>, TransportError> {
            match self.mode {
                0 => Ok(Some(HttpResponse {
                    status_code: HttpStatusCode::OK,
                    body: self.body.clone(),
                })),
                1 => Ok(None),
                _ => Err(TransportError::IoFailed("poll err".to_owned())),
            }
        }

        fn cancel(&mut self) -> Result<(), TransportError> {
            Ok(())
        }
    }

    struct MinimalSpawner {
        body: HttpResponseBody,
    }

    impl HttpTransportSpawner for MinimalSpawner {
        type Handle = MinimalStopPoll;

        fn spawn_post_json(
            &mut self,
            _request: &HttpRequest,
        ) -> Result<Self::Handle, TransportError> {
            Ok(MinimalStopPoll { mode: 0, body: self.body.clone() })
        }
    }

    struct DummySpawnedProc {
        mode: u8,
        kill_ok: bool,
    }

    impl SpawnedProcess for DummySpawnedProc {
        fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
            match self.mode {
                0 => Ok(None),
                1 => Ok(Some(ProcessOutput::new(
                    ProcessExit::Exited(ExitCode::SUCCESS),
                    "ok\n200".to_owned(),
                    String::new(),
                ))),
                _ => Err(ProcessError::IoFailed("wait err".to_owned())),
            }
        }

        fn kill(&mut self) -> Result<(), ProcessError> {
            if self.kill_ok { Ok(()) } else { Err(ProcessError::IoFailed("kill err".to_owned())) }
        }

        fn poll_stop_status(&mut self) -> ProcessStopStatus {
            ProcessStopStatus::StillRunning
        }
    }

    #[derive(Clone, Copy)]
    enum ToggleRunnerMode {
        None,
        Ok,
        Err,
    }

    struct ReturningNoneRunner {
        mode: ToggleRunnerMode,
    }

    impl ProcessRunner for ReturningNoneRunner {
        fn max_timeout(&self) -> Option<CliTimeoutSecs> {
            Some(CliTimeoutSecs::const_new::<30>())
        }

        fn run(&mut self, _spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
            Err(ProcessError::NoScriptedResponse)
        }

        fn run_with_env_policy(
            &mut self,
            _spec: &CommandSpec,
            _env_policy: &ChildEnvPolicy,
            _timeout: Option<CliTimeoutSecs>,
            _budget_ms: Option<u64>,
            _cancelled: Option<&AtomicBool>,
        ) -> Result<Option<ProcessOutput>, ProcessFailure> {
            match self.mode {
                ToggleRunnerMode::None => Ok(None),
                ToggleRunnerMode::Ok => Ok(Some(ProcessOutput::new(
                    ProcessExit::Exited(ExitCode::const_new::<0>()),
                    "ok\n200".to_owned(),
                    String::new(),
                ))),
                ToggleRunnerMode::Err => {
                    Err(ProcessFailure::from_error(ProcessError::NoScriptedResponse))
                }
            }
        }
    }

    #[derive(Clone)]
    enum ScriptedMode {
        ImmediateOk,
        WaitThenOk(Arc<std::sync::Mutex<Option<mpsc::Receiver<()>>>>, mpsc::SyncSender<()>),
        Unconfirmed { with_handle: bool, confirm_cancel: bool },
    }

    #[derive(Clone)]
    struct UnifiedPropTransport {
        mode: ScriptedMode,
    }

    impl HttpTransport for UnifiedPropTransport {
        fn post_json(&mut self, _req: &HttpRequest) -> Result<HttpResponse, TransportError> {
            Err(TransportError::NoScriptedResponse)
        }

        fn post_json_with_stop_handle(
            &mut self,
            _req: &HttpRequest,
            _budget_ms: Option<u64>,
            _cancelled: Option<&AtomicBool>,
        ) -> Result<Option<HttpResponse>, TransportFailure> {
            match &self.mode {
                ScriptedMode::ImmediateOk => {
                    if let (Ok(code), Ok(body)) = (
                        NonZeroU16::new(200)
                            .ok_or(())
                            .and_then(|nz| HttpStatusCode::try_new(nz).map_err(|_| ())),
                        HttpResponseBody::try_new("{\"ok\":true}".to_owned()),
                    ) {
                        Ok(Some(HttpResponse { status_code: code, body }))
                    } else {
                        Ok(None)
                    }
                }
                ScriptedMode::WaitThenOk(rx_lock, entered_tx) => {
                    let _ = entered_tx.send(());
                    if let Ok(mut guard) = rx_lock.lock()
                        && let Some(rx) = guard.take()
                    {
                        let _ = rx.recv();
                    }
                    if let (Ok(code), Ok(body)) = (
                        NonZeroU16::new(200)
                            .ok_or(())
                            .and_then(|nz| HttpStatusCode::try_new(nz).map_err(|_| ())),
                        HttpResponseBody::try_new("{\"late\":true}".to_owned()),
                    ) {
                        Ok(Some(HttpResponse { status_code: code, body }))
                    } else {
                        Ok(None)
                    }
                }
                ScriptedMode::Unconfirmed { with_handle, confirm_cancel } => {
                    let err = TransportError::UnconfirmedTermination("stuck".to_owned());
                    if *with_handle {
                        Err(TransportFailure::with_unconfirmed_stop(
                            err,
                            BoxedSpawnedHttpRequest::new(Box::new(ConfirmingStop(*confirm_cancel))),
                        ))
                    } else {
                        Err(TransportFailure::from_error(err))
                    }
                }
            }
        }
    }

    struct FailingSpawnRunner {
        should_fail: bool,
    }

    impl ProcessSpawner for FailingSpawnRunner {
        type Handle = DummySpawnedProc;

        fn max_timeout(&self) -> Option<CliTimeoutSecs> {
            Some(CliTimeoutSecs::const_new::<30>())
        }

        fn spawn(&mut self, _spec: &CommandSpec) -> Result<Self::Handle, ProcessError> {
            if self.should_fail {
                Err(ProcessError::NoScriptedResponse)
            } else {
                Ok(DummySpawnedProc { mode: 0, kill_ok: true })
            }
        }
    }

    struct ConfirmingStop(bool);
    impl SpawnedHttpRequest for ConfirmingStop {
        fn try_poll(&mut self) -> Result<Option<HttpResponse>, TransportError> {
            Ok(None)
        }
        fn cancel(&mut self) -> Result<(), TransportError> {
            if self.0 { Ok(()) } else { Err(TransportError::IoFailed("deny".to_owned())) }
        }
        fn poll_stop_status(&mut self) -> HttpStopStatus {
            if self.0 { HttpStopStatus::ConfirmedStopped } else { HttpStopStatus::StillRunning }
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(16))]

        #[test]
        fn transport_types_wrappers_ports_codec_and_handles_enforce_all_contracts(
            header_tail in "[a-zA-Z0-9_-]{1,12}",
            plain_val in "val-[a-zA-Z0-9._-]{4,12}",
            secret in "sec-[a-zA-Z0-9]{8,16}",
            body_text in "[a-z0-9]{1,16}",
        ) {
            let Ok(https_url) = EndpointUrl::from_str("https://api.example.com/v1/responses") else {
                return Err(TestCaseError::fail("https url"));
            };
            let Ok(http_url) = EndpointUrl::from_str("http://api.example.com/v1/responses") else {
                return Err(TestCaseError::fail("http url"));
            };
            let Ok(req_body) = HttpBody::from_str(&format!(r#"{{"v":"{body_text}"}}"#)) else {
                return Err(TestCaseError::fail("req body"));
            };
            let Ok(resp_body) = HttpResponseBody::try_new(body_text.clone()) else {
                return Err(TestCaseError::fail("resp body"));
            };
            let Ok(bearer) = BearerToken::try_new(secret.clone()) else {
                return Err(TestCaseError::fail("bearer"));
            };
            let Ok(api_key) = GeminiApiKey::try_new(secret.clone()) else {
                return Err(TestCaseError::fail("api key"));
            };

            // 1. transport/types.rs: HttpStatusCode::from_str, HttpHeaderName, HttpHeaderPlainValue, HttpHeader, HttpHeaders, HttpRequest, TransportError Display.
            prop_assert_eq!(HttpStatusCode::from_str("200"), Ok(HttpStatusCode::OK));
            prop_assert!(HttpStatusCode::from_str("not-code").is_err());

            let custom_name_str = format!("X-Test-{header_tail}");
            let Ok(hname) = HttpHeaderName::from_str(&custom_name_str) else {
                return Err(TestCaseError::fail("header name"));
            };
            prop_assert!(HttpHeaderName::try_new("").is_err());
            prop_assert_eq!(hname.to_string(), custom_name_str.as_str());
            let hname_dbg = format!("{hname:?}");
            prop_assert!(hname_dbg.contains(&custom_name_str));
            prop_assert_eq!(&hname.clone(), &hname);
            prop_assert_eq!(hash_of(&hname), hash_of(&hname.clone()));
            prop_assert_eq!(hname.partial_cmp(&HttpHeaderName::CONTENT_TYPE), Some(hname.cmp(&HttpHeaderName::CONTENT_TYPE)));
            drop(HttpHeaderName::CONTENT_TYPE.clone());
            drop(HttpHeaderName::AUTHORIZATION.clone());
            drop(HttpHeaderName::X_GOOG_API_KEY.clone());

            let Ok(hval) = HttpHeaderPlainValue::from_str(&plain_val) else {
                return Err(TestCaseError::fail("header val"));
            };
            prop_assert!(HttpHeaderPlainValue::try_new("bad\nline").is_err());
            prop_assert_eq!(hval.to_string(), plain_val.as_str());
            let hval_dbg = format!("{hval:?}");
            prop_assert!(hval_dbg.contains(&plain_val));
            prop_assert_eq!(&hval.clone(), &hval);
            prop_assert_eq!(hash_of(&hval), hash_of(&hval.clone()));
            prop_assert_eq!(
                hval.partial_cmp(&HttpHeaderPlainValue::APPLICATION_JSON),
                Some(hval.cmp(&HttpHeaderPlainValue::APPLICATION_JSON))
            );
            drop(HttpHeaderPlainValue::APPLICATION_JSON.clone());

            // HttpHeaderValue Clone/Debug & sensitive header redaction across all 8 sensitive names!
            let hv_plain = HttpHeaderValue::Plain(hval.clone());
            let hv_bearer = HttpHeaderValue::Bearer(bearer.clone());
            let hv_key = HttpHeaderValue::ApiKey(api_key.clone());
            prop_assert_eq!(&hv_plain.clone(), &hv_plain);
            prop_assert_eq!(&hv_bearer.clone(), &hv_bearer);
            prop_assert_eq!(&hv_key.clone(), &hv_key);
            let hv_plain_dbg = format!("{hv_plain:?}");
            prop_assert!(hv_plain_dbg.contains(&plain_val));
            prop_assert_eq!(format!("{hv_bearer:?}"), "Bearer(<redacted>)");
            prop_assert_eq!(format!("{hv_key:?}"), "ApiKey(<redacted>)");

            for sens in [
                "authorization",
                "proxy-authorization",
                "x-api-key",
                "x-goog-api-key",
                "api-key",
                "x-auth-token",
                "cookie",
                "set-cookie",
            ] {
                if let Ok(sn) = HttpHeaderName::try_new(sens) {
                    let sh = HttpHeader::plain(sn, hval.clone());
                    let sdbg = format!("{sh:?}");
                    prop_assert!(sdbg.contains("<redacted>"));
                    prop_assert!(!sdbg.contains(&plain_val));
                }
            }
            let plain_hdr = HttpHeader::plain(hname.clone(), hval.clone());
            let plain_hdr_dbg = format!("{plain_hdr:?}");
            prop_assert!(plain_hdr_dbg.contains(&plain_val));
            let non_sens_bearer = HttpHeader { name: hname.clone(), value: HttpHeaderValue::Bearer(bearer.clone()) };
            let non_sens_key = HttpHeader { name: hname, value: HttpHeaderValue::ApiKey(api_key.clone()) };
            let gem_hdrs_some = HttpHeaders::for_gemini_json_request(Some(api_key.clone()));
            let gem_hdrs_none = HttpHeaders::for_gemini_json_request(None);
            prop_assert_eq!(gem_hdrs_some.len(), 2);
            prop_assert_eq!(gem_hdrs_none.len(), 1);
            prop_assert_eq!(HttpHeaders::default(), HttpHeaders::empty());
            prop_assert_eq!(gem_hdrs_some.clone(), gem_hdrs_some);

            let too_many_hdrs = vec![HttpHeader::content_type_json(); MAX_HTTP_HEADERS + 1];
            if let Err(herr) = HttpHeaders::try_new(too_many_hdrs) {
                prop_assert_eq!(&herr.clone(), &herr);
                prop_assert!(herr.to_string().contains("exceeds maximum"));
            }

            if let Ok(mixed_hdrs) = HttpHeaders::try_new(vec![
                plain_hdr,
                non_sens_bearer,
                non_sens_key,
                HttpHeader::authorization_bearer(bearer.clone()),
            ]) {
                let req_dbg = format!(
                    "{:?}",
                    HttpRequest {
                        url: https_url.clone(),
                        headers: mixed_hdrs,
                        body: req_body.clone(),
                        timeout_secs: TimeoutSecs::const_new::<10>(),
                    }
                );
                prop_assert!(req_dbg.contains(&plain_val));
                prop_assert!(req_dbg.contains("<redacted>"));
                prop_assert!(!req_dbg.contains(&secret));
            }

            for err in [
                TransportError::TimedOut("t".to_owned()),
                TransportError::IoFailed("i".to_owned()),
                TransportError::UnconfirmedTermination("u".to_owned()),
                TransportError::InvalidResponse("r".to_owned()),
                TransportError::InsecureAuthorizationEndpoint,
                TransportError::RequestBodyTooLarge { actual: 9, max: 4 },
                TransportError::NoScriptedResponse,
                TransportError::TransportPanicked,
            ] {
                prop_assert!(!err.to_string().is_empty());
            }

            // 2. transport/wrappers.rs & ports.rs: unify SharedHttpTransport<FakeHttpTransport, SystemClock>
            //    and FakeHttpTransport / ThreadedHttpTransportSpawner<FakeHttpTransport, SystemClock> so
            //    every branch of each generic helper is covered inside ONE concrete instantiation!
            let base_req = HttpRequest {
                url: https_url.clone(),
                headers: HttpHeaders::for_json_request(Some(bearer.clone())),
                body: req_body.clone(),
                timeout_secs: TimeoutSecs::const_new::<5>(),
            };
            let mut fake = FakeHttpTransport::new();
            fake.push_error(TransportError::TimedOut("scripted".to_owned()));
            let mut threaded_fake = fake.prepare_threaded_with(&base_req, FakeHttpTransport::new());
            prop_assert_eq!(
                threaded_fake.post_json(&base_req),
                Err(TransportError::TimedOut("scripted".to_owned()))
            );
            // Cover all 4 (cancelled, budget) arms + cancelled=true on FakeHttpTransport (transport/ports.rs).
            let c_true = AtomicBool::new(true);
            let c_false = AtomicBool::new(false);
            let mut fake_ports = FakeHttpTransport::with_responses([
                Ok(HttpResponse { status_code: HttpStatusCode::OK, body: resp_body.clone() }),
                Ok(HttpResponse { status_code: HttpStatusCode::OK, body: resp_body.clone() }),
                Ok(HttpResponse { status_code: HttpStatusCode::OK, body: resp_body.clone() }),
                Ok(HttpResponse { status_code: HttpStatusCode::OK, body: resp_body.clone() }),
            ]);
            prop_assert_eq!(fake_ports.post_json_cancellable(&base_req, &c_true), Ok(None));
            prop_assert!(fake_ports.post_json_with_stop_handle(&base_req, Some(1_000), Some(&c_false)).is_ok());
            prop_assert!(fake_ports.post_json_with_stop_handle(&base_req, None, Some(&c_false)).is_ok());
            prop_assert!(fake_ports.post_json_with_stop_handle(&base_req, Some(1_000), None).is_ok());
            prop_assert!(fake_ports.post_json_with_stop_handle(&base_req, None, None).is_ok());

            // SharedHttpTransport<FakeHttpTransport, SystemClock>: cover inspect Ok/poison, notify Some/None,
            // post_locked_response Ok/0-budget/poison, post_json_with_stop_handle Ok/pre-cancel/wait-cancel/0-budget/poison!
            let mut shared = SharedHttpTransport::new(FakeHttpTransport::with_responses([
                Ok(HttpResponse { status_code: HttpStatusCode::OK, body: resp_body.clone() }),
                Ok(HttpResponse { status_code: HttpStatusCode::OK, body: resp_body.clone() }),
            ]));
            let _ = shared.clock();
            prop_assert_eq!(shared.inspect(FakeHttpTransport::remaining), Ok(2));
            prop_assert!(shared.post_json(&base_req).is_ok());
            let (sig_tx, sig_rx) = mpsc::sync_channel(1);
            shared.set_after_pre_lock_signal(sig_tx);
            prop_assert!(shared.post_json_with_budget(&base_req, 0).is_err());
            prop_assert!(sig_rx.try_recv().is_ok());
            prop_assert_eq!(shared.post_json_with_stop_handle(&base_req, None, Some(&c_true)).ok(), Some(None));
            prop_assert!(shared.post_json_with_stop_handle(&base_req, Some(0), Some(&c_false)).is_err());
            prop_assert!(shared.post_json_with_stop_handle(&base_req, Some(5_000), Some(&c_false)).is_ok());

            // Cancelled while waiting on SharedHttpTransport<FakeHttpTransport, SystemClock> mutex!
            let shared_wait = SharedHttpTransport::new(FakeHttpTransport::with_responses([Ok(
                HttpResponse { status_code: HttpStatusCode::OK, body: resp_body.clone() },
            )]));
            let cancel_flag = std::sync::Arc::new(AtomicBool::new(false));
            let (pre_tx, pre_rx) = mpsc::sync_channel(1);
            shared_wait.set_after_pre_lock_signal(pre_tx);
            let (hold_tx, hold_rx) = mpsc::sync_channel(1);
            let (rel_tx, rel_rx) = mpsc::sync_channel(1);
            let holder = shared_wait.clone();
            let holder_t = thread::spawn(move || {
                drop(holder.inspect(|_| {
                    let _ = hold_tx.send(());
                    let _ = rel_rx.recv();
                }));
            });
            let _ = hold_rx.recv();
            let mut waiter = shared_wait.clone();
            let wait_req = base_req.clone();
            let wait_flag = std::sync::Arc::clone(&cancel_flag);
            let waiter_t = thread::spawn(move || {
                waiter.post_json_with_stop_handle(&wait_req, None, Some(&wait_flag))
            });
            let _ = pre_rx.recv();
            cancel_flag.store(true, AtomicOrdering::Release);
            let _ = rel_tx.send(());
            drop(holder_t.join());
            let waiter_res = waiter_t.join();
            prop_assert!(matches!(waiter_res, Ok(Ok(None))), "cancelled while waiting on lock");

            // Poisoned SharedHttpTransport<FakeHttpTransport, SystemClock> mutex across inspect(remaining),
            // post_json, and post_json_with_stop_handle!
            let poisoned = SharedHttpTransport::new(FakeHttpTransport::new());
            let p_clone = poisoned.clone();
            drop(
                thread::spawn(move || {
                    drop(p_clone.inspect(|transport| {
                        assert_eq!(transport.remaining(), usize::MAX);
                    }));
                })
                .join(),
            );
            prop_assert!(poisoned.inspect(FakeHttpTransport::remaining).is_err());
            let mut p_mut = poisoned.clone();
            prop_assert!(p_mut.post_json(&base_req).is_err());
            prop_assert!(p_mut.post_json_with_stop_handle(&base_req, None, None).is_err());

            // 3. transport/ports.rs: Orphan::Many, adopt_transport_failure_stop_handle, default trait methods!
            let mut orphan_box = BoxedSpawnedHttpRequest::new(Box::new(ConfirmingStop(true)));
            prop_assert!(orphan_box.try_confirm_stopped(FailedTries::Many));
            let adopted = adopt_transport_failure_stop_handle(TransportFailure::with_unconfirmed_stop(
                TransportError::UnconfirmedTermination("adopt".to_owned()),
                BoxedSpawnedHttpRequest::new(Box::new(ConfirmingStop(true))),
            ));
            prop_assert!(matches!(adopted, TransportError::UnconfirmedTermination(_)));

            let mut min_t = MinimalHttpTransport { body: resp_body.clone() };
            prop_assert_eq!(min_t.post_json_cancellable(&base_req, &c_true), Ok(None));
            prop_assert!(min_t.post_json_with_stop_handle(&base_req, Some(1_000), None).is_ok());
            prop_assert!(min_t.post_json_with_stop_handle(&base_req, None, None).is_ok());

            for mode in 0u8..3 {
                let mut sp = MinimalStopPoll { mode, body: resp_body.clone() };
                let st = sp.poll_stop_status();
                match mode {
                    0 => prop_assert!(matches!(st, HttpStopStatus::ConfirmedWithResponse(_))),
                    1 => prop_assert_eq!(st, HttpStopStatus::StillRunning),
                    _ => prop_assert_eq!(st, HttpStopStatus::Inconclusive),
                }
            }
            let mut min_sp = MinimalSpawner { body: resp_body.clone() };
            prop_assert_eq!(min_sp.max_timeout_secs(), None);
            prop_assert!(min_sp.spawn_post_json_with_budget(&base_req, 1_000).is_ok());
            prop_assert!(min_sp.spawn_post_json_with_stop_handle(&base_req, Some(1_000)).is_ok());
            prop_assert!(min_sp.spawn_post_json_with_stop_handle(&base_req, None).is_ok());

            // 4. transport/curl_codec.rs: security, limits, errors, escaping, stdout parsing, stop status!
            let insecure_api_req = HttpRequest {
                url: http_url,
                headers: HttpHeaders::for_gemini_json_request(Some(api_key.clone())),
                body: req_body.clone(),
                timeout_secs: TimeoutSecs::const_new::<5>(),
            };
            prop_assert_eq!(
                validate_transport_security(&insecure_api_req),
                Err(TransportError::InsecureAuthorizationEndpoint)
            );
            let lim1 = encode_curl_stdin_with_limit("abcdef".to_owned(), 3);
            prop_assert!(
                matches!(lim1, Err(TransportError::RequestBodyTooLarge { actual: 6, max: 3 })),
                "stdin exceeding max_bytes must fail"
            );
            let lim2 = encode_curl_stdin_with_limit("x".repeat(MAX_COMMAND_STDIN_BYTES + 1), usize::MAX);
            prop_assert!(
                matches!(lim2, Err(TransportError::RequestBodyTooLarge { .. })),
                "stdin exceeding MAX_COMMAND_STDIN_BYTES must fail"
            );
            prop_assert!(build_curl_command_spec(&ProgramName::CURL, &base_req).is_ok());
            prop_assert!(build_curl_command_spec_with_limit(&ProgramName::CURL, &insecure_api_req, 1024).is_err());
            prop_assert!(build_curl_command_spec_with_limit(&ProgramName::CURL, &base_req, 4).is_err());

            let out_28 = interpret_curl_output(&ProcessOutput::new(
                ProcessExit::Exited(ExitCode::const_new::<28>()),
                String::new(),
                String::new(),
            ));
            prop_assert!(matches!(out_28, Err(TransportError::TimedOut(_))), "exit 28 is TimedOut");
            let out_7 = interpret_curl_output(&ProcessOutput::new(
                ProcessExit::Exited(ExitCode::const_new::<7>()),
                String::new(),
                String::new(),
            ));
            prop_assert!(matches!(out_7, Err(TransportError::IoFailed(_))), "exit 7 is IoFailed");

            for perr in [
                ProcessError::TimedOut { timeout: CliTimeoutSecs::const_new::<5>() },
                ProcessError::SpawnFailed { program: "curl".to_owned(), detail: "enoent".to_owned() },
                ProcessError::IoFailed("io".to_owned()),
                ProcessError::UnconfirmedTermination("uc".to_owned()),
                ProcessError::TooManyOrphans,
                ProcessError::IncompleteOutput("inc".to_owned()),
                ProcessError::NoScriptedResponse,
                ProcessError::RunnerPanicked,
            ] {
                drop(map_process_error(&perr));
            }

            let mclock = Arc::new(ManualClock::new());
            let t0 = mclock.now();
            let prep_zero = prepare_curl_dispatch_with_clock_and_limit(&ProgramName::CURL, &base_req, None, Some(0), t0, &mclock, &mut || {}, 1024);
            prop_assert!(matches!(prep_zero, Err(TransportError::TimedOut(_))), "zero budget is TimedOut");
            prop_assert_eq!(
                prepare_curl_dispatch_with_clock_and_limit(&ProgramName::CURL, &insecure_api_req, None, None, t0, &mclock, &mut || {}, 1024).err(),
                Some(TransportError::InsecureAuthorizationEndpoint)
            );
            let prep_big = prepare_curl_dispatch_with_clock_and_limit(&ProgramName::CURL, &base_req, None, None, t0, &mclock, &mut || {}, 4);
            prop_assert!(matches!(prep_big, Err(TransportError::RequestBodyTooLarge { .. })), "small limit fails");
            let mclock_adv = Arc::clone(&mclock);
            let prep_spent = prepare_curl_dispatch_with_clock_and_limit(
                &ProgramName::CURL,
                &base_req,
                None,
                Some(500),
                t0,
                &mclock,
                &mut || {
                    let _ = mclock_adv.advance_millis(500);
                },
                MAX_COMMAND_STDIN_BYTES,
            );
            prop_assert!(matches!(prep_spent, Err(TransportError::TimedOut(_))), "spent budget is TimedOut");

            // Exercise map_curl_stop_status via real sealed ThreadedProcessSpawner(FakeProcessRunner) stop statuses!
            let mut fake_stop_runner = FakeProcessRunner::new();
            fake_stop_runner.push_stdout("ok\n200");
            fake_stop_runner.push_output(ProcessOutput::new(
                ProcessExit::Exited(ExitCode::const_new::<7>()),
                String::new(),
                String::new(),
            ));
            fake_stop_runner.push_error(ProcessError::TimedOut { timeout: CliTimeoutSecs::const_new::<1>() });
            let mut curl_stop_spawner =
                CurlHttpTransport::new(symbiote_adapter_cli::ThreadedProcessSpawner::new(fake_stop_runner));
            if let Ok(mut h_ok) = curl_stop_spawner.spawn_post_json(&base_req) {
                while matches!(h_ok.poll_stop_status(), HttpStopStatus::StillRunning) {
                    thread::yield_now();
                }
            }
            if let Ok(mut h_fail) = curl_stop_spawner.spawn_post_json(&base_req) {
                while matches!(h_fail.poll_stop_status(), HttpStopStatus::StillRunning) {
                    thread::yield_now();
                }
            }
            if let Ok(mut h_err) = curl_stop_spawner.spawn_post_json(&base_req) {
                while matches!(h_err.poll_stop_status(), HttpStopStatus::StillRunning) {
                    thread::yield_now();
                }
            }
            prop_assert_eq!(map_curl_stop_status(ProcessStopStatus::StillRunning), HttpStopStatus::StillRunning);
            prop_assert_eq!(map_curl_stop_status(ProcessStopStatus::Inconclusive), HttpStopStatus::Inconclusive);

            let esc_body = HttpBody::from_str("a\\b\"c\nd\re\tf")
                .map_err(|err| TestCaseError::fail(format!("valid HttpBody failed: {err}")))?;
            let esc = escape_curl_config_value(CurlConfigValue::HttpBody(&esc_body));
            prop_assert_eq!(esc, r#"a\\b\"c\nd\re\tf"#);
            let esc_url = escape_curl_config_value(CurlConfigValue::EndpointUrl(&https_url));
            prop_assert_eq!(esc_url, https_url.as_str());
            let cfg_with_ct = build_curl_stdin_config(&HttpRequest {
                url: https_url,
                headers: HttpHeaders::for_gemini_json_request(Some(api_key)),
                body: req_body,
                timeout_secs: TimeoutSecs::const_new::<5>(),
            });
            prop_assert!(cfg_with_ct.contains("Content-Type: application/json"));
            prop_assert!(cfg_with_ct.contains("x-goog-api-key:"));

            prop_assert!(parse_curl_stdout("no-newline").is_err());
            prop_assert!(parse_curl_stdout("body\nnot-a-code").is_err());
            prop_assert!(parse_curl_stdout("body\n999").is_err());
            prop_assert!(parse_curl_stdout("body\n0").is_err());

            // 5. transport.rs: map_process_failure, CurlHttpTransport, CurlSpawnedRequest, ThreadedHttpHandle, ThreadedHttpTransportSpawner!
            let mpf_some = map_process_failure(ProcessFailure::Unconfirmed {
                error: ProcessError::UnconfirmedTermination("x".to_owned()),
                stop_handle: Some(symbiote_adapter_cli::BoxedSpawnedProcess::new(Box::new(DummySpawnedProc {
                    mode: 0,
                    kill_ok: true,
                }))),
            });
            prop_assert!(
                matches!(mpf_some, TransportFailure::Unconfirmed { stop_handle: Some(_), .. }),
                "unconfirmed with handle preserved"
            );
            let mpf_none = map_process_failure(ProcessFailure::Unconfirmed {
                error: ProcessError::UnconfirmedTermination("y".to_owned()),
                stop_handle: None,
            });
            prop_assert!(
                matches!(mpf_none, TransportFailure::Unconfirmed { stop_handle: None, .. }),
                "unconfirmed without handle preserved"
            );

            let mut curl_t = CurlHttpTransport::with_clock(FakeProcessRunner::new(), Arc::new(ManualClock::new()));
            let _ = curl_t.program();
            let _ = curl_t.clock();
            curl_t.runner_mut().push_stdout("ok\n200");
            prop_assert_eq!(curl_t.max_timeout_secs(), None);
            prop_assert!(curl_t.post_json_with_budget(&base_req, 1_500).is_ok());
            // Empty FakeProcessRunner triggers run_with_env_policy Err (transport.rs:169,261)!
            prop_assert!(curl_t.post_json(&base_req).is_err());
            drop(curl_t.prepare_threaded(&base_req));
            drop(curl_t.prepare_threaded(&insecure_api_req));
            curl_t.runner_mut().push_stdout("ok\n200");
            prop_assert!(curl_t.post_json_cancellable(&base_req, &c_false).is_ok());
            prop_assert_eq!(curl_t.post_json_cancellable(&base_req, &c_true), Ok(None));
            curl_t.runner_mut().push_stdout("ok\n200");
            prop_assert!(curl_t.post_json_cancellable_with_budget(&base_req, 5_000, &c_false).is_ok());
            prop_assert!(curl_t.post_json_with_stop_handle(&insecure_api_req, None, None).is_err());

            let mut none_curl = CurlHttpTransport::new(ReturningNoneRunner {
                mode: ToggleRunnerMode::None,
            });
            prop_assert!(none_curl.post_json(&base_req).is_err());
            prop_assert!(none_curl.post_json(&insecure_api_req).is_err());
            prop_assert_eq!(none_curl.post_json_cancellable(&base_req, &c_true), Ok(None));
            none_curl.runner_mut().mode = ToggleRunnerMode::Ok;
            prop_assert!(none_curl.post_json_cancellable(&base_req, &c_false).ok().flatten().is_some());
            none_curl.runner_mut().mode = ToggleRunnerMode::Err;
            prop_assert!(none_curl.post_json(&base_req).is_err());

            let mut sp_curl = CurlHttpTransport::new(FailingSpawnRunner { should_fail: true });
            prop_assert_eq!(
                HttpTransportSpawner::max_timeout_secs(&sp_curl),
                Some(TimeoutSecs::const_new::<30>())
            );
            prop_assert!(sp_curl.spawn_post_json_with_budget(&base_req, 5_000).is_err());
            prop_assert!(sp_curl.spawn_post_json_with_stop_handle(&insecure_api_req, None).is_err());
            sp_curl.runner_mut().should_fail = false;
            prop_assert!(sp_curl.spawn_post_json_with_budget(&base_req, 5_000).is_ok());

            for (mode, kill_ok) in [(0, true), (1, false), (2, true)] {
                let mut csr = CurlSpawnedRequest {
                    handle: DummySpawnedProc { mode, kill_ok },
                };
                drop(csr.try_poll());
                prop_assert_eq!(csr.cancel().is_ok(), kill_ok);
            }

            // reap_joined_http_worker when handle_rx is dropped without sending + with_signal(None).
            let (htx, hrx) = mpsc::sync_channel::<thread::JoinHandle<()>>(1);
            drop(htx);
            let (etx, _erx) = mpsc::sync_channel::<()>(1);
            reap_joined_http_worker(&hrx, &etx);
            let (htx2, hrx2) = mpsc::sync_channel::<thread::JoinHandle<()>>(1);
            drop(htx2);
            reap_joined_http_worker_with_signal(&hrx2, &etx, None);

            // ThreadedHttpTransportSpawner<FakeHttpTransport, SystemClock> budget + stop-handle + poll_stop_status
            // ConfirmedWithResponse (transport.rs:471-472, 614-620; ports.rs:335)!
            let mut spawner_sys = ThreadedHttpTransportSpawner::new(FakeHttpTransport::with_responses([
                Ok(HttpResponse { status_code: HttpStatusCode::OK, body: resp_body.clone() }),
                Ok(HttpResponse { status_code: HttpStatusCode::OK, body: resp_body.clone() }),
            ]));
            if let Ok(mut h_sys) = spawner_sys.spawn_post_json_with_budget(&base_req, 5_000) {
                loop {
                    match h_sys.poll_stop_status() {
                        HttpStopStatus::StillRunning => thread::yield_now(),
                        HttpStopStatus::ConfirmedWithResponse(_) => break,
                        other => {
                            prop_assert!(false, "unexpected stop status: {other:?}");
                            break;
                        }
                    }
                }
                // Cancel after already Stopped -> Ok(()) (transport.rs:514-515)!
                prop_assert_eq!(h_sys.cancel(), Ok(()));
            }
            if let Ok(mut h_sys2) = spawner_sys.spawn_post_json_with_stop_handle(&base_req, None) {
                while matches!(h_sys2.poll_stop_status(), HttpStopStatus::StillRunning) {
                    thread::yield_now();
                }
            }

            let sp_clock = Arc::new(ManualClock::new());
            // 1. Normal non-zero budget + accessors + thread-spawn failures on UnifiedPropTransport + Arc<ManualClock>.
            let mut sp_ok = ThreadedHttpTransportSpawner::with_clock(
                UnifiedPropTransport { mode: ScriptedMode::ImmediateOk },
                Arc::clone(&sp_clock),
            );
            let _ = sp_ok.transport();
            let _ = sp_ok.transport_mut();
            let _ = sp_ok.clock();
            prop_assert_eq!(sp_ok.max_timeout_secs(), None);
            let mut calls = 0usize;
            let sp_fail1 = sp_ok.spawn_inner_with_thread_spawner(&base_req, None, None, &mut |_| {
                Err(io::Error::other("no thread"))
            });
            prop_assert!(sp_fail1.is_err(), "reaper spawn failure must return Err");
            let (jtx_fail2, jrx_fail2) = mpsc::sync_channel(1);
            let sp_fail2 = sp_ok.spawn_inner_with_thread_spawner(
                &base_req,
                None,
                Some(jtx_fail2),
                &mut |task| {
                    calls += 1;
                    if calls == 1 {
                        thread::Builder::new().spawn(task)
                    } else {
                        Err(io::Error::other("no worker"))
                    }
                },
            );
            prop_assert!(sp_fail2.is_err(), "worker spawn failure must return Err");
            prop_assert_eq!(jrx_fail2.recv_timeout(std::time::Duration::from_secs(5)), Ok(()));
            let (jtx_ok, jrx_ok) = mpsc::sync_channel(1);
            if let Ok(mut h_ok) = sp_ok.spawn_post_json_with_join_signal(&base_req, Some(5_000), jtx_ok) {
                let _ = jrx_ok.recv();
                prop_assert!(matches!(h_ok.try_poll(), Ok(Some(_))));
            }

            // 2. Zero-budget worker thread (remaining_ms == 0).
            let mut sp_zero = ThreadedHttpTransportSpawner::with_clock(
                UnifiedPropTransport { mode: ScriptedMode::ImmediateOk },
                Arc::clone(&sp_clock),
            );
            let (jtx_z, jrx_z) = mpsc::sync_channel(1);
            if let Ok(mut h_z) = sp_zero.spawn_post_json_with_join_signal(&base_req, Some(0), jtx_z) {
                let _ = jrx_z.recv();
                let dbg_h = format!("{h_z:?}");
                prop_assert!(dbg_h.contains("ThreadedHttpHandle"));
                prop_assert!(!h_z.is_cancelled());
                prop_assert!(matches!(h_z.try_poll(), Err(TransportError::TimedOut(_))));
                // Second try_poll hits "already completed"!
                prop_assert!(matches!(h_z.try_poll(), Err(TransportError::IoFailed(_))));
            }

            // 3. Pre-cancelled before worker runs (cancelled_worker == true at entry).
            let (go_tx, go_rx) = mpsc::sync_channel::<()>(1);
            let mut sp_cancel = ThreadedHttpTransportSpawner::with_clock(
                UnifiedPropTransport { mode: ScriptedMode::ImmediateOk },
                Arc::clone(&sp_clock),
            );
            let mut spawn_n = 0usize;
            let mut go_rx_opt = Some(go_rx);
            if let Ok(mut h_c) = sp_cancel.spawn_inner_with_thread_spawner(&base_req, None, None, &mut |task| {
                spawn_n += 1;
                if spawn_n == 2 {
                    let rx = go_rx_opt.take();
                    thread::Builder::new().spawn(move || {
                        if let Some(rx) = rx {
                            let _ = rx.recv();
                        }
                        task();
                    })
                } else {
                    thread::Builder::new().spawn(task)
                }
            }) {
                drop(h_c.cancel());
                let _ = go_tx.send(());
                while matches!(h_c.poll_stop_status(), HttpStopStatus::StillRunning) {
                    thread::yield_now();
                }
                // Stopped(_, None) while previously running -> exited without response!
                prop_assert!(matches!(h_c.try_poll(), Err(TransportError::IoFailed(_))));
            }

            // 4. Cancelled WHILE post_json_with_stop_handle is running (cancelled_worker == true after call -> without_result)!
            let (entered_tx, entered_rx) = mpsc::sync_channel::<()>(1);
            let (release_tx, release_rx) = mpsc::sync_channel::<()>(1);
            let mut sp_mid = ThreadedHttpTransportSpawner::with_clock(
                UnifiedPropTransport {
                    mode: ScriptedMode::WaitThenOk(
                        Arc::new(std::sync::Mutex::new(Some(release_rx))),
                        entered_tx,
                    ),
                },
                Arc::clone(&sp_clock),
            );
            let (jtx_mid, jrx_mid) = mpsc::sync_channel(1);
            if let Ok(mut h_mid) = sp_mid.spawn_post_json_with_join_signal(&base_req, Some(5_000), jtx_mid) {
                let _ = entered_rx.recv();
                drop(h_mid.cancel());
                let _ = release_tx.send(());
                let _ = jrx_mid.recv();
                prop_assert_eq!(h_mid.poll_stop_status(), HttpStopStatus::ConfirmedStopped);
            }

            // 5. Unconfirmed without stop handle: try_poll twice + cancel Err!
            let mut sp_u_none = ThreadedHttpTransportSpawner::with_clock(
                UnifiedPropTransport {
                    mode: ScriptedMode::Unconfirmed { with_handle: false, confirm_cancel: false },
                },
                Arc::clone(&sp_clock),
            );
            let (jtx_u1, jrx_u1) = mpsc::sync_channel(1);
            if let Ok(mut h_u1) = sp_u_none.spawn_post_json_with_join_signal(&base_req, None, jtx_u1) {
                let _ = jrx_u1.recv();
                prop_assert!(matches!(h_u1.try_poll(), Err(TransportError::UnconfirmedTermination(_))));
                prop_assert!(matches!(h_u1.try_poll(), Err(TransportError::UnconfirmedTermination(_))));
                prop_assert!(matches!(h_u1.cancel(), Err(TransportError::UnconfirmedTermination(_))));
            }

            // 6. Unconfirmed WITH confirming stop handle (Ok) and denying stop handle (Err)!
            let mut sp_u_ok = ThreadedHttpTransportSpawner::with_clock(
                UnifiedPropTransport {
                    mode: ScriptedMode::Unconfirmed { with_handle: true, confirm_cancel: true },
                },
                Arc::clone(&sp_clock),
            );
            let (jtx_u2, jrx_u2) = mpsc::sync_channel(1);
            if let Ok(mut h_u2) = sp_u_ok.spawn_post_json_with_join_signal(&base_req, None, jtx_u2) {
                let _ = jrx_u2.recv();
                prop_assert_eq!(h_u2.cancel(), Ok(()));
                prop_assert_eq!(h_u2.poll_stop_status(), HttpStopStatus::ConfirmedStopped);
            }
            let mut sp_u_deny = ThreadedHttpTransportSpawner::with_clock(
                UnifiedPropTransport {
                    mode: ScriptedMode::Unconfirmed { with_handle: true, confirm_cancel: false },
                },
                sp_clock,
            );
            let (jtx_u3, jrx_u3) = mpsc::sync_channel(1);
            if let Ok(mut h_u3) = sp_u_deny.spawn_post_json_with_join_signal(&base_req, None, jtx_u3) {
                let _ = jrx_u3.recv();
                prop_assert!(h_u3.cancel().is_err());
            }
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(2))]

        #[test]
        fn parse_curl_stdout_rejects_body_exceeding_max_response_bytes(ch in b'a'..=b'z') {
            let mut raw = String::with_capacity(MAX_HTTP_RESPONSE_BODY_BYTES + 8);
            for _ in 0..=MAX_HTTP_RESPONSE_BODY_BYTES {
                raw.push(char::from(ch));
            }
            raw.push_str("\n200");
            prop_assert!(matches!(
                parse_curl_stdout(&raw),
                Err(TransportError::InvalidResponse(_))
            ));
            prop_assert_eq!(
                crate::transport::curl_codec::clamp_cli_timeout_to_http(Some(
                    symbiote_adapter_cli::CliTimeoutSecs::const_new::<601>()
                )),
                Some(TimeoutSecs::const_new::<600>())
            );
            prop_assert_eq!(crate::transport::curl_codec::cli_timeout_from_u16(0), None);
            prop_assert_eq!(
                crate::transport::curl_codec::curl_process_limit(
                    10_000,
                    Some(symbiote_adapter_cli::CliTimeoutSecs::const_new::<5>())
                ),
                (symbiote_adapter_cli::CliTimeoutSecs::const_new::<5>(), 5_000)
            );
            prop_assert!(HttpHeaders::empty().as_slice().is_empty());
        }
    }
}
