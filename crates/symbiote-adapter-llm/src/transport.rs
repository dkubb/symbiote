//! Injectable `OpenResponses` HTTP transport seam.
//!
//! Separates deterministic scripted testing ([`FakeHttpTransport`]) from real
//! HTTP execution ([`CurlHttpTransport`]) over [`ProcessRunner`] with zero
//! additional HTTP/TLS crate dependencies and zero credentials in process
//! `argv`.

use core::fmt;
use core::fmt::Write as _;
use std::collections::VecDeque;

use symbiote_adapter_cli::{
    CommandArgs, CommandSpec, CommandStdin, ExitCode, ProcessExit, ProcessRunner, ProgramName,
};

use crate::config::TimeoutSecs;

/// Canonical `curl` exit code for operation timeout (`CURLE_OPERATION_TIMEDOUT`).
const CURL_EXIT_TIMED_OUT: ExitCode = ExitCode::const_new::<28>();

/// HTTP POST JSON request handed to an [`HttpTransport`] implementation.
///
/// The [`fmt::Debug`] implementation redacts any `Authorization` header value
/// (case-insensitive) as `"<redacted>"` so credentials never leak into logs.
#[derive(Clone, PartialEq, Eq)]
pub struct HttpRequest {
    /// Target endpoint URL (typically `<base_url>/responses`).
    pub url: String,
    /// Ordered HTTP request headers (`(name, value)`).
    pub headers: Vec<(String, String)>,
    /// UTF-8 JSON request body.
    pub body: String,
    /// Bounded timeout applied to this request.
    pub timeout_secs: TimeoutSecs,
}

impl fmt::Debug for HttpRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let redacted_headers: Vec<(&str, &str)> = self
            .headers
            .iter()
            .map(|(name, value)| {
                let shown = if name.eq_ignore_ascii_case("authorization") {
                    "<redacted>"
                } else {
                    value.as_str()
                };
                (name.as_str(), shown)
            })
            .collect();
        f.debug_struct("HttpRequest")
            .field("url", &self.url)
            .field("headers", &redacted_headers)
            .field("body", &self.body)
            .field("timeout_secs", &self.timeout_secs)
            .finish()
    }
}

/// Captured HTTP response status code and UTF-8 body from [`HttpTransport::post_json`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpResponse {
    /// Numeric HTTP status code (`100..=599`).
    pub status_code: u16,
    /// Raw UTF-8 response body.
    pub body: String,
}

/// Typed error returned when [`HttpTransport::post_json`] fails before producing an HTTP response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransportError {
    /// Request exceeded its configured timeout bound.
    TimedOut(String),
    /// Underlying transport or subprocess failed.
    IoFailed(String),
    /// Transport returned unreadable response framing or status code.
    InvalidResponse(String),
    /// Scripted [`FakeHttpTransport`] had no queued response remaining.
    NoScriptedResponse,
}

impl fmt::Display for TransportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TimedOut(detail) => write!(f, "HTTP request timed out: {detail}"),
            Self::IoFailed(detail) => write!(f, "HTTP transport I/O failed: {detail}"),
            Self::InvalidResponse(detail) => write!(f, "invalid HTTP transport response: {detail}"),
            Self::NoScriptedResponse => write!(f, "no scripted HTTP response remaining"),
        }
    }
}

impl core::error::Error for TransportError {}

/// Injectable seam for sending HTTP POST JSON requests.
pub trait HttpTransport {
    /// Execute an HTTP POST request carrying a JSON body and return its [`HttpResponse`].
    ///
    /// # Errors
    ///
    /// Returns [`TransportError`] if the request times out, transport I/O
    /// fails, or the response framing cannot be parsed.
    fn post_json(&mut self, request: &HttpRequest) -> Result<HttpResponse, TransportError>;
}

/// Deterministic scripted [`HttpTransport`] for unit, property, and scenario tests.
///
/// Records every [`HttpRequest`] in exact call order and dequeues scripted
/// outcomes with zero network or subprocess activity.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct FakeHttpTransport {
    responses: VecDeque<Result<HttpResponse, TransportError>>,
    recorded: Vec<HttpRequest>,
}

