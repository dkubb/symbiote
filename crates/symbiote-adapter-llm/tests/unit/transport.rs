#![expect(
    clippy::disallowed_methods,
    reason = "tests exercise real OS clocks, threads, or subprocess fixtures"
)]

use core::num::NonZeroU16;
use core::str::FromStr;
use std::collections::{BTreeSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
use std::sync::{Arc, Barrier, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use symbiote_adapter_cli::{
    CommandSpec, ExitCode, FakeProcessRunner, ProcessError, ProcessExit, ProcessOutput,
    ProcessSpawner, ProgramName, SpawnedProcess,
};

use super::{
    CurlHttpTransport, FakeHttpTransport, HttpBody, HttpHeader, HttpHeaderName,
    HttpHeaderPlainValue, HttpHeaderValue, HttpHeaders, HttpRequest, HttpResponse,
    HttpResponseBody, HttpStatusCode, HttpTransport, HttpTransportSpawner, MAX_HTTP_HEADERS,
    MAX_HTTP_RESPONSE_BODY_BYTES, SpawnedHttpRequest, ThreadedHttpTransportSpawner, TransportError,
    cli_timeout_from_u16,
};
use crate::config::{BearerToken, EndpointUrl, GeminiApiKey, TimeoutSecs};

fn try_body(raw: impl Into<String>) -> Option<HttpResponseBody> {
    HttpResponseBody::try_new(raw.into()).ok()
}

fn push_ok_body(transport: &mut FakeHttpTransport, raw: impl Into<String>) {
    let body = HttpResponseBody::try_new(raw.into());
    assert!(body.is_ok());
    if let Ok(body) = body {
        transport.push_json_ok(body);
    }
}

fn sample_request(headers: Vec<HttpHeader>, body: &str) -> Option<HttpRequest> {
    let url = EndpointUrl::from_str("https://api.example.com/v1/responses").ok()?;
    let headers = HttpHeaders::try_new(headers).ok()?;
    let body = HttpBody::from_str(body).ok()?;
    Some(HttpRequest { url, headers, body, timeout_secs: TimeoutSecs::const_new::<30>() })
}

mod http_status_code {
    use super::*;

    #[test]
    fn validates_range_and_classifies_success_and_timeout() {
        assert_eq!(HttpStatusCode::OK.as_u16(), 200);
        assert!(HttpStatusCode::OK.is_success());
        assert!(!HttpStatusCode::OK.is_timeout());

        assert_eq!(HttpStatusCode::REQUEST_TIMEOUT.as_u16(), 408);
        assert!(!HttpStatusCode::REQUEST_TIMEOUT.is_success());
        assert!(HttpStatusCode::REQUEST_TIMEOUT.is_timeout());

        assert!(HttpStatusCode::const_new::<299>().is_success());
        assert!(!HttpStatusCode::const_new::<199>().is_success());
        assert!(!HttpStatusCode::const_new::<300>().is_success());

        assert!(NonZeroU16::new(99).is_some_and(|nz| HttpStatusCode::try_new(nz).is_err()));
        assert!(NonZeroU16::new(600).is_some_and(|nz| HttpStatusCode::try_new(nz).is_err()));
        assert!(schemars::schema_for!(HttpStatusCode).as_object().is_some());

        assert!(HttpResponseBody::try_new(String::new()).is_ok());
        assert!(HttpResponseBody::try_new("x".repeat(MAX_HTTP_RESPONSE_BODY_BYTES + 1)).is_err());
        assert_eq!(cli_timeout_from_u16(0), None);
        assert_eq!(
            cli_timeout_from_u16(1).map(symbiote_adapter_cli::CliTimeoutSecs::as_u16),
            Some(1)
        );
        assert_eq!(cli_timeout_from_u16(3_601), None);
    }
}

mod http_headers {
    use super::*;

    #[test]
    fn redacts_gemini_api_key_headers_and_encodes_curl_stdin_safely() {
        assert_eq!(HttpHeaderName::X_GOOG_API_KEY.as_str(), "x-goog-api-key");
        assert_eq!(HttpHeaderName::X_GOOG_API_KEY.clone(), HttpHeaderName::X_GOOG_API_KEY);
        if let Ok(api_key) = GeminiApiKey::from_str("AIza-secret-header-val") {
            let api_val = HttpHeaderValue::ApiKey(api_key.clone());
            assert_eq!(api_val.clone(), api_val);
            let val_dbg = format!("{api_val:?}");
            assert_eq!(val_dbg, "ApiKey(<redacted>)");
            assert!(!val_dbg.contains("AIza-secret-header-val"));

            let headers_with_key = HttpHeaders::for_gemini_json_request(Some(api_key.clone()));
            assert_eq!(headers_with_key.len(), 2);
            assert_eq!(
                headers_with_key.as_slice(),
                &[HttpHeader::content_type_json(), HttpHeader::gemini_api_key(api_key.clone())]
            );
            let header_dbg = format!("{:?}", headers_with_key[1]);
            assert!(!header_dbg.contains("AIza-secret-header-val"));
            assert!(header_dbg.contains("<redacted>"));
            let headers_without_key = HttpHeaders::for_gemini_json_request(None);
            assert_eq!(headers_without_key.len(), 1);

            let custom_api_header = HttpHeader {
                name: HttpHeaderName::from_str("X-Custom-Key")
                    .unwrap_or(HttpHeaderName::X_GOOG_API_KEY),
                value: HttpHeaderValue::ApiKey(api_key),
            };
            if let (Ok(url), Ok(body), Ok(hdrs)) = (
                EndpointUrl::from_str(
                    "https://generativelanguage.googleapis.com/v1beta/models/gemini-2.5-pro:generateContent",
                ),
                HttpBody::from_str("{}"),
                HttpHeaders::try_new(vec![custom_api_header]),
            ) {
                let req = HttpRequest {
                    url,
                    headers: hdrs,
                    body: body.clone(),
                    timeout_secs: TimeoutSecs::const_new::<30>(),
                };
                let req_dbg = format!("{req:?}");
                assert!(!req_dbg.contains("AIza-secret-header-val"));
                assert!(req_dbg.contains("<redacted>"));

                let gemini_req = HttpRequest {
                    url: req.url,
                    headers: headers_with_key,
                    body,
                    timeout_secs: TimeoutSecs::const_new::<30>(),
                };
                let stdin_cfg = crate::transport::build_curl_stdin_config(&gemini_req);
                assert!(stdin_cfg.contains("header = \"x-goog-api-key: AIza-secret-header-val\""));
                assert!(!stdin_cfg.contains("Bearer AIza-secret-header-val"));
            }
            if let (Ok(insecure_url), Ok(body), Ok(key)) = (
                EndpointUrl::from_str(
                    "http://api.example.com/v1beta/models/gemini-2.5-pro:generateContent",
                ),
                HttpBody::from_str("{}"),
                GeminiApiKey::from_str("AIza-insecure"),
            ) {
                let insecure_req = HttpRequest {
                    url: insecure_url,
                    headers: HttpHeaders::for_gemini_json_request(Some(key)),
                    body,
                    timeout_secs: TimeoutSecs::const_new::<30>(),
                };
                assert_eq!(
                    crate::transport::validate_transport_security(&insecure_req),
                    Err(TransportError::InsecureAuthorizationEndpoint)
                );
            }
        }
    }

    #[test]
    fn rejects_crlf_injection_and_enforces_header_count_bound() {
        assert_eq!(HttpHeaderName::CONTENT_TYPE.as_str(), "Content-Type");
        assert_eq!(HttpHeaderName::AUTHORIZATION.as_str(), "Authorization");
        assert_eq!(HttpHeaderName::CONTENT_TYPE.to_string(), "Content-Type");
        assert!(format!("{:?}", HttpHeaderName::CONTENT_TYPE).contains("Content-Type"));

        let custom_ct = HttpHeaderName::from_str("Content-Type");
        assert_eq!(custom_ct.as_ref().ok(), Some(&HttpHeaderName::CONTENT_TYPE));

        let mut names = BTreeSet::new();
        assert!(names.insert(HttpHeaderName::CONTENT_TYPE));
        assert!(names.insert(HttpHeaderName::AUTHORIZATION));
        assert!(!names.insert(
            HttpHeaderName::from_str("Content-Type").unwrap_or(HttpHeaderName::AUTHORIZATION)
        ));
        if let Ok(custom_name) = HttpHeaderName::from_str("X-Trace-Id") {
            let cloned_name = custom_name.clone();
            assert_eq!(custom_name.partial_cmp(&cloned_name), Some(core::cmp::Ordering::Equal));
            assert_eq!(
                HttpHeaderName::AUTHORIZATION.partial_cmp(&HttpHeaderName::CONTENT_TYPE),
                Some(core::cmp::Ordering::Less)
            );
            let mut hashed_names = std::collections::HashSet::new();
            assert!(hashed_names.insert(HttpHeaderName::CONTENT_TYPE));
            assert!(hashed_names.insert(cloned_name));
            assert!(!hashed_names.insert(custom_name));
        }

        for bad_name in ["", "Bad Name", "X-Bad:Colon", "X-Bad\r\nEvil"] {
            let err = HttpHeaderName::try_new(bad_name);
            assert!(err.as_ref().is_err_and(|e| !e.to_string().is_empty()));
            if let Err(e) = err {
                let dyn_err: &dyn core::error::Error = &e;
                assert_eq!(dyn_err.to_string(), e.to_string());
            }
        }

        assert_eq!(HttpHeaderPlainValue::APPLICATION_JSON.as_str(), "application/json");
        assert_eq!(HttpHeaderPlainValue::APPLICATION_JSON.to_string(), "application/json");
        assert!(
            format!("{:?}", HttpHeaderPlainValue::APPLICATION_JSON).contains("application/json")
        );
        let custom_json = HttpHeaderPlainValue::from_str("application/json");
        assert_eq!(custom_json.as_ref().ok(), Some(&HttpHeaderPlainValue::APPLICATION_JSON));

        let mut vals = BTreeSet::new();
        assert!(vals.insert(HttpHeaderPlainValue::APPLICATION_JSON));
        if let Ok(other) = HttpHeaderPlainValue::from_str("text/plain") {
            let cloned_val = other.clone();
            assert_eq!(other.partial_cmp(&cloned_val), Some(core::cmp::Ordering::Equal));
            let mut hashed_vals = std::collections::HashSet::new();
            assert!(hashed_vals.insert(HttpHeaderPlainValue::APPLICATION_JSON));
            assert!(hashed_vals.insert(cloned_val));
            assert!(!hashed_vals.insert(other.clone()));
            assert!(vals.insert(other));
        }

        for bad_val in ["", "   ", "ok\r\nEvil: 1", "line1\nline2"] {
            let err = HttpHeaderPlainValue::try_new(bad_val);
            assert!(err.as_ref().is_err_and(|e| !e.to_string().is_empty()));
            if let Err(e) = err {
                let dyn_err: &dyn core::error::Error = &e;
                assert_eq!(dyn_err.to_string(), e.to_string());
            }
        }

        assert!(HttpHeaders::empty().is_empty());
        assert_eq!(HttpHeaders::default(), HttpHeaders::empty());
        let too_many =
            HttpHeaders::try_new(vec![HttpHeader::content_type_json(); MAX_HTTP_HEADERS + 1]);
        assert!(too_many.as_ref().is_err_and(|e| !e.to_string().is_empty()));
        if let Err(err) = too_many {
            let cloned_err = err.clone();
            assert_eq!(cloned_err, err);
            let dyn_err: &dyn core::error::Error = &err;
            assert_eq!(dyn_err.to_string(), err.to_string());
        }
        assert!(HttpBody::try_new(String::new()).is_err());
    }
}

mod http_request {
    use super::*;

    #[test]
    fn debug_redacts_bearer_and_authorization_headers_case_insensitively() {
        let checked = BearerToken::from_str("sk-secret-123")
            .ok()
            .zip(HttpHeaderName::from_str("authorization").ok())
            .zip(HttpHeaderPlainValue::from_str("Bearer sk-secret-456").ok())
            .zip(HttpHeaderName::from_str("X-Custom-Token").ok())
            .zip(BearerToken::from_str("sk-secret-789").ok())
            .and_then(|((((tok1, lower_auth), raw_auth_val), custom_name), tok3)| {
                sample_request(
                    vec![
                        HttpHeader::content_type_json(),
                        HttpHeader::authorization_bearer(tok1),
                        HttpHeader::plain(lower_auth, raw_auth_val),
                        HttpHeader { name: custom_name, value: HttpHeaderValue::Bearer(tok3) },
                    ],
                    r#"{"model":"gpt-5.4"}"#,
                )
            })
            .map(|req| {
                let debug_text = format!("{req:?}");
                assert!(!debug_text.contains("sk-secret-123"));
                assert!(!debug_text.contains("sk-secret-456"));
                assert!(!debug_text.contains("sk-secret-789"));
                assert!(debug_text.contains("application/json"));
                assert!(debug_text.contains("<redacted>"));

                let val_debug = format!("{:?}", req.headers[1].value);
                assert_eq!(val_debug, "Bearer(<redacted>)");
                let plain_debug = format!("{:?}", req.headers[0].value);
                assert!(plain_debug.contains("application/json"));

                // Direct HttpHeader and HttpHeaders Debug MUST also redact plain
                // Authorization and other sensitive authentication headers.
                let direct_auth_debug = format!("{:?}", req.headers[2]);
                assert!(!direct_auth_debug.contains("sk-secret-456"));
                assert!(direct_auth_debug.contains("<redacted>"));
                let headers_debug = format!("{:?}", req.headers);
                assert!(!headers_debug.contains("sk-secret-123"));
                assert!(!headers_debug.contains("sk-secret-456"));
                assert!(!headers_debug.contains("sk-secret-789"));
                assert!(headers_debug.contains("application/json"));

                for sensitive in [
                    "Authorization",
                    "proxy-authorization",
                    "X-Api-Key",
                    "api-key",
                    "X-Auth-Token",
                    "Cookie",
                    "Set-Cookie",
                ] {
                    if let (Ok(name), Ok(val)) = (
                        HttpHeaderName::from_str(sensitive),
                        HttpHeaderPlainValue::from_str("sk-sensitive-canary"),
                    ) {
                        let hdr = HttpHeader::plain(name, val);
                        let hdr_debug = format!("{hdr:?}");
                        assert!(!hdr_debug.contains("sk-sensitive-canary"));
                        assert!(hdr_debug.contains("<redacted>"));
                    }
                }
            });
        assert_eq!(checked, Some(()));
    }
}

mod transport_error {
    use super::*;

    #[test]
    fn displays_all_variants() {
        let variants = [
            TransportError::TimedOut("deadline".to_owned()),
            TransportError::IoFailed("refused".to_owned()),
            TransportError::InvalidResponse("bad status".to_owned()),
            TransportError::InsecureAuthorizationEndpoint,
            TransportError::RequestBodyTooLarge { actual: 4_194_305, max: 4_194_304 },
            TransportError::NoScriptedResponse,
            TransportError::TransportPanicked,
        ];
        for err in variants {
            assert_ne!(err.to_string(), "");
            let dyn_err: &dyn core::error::Error = &err;
            assert_eq!(dyn_err.to_string(), err.to_string());
        }
        let unconfirmed = TransportError::UnconfirmedTermination("stuck".to_owned());
        assert!(unconfirmed.to_string().contains("stuck"));
    }

    #[test]
    fn validates_verin_domain_serde_from_str_and_transport_error_helpers() {
        use symbiote_adapter_cli::{ProcessError, ProcessFailure};

        use super::super::{
            CustomHeaderName, CustomHeaderPlainValue, MAX_HTTP_RESPONSE_BODY_BYTES,
            TransportFailure, adopt_transport_failure_stop_handle, map_process_error,
            map_process_failure, parse_curl_stdout,
        };

        assert_eq!(HttpStatusCode::from_str("200"), Ok(HttpStatusCode::OK));
        assert!(HttpStatusCode::from_str("999").is_err());
        assert!(HttpStatusCode::from_str("abc").is_err());
        assert!(serde_json::from_str::<HttpStatusCode>("\"bad\"").is_err());

        assert!(serde_json::from_str::<CustomHeaderName>("\"X-Custom\"").is_ok());
        assert!(serde_json::from_str::<CustomHeaderName>("123").is_err());
        assert!(serde_json::from_str::<CustomHeaderPlainValue>("\"plain\"").is_ok());
        assert!(serde_json::from_str::<CustomHeaderPlainValue>("123").is_err());
        assert!(serde_json::from_str::<HttpBody>("\"{}\"").is_ok());
        assert!(serde_json::from_str::<HttpBody>("123").is_err());
        assert!(serde_json::from_str::<HttpResponseBody>("\"{}\"").is_ok());
        assert!(serde_json::from_str::<HttpResponseBody>("123").is_err());

        assert_eq!(
            map_process_error(&ProcessError::RunnerPanicked),
            TransportError::TransportPanicked
        );
        assert_eq!(
            map_process_error(&ProcessError::IncompleteOutput("stdout".to_owned())),
            TransportError::IoFailed("curl process output is incomplete".to_owned())
        );
        assert_eq!(
            map_process_error(&ProcessError::TooManyOrphans),
            TransportError::IoFailed(
                "no process was started: too many earlier ones can't be confirmed as stopped"
                    .to_owned()
            )
        );
        assert_eq!(
            map_process_error(&ProcessError::NoScriptedResponse),
            TransportError::IoFailed("curl runner had no scripted response".to_owned())
        );
        let mapped_none = map_process_failure(ProcessFailure::Unconfirmed {
            error: ProcessError::UnconfirmedTermination("still live".to_owned()),
            stop_handle: None,
        });
        assert!(matches!(
            mapped_none,
            TransportFailure::Unconfirmed {
                error: TransportError::UnconfirmedTermination(_),
                stop_handle: None,
            }
        ));

        let adopted_none = adopt_transport_failure_stop_handle(TransportFailure::Unconfirmed {
            error: TransportError::UnconfirmedTermination("no handle".to_owned()),
            stop_handle: None,
        });
        assert_eq!(adopted_none, TransportError::UnconfirmedTermination("no handle".to_owned()));

        let oversized = format!("{}\n200", "a".repeat(MAX_HTTP_RESPONSE_BODY_BYTES + 1));
        assert!(matches!(parse_curl_stdout(&oversized), Err(TransportError::InvalidResponse(_))));
    }
}

mod fake_http_transport {
    use super::*;

    mod push_json_ok {
        use super::*;

        #[test]
        fn enqueues_http_200_response_with_bounded_body() {
            let mut transport = FakeHttpTransport::new();
            let checked = sample_request(vec![], r#"{"a":1}"#)
                .zip(try_body(r#"{"id":"ok_1"}"#))
                .map(|(req, body)| {
                    transport.push_json_ok(body.clone());
                    assert_eq!(transport.remaining(), 1);
                    assert_eq!(
                        transport.post_json(&req),
                        Ok(HttpResponse { status_code: HttpStatusCode::OK, body })
                    );
                    assert_eq!(transport.remaining(), 0);
                });
            assert_eq!(checked, Some(()));
        }
    }

    #[test]
    fn replays_scripted_responses_and_records_requests() {
        let mut transport = FakeHttpTransport::new();
        assert_eq!(transport.remaining(), 0);
        assert_eq!(transport.recorded(), []);

        push_ok_body(&mut transport, r#"{"id":"r1"}"#);
        if let Some(body) = try_body("busy") {
            transport.push_response(HttpResponse {
                status_code: HttpStatusCode::const_new::<503>(),
                body,
            });
        }
        transport.push_error(TransportError::TimedOut("slow".to_owned()));
        assert_eq!(transport.remaining(), 3);

        let checked = sample_request(vec![], r#"{"a":1}"#)
            .zip(sample_request(vec![], r#"{"b":2}"#))
            .zip(sample_request(vec![], r#"{"c":3}"#))
            .zip(sample_request(vec![], r#"{"d":4}"#))
            .zip(try_body(r#"{"id":"r1"}"#))
            .zip(try_body("busy"))
            .map(|(((((req_a, req_b), req_c), req_d), body_r1), body_busy)| {
                assert_eq!(
                    transport.post_json(&req_a),
                    Ok(HttpResponse { status_code: HttpStatusCode::OK, body: body_r1 })
                );
                assert_eq!(
                    transport.post_json(&req_b),
                    Ok(HttpResponse {
                        status_code: HttpStatusCode::const_new::<503>(),
                        body: body_busy,
                    })
                );
                assert_eq!(
                    transport.post_json(&req_c),
                    Err(TransportError::TimedOut("slow".to_owned()))
                );
                assert_eq!(transport.post_json(&req_d), Err(TransportError::NoScriptedResponse));
                assert_eq!(transport.remaining(), 0);
                assert_eq!(transport.recorded(), &[req_a, req_b, req_c, req_d]);
            });
        assert_eq!(checked, Some(()));

        if let Some(body) = try_body("created") {
            let preloaded = FakeHttpTransport::with_responses([Ok(HttpResponse {
                status_code: HttpStatusCode::const_new::<201>(),
                body,
            })]);
            assert_eq!(preloaded.remaining(), 1);
        }
    }
}

mod curl_http_transport {
    use super::*;

    #[test]
    fn exposes_program_and_runner_accessors() {
        let mut transport = CurlHttpTransport::new(FakeProcessRunner::new());
        assert_eq!(transport.program(), &ProgramName::CURL);
        assert_eq!(transport.runner().remaining(), 0);
        transport.runner_mut().push_stdout("{}\n200");
        assert_eq!(transport.runner().remaining(), 1);

        let custom = ProgramName::from_str("curl-custom")
            .ok()
            .map(|prog| CurlHttpTransport::with_program(prog, FakeProcessRunner::new()));
        assert_eq!(custom.as_ref().map(|t| t.program().as_str()), Some("curl-custom"));
    }

    mod env_policy {
        use symbiote_adapter_cli::ChildEnvPolicy;

        use super::*;

        #[test]
        fn enforces_network_proxy_and_ca_without_secrets() {
            let transport = CurlHttpTransport::new(FakeProcessRunner::new());
            let policy = transport.env_policy();
            assert_eq!(policy, ChildEnvPolicy::network_proxy_and_ca());
            assert!(!policy.allows_any_secret());
        }
    }

    mod http_transport {
        use super::*;

        mod post_json {
            use symbiote_adapter_cli::{
                ChildEnvPolicy, CliTimeoutSecs, CommandArgs, CommandStdin, ProcessFailure,
                ProcessRunner,
            };

            use super::*;

            #[test]
            fn records_network_proxy_and_ca_policy_and_handles_empty_output() {
                struct NoneOutputRunner;
                impl ProcessRunner for NoneOutputRunner {
                    fn run(&mut self, _spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
                        Ok(ProcessOutput::new(ProcessExit::SUCCESS, String::new(), String::new()))
                    }

                    fn run_with_env_policy(
                        &mut self,
                        _spec: &CommandSpec,
                        _env_policy: &ChildEnvPolicy,
                        _timeout: Option<CliTimeoutSecs>,
                        _budget_ms: Option<u64>,
                        _cancelled: Option<&AtomicBool>,
                    ) -> Result<Option<ProcessOutput>, ProcessFailure> {
                        Ok(None)
                    }
                }

                let mut runner = FakeProcessRunner::new();
                for _ in 0..4 {
                    runner.push_stdout("{\"id\":\"resp_env\",\"status\":\"completed\"}\n200");
                }
                let shared = symbiote_adapter_cli::SharedProcessRunner::new(runner);
                let mut transport = CurlHttpTransport::new(shared.clone());

                let checked = sample_request(vec![], "{\"ok\":true}").map(|req| {
                    let cancel = AtomicBool::new(false);
                    assert!(transport.post_json(&req).is_ok());
                    assert!(transport.post_json_with_budget(&req, 5_000).is_ok());
                    assert!(
                        transport
                            .post_json_cancellable_with_budget(&req, 5_000, &cancel)
                            .is_ok()
                    );

                    let mut spawner_transport = CurlHttpTransport::new(
                        symbiote_adapter_cli::ThreadedProcessSpawner::new(shared.clone()),
                    );
                    assert_eq!(spawner_transport.max_timeout_secs(), None);
                    let spawned = spawner_transport.spawn_post_json_with_budget(&req, 5_000);
                    assert!(spawned.is_ok());
                    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
                    if let Ok(mut handle) = spawned {
                        loop {
                            if let Ok(Some(_)) = handle.try_poll() {
                                break;
                            }
                            assert!(std::time::Instant::now() < deadline);
                            std::thread::yield_now();
                        }
                    }

                    let recorded =
                        shared.inspect(|inner| inner.recorded_env_policies().to_vec()).ok();
                    assert_eq!(
                        recorded,
                        Some(vec![ChildEnvPolicy::network_proxy_and_ca(); 4])
                    );

                    let mut none_runner = NoneOutputRunner;
                    let dummy_spec = CommandSpec {
                        program: ProgramName::CURL,
                        args: CommandArgs::empty(),
                        stdin: CommandStdin::empty(),
                        working_dir: None,
                    };
                    assert!(none_runner.run(&dummy_spec).is_ok());
                    let mut none_transport = CurlHttpTransport::new(none_runner);
                    assert!(matches!(
                        none_transport.post_json(&req),
                        Err(TransportError::IoFailed(msg)) if msg.contains("without captured output")
                    ));
                });
                assert_eq!(checked, Some(()));
            }

            #[test]
            fn passes_headers_and_body_via_stdin_config_never_argv() {
                let mut runner = FakeProcessRunner::new();
                runner.push_stdout("{\"id\":\"resp_1\",\"status\":\"completed\"}\n200");
                let mut transport = CurlHttpTransport::new(runner);

                let checked = BearerToken::from_str("sk-never-in-argv")
                    .ok()
                    .and_then(|token| {
                        sample_request(
                            vec![HttpHeader::authorization_bearer(token)],
                            "{\"text\":\"line1\\nline2\t\r\n\\\"quoted\\\"\"}",
                        )
                    })
                    .map(|req| {
                        let resp = transport.post_json(&req);
                        assert_eq!(
                            resp.as_ref().map(|r| (r.status_code, r.body.as_str())),
                            Ok((
                                HttpStatusCode::OK,
                                "{\"id\":\"resp_1\",\"status\":\"completed\"}"
                            ))
                        );

                        let specs = transport.runner().recorded();
                        assert_eq!(specs.len(), 1);
                        let spec = &specs[0];
                        assert_eq!(spec.program.as_str(), "curl");
                        assert!(spec.args.iter().any(|arg| arg == "-K"));
                        assert!(spec.args.iter().any(|arg| arg == "-"));
                        let max_time_idx = spec.args.iter().position(|arg| arg == "--max-time");
                        assert!(max_time_idx.is_some());
                        if let Some(idx) = max_time_idx {
                            let raw_max_time =
                                spec.args.get(idx + 1).and_then(|s| s.parse::<f64>().ok());
                            assert!(
                                raw_max_time.is_some_and(|v| v > 0.0 && v <= 30.0),
                                "unexpected --max-time value: {:?}",
                                spec.args.get(idx + 1)
                            );
                        }
                        // Credentials and payload MUST NOT appear in process argv or Debug/Display formatting.
                        assert!(!spec.args.iter().any(|arg| arg.contains("sk-never-in-argv")));
                        assert!(!spec.args.iter().any(|arg| arg.contains("Authorization")));
                        assert!(!spec.args.iter().any(|arg| arg.contains("line1")));
                        let spec_debug = format!("{spec:?}");
                        let stdin_display = spec.stdin.to_string();
                        assert!(spec_debug.contains("<redacted"));
                        assert!(!spec_debug.contains("sk-never-in-argv"));
                        assert!(!stdin_display.contains("sk-never-in-argv"));
                        // Headers and body travel via stdin config.
                        assert!(
                            spec.stdin.contains("url = \"https://api.example.com/v1/responses\"")
                        );
                        assert!(spec.stdin.contains("header = \"Content-Type: application/json\""));
                        assert!(
                            spec.stdin
                                .contains("header = \"Authorization: Bearer sk-never-in-argv\"")
                        );
                        assert!(spec.stdin.contains("data-raw = "));
                        assert!(spec.stdin.contains("\\t"));
                        assert!(spec.stdin.contains("\\r"));
                        assert!(spec.stdin.contains("\\n"));
                        assert!(spec.stdin.contains("\\\\"));
                        assert!(spec.stdin.contains("\\\""));
                    });
                assert_eq!(checked, Some(()));
            }

            #[test]
            fn does_not_duplicate_explicit_content_type_header() {
                let mut runner = FakeProcessRunner::new();
                runner.push_stdout("{}\n200");
                let mut transport = CurlHttpTransport::new(runner);

                let checked = HttpHeaderPlainValue::from_str("application/json; charset=utf-8")
                    .ok()
                    .and_then(|val| {
                        sample_request(
                            vec![HttpHeader::plain(HttpHeaderName::CONTENT_TYPE, val)],
                            "{}",
                        )
                    })
                    .map(|req| {
                        assert!(transport.post_json(&req).is_ok());
                        let stdin = transport.runner().recorded()[0].stdin.as_str();
                        assert_eq!(stdin.matches("Content-Type").count(), 1);
                    });
                assert_eq!(checked, Some(()));
            }

            #[test]
            fn transmits_maximum_valid_http_request_with_escaped_body_and_headers() {
                let mut runner = FakeProcessRunner::new();
                runner.push_stdout("{\"id\":\"resp_max\",\"status\":\"completed\"}\n200");
                let mut transport = CurlHttpTransport::new(runner);

                let url_prefix = "https://example.com/";
                let max_url = format!("{url_prefix}{}", "a".repeat(2_048 - url_prefix.len()));
                let max_secret = format!("{}\"", "\\".repeat(4_095));
                let body_prefix = "{\"p\":\"";
                let body_suffix = "\"}";
                let inner_len =
                    crate::transport::MAX_HTTP_BODY_BYTES - body_prefix.len() - body_suffix.len();
                let max_body =
                    format!("{body_prefix}{}{body_suffix}", "\\\"ab".repeat(inner_len / 4));
                assert_eq!(max_url.len(), 2_048);
                assert_eq!(max_body.len(), crate::transport::MAX_HTTP_BODY_BYTES);

                let checked = EndpointUrl::try_new(max_url)
                    .ok()
                    .zip(BearerToken::try_new(max_secret).ok())
                    .zip(HttpBody::try_new(max_body).ok())
                    .and_then(|((url, token), body)| {
                        let headers =
                            HttpHeaders::try_new(vec![
                                HttpHeader::authorization_bearer(token);
                                MAX_HTTP_HEADERS
                            ])
                            .ok()?;
                        Some(HttpRequest {
                            url,
                            headers,
                            body,
                            timeout_secs: TimeoutSecs::const_new::<30>(),
                        })
                    })
                    .map(|req| {
                        let resp = transport.post_json(&req);
                        assert_eq!(
                            resp.as_ref().map(|r| (r.status_code, r.body.as_str())),
                            Ok((
                                HttpStatusCode::OK,
                                "{\"id\":\"resp_max\",\"status\":\"completed\"}"
                            ))
                        );
                        let recorded = transport.runner().recorded();
                        assert_eq!(recorded.len(), 1);
                        assert!(recorded[0].stdin.len() > 262_144);
                        assert!(recorded[0].stdin.contains("data-raw = "));
                    });
                assert_eq!(checked, Some(()));
            }

            #[test]
            fn transmits_maximum_escaped_responses_request_dto_without_overflow() {
                let mut runner = FakeProcessRunner::new();
                runner.push_stdout("{\"id\":\"resp_dto\",\"status\":\"completed\"}\n200");
                let mut transport = CurlHttpTransport::new(runner);

                // Maximum PromptText (131_072 bytes) + SystemInstructions (32_768 bytes)
                // filled with control characters that JSON-escape 6x (\u0001).
                let max_prompt = format!("a{}b", "\x01".repeat(131_070));
                let max_instructions = format!("c{}d", "\x01".repeat(32_766));
                let checked = EndpointUrl::from_str("https://api.example.com/v1")
                    .ok()
                    .zip(crate::config::ModelName::from_str("gpt-5.4").ok())
                    .zip(crate::config::SystemInstructions::try_new(max_instructions).ok())
                    .zip(symbiote_provider_contract::PromptText::try_new(max_prompt).ok())
                    .and_then(|(((url, model), instructions), prompt)| {
                        let cfg = crate::config::OpenResponsesConfig::new(url, model)
                            .with_instructions(instructions);
                        let dto = crate::gateway::build_responses_request(&cfg, &prompt);
                        let body = HttpBody::try_new(dto.to_json_value().to_string()).ok()?;
                        let responses_url = cfg.validate_responses_endpoint().ok()?;
                        Some(HttpRequest {
                            url: responses_url,
                            headers: HttpHeaders::empty(),
                            body,
                            timeout_secs: cfg.timeout_secs,
                        })
                    })
                    .map(|req| {
                        assert!(req.body.as_str().len() > 980_000);
                        assert!(transport.post_json(&req).is_ok());
                        assert_eq!(transport.runner().recorded().len(), 1);
                    });
                assert_eq!(checked, Some(()));
            }

            #[test]
            fn maps_timeouts_errors_and_invalid_status() {
                let mut runner = FakeProcessRunner::new();
                runner.push_error(ProcessError::SpawnFailed {
                    program: "curl".to_owned(),
                    detail: "missing".to_owned(),
                });
                runner.push_output(ProcessOutput::new(
                    ProcessExit::Exited(ExitCode::const_new::<28>()),
                    String::new(),
                    "Operation timed out Authorization: Bearer sk-stderr-leak".to_owned(),
                ));
                runner.push_output(ProcessOutput::new(
                    ProcessExit::Exited(ExitCode::const_new::<28>()),
                    String::new(),
                    "   ".to_owned(),
                ));
                runner.push_output(ProcessOutput::new(
                    ProcessExit::Exited(ExitCode::const_new::<7>()),
                    String::new(),
                    "Failed to connect sk-connect-leak".to_owned(),
                ));
                runner.push_output(ProcessOutput::new(
                    ProcessExit::Exited(ExitCode::const_new::<56>()),
                    String::new(),
                    String::new(),
                ));
                runner.push_stdout("no-newline-status");
                runner.push_stdout("body\nnot-a-number sk-stdout-leak");
                runner.push_stdout("body\n000");

                let mut transport = CurlHttpTransport::new(runner);

                let checked = sample_request(vec![], "{}").map(|ok_req| {
                    assert!(matches!(
                        transport.post_json(&ok_req),
                        Err(TransportError::IoFailed(_))
                    ));
                    assert_eq!(
                        transport.post_json(&ok_req),
                        Err(TransportError::TimedOut("curl operation timed out".to_owned()))
                    );
                    assert_eq!(
                        transport.post_json(&ok_req),
                        Err(TransportError::TimedOut("curl operation timed out".to_owned()))
                    );
                    assert!(matches!(
                        transport.post_json(&ok_req),
                        Err(TransportError::IoFailed(ref detail))
                            if detail == "curl exit code 7"
                                && !detail.contains("sk-connect-leak")
                    ));
                    assert!(matches!(
                        transport.post_json(&ok_req),
                        Err(TransportError::IoFailed(ref detail))
                            if detail == "curl exit code 56"
                    ));
                    assert!(matches!(
                        transport.post_json(&ok_req),
                        Err(TransportError::InvalidResponse(_))
                    ));
                    assert!(matches!(
                        transport.post_json(&ok_req),
                        Err(TransportError::InvalidResponse(ref detail))
                            if !detail.contains("sk-stdout-leak")
                    ));
                    assert!(matches!(
                        transport.post_json(&ok_req),
                        Err(TransportError::InvalidResponse(_))
                    ));
                });
                assert_eq!(checked, Some(()));
            }

            #[test]
            fn rejects_plaintext_non_loopback_auth_headers_at_transport_layer() {
                let mut runner = FakeProcessRunner::new();
                runner.push_stdout("{}\n200");
                runner.push_stdout("{}\n200");
                let mut transport = CurlHttpTransport::new(runner);

                let checked = EndpointUrl::from_str("http://api.example.com/v1/responses")
                    .ok()
                    .zip(EndpointUrl::from_str("http://127.0.0.1:8080/v1/responses").ok())
                    .zip(BearerToken::from_str("sk-plaintext-guard").ok())
                    .zip(HttpHeaderName::from_str("X-Api-Key").ok())
                    .zip(HttpHeaderPlainValue::from_str("sk-plain-key").ok())
                    .zip(HttpBody::from_str("{}").ok())
                    .and_then(
                        |(((((remote_http, loopback_http), token), api_key), plain_val), body)| {
                            let bearer_headers =
                                HttpHeaders::try_new(vec![HttpHeader::authorization_bearer(
                                    token.clone(),
                                )])
                                .ok()?;
                            let plain_auth_headers =
                                HttpHeaders::try_new(vec![HttpHeader::plain(api_key, plain_val)])
                                    .ok()?;
                            let loopback_headers =
                                HttpHeaders::try_new(vec![HttpHeader::authorization_bearer(token)])
                                    .ok()?;
                            let unauth_headers =
                                HttpHeaders::try_new(vec![HttpHeader::content_type_json()]).ok()?;
                            Some((
                                remote_http,
                                loopback_http,
                                body,
                                bearer_headers,
                                plain_auth_headers,
                                loopback_headers,
                                unauth_headers,
                            ))
                        },
                    )
                    .map(
                        |(
                            remote_http,
                            loopback_http,
                            body,
                            bearer_headers,
                            plain_auth_headers,
                            loopback_headers,
                            unauth_headers,
                        )| {
                            let bearer_req = HttpRequest {
                                url: remote_http.clone(),
                                headers: bearer_headers,
                                body: body.clone(),
                                timeout_secs: TimeoutSecs::const_new::<30>(),
                            };
                            assert_eq!(
                                transport.post_json(&bearer_req),
                                Err(TransportError::InsecureAuthorizationEndpoint)
                            );
                            let flag = AtomicBool::new(false);
                            assert_eq!(
                                transport.post_json_cancellable(&bearer_req, &flag),
                                Err(TransportError::InsecureAuthorizationEndpoint)
                            );
                            let plain_auth_req = HttpRequest {
                                url: remote_http.clone(),
                                headers: plain_auth_headers,
                                body: body.clone(),
                                timeout_secs: TimeoutSecs::const_new::<30>(),
                            };
                            assert_eq!(
                                transport.post_json(&plain_auth_req),
                                Err(TransportError::InsecureAuthorizationEndpoint)
                            );
                            assert_eq!(transport.runner().recorded().len(), 0);

                            // Loopback http:// with bearer token is permitted.
                            let loopback_req = HttpRequest {
                                url: loopback_http,
                                headers: loopback_headers,
                                body: body.clone(),
                                timeout_secs: TimeoutSecs::const_new::<30>(),
                            };
                            assert!(transport.post_json(&loopback_req).is_ok());

                            // Non-loopback http:// WITHOUT auth headers is permitted.
                            let unauth_req = HttpRequest {
                                url: remote_http,
                                headers: unauth_headers,
                                body,
                                timeout_secs: TimeoutSecs::const_new::<30>(),
                            };
                            assert!(transport.post_json(&unauth_req).is_ok());
                            assert_eq!(transport.runner().recorded().len(), 2);
                        },
                    );
                assert_eq!(checked, Some(()));
            }

            #[test]
            fn fails_closed_with_request_body_too_large_instead_of_truncating_stdin() {
                let oversized = "x".repeat(64);
                assert_eq!(
                    super::super::super::super::encode_curl_stdin_with_limit(oversized, 32),
                    Err(TransportError::RequestBodyTooLarge { actual: 64, max: 32 })
                );
                let huge = "y".repeat(symbiote_adapter_cli::MAX_COMMAND_STDIN_BYTES + 1);
                assert_eq!(
                    super::super::super::super::encode_curl_stdin_with_limit(
                        huge,
                        symbiote_adapter_cli::MAX_COMMAND_STDIN_BYTES + 10,
                    ),
                    Err(TransportError::RequestBodyTooLarge {
                        actual: symbiote_adapter_cli::MAX_COMMAND_STDIN_BYTES + 1,
                        max: symbiote_adapter_cli::MAX_COMMAND_STDIN_BYTES,
                    })
                );
                assert_eq!(HttpHeaders::for_json_request(None).len(), 1);
                if let Ok(tok) = BearerToken::from_str("sk-headers-test") {
                    assert_eq!(HttpHeaders::for_json_request(Some(tok)).len(), 2);
                }
            }
        }

        mod http_transport_spawner {
            use super::*;

            #[derive(Debug)]
            struct MockCurlProcess {
                polls: VecDeque<Result<Option<ProcessOutput>, ProcessError>>,
                killed: Arc<AtomicBool>,
                kill_error: Option<ProcessError>,
            }

            impl SpawnedProcess for MockCurlProcess {
                fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
                    self.polls.pop_front().unwrap_or(Ok(None))
                }

                fn kill(&mut self) -> Result<(), ProcessError> {
                    if let Some(err) = self.kill_error.take() {
                        return Err(err);
                    }
                    self.killed.store(true, AtomicOrdering::Release);
                    Ok(())
                }
            }

            #[derive(Debug, Default)]
            struct MockCurlSpawner {
                handles: VecDeque<Result<MockCurlProcess, ProcessError>>,
            }

            impl ProcessSpawner for MockCurlSpawner {
                type Handle = MockCurlProcess;

                fn spawn(&mut self, _spec: &CommandSpec) -> Result<Self::Handle, ProcessError> {
                    self.handles.pop_front().unwrap_or(Err(ProcessError::NoScriptedResponse))
                }
            }

            #[test]
            fn spawns_non_blocking_curl_handles_and_kills_process_on_cancel() {
                let killed_ok = Arc::new(AtomicBool::new(false));
                let killed_cancel = Arc::new(AtomicBool::new(false));
                let killed_err = Arc::new(AtomicBool::new(false));

                let mut spawner = MockCurlSpawner::default();
                spawner.handles.push_back(Ok(MockCurlProcess {
                    polls: VecDeque::from([
                        Ok(None),
                        Ok(Some(ProcessOutput::new(
                            ProcessExit::SUCCESS,
                            "{\"id\":\"r1\",\"status\":\"completed\"}\n200",
                            String::new(),
                        ))),
                    ]),
                    killed: Arc::clone(&killed_ok),
                    kill_error: None,
                }));
                spawner.handles.push_back(Ok(MockCurlProcess {
                    polls: VecDeque::from([Ok(None)]),
                    killed: Arc::clone(&killed_cancel),
                    kill_error: None,
                }));
                spawner.handles.push_back(Ok(MockCurlProcess {
                    polls: VecDeque::from([Ok(None)]),
                    killed: Arc::clone(&killed_err),
                    kill_error: Some(ProcessError::IoFailed("kill denied".to_owned())),
                }));
                spawner.handles.push_back(Err(ProcessError::SpawnFailed {
                    program: "curl".to_owned(),
                    detail: "missing".to_owned(),
                }));

                let mut transport = CurlHttpTransport::new(spawner);
                let checked = sample_request(Vec::new(), r#"{"model":"gpt-5.4"}"#).map(|req| {
                    let ok_call = transport.spawn_post_json(&req);
                    assert!(ok_call.is_ok());
                    if let Ok(mut handle) = ok_call {
                        assert_eq!(handle.try_poll(), Ok(None));
                        assert_eq!(
                            handle
                                .try_poll()
                                .as_ref()
                                .map(|o| o.as_ref().map(|r| (r.status_code, r.body.as_str()))),
                            Ok(Some((
                                HttpStatusCode::OK,
                                "{\"id\":\"r1\",\"status\":\"completed\"}"
                            )))
                        );
                    }

                    if let Ok(mut cancel_handle) = transport.spawn_post_json(&req) {
                        assert_eq!(cancel_handle.try_poll(), Ok(None));
                        assert_eq!(cancel_handle.cancel(), Ok(()));
                        assert!(killed_cancel.load(AtomicOrdering::Acquire));
                    }

                    if let Ok(mut err_handle) = transport.spawn_post_json(&req) {
                        assert!(matches!(
                            err_handle.cancel(),
                            Err(TransportError::IoFailed(ref detail))
                                if detail == "curl process I/O failed"
                                    && !detail.contains("kill denied")
                        ));
                        assert!(!killed_err.load(AtomicOrdering::Acquire));
                    }

                    assert!(matches!(
                        transport.spawn_post_json(&req),
                        Err(TransportError::IoFailed(_))
                    ));
                });
                assert_eq!(checked, Some(()));
            }
        }
    }

    struct MatrixProcHandle {
        steps: VecDeque<
            Result<Option<symbiote_adapter_cli::ProcessOutput>, symbiote_adapter_cli::ProcessError>,
        >,
    }

    impl symbiote_adapter_cli::SpawnedProcess for MatrixProcHandle {
        fn try_wait(
            &mut self,
        ) -> Result<Option<symbiote_adapter_cli::ProcessOutput>, symbiote_adapter_cli::ProcessError>
        {
            self.steps.pop_front().unwrap_or(Ok(None))
        }

        fn kill(&mut self) -> Result<(), symbiote_adapter_cli::ProcessError> {
            Ok(())
        }
    }

    #[derive(Clone)]
    enum RunnerReply {
        Ok,
        None,
        Err,
    }

    #[derive(Clone)]
    struct CancelAwareRunner {
        reply: RunnerReply,
    }

    impl symbiote_adapter_cli::ProcessRunner for CancelAwareRunner {
        fn run(
            &mut self,
            _spec: &symbiote_adapter_cli::CommandSpec,
        ) -> Result<symbiote_adapter_cli::ProcessOutput, symbiote_adapter_cli::ProcessError>
        {
            Ok(symbiote_adapter_cli::ProcessOutput::new(
                symbiote_adapter_cli::ProcessExit::SUCCESS,
                "{}\n200",
                "",
            ))
        }

        fn run_with_env_policy(
            &mut self,
            spec: &symbiote_adapter_cli::CommandSpec,
            _env_policy: &symbiote_adapter_cli::ChildEnvPolicy,
            _timeout: Option<symbiote_adapter_cli::CliTimeoutSecs>,
            _budget_ms: Option<u64>,
            _cancelled: Option<&AtomicBool>,
        ) -> Result<Option<symbiote_adapter_cli::ProcessOutput>, symbiote_adapter_cli::ProcessFailure>
        {
            match self.reply {
                RunnerReply::None => Ok(None),
                RunnerReply::Err => Err(symbiote_adapter_cli::ProcessFailure::from_error(
                    symbiote_adapter_cli::ProcessError::NoScriptedResponse,
                )),
                RunnerReply::Ok => self
                    .run(spec)
                    .map(Some)
                    .map_err(symbiote_adapter_cli::ProcessFailure::from_error),
            }
        }
    }

    #[test]
    fn covers_insecure_prepare_threaded_cancelled_and_spawned_err_paths() {
        use symbiote_adapter_cli::{ProcessError, ProcessOutput};

        use super::super::{CurlSpawnedRequest, TransportFailure};

        let checked = EndpointUrl::from_str("http://remote.example.com/v1/responses")
            .ok()
            .zip(BearerToken::from_str("sk-plaintext").ok())
            .zip(HttpBody::try_new(r#"{"a":1}"#.to_owned()).ok())
            .zip(sample_request(Vec::new(), r#"{"ok":1}"#))
            .map(|(((insecure_url, token), body), valid_req)| {
                let insecure_req = HttpRequest {
                    url: insecure_url,
                    headers: HttpHeaders::for_json_request(Some(token)),
                    body,
                    timeout_secs: TimeoutSecs::const_new::<10>(),
                };
                let mut curl_fake = CurlHttpTransport::new(FakeProcessRunner::new());
                let fallback = curl_fake.clone();
                let prepared = curl_fake.prepare_threaded_with(&insecure_req, fallback.clone());
                assert_eq!(prepared, fallback);

                let mut curl = CurlHttpTransport::new(CancelAwareRunner { reply: RunnerReply::Ok });
                let cancelled = AtomicBool::new(true);
                assert!(matches!(
                    curl.post_json_with_stop_handle(&valid_req, None, Some(&cancelled)),
                    Ok(None)
                ));
                let not_cancelled = AtomicBool::new(false);
                assert!(matches!(
                    curl.post_json_with_stop_handle(&insecure_req, None, Some(&not_cancelled)),
                    Err(TransportFailure::Terminal(TransportError::InsecureAuthorizationEndpoint))
                ));
                assert!(matches!(
                    curl.post_json_with_stop_handle(&valid_req, None, Some(&not_cancelled)),
                    Ok(Some(_))
                ));
                let mut curl_none =
                    CurlHttpTransport::new(CancelAwareRunner { reply: RunnerReply::None });
                assert!(matches!(
                    curl_none.post_json_with_stop_handle(&valid_req, None, Some(&not_cancelled)),
                    Ok(None)
                ));
                let mut curl_err =
                    CurlHttpTransport::new(CancelAwareRunner { reply: RunnerReply::Err });
                assert!(matches!(
                    curl_err.post_json_with_stop_handle(&valid_req, None, Some(&not_cancelled)),
                    Err(TransportFailure::Terminal(TransportError::IoFailed(_)))
                ));

                let mut spawned = CurlSpawnedRequest {
                    handle: MatrixProcHandle {
                        steps: VecDeque::from([
                            Ok(None),
                            Err(ProcessError::IoFailed("pipe".to_owned())),
                            Ok(Some(ProcessOutput::new(
                                symbiote_adapter_cli::ProcessExit::SUCCESS,
                                "{}\n200",
                                "",
                            ))),
                        ]),
                    },
                };
                assert_eq!(spawned.try_poll(), Ok(None));
                assert!(matches!(spawned.try_poll(), Err(TransportError::IoFailed(_))));
                assert!(matches!(spawned.try_poll(), Ok(Some(_))));
            });
        assert_eq!(checked, Some(()));
    }
}

mod threaded_http_transport_spawner {
    use super::*;

    #[derive(Clone)]
    struct BarrierHttpTransport {
        barrier: Arc<Barrier>,
        gate_rx: Arc<Mutex<Option<std::sync::mpsc::Receiver<()>>>>,
    }

    impl HttpTransport for BarrierHttpTransport {
        fn post_json(&mut self, request: &HttpRequest) -> Result<HttpResponse, TransportError> {
            let _ = self.barrier.wait();
            if let Ok(guard) = self.gate_rx.lock()
                && let Some(rx) = guard.as_ref()
            {
                let _ = rx.recv();
            }
            let body = HttpResponseBody::try_new(request.body.as_str().to_owned())
                .map_err(|err| TransportError::InvalidResponse(err.to_string()))?;
            Ok(HttpResponse { status_code: HttpStatusCode::OK, body })
        }
    }

    fn poll_http_until_done<H: SpawnedHttpRequest>(
        handle: &mut H,
        timeout: Duration,
    ) -> Result<HttpResponse, TransportError> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(resp) = handle.try_poll()? {
                return Ok(resp);
            }
            if Instant::now() >= deadline {
                return Err(TransportError::TimedOut(
                    "timed out waiting for HTTP response".to_owned(),
                ));
            }
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn runs_two_http_requests_concurrently_without_blocking_poll_and_supports_cancel() {
        let barrier = Arc::new(Barrier::new(2));
        let (gate_tx, gate_rx) = std::sync::mpsc::channel::<()>();
        let transport =
            BarrierHttpTransport { barrier, gate_rx: Arc::new(Mutex::new(Some(gate_rx))) };

        let mut spawner = ThreadedHttpTransportSpawner::new(transport);
        let _ = spawner.transport();
        let _ = spawner.transport_mut();

        let checked = sample_request(Vec::new(), r#"{"job":1}"#)
            .zip(sample_request(Vec::new(), r#"{"job":2}"#))
            .map(|(req_a, req_b)| {
                let h1 = spawner.spawn_post_json(&req_a);
                let h2 = spawner.spawn_post_json(&req_b);
                assert!(h1.is_ok());
                assert!(h2.is_ok());

                if let (Ok(mut handle_a), Ok(mut handle_b)) = (h1, h2) {
                    assert!(!handle_a.is_cancelled());
                    assert_eq!(handle_a.try_poll(), Ok(None));
                    assert_eq!(handle_b.try_poll(), Ok(None));

                    drop(gate_tx);

                    let resp_a = poll_http_until_done(&mut handle_a, Duration::from_secs(5));
                    let resp_b = poll_http_until_done(&mut handle_b, Duration::from_secs(5));
                    assert_eq!(resp_a.as_ref().map(|r| r.body.as_str()), Ok(r#"{"job":1}"#));
                    assert_eq!(resp_b.as_ref().map(|r| r.body.as_str()), Ok(r#"{"job":2}"#));
                    assert!(handle_a.try_poll().is_err());
                }

                let mut single_spawner =
                    ThreadedHttpTransportSpawner::new(FakeHttpTransport::new());
                if let Ok(mut handle) = single_spawner.spawn_post_json(&req_a) {
                    let deadline = Instant::now() + Duration::from_secs(5);
                    while handle.cancel().is_err() {
                        assert!(
                            Instant::now() < deadline,
                            "timed out waiting for cancelled HTTP worker thread to exit"
                        );
                        thread::sleep(Duration::from_millis(1));
                    }
                    assert!(handle.is_cancelled());
                    assert_eq!(
                        handle.poll_stop_status(),
                        super::super::HttpStopStatus::ConfirmedStopped
                    );
                    assert!(handle.try_poll().is_err());
                }
            });
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn advances_fake_http_transport_queue_and_records_requests_without_aliasing_clones() {
        let mut base_fake = FakeHttpTransport::new();
        push_ok_body(&mut base_fake, r#"{"value":"A"}"#);
        push_ok_body(&mut base_fake, r#"{"value":"B"}"#);
        let mut sync_clone = base_fake.clone();

        let mut spawner = ThreadedHttpTransportSpawner::new(base_fake);
        let checked = sample_request(Vec::new(), r#"{"step":1}"#)
            .zip(sample_request(Vec::new(), r#"{"step":2}"#))
            .map(|(req_1, req_2)| {
                if let Ok(mut handle_1) = spawner.spawn_post_json(&req_1) {
                    assert_eq!(
                        poll_http_until_done(&mut handle_1, Duration::from_secs(5))
                            .as_ref()
                            .map(|r| r.body.as_str()),
                        Ok(r#"{"value":"A"}"#)
                    );
                }
                if let Ok(mut handle_2) = spawner.spawn_post_json(&req_2) {
                    assert_eq!(
                        poll_http_until_done(&mut handle_2, Duration::from_secs(5))
                            .as_ref()
                            .map(|r| r.body.as_str()),
                        Ok(r#"{"value":"B"}"#)
                    );
                }
                assert_eq!(spawner.transport().remaining(), 0);
                assert_eq!(spawner.transport().recorded(), &[req_1.clone(), req_2.clone()]);

                // Deep-copied clone remains completely independent of the threaded spawner.
                assert_eq!(sync_clone.remaining(), 2);
                assert_eq!(sync_clone.recorded(), &[]);
                assert_eq!(
                    sync_clone.post_json(&req_1).as_ref().map(|r| r.body.as_str()),
                    Ok(r#"{"value":"A"}"#)
                );
                assert_eq!(
                    sync_clone.post_json(&req_2).as_ref().map(|r| r.body.as_str()),
                    Ok(r#"{"value":"B"}"#)
                );
            });
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn shares_scripted_queue_and_recorded_requests_through_shared_transport() {
        let mut fake = FakeHttpTransport::new();
        push_ok_body(&mut fake, r#"{"id":"first"}"#);
        push_ok_body(&mut fake, r#"{"id":"second"}"#);
        let shared = super::super::SharedHttpTransport::new(fake);
        let mut spawner = ThreadedHttpTransportSpawner::new(shared.clone());

        let checked = sample_request(Vec::new(), r#"{"req":1}"#)
            .zip(sample_request(Vec::new(), r#"{"req":2}"#))
            .map(|(req_1, req_2)| {
                let h1 = spawner.spawn_post_json(&req_1);
                let h2 = spawner.spawn_post_json(&req_2);
                assert!(h1.is_ok());
                assert!(h2.is_ok());
                if let (Ok(mut handle_1), Ok(mut handle_2)) = (h1, h2) {
                    let resp_1 = poll_http_until_done(&mut handle_1, Duration::from_secs(5));
                    let resp_2 = poll_http_until_done(&mut handle_2, Duration::from_secs(5));
                    let mut bodies = vec![
                        resp_1.map_or_else(|_| String::new(), |r| r.body.into_inner()),
                        resp_2.map_or_else(|_| String::new(), |r| r.body.into_inner()),
                    ];
                    bodies.sort();
                    assert_eq!(
                        bodies,
                        vec![r#"{"id":"first"}"#.to_owned(), r#"{"id":"second"}"#.to_owned()]
                    );
                }
            });
        assert_eq!(checked, Some(()));
        assert_eq!(shared.inspect(FakeHttpTransport::remaining), Ok(0));
        assert_eq!(shared.inspect(|transport| transport.recorded().len()), Ok(2));
    }

    #[test]
    fn returns_io_failed_when_shared_transport_lock_is_poisoned() {
        let shared = super::super::SharedHttpTransport::new(FakeHttpTransport::new());
        let poison_ref = shared.clone();
        drop(
            thread::spawn(move || {
                drop(poison_ref.inspect(|transport| {
                    assert_eq!(transport.remaining(), usize::MAX);
                }));
            })
            .join(),
        );

        let mut shared_transport = shared;
        let checked = sample_request(Vec::new(), r#"{"poison":true}"#).map(|req| {
            assert!(matches!(
                shared_transport.inspect(FakeHttpTransport::remaining),
                Err(TransportError::IoFailed(ref detail)) if detail.contains("poisoned")
            ));
            assert!(matches!(
                shared_transport.post_json(&req),
                Err(TransportError::IoFailed(ref detail)) if detail.contains("poisoned")
            ));
            let not_cancelled = AtomicBool::new(false);
            assert!(matches!(
                shared_transport.post_json_cancellable(&req, &not_cancelled),
                Err(TransportError::IoFailed(ref detail)) if detail.contains("poisoned")
            ));
        });
        assert_eq!(checked, Some(()));
    }

    struct GatedSharedTransport {
        inner: FakeHttpTransport,
        gate: Option<(std::sync::mpsc::SyncSender<()>, std::sync::mpsc::Receiver<()>)>,
    }

    impl HttpTransport for GatedSharedTransport {
        fn post_json(&mut self, request: &HttpRequest) -> Result<HttpResponse, TransportError> {
            if let Some((entered_tx, release_rx)) = self.gate.take() {
                let _ = entered_tx.send(());
                let _ = release_rx.recv();
            }
            self.inner.post_json(request)
        }
    }

    #[test]
    fn cancelled_work_waiting_on_shared_mutex_never_executes_after_unlock() {
        use std::sync::mpsc;

        let mut fake = FakeHttpTransport::new();
        push_ok_body(&mut fake, r#"{"id":"blocker"}"#);
        push_ok_body(&mut fake, r#"{"id":"first"}"#);
        push_ok_body(&mut fake, r#"{"id":"second"}"#);
        let (entered_tx, entered_rx) = mpsc::sync_channel::<()>(1);
        let (release_tx, release_rx) = mpsc::sync_channel::<()>(1);
        let (after_pre_lock_tx, after_pre_lock_rx) = mpsc::sync_channel::<()>(1);
        let shared = super::super::SharedHttpTransport::new(GatedSharedTransport {
            inner: fake,
            gate: Some((entered_tx, release_rx)),
        });
        let mut spawner = ThreadedHttpTransportSpawner::new(shared.clone());

        let checked = sample_request(Vec::new(), r#"{"req":"blocker"}"#)
            .zip(sample_request(Vec::new(), r#"{"req":"cancelled"}"#))
            .zip(sample_request(Vec::new(), r#"{"req":"live"}"#))
            .map(|((blocker_req, cancelled_req), live_req)| {
                let blocker_handle = spawner.spawn_post_json(&blocker_req);
                assert!(blocker_handle.is_ok());
                assert_eq!(entered_rx.recv_timeout(Duration::from_secs(5)), Ok(()));

                shared.set_after_pre_lock_signal(after_pre_lock_tx);
                let cancelled_handle = spawner.spawn_post_json(&cancelled_req);
                assert!(cancelled_handle.is_ok());
                assert_eq!(after_pre_lock_rx.recv_timeout(Duration::from_secs(5)), Ok(()));

                if let (Ok(mut blocker), Ok(mut cancelled)) = (blocker_handle, cancelled_handle) {
                    assert!(blocker.cancel().is_err());
                    assert!(blocker.is_cancelled());
                    assert_eq!(
                        blocker.poll_stop_status(),
                        super::super::HttpStopStatus::StillRunning
                    );
                    // Cancel waiter while blocked on mutex; blocker holds lock so it stays StillRunning.
                    assert!(cancelled.cancel().is_err());
                    assert!(cancelled.is_cancelled());
                    assert_eq!(
                        cancelled.poll_stop_status(),
                        super::super::HttpStopStatus::StillRunning
                    );

                    let _ = release_tx.send(());

                    let deadline = Instant::now() + Duration::from_secs(5);
                    while blocker.poll_stop_status()
                        != super::super::HttpStopStatus::ConfirmedStopped
                    {
                        assert!(Instant::now() < deadline);
                        thread::sleep(Duration::from_millis(1));
                    }
                    assert_eq!(blocker.cancel(), Ok(()));

                    while cancelled.poll_stop_status()
                        != super::super::HttpStopStatus::ConfirmedStopped
                    {
                        assert!(Instant::now() < deadline);
                        thread::sleep(Duration::from_millis(1));
                    }
                    assert_eq!(cancelled.cancel(), Ok(()));
                } else {
                    let _ = release_tx.send(());
                }

                let live_handle = spawner.spawn_post_json(&live_req);
                assert!(live_handle.is_ok());
                if let Ok(mut handle) = live_handle {
                    let resp = poll_http_until_done(&mut handle, Duration::from_secs(5));
                    assert_eq!(resp.as_ref().map(|r| r.body.as_str()), Ok(r#"{"id":"first"}"#));
                }

                assert_eq!(
                    shared.inspect(|locked| {
                        (locked.inner.recorded().to_vec(), locked.inner.remaining())
                    }),
                    Ok((vec![blocker_req, live_req], 1))
                );
            });
        assert_eq!(checked, Some(()));
    }

    struct HttpDropGate {
        entered_tx: std::sync::mpsc::SyncSender<()>,
        release_rx: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
    }

    impl Drop for HttpDropGate {
        fn drop(&mut self) {
            let _ = self.entered_tx.send(());
            if let Ok(mut guard) = self.release_rx.lock()
                && let Some(rx) = guard.take()
            {
                let _ = rx.recv();
            }
        }
    }

    #[derive(Clone)]
    struct DropBlockingTransport {
        run_entered_tx: Option<std::sync::mpsc::SyncSender<()>>,
        return_response: Option<HttpResponse>,
        _drop_gate: Option<Arc<HttpDropGate>>,
        pending_gate: Arc<Mutex<Option<HttpDropGate>>>,
    }

    impl HttpTransport for DropBlockingTransport {
        fn post_json(&mut self, _request: &HttpRequest) -> Result<HttpResponse, TransportError> {
            Err(TransportError::NoScriptedResponse)
        }

        fn prepare_threaded(&mut self, _request: &HttpRequest) -> Self {
            let gate = self.pending_gate.lock().ok().and_then(|mut slot| slot.take()).map(Arc::new);
            Self {
                run_entered_tx: self.run_entered_tx.clone(),
                return_response: self.return_response.clone(),
                _drop_gate: gate,
                pending_gate: Arc::new(Mutex::new(None)),
            }
        }

        fn post_json_cancellable(
            &mut self,
            _request: &HttpRequest,
            cancelled: &AtomicBool,
        ) -> Result<Option<HttpResponse>, TransportError> {
            if let Some(tx) = self.run_entered_tx.take() {
                let _ = tx.send(());
            }
            if let Some(response) = self.return_response.clone() {
                return Ok(Some(response));
            }
            while !cancelled.load(std::sync::atomic::Ordering::Acquire) {
                thread::yield_now();
            }
            Ok(None)
        }
    }

    #[test]
    fn threaded_http_handle_waits_for_drop_completion_on_early_cancel_return() {
        use std::sync::mpsc;

        let checked = sample_request(Vec::new(), r#"{"req":"drop-cancel"}"#).map(|req| {
            let (run_tx, run_rx) = mpsc::sync_channel::<()>(1);
            let (entered_tx, entered_rx) = mpsc::sync_channel::<()>(1);
            let (release_tx, release_rx) = mpsc::sync_channel::<()>(1);
            let transport = DropBlockingTransport {
                run_entered_tx: Some(run_tx),
                return_response: None,
                _drop_gate: None,
                pending_gate: Arc::new(Mutex::new(Some(HttpDropGate {
                    entered_tx,
                    release_rx: Mutex::new(Some(release_rx)),
                }))),
            };
            let mut spawner = ThreadedHttpTransportSpawner::new(transport);
            let handle = spawner.spawn_post_json(&req);
            assert!(handle.is_ok());
            if let Ok(mut h) = handle {
                assert_eq!(run_rx.recv_timeout(Duration::from_secs(5)), Ok(()));
                assert!(h.cancel().is_err());
                assert_eq!(entered_rx.recv_timeout(Duration::from_secs(5)), Ok(()));
                assert_eq!(h.poll_stop_status(), super::super::HttpStopStatus::StillRunning);
                assert_eq!(h.try_poll(), Ok(None));
                let _ = release_tx.send(());
                let deadline = Instant::now() + Duration::from_secs(5);
                while h.poll_stop_status() != super::super::HttpStopStatus::ConfirmedStopped {
                    assert!(Instant::now() < deadline);
                    thread::sleep(Duration::from_millis(1));
                }
                assert_eq!(h.cancel(), Ok(()));
            }
        });
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn threaded_http_handle_waits_for_drop_completion_on_normal_response() {
        use std::sync::mpsc;

        let checked = sample_request(Vec::new(), r#"{"req":"drop-ok"}"#)
            .zip(try_body(r#"{"after":"drop"}"#))
            .map(|(req, body)| {
                let (entered_tx, entered_rx) = mpsc::sync_channel::<()>(1);
                let (release_tx, release_rx) = mpsc::sync_channel::<()>(1);
                let expected = HttpResponse { status_code: HttpStatusCode::OK, body };
                let transport = DropBlockingTransport {
                    run_entered_tx: None,
                    return_response: Some(expected.clone()),
                    _drop_gate: None,
                    pending_gate: Arc::new(Mutex::new(Some(HttpDropGate {
                        entered_tx,
                        release_rx: Mutex::new(Some(release_rx)),
                    }))),
                };
                let mut spawner = ThreadedHttpTransportSpawner::new(transport);
                let handle = spawner.spawn_post_json(&req);
                assert!(handle.is_ok());
                if let Ok(mut h) = handle {
                    assert_eq!(entered_rx.recv_timeout(Duration::from_secs(5)), Ok(()));
                    assert_eq!(h.try_poll(), Ok(None));
                    assert_eq!(h.poll_stop_status(), super::super::HttpStopStatus::StillRunning);
                    let _ = release_tx.send(());
                    let result = poll_http_until_done(&mut h, Duration::from_secs(5));
                    assert_eq!(result, Ok(expected));
                }
            });
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn threaded_http_handle_poll_stays_nonblocking_during_tls_teardown() {
        use std::cell::RefCell;
        use std::sync::mpsc;

        thread_local! {
            static TLS_HTTP_DROP_GATE: RefCell<Option<HttpDropGate>> = const { RefCell::new(None) };
        }

        #[derive(Clone)]
        struct TlsDropBlockingTransport {
            pending_gate: Arc<Mutex<Option<HttpDropGate>>>,
            response: HttpResponse,
        }

        impl HttpTransport for TlsDropBlockingTransport {
            fn post_json(
                &mut self,
                _request: &HttpRequest,
            ) -> Result<HttpResponse, TransportError> {
                if let Some(gate) = self.pending_gate.lock().ok().and_then(|mut s| s.take()) {
                    TLS_HTTP_DROP_GATE.with(|slot| {
                        *slot.borrow_mut() = Some(gate);
                    });
                }
                Ok(self.response.clone())
            }
        }

        // Also cover reaper early-exit path when the worker-handle channel closes unsent.
        let (dropped_tx, closed_rx) = mpsc::sync_channel::<thread::JoinHandle<()>>(1);
        let (unused_exited_tx, unused_exited_rx) = mpsc::sync_channel::<()>(1);
        drop(dropped_tx);
        super::super::reap_joined_http_worker(&closed_rx, &unused_exited_tx);
        assert!(unused_exited_rx.try_recv().is_err());

        let checked = sample_request(Vec::new(), r#"{"req":"tls-drop"}"#)
            .zip(try_body(r#"{"after":"tls-drop"}"#))
            .map(|(req, body)| {
                let (entered_tx, entered_rx) = mpsc::sync_channel::<()>(1);
                let (release_tx, release_rx) = mpsc::sync_channel::<()>(1);
                let expected = HttpResponse { status_code: HttpStatusCode::OK, body };
                let transport = TlsDropBlockingTransport {
                    pending_gate: Arc::new(Mutex::new(Some(HttpDropGate {
                        entered_tx,
                        release_rx: Mutex::new(Some(release_rx)),
                    }))),
                    response: expected.clone(),
                };
                let mut spawner = ThreadedHttpTransportSpawner::new(transport);
                let handle = spawner.spawn_post_json(&req);
                assert!(handle.is_ok());
                if let Ok(mut h) = handle {
                    assert_eq!(entered_rx.recv_timeout(Duration::from_secs(5)), Ok(()));
                    assert_eq!(h.poll_stop_status(), super::super::HttpStopStatus::StillRunning);
                    assert_eq!(h.try_poll(), Ok(None));
                    assert!(h.cancel().is_err());
                    let _ = release_tx.send(());
                    let deadline = Instant::now() + Duration::from_secs(5);
                    while h.poll_stop_status() != super::super::HttpStopStatus::ConfirmedStopped {
                        assert!(Instant::now() < deadline);
                        thread::sleep(Duration::from_millis(1));
                    }
                    assert_eq!(h.cancel(), Ok(()));
                }
            });
        assert_eq!(checked, Some(()));
    }

    #[derive(Clone)]
    struct HttpBudgetSpyTransport {
        prepare_delay_ms: u64,
        observed_budget_ms: Arc<std::sync::atomic::AtomicU64>,
    }

    impl HttpTransport for HttpBudgetSpyTransport {
        fn post_json(&mut self, _request: &HttpRequest) -> Result<HttpResponse, TransportError> {
            Err(TransportError::NoScriptedResponse)
        }

        fn prepare_threaded(&mut self, _request: &HttpRequest) -> Self {
            if self.prepare_delay_ms > 0 {
                thread::sleep(Duration::from_millis(self.prepare_delay_ms));
            }
            self.clone()
        }

        fn post_json_with_budget(
            &mut self,
            _request: &HttpRequest,
            budget_ms: u64,
        ) -> Result<HttpResponse, TransportError> {
            self.observed_budget_ms.store(budget_ms, std::sync::atomic::Ordering::Release);
            let body = HttpResponseBody::try_new(r#"{"ok":true}"#.to_owned())
                .map_err(|err| TransportError::InvalidResponse(err.to_string()))?;
            Ok(HttpResponse { status_code: HttpStatusCode::OK, body })
        }

        fn post_json_cancellable_with_budget(
            &mut self,
            request: &HttpRequest,
            budget_ms: u64,
            _cancelled: &AtomicBool,
        ) -> Result<Option<HttpResponse>, TransportError> {
            self.post_json_with_budget(request, budget_ms).map(Some)
        }
    }

    #[test]
    fn threaded_http_spawner_and_mutex_deduct_setup_and_lock_wait_from_budget() {
        use std::sync::atomic::{AtomicU64, Ordering};

        let checked = sample_request(Vec::new(), r#"{"req":"budget"}"#).map(|req| {
            // Case 1: Setup delay exhausts budget -> TimedOut without invoking transport.
            let observed_expired = Arc::new(AtomicU64::new(u64::MAX));
            let mut spawner_expired = ThreadedHttpTransportSpawner::new(HttpBudgetSpyTransport {
                prepare_delay_ms: 35,
                observed_budget_ms: Arc::clone(&observed_expired),
            });
            let handle = spawner_expired.spawn_post_json_with_budget(&req, 15);
            assert!(handle.is_ok());
            if let Ok(mut h) = handle {
                assert!(matches!(
                    poll_http_until_done(&mut h, Duration::from_secs(5)),
                    Err(TransportError::TimedOut(_))
                ));
            }
            assert_eq!(observed_expired.load(Ordering::Acquire), u64::MAX);

            // Case 2: Setup delay consumes part of budget -> inner sees reduced budget.
            let observed_reduced = Arc::new(AtomicU64::new(u64::MAX));
            let mut spawner_reduced = ThreadedHttpTransportSpawner::new(HttpBudgetSpyTransport {
                prepare_delay_ms: 35,
                observed_budget_ms: Arc::clone(&observed_reduced),
            });
            let handle2 = spawner_reduced.spawn_post_json_with_budget(&req, 500);
            assert!(handle2.is_ok());
            if let Ok(mut h) = handle2 {
                assert!(poll_http_until_done(&mut h, Duration::from_secs(5)).is_ok());
            }
            let seen = observed_reduced.load(Ordering::Acquire);
            assert!(seen > 0 && seen <= 475, "expected deducted HTTP budget, got {seen}");

            // Case 3: Mutex wait consumes budget deterministically via injected ManualClock.
            let observed_mutex = Arc::new(AtomicU64::new(u64::MAX));
            let clock = Arc::new(symbiote_runtime::ManualClock::new());
            let shared = super::super::SharedHttpTransport::with_clock(
                HttpBudgetSpyTransport {
                    prepare_delay_ms: 0,
                    observed_budget_ms: Arc::clone(&observed_mutex),
                },
                Arc::clone(&clock),
            );
            assert_eq!(
                symbiote_runtime::ClockPort::now(shared.clock()),
                symbiote_runtime::MonotonicInstant::ZERO
            );
            let mut waiter = shared.clone();
            let hold_until_anchored = |shared_ref: super::super::SharedHttpTransport<
                HttpBudgetSpyTransport,
                Arc<symbiote_runtime::ManualClock>,
            >,
                                       clk: Arc<symbiote_runtime::ManualClock>,
                                       advance_ms: u64| {
                let (locked_tx, locked_rx) = std::sync::mpsc::sync_channel::<()>(1);
                let (anchored_tx, anchored_rx) = std::sync::mpsc::sync_channel::<()>(1);
                shared_ref.set_after_pre_lock_signal(anchored_tx);
                let handle = thread::spawn(move || {
                    drop(shared_ref.inspect(|_| {
                        let _ = locked_tx.send(());
                        assert_eq!(anchored_rx.recv_timeout(Duration::from_secs(5)), Ok(()));
                        let _ = clk.advance_millis(advance_ms);
                    }));
                });
                assert_eq!(locked_rx.recv_timeout(Duration::from_secs(5)), Ok(()));
                handle
            };

            let holder = hold_until_anchored(shared.clone(), Arc::clone(&clock), 60);
            assert!(matches!(
                waiter.post_json_with_budget(&req, 15),
                Err(TransportError::TimedOut(_))
            ));
            assert_eq!(observed_mutex.load(Ordering::Acquire), u64::MAX);
            drop(holder.join());

            let holder2 = hold_until_anchored(shared.clone(), Arc::clone(&clock), 60);
            let cancel = AtomicBool::new(false);
            assert!(matches!(
                waiter.post_json_cancellable_with_budget(&req, 15, &cancel),
                Err(TransportError::TimedOut(_))
            ));
            assert_eq!(observed_mutex.load(Ordering::Acquire), u64::MAX);
            drop(holder2.join());

            assert!(waiter.post_json_with_budget(&req, 200).is_ok());
            assert_eq!(observed_mutex.load(Ordering::Acquire), 200);
            assert!(waiter.post_json_cancellable_with_budget(&req, 200, &cancel).is_ok());
            assert_eq!(observed_mutex.load(Ordering::Acquire), 200);
        });
        assert_eq!(checked, Some(()));
    }

    #[derive(Clone)]
    struct CeilingHttpBudgetSpyTransport {
        ceiling: Option<TimeoutSecs>,
        observed_budget_ms: Arc<std::sync::atomic::AtomicU64>,
    }

    impl HttpTransport for CeilingHttpBudgetSpyTransport {
        fn max_timeout_secs(&self) -> Option<TimeoutSecs> {
            self.ceiling
        }

        fn post_json(&mut self, _request: &HttpRequest) -> Result<HttpResponse, TransportError> {
            Err(TransportError::NoScriptedResponse)
        }

        fn post_json_with_budget(
            &mut self,
            _request: &HttpRequest,
            budget_ms: u64,
        ) -> Result<HttpResponse, TransportError> {
            self.observed_budget_ms.store(budget_ms, std::sync::atomic::Ordering::Release);
            let body = HttpResponseBody::try_new(r#"{"ok":true}"#.to_owned())
                .map_err(|err| TransportError::InvalidResponse(err.to_string()))?;
            Ok(HttpResponse { status_code: HttpStatusCode::OK, body })
        }

        fn post_json_cancellable_with_budget(
            &mut self,
            request: &HttpRequest,
            budget_ms: u64,
            _cancelled: &AtomicBool,
        ) -> Result<Option<HttpResponse>, TransportError> {
            self.post_json_with_budget(request, budget_ms).map(Some)
        }
    }

    #[test]
    fn shortest_http_budget_ms_and_timeout_only_threaded_spawn_deduct_setup() {
        use std::sync::atomic::{AtomicU64, Ordering};

        let t1 = TimeoutSecs::const_new::<1>();
        let t2 = TimeoutSecs::const_new::<2>();
        let t5 = TimeoutSecs::const_new::<5>();
        assert_eq!(super::super::shortest_http_budget_ms(t5, None, None), 5_000);
        assert_eq!(super::super::shortest_http_budget_ms(t5, Some(t2), None), 2_000);
        assert_eq!(super::super::shortest_http_budget_ms(t2, Some(t5), None), 2_000);
        assert_eq!(super::super::shortest_http_budget_ms(t2, None, Some(10_000)), 2_000);
        assert_eq!(super::super::shortest_http_budget_ms(t2, None, Some(500)), 500);

        let checked = sample_request(Vec::new(), r#"{"req":"timeout-anchor"}"#).map(|mut req| {
            req.timeout_secs = t1;
            let seen_timeout_only = Arc::new(AtomicU64::new(u64::MAX));
            let mut spawner = ThreadedHttpTransportSpawner::new(HttpBudgetSpyTransport {
                prepare_delay_ms: 40,
                observed_budget_ms: Arc::clone(&seen_timeout_only),
            });
            let h1 = spawner.spawn_post_json(&req);
            assert!(h1.is_ok());
            if let Ok(mut h) = h1 {
                assert!(poll_http_until_done(&mut h, Duration::from_secs(5)).is_ok());
            }
            let got1 = seen_timeout_only.load(Ordering::Acquire);
            assert!(
                got1 > 0 && got1 <= 975,
                "expected deducted HTTP timeout-only budget, got {got1}"
            );

            let seen_clamped = Arc::new(AtomicU64::new(u64::MAX));
            let mut spawner2 = ThreadedHttpTransportSpawner::new(HttpBudgetSpyTransport {
                prepare_delay_ms: 40,
                observed_budget_ms: Arc::clone(&seen_clamped),
            });
            let h2 = spawner2.spawn_post_json_with_budget(&req, 10_000);
            assert!(h2.is_ok());
            if let Ok(mut h) = h2 {
                assert!(poll_http_until_done(&mut h, Duration::from_secs(5)).is_ok());
            }
            let got2 = seen_clamped.load(Ordering::Acquire);
            assert!(got2 > 0 && got2 <= 975, "expected clamped HTTP budget, got {got2}");
        });
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn timeout_only_http_mutex_wait_deducts_and_expires_budget() {
        use std::sync::atomic::{AtomicU64, Ordering};

        let t1 = TimeoutSecs::const_new::<1>();
        let t2 = TimeoutSecs::const_new::<2>();
        let checked =
            sample_request(Vec::new(), r#"{"req":"mutex-timeout-anchor"}"#).map(|mut req| {
                req.timeout_secs = t2;
                let seen_mutex = Arc::new(AtomicU64::new(u64::MAX));
                let clock = Arc::new(symbiote_runtime::ManualClock::new());
                let mut shared = super::super::SharedHttpTransport::with_clock(
                    CeilingHttpBudgetSpyTransport {
                        ceiling: Some(t1),
                        observed_budget_ms: Arc::clone(&seen_mutex),
                    },
                    Arc::clone(&clock),
                );
                let hold_and_advance = |transport: super::super::SharedHttpTransport<
                    CeilingHttpBudgetSpyTransport,
                    Arc<symbiote_runtime::ManualClock>,
                >,
                                        clk: Arc<symbiote_runtime::ManualClock>,
                                        advance_ms: u64| {
                    let (locked_tx, locked_rx) = std::sync::mpsc::sync_channel::<()>(1);
                    let (anchored_tx, anchored_rx) = std::sync::mpsc::sync_channel::<()>(1);
                    transport.set_after_pre_lock_signal(anchored_tx);
                    let handle = thread::spawn(move || {
                        drop(transport.inspect(|_| {
                            let _ = locked_tx.send(());
                            assert_eq!(anchored_rx.recv_timeout(Duration::from_secs(5)), Ok(()));
                            let _ = clk.advance_millis(advance_ms);
                        }));
                    });
                    assert_eq!(locked_rx.recv_timeout(Duration::from_secs(5)), Ok(()));
                    handle
                };

                let holder = hold_and_advance(shared.clone(), Arc::clone(&clock), 45);
                assert!(shared.post_json(&req).is_ok());
                drop(holder.join());
                assert_eq!(seen_mutex.load(Ordering::Acquire), 955);

                seen_mutex.store(u64::MAX, Ordering::Release);
                let holder2 = hold_and_advance(shared.clone(), Arc::clone(&clock), 45);
                let cancel = AtomicBool::new(false);
                assert!(shared.post_json_cancellable(&req, &cancel).is_ok());
                drop(holder2.join());
                assert_eq!(seen_mutex.load(Ordering::Acquire), 955);

                seen_mutex.store(u64::MAX, Ordering::Release);
                let holder3 = hold_and_advance(shared.clone(), Arc::clone(&clock), 1_000);
                assert!(matches!(shared.post_json(&req), Err(TransportError::TimedOut(_))));
                drop(holder3.join());
                assert_eq!(seen_mutex.load(Ordering::Acquire), u64::MAX);
            });
        assert_eq!(checked, Some(()));
    }

    struct CurlCeilingSpyHandle;

    impl SpawnedProcess for CurlCeilingSpyHandle {
        fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
            Ok(Some(ProcessOutput::new(ProcessExit::SUCCESS, "{\"ok\":true}\n200", String::new())))
        }

        fn kill(&mut self) -> Result<(), ProcessError> {
            Ok(())
        }
    }

    #[derive(Default)]
    struct CurlCeilingSpyRunner {
        ceiling: Option<symbiote_adapter_cli::CliTimeoutSecs>,
        last_timeout: Option<symbiote_adapter_cli::CliTimeoutSecs>,
        last_budget_ms: Option<u64>,
        fail_with_stop: bool,
    }

    impl symbiote_adapter_cli::ProcessRunner for CurlCeilingSpyRunner {
        fn max_timeout(&self) -> Option<symbiote_adapter_cli::CliTimeoutSecs> {
            self.ceiling
        }

        fn run(&mut self, _spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
            Err(ProcessError::NoScriptedResponse)
        }

        fn run_with_budget(
            &mut self,
            _spec: &CommandSpec,
            timeout: symbiote_adapter_cli::CliTimeoutSecs,
            budget_ms: u64,
        ) -> Result<ProcessOutput, ProcessError> {
            self.last_timeout = Some(timeout);
            self.last_budget_ms = Some(budget_ms);
            Ok(ProcessOutput::new(ProcessExit::SUCCESS, "{\"ok\":true}\n200", String::new()))
        }
    }

    impl ProcessSpawner for CurlCeilingSpyRunner {
        type Handle = CurlCeilingSpyHandle;

        fn max_timeout(&self) -> Option<symbiote_adapter_cli::CliTimeoutSecs> {
            self.ceiling
        }

        fn spawn(&mut self, _spec: &CommandSpec) -> Result<Self::Handle, ProcessError> {
            Ok(CurlCeilingSpyHandle)
        }

        fn spawn_with_stop_handle(
            &mut self,
            _spec: &CommandSpec,
            timeout: Option<symbiote_adapter_cli::CliTimeoutSecs>,
            budget_ms: Option<u64>,
        ) -> Result<Self::Handle, symbiote_adapter_cli::ProcessFailure> {
            self.last_timeout = timeout;
            self.last_budget_ms = budget_ms;
            if self.fail_with_stop {
                Err(symbiote_adapter_cli::ProcessFailure::with_unconfirmed_stop(
                    ProcessError::UnconfirmedTermination("curl child still alive".to_owned()),
                    symbiote_adapter_cli::BoxedSpawnedProcess::new(Box::new(CurlCeilingSpyHandle)),
                ))
            } else {
                Ok(CurlCeilingSpyHandle)
            }
        }
    }

    #[test]
    fn curl_transport_clamps_pre_setup_budget_to_runner_ceiling_and_forwards_stop_spawn() {
        let cap = symbiote_adapter_cli::CliTimeoutSecs::const_new::<4>();
        let cap30 = symbiote_adapter_cli::CliTimeoutSecs::const_new::<30>();
        let checked = sample_request(Vec::new(), r#"{"req":"curl-cap"}"#).map(|req| {
            // Process budget never inflates past remaining request expiry.
            assert_eq!(super::super::curl_request_budget_ms(&req, Some(cap), None), 4_000);
            assert_eq!(super::super::curl_request_budget_ms(&req, Some(cap), Some(10_000)), 4_000);
            assert_eq!(super::super::curl_request_budget_ms(&req, Some(cap), Some(750)), 750);
            assert_eq!(
                super::super::curl_process_limit(750, Some(cap)),
                (symbiote_adapter_cli::CliTimeoutSecs::const_new::<1>(), 750)
            );
            assert_eq!(
                super::super::curl_process_limit(700, Some(cap30)),
                (symbiote_adapter_cli::CliTimeoutSecs::const_new::<1>(), 700)
            );
            assert_eq!(
                super::super::curl_process_limit(5_000, Some(cap)),
                (symbiote_adapter_cli::CliTimeoutSecs::const_new::<4>(), 4_000)
            );
            for (remaining_ms, secs) in [(0, 1), (1_000, 1), (1_001, 2), (3_599_001, 3_600)] {
                let (timeout, budget_ms) = super::super::curl_process_limit(remaining_ms, None);
                assert_eq!((timeout.as_u16(), budget_ms), (secs, remaining_ms));
            }
            assert_eq!(
                super::super::curl_process_limit(u64::MAX, None),
                (symbiote_adapter_cli::CliTimeoutSecs::MAX, 3_600_000)
            );

            // Deterministic setup-delay tests using ManualClock:
            // 1) 1s request + 30s runner ceiling + 1.2s setup -> rejected BEFORE launch!
            let mut one_sec_req = req.clone();
            one_sec_req.timeout_secs = TimeoutSecs::const_new::<1>();
            let clk1 = Arc::new(symbiote_runtime::ManualClock::new());
            let started1 = symbiote_runtime::ClockPort::now(clk1.as_ref());
            let expired_res = super::super::prepare_curl_dispatch_with_clock(
                &ProgramName::CURL,
                &one_sec_req,
                Some(cap30),
                None,
                started1,
                clk1.as_ref(),
                &mut || {
                    let _ = clk1.advance_millis(1_200);
                },
            );
            assert!(matches!(expired_res, Err(TransportError::TimedOut(_))));

            // 2) 1s request + 30s ceiling + 300ms setup -> --max-time 0.700, exact 700ms budget.
            let clk2 = Arc::new(symbiote_runtime::ManualClock::new());
            let started2 = symbiote_runtime::ClockPort::now(clk2.as_ref());
            let partial_res = super::super::prepare_curl_dispatch_with_clock(
                &ProgramName::CURL,
                &one_sec_req,
                Some(cap30),
                None,
                started2,
                clk2.as_ref(),
                &mut || {
                    let _ = clk2.advance_millis(300);
                },
            );
            assert!(partial_res.is_ok());
            if let Ok((spec, timeout, process_budget_ms)) = partial_res {
                assert!(spec.args.iter().any(|arg| arg == "0.700"));
                assert_eq!(timeout, symbiote_adapter_cli::CliTimeoutSecs::const_new::<1>());
                assert_eq!(process_budget_ms, 700);
            }

            // 3) Explicit budget exhausted during setup -> rejected BEFORE delegating to runner!
            let clk3 = Arc::new(symbiote_runtime::ManualClock::new());
            let started3 = symbiote_runtime::ClockPort::now(clk3.as_ref());
            let explicit_exhausted = super::super::prepare_curl_dispatch_with_clock(
                &ProgramName::CURL,
                &req,
                Some(cap),
                Some(750),
                started3,
                clk3.as_ref(),
                &mut || {
                    let _ = clk3.advance_millis(750);
                },
            );
            assert!(matches!(explicit_exhausted, Err(TransportError::TimedOut(_))));

            let mut curl = CurlHttpTransport::new(CurlCeilingSpyRunner {
                ceiling: Some(cap),
                ..Default::default()
            });
            assert!(curl.post_json(&req).is_ok());
            assert_eq!(curl.runner().last_timeout, Some(cap));
            assert!(curl.runner().last_budget_ms.is_some_and(|ms| ms > 0 && ms <= 4_000));

            assert!(matches!(
                curl.spawn_post_json_with_stop_handle(&req, Some(0)),
                Err(super::super::TransportFailure::Terminal(TransportError::TimedOut(_)))
            ));
            let ok_spawn = curl.spawn_post_json_with_stop_handle(&req, Some(10_000));
            assert!(ok_spawn.is_ok());
            assert_eq!(curl.runner().last_timeout, Some(cap));
            assert!(curl.runner().last_budget_ms.is_some_and(|ms| ms > 0 && ms <= 4_000));

            curl.runner_mut().fail_with_stop = true;
            assert!(matches!(
                curl.spawn_post_json_with_stop_handle(&req, None),
                Err(super::super::TransportFailure::Unconfirmed {
                    error: TransportError::UnconfirmedTermination(_),
                    stop_handle: Some(_)
                })
            ));
        });
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn curl_transport_rejects_zero_budget_insecure_endpoint_and_tight_stdin_cap() {
        let cap = symbiote_adapter_cli::CliTimeoutSecs::const_new::<4>();
        let checked = sample_request(Vec::new(), r#"{"req":"curl-cap"}"#).map(|req| {
            let clk = Arc::new(symbiote_runtime::ManualClock::new());
            let started = symbiote_runtime::MonotonicInstant::ZERO;

            let zero_budget = super::super::prepare_curl_dispatch_with_clock(
                &ProgramName::CURL,
                &req,
                Some(cap),
                Some(0),
                started,
                clk.as_ref(),
                &mut || {},
            );
            assert!(matches!(zero_budget, Err(TransportError::TimedOut(_))));

            if let (Ok(http_url), Ok(token)) = (
                EndpointUrl::from_str("http://remote.example.com/v1/responses"),
                BearerToken::try_new("secret-token".to_owned()),
            ) {
                let insecure_req = HttpRequest {
                    url: http_url,
                    headers: HttpHeaders::for_json_request(Some(token)),
                    body: req.body.clone(),
                    timeout_secs: req.timeout_secs,
                };
                assert_eq!(
                    super::super::prepare_curl_dispatch_with_clock(
                        &ProgramName::CURL,
                        &insecure_req,
                        Some(cap),
                        None,
                        started,
                        clk.as_ref(),
                        &mut || {},
                    ),
                    Err(TransportError::InsecureAuthorizationEndpoint)
                );
                assert_eq!(
                    super::super::build_curl_command_spec_with_limit(
                        &ProgramName::CURL,
                        &insecure_req,
                        1,
                    ),
                    Err(TransportError::InsecureAuthorizationEndpoint)
                );
            }
            assert!(matches!(
                super::super::build_curl_command_spec_with_limit(&ProgramName::CURL, &req, 1),
                Err(TransportError::RequestBodyTooLarge { max: 1, .. })
            ));
            assert!(matches!(
                super::super::prepare_curl_dispatch_with_clock_and_limit(
                    &ProgramName::CURL,
                    &req,
                    Some(cap),
                    None,
                    started,
                    clk.as_ref(),
                    &mut || {},
                    1,
                ),
                Err(TransportError::RequestBodyTooLarge { max: 1, .. })
            ));
        });
        assert_eq!(checked, Some(()));
    }

    struct SlowMaxTimeoutRunner {
        clock: Arc<symbiote_runtime::ManualClock>,
        delay_ms: u64,
        ceiling: Option<symbiote_adapter_cli::CliTimeoutSecs>,
        calls: usize,
        last_budget_ms: Option<u64>,
        last_args: Vec<String>,
    }

    impl symbiote_adapter_cli::ProcessRunner for SlowMaxTimeoutRunner {
        fn max_timeout(&self) -> Option<symbiote_adapter_cli::CliTimeoutSecs> {
            let _ = self.clock.advance_millis(self.delay_ms);
            self.ceiling
        }

        fn run(&mut self, _spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
            self.calls += 1;
            Ok(ProcessOutput::new(ProcessExit::SUCCESS, "{\"ok\":true}\n200", ""))
        }

        fn run_with_env_policy(
            &mut self,
            spec: &CommandSpec,
            _env_policy: &symbiote_adapter_cli::ChildEnvPolicy,
            _timeout: Option<symbiote_adapter_cli::CliTimeoutSecs>,
            budget_ms: Option<u64>,
            _cancelled: Option<&AtomicBool>,
        ) -> Result<Option<ProcessOutput>, symbiote_adapter_cli::ProcessFailure> {
            self.calls += 1;
            self.last_budget_ms = budget_ms;
            self.last_args = spec.args.iter().map(|arg| arg.as_str().to_owned()).collect();
            Ok(Some(ProcessOutput::new(ProcessExit::SUCCESS, "{\"ok\":true}\n200", "")))
        }
    }

    impl ProcessSpawner for SlowMaxTimeoutRunner {
        type Handle = CurlCeilingSpyHandle;

        fn max_timeout(&self) -> Option<symbiote_adapter_cli::CliTimeoutSecs> {
            let _ = self.clock.advance_millis(self.delay_ms);
            self.ceiling
        }

        fn spawn(&mut self, _spec: &CommandSpec) -> Result<Self::Handle, ProcessError> {
            self.calls += 1;
            Ok(CurlCeilingSpyHandle)
        }

        fn spawn_with_env_policy(
            &mut self,
            spec: &CommandSpec,
            _env_policy: &symbiote_adapter_cli::ChildEnvPolicy,
            _timeout: Option<symbiote_adapter_cli::CliTimeoutSecs>,
            budget_ms: Option<u64>,
        ) -> Result<Self::Handle, symbiote_adapter_cli::ProcessFailure> {
            self.calls += 1;
            self.last_budget_ms = budget_ms;
            self.last_args = spec.args.iter().map(|arg| arg.as_str().to_owned()).collect();
            Ok(CurlCeilingSpyHandle)
        }
    }

    #[test]
    fn curl_transport_anchors_budget_before_max_timeout_in_sync_and_spawn() {
        let cap30 = symbiote_adapter_cli::CliTimeoutSecs::const_new::<30>();
        let checked =
            sample_request(Vec::new(), r#"{"req":"anchor-before-cap"}"#).map(|mut req| {
                req.timeout_secs = TimeoutSecs::const_new::<1>();

                // Sync: 350ms spent inside max_timeout() deducts to 650ms before launch.
                let clk_partial = Arc::new(symbiote_runtime::ManualClock::new());
                let mut sync_curl = CurlHttpTransport::with_clock(
                    SlowMaxTimeoutRunner {
                        clock: Arc::clone(&clk_partial),
                        delay_ms: 350,
                        ceiling: Some(cap30),
                        calls: 0,
                        last_budget_ms: None,
                        last_args: Vec::new(),
                    },
                    Arc::clone(&clk_partial),
                );
                assert_eq!(
                    symbiote_runtime::ClockPort::now(sync_curl.clock()),
                    symbiote_runtime::MonotonicInstant::ZERO
                );
                assert!(sync_curl.post_json_with_stop_handle(&req, None, None).is_ok());
                assert_eq!(sync_curl.runner().calls, 1);
                assert_eq!(sync_curl.runner().last_budget_ms, Some(650));
                assert!(sync_curl.runner().last_args.contains(&"0.650".to_owned()));

                // Sync: 1_100ms spent inside max_timeout() rejects BEFORE launching runner.
                let clk_expired = Arc::new(symbiote_runtime::ManualClock::new());
                let mut sync_expired = CurlHttpTransport::with_clock(
                    SlowMaxTimeoutRunner {
                        clock: Arc::clone(&clk_expired),
                        delay_ms: 1_100,
                        ceiling: Some(cap30),
                        calls: 0,
                        last_budget_ms: None,
                        last_args: Vec::new(),
                    },
                    Arc::clone(&clk_expired),
                );
                assert!(matches!(
                    sync_expired.post_json_with_stop_handle(&req, None, None),
                    Err(super::super::TransportFailure::Terminal(TransportError::TimedOut(_)))
                ));
                assert_eq!(sync_expired.runner().calls, 0);

                // Spawn: 1_000ms spent inside max_timeout() rejects BEFORE spawning runner.
                let clk_spawn = Arc::new(symbiote_runtime::ManualClock::new());
                let mut spawn_expired = CurlHttpTransport::with_clock(
                    SlowMaxTimeoutRunner {
                        clock: Arc::clone(&clk_spawn),
                        delay_ms: 1_000,
                        ceiling: Some(cap30),
                        calls: 0,
                        last_budget_ms: None,
                        last_args: Vec::new(),
                    },
                    Arc::clone(&clk_spawn),
                );
                assert!(matches!(
                    spawn_expired.spawn_post_json_with_stop_handle(&req, None),
                    Err(super::super::TransportFailure::Terminal(TransportError::TimedOut(_)))
                ));
                assert_eq!(spawn_expired.runner().calls, 0);
            });
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn curl_transport_preserves_request_expiry_through_shared_process_runner_queueing() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::mpsc;

        struct CountingRunner {
            ceiling: symbiote_adapter_cli::CliTimeoutSecs,
            calls: Arc<AtomicUsize>,
        }

        impl symbiote_adapter_cli::ProcessRunner for CountingRunner {
            fn max_timeout(&self) -> Option<symbiote_adapter_cli::CliTimeoutSecs> {
                Some(self.ceiling)
            }

            fn run(&mut self, _spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
                self.calls.fetch_add(1, Ordering::AcqRel);
                Ok(ProcessOutput::new(ProcessExit::SUCCESS, "{\"ok\":true}\n200", ""))
            }
        }

        let calls = Arc::new(AtomicUsize::new(0));
        let shared = symbiote_adapter_cli::SharedProcessRunner::new(CountingRunner {
            ceiling: symbiote_adapter_cli::CliTimeoutSecs::const_new::<30>(),
            calls: Arc::clone(&calls),
        });
        let holder = shared.clone();
        let (locked_tx, locked_rx) = mpsc::sync_channel::<()>(1);
        let blocker = thread::spawn(move || {
            drop(holder.inspect(|_| {
                let _ = locked_tx.send(());
                thread::sleep(Duration::from_millis(1_100));
            }));
        });

        let checked = sample_request(Vec::new(), r#"{"req":"queue-expiry"}"#).map(|mut req| {
            req.timeout_secs = TimeoutSecs::const_new::<1>();
            assert_eq!(locked_rx.recv_timeout(Duration::from_secs(5)), Ok(()));
            let mut curl = CurlHttpTransport::new(shared);
            let res = curl.post_json(&req);
            assert!(matches!(res, Err(TransportError::TimedOut(_))));
            assert_eq!(calls.load(Ordering::Acquire), 0);
        });
        assert_eq!(checked, Some(()));
        assert!(blocker.join().is_ok());
    }

    fn real_confirmed_stop_status() -> symbiote_adapter_cli::ProcessStopStatus {
        use symbiote_adapter_cli::{
            CommandArgs, CommandStdin, FakeProcessRunner, ProgramName, ThreadedProcessSpawner,
        };
        let mut spawner = ThreadedProcessSpawner::new(FakeProcessRunner::new());
        let dummy = CommandSpec {
            program: ProgramName::CURL,
            args: CommandArgs::empty(),
            stdin: CommandStdin::empty(),
            working_dir: None,
        };
        let mut done_handle = spawner.spawn(&dummy);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            if let Ok(handle) = done_handle.as_mut() {
                let status = handle.poll_stop_status();
                if status.is_confirmed() {
                    return status;
                }
            }
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }

    struct GatedProcHandle(Arc<std::sync::atomic::AtomicU8>);

    impl SpawnedProcess for GatedProcHandle {
        fn try_wait(
            &mut self,
        ) -> Result<Option<symbiote_adapter_cli::ProcessOutput>, ProcessError> {
            Ok(None)
        }

        fn kill(&mut self) -> Result<(), ProcessError> {
            if self.0.load(std::sync::atomic::Ordering::Acquire) >= 2 {
                Ok(())
            } else {
                Err(ProcessError::IoFailed("EPERM".to_owned()))
            }
        }

        fn poll_stop_status(&mut self) -> symbiote_adapter_cli::ProcessStopStatus {
            match self.0.load(std::sync::atomic::Ordering::Acquire) {
                0 => symbiote_adapter_cli::ProcessStopStatus::StillRunning,
                1 => symbiote_adapter_cli::ProcessStopStatus::Inconclusive,
                _ => real_confirmed_stop_status(),
            }
        }
    }

    #[derive(Clone)]
    struct UnconfirmedCurlRunner {
        state: Arc<std::sync::atomic::AtomicU8>,
    }

    impl symbiote_adapter_cli::ProcessRunner for UnconfirmedCurlRunner {
        fn run(
            &mut self,
            _spec: &CommandSpec,
        ) -> Result<symbiote_adapter_cli::ProcessOutput, ProcessError> {
            Err(ProcessError::UnconfirmedTermination("EPERM".to_owned()))
        }

        fn run_with_stop_handle(
            &mut self,
            _spec: &CommandSpec,
            _timeout: Option<symbiote_adapter_cli::CliTimeoutSecs>,
            _budget_ms: Option<u64>,
            _cancelled: Option<&AtomicBool>,
        ) -> Result<Option<symbiote_adapter_cli::ProcessOutput>, symbiote_adapter_cli::ProcessFailure>
        {
            Err(symbiote_adapter_cli::ProcessFailure::with_unconfirmed_stop(
                ProcessError::UnconfirmedTermination("EPERM".to_owned()),
                symbiote_adapter_cli::BoxedSpawnedProcess::new(Box::new(GatedProcHandle(
                    Arc::clone(&self.state),
                ))),
            ))
        }
    }

    #[test]
    fn curl_transport_preserves_unconfirmed_termination_and_forwards_stop_handle() {
        use std::sync::atomic::{AtomicU8, Ordering};

        let checked = sample_request(Vec::new(), r#"{"req":"unconfirmed"}"#).map(|req| {
            let state = Arc::new(AtomicU8::new(0));
            let mut curl =
                CurlHttpTransport::new(UnconfirmedCurlRunner { state: Arc::clone(&state) });
            let err = curl.post_json_with_stop_handle(&req, None, None);
            assert!(matches!(
                err,
                Err(super::super::TransportFailure::Unconfirmed {
                    error: TransportError::UnconfirmedTermination(ref detail),
                    stop_handle: Some(_),
                }) if detail.contains("EPERM")
            ));
            if let Err(super::super::TransportFailure::Unconfirmed {
                stop_handle: Some(mut handle),
                ..
            }) = err
            {
                assert_eq!(handle.poll_stop_status(), super::super::HttpStopStatus::StillRunning);
                state.store(1, Ordering::Release);
                assert_eq!(handle.poll_stop_status(), super::super::HttpStopStatus::Inconclusive);
                state.store(2, Ordering::Release);
                assert_eq!(
                    handle.poll_stop_status(),
                    super::super::HttpStopStatus::ConfirmedStopped
                );
            }

            // Through ThreadedHttpTransportSpawner, unconfirmed stop handle is preserved.
            let state2 = Arc::new(AtomicU8::new(0));
            let mut threaded =
                ThreadedHttpTransportSpawner::new(CurlHttpTransport::new(UnconfirmedCurlRunner {
                    state: Arc::clone(&state2),
                }));
            let spawned = threaded.spawn_post_json(&req);
            assert!(spawned.is_ok());
            if let Ok(mut h) = spawned {
                let deadline = Instant::now() + Duration::from_secs(5);
                let err = loop {
                    match h.try_poll() {
                        Ok(None) => {
                            assert!(Instant::now() < deadline);
                            thread::sleep(Duration::from_millis(1));
                        }
                        other => break other,
                    }
                };
                assert!(matches!(err, Err(TransportError::UnconfirmedTermination(_))));
                assert!(matches!(h.try_poll(), Err(TransportError::UnconfirmedTermination(_))));
                assert!(h.cancel().is_err());
                assert_eq!(h.poll_stop_status(), super::super::HttpStopStatus::StillRunning);
                state2.store(2, Ordering::Release);
                assert_eq!(h.poll_stop_status(), super::super::HttpStopStatus::ConfirmedStopped);
                assert_eq!(h.cancel(), Ok(()));
            }
        });
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn threaded_http_cancel_before_poll_absorbs_unconfirmed_stop_handle() {
        use std::sync::atomic::{AtomicU8, Ordering};

        #[derive(Clone)]
        struct SignaledUnconfirmedRunner {
            state: Arc<AtomicU8>,
            done_tx: Arc<Mutex<Option<std::sync::mpsc::Sender<()>>>>,
        }

        impl symbiote_adapter_cli::ProcessRunner for SignaledUnconfirmedRunner {
            fn run(
                &mut self,
                _spec: &CommandSpec,
            ) -> Result<symbiote_adapter_cli::ProcessOutput, ProcessError> {
                Err(ProcessError::UnconfirmedTermination("EPERM".to_owned()))
            }

            fn run_with_stop_handle(
                &mut self,
                _spec: &CommandSpec,
                _timeout: Option<symbiote_adapter_cli::CliTimeoutSecs>,
                _budget_ms: Option<u64>,
                _cancelled: Option<&AtomicBool>,
            ) -> Result<
                Option<symbiote_adapter_cli::ProcessOutput>,
                symbiote_adapter_cli::ProcessFailure,
            > {
                if let Ok(mut guard) = self.done_tx.lock()
                    && let Some(tx) = guard.take()
                {
                    let _ = tx.send(());
                }
                Err(symbiote_adapter_cli::ProcessFailure::with_unconfirmed_stop(
                    ProcessError::UnconfirmedTermination("EPERM".to_owned()),
                    symbiote_adapter_cli::BoxedSpawnedProcess::new(Box::new(GatedProcHandle(
                        Arc::clone(&self.state),
                    ))),
                ))
            }
        }

        let checked = sample_request(Vec::new(), r#"{"req":"cancel-before-poll"}"#).map(|req| {
            let state = Arc::new(AtomicU8::new(0));
            let (done_tx, done_rx) = std::sync::mpsc::channel();
            let mut threaded = ThreadedHttpTransportSpawner::new(CurlHttpTransport::new(
                SignaledUnconfirmedRunner {
                    state: Arc::clone(&state),
                    done_tx: Arc::new(Mutex::new(Some(done_tx))),
                },
            ));
            let spawned = threaded.spawn_post_json(&req);
            assert!(spawned.is_ok());
            if let Ok(mut h) = spawned {
                assert_eq!(done_rx.recv_timeout(Duration::from_secs(5)), Ok(()));
                // Wait until the worker thread finishes posting the unconfirmed outcome
                // without calling try_poll first, then invoke cancel() directly.
                let deadline = Instant::now() + Duration::from_secs(5);
                loop {
                    let status = h.cancel();
                    if status.is_err()
                        && h.poll_stop_status() == super::super::HttpStopStatus::StillRunning
                        && !matches!(h.state, super::super::ThreadedHttpStopState::Running)
                    {
                        break;
                    }
                    assert!(Instant::now() < deadline);
                    thread::sleep(Duration::from_millis(1));
                }
                assert_eq!(h.poll_stop_status(), super::super::HttpStopStatus::StillRunning);
                state.store(2, Ordering::Release);
                assert_eq!(h.poll_stop_status(), super::super::HttpStopStatus::ConfirmedStopped);
                assert_eq!(h.cancel(), Ok(()));
            }
        });
        assert_eq!(checked, Some(()));
    }

    struct TaggedHttpStopHandle {
        stopped: Arc<AtomicBool>,
        cancel_count: Arc<std::sync::atomic::AtomicU8>,
    }

    impl SpawnedHttpRequest for TaggedHttpStopHandle {
        fn try_poll(&mut self) -> Result<Option<HttpResponse>, TransportError> {
            Ok(None)
        }

        fn cancel(&mut self) -> Result<(), TransportError> {
            let _ = self.cancel_count.fetch_add(1, AtomicOrdering::AcqRel);
            if self.stopped.load(AtomicOrdering::Acquire) {
                Ok(())
            } else {
                Err(TransportError::IoFailed("EPERM".to_owned()))
            }
        }

        fn poll_stop_status(&mut self) -> super::super::HttpStopStatus {
            if self.stopped.load(AtomicOrdering::Acquire) {
                super::super::HttpStopStatus::ConfirmedStopped
            } else {
                super::super::HttpStopStatus::StillRunning
            }
        }
    }

    struct PairUnconfirmedTransport {
        stopped_a: Arc<AtomicBool>,
        stopped_b: Arc<AtomicBool>,
        cancels_a: Arc<std::sync::atomic::AtomicU8>,
        cancels_b: Arc<std::sync::atomic::AtomicU8>,
        a_done_tx: Option<std::sync::mpsc::SyncSender<()>>,
        b_done_tx: Option<std::sync::mpsc::SyncSender<()>>,
    }

    impl HttpTransport for PairUnconfirmedTransport {
        fn post_json(&mut self, _request: &HttpRequest) -> Result<HttpResponse, TransportError> {
            Err(TransportError::UnconfirmedTermination("pair".to_owned()))
        }

        fn post_json_with_stop_handle(
            &mut self,
            request: &HttpRequest,
            _budget_ms: Option<u64>,
            _cancelled: Option<&AtomicBool>,
        ) -> Result<Option<HttpResponse>, super::super::TransportFailure> {
            let is_a = request.body.as_str().contains("job-a");
            let (stopped, cancel_count, tx, msg) = if is_a {
                (&self.stopped_a, &self.cancels_a, self.a_done_tx.take(), "job-a stuck")
            } else {
                (&self.stopped_b, &self.cancels_b, self.b_done_tx.take(), "job-b stuck")
            };
            if let Some(done_tx) = tx {
                let _ = done_tx.send(());
            }
            Err(super::super::TransportFailure::with_unconfirmed_stop(
                TransportError::UnconfirmedTermination(msg.to_owned()),
                super::super::BoxedSpawnedHttpRequest::new(Box::new(TaggedHttpStopHandle {
                    stopped: Arc::clone(stopped),
                    cancel_count: Arc::clone(cancel_count),
                })),
            ))
        }
    }

    #[test]
    fn shared_transport_never_swaps_unconfirmed_stop_handles_across_concurrent_jobs() {
        use std::sync::atomic::{AtomicU8, Ordering};
        use std::sync::mpsc;

        let checked = sample_request(Vec::new(), r#"{"req":"job-a"}"#)
            .zip(sample_request(Vec::new(), r#"{"req":"job-b"}"#))
            .map(|(req_a, req_b)| {
                let stopped_a = Arc::new(AtomicBool::new(false));
                let stopped_b = Arc::new(AtomicBool::new(false));
                let cancels_a = Arc::new(AtomicU8::new(0));
                let cancels_b = Arc::new(AtomicU8::new(0));
                let (a_done_tx, a_done_rx) = mpsc::sync_channel::<()>(1);
                let (b_done_tx, b_done_rx) = mpsc::sync_channel::<()>(1);
                let shared = super::super::SharedHttpTransport::new(PairUnconfirmedTransport {
                    stopped_a: Arc::clone(&stopped_a),
                    stopped_b: Arc::clone(&stopped_b),
                    cancels_a: Arc::clone(&cancels_a),
                    cancels_b: Arc::clone(&cancels_b),
                    a_done_tx: Some(a_done_tx),
                    b_done_tx: Some(b_done_tx),
                });
                let mut spawner = ThreadedHttpTransportSpawner::new(shared);
                let handle_a = spawner.spawn_post_json(&req_a);
                assert!(handle_a.is_ok());
                assert_eq!(a_done_rx.recv_timeout(Duration::from_secs(5)), Ok(()));
                let handle_b = spawner.spawn_post_json(&req_b);
                assert!(handle_b.is_ok());
                assert_eq!(b_done_rx.recv_timeout(Duration::from_secs(5)), Ok(()));

                if let (Ok(mut a), Ok(mut b)) = (handle_a, handle_b) {
                    let deadline = Instant::now() + Duration::from_secs(5);
                    let err_b = loop {
                        match b.try_poll() {
                            Ok(None) => {
                                assert!(Instant::now() < deadline);
                                thread::sleep(Duration::from_millis(1));
                            }
                            other => break other,
                        }
                    };
                    let err_a = loop {
                        match a.try_poll() {
                            Ok(None) => {
                                assert!(Instant::now() < deadline);
                                thread::sleep(Duration::from_millis(1));
                            }
                            other => break other,
                        }
                    };
                    assert_eq!(
                        err_b,
                        Err(TransportError::UnconfirmedTermination("job-b stuck".to_owned()))
                    );
                    assert_eq!(
                        err_a,
                        Err(TransportError::UnconfirmedTermination("job-a stuck".to_owned()))
                    );

                    stopped_a.store(true, Ordering::Release);
                    assert!(b.cancel().is_err());
                    assert_eq!(cancels_b.load(Ordering::Acquire), 1);
                    assert_eq!(cancels_a.load(Ordering::Acquire), 0);
                    assert_eq!(b.poll_stop_status(), super::super::HttpStopStatus::StillRunning);
                    assert_eq!(
                        a.poll_stop_status(),
                        super::super::HttpStopStatus::ConfirmedStopped
                    );

                    stopped_b.store(true, Ordering::Release);
                    assert_eq!(
                        b.poll_stop_status(),
                        super::super::HttpStopStatus::ConfirmedStopped
                    );
                }
            });
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn threaded_http_handle_retains_unconfirmed_termination_without_stop_handle() {
        use std::sync::mpsc;

        struct GatedNoHandleHttpUnconfirmed {
            entered_tx: Option<mpsc::SyncSender<()>>,
            release_rx: Option<mpsc::Receiver<()>>,
        }

        impl HttpTransport for GatedNoHandleHttpUnconfirmed {
            fn post_json(
                &mut self,
                _request: &HttpRequest,
            ) -> Result<HttpResponse, TransportError> {
                if let Some(tx) = self.entered_tx.take() {
                    let _ = tx.send(());
                }
                if let Some(rx) = self.release_rx.take() {
                    let _ = rx.recv();
                }
                Err(TransportError::UnconfirmedTermination("cancelled race".to_owned()))
            }
        }

        let checked = sample_request(Vec::new(), r#"{"req":"unconfirmed-no-handle"}"#).map(|req| {
            // Case 1: FakeHttpTransport returns UnconfirmedTermination with no handle.
            let mut fake = FakeHttpTransport::new();
            fake.push_error(TransportError::UnconfirmedTermination("no handle".to_owned()));
            let mut spawner = ThreadedHttpTransportSpawner::new(fake);
            let handle = spawner.spawn_post_json(&req);
            assert!(handle.is_ok());
            if let Ok(mut h) = handle {
                let deadline = Instant::now() + Duration::from_secs(5);
                let err = loop {
                    match h.try_poll() {
                        Ok(None) => {
                            assert!(Instant::now() < deadline);
                            thread::sleep(Duration::from_millis(1));
                        }
                        other => break other,
                    }
                };
                assert_eq!(
                    err,
                    Err(TransportError::UnconfirmedTermination("no handle".to_owned()))
                );
                assert!(matches!(h.try_poll(), Err(TransportError::UnconfirmedTermination(_))));
                assert!(matches!(h.cancel(), Err(TransportError::UnconfirmedTermination(_))));
                assert_eq!(h.poll_stop_status(), super::super::HttpStopStatus::Inconclusive);
            }

            // Case 2: Cancel arrives before outcome delivery; error is NOT suppressed.
            let (entered_tx, entered_rx) = mpsc::sync_channel::<()>(1);
            let (release_tx, release_rx) = mpsc::sync_channel::<()>(1);
            let shared = super::super::SharedHttpTransport::new(GatedNoHandleHttpUnconfirmed {
                entered_tx: Some(entered_tx),
                release_rx: Some(release_rx),
            });
            let mut cancel_spawner = ThreadedHttpTransportSpawner::new(shared);
            let handle2 = cancel_spawner.spawn_post_json(&req);
            assert!(handle2.is_ok());
            if let Ok(mut h2) = handle2 {
                assert_eq!(entered_rx.recv_timeout(Duration::from_secs(5)), Ok(()));
                assert!(h2.cancel().is_err());
                let _ = release_tx.send(());
                let deadline = Instant::now() + Duration::from_secs(5);
                while h2.poll_stop_status() == super::super::HttpStopStatus::StillRunning {
                    assert!(Instant::now() < deadline);
                    thread::sleep(Duration::from_millis(1));
                }
                assert_eq!(h2.poll_stop_status(), super::super::HttpStopStatus::Inconclusive);
                assert!(matches!(h2.cancel(), Err(TransportError::UnconfirmedTermination(_))));
            }
        });
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn post_json_cancellable_skips_execution_across_mutex_and_curl_wrappers() {
        let checked = sample_request(Vec::new(), r#"{"req":"check"}"#).map(|req| {
            let mut plain = FakeHttpTransport::new();
            push_ok_body(&mut plain, r#"{"never":true}"#);
            let already_cancelled = AtomicBool::new(true);
            assert_eq!(plain.post_json_cancellable(&req, &already_cancelled), Ok(None));
            assert_eq!(plain.recorded(), &[]);
            assert_eq!(plain.remaining(), 1);

            let shared = super::super::SharedHttpTransport::new(plain);
            {
                let mut same_thread_clone = shared.clone();
                assert_eq!(
                    shared.inspect(|_| {
                        same_thread_clone.post_json_cancellable(&req, &already_cancelled)
                    }),
                    Ok(Ok(None))
                );
            }

            // Deterministically hit post-lock cancellation on SharedHttpTransport.
            let cancelled = Arc::new(AtomicBool::new(false));
            let (after_pre_lock_tx, after_pre_lock_rx) = std::sync::mpsc::sync_channel::<()>(1);
            shared.set_after_pre_lock_signal(after_pre_lock_tx);
            let mut worker_transport = shared.clone();
            let worker_cancelled = Arc::clone(&cancelled);
            let worker_req = req.clone();

            let join_res = shared.inspect(|_| {
                let join = thread::spawn(move || {
                    worker_transport.post_json_cancellable(&worker_req, &worker_cancelled)
                });
                assert_eq!(after_pre_lock_rx.recv_timeout(Duration::from_secs(5)), Ok(()));
                cancelled.store(true, AtomicOrdering::Release);
                join
            });
            assert!(join_res.is_ok());
            if let Ok(join) = join_res {
                assert_eq!(join.join().ok(), Some(Ok(None)));
            }
            assert_eq!(
                shared.inspect(|locked| (locked.recorded().len(), locked.remaining())),
                Ok((0, 1))
            );

            // CurlHttpTransport forwards cancellation through its inner ProcessRunner.
            let mut fake_runner = FakeProcessRunner::new();
            fake_runner.push_stdout("{\"id\":\"ok\"}\n200");
            let shared_runner = symbiote_adapter_cli::SharedProcessRunner::new(fake_runner);
            let mut curl = CurlHttpTransport::new(shared_runner.clone());
            assert_eq!(curl.post_json_cancellable(&req, &already_cancelled), Ok(None));

            let curl_cancelled = Arc::new(AtomicBool::new(false));
            let curl_barrier = Arc::new(Barrier::new(2));
            let mut worker_curl = CurlHttpTransport::new(shared_runner.clone());
            let worker_curl_cancelled = Arc::clone(&curl_cancelled);
            let worker_curl_barrier = Arc::clone(&curl_barrier);
            let worker_curl_req = req.clone();

            let curl_join_res = shared_runner.inspect(|_| {
                let curl_join = thread::spawn(move || {
                    let _ = worker_curl_barrier.wait();
                    worker_curl.post_json_cancellable(&worker_curl_req, &worker_curl_cancelled)
                });
                let _ = curl_barrier.wait();
                thread::sleep(Duration::from_millis(20));
                curl_cancelled.store(true, AtomicOrdering::Release);
                curl_join
            });
            assert!(curl_join_res.is_ok());
            if let Ok(curl_join) = curl_join_res {
                assert_eq!(curl_join.join().ok(), Some(Ok(None)));
            }
            assert_eq!(
                shared_runner.inspect(|locked| (locked.recorded().len(), locked.remaining())),
                Ok((0, 1))
            );

            // Non-cancelled CurlHttpTransport::post_json_cancellable executes normally.
            let live_flag = AtomicBool::new(false);
            assert_eq!(
                curl.post_json_cancellable(&req, &live_flag)
                    .as_ref()
                    .map(|o| o.as_ref().map(|r| (r.status_code, r.body.as_str()))),
                Ok(Some((HttpStatusCode::OK, "{\"id\":\"ok\"}")))
            );
        });
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn curl_post_json_cancellable_preserves_custom_run_cancellable_override() {
        use std::sync::atomic::AtomicUsize;

        use symbiote_adapter_cli::ProcessRunner;

        #[derive(Default)]
        struct CustomCancellableRunner {
            run_calls: AtomicUsize,
            cancellable_calls: AtomicUsize,
        }
        impl ProcessRunner for CustomCancellableRunner {
            fn run(&mut self, _: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
                let _ = self.run_calls.fetch_add(1, AtomicOrdering::AcqRel);
                Ok(ProcessOutput::new(ProcessExit::SUCCESS, "{}\n200", String::new()))
            }
            fn run_cancellable(
                &mut self,
                _: &CommandSpec,
                _: &AtomicBool,
            ) -> Result<Option<ProcessOutput>, ProcessError> {
                let _ = self.cancellable_calls.fetch_add(1, AtomicOrdering::AcqRel);
                Ok(None)
            }
        }

        let checked = sample_request(Vec::new(), "{}").map(|req| {
            let mut curl = CurlHttpTransport::new(CustomCancellableRunner::default());
            let flag = AtomicBool::new(false);
            assert_eq!(curl.post_json_cancellable(&req, &flag), Ok(None));
            assert_eq!(curl.runner().cancellable_calls.load(AtomicOrdering::Acquire), 1);
            assert_eq!(curl.runner().run_calls.load(AtomicOrdering::Acquire), 0);
        });
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn curl_map_process_error_redacts_injected_spawn_and_io_details() {
        let checked = sample_request(Vec::new(), "{}").map(|req| {
            let mut runner = FakeProcessRunner::new();
            runner.push_error(ProcessError::IoFailed("Bearer sk-io-secret".to_owned()));
            runner.push_error(ProcessError::SpawnFailed {
                program: "curl".to_owned(),
                detail: "Bearer sk-spawn-secret".to_owned(),
            });
            let mut curl = CurlHttpTransport::new(runner);

            let io_err = curl.post_json(&req);
            assert!(matches!(
                io_err,
                Err(TransportError::IoFailed(ref detail))
                    if !detail.contains("sk-io-secret") && !detail.contains("Bearer")
            ));

            let spawn_err = curl.post_json(&req);
            assert!(matches!(
                spawn_err,
                Err(TransportError::IoFailed(ref detail))
                    if !detail.contains("sk-spawn-secret") && !detail.contains("Bearer")
            ));
        });
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn curl_prepare_threaded_delegates_to_inner_runner_and_preserves_non_clone_runners() {
        use symbiote_adapter_cli::ProcessRunner;

        struct NonCloneRunner {
            calls: usize,
        }
        impl ProcessRunner for NonCloneRunner {
            fn run(&mut self, _spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
                self.calls += 1;
                Ok(ProcessOutput::new(ProcessExit::SUCCESS, "{\"ok\":true}\n200", String::new()))
            }
        }

        let checked =
            sample_request(vec![], "{}").zip(try_body("{}")).map(|(request, empty_json_body)| {
                // Non-Clone synchronous ProcessRunner remains supported in CurlHttpTransport.
                let mut non_clone = CurlHttpTransport::new(NonCloneRunner { calls: 0 });
                assert_eq!(
                    non_clone
                        .post_json(&request)
                        .as_ref()
                        .map(|r| (r.status_code, r.body.as_str())),
                    Ok((HttpStatusCode::OK, "{\"ok\":true}"))
                );
                assert_eq!(non_clone.runner().calls, 1);

                // Cloneable scripted FakeProcessRunner advances its queue and records specs.
                let mut runner = FakeProcessRunner::new();
                runner.push_stdout("{}\n200");
                runner.push_stdout("{}\n408");
                let mut wrapped = CurlHttpTransport::new(runner.clone());
                let mut spawner = ThreadedHttpTransportSpawner::new(CurlHttpTransport::new(runner));

                let ok =
                    HttpResponse { status_code: HttpStatusCode::OK, body: empty_json_body.clone() };
                let timeout = HttpResponse {
                    status_code: HttpStatusCode::REQUEST_TIMEOUT,
                    body: empty_json_body,
                };

                let mut w1 = wrapped.prepare_threaded(&request);
                let mut w2 = wrapped.prepare_threaded(&request);
                assert_eq!(
                    w1.post_json_cancellable(&request, &AtomicBool::new(false)),
                    Ok(Some(ok.clone()))
                );
                assert_eq!(
                    w2.post_json_cancellable(&request, &AtomicBool::new(false)),
                    Ok(Some(timeout.clone()))
                );
                assert_eq!(wrapped.runner().recorded().len(), 2);
                assert_eq!(wrapped.runner().remaining(), 0);

                // Through ThreadedHttpTransportSpawner, outcomes arrive in scripted order too.
                if let (Ok(mut h1), Ok(mut h2)) =
                    (spawner.spawn_post_json(&request), spawner.spawn_post_json(&request))
                {
                    let r1 = poll_http_until_done(&mut h1, Duration::from_secs(5));
                    let r2 = poll_http_until_done(&mut h2, Duration::from_secs(5));
                    assert_eq!(r1, Ok(ok));
                    assert_eq!(r2, Ok(timeout));
                }
                assert_eq!(spawner.transport().runner().recorded().len(), 2);
                assert_eq!(spawner.transport().runner().remaining(), 0);
            });
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn curl_spawned_request_poll_stop_status_confirms_nonzero_exits_and_stops() {
        use symbiote_adapter_cli::{ExitCode, ProcessStopStatus};

        use super::super::HttpStopStatus;

        struct ScriptedStopProcess(VecDeque<ProcessStopStatus>);
        impl SpawnedProcess for ScriptedStopProcess {
            fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
                Err(ProcessError::IoFailed("try_wait should not be called".to_owned()))
            }
            fn kill(&mut self) -> Result<(), ProcessError> {
                Err(ProcessError::IoFailed("kill should not be called".to_owned()))
            }
            fn poll_stop_status(&mut self) -> ProcessStopStatus {
                self.0.pop_front().unwrap_or(ProcessStopStatus::Inconclusive)
            }
        }
        struct ScriptedStopSpawner(Option<ScriptedStopProcess>);
        impl ProcessSpawner for ScriptedStopSpawner {
            type Handle = ScriptedStopProcess;
            fn spawn(&mut self, _: &CommandSpec) -> Result<Self::Handle, ProcessError> {
                self.0.take().ok_or(ProcessError::NoScriptedResponse)
            }
        }

        let confirmed_stopped = real_confirmed_stop_status();
        let witness = confirmed_stopped.termination();
        assert!(witness.is_some());
        let Some(termination) = witness else {
            return;
        };

        let checked = sample_request(Vec::new(), r#"{"ok":true}"#).map(|request| {
            let proc_handle = ScriptedStopProcess(VecDeque::from([
                ProcessStopStatus::StillRunning,
                ProcessStopStatus::Inconclusive,
                // Nonzero curl exit (e.g. exit 7) is a confirmed stopped process.
                ProcessStopStatus::ConfirmedWithOutput {
                    output: ProcessOutput::new(
                        ProcessExit::Exited(ExitCode::const_new::<7>()),
                        String::new(),
                        "connect failed",
                    ),
                    termination,
                },
                // Already-reaped process (e.g. TimedOut) is confirmed stopped.
                confirmed_stopped,
                // Valid 200 response preserves response interpretation.
                ProcessStopStatus::ConfirmedWithOutput {
                    output: ProcessOutput::new(ProcessExit::SUCCESS, "{}\n200", String::new()),
                    termination,
                },
            ]));
            let mut transport = CurlHttpTransport::new(ScriptedStopSpawner(Some(proc_handle)));
            let spawned = transport.spawn_post_json(&request);
            assert!(spawned.is_ok());
            if let Ok(mut handle) = spawned {
                assert_eq!(handle.poll_stop_status(), HttpStopStatus::StillRunning);
                assert_eq!(handle.poll_stop_status(), HttpStopStatus::Inconclusive);
                assert_eq!(handle.poll_stop_status(), HttpStopStatus::ConfirmedStopped);
                assert_eq!(handle.poll_stop_status(), HttpStopStatus::ConfirmedStopped);
                assert_eq!(
                    handle.poll_stop_status(),
                    try_body("{}").map_or(HttpStopStatus::Inconclusive, |body| {
                        HttpStopStatus::ConfirmedWithResponse(HttpResponse {
                            status_code: HttpStatusCode::OK,
                            body,
                        })
                    })
                );
            }
        });
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn curl_transport_maps_process_timeout_to_transport_timed_out() {
        use symbiote_adapter_cli::CliTimeoutSecs;

        struct TimeoutSpawner;
        struct TimeoutHandle;
        impl SpawnedProcess for TimeoutHandle {
            fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
                Err(ProcessError::TimedOut { timeout: CliTimeoutSecs::const_new::<1>() })
            }
            fn kill(&mut self) -> Result<(), ProcessError> {
                Ok(())
            }
        }
        impl ProcessSpawner for TimeoutSpawner {
            type Handle = TimeoutHandle;
            fn spawn(&mut self, _spec: &CommandSpec) -> Result<Self::Handle, ProcessError> {
                Ok(TimeoutHandle)
            }
        }

        let checked = sample_request(Vec::new(), r#"{"ok":true}"#).map(|request| {
            let timeout = CliTimeoutSecs::const_new::<1>();
            let mut runner = FakeProcessRunner::new();
            runner.push_error(ProcessError::TimedOut { timeout });
            runner.push_error(ProcessError::TimedOut { timeout });
            let mut transport = CurlHttpTransport::new(runner);

            assert!(matches!(
                transport.post_json(&request),
                Err(TransportError::TimedOut(detail)) if detail.contains("timeout")
            ));
            assert!(matches!(
                transport.post_json_cancellable(&request, &AtomicBool::new(false)),
                Err(TransportError::TimedOut(detail)) if detail.contains("timeout")
            ));

            let mut spawn_transport = CurlHttpTransport::new(TimeoutSpawner);
            let spawned = spawn_transport.spawn_post_json(&request);
            assert!(spawned.is_ok());
            if let Ok(mut handle) = spawned {
                assert!(matches!(
                    handle.try_poll(),
                    Err(TransportError::TimedOut(detail)) if detail.contains("timeout")
                ));
            }
        });
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn adopt_orphan_http_stop_handle_polls_until_confirmed_stopped() {
        use std::sync::atomic::AtomicU8;
        use std::sync::mpsc;

        use super::super::{
            BoxedSpawnedHttpRequest, HttpStopStatus, TransportFailure,
            adopt_transport_failure_stop_handle,
        };

        struct DelayedStopHandle {
            polls: Arc<AtomicU8>,
            done_tx: Option<mpsc::SyncSender<()>>,
        }

        impl SpawnedHttpRequest for DelayedStopHandle {
            fn try_poll(&mut self) -> Result<Option<HttpResponse>, TransportError> {
                Ok(None)
            }

            fn cancel(&mut self) -> Result<(), TransportError> {
                Err(TransportError::IoFailed("EPERM".to_owned()))
            }

            fn poll_stop_status(&mut self) -> HttpStopStatus {
                let n = self.polls.fetch_add(1, AtomicOrdering::AcqRel);
                if n == 0 {
                    HttpStopStatus::StillRunning
                } else {
                    if let Some(tx) = self.done_tx.take() {
                        let _ = tx.send(());
                    }
                    HttpStopStatus::ConfirmedStopped
                }
            }
        }

        let polls = Arc::new(AtomicU8::new(0));
        let (done_tx, done_rx) = mpsc::sync_channel::<()>(1);
        let err = adopt_transport_failure_stop_handle(TransportFailure::with_unconfirmed_stop(
            TransportError::UnconfirmedTermination("reaper-loop".to_owned()),
            BoxedSpawnedHttpRequest::new(Box::new(DelayedStopHandle {
                polls: Arc::clone(&polls),
                done_tx: Some(done_tx),
            })),
        ));
        assert_eq!(err, TransportError::UnconfirmedTermination("reaper-loop".to_owned()));
        assert_eq!(done_rx.recv_timeout(Duration::from_secs(5)), Ok(()));
        assert!(polls.load(AtomicOrdering::Acquire) >= 2);
    }

    #[test]
    fn threaded_http_spawner_maps_reaper_and_worker_thread_spawn_failures_to_io_failed() {
        use std::io;
        use std::sync::mpsc;

        let req = sample_request(vec![], r#"{"input":"hi"}"#);
        assert!(req.is_some());
        if let Some(req) = req {
            let mut fake = FakeHttpTransport::new();
            push_ok_body(&mut fake, r#"{"output_text":"ok"}"#);
            push_ok_body(&mut fake, r#"{"output_text":"ok"}"#);
            let mut spawner = ThreadedHttpTransportSpawner::new(fake);

            let reaper_err =
                spawner.spawn_inner_with_thread_spawner(&req, None, None, &mut |_task| {
                    Err(io::Error::new(io::ErrorKind::WouldBlock, "http-reaper-eagain"))
                });
            assert_eq!(
                reaper_err.err(),
                Some(TransportError::IoFailed("http-reaper-eagain".to_owned()))
            );

            let (join_tx, join_rx) = mpsc::sync_channel::<()>(1);
            let mut attempt = 0usize;
            let worker_err =
                spawner.spawn_inner_with_thread_spawner(&req, None, Some(join_tx), &mut |task| {
                    attempt += 1;
                    if attempt == 1 {
                        thread::Builder::new().spawn(task)
                    } else {
                        Err(io::Error::new(io::ErrorKind::WouldBlock, "http-worker-eagain"))
                    }
                });
            assert_eq!(
                worker_err.err(),
                Some(TransportError::IoFailed("http-worker-eagain".to_owned()))
            );
            assert_eq!(join_rx.recv_timeout(Duration::from_secs(2)), Ok(()));
        }
    }

    struct ControllableStopHandle {
        cancel_ok: Arc<AtomicBool>,
        status: Arc<Mutex<super::super::HttpStopStatus>>,
    }

    impl SpawnedHttpRequest for ControllableStopHandle {
        fn try_poll(&mut self) -> Result<Option<HttpResponse>, TransportError> {
            Ok(None)
        }

        fn cancel(&mut self) -> Result<(), TransportError> {
            if self.cancel_ok.load(AtomicOrdering::Acquire) {
                Ok(())
            } else {
                Err(TransportError::IoFailed("still busy".to_owned()))
            }
        }

        fn poll_stop_status(&mut self) -> super::super::HttpStopStatus {
            self.status
                .lock()
                .map_or(super::super::HttpStopStatus::Inconclusive, |guard| guard.clone())
        }
    }

    #[derive(Clone)]
    enum ThreadedMode {
        OkResponse(HttpResponse),
        OkNone,
        UnconfirmedWithHandle {
            cancel_ok: Arc<AtomicBool>,
            status: Arc<Mutex<super::super::HttpStopStatus>>,
        },
        WaitThenCancelSuppressed {
            entered: Arc<Mutex<Option<std::sync::mpsc::SyncSender<()>>>>,
            release: Arc<Mutex<Option<std::sync::mpsc::Receiver<()>>>>,
            resp: HttpResponse,
        },
        WaitBeforeStart {
            release: Arc<Mutex<Option<std::sync::mpsc::Receiver<()>>>>,
            resp: HttpResponse,
        },
    }

    #[derive(Clone)]
    struct MatrixThreadedTransport {
        modes: Arc<Mutex<VecDeque<ThreadedMode>>>,
    }

    impl HttpTransport for MatrixThreadedTransport {
        fn post_json(&mut self, _request: &HttpRequest) -> Result<HttpResponse, TransportError> {
            Err(TransportError::NoScriptedResponse)
        }

        fn post_json_with_stop_handle(
            &mut self,
            _request: &HttpRequest,
            _budget_ms: Option<u64>,
            _cancelled: Option<&AtomicBool>,
        ) -> Result<Option<HttpResponse>, super::super::TransportFailure> {
            let mode = self.modes.lock().ok().and_then(|mut q| q.pop_front());
            match mode {
                Some(ThreadedMode::OkResponse(r)) => Ok(Some(r)),
                Some(ThreadedMode::OkNone) => Ok(None),
                Some(ThreadedMode::UnconfirmedWithHandle { cancel_ok, status }) => {
                    Err(super::super::TransportFailure::with_unconfirmed_stop(
                        TransportError::UnconfirmedTermination("unconfirmed".to_owned()),
                        super::super::BoxedSpawnedHttpRequest::new(Box::new(
                            ControllableStopHandle { cancel_ok, status },
                        )),
                    ))
                }
                Some(ThreadedMode::WaitThenCancelSuppressed { entered, release, resp }) => {
                    if let Some(tx) = entered.lock().ok().and_then(|mut s| s.take()) {
                        let _ = tx.send(());
                    }
                    if let Some(rx) = release.lock().ok().and_then(|mut s| s.take()) {
                        let _ = rx.recv_timeout(Duration::from_secs(5));
                    }
                    Ok(Some(resp))
                }
                Some(ThreadedMode::WaitBeforeStart { release, resp }) => {
                    if let Some(rx) = release.lock().ok().and_then(|mut s| s.take()) {
                        let _ = rx.recv_timeout(Duration::from_secs(5));
                    }
                    Ok(Some(resp))
                }
                None => Err(super::super::TransportFailure::Terminal(
                    TransportError::NoScriptedResponse,
                )),
            }
        }
    }

    #[test]
    fn threaded_http_handle_covers_all_stop_states_and_worker_closure_branches() {
        use std::sync::mpsc;
        use std::time::Instant;

        use super::super::{HttpStopStatus, ThreadedHttpHandle};

        let wait_until_exit =
            |h: &mut ThreadedHttpHandle| -> Result<Option<HttpResponse>, TransportError> {
                let deadline = Instant::now() + Duration::from_secs(5);
                loop {
                    match h.try_poll() {
                        Ok(None) => {
                            assert!(Instant::now() < deadline);
                            thread::sleep(Duration::from_millis(1));
                        }
                        other => return other,
                    }
                }
            };

        let checked = sample_request(Vec::new(), r#"{"m":1}"#).zip(try_body(r#"{"ok":true}"#)).map(
            |(req, body)| {
                let resp = HttpResponse { status_code: HttpStatusCode::OK, body };
                let cancel_ok = Arc::new(AtomicBool::new(false));
                let stop_status = Arc::new(Mutex::new(HttpStopStatus::Inconclusive));
                let (entered_tx, entered_rx) = mpsc::sync_channel::<()>(1);
                let (release_tx, release_rx) = mpsc::sync_channel::<()>(1);

                let modes = Arc::new(Mutex::new(VecDeque::from([
                    ThreadedMode::OkResponse(resp.clone()),
                    ThreadedMode::OkNone,
                    ThreadedMode::UnconfirmedWithHandle {
                        cancel_ok: Arc::clone(&cancel_ok),
                        status: Arc::clone(&stop_status),
                    },
                    ThreadedMode::WaitThenCancelSuppressed {
                        entered: Arc::new(Mutex::new(Some(entered_tx))),
                        release: Arc::new(Mutex::new(Some(release_rx))),
                        resp: resp.clone(),
                    },
                    ThreadedMode::OkResponse(resp.clone()),
                ])));
                let mut spawner =
                    ThreadedHttpTransportSpawner::new(MatrixThreadedTransport { modes });
                let mut spawn = |budget_ms: Option<u64>| {
                    let handle = match budget_ms {
                        None => spawner.spawn_post_json(&req),
                        Some(ms) => spawner.spawn_post_json_with_budget(&req, ms),
                    };
                    assert!(handle.is_ok(), "not spawned: {handle:?}");
                    handle
                };

                if let Ok(mut h) = spawn(None) {
                    assert!(matches!(wait_until_exit(&mut h), Ok(Some(_))));
                }
                if let Ok(mut h) = spawn(None) {
                    assert!(matches!(wait_until_exit(&mut h), Err(TransportError::IoFailed(_))));
                }
                if let Ok(mut h) = spawn(None) {
                    assert!(matches!(
                        wait_until_exit(&mut h),
                        Err(TransportError::UnconfirmedTermination(_))
                    ));
                    assert!(format!("{h:?}").contains("has_unconfirmed_stop: true"));
                    assert_eq!(h.poll_stop_status(), HttpStopStatus::Inconclusive);
                    cancel_ok.store(true, AtomicOrdering::Release);
                    // The cancel succeeds, but the handle still can't say that its exchange stopped.
                    assert!(matches!(h.cancel(), Err(TransportError::UnconfirmedTermination(_))));
                    assert_eq!(h.poll_stop_status(), HttpStopStatus::Inconclusive);
                    if let Ok(mut status) = stop_status.lock() {
                        *status = HttpStopStatus::ConfirmedStopped;
                    }
                    assert_eq!(h.cancel(), Ok(()));
                    assert_eq!(h.poll_stop_status(), HttpStopStatus::ConfirmedStopped);
                }
                if let Ok(mut h) = spawn(None) {
                    assert_eq!(entered_rx.recv_timeout(Duration::from_secs(5)), Ok(()));
                    assert!(h.cancel().is_err());
                    let _ = release_tx.send(());
                    let deadline = Instant::now() + Duration::from_secs(5);
                    while h.poll_stop_status() != HttpStopStatus::ConfirmedStopped {
                        assert!(Instant::now() < deadline);
                        thread::sleep(Duration::from_millis(1));
                    }
                }
                if let Ok(mut h) = spawn(Some(0)) {
                    assert!(matches!(wait_until_exit(&mut h), Err(TransportError::TimedOut(_))));
                }
                for _ in 0..8 {
                    let (r_tx, r_rx) = mpsc::sync_channel::<()>(1);
                    let mut fast = ThreadedHttpTransportSpawner::new(MatrixThreadedTransport {
                        modes: Arc::new(Mutex::new(VecDeque::from([
                            ThreadedMode::WaitBeforeStart {
                                release: Arc::new(Mutex::new(Some(r_rx))),
                                resp: resp.clone(),
                            },
                        ]))),
                    });
                    if let Ok(mut h) = fast.spawn_post_json(&req) {
                        drop(h.cancel());
                        drop(r_tx);
                    }
                }
            },
        );
        assert_eq!(checked, Some(()));
    }
}

mod boxed_spawned_http_request {
    use super::super::{BoxedSpawnedHttpRequest, HttpStopStatus};
    use super::*;

    struct StubHttpHandle {
        poll_result: Result<Option<HttpResponse>, TransportError>,
        cancel_result: Result<(), TransportError>,
        stop_status: HttpStopStatus,
    }

    impl SpawnedHttpRequest for StubHttpHandle {
        fn try_poll(&mut self) -> Result<Option<HttpResponse>, TransportError> {
            self.poll_result.clone()
        }

        fn cancel(&mut self) -> Result<(), TransportError> {
            self.cancel_result.clone()
        }

        fn poll_stop_status(&mut self) -> HttpStopStatus {
            self.stop_status.clone()
        }
    }

    mod new {
        use super::*;

        #[test]
        fn wraps_dynamic_http_handle_and_formats_debug() {
            let boxed = BoxedSpawnedHttpRequest::new(Box::new(StubHttpHandle {
                poll_result: Ok(None),
                cancel_result: Ok(()),
                stop_status: HttpStopStatus::StillRunning,
            }));
            assert!(format!("{boxed:?}").contains("BoxedSpawnedHttpRequest"));
        }
    }

    mod spawned_http_request {
        use super::*;

        mod try_poll {
            use super::*;

            #[test]
            fn delegates_try_poll_to_inner_handle() {
                let checked = try_body("ok").map(|body| {
                    let expected = HttpResponse { status_code: HttpStatusCode::OK, body };
                    let mut boxed = BoxedSpawnedHttpRequest::new(Box::new(StubHttpHandle {
                        poll_result: Ok(Some(expected.clone())),
                        cancel_result: Ok(()),
                        stop_status: HttpStopStatus::ConfirmedStopped,
                    }));
                    assert_eq!(boxed.try_poll(), Ok(Some(expected)));
                });
                assert_eq!(checked, Some(()));
            }
        }

        mod cancel {
            use super::*;

            #[test]
            fn delegates_cancel_to_inner_handle() {
                let mut boxed = BoxedSpawnedHttpRequest::new(Box::new(StubHttpHandle {
                    poll_result: Ok(None),
                    cancel_result: Err(TransportError::IoFailed("eperm".to_owned())),
                    stop_status: HttpStopStatus::Inconclusive,
                }));
                assert_eq!(boxed.cancel(), Err(TransportError::IoFailed("eperm".to_owned())));
            }
        }

        mod poll_stop_status {
            use super::*;

            #[test]
            fn delegates_poll_stop_status_to_inner_handle() {
                let mut boxed = BoxedSpawnedHttpRequest::new(Box::new(StubHttpHandle {
                    poll_result: Ok(None),
                    cancel_result: Ok(()),
                    stop_status: HttpStopStatus::Inconclusive,
                }));
                assert_eq!(boxed.poll_stop_status(), HttpStopStatus::Inconclusive);
            }
        }

        mod poll_stop_status_after_cancel_exhaustion {
            use super::*;

            struct DistinctExhaustionHttpHandle;
            impl SpawnedHttpRequest for DistinctExhaustionHttpHandle {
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
                    HttpStopStatus::ConfirmedStopped
                }
            }

            #[test]
            fn delegates_post_exhaustion_poll_to_inner_handle() {
                let mut boxed =
                    BoxedSpawnedHttpRequest::new(Box::new(DistinctExhaustionHttpHandle));
                assert_eq!(boxed.poll_stop_status(), HttpStopStatus::Inconclusive);
                assert_eq!(
                    boxed.poll_stop_status_after_cancel_exhaustion(),
                    HttpStopStatus::ConfirmedStopped
                );
            }
        }
    }
}

mod transport_failure {
    use super::super::{BoxedSpawnedHttpRequest, TransportFailure};
    use super::*;

    struct NoopHttpHandle;

    impl SpawnedHttpRequest for NoopHttpHandle {
        fn try_poll(&mut self) -> Result<Option<HttpResponse>, TransportError> {
            Ok(None)
        }

        fn cancel(&mut self) -> Result<(), TransportError> {
            Ok(())
        }
    }

    mod from_error {
        use super::*;

        #[test]
        fn wraps_error_without_unconfirmed_stop_handle() {
            let terminal = TransportFailure::from_error(TransportError::NoScriptedResponse);
            assert!(matches!(
                terminal,
                TransportFailure::Terminal(TransportError::NoScriptedResponse)
            ));
            let unconfirmed = TransportFailure::from_error(TransportError::UnconfirmedTermination(
                "still alive".to_owned(),
            ));
            assert!(matches!(
                unconfirmed,
                TransportFailure::Unconfirmed {
                    error: TransportError::UnconfirmedTermination(ref detail),
                    stop_handle: None,
                } if detail == "still alive"
            ));
        }

        #[test]
        fn failure_of_a_panicked_transport_never_confirms_a_stop() {
            let error = TransportError::TransportPanicked;
            let from_error = TransportFailure::from_error(error.clone());

            assert!(from_error.confirm_stop().is_err_and(|exchange| exchange.error == error));
            assert!(TransportFailure::Terminal(error).confirm_stop().is_err());
        }
    }

    mod with_unconfirmed_stop {
        use super::*;

        #[test]
        fn pairs_error_with_retained_stop_handle() {
            let err = TransportError::IoFailed("pipe".to_owned());
            let failure = TransportFailure::with_unconfirmed_stop(
                err.clone(),
                BoxedSpawnedHttpRequest::new(Box::new(NoopHttpHandle)),
            );
            assert!(matches!(
                failure,
                TransportFailure::Unconfirmed { error, stop_handle: Some(_) } if error == err
            ));
        }
    }
}

mod shared_http_transport {
    use super::super::SharedHttpTransport;
    use super::*;

    struct CappedFakeTransport {
        ceiling: Option<TimeoutSecs>,
        inner: FakeHttpTransport,
    }

    impl HttpTransport for CappedFakeTransport {
        fn max_timeout_secs(&self) -> Option<TimeoutSecs> {
            self.ceiling
        }

        fn post_json(&mut self, request: &HttpRequest) -> Result<HttpResponse, TransportError> {
            self.inner.post_json(request)
        }
    }

    mod new {
        use super::*;

        #[test]
        fn captures_immutable_ceiling_lock_free_while_mutex_is_held() {
            let ceiling = TimeoutSecs::const_new::<2>();
            let shared = SharedHttpTransport::new(CappedFakeTransport {
                ceiling: Some(ceiling),
                inner: FakeHttpTransport::new(),
            });
            let clone = shared.clone();
            assert_eq!(shared.inspect(|_| clone.max_timeout_secs()), Ok(Some(ceiling)));
            assert_eq!(clone.max_timeout_secs(), Some(ceiling));
        }
    }

    mod inspect {
        use super::*;

        #[test]
        fn reads_inner_state_without_exposing_mutable_access() {
            let mut fake = FakeHttpTransport::new();
            push_ok_body(&mut fake, r#"{"ok":true}"#);
            let shared = SharedHttpTransport::new(fake);
            assert_eq!(shared.inspect(FakeHttpTransport::remaining), Ok(1));
        }
    }

    mod clone {
        use super::*;

        #[test]
        fn clones_share_inner_state_and_immutable_ceiling() {
            let ceiling = TimeoutSecs::const_new::<3>();
            let mut fake = FakeHttpTransport::new();
            push_ok_body(&mut fake, r#"{"shared":true}"#);
            let shared = SharedHttpTransport::new(CappedFakeTransport {
                ceiling: Some(ceiling),
                inner: fake,
            });
            let mut cloned = shared.clone();
            assert_eq!(cloned.max_timeout_secs(), Some(ceiling));
            let checked = sample_request(Vec::new(), r#"{"clone":true}"#).map(|req| {
                assert!(cloned.post_json(&req).is_ok());
            });
            assert_eq!(checked, Some(()));
            assert_eq!(shared.inspect(|t| t.inner.recorded().len()), Ok(1));
        }
    }

    mod http_transport {
        use super::*;

        mod max_timeout_secs {
            use super::*;

            #[test]
            fn returns_immutable_ceiling_captured_at_construction() {
                let ceiling = TimeoutSecs::const_new::<4>();
                let shared = SharedHttpTransport::new(CappedFakeTransport {
                    ceiling: Some(ceiling),
                    inner: FakeHttpTransport::new(),
                });
                assert_eq!(shared.max_timeout_secs(), Some(ceiling));
                let unbounded = SharedHttpTransport::new(FakeHttpTransport::new());
                assert_eq!(unbounded.max_timeout_secs(), None);
            }
        }

        mod post_json {
            use super::*;

            #[test]
            fn delegates_post_json_through_shared_mutex() {
                let checked = sample_request(Vec::new(), r#"{"post":1}"#).map(|req| {
                    let mut fake = FakeHttpTransport::new();
                    push_ok_body(&mut fake, r#"{"res":1}"#);
                    let mut shared = SharedHttpTransport::new(fake);
                    assert_eq!(
                        shared.post_json(&req).as_ref().map(|r| r.body.as_str()),
                        Ok(r#"{"res":1}"#)
                    );
                    assert_eq!(shared.inspect(|t| t.recorded().len()), Ok(1));
                });
                assert_eq!(checked, Some(()));
            }
        }

        mod post_json_with_budget {
            use super::*;

            #[test]
            fn delegates_post_json_with_budget_and_rejects_zero_budget() {
                let checked = sample_request(Vec::new(), r#"{"budget":1}"#).map(|req| {
                    let mut fake = FakeHttpTransport::new();
                    push_ok_body(&mut fake, r#"{"res":2}"#);
                    let mut shared = SharedHttpTransport::new(fake);
                    assert!(matches!(
                        shared.post_json_with_budget(&req, 0),
                        Err(TransportError::TimedOut(_))
                    ));
                    assert_eq!(
                        shared.post_json_with_budget(&req, 500).as_ref().map(|r| r.body.as_str()),
                        Ok(r#"{"res":2}"#)
                    );
                });
                assert_eq!(checked, Some(()));
            }
        }

        mod post_json_cancellable {
            use super::*;

            #[test]
            fn delegates_post_json_cancellable_and_honors_cancelled_flag() {
                let checked = sample_request(Vec::new(), r#"{"cancel":1}"#).map(|req| {
                    let mut fake = FakeHttpTransport::new();
                    push_ok_body(&mut fake, r#"{"res":3}"#);
                    let mut shared = SharedHttpTransport::new(fake);
                    assert_eq!(
                        shared.post_json_cancellable(&req, &AtomicBool::new(true)),
                        Ok(None)
                    );
                    assert_eq!(
                        shared
                            .post_json_cancellable(&req, &AtomicBool::new(false))
                            .as_ref()
                            .map(|r| r.as_ref().map(|resp| resp.body.as_str())),
                        Ok(Some(r#"{"res":3}"#))
                    );
                });
                assert_eq!(checked, Some(()));
            }

            #[test]
            fn legacy_post_json_cancellable_adopts_unconfirmed_stop_handle_in_reaper() {
                use std::sync::mpsc;

                struct OrphanedHttpHandle {
                    allow_stop: Arc<AtomicBool>,
                    stopped_tx: Option<mpsc::SyncSender<()>>,
                }

                impl SpawnedHttpRequest for OrphanedHttpHandle {
                    fn try_poll(&mut self) -> Result<Option<HttpResponse>, TransportError> {
                        Ok(None)
                    }

                    fn cancel(&mut self) -> Result<(), TransportError> {
                        if self.allow_stop.load(AtomicOrdering::Acquire) {
                            if let Some(tx) = self.stopped_tx.take() {
                                let _ = tx.send(());
                            }
                            Ok(())
                        } else {
                            Err(TransportError::IoFailed("EPERM".to_owned()))
                        }
                    }
                }

                struct UnconfirmedTransport {
                    allow_stop: Arc<AtomicBool>,
                    stopped_tx: Option<mpsc::SyncSender<()>>,
                }

                impl HttpTransport for UnconfirmedTransport {
                    fn post_json(
                        &mut self,
                        _request: &HttpRequest,
                    ) -> Result<HttpResponse, TransportError> {
                        Err(TransportError::UnconfirmedTermination("stuck".to_owned()))
                    }

                    fn post_json_with_stop_handle(
                        &mut self,
                        _request: &HttpRequest,
                        _budget_ms: Option<u64>,
                        _cancelled: Option<&AtomicBool>,
                    ) -> Result<Option<HttpResponse>, crate::transport::TransportFailure>
                    {
                        Err(crate::transport::TransportFailure::with_unconfirmed_stop(
                            TransportError::UnconfirmedTermination("stuck".to_owned()),
                            crate::transport::BoxedSpawnedHttpRequest::new(Box::new(
                                OrphanedHttpHandle {
                                    allow_stop: Arc::clone(&self.allow_stop),
                                    stopped_tx: self.stopped_tx.take(),
                                },
                            )),
                        ))
                    }
                }

                let checked = sample_request(Vec::new(), r#"{"orphan":true}"#).map(|req| {
                    let allow_stop = Arc::new(AtomicBool::new(false));
                    let (stopped_tx, stopped_rx) = mpsc::sync_channel::<()>(1);
                    let mut shared = SharedHttpTransport::new(UnconfirmedTransport {
                        allow_stop: Arc::clone(&allow_stop),
                        stopped_tx: Some(stopped_tx),
                    });
                    assert_eq!(
                        shared.post_json_cancellable(&req, &AtomicBool::new(false)),
                        Err(TransportError::UnconfirmedTermination("stuck".to_owned()))
                    );
                    allow_stop.store(true, AtomicOrdering::Release);
                    assert_eq!(stopped_rx.recv_timeout(Duration::from_secs(5)), Ok(()));
                });
                assert_eq!(checked, Some(()));
            }
        }

        mod post_json_cancellable_with_budget {
            use super::*;

            #[test]
            fn delegates_post_json_cancellable_with_budget_through_shared_mutex() {
                let checked = sample_request(Vec::new(), r#"{"cb":1}"#).map(|req| {
                    let mut fake = FakeHttpTransport::new();
                    push_ok_body(&mut fake, r#"{"res":4}"#);
                    let mut shared = SharedHttpTransport::new(fake);
                    assert!(matches!(
                        shared.post_json_cancellable_with_budget(&req, 0, &AtomicBool::new(false),),
                        Err(TransportError::TimedOut(_))
                    ));
                    assert_eq!(
                        shared
                            .post_json_cancellable_with_budget(&req, 500, &AtomicBool::new(false),)
                            .as_ref()
                            .map(|r| r.as_ref().map(|resp| resp.body.as_str())),
                        Ok(Some(r#"{"res":4}"#))
                    );
                });
                assert_eq!(checked, Some(()));
            }
        }

        mod post_json_with_stop_handle {
            use super::*;

            #[test]
            fn delegates_post_json_with_stop_handle_and_enforces_zero_budget() {
                let checked = sample_request(Vec::new(), r#"{"stop":1}"#).map(|req| {
                    let mut fake = FakeHttpTransport::new();
                    push_ok_body(&mut fake, r#"{"res":5}"#);
                    let mut shared = SharedHttpTransport::new(fake);
                    let flag = AtomicBool::new(false);
                    assert!(matches!(
                        shared.post_json_with_stop_handle(&req, Some(0), Some(&flag)),
                        Err(crate::transport::TransportFailure::Terminal(
                            TransportError::TimedOut(_)
                        ))
                    ));
                    let ok = shared.post_json_with_stop_handle(&req, Some(500), Some(&flag));
                    assert_eq!(
                        ok.as_ref().ok().and_then(|o| o.as_ref()).map(|r| r.body.as_str()),
                        Some(r#"{"res":5}"#)
                    );

                    if let Some(body) = try_body(r#"{"reply":1}"#) {
                        let mut fake_def = FakeHttpTransport::new();
                        fake_def.push_json_ok(body.clone());
                        fake_def.push_json_ok(body.clone());
                        fake_def.push_json_ok(body.clone());
                        assert!(matches!(
                            fake_def.post_json_with_stop_handle(&req, None, Some(&flag)),
                            Ok(Some(_))
                        ));
                        assert!(matches!(
                            fake_def.post_json_with_stop_handle(&req, Some(500), None),
                            Ok(Some(_))
                        ));
                        assert!(matches!(
                            fake_def.post_json_with_stop_handle(&req, None, None),
                            Ok(Some(_))
                        ));

                        fake_def.push_json_ok(body.clone());
                        let mut prepared =
                            fake_def.prepare_threaded_with(&req, FakeHttpTransport::new());
                        assert!(prepared.post_json(&req).is_ok());

                        fake_def.push_json_ok(body.clone());
                        fake_def.push_json_ok(body.clone());
                        let mut spawner = ThreadedHttpTransportSpawner::new(fake_def.clone());
                        for budget in [None, Some(500)] {
                            let handle_res = spawner.spawn_post_json_with_stop_handle(&req, budget);
                            assert!(handle_res.is_ok());
                            if let Ok(mut handle) = handle_res {
                                assert!(format!("{handle:?}").contains("ThreadedHttpHandle"));
                                let deadline =
                                    std::time::Instant::now() + std::time::Duration::from_secs(5);
                                loop {
                                    if let Ok(Some(resp)) = handle.try_poll() {
                                        assert_eq!(resp.status_code, HttpStatusCode::OK);
                                        break;
                                    }
                                    assert!(std::time::Instant::now() < deadline);
                                    std::thread::sleep(std::time::Duration::from_millis(1));
                                }
                                assert!(format!("{handle:?}").contains("completed: true"));
                            }
                        }

                        let mut instant_fake = FakeHttpTransport::new();
                        instant_fake.push_json_ok(body.clone());
                        let mut shared_instant = SharedHttpTransport::new(instant_fake);
                        assert!(shared_instant.post_json(&req).is_ok());

                        let mut manual_fake = FakeHttpTransport::new();
                        manual_fake.push_json_ok(body.clone());
                        let clk = std::sync::Arc::new(symbiote_runtime::ManualClock::new());
                        let mut shared_manual =
                            SharedHttpTransport::with_clock(manual_fake, Arc::clone(&clk));
                        assert!(shared_manual.post_json(&req).is_ok());

                        let mut threaded_fake = FakeHttpTransport::new();
                        threaded_fake.push_json_ok(body);
                        let mut spawner = ThreadedHttpTransportSpawner::with_clock(
                            threaded_fake,
                            Arc::clone(&clk),
                        );
                        assert_eq!(
                            symbiote_runtime::ClockPort::now(spawner.clock()),
                            symbiote_runtime::MonotonicInstant::ZERO
                        );
                        let handle = spawner.spawn_post_json(&req);
                        assert!(handle.is_ok());
                        if let Ok(mut h) = handle {
                            let deadline =
                                std::time::Instant::now() + std::time::Duration::from_secs(5);
                            loop {
                                if let Ok(Some(resp)) = h.try_poll() {
                                    assert_eq!(resp.status_code, HttpStatusCode::OK);
                                    break;
                                }
                                assert!(std::time::Instant::now() < deadline);
                                std::thread::sleep(std::time::Duration::from_millis(1));
                            }
                        }
                    }
                });
                assert_eq!(checked, Some(()));
            }
        }
    }
}

mod threaded_http_handle {
    use std::sync::mpsc;

    use super::super::{
        HttpStopStatus, ThreadedHttpHandle, ThreadedHttpTransportSpawner, TransportFailure,
    };
    use super::*;

    #[derive(Clone)]
    struct GatedHandlelessUnconfirmedHttpTransport {
        error: TransportError,
        entered_tx: Option<mpsc::SyncSender<()>>,
        release_rx: Option<Arc<Mutex<Option<mpsc::Receiver<()>>>>>,
    }

    impl HttpTransport for GatedHandlelessUnconfirmedHttpTransport {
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
        let transport = GatedHandlelessUnconfirmedHttpTransport {
            error,
            entered_tx: Some(entered_tx),
            release_rx: Some(Arc::new(Mutex::new(Some(release_rx)))),
        };
        let mut spawner = ThreadedHttpTransportSpawner::new(transport);
        let req = sample_request(Vec::new(), r#"{"job":1}"#)?;
        let handle = spawner.spawn_post_json(&req).ok()?;
        Some((handle, entered_rx, release_tx))
    }

    mod spawned_http_request {
        use super::*;

        mod try_poll {
            use super::*;

            #[test]
            fn preserves_handleless_unconfirmed_non_unconfirmed_error_as_permanent() {
                #[derive(Clone)]
                struct SilentHttpTransport;
                impl HttpTransport for SilentHttpTransport {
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

                let spawned = spawn_handleless_unconfirmed(TransportError::TimedOut(
                    "upstream timed out".to_owned(),
                ));
                assert!(spawned.is_some());
                if let Some((mut handle, entered_rx, release_tx)) = spawned {
                    assert_eq!(entered_rx.recv_timeout(Duration::from_secs(5)), Ok(()));
                    assert_eq!(handle.try_poll(), Ok(None));
                    assert_eq!(release_tx.send(()), Ok(()));
                    let deadline = Instant::now() + Duration::from_secs(5);
                    let mut observed = None;
                    while Instant::now() < deadline {
                        match handle.try_poll() {
                            Ok(None) => thread::sleep(Duration::from_millis(1)),
                            Ok(Some(_)) => break,
                            Err(err) => {
                                observed = Some(err);
                                break;
                            }
                        }
                    }
                    assert_eq!(
                        observed,
                        Some(TransportError::TimedOut("upstream timed out".to_owned()))
                    );
                    assert!(matches!(
                        handle.try_poll(),
                        Err(TransportError::UnconfirmedTermination(_))
                    ));
                    assert_eq!(handle.poll_stop_status(), HttpStopStatus::Inconclusive);
                }

                if let Some(req) = sample_request(Vec::new(), r#"{"job":2}"#) {
                    let mut silent_spawner = ThreadedHttpTransportSpawner::new(SilentHttpTransport);
                    if let Ok(mut silent) = silent_spawner.spawn_post_json(&req) {
                        let deadline = Instant::now() + Duration::from_secs(5);
                        let mut observed = None;
                        while Instant::now() < deadline {
                            match silent.try_poll() {
                                Ok(None) => thread::sleep(Duration::from_millis(1)),
                                Ok(Some(_)) => break,
                                Err(err) => {
                                    observed = Some(err);
                                    break;
                                }
                            }
                        }
                        assert_eq!(
                            observed,
                            Some(TransportError::IoFailed(
                                "HTTP worker thread exited without response".to_owned()
                            ))
                        );
                        assert_eq!(
                            silent.try_poll(),
                            Err(TransportError::IoFailed(
                                "HTTP handle already completed".to_owned()
                            ))
                        );
                    }
                }
            }
        }

        mod cancel {
            use super::*;

            #[test]
            fn cancellation_never_converts_handleless_unconfirmed_into_confirmed_stopped() {
                let spawned = spawn_handleless_unconfirmed(TransportError::TimedOut(
                    "timed out without stop handle".to_owned(),
                ));
                assert!(spawned.is_some());
                if let Some((mut handle, entered_rx, release_tx)) = spawned {
                    assert_eq!(entered_rx.recv_timeout(Duration::from_secs(5)), Ok(()));
                    assert!(handle.cancel().is_err());
                    assert!(handle.is_cancelled());
                    assert_eq!(release_tx.send(()), Ok(()));
                    let deadline = Instant::now() + Duration::from_secs(5);
                    while handle.poll_stop_status() == HttpStopStatus::StillRunning {
                        assert!(Instant::now() < deadline, "timed out waiting for HTTP worker");
                        thread::sleep(Duration::from_millis(1));
                    }
                    assert_eq!(handle.poll_stop_status(), HttpStopStatus::Inconclusive);
                    assert!(matches!(
                        handle.cancel(),
                        Err(TransportError::UnconfirmedTermination(_))
                    ));
                }
            }
        }

        mod poll_stop_status {
            use super::*;

            #[test]
            fn reports_inconclusive_after_cancelled_handleless_unconfirmed_io_failure() {
                let spawned = spawn_handleless_unconfirmed(TransportError::IoFailed(
                    "socket closed without stop confirmation".to_owned(),
                ));
                assert!(spawned.is_some());
                if let Some((mut handle, entered_rx, release_tx)) = spawned {
                    assert_eq!(entered_rx.recv_timeout(Duration::from_secs(5)), Ok(()));
                    assert!(handle.cancel().is_err());
                    assert_eq!(release_tx.send(()), Ok(()));
                    let deadline = Instant::now() + Duration::from_secs(5);
                    while handle.poll_stop_status() == HttpStopStatus::StillRunning {
                        assert!(Instant::now() < deadline, "timed out waiting for HTTP worker");
                        thread::sleep(Duration::from_millis(1));
                    }
                    assert_eq!(handle.poll_stop_status(), HttpStopStatus::Inconclusive);
                    assert!(matches!(
                        handle.cancel(),
                        Err(TransportError::UnconfirmedTermination(_))
                    ));
                }
            }
        }

        mod poll_stop_status_after_cancel_exhaustion {
            use crate::BoxedSpawnedHttpRequest;

            use super::*;

            #[test]
            fn delegates_post_exhaustion_poll_to_retained_stop_handle() {
                struct ExhaustionConfirmingHttpHandle;
                impl SpawnedHttpRequest for ExhaustionConfirmingHttpHandle {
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
                        HttpStopStatus::ConfirmedStopped
                    }
                }

                #[derive(Clone)]
                struct UnconfirmedWithStopHandleHttpTransport;
                impl HttpTransport for UnconfirmedWithStopHandleHttpTransport {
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
                            BoxedSpawnedHttpRequest::new(Box::new(ExhaustionConfirmingHttpHandle)),
                        ))
                    }
                }

                if let Some(req) = sample_request(Vec::new(), r#"{"job":9}"#) {
                    let mut spawner =
                        ThreadedHttpTransportSpawner::new(UnconfirmedWithStopHandleHttpTransport);
                    if let Ok(mut handle) = spawner.spawn_post_json(&req) {
                        let deadline = Instant::now() + Duration::from_secs(5);
                        while handle.poll_stop_status() == HttpStopStatus::StillRunning {
                            assert!(Instant::now() < deadline, "timed out waiting for HTTP worker");
                            thread::sleep(Duration::from_millis(1));
                        }
                        assert_eq!(handle.poll_stop_status(), HttpStopStatus::Inconclusive);
                        assert_eq!(
                            handle.poll_stop_status_after_cancel_exhaustion(),
                            HttpStopStatus::ConfirmedStopped
                        );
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

    use super::super::HttpStopStatus;
    use super::*;

    struct DistinctCurlProcessHandle;

    impl SpawnedProcess for DistinctCurlProcessHandle {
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
            ProcessStopStatus::StillRunning
        }
    }

    struct DistinctCurlProcessSpawner;

    impl ProcessSpawner for DistinctCurlProcessSpawner {
        type Handle = DistinctCurlProcessHandle;

        fn spawn(&mut self, _spec: &CommandSpec) -> Result<Self::Handle, ProcessError> {
            Ok(DistinctCurlProcessHandle)
        }
    }

    mod spawned_http_request {
        use super::*;

        mod poll_stop_status_after_cancel_exhaustion {
            use super::*;

            #[test]
            fn forwards_post_exhaustion_poll_to_underlying_process_handle() {
                let mut curl = CurlHttpTransport::new(DistinctCurlProcessSpawner);
                let checked = sample_request(Vec::new(), r#"{"req":"exhaust"}"#).map(|req| {
                    let spawned = curl.spawn_post_json(&req);
                    assert!(spawned.is_ok());
                    if let Ok(mut handle) = spawned {
                        assert_eq!(handle.poll_stop_status(), HttpStopStatus::Inconclusive);
                        assert_eq!(
                            handle.poll_stop_status_after_cancel_exhaustion(),
                            HttpStopStatus::StillRunning
                        );
                    }
                });
                assert_eq!(checked, Some(()));
            }
        }
    }
}

mod spawned_http_request {
    use super::super::HttpStopStatus;
    use super::*;

    struct CustomPollHttpHandle(HttpStopStatus);

    impl SpawnedHttpRequest for CustomPollHttpHandle {
        fn try_poll(&mut self) -> Result<Option<HttpResponse>, TransportError> {
            Ok(None)
        }
        fn cancel(&mut self) -> Result<(), TransportError> {
            Ok(())
        }
        fn poll_stop_status(&mut self) -> HttpStopStatus {
            self.0.clone()
        }
    }

    mod poll_stop_status_after_cancel_exhaustion {
        use super::*;

        #[test]
        fn default_delegates_to_poll_stop_status() {
            let mut running = CustomPollHttpHandle(HttpStopStatus::StillRunning);
            let mut inconclusive = CustomPollHttpHandle(HttpStopStatus::Inconclusive);
            assert_eq!(
                running.poll_stop_status_after_cancel_exhaustion(),
                HttpStopStatus::StillRunning
            );
            assert_eq!(
                inconclusive.poll_stop_status_after_cancel_exhaustion(),
                HttpStopStatus::Inconclusive
            );
        }
    }
}

/// The thread of a call must say that it skipped the call. Otherwise that looks like a panic,
/// and the capacity of the `Job` is never freed.
#[test]
fn call_that_is_cancelled_before_its_thread_starts_is_a_confirmed_stop() {
    let checked = (|| -> Option<()> {
        let input = sample_request(Vec::new(), "{}")?;
        let (start_tx, start_rx) = std::sync::mpsc::sync_channel::<()>(1);
        let mut start_rx = Some(start_rx);
        let mut threads = 0_u8;
        let mut spawner = ThreadedHttpTransportSpawner::new(FakeHttpTransport::new());
        let mut handle = spawner
            .spawn_inner_with_thread_spawner(&input, None, None, &mut |task| {
                threads += 1;
                // The first thread only waits for the end of the second one, which makes the call.
                let gate = if threads == 2 { start_rx.take() } else { None };
                thread::Builder::new().spawn(move || {
                    if let Some(gate) = gate {
                        let _ = gate.recv();
                    }
                    task();
                })
            })
            .ok()?;
        assert!(handle.cancel().is_err());
        assert_eq!(start_tx.send(()), Ok(()));

        let started = Instant::now();
        let mut status = handle.poll_stop_status();
        while status == crate::HttpStopStatus::StillRunning
            && started.elapsed() < Duration::from_secs(10)
        {
            thread::yield_now();
            status = handle.poll_stop_status();
        }
        assert_eq!(status, crate::HttpStopStatus::ConfirmedStopped);
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

/// A cancel that returned isn't a stop. Only the status of the handle can say that.
mod orphaned_exchange {
    use symbiote_adapter_cli::{FailedTries, Orphan as _};

    use super::super::{BoxedSpawnedHttpRequest, HttpStopStatus};
    use super::*;

    struct Says {
        cancel: Result<(), TransportError>,
        status: HttpStopStatus,
        tried: bool,
        /// The other way to ask gives no answer.
        answers_after: FailedTries,
    }

    impl Says {
        fn asked(&self, failed: FailedTries) -> HttpStopStatus {
            if self.tried && self.answers_after == failed {
                self.status.clone()
            } else {
                HttpStopStatus::Inconclusive
            }
        }
    }

    impl SpawnedHttpRequest for Says {
        fn try_poll(&mut self) -> Result<Option<HttpResponse>, TransportError> {
            Ok(None)
        }

        fn cancel(&mut self) -> Result<(), TransportError> {
            self.tried = true;
            self.cancel.clone()
        }

        fn poll_stop_status(&mut self) -> HttpStopStatus {
            self.asked(FailedTries::Few)
        }

        fn poll_stop_status_after_cancel_exhaustion(&mut self) -> HttpStopStatus {
            self.asked(FailedTries::Many)
        }
    }

    #[test]
    fn has_stopped_only_if_its_status_says_so() {
        let body = HttpResponseBody::from_str("{}").ok();
        assert!(body.is_some());
        let response = body.map(|body| HttpResponse { status_code: HttpStatusCode::OK, body });
        let with_response = response.map(HttpStopStatus::ConfirmedWithResponse);
        for cancel in [Ok(()), Err(TransportError::IoFailed("EPERM".to_owned()))] {
            for (status, has_stopped) in [
                (HttpStopStatus::StillRunning, false),
                (HttpStopStatus::Inconclusive, false),
                (HttpStopStatus::ConfirmedStopped, true),
                (with_response.clone().unwrap_or(HttpStopStatus::ConfirmedStopped), true),
            ] {
                for (answers_after, failed) in [
                    (FailedTries::Few, FailedTries::Few),
                    (FailedTries::Many, FailedTries::Many),
                    (FailedTries::Many, FailedTries::Few),
                ] {
                    let (cancel, status) = (cancel.clone(), status.clone());
                    let shown = format!("{cancel:?} {status:?} {answers_after:?} {failed:?}");
                    let says = Says { cancel, status, tried: false, answers_after };
                    let mut orphan = BoxedSpawnedHttpRequest::new(Box::new(says));
                    let expected = has_stopped && answers_after == failed;
                    assert_eq!(orphan.try_confirm_stopped(failed), expected, "{shown}");
                }
            }
        }
    }
}

/// The end is told first. Then what the panic carries is dropped, which may panic as well.
#[test]
fn http_worker_is_reaped_though_the_payload_of_its_panic_panics() {
    use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
    use std::sync::mpsc;

    /// Notes whether the end was told before this is dropped, and then panics.
    struct PanicsWhenDropped {
        exited_rx: mpsc::Receiver<()>,
        was_told_tx: mpsc::Sender<bool>,
    }

    impl Drop for PanicsWhenDropped {
        fn drop(&mut self) {
            let _ = self.was_told_tx.send(self.exited_rx.try_recv().is_ok());
            resume_unwind(Box::new("planted panic of a payload"));
        }
    }

    let (handle_tx, handle_rx) = mpsc::channel();
    let (exited_tx, exited_rx) = mpsc::sync_channel(1);
    let (was_told_tx, was_told_rx) = mpsc::channel();
    let payload = PanicsWhenDropped { exited_rx, was_told_tx };
    let worker = std::thread::spawn(move || resume_unwind(Box::new(payload)));
    assert!(handle_tx.send(worker).is_ok());
    let reaped =
        catch_unwind(AssertUnwindSafe(|| super::reap_joined_http_worker(&handle_rx, &exited_tx)));
    assert!(reaped.is_ok());
    assert_eq!(was_told_rx.try_recv(), Ok(true));
}

#[test]
fn clamp_cli_timeout_to_http_clamps_caps_above_http_maximum() {
    use std::num::NonZeroU16;

    use crate::config::MAX_TIMEOUT_SECS;

    assert_eq!(super::clamp_cli_timeout_to_http(None), None);
    let below = NonZeroU16::new(MAX_TIMEOUT_SECS)
        .and_then(|nz| symbiote_adapter_cli::CliTimeoutSecs::try_new(nz).ok());
    assert_eq!(
        super::clamp_cli_timeout_to_http(below).map(crate::config::TimeoutSecs::as_u16),
        Some(MAX_TIMEOUT_SECS)
    );
    let above = NonZeroU16::new(MAX_TIMEOUT_SECS.saturating_add(1))
        .and_then(|nz| symbiote_adapter_cli::CliTimeoutSecs::try_new(nz).ok());
    assert_eq!(
        super::clamp_cli_timeout_to_http(above).map(crate::config::TimeoutSecs::as_u16),
        Some(MAX_TIMEOUT_SECS)
    );
}