impl FakeHttpTransport {
    /// Construct an empty [`FakeHttpTransport`] with zero queued responses.
    #[inline]
    #[must_use]
    pub const fn new() -> Self {
        Self { responses: VecDeque::new(), recorded: Vec::new() }
    }

    /// Construct a [`FakeHttpTransport`] preloaded with `responses`.
    #[must_use]
    pub fn with_responses<I>(responses: I) -> Self
    where
        I: IntoIterator<Item = Result<HttpResponse, TransportError>>,
    {
        Self { responses: responses.into_iter().collect(), recorded: Vec::new() }
    }

    /// Enqueue an HTTP `200 OK` [`HttpResponse`] with `body`.
    pub fn push_json_ok(&mut self, body: impl Into<String>) {
        self.push_response(HttpResponse { status_code: 200, body: body.into() });
    }

    /// Enqueue an explicit [`HttpResponse`] (including non-2xx status codes).
    pub fn push_response(&mut self, response: HttpResponse) {
        self.responses.push_back(Ok(response));
    }

    /// Enqueue a [`TransportError`] returned on the corresponding call.
    pub fn push_error(&mut self, error: TransportError) {
        self.responses.push_back(Err(error));
    }

    /// Return all recorded [`HttpRequest`] values in exact call order.
    #[inline]
    #[must_use]
    pub fn recorded(&self) -> &[HttpRequest] {
        &self.recorded
    }

    /// Return the number of scripted responses remaining in the queue.
    #[inline]
    #[must_use]
    pub fn remaining(&self) -> usize {
        self.responses.len()
    }
}

impl HttpTransport for FakeHttpTransport {
    fn post_json(&mut self, request: &HttpRequest) -> Result<HttpResponse, TransportError> {
        self.recorded.push(request.clone());
        self.responses.pop_front().unwrap_or(Err(TransportError::NoScriptedResponse))
    }
}

/// Production [`HttpTransport`] delegating to `curl` via an injectable [`ProcessRunner`].
///
/// Passes the URL, headers (including any `Authorization: Bearer ...` header),
/// and JSON payload strictly through `curl`'s `-K -` standard input config so
/// credentials never appear in process `argv`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CurlHttpTransport<R> {
    program: String,
    runner: R,
}

impl<R> CurlHttpTransport<R> {
    /// Construct a [`CurlHttpTransport`] resolving `curl` from `PATH`.
    #[must_use]
    pub fn new(runner: R) -> Self {
        Self::with_program("curl", runner)
    }

    /// Construct a [`CurlHttpTransport`] using an explicit executable name or path.
    #[must_use]
    pub fn with_program(program: impl Into<String>, runner: R) -> Self {
        Self { program: program.into(), runner }
    }

    /// Return the configured executable name.
    #[inline]
    #[must_use]
    pub fn program(&self) -> &str {
        &self.program
    }

    /// Borrow the injected [`ProcessRunner`].
    #[inline]
    #[must_use]
    pub const fn runner(&self) -> &R {
        &self.runner
    }

    /// Mutably borrow the injected [`ProcessRunner`].
    #[inline]
    #[must_use]
    pub const fn runner_mut(&mut self) -> &mut R {
        &mut self.runner
    }
}

impl<R: ProcessRunner> HttpTransport for CurlHttpTransport<R> {
    fn post_json(&mut self, request: &HttpRequest) -> Result<HttpResponse, TransportError> {
        let stdin_raw = build_curl_stdin_config(request)?;
        let stdin = CommandStdin::try_new(stdin_raw)
            .map_err(|err| TransportError::IoFailed(err.to_string()))?;
        let program = ProgramName::try_new(self.program.clone()).unwrap_or(ProgramName::CURL);
        let args = CommandArgs::try_new(vec![
            "-q".to_owned(),
            "-sS".to_owned(),
            "-X".to_owned(),
            "POST".to_owned(),
            "--max-time".to_owned(),
            request.timeout_secs.into_inner().to_string(),
            "--write-out".to_owned(),
            "\n%{http_code}".to_owned(),
            "-K".to_owned(),
            "-".to_owned(),
        ])
        .unwrap_or_default();
        let spec = CommandSpec { program, args, stdin, working_dir: None };

        let output =
            self.runner.run(&spec).map_err(|err| TransportError::IoFailed(err.to_string()))?;

        if output.exit == ProcessExit::Exited(CURL_EXIT_TIMED_OUT) {
            let detail = stderr_detail(&output.stderr, "curl operation timed out");
            return Err(TransportError::TimedOut(detail));
        }

        if !output.exit.is_success() {
            let detail = stderr_detail(&output.stderr, "curl exited with non-zero status");
            return Err(TransportError::IoFailed(format!("curl {}: {detail}", output.exit)));
        }

        parse_curl_stdout(&output.stdout)
    }
}

fn contains_crlf(text: &str) -> bool {
    text.bytes().any(|b| b == b'\r' || b == b'\n')
}

fn escape_curl_config_value(raw: &str) -> String {
    let mut escaped = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '\\' => escaped.push_str("\\\\"),
            '"' => escaped.push_str("\\\""),
            '\n' => escaped.push_str("\\n"),
            '\r' => escaped.push_str("\\r"),
            '\t' => escaped.push_str("\\t"),
            other => escaped.push(other),
        }
    }
    escaped
}

fn build_curl_stdin_config(request: &HttpRequest) -> Result<String, TransportError> {
    if contains_crlf(&request.url) {
        return Err(TransportError::IoFailed("request URL contains control newline".to_owned()));
    }

    let mut cfg = String::new();
    let escaped_url = escape_curl_config_value(&request.url);
    let _ = writeln!(cfg, "url = \"{escaped_url}\"");

    let has_content_type =
        request.headers.iter().any(|(name, _)| name.eq_ignore_ascii_case("content-type"));
    if !has_content_type {
        let _ = writeln!(cfg, "header = \"Content-Type: application/json\"");
    }

    for (name, value) in &request.headers {
        if contains_crlf(name) || contains_crlf(value) {
            return Err(TransportError::IoFailed(
                "HTTP header contains control newline".to_owned(),
            ));
        }
        let escaped_name = escape_curl_config_value(name);
        let escaped_value = escape_curl_config_value(value);
        let _ = writeln!(cfg, "header = \"{escaped_name}: {escaped_value}\"");
    }

    let escaped_body = escape_curl_config_value(&request.body);
    let _ = writeln!(cfg, "data-raw = \"{escaped_body}\"");
    Ok(cfg)
}

fn stderr_detail(stderr: &str, fallback: &str) -> String {
    let trimmed = stderr.trim();
    if trimmed.is_empty() { fallback.to_owned() } else { trimmed.to_owned() }
}

fn parse_curl_stdout(stdout: &str) -> Result<HttpResponse, TransportError> {
    let Some((body, status_line)) = stdout.rsplit_once('\n') else {
        return Err(TransportError::InvalidResponse(
            "curl output missing trailing HTTP status line".to_owned(),
        ));
    };
    let status_code = status_line.trim().parse::<u16>().map_err(|_| {
        TransportError::InvalidResponse(format!(
            "unparseable HTTP status code `{}`",
            status_line.trim()
        ))
    })?;
    if !(100..=599).contains(&status_code) {
        return Err(TransportError::InvalidResponse(format!(
            "HTTP status code {status_code} outside 100..=599"
        )));
    }
    Ok(HttpResponse { status_code, body: body.to_owned() })
}

#[cfg(test)]
mod tests {
    use symbiote_adapter_cli::{
        ExitCode, FakeProcessRunner, ProcessError, ProcessExit, ProcessOutput,
    };

    use super::{
        CurlHttpTransport, FakeHttpTransport, HttpRequest, HttpResponse, HttpTransport,
        TransportError,
    };
    use crate::config::TimeoutSecs;

    fn sample_request(headers: Vec<(&str, &str)>, body: &str) -> HttpRequest {
        HttpRequest {
            url: "https://api.example.com/v1/responses".to_owned(),
            headers: headers.into_iter().map(|(k, v)| (k.to_owned(), v.to_owned())).collect(),
            body: body.to_owned(),
            timeout_secs: TimeoutSecs::const_new::<30>(),
        }
    }

    mod http_request {
        use super::*;

        #[test]
        fn debug_redacts_authorization_header_case_insensitively() {
            let req = sample_request(
                vec![
                    ("Content-Type", "application/json"),
                    ("Authorization", "Bearer sk-secret-123"),
                    ("authorization", "Bearer sk-secret-456"),
                ],
                r#"{"model":"gpt-5.4"}"#,
            );
            let debug_text = format!("{req:?}");
            assert!(!debug_text.contains("sk-secret-123"));
            assert!(!debug_text.contains("sk-secret-456"));
            assert!(debug_text.contains("application/json"));
            assert!(debug_text.contains("<redacted>"));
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
                TransportError::NoScriptedResponse,
            ];
            for err in variants {
                assert_ne!(err.to_string(), "");
                let dyn_err: &dyn core::error::Error = &err;
                assert_eq!(dyn_err.to_string(), err.to_string());
            }
        }
    }

    mod fake_http_transport {
        use super::*;

        #[test]
        fn replays_scripted_responses_and_records_requests() {
            let mut transport = FakeHttpTransport::new();
            assert_eq!(transport.remaining(), 0);
            assert_eq!(transport.recorded(), []);

            transport.push_json_ok(r#"{"id":"r1"}"#);
            transport.push_response(HttpResponse { status_code: 503, body: "busy".to_owned() });
            transport.push_error(TransportError::TimedOut("slow".to_owned()));
            assert_eq!(transport.remaining(), 3);

            let req_a = sample_request(vec![], r#"{"a":1}"#);
            let req_b = sample_request(vec![], r#"{"b":2}"#);
            let req_c = sample_request(vec![], r#"{"c":3}"#);
            let req_d = sample_request(vec![], r#"{"d":4}"#);

            assert_eq!(
                transport.post_json(&req_a),
                Ok(HttpResponse { status_code: 200, body: r#"{"id":"r1"}"#.to_owned() })
            );
            assert_eq!(
                transport.post_json(&req_b),
                Ok(HttpResponse { status_code: 503, body: "busy".to_owned() })
            );
            assert_eq!(
                transport.post_json(&req_c),
                Err(TransportError::TimedOut("slow".to_owned()))
            );
            assert_eq!(transport.post_json(&req_d), Err(TransportError::NoScriptedResponse));
            assert_eq!(transport.remaining(), 0);
            assert_eq!(transport.recorded(), &[req_a, req_b, req_c, req_d]);

            let preloaded = FakeHttpTransport::with_responses([Ok(HttpResponse {
                status_code: 201,
                body: "created".to_owned(),
            })]);
            assert_eq!(preloaded.remaining(), 1);
        }
    }

    mod curl_http_transport {
        use super::*;

        #[test]
        fn exposes_program_and_runner_accessors() {
            let mut transport = CurlHttpTransport::new(FakeProcessRunner::new());
            assert_eq!(transport.program(), "curl");
            assert_eq!(transport.runner().remaining(), 0);
            transport.runner_mut().push_stdout("{}\n200");
            assert_eq!(transport.runner().remaining(), 1);

            let custom = CurlHttpTransport::with_program("curl-custom", FakeProcessRunner::new());
            assert_eq!(custom.program(), "curl-custom");
        }

        mod http_transport {
            use super::*;

            mod post_json {
                use super::*;

                #[test]
                fn passes_headers_and_body_via_stdin_config_never_argv() {
                    let mut runner = FakeProcessRunner::new();
                    runner.push_stdout("{\"id\":\"resp_1\",\"status\":\"completed\"}\n200");
                    let mut transport = CurlHttpTransport::new(runner);

                    let req = sample_request(
                        vec![("Authorization", "Bearer sk-never-in-argv")],
                        "{\"text\":\"line1\\nline2\t\r\n\\\"quoted\\\"\"}",
                    );
                    let resp = transport.post_json(&req);
                    assert_eq!(
                        resp,
                        Ok(HttpResponse {
                            status_code: 200,
                            body: "{\"id\":\"resp_1\",\"status\":\"completed\"}".to_owned(),
                        })
                    );

                    let specs = transport.runner().recorded();
                    assert_eq!(specs.len(), 1);
                    let spec = &specs[0];
                    assert_eq!(spec.program.as_str(), "curl");
                    assert!(spec.args.contains(&"-K".to_owned()));
                    assert!(spec.args.contains(&"-".to_owned()));
                    assert!(spec.args.contains(&"--max-time".to_owned()));
                    assert!(spec.args.contains(&"30".to_owned()));
                    // Credentials and payload MUST NOT appear in process argv.
                    assert!(!spec.args.iter().any(|arg| arg.contains("sk-never-in-argv")));
                    assert!(!spec.args.iter().any(|arg| arg.contains("Authorization")));
                    assert!(!spec.args.iter().any(|arg| arg.contains("line1")));
                    // Headers and body travel via stdin config.
                    assert!(spec.stdin.contains("url = \"https://api.example.com/v1/responses\""));
                    assert!(spec.stdin.contains("header = \"Content-Type: application/json\""));
                    assert!(
                        spec.stdin.contains("header = \"Authorization: Bearer sk-never-in-argv\"")
                    );
                    assert!(spec.stdin.contains("data-raw = "));
                    assert!(spec.stdin.contains("\\t"));
                    assert!(spec.stdin.contains("\\r"));
                    assert!(spec.stdin.contains("\\n"));
                    assert!(spec.stdin.contains("\\\\"));
                    assert!(spec.stdin.contains("\\\""));
                }

                #[test]
                fn does_not_duplicate_explicit_content_type_header() {
                    let mut runner = FakeProcessRunner::new();
                    runner.push_stdout("{}\n200");
                    let mut transport = CurlHttpTransport::new(runner);

                    let req = sample_request(
                        vec![("Content-Type", "application/json; charset=utf-8")],
                        "{}",
                    );
                    assert!(transport.post_json(&req).is_ok());
                    let stdin = &transport.runner().recorded()[0].stdin;
                    assert_eq!(stdin.matches("Content-Type").count(), 1);
                }

                #[test]
                fn rejects_crlf_injection_maps_timeouts_errors_and_invalid_status() {
                    let mut runner = FakeProcessRunner::new();
                    runner.push_error(ProcessError::SpawnFailed {
                        program: "curl".to_owned(),
                        detail: "missing".to_owned(),
                    });
                    runner.push_output(ProcessOutput {
                        exit: ProcessExit::Exited(ExitCode::const_new::<28>()),
                        stdout: String::new(),
                        stderr: "Operation timed out".to_owned(),
                    });
                    runner.push_output(ProcessOutput {
                        exit: ProcessExit::Exited(ExitCode::const_new::<28>()),
                        stdout: String::new(),
                        stderr: "   ".to_owned(),
                    });
                    runner.push_output(ProcessOutput {
                        exit: ProcessExit::Exited(ExitCode::const_new::<7>()),
                        stdout: String::new(),
                        stderr: "Failed to connect".to_owned(),
                    });
                    runner.push_output(ProcessOutput {
                        exit: ProcessExit::Exited(ExitCode::const_new::<56>()),
                        stdout: String::new(),
                        stderr: String::new(),
                    });
                    runner.push_stdout("no-newline-status");
                    runner.push_stdout("body\nnot-a-number");
                    runner.push_stdout("body\n000");

                    let mut transport = CurlHttpTransport::new(runner);

                    // CRLF injection rejected before spawning subprocess.
                    let bad_url_req = HttpRequest {
                        url: "https://example.com/a\nb".to_owned(),
                        headers: Vec::new(),
                        body: "{}".to_owned(),
                        timeout_secs: TimeoutSecs::const_new::<10>(),
                    };
                    assert!(matches!(
                        transport.post_json(&bad_url_req),
                        Err(TransportError::IoFailed(_))
                    ));
                    let bad_header_req = sample_request(vec![("X-Test", "ok\r\nEvil: 1")], "{}");
                    assert!(matches!(
                        transport.post_json(&bad_header_req),
                        Err(TransportError::IoFailed(_))
                    ));
                    assert_eq!(transport.runner().recorded().len(), 0);

                    let ok_req = sample_request(vec![], "{}");
                    assert!(matches!(
                        transport.post_json(&ok_req),
                        Err(TransportError::IoFailed(_))
                    ));
                    assert_eq!(
                        transport.post_json(&ok_req),
                        Err(TransportError::TimedOut("Operation timed out".to_owned()))
                    );
                    assert_eq!(
                        transport.post_json(&ok_req),
                        Err(TransportError::TimedOut("curl operation timed out".to_owned()))
                    );
                    assert!(matches!(
                        transport.post_json(&ok_req),
                        Err(TransportError::IoFailed(ref detail)) if detail.contains("exit code 7")
                    ));
                    assert!(matches!(
                        transport.post_json(&ok_req),
                        Err(TransportError::IoFailed(ref detail)) if detail.contains("exit code 56")
                    ));
                    assert!(matches!(
                        transport.post_json(&ok_req),
                        Err(TransportError::InvalidResponse(_))
                    ));
                    assert!(matches!(
                        transport.post_json(&ok_req),
                        Err(TransportError::InvalidResponse(_))
                    ));
                    assert!(matches!(
                        transport.post_json(&ok_req),
                        Err(TransportError::InvalidResponse(_))
                    ));
                }
            }
        }
    }
}

#[cfg(test)]
mod proptests {
    use proptest::prelude::*;
    use symbiote_adapter_cli::FakeProcessRunner;

    use super::{
        CurlHttpTransport, FakeHttpTransport, HttpRequest, HttpResponse, HttpTransport,
        TransportError,
    };
    use crate::config::TimeoutSecs;

    mod fake_http_transport {
        use super::*;

        proptest! {
            #[test]
            fn replays_all_responses_in_fifo_order(
                statuses in prop::collection::vec(100u16..=599, 0..=8)
            ) {
                let mut transport = FakeHttpTransport::new();
                for &status_code in &statuses {
                    transport.push_response(HttpResponse {
                        status_code,
                        body: format!("status-{status_code}"),
                    });
                }
                prop_assert_eq!(transport.remaining(), statuses.len());

                for &status_code in &statuses {
                    let req = HttpRequest {
                        url: "https://api.example.com/responses".to_owned(),
                        headers: Vec::new(),
                        body: "{}".to_owned(),
                        timeout_secs: TimeoutSecs::const_new::<10>(),
                    };
                    prop_assert_eq!(
                        transport.post_json(&req),
                        Ok(HttpResponse {
                            status_code,
                            body: format!("status-{status_code}"),
                        })
                    );
                }

                let extra_req = HttpRequest {
                    url: "https://api.example.com/responses".to_owned(),
                    headers: Vec::new(),
                    body: "{}".to_owned(),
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

    mod curl_http_transport {
        use super::*;

        proptest! {
            #[test]
            fn never_places_authorization_secret_in_argv_and_parses_valid_status(
                secret in "tok-[A-Za-z0-9]{8,24}",
                status_code in 100u16..=599,
                body in "[a-zA-Z0-9_{}\":, \\n-]{0,32}",
            ) {
                let mut runner = FakeProcessRunner::new();
                runner.push_stdout(format!("{body}\n{status_code}"));
                let mut transport = CurlHttpTransport::new(runner);

                let req = HttpRequest {
                    url: "https://api.example.com/v1/responses".to_owned(),
                    headers: vec![("Authorization".to_owned(), format!("Bearer {secret}"))],
                    body: "{\"ok\":true}".to_owned(),
                    timeout_secs: TimeoutSecs::const_new::<15>(),
                };
                let resp = transport.post_json(&req);
                prop_assert_eq!(resp, Ok(HttpResponse { status_code, body }));

                let spec = &transport.runner().recorded()[0];
                prop_assert!(!spec.args.iter().any(|arg| arg.contains(&secret)));
                prop_assert!(spec.stdin.contains(&secret));
            }
        }
    }
}
