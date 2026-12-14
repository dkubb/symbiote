//! Injectable `OpenResponses` HTTP transport seam.
//!
//! Separates deterministic scripted testing ([`FakeHttpTransport`]) from real
//! HTTP execution ([`CurlHttpTransport`]) over [`ProcessRunner`] with zero
//! additional HTTP/TLS crate dependencies, zero credentials in process `argv`,
//! and CRLF header injection made unrepresentable by construction.

use core::cmp::Ordering;
use core::fmt;
use core::fmt::Write as _;
use core::hash::{Hash, Hasher};
use core::num::NonZeroU16;
use core::ops::Deref;
use core::str::FromStr;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread;

use symbiote_adapter_cli::{
    ChildEnvPolicy, CliTimeoutSecs, CommandArgs, CommandSpec, CommandStdin, ExitCode,
    MAX_CLI_TIMEOUT_SECS, MAX_COMMAND_STDIN_BYTES, ProcessError, ProcessExit, ProcessFailure,
    ProcessOutput, ProcessRunner, ProcessSpawner, ProcessStopStatus, ProgramName, SpawnedProcess,
};

use crate::config::{BearerToken, EndpointUrl, TimeoutSecs};

/// Canonical `curl` exit code for operation timeout (`CURLE_OPERATION_TIMEDOUT`).
const CURL_EXIT_TIMED_OUT: ExitCode = ExitCode::const_new::<28>();

/// Maximum number of HTTP request headers permitted in [`HttpHeaders`].
pub const MAX_HTTP_HEADERS: usize = 64;

/// Maximum UTF-8 byte length permitted in [`HttpBody`] (`1 MiB`).
///
/// Fits the worst-case JSON-escaped `ResponsesRequestDto` built from maximum
/// `PromptText` (`131_072 * 6`), `SystemInstructions` (`32_768 * 6`),
/// `ModelName`, and the structured response JSON Schema.
const MAX_HTTP_BODY_BYTES: usize = 1_048_576;

/// Worst-case byte length of a `ResponsesRequestDto` JSON payload built from
/// maximum `PromptText` (`131_072` bytes, 6x worst-case `\u00XX` JSON escape),
/// `SystemInstructions` (`32_768` bytes, 6x escape), `ModelName` (`128` bytes),
/// and schema plus JSON object framing (`16_384` bytes).
const MAX_RESPONSES_REQUEST_JSON_BYTES: usize = (131_072 * 6) + (32_768 * 6) + 128 + 16_384;

const _: () = assert!(
    MAX_RESPONSES_REQUEST_JSON_BYTES <= MAX_HTTP_BODY_BYTES,
    "MAX_HTTP_BODY_BYTES must fit every JSON-serialized ResponsesRequestDto"
);

/// Worst-case byte length of a `curl -K -` stdin config built from any valid [`HttpRequest`]:
/// - `url = "<escaped>"\n`: `9 + 2 * 2_048 = 4_105` bytes
/// - optional default `Content-Type` header: `44` bytes
/// - up to `MAX_HTTP_HEADERS` (64) headers (`header = "<128>: Bearer <2 * 4_096>"\n`): `64 * 8_341` bytes
/// - `data-raw = "<2 * MAX_HTTP_BODY_BYTES>"\n`: `14 + 2 * 1_048_576 = 2_097_166` bytes
const MAX_CURL_STDIN_CONFIG_BYTES: usize =
    4_105 + 44 + (MAX_HTTP_HEADERS * 8_341) + 14 + (2 * MAX_HTTP_BODY_BYTES);

const _: () = assert!(
    MAX_CURL_STDIN_CONFIG_BYTES <= symbiote_adapter_cli::MAX_COMMAND_STDIN_BYTES,
    "MAX_COMMAND_STDIN_BYTES must fit every escaped curl -K - HTTP request"
);

/// Validated numeric HTTP status code (`100..=599`).
#[verin::domain(100..=599)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct HttpStatusCode(u16);

impl HttpStatusCode {
    /// HTTP `200 OK`.
    pub const OK: Self = Self::const_new::<200>();

    /// HTTP `408 Request Timeout`.
    pub const REQUEST_TIMEOUT: Self = Self::const_new::<408>();

    /// Return the underlying `u16` status code in `100..=599`.
    #[inline]
    #[must_use]
    pub const fn as_u16(self) -> u16 {
        *self.as_inner()
    }

    /// Return `true` if this status code lies in the `2xx` success range (`200..=299`).
    #[inline]
    #[must_use]
    pub const fn is_success(self) -> bool {
        let code = self.as_u16();
        code >= 200 && code <= 299
    }

    /// Return `true` if this status code is `408 Request Timeout`.
    #[inline]
    #[must_use]
    pub const fn is_timeout(self) -> bool {
        self.as_u16() == 408
    }
}

#[verin::domain(
    normalize(trim_ascii),
    bytes(1..=128),
    each_char(ascii_alphanumeric | '-' | '_')
)]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct CustomHeaderName(String);

#[derive(Debug, Clone)]
enum HeaderNameRepr {
    Builtin(&'static str),
    Custom(CustomHeaderName),
}

/// Typed error returned when constructing an [`HttpHeaderName`] fails validation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpHeaderNameError(String);

impl fmt::Display for HttpHeaderNameError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl core::error::Error for HttpHeaderNameError {}

/// Validated HTTP header field name (`1..=128` ASCII token bytes from `[A-Za-z0-9_-]`).
///
/// Rejects whitespace, colons, CR/LF, and control characters at construction time.
#[derive(Clone)]
pub struct HttpHeaderName(HeaderNameRepr);

impl HttpHeaderName {
    /// Canonical `Content-Type` header name.
    pub const CONTENT_TYPE: Self = Self(HeaderNameRepr::Builtin("Content-Type"));

    /// Canonical `Authorization` header name.
    pub const AUTHORIZATION: Self = Self(HeaderNameRepr::Builtin("Authorization"));

    /// Validate `raw` and construct an [`HttpHeaderName`].
    ///
    /// # Errors
    ///
    /// Returns [`HttpHeaderNameError`] if `raw` is empty, exceeds `128` bytes,
    /// or contains characters outside `[A-Za-z0-9_-]`.
    pub fn try_new(raw: impl Into<String>) -> Result<Self, HttpHeaderNameError> {
        CustomHeaderName::try_new(raw.into())
            .map(|validated| Self(HeaderNameRepr::Custom(validated)))
            .map_err(|err| HttpHeaderNameError(err.to_string()))
    }

    /// Borrow the validated header field name as `&str`.
    #[inline]
    #[must_use]
    pub fn as_str(&self) -> &str {
        match &self.0 {
            HeaderNameRepr::Builtin(name) => name,
            HeaderNameRepr::Custom(name) => name.as_str(),
        }
    }
}

impl fmt::Debug for HttpHeaderName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("HttpHeaderName").field(&self.as_str()).finish()
    }
}

impl fmt::Display for HttpHeaderName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl PartialEq for HttpHeaderName {
    fn eq(&self, other: &Self) -> bool {
        self.as_str() == other.as_str()
    }
}

impl Eq for HttpHeaderName {}

impl PartialOrd for HttpHeaderName {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for HttpHeaderName {
    fn cmp(&self, other: &Self) -> Ordering {
        self.as_str().cmp(other.as_str())
    }
}

impl Hash for HttpHeaderName {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.as_str().hash(state);
    }
}

impl FromStr for HttpHeaderName {
    type Err = HttpHeaderNameError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::try_new(s)
    }
}

#[verin::domain(normalize(trim_ascii), bytes(1..=4096), printable_line)]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct CustomHeaderPlainValue(String);

#[derive(Debug, Clone)]
enum HeaderPlainValueRepr {
    Builtin(&'static str),
    Custom(CustomHeaderPlainValue),
}

/// Typed error returned when constructing an [`HttpHeaderPlainValue`] fails validation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpHeaderValueError(String);

impl fmt::Display for HttpHeaderValueError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl core::error::Error for HttpHeaderValueError {}

/// Validated single-line printable non-secret HTTP header value (`1..=4096` bytes).
///
/// Rejects empty, oversized, and CR/LF or control-character values at construction time.
#[derive(Clone)]
pub struct HttpHeaderPlainValue(HeaderPlainValueRepr);

impl HttpHeaderPlainValue {
    /// Canonical `application/json` media type header value.
    pub const APPLICATION_JSON: Self = Self(HeaderPlainValueRepr::Builtin("application/json"));

    /// Validate `raw` and construct an [`HttpHeaderPlainValue`].
    ///
    /// # Errors
    ///
    /// Returns [`HttpHeaderValueError`] if `raw` is empty, exceeds `4096`
    /// bytes, or contains CR/LF or control characters.
    pub fn try_new(raw: impl Into<String>) -> Result<Self, HttpHeaderValueError> {
        CustomHeaderPlainValue::try_new(raw.into())
            .map(|validated| Self(HeaderPlainValueRepr::Custom(validated)))
            .map_err(|err| HttpHeaderValueError(err.to_string()))
    }

    /// Borrow the validated header value as `&str`.
    #[inline]
    #[must_use]
    pub fn as_str(&self) -> &str {
        match &self.0 {
            HeaderPlainValueRepr::Builtin(value) => value,
            HeaderPlainValueRepr::Custom(value) => value.as_str(),
        }
    }
}

impl fmt::Debug for HttpHeaderPlainValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("HttpHeaderPlainValue").field(&self.as_str()).finish()
    }
}

impl fmt::Display for HttpHeaderPlainValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl PartialEq for HttpHeaderPlainValue {
    fn eq(&self, other: &Self) -> bool {
        self.as_str() == other.as_str()
    }
}

impl Eq for HttpHeaderPlainValue {}

impl PartialOrd for HttpHeaderPlainValue {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for HttpHeaderPlainValue {
    fn cmp(&self, other: &Self) -> Ordering {
        self.as_str().cmp(other.as_str())
    }
}

impl Hash for HttpHeaderPlainValue {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.as_str().hash(state);
    }
}

impl FromStr for HttpHeaderPlainValue {
    type Err = HttpHeaderValueError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::try_new(s)
    }
}

/// Validated HTTP header value separating plain headers from redacted bearer credentials.
#[derive(Clone, PartialEq, Eq, Hash)]
pub enum HttpHeaderValue {
    /// Single-line printable non-secret header value.
    Plain(HttpHeaderPlainValue),
    /// Sealed bearer credential encoded on the wire as `Bearer <token>` and always redacted in `Debug`.
    Bearer(BearerToken),
}

impl fmt::Debug for HttpHeaderValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Plain(value) => f.debug_tuple("Plain").field(value).finish(),
            Self::Bearer(_) => f.write_str("Bearer(<redacted>)"),
        }
    }
}

fn is_sensitive_header_name(name: &str) -> bool {
    name.eq_ignore_ascii_case("authorization")
        || name.eq_ignore_ascii_case("proxy-authorization")
        || name.eq_ignore_ascii_case("x-api-key")
        || name.eq_ignore_ascii_case("api-key")
        || name.eq_ignore_ascii_case("x-auth-token")
        || name.eq_ignore_ascii_case("cookie")
        || name.eq_ignore_ascii_case("set-cookie")
}

/// Validated single HTTP request header whose name and value cannot contain CR/LF.
///
/// The [`fmt::Debug`] implementation redacts sensitive authentication and cookie
/// headers (case-insensitive) even when constructed with [`HttpHeaderValue::Plain`].
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct HttpHeader {
    /// Validated HTTP header field name.
    pub name: HttpHeaderName,
    /// Validated HTTP header value (plain or redacted bearer credential).
    pub value: HttpHeaderValue,
}

impl fmt::Debug for HttpHeader {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut s = f.debug_struct("HttpHeader");
        let _ = s.field("name", &self.name);
        if is_sensitive_header_name(self.name.as_str()) {
            let _ = s.field("value", &"<redacted>");
        } else {
            let _ = s.field("value", &self.value);
        }
        s.finish()
    }
}

impl HttpHeader {
    /// Construct a `Content-Type: application/json` header.
    #[inline]
    #[must_use]
    pub const fn content_type_json() -> Self {
        Self {
            name: HttpHeaderName::CONTENT_TYPE,
            value: HttpHeaderValue::Plain(HttpHeaderPlainValue::APPLICATION_JSON),
        }
    }

    /// Construct an `Authorization: Bearer <token>` header carrying a sealed [`BearerToken`].
    #[inline]
    #[must_use]
    pub const fn authorization_bearer(token: BearerToken) -> Self {
        Self { name: HttpHeaderName::AUTHORIZATION, value: HttpHeaderValue::Bearer(token) }
    }

    /// Construct a validated plain HTTP header.
    #[inline]
    #[must_use]
    pub const fn plain(name: HttpHeaderName, value: HttpHeaderPlainValue) -> Self {
        Self { name, value: HttpHeaderValue::Plain(value) }
    }
}

/// Typed error returned when constructing [`HttpHeaders`] exceeds [`MAX_HTTP_HEADERS`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpHeadersError {
    actual: usize,
    max: usize,
}

impl fmt::Display for HttpHeadersError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "HTTP header count {} exceeds maximum {}", self.actual, self.max)
    }
}

impl core::error::Error for HttpHeadersError {}

/// Bounded ordered list of validated [`HttpHeader`] entries (`0..=64`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct HttpHeaders {
    items: Vec<HttpHeader>,
}

impl HttpHeaders {
    /// Construct an empty [`HttpHeaders`] list.
    #[inline]
    #[must_use]
    pub const fn empty() -> Self {
        Self { items: Vec::new() }
    }

    /// Validate `headers.len() <= MAX_HTTP_HEADERS` and construct [`HttpHeaders`].
    ///
    /// # Errors
    ///
    /// Returns [`HttpHeadersError`] if `headers.len() > MAX_HTTP_HEADERS`.
    pub fn try_new(headers: Vec<HttpHeader>) -> Result<Self, HttpHeadersError> {
        if headers.len() > MAX_HTTP_HEADERS {
            return Err(HttpHeadersError { actual: headers.len(), max: MAX_HTTP_HEADERS });
        }
        Ok(Self { items: headers })
    }

    /// Construct [`HttpHeaders`] for a JSON request with an optional sealed [`BearerToken`].
    ///
    /// Statically verified to fit within [`MAX_HTTP_HEADERS`] with zero silent fallbacks.
    #[must_use]
    pub fn for_json_request(bearer: Option<BearerToken>) -> Self {
        const {
            assert!(
                2 <= MAX_HTTP_HEADERS,
                "MAX_HTTP_HEADERS must fit Content-Type and Authorization headers"
            );
        }
        let mut items = Vec::with_capacity(if bearer.is_some() { 2 } else { 1 });
        items.push(HttpHeader::content_type_json());
        if let Some(token) = bearer {
            items.push(HttpHeader::authorization_bearer(token));
        }
        Self { items }
    }

    /// Borrow the underlying [`HttpHeader`] slice.
    #[inline]
    #[must_use]
    pub fn as_slice(&self) -> &[HttpHeader] {
        &self.items
    }
}

impl Deref for HttpHeaders {
    type Target = [HttpHeader];

    #[inline]
    fn deref(&self) -> &Self::Target {
        &self.items
    }
}

/// Bounded non-empty UTF-8 JSON HTTP request body (`1..=1_048_576` bytes).
#[verin::domain(bytes(1..=1_048_576))]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct HttpBody(String);

/// HTTP POST JSON request handed to an [`HttpTransport`] implementation.
///
/// The [`fmt::Debug`] implementation redacts both [`HttpHeaderValue::Bearer`]
/// entries and any `Authorization` header value (case-insensitive) as
/// `"<redacted>"` so credentials never leak into diagnostic logs.
#[derive(Clone, PartialEq, Eq)]
pub struct HttpRequest {
    /// Validated target endpoint URL (typically `<base_url>/responses`).
    pub url: EndpointUrl,
    /// Bounded validated HTTP request headers (CR/LF injection unrepresentable).
    pub headers: HttpHeaders,
    /// Bounded non-empty UTF-8 JSON request body.
    pub body: HttpBody,
    /// Bounded timeout applied to this request.
    pub timeout_secs: TimeoutSecs,
}

impl fmt::Debug for HttpRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let redacted_headers: Vec<(&str, &str)> = self
            .headers
            .iter()
            .map(|header| {
                let shown = if is_sensitive_header_name(header.name.as_str()) {
                    "<redacted>"
                } else {
                    match &header.value {
                        HttpHeaderValue::Plain(value) => value.as_str(),
                        HttpHeaderValue::Bearer(_) => "<redacted>",
                    }
                };
                (header.name.as_str(), shown)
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
    /// Validated numeric HTTP status code (`100..=599`).
    pub status_code: HttpStatusCode,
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
    /// Underlying execution termination could not be confirmed after cleanup
    /// retries; callers must retain scheduler capacity until stop is confirmed.
    UnconfirmedTermination(String),
    /// Transport returned unreadable response framing or status code.
    InvalidResponse(String),
    /// Request attempted to transmit authorization credentials over non-loopback `http://`.
    InsecureAuthorizationEndpoint,
    /// Encoded HTTP request payload exceeded the transport stdin byte bound.
    RequestBodyTooLarge {
        /// Encoded payload length in bytes.
        actual: usize,
        /// Maximum permitted byte length.
        max: usize,
    },
    /// Scripted [`FakeHttpTransport`] had no queued response remaining.
    NoScriptedResponse,
}

impl fmt::Display for TransportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TimedOut(detail) => write!(f, "HTTP request timed out: {detail}"),
            Self::IoFailed(detail) => write!(f, "HTTP transport I/O failed: {detail}"),
            Self::UnconfirmedTermination(detail) => {
                write!(f, "unconfirmed HTTP transport termination: {detail}")
            }
            Self::InvalidResponse(detail) => write!(f, "invalid HTTP transport response: {detail}"),
            Self::InsecureAuthorizationEndpoint => f.write_str(
                "refusing to send authorization credentials over plaintext http:// to a non-loopback host",
            ),
            Self::RequestBodyTooLarge { actual, max } => {
                write!(f, "encoded HTTP request stdin ({actual} bytes) exceeds maximum {max} bytes")
            }
            Self::NoScriptedResponse => write!(f, "no scripted HTTP response remaining"),
        }
    }
}

impl core::error::Error for TransportError {}

/// Execution failure separating confirmed terminal errors from unconfirmed
/// terminations that may carry a still-live HTTP exchange handle.
#[derive(Debug)]
pub enum TransportFailure {
    /// Request failed with confirmed termination and no live stop handle.
    Terminal(TransportError),
    /// Termination remains unconfirmed; callers must retain capacity until any
    /// attached stop handle confirms termination.
    Unconfirmed {
        /// Structured HTTP transport error.
        error: TransportError,
        /// Still-live exchange handle retained atomically alongside `error`
        /// when termination remains unconfirmed.
        stop_handle: Option<BoxedSpawnedHttpRequest>,
    },
}

impl TransportFailure {
    /// Wrap a [`TransportError`] with no retained unconfirmed stop handle.
    ///
    /// [`TransportError::UnconfirmedTermination`] maps to [`Self::Unconfirmed`]
    /// with `stop_handle: None`; all other errors map to [`Self::Terminal`].
    #[inline]
    #[must_use]
    pub fn from_error(error: TransportError) -> Self {
        match error {
            TransportError::UnconfirmedTermination(detail) => Self::Unconfirmed {
                error: TransportError::UnconfirmedTermination(detail),
                stop_handle: None,
            },
            other => Self::Terminal(other),
        }
    }

    /// Wrap a [`TransportError`] together with its still-live exchange handle.
    #[inline]
    #[must_use]
    pub const fn with_unconfirmed_stop(
        error: TransportError,
        handle: BoxedSpawnedHttpRequest,
    ) -> Self {
        Self::Unconfirmed { error, stop_handle: Some(handle) }
    }
}

const ORPHAN_HTTP_REAPER_POLL_MS: u64 = 10;

fn adopt_orphan_http_stop_handle(mut handle: BoxedSpawnedHttpRequest) {
    drop(thread::Builder::new().name("symbiote-http-orphan-reaper".to_owned()).spawn(move || {
        while handle.cancel().is_err()
            && !matches!(
                handle.poll_stop_status(),
                HttpStopStatus::ConfirmedStopped | HttpStopStatus::ConfirmedWithResponse(_)
            )
        {
            thread::sleep(core::time::Duration::from_millis(ORPHAN_HTTP_REAPER_POLL_MS));
        }
    }));
}

fn adopt_transport_failure_stop_handle(failure: TransportFailure) -> TransportError {
    match failure {
        TransportFailure::Terminal(error) => error,
        TransportFailure::Unconfirmed { error, stop_handle } => {
            if let Some(handle) = stop_handle {
                adopt_orphan_http_stop_handle(handle);
            }
            error
        }
    }
}

/// Injectable seam for sending HTTP POST JSON requests synchronously.
pub trait HttpTransport {
    /// Return the transport's upper timeout ceiling, if it clamps per-request
    /// timeouts.
    ///
    /// [`CurlHttpTransport`] returns the underlying runner's timeout cap
    /// clamped into [`TimeoutSecs`] so durable submission deadlines match the
    /// transport's actual execution ceiling.
    #[must_use]
    fn max_timeout_secs(&self) -> Option<TimeoutSecs> {
        None
    }

    /// Execute an HTTP POST request carrying a JSON body and return its [`HttpResponse`].
    ///
    /// # Errors
    ///
    /// Returns [`TransportError`] if the request times out, transport I/O
    /// fails, or the response framing cannot be parsed.
    fn post_json(&mut self, request: &HttpRequest) -> Result<HttpResponse, TransportError>;

    /// Execute an HTTP POST JSON request tightened to `budget_ms` milliseconds
    /// when `budget_ms` is shorter than `request.timeout_secs`.
    ///
    /// Defaults to delegating to [`HttpTransport::post_json`].
    /// [`CurlHttpTransport`] overrides this to propagate exact sub-second
    /// remaining budgets into [`ProcessRunner::run_with_budget`].
    ///
    /// # Errors
    ///
    /// Returns [`TransportError`] if the request times out, transport I/O
    /// fails, or the response framing cannot be parsed.
    fn post_json_with_budget(
        &mut self,
        request: &HttpRequest,
        budget_ms: u64,
    ) -> Result<HttpResponse, TransportError> {
        let _ = budget_ms;
        self.post_json(request)
    }

    /// Prepare a worker-thread [`HttpTransport`] instance for one concurrent
    /// dispatch of `request`.
    ///
    /// Defaults to cloning `self` and delegating to
    /// [`HttpTransport::prepare_threaded_with`] so stateless or
    /// interior-synchronized transports (such as barrier-coordinated parallel
    /// transports) execute concurrently without holding a shared lock across
    /// blocking I/O. Value-stateful scripted transports such as
    /// [`FakeHttpTransport`] and wrapper transports such as
    /// [`CurlHttpTransport`] override these methods to record `request` and
    /// advance their scripted queue on `self` before returning a single-use
    /// worker transport.
    #[must_use]
    fn prepare_threaded(&mut self, request: &HttpRequest) -> Self
    where
        Self: Clone,
    {
        let fallback = self.clone();
        self.prepare_threaded_with(request, fallback)
    }

    /// Prepare a worker-thread [`HttpTransport`] instance for one concurrent
    /// dispatch of `request`, given a pre-cloned `fallback` transport.
    #[must_use]
    fn prepare_threaded_with(&mut self, request: &HttpRequest, fallback: Self) -> Self
    where
        Self: Sized,
    {
        let _ = request;
        fallback
    }

    /// Execute an HTTP POST JSON request unless `cancelled` is already set.
    ///
    /// Defaults to checking `cancelled` before delegating to
    /// [`HttpTransport::post_json`]. Lock-serialized wrappers such as
    /// `Arc<Mutex<T>>` override this method to re-check `cancelled` after
    /// acquiring the lock so cancelled work queued behind a busy transport
    /// never starts once the lock is released.
    ///
    /// # Errors
    ///
    /// Returns [`TransportError`] if the request times out, transport I/O
    /// fails, or the response framing cannot be parsed.
    fn post_json_cancellable(
        &mut self,
        request: &HttpRequest,
        cancelled: &AtomicBool,
    ) -> Result<Option<HttpResponse>, TransportError> {
        if cancelled.load(AtomicOrdering::Acquire) {
            return Ok(None);
        }
        self.post_json(request).map(Some)
    }

    /// Execute an HTTP POST JSON request tightened to `budget_ms` milliseconds
    /// unless `cancelled` is already set.
    ///
    /// Defaults to delegating to [`HttpTransport::post_json_cancellable`].
    ///
    /// # Errors
    ///
    /// Returns [`TransportError`] if the request times out, transport I/O
    /// fails, or the response framing cannot be parsed.
    fn post_json_cancellable_with_budget(
        &mut self,
        request: &HttpRequest,
        budget_ms: u64,
        cancelled: &AtomicBool,
    ) -> Result<Option<HttpResponse>, TransportError> {
        let _ = budget_ms;
        self.post_json_cancellable(request, cancelled)
    }

    /// Execute an HTTP POST JSON request with optional exact millisecond
    /// `budget_ms` and cooperative `cancelled` flag, returning any still-live
    /// exchange handle atomically alongside [`TransportError`] across any lock
    /// boundary.
    ///
    /// # Errors
    ///
    /// Returns [`TransportFailure`] carrying the [`TransportError`] and any
    /// retained [`BoxedSpawnedHttpRequest`] handle when termination could not
    /// be confirmed synchronously.
    fn post_json_with_stop_handle(
        &mut self,
        request: &HttpRequest,
        budget_ms: Option<u64>,
        cancelled: Option<&AtomicBool>,
    ) -> Result<Option<HttpResponse>, TransportFailure> {
        let result = match (cancelled, budget_ms) {
            (Some(flag), Some(ms)) => self.post_json_cancellable_with_budget(request, ms, flag),
            (Some(flag), None) => self.post_json_cancellable(request, flag),
            (None, Some(ms)) => self.post_json_with_budget(request, ms).map(Some),
            (None, None) => self.post_json(request).map(Some),
        };
        result.map_err(TransportFailure::from_error)
    }
}

/// Non-destructive termination confirmation status reported by [`SpawnedHttpRequest::poll_stop_status`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HttpStopStatus {
    /// Exchange is confirmed stopped with a captured HTTP response.
    ConfirmedWithResponse(HttpResponse),
    /// Exchange is confirmed stopped without a usable HTTP response
    /// (for example, subprocess timed out, exited nonzero, or background thread exited).
    ConfirmedStopped,
    /// Exchange is still running.
    StillRunning,
    /// Termination state could not be confirmed; callers must retain capacity conservatively.
    Inconclusive,
}

/// Injectable handle to an active HTTP POST JSON exchange supporting
/// non-blocking completion polling and cooperative cancellation.
pub trait SpawnedHttpRequest: Send {
    /// Poll whether the HTTP exchange has finished without blocking.
    ///
    /// Returns `Ok(None)` while the exchange remains in flight, or
    /// `Ok(Some(response))` once the response is ready.
    ///
    /// # Errors
    ///
    /// Returns [`TransportError`] if the exchange timed out, failed, or
    /// produced unreadable framing.
    fn try_poll(&mut self) -> Result<Option<HttpResponse>, TransportError>;

    /// Cancel the active HTTP exchange (idempotent once completed).
    ///
    /// # Errors
    ///
    /// Returns [`TransportError`] if terminating or aborting the active
    /// exchange fails unexpectedly.
    fn cancel(&mut self) -> Result<(), TransportError>;

    /// Non-destructively probe whether this handle's underlying exchange has
    /// confirmed termination, without issuing additional cancellation attempts.
    #[must_use]
    fn poll_stop_status(&mut self) -> HttpStopStatus {
        match self.try_poll() {
            Ok(Some(response)) => HttpStopStatus::ConfirmedWithResponse(response),
            Ok(None) => HttpStopStatus::StillRunning,
            Err(_) => HttpStopStatus::Inconclusive,
        }
    }
}

/// Owned dynamic [`SpawnedHttpRequest`] wrapper with a concrete nominal type for
/// RTI source indexing and heterogeneous unconfirmed-stop retention.
pub struct BoxedSpawnedHttpRequest(Box<dyn SpawnedHttpRequest>);

impl BoxedSpawnedHttpRequest {
    /// Wrap a boxed [`SpawnedHttpRequest`] trait object in a concrete handle type.
    #[inline]
    #[must_use]
    pub fn new(inner: Box<dyn SpawnedHttpRequest>) -> Self {
        Self(inner)
    }
}

impl fmt::Debug for BoxedSpawnedHttpRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("BoxedSpawnedHttpRequest").finish_non_exhaustive()
    }
}

impl SpawnedHttpRequest for BoxedSpawnedHttpRequest {
    fn try_poll(&mut self) -> Result<Option<HttpResponse>, TransportError> {
        self.0.try_poll()
    }

    fn cancel(&mut self) -> Result<(), TransportError> {
        self.0.cancel()
    }

    fn poll_stop_status(&mut self) -> HttpStopStatus {
        self.0.poll_stop_status()
    }
}

/// Injectable non-blocking seam for spawning concurrent HTTP POST JSON exchanges.
pub trait HttpTransportSpawner {
    /// Concrete [`SpawnedHttpRequest`] handle returned for each spawned call.
    type Handle: SpawnedHttpRequest;

    /// Return the spawner's upper timeout ceiling, if it clamps per-request
    /// timeouts.
    #[must_use]
    fn max_timeout_secs(&self) -> Option<TimeoutSecs> {
        None
    }

    /// Start sending `request` without blocking on the HTTP response.
    ///
    /// # Errors
    ///
    /// Returns [`TransportError`] if starting the exchange fails immediately.
    fn spawn_post_json(&mut self, request: &HttpRequest) -> Result<Self::Handle, TransportError>;

    /// Start sending `request` without blocking while tightening the underlying
    /// execution budget to `budget_ms` milliseconds.
    ///
    /// Defaults to delegating to [`HttpTransportSpawner::spawn_post_json`].
    ///
    /// # Errors
    ///
    /// Returns [`TransportError`] if starting the exchange or budget validation fails.
    fn spawn_post_json_with_budget(
        &mut self,
        request: &HttpRequest,
        budget_ms: u64,
    ) -> Result<Self::Handle, TransportError> {
        let _ = budget_ms;
        self.spawn_post_json(request)
    }

    /// Start sending `request` without blocking using optional exact
    /// millisecond `budget_ms`, returning any still-live exchange handle
    /// atomically alongside [`TransportError`] if initialization cleanup fails.
    ///
    /// # Errors
    ///
    /// Returns [`TransportFailure`] carrying the [`TransportError`] and any
    /// retained [`BoxedSpawnedHttpRequest`] handle when initialization cleanup
    /// leaves an unconfirmed exchange running.
    fn spawn_post_json_with_stop_handle(
        &mut self,
        request: &HttpRequest,
        budget_ms: Option<u64>,
    ) -> Result<Self::Handle, TransportFailure> {
        let result = match budget_ms {
            Some(ms) => self.spawn_post_json_with_budget(request, ms),
            None => self.spawn_post_json(request),
        };
        result.map_err(TransportFailure::from_error)
    }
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
        self.push_response(HttpResponse { status_code: HttpStatusCode::OK, body: body.into() });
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

    fn prepare_threaded(&mut self, request: &HttpRequest) -> Self {
        self.recorded.push(request.clone());
        let next = self.responses.pop_front().unwrap_or(Err(TransportError::NoScriptedResponse));
        Self::with_responses([next])
    }

    fn prepare_threaded_with(&mut self, request: &HttpRequest, _fallback: Self) -> Self {
        self.prepare_threaded(request)
    }
}

fn remaining_budget_ms(started_at: std::time::Instant, budget_ms: u64) -> u64 {
    let elapsed_ms = u64::try_from(started_at.elapsed().as_millis()).unwrap_or(u64::MAX);
    budget_ms.saturating_sub(elapsed_ms)
}

fn shortest_http_budget_ms(
    request_timeout: TimeoutSecs,
    ceiling: Option<TimeoutSecs>,
    budget_ms: Option<u64>,
) -> u64 {
    let effective_timeout = ceiling.map_or(request_timeout, |cap| request_timeout.min(cap));
    let timeout_ms = u64::from(effective_timeout.into_inner()).saturating_mul(1_000);
    budget_ms.map_or(timeout_ms, |ms| timeout_ms.min(ms))
}

enum SharedHttpBudgetAnchor {
    Instant(std::time::Instant),
    #[cfg(test)]
    Manual {
        clock: Arc<symbiote_runtime::ManualClock>,
        started_at: symbiote_runtime::MonotonicInstant,
    },
}

impl SharedHttpBudgetAnchor {
    fn remaining_ms(&self, budget_ms: u64) -> u64 {
        let elapsed_ms = match self {
            Self::Instant(started_at) => {
                u64::try_from(started_at.elapsed().as_millis()).unwrap_or(u64::MAX)
            }
            #[cfg(test)]
            Self::Manual { clock, started_at } => symbiote_runtime::ClockPort::now(clock.as_ref())
                .saturating_duration_since(*started_at),
        };
        budget_ms.saturating_sub(elapsed_ms)
    }
}

/// Cloneable, mutex-serialized [`HttpTransport`] wrapper that stores the
/// configured timeout ceiling outside the execution mutex as an immutable
/// invariant so deadline queries remain lock-free and cannot drift under
/// contention.
#[derive(Debug)]
pub struct SharedHttpTransport<T> {
    inner: Arc<Mutex<T>>,
    max_timeout_secs: Option<TimeoutSecs>,
    #[cfg(test)]
    test_clock: Option<Arc<symbiote_runtime::ManualClock>>,
    #[cfg(test)]
    after_pre_lock_tx: Arc<Mutex<Option<mpsc::SyncSender<()>>>>,
}

impl<T: HttpTransport> SharedHttpTransport<T> {
    /// Wrap `transport` in shared mutex ownership while recording its
    /// configured timeout ceiling immutably outside the execution mutex.
    #[must_use]
    pub fn new(transport: T) -> Self {
        let max_timeout_secs = transport.max_timeout_secs();
        Self {
            inner: Arc::new(Mutex::new(transport)),
            max_timeout_secs,
            #[cfg(test)]
            test_clock: None,
            #[cfg(test)]
            after_pre_lock_tx: Arc::new(Mutex::new(None)),
        }
    }
}

impl<T> SharedHttpTransport<T> {
    /// Inspect the inner transport under its execution mutex without exposing
    /// mutable access that could alter the wrapper's immutable timeout ceiling.
    ///
    /// # Errors
    ///
    /// Returns [`TransportError::IoFailed`] if a previous lock holder panicked.
    pub fn inspect<Out>(&self, f: impl FnOnce(&T) -> Out) -> Result<Out, TransportError> {
        let guard = self.inner.lock().map_err(|_| {
            TransportError::IoFailed("shared HTTP transport lock poisoned".to_owned())
        })?;
        Ok(f(&guard))
    }

    #[cfg(test)]
    fn start_anchor(&self) -> SharedHttpBudgetAnchor {
        if let Some(clock) = self.test_clock.as_ref() {
            return SharedHttpBudgetAnchor::Manual {
                clock: Arc::clone(clock),
                started_at: symbiote_runtime::ClockPort::now(clock.as_ref()),
            };
        }
        SharedHttpBudgetAnchor::Instant(std::time::Instant::now())
    }

    #[cfg(not(test))]
    fn start_anchor(&self) -> SharedHttpBudgetAnchor {
        let _ = &self.inner;
        SharedHttpBudgetAnchor::Instant(std::time::Instant::now())
    }

    #[cfg(test)]
    fn with_test_clock(mut self, clock: Arc<symbiote_runtime::ManualClock>) -> Self {
        self.test_clock = Some(clock);
        self
    }

    #[cfg(test)]
    fn set_after_pre_lock_signal(&self, tx: mpsc::SyncSender<()>) {
        if let Ok(mut slot) = self.after_pre_lock_tx.lock() {
            *slot = Some(tx);
        }
    }

    #[cfg(test)]
    fn notify_after_pre_lock(&self) {
        if let Ok(mut slot) = self.after_pre_lock_tx.lock()
            && let Some(tx) = slot.take()
        {
            let _ = tx.send(());
        }
    }
}

impl<T: HttpTransport> SharedHttpTransport<T> {
    fn post_locked_response(
        &self,
        request: &HttpRequest,
        budget_ms: Option<u64>,
    ) -> Result<HttpResponse, TransportError> {
        let anchor = self.start_anchor();
        #[cfg(test)]
        self.notify_after_pre_lock();
        let mut guard = self.inner.lock().map_err(|_| {
            TransportError::IoFailed("shared HTTP transport lock poisoned".to_owned())
        })?;
        let limit_ms =
            shortest_http_budget_ms(request.timeout_secs, self.max_timeout_secs, budget_ms);
        let remaining_ms = anchor.remaining_ms(limit_ms);
        if remaining_ms == 0 {
            return Err(TransportError::TimedOut("request deadline budget exhausted".to_owned()));
        }
        guard.post_json_with_budget(request, remaining_ms)
    }
}

impl<T> Clone for SharedHttpTransport<T> {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
            max_timeout_secs: self.max_timeout_secs,
            #[cfg(test)]
            test_clock: self.test_clock.as_ref().map(Arc::clone),
            #[cfg(test)]
            after_pre_lock_tx: Arc::clone(&self.after_pre_lock_tx),
        }
    }
}

impl<T: HttpTransport> HttpTransport for SharedHttpTransport<T> {
    fn max_timeout_secs(&self) -> Option<TimeoutSecs> {
        self.max_timeout_secs
    }

    fn post_json(&mut self, request: &HttpRequest) -> Result<HttpResponse, TransportError> {
        self.post_locked_response(request, None)
    }

    fn post_json_with_budget(
        &mut self,
        request: &HttpRequest,
        budget_ms: u64,
    ) -> Result<HttpResponse, TransportError> {
        self.post_locked_response(request, Some(budget_ms))
    }

    fn post_json_cancellable(
        &mut self,
        request: &HttpRequest,
        cancelled: &AtomicBool,
    ) -> Result<Option<HttpResponse>, TransportError> {
        self.post_json_with_stop_handle(request, None, Some(cancelled))
            .map_err(adopt_transport_failure_stop_handle)
    }

    fn post_json_cancellable_with_budget(
        &mut self,
        request: &HttpRequest,
        budget_ms: u64,
        cancelled: &AtomicBool,
    ) -> Result<Option<HttpResponse>, TransportError> {
        self.post_json_with_stop_handle(request, Some(budget_ms), Some(cancelled))
            .map_err(adopt_transport_failure_stop_handle)
    }

    fn post_json_with_stop_handle(
        &mut self,
        request: &HttpRequest,
        budget_ms: Option<u64>,
        cancelled: Option<&AtomicBool>,
    ) -> Result<Option<HttpResponse>, TransportFailure> {
        if cancelled.is_some_and(|flag| flag.load(AtomicOrdering::Acquire)) {
            return Ok(None);
        }
        let anchor = self.start_anchor();
        #[cfg(test)]
        self.notify_after_pre_lock();
        let mut guard = self.inner.lock().map_err(|_| {
            TransportFailure::from_error(TransportError::IoFailed(
                "shared HTTP transport lock poisoned".to_owned(),
            ))
        })?;
        if cancelled.is_some_and(|flag| flag.load(AtomicOrdering::Acquire)) {
            return Ok(None);
        }
        let limit_ms =
            shortest_http_budget_ms(request.timeout_secs, self.max_timeout_secs, budget_ms);
        let remaining_ms = anchor.remaining_ms(limit_ms);
        if remaining_ms == 0 {
            return Err(TransportFailure::from_error(TransportError::TimedOut(
                "request deadline budget exhausted".to_owned(),
            )));
        }
        guard.post_json_with_stop_handle(request, Some(remaining_ms), cancelled)
    }
}

/// Production [`HttpTransport`] delegating to `curl` via an injectable [`ProcessRunner`].
///
/// Passes the URL, headers (including any `Authorization: Bearer ...` header),
/// and JSON payload strictly through `curl`'s `-K -` standard input config so
/// credentials never appear in process `argv`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CurlHttpTransport<R> {
    program: ProgramName,
    runner: R,
}

impl<R> CurlHttpTransport<R> {
    /// Construct a [`CurlHttpTransport`] resolving `curl` from `PATH`.
    #[must_use]
    pub const fn new(runner: R) -> Self {
        Self::with_program(ProgramName::CURL, runner)
    }

    /// Construct a [`CurlHttpTransport`] using a validated [`ProgramName`].
    #[must_use]
    pub const fn with_program(program: ProgramName, runner: R) -> Self {
        Self { program, runner }
    }

    /// Return the configured validated [`ProgramName`].
    #[inline]
    #[must_use]
    pub const fn program(&self) -> &ProgramName {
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

    /// Return the fixed non-secret operational [`ChildEnvPolicy`] enforced on
    /// every `curl` child process (`NetworkProxy` and `CaBundle` profiles only,
    /// `0` provider secrets).
    #[inline]
    #[must_use]
    pub fn env_policy(&self) -> ChildEnvPolicy {
        let _ = &self.program;
        ChildEnvPolicy::network_proxy_and_ca()
    }
}

fn request_carries_auth_credential(request: &HttpRequest) -> bool {
    request.headers.iter().any(|header| {
        matches!(header.value, HttpHeaderValue::Bearer(_))
            || is_sensitive_header_name(header.name.as_str())
    })
}

fn validate_transport_security(request: &HttpRequest) -> Result<(), TransportError> {
    if request_carries_auth_credential(request) && !request.url.allows_bearer_token() {
        return Err(TransportError::InsecureAuthorizationEndpoint);
    }
    Ok(())
}

fn encode_curl_stdin_with_limit(
    stdin_raw: String,
    max_bytes: usize,
) -> Result<CommandStdin, TransportError> {
    let actual = stdin_raw.len();
    if actual > max_bytes {
        return Err(TransportError::RequestBodyTooLarge { actual, max: max_bytes });
    }
    CommandStdin::try_new(stdin_raw)
        .map_err(|_| TransportError::RequestBodyTooLarge { actual, max: MAX_COMMAND_STDIN_BYTES })
}

fn format_curl_max_time(remaining_request_ms: u64) -> String {
    if remaining_request_ms.is_multiple_of(1_000) {
        (remaining_request_ms / 1_000).to_string()
    } else {
        format!("{}.{:03}", remaining_request_ms / 1_000, remaining_request_ms % 1_000)
    }
}

fn build_curl_command_spec_with_max_time(
    program: &ProgramName,
    stdin: CommandStdin,
    max_time_arg: String,
) -> Result<CommandSpec, TransportError> {
    let args = CommandArgs::try_new(vec![
        "-q".to_owned(),
        "-sS".to_owned(),
        "-X".to_owned(),
        "POST".to_owned(),
        "--max-time".to_owned(),
        max_time_arg,
        "--write-out".to_owned(),
        "\n%{http_code}".to_owned(),
        "-K".to_owned(),
        "-".to_owned(),
    ])
    .map_err(|err| TransportError::IoFailed(err.to_string()))?;
    Ok(CommandSpec { program: program.clone(), args, stdin, working_dir: None })
}

fn build_curl_command_spec(
    program: &ProgramName,
    request: &HttpRequest,
) -> Result<CommandSpec, TransportError> {
    validate_transport_security(request)?;
    let stdin_raw = build_curl_stdin_config(request);
    let stdin = encode_curl_stdin_with_limit(stdin_raw, MAX_COMMAND_STDIN_BYTES)?;
    build_curl_command_spec_with_max_time(
        program,
        stdin,
        request.timeout_secs.into_inner().to_string(),
    )
}

fn interpret_curl_output(output: &ProcessOutput) -> Result<HttpResponse, TransportError> {
    if output.exit == ProcessExit::Exited(CURL_EXIT_TIMED_OUT) {
        return Err(TransportError::TimedOut("curl operation timed out".to_owned()));
    }

    if !output.exit.is_success() {
        return Err(TransportError::IoFailed(format!("curl {}", output.exit)));
    }

    parse_curl_stdout(&output.stdout)
}

const CURL_PROCESS_TIMEOUT_GRACE_SECS: u16 = 5;

fn map_process_error(err: &ProcessError) -> TransportError {
    match err {
        ProcessError::TimedOut { .. } => {
            TransportError::TimedOut("curl process exceeded wall-clock timeout".to_owned())
        }
        ProcessError::SpawnFailed { .. } => {
            TransportError::IoFailed("curl process failed to spawn".to_owned())
        }
        ProcessError::IoFailed(_) => TransportError::IoFailed("curl process I/O failed".to_owned()),
        ProcessError::UnconfirmedTermination(detail) => TransportError::UnconfirmedTermination(
            format!("curl process termination unconfirmed: {detail}"),
        ),
        ProcessError::NoScriptedResponse => {
            TransportError::IoFailed("curl runner had no scripted response".to_owned())
        }
    }
}

fn map_process_failure(failure: ProcessFailure) -> TransportFailure {
    match failure {
        ProcessFailure::Terminal(err) => TransportFailure::from_error(map_process_error(&err)),
        ProcessFailure::Unconfirmed { error, stop_handle } => {
            let mapped = map_process_error(&error);
            match stop_handle {
                Some(handle) => TransportFailure::with_unconfirmed_stop(
                    mapped,
                    BoxedSpawnedHttpRequest::new(Box::new(CurlSpawnedRequest { handle })),
                ),
                None => TransportFailure::Unconfirmed { error: mapped, stop_handle: None },
            }
        }
    }
}

fn clamp_cli_timeout_to_http(runner_cap: Option<CliTimeoutSecs>) -> Option<TimeoutSecs> {
    let raw = runner_cap?.as_u16().min(600);
    TimeoutSecs::try_new(raw).ok()
}

fn curl_request_budget_ms(
    request: &HttpRequest,
    runner_cap: Option<CliTimeoutSecs>,
    budget_ms: Option<u64>,
) -> u64 {
    shortest_http_budget_ms(request.timeout_secs, clamp_cli_timeout_to_http(runner_cap), budget_ms)
}

fn curl_process_limit(
    remaining_request_ms: u64,
    runner_cap: Option<CliTimeoutSecs>,
    explicit_budget: bool,
) -> (CliTimeoutSecs, u64) {
    let grace_ms = if explicit_budget {
        0
    } else {
        u64::from(CURL_PROCESS_TIMEOUT_GRACE_SECS).saturating_mul(1_000)
    };
    let max_cli_ms = u64::from(MAX_CLI_TIMEOUT_SECS).saturating_mul(1_000);
    let cap_ms = runner_cap.map_or(max_cli_ms, CliTimeoutSecs::as_millis);
    let process_budget_ms = remaining_request_ms.saturating_add(grace_ms).min(cap_ms);
    let secs =
        u16::try_from(process_budget_ms.div_ceil(1_000).clamp(1, u64::from(MAX_CLI_TIMEOUT_SECS)))
            .unwrap_or(MAX_CLI_TIMEOUT_SECS);
    let derived = NonZeroU16::new(secs)
        .and_then(|nz| CliTimeoutSecs::try_new(nz).ok())
        .unwrap_or(CliTimeoutSecs::MAX);
    let process_timeout = runner_cap.map_or(derived, |cap| derived.min(cap));
    (process_timeout, process_budget_ms)
}

fn prepare_curl_dispatch_with_anchor(
    program: &ProgramName,
    request: &HttpRequest,
    runner_cap: Option<CliTimeoutSecs>,
    budget_ms: Option<u64>,
    anchor: &SharedHttpBudgetAnchor,
    setup_hook: impl FnOnce(),
) -> Result<(CommandSpec, CliTimeoutSecs, u64), TransportError> {
    let request_budget_ms = curl_request_budget_ms(request, runner_cap, budget_ms);
    if request_budget_ms == 0 {
        return Err(TransportError::TimedOut("request deadline budget exhausted".to_owned()));
    }
    validate_transport_security(request)?;
    let stdin_raw = build_curl_stdin_config(request);
    let stdin = encode_curl_stdin_with_limit(stdin_raw, MAX_COMMAND_STDIN_BYTES)?;
    setup_hook();
    let remaining_request_ms = anchor.remaining_ms(request_budget_ms);
    if remaining_request_ms == 0 {
        return Err(TransportError::TimedOut("request deadline budget exhausted".to_owned()));
    }
    let spec = build_curl_command_spec_with_max_time(
        program,
        stdin,
        format_curl_max_time(remaining_request_ms),
    )?;
    let (timeout, process_budget_ms) =
        curl_process_limit(remaining_request_ms, runner_cap, budget_ms.is_some());
    Ok((spec, timeout, process_budget_ms))
}

fn prepare_curl_dispatch(
    program: &ProgramName,
    request: &HttpRequest,
    runner_cap: Option<CliTimeoutSecs>,
    budget_ms: Option<u64>,
) -> Result<(CommandSpec, CliTimeoutSecs, u64), TransportError> {
    let anchor = SharedHttpBudgetAnchor::Instant(std::time::Instant::now());
    prepare_curl_dispatch_with_anchor(program, request, runner_cap, budget_ms, &anchor, || {})
}

impl<R: ProcessRunner> CurlHttpTransport<R> {
    fn run_sync_with_proxy_env(
        &mut self,
        request: &HttpRequest,
        budget_ms: Option<u64>,
    ) -> Result<HttpResponse, TransportError> {
        self.post_json_with_stop_handle(request, budget_ms, None)
            .map_err(adopt_transport_failure_stop_handle)?
            .ok_or_else(|| {
                TransportError::IoFailed(
                    "curl process completed without captured output".to_owned(),
                )
            })
    }
}

impl<R: ProcessRunner> HttpTransport for CurlHttpTransport<R> {
    fn max_timeout_secs(&self) -> Option<TimeoutSecs> {
        clamp_cli_timeout_to_http(self.runner.max_timeout())
    }

    fn post_json(&mut self, request: &HttpRequest) -> Result<HttpResponse, TransportError> {
        self.run_sync_with_proxy_env(request, None)
    }

    fn post_json_with_budget(
        &mut self,
        request: &HttpRequest,
        budget_ms: u64,
    ) -> Result<HttpResponse, TransportError> {
        self.run_sync_with_proxy_env(request, Some(budget_ms))
    }

    fn prepare_threaded(&mut self, request: &HttpRequest) -> Self
    where
        Self: Clone,
    {
        let fallback = self.clone();
        self.prepare_threaded_with(request, fallback)
    }

    fn prepare_threaded_with(&mut self, request: &HttpRequest, fallback: Self) -> Self {
        let Ok(spec) = build_curl_command_spec(&self.program, request) else {
            return fallback;
        };
        let runner = self.runner.prepare_threaded_with(&spec, fallback.runner);
        Self { program: fallback.program, runner }
    }

    fn post_json_cancellable(
        &mut self,
        request: &HttpRequest,
        cancelled: &AtomicBool,
    ) -> Result<Option<HttpResponse>, TransportError> {
        self.post_json_with_stop_handle(request, None, Some(cancelled))
            .map_err(adopt_transport_failure_stop_handle)
    }

    fn post_json_cancellable_with_budget(
        &mut self,
        request: &HttpRequest,
        budget_ms: u64,
        cancelled: &AtomicBool,
    ) -> Result<Option<HttpResponse>, TransportError> {
        self.post_json_with_stop_handle(request, Some(budget_ms), Some(cancelled))
            .map_err(adopt_transport_failure_stop_handle)
    }

    fn post_json_with_stop_handle(
        &mut self,
        request: &HttpRequest,
        budget_ms: Option<u64>,
        cancelled: Option<&AtomicBool>,
    ) -> Result<Option<HttpResponse>, TransportFailure> {
        if cancelled.is_some_and(|flag| flag.load(AtomicOrdering::Acquire)) {
            return Ok(None);
        }
        let (spec, timeout, process_budget_ms) =
            prepare_curl_dispatch(&self.program, request, self.runner.max_timeout(), budget_ms)
                .map_err(TransportFailure::from_error)?;
        let env_policy = ChildEnvPolicy::network_proxy_and_ca();
        let Some(output) = self
            .runner
            .run_with_env_policy(
                &spec,
                &env_policy,
                Some(timeout),
                Some(process_budget_ms),
                cancelled,
            )
            .map_err(map_process_failure)?
        else {
            return Ok(None);
        };
        interpret_curl_output(&output).map(Some).map_err(TransportFailure::from_error)
    }
}

/// Non-blocking [`SpawnedHttpRequest`] handle backed by a spawned `curl` child process.
#[derive(Debug)]
pub struct CurlSpawnedRequest<H> {
    handle: H,
}

impl<H: SpawnedProcess> SpawnedHttpRequest for CurlSpawnedRequest<H> {
    fn try_poll(&mut self) -> Result<Option<HttpResponse>, TransportError> {
        let Some(output) = self.handle.try_wait().map_err(|err| map_process_error(&err))? else {
            return Ok(None);
        };
        interpret_curl_output(&output).map(Some)
    }

    fn cancel(&mut self) -> Result<(), TransportError> {
        self.handle.kill().map_err(|err| map_process_error(&err))
    }

    fn poll_stop_status(&mut self) -> HttpStopStatus {
        match self.handle.poll_stop_status() {
            ProcessStopStatus::ConfirmedWithOutput { output, .. } => interpret_curl_output(&output)
                .map_or(HttpStopStatus::ConfirmedStopped, HttpStopStatus::ConfirmedWithResponse),
            ProcessStopStatus::ConfirmedStopped(_) => HttpStopStatus::ConfirmedStopped,
            ProcessStopStatus::StillRunning => HttpStopStatus::StillRunning,
            ProcessStopStatus::Inconclusive => HttpStopStatus::Inconclusive,
        }
    }
}

impl<S: ProcessSpawner> HttpTransportSpawner for CurlHttpTransport<S> {
    type Handle = CurlSpawnedRequest<S::Handle>;

    fn max_timeout_secs(&self) -> Option<TimeoutSecs> {
        clamp_cli_timeout_to_http(self.runner.max_timeout())
    }

    fn spawn_post_json(&mut self, request: &HttpRequest) -> Result<Self::Handle, TransportError> {
        self.spawn_post_json_with_stop_handle(request, None)
            .map_err(adopt_transport_failure_stop_handle)
    }

    fn spawn_post_json_with_budget(
        &mut self,
        request: &HttpRequest,
        budget_ms: u64,
    ) -> Result<Self::Handle, TransportError> {
        self.spawn_post_json_with_stop_handle(request, Some(budget_ms))
            .map_err(adopt_transport_failure_stop_handle)
    }

    fn spawn_post_json_with_stop_handle(
        &mut self,
        request: &HttpRequest,
        budget_ms: Option<u64>,
    ) -> Result<Self::Handle, TransportFailure> {
        let (spec, timeout, process_budget_ms) =
            prepare_curl_dispatch(&self.program, request, self.runner.max_timeout(), budget_ms)
                .map_err(TransportFailure::from_error)?;
        let env_policy = ChildEnvPolicy::network_proxy_and_ca();
        let handle = self
            .runner
            .spawn_with_env_policy(&spec, &env_policy, Some(timeout), Some(process_budget_ms))
            .map_err(map_process_failure)?;
        Ok(CurlSpawnedRequest { handle })
    }
}

struct ThreadedHttpOutcome {
    result: Result<HttpResponse, TransportError>,
    unconfirmed_stop: Option<BoxedSpawnedHttpRequest>,
}

fn reap_joined_http_worker(
    handle_rx: &mpsc::Receiver<thread::JoinHandle<()>>,
    exited_tx: &mpsc::SyncSender<()>,
) {
    if let Ok(worker) = handle_rx.recv() {
        drop(worker.join());
        let _ = exited_tx.send(());
    }
}

enum ThreadedHttpStopState {
    Running,
    ConfirmedStopped,
    UnconfirmedWithHandle(BoxedSpawnedHttpRequest),
    UnconfirmedPermanent,
}

/// Non-blocking [`SpawnedHttpRequest`] handle backed by a background thread executing an [`HttpTransport`].
///
/// [`SpawnedHttpRequest::cancel`] marks the handle cancelled so work that has
/// not yet entered [`HttpTransport::post_json`] (including work waiting on a
/// shared [`SharedHttpTransport`] lock) is skipped, and retains its completion signal
/// until the background thread actually exits so callers never release
/// scheduler capacity while execution remains active. Prefer
/// [`CurlHttpTransport`] over [`symbiote_adapter_cli::StdProcessRunner`]
/// (`HttpTransportSpawner`) when real OS process termination is required.
pub struct ThreadedHttpHandle {
    receiver: Option<mpsc::Receiver<ThreadedHttpOutcome>>,
    state: ThreadedHttpStopState,
    exited_rx: Option<mpsc::Receiver<()>>,
    cancelled: Arc<AtomicBool>,
}

impl fmt::Debug for ThreadedHttpHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ThreadedHttpHandle")
            .field("cancelled", &self.is_cancelled())
            .field("completed", &matches!(self.state, ThreadedHttpStopState::ConfirmedStopped))
            .field(
                "has_unconfirmed_stop",
                &matches!(
                    self.state,
                    ThreadedHttpStopState::UnconfirmedWithHandle(_)
                        | ThreadedHttpStopState::UnconfirmedPermanent
                ),
            )
            .finish_non_exhaustive()
    }
}

impl ThreadedHttpHandle {
    /// Return `true` if [`SpawnedHttpRequest::cancel`] has marked this handle cancelled.
    #[inline]
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(AtomicOrdering::Acquire)
    }

    fn check_thread_exited(&mut self) -> bool {
        let Some(exited_rx) = self.exited_rx.as_ref() else {
            return true;
        };
        if exited_rx.try_recv().is_ok() {
            self.exited_rx = None;
            true
        } else {
            false
        }
    }

    fn absorb_outcome_from_receiver(&mut self) -> Option<Result<HttpResponse, TransportError>> {
        match self.receiver.take().and_then(|rx| rx.try_recv().ok()) {
            Some(ThreadedHttpOutcome { result, unconfirmed_stop: Some(stop) }) => {
                self.state = ThreadedHttpStopState::UnconfirmedWithHandle(stop);
                Some(result)
            }
            Some(ThreadedHttpOutcome {
                result: err @ Err(TransportError::UnconfirmedTermination(_)),
                unconfirmed_stop: None,
            }) => {
                self.state = ThreadedHttpStopState::UnconfirmedPermanent;
                Some(err)
            }
            Some(ThreadedHttpOutcome { result, unconfirmed_stop: None }) => {
                self.state = ThreadedHttpStopState::ConfirmedStopped;
                Some(result)
            }
            None => {
                self.state = ThreadedHttpStopState::ConfirmedStopped;
                None
            }
        }
    }
}

impl SpawnedHttpRequest for ThreadedHttpHandle {
    fn try_poll(&mut self) -> Result<Option<HttpResponse>, TransportError> {
        match self.state {
            ThreadedHttpStopState::ConfirmedStopped => {
                return Err(TransportError::IoFailed("HTTP handle already completed".to_owned()));
            }
            ThreadedHttpStopState::UnconfirmedWithHandle(_)
            | ThreadedHttpStopState::UnconfirmedPermanent => {
                return Err(TransportError::UnconfirmedTermination(
                    "HTTP exchange termination remains unconfirmed".to_owned(),
                ));
            }
            ThreadedHttpStopState::Running => {}
        }
        if !self.check_thread_exited() {
            return Ok(None);
        }
        match self.absorb_outcome_from_receiver() {
            Some(result) => result.map(Some),
            None => Err(TransportError::IoFailed(
                "HTTP worker thread exited without response".to_owned(),
            )),
        }
    }

    fn cancel(&mut self) -> Result<(), TransportError> {
        self.cancelled.store(true, AtomicOrdering::Release);
        if matches!(self.state, ThreadedHttpStopState::Running) {
            if !self.check_thread_exited() {
                return Err(TransportError::IoFailed(
                    "cooperative cancellation requested while HTTP worker thread is still executing"
                        .to_owned(),
                ));
            }
            drop(self.absorb_outcome_from_receiver());
        }
        match &mut self.state {
            ThreadedHttpStopState::ConfirmedStopped => Ok(()),
            ThreadedHttpStopState::UnconfirmedWithHandle(stop) => {
                stop.cancel()?;
                self.state = ThreadedHttpStopState::ConfirmedStopped;
                Ok(())
            }
            ThreadedHttpStopState::UnconfirmedPermanent | ThreadedHttpStopState::Running => {
                Err(TransportError::UnconfirmedTermination(
                    "HTTP exchange termination remains unconfirmed without a stop handle"
                        .to_owned(),
                ))
            }
        }
    }

    fn poll_stop_status(&mut self) -> HttpStopStatus {
        if matches!(self.state, ThreadedHttpStopState::Running) {
            if !self.check_thread_exited() {
                return HttpStopStatus::StillRunning;
            }
            drop(self.absorb_outcome_from_receiver());
        }
        match &mut self.state {
            ThreadedHttpStopState::ConfirmedStopped => HttpStopStatus::ConfirmedStopped,
            ThreadedHttpStopState::UnconfirmedWithHandle(stop) => match stop.poll_stop_status() {
                HttpStopStatus::ConfirmedStopped | HttpStopStatus::ConfirmedWithResponse(_) => {
                    self.state = ThreadedHttpStopState::ConfirmedStopped;
                    HttpStopStatus::ConfirmedStopped
                }
                HttpStopStatus::StillRunning => HttpStopStatus::StillRunning,
                HttpStopStatus::Inconclusive => HttpStopStatus::Inconclusive,
            },
            ThreadedHttpStopState::UnconfirmedPermanent | ThreadedHttpStopState::Running => {
                HttpStopStatus::Inconclusive
            }
        }
    }
}

impl Drop for ThreadedHttpHandle {
    fn drop(&mut self) {
        self.cancelled.store(true, AtomicOrdering::Release);
    }
}

/// Concurrent [`HttpTransportSpawner`] executing each HTTP POST JSON call on a
/// background thread via an [`HttpTransport`].
///
/// Each [`HttpTransportSpawner::spawn_post_json`] call prepares a per-thread
/// worker via [`HttpTransport::prepare_threaded`] so barrier-synchronized and
/// stateless transports execute concurrently without holding a shared lock
/// across blocking I/O, while [`FakeHttpTransport`] records every request and
/// advances through its scripted response queue in order. For custom stateful
/// transports that do not override `prepare_threaded`, wrap them in
/// [`SharedHttpTransport`] (which stores timeout ceilings lock-free outside
/// the execution mutex) or use interior synchronization.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadedHttpTransportSpawner<T> {
    transport: T,
}

impl<T> ThreadedHttpTransportSpawner<T> {
    /// Wrap a cloneable [`HttpTransport`] for concurrent background execution.
    #[inline]
    #[must_use]
    pub const fn new(transport: T) -> Self {
        Self { transport }
    }

    /// Borrow the underlying [`HttpTransport`].
    #[inline]
    #[must_use]
    pub const fn transport(&self) -> &T {
        &self.transport
    }

    /// Mutably borrow the underlying [`HttpTransport`].
    #[inline]
    #[must_use]
    pub const fn transport_mut(&mut self) -> &mut T {
        &mut self.transport
    }
}

impl<T: HttpTransport + Clone + Send + 'static> HttpTransportSpawner
    for ThreadedHttpTransportSpawner<T>
{
    type Handle = ThreadedHttpHandle;

    fn max_timeout_secs(&self) -> Option<TimeoutSecs> {
        self.transport.max_timeout_secs()
    }

    fn spawn_post_json(&mut self, request: &HttpRequest) -> Result<Self::Handle, TransportError> {
        self.spawn_inner(request, None)
    }

    fn spawn_post_json_with_budget(
        &mut self,
        request: &HttpRequest,
        budget_ms: u64,
    ) -> Result<Self::Handle, TransportError> {
        self.spawn_inner(request, Some(budget_ms))
    }
}

impl<T: HttpTransport + Clone + Send + 'static> ThreadedHttpTransportSpawner<T> {
    fn spawn_inner(
        &mut self,
        request: &HttpRequest,
        budget_ms: Option<u64>,
    ) -> Result<ThreadedHttpHandle, TransportError> {
        let started_at = std::time::Instant::now();
        let limit_ms = shortest_http_budget_ms(
            request.timeout_secs,
            self.transport.max_timeout_secs(),
            budget_ms,
        );
        let mut transport = self.transport.prepare_threaded(request);
        let owned_request = request.clone();
        let cancelled = Arc::new(AtomicBool::new(false));
        let cancelled_worker = Arc::clone(&cancelled);
        let (tx, rx) = mpsc::sync_channel::<ThreadedHttpOutcome>(1);
        let (handle_tx, handle_rx) = mpsc::sync_channel::<thread::JoinHandle<()>>(1);
        let (exited_tx, exited_rx) = mpsc::sync_channel::<()>(1);

        let _reaper = thread::Builder::new()
            .spawn(move || reap_joined_http_worker(&handle_rx, &exited_tx))
            .map_err(|err| TransportError::IoFailed(err.to_string()))?;

        let worker_handle = thread::Builder::new()
            .spawn(move || {
                if cancelled_worker.load(AtomicOrdering::Acquire) {
                    return;
                }
                let remaining_ms = remaining_budget_ms(started_at, limit_ms);
                let call_result = if remaining_ms == 0 {
                    Err(TransportFailure::from_error(TransportError::TimedOut(
                        "request deadline budget exhausted".to_owned(),
                    )))
                } else {
                    transport.post_json_with_stop_handle(
                        &owned_request,
                        Some(remaining_ms),
                        Some(&cancelled_worker),
                    )
                };
                let (outcome, unconfirmed_stop) = match call_result {
                    Ok(Some(response)) => (Ok(response), None),
                    Ok(None) => return,
                    Err(TransportFailure::Terminal(error)) => (Err(error), None),
                    Err(TransportFailure::Unconfirmed { error, stop_handle }) => {
                        (Err(error), stop_handle)
                    }
                };
                let must_deliver = unconfirmed_stop.is_some()
                    || matches!(outcome, Err(TransportError::UnconfirmedTermination(_)));
                if must_deliver || !cancelled_worker.load(AtomicOrdering::Acquire) {
                    drop(tx.send(ThreadedHttpOutcome { result: outcome, unconfirmed_stop }));
                }
            })
            .map_err(|err| TransportError::IoFailed(err.to_string()))?;
        drop(handle_tx.send(worker_handle));

        Ok(ThreadedHttpHandle {
            receiver: Some(rx),
            state: ThreadedHttpStopState::Running,
            exited_rx: Some(exited_rx),
            cancelled,
        })
    }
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

fn build_curl_stdin_config(request: &HttpRequest) -> String {
    let mut cfg = String::new();
    let escaped_url = escape_curl_config_value(request.url.as_str());
    let _ = writeln!(cfg, "url = \"{escaped_url}\"");

    let has_content_type = request
        .headers
        .iter()
        .any(|header| header.name.as_str().eq_ignore_ascii_case("content-type"));
    if !has_content_type {
        let _ = writeln!(cfg, "header = \"Content-Type: application/json\"");
    }

    for header in request.headers.iter() {
        let escaped_name = escape_curl_config_value(header.name.as_str());
        let escaped_value = match &header.value {
            HttpHeaderValue::Plain(value) => escape_curl_config_value(value.as_str()),
            HttpHeaderValue::Bearer(token) => {
                format!("Bearer {}", escape_curl_config_value(token.expose_secret()))
            }
        };
        let _ = writeln!(cfg, "header = \"{escaped_name}: {escaped_value}\"");
    }

    let escaped_body = escape_curl_config_value(request.body.as_str());
    let _ = writeln!(cfg, "data-raw = \"{escaped_body}\"");
    cfg
}

fn parse_curl_stdout(stdout: &str) -> Result<HttpResponse, TransportError> {
    let Some((body, status_line)) = stdout.rsplit_once('\n') else {
        return Err(TransportError::InvalidResponse(
            "curl output missing trailing HTTP status line".to_owned(),
        ));
    };
    let raw_code = status_line
        .trim()
        .parse::<u16>()
        .map_err(|_| TransportError::InvalidResponse("unparseable HTTP status code".to_owned()))?;
    let status_code = HttpStatusCode::try_new(raw_code).map_err(|_| {
        TransportError::InvalidResponse(format!("HTTP status code {raw_code} outside 100..=599"))
    })?;
    Ok(HttpResponse { status_code, body: body.to_owned() })
}

#[cfg(test)]
mod tests {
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
        HttpStatusCode, HttpTransport, HttpTransportSpawner, MAX_HTTP_HEADERS, SpawnedHttpRequest,
        ThreadedHttpTransportSpawner, TransportError,
    };
    use crate::config::{BearerToken, EndpointUrl, TimeoutSecs};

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

            assert!(HttpStatusCode::try_new(99).is_err());
            assert!(HttpStatusCode::try_new(600).is_err());
            assert!(schemars::schema_for!(HttpStatusCode).as_object().is_some());
        }
    }

    mod http_headers {
        use super::*;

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
                format!("{:?}", HttpHeaderPlainValue::APPLICATION_JSON)
                    .contains("application/json")
            );
            let custom_json = HttpHeaderPlainValue::from_str("application/json");
            assert_eq!(custom_json.as_ref().ok(), Some(&HttpHeaderPlainValue::APPLICATION_JSON));

            let mut vals = BTreeSet::new();
            assert!(vals.insert(HttpHeaderPlainValue::APPLICATION_JSON));
            if let Ok(other) = HttpHeaderPlainValue::from_str("text/plain") {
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
            transport.push_response(HttpResponse {
                status_code: HttpStatusCode::const_new::<503>(),
                body: "busy".to_owned(),
            });
            transport.push_error(TransportError::TimedOut("slow".to_owned()));
            assert_eq!(transport.remaining(), 3);

            let checked = sample_request(vec![], r#"{"a":1}"#)
                .zip(sample_request(vec![], r#"{"b":2}"#))
                .zip(sample_request(vec![], r#"{"c":3}"#))
                .zip(sample_request(vec![], r#"{"d":4}"#))
                .map(|(((req_a, req_b), req_c), req_d)| {
                    assert_eq!(
                        transport.post_json(&req_a),
                        Ok(HttpResponse {
                            status_code: HttpStatusCode::OK,
                            body: r#"{"id":"r1"}"#.to_owned(),
                        })
                    );
                    assert_eq!(
                        transport.post_json(&req_b),
                        Ok(HttpResponse {
                            status_code: HttpStatusCode::const_new::<503>(),
                            body: "busy".to_owned(),
                        })
                    );
                    assert_eq!(
                        transport.post_json(&req_c),
                        Err(TransportError::TimedOut("slow".to_owned()))
                    );
                    assert_eq!(
                        transport.post_json(&req_d),
                        Err(TransportError::NoScriptedResponse)
                    );
                    assert_eq!(transport.remaining(), 0);
                    assert_eq!(transport.recorded(), &[req_a, req_b, req_c, req_d]);
                });
            assert_eq!(checked, Some(()));

            let preloaded = FakeHttpTransport::with_responses([Ok(HttpResponse {
                status_code: HttpStatusCode::const_new::<201>(),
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
                        fn run(
                            &mut self,
                            _spec: &CommandSpec,
                        ) -> Result<ProcessOutput, ProcessError> {
                            Ok(ProcessOutput::new(
                                ProcessExit::SUCCESS,
                                String::new(),
                                String::new(),
                            ))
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
                                resp,
                                Ok(HttpResponse {
                                    status_code: HttpStatusCode::OK,
                                    body: "{\"id\":\"resp_1\",\"status\":\"completed\"}".to_owned(),
                                })
                            );

                            let specs = transport.runner().recorded();
                            assert_eq!(specs.len(), 1);
                            let spec = &specs[0];
                            assert_eq!(spec.program.as_str(), "curl");
                            assert!(spec.args.contains(&"-K".to_owned()));
                            assert!(spec.args.contains(&"-".to_owned()));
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
                                spec.stdin
                                    .contains("url = \"https://api.example.com/v1/responses\"")
                            );
                            assert!(
                                spec.stdin.contains("header = \"Content-Type: application/json\"")
                            );
                            assert!(
                                spec.stdin.contains(
                                    "header = \"Authorization: Bearer sk-never-in-argv\""
                                )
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
                    let inner_len = crate::transport::MAX_HTTP_BODY_BYTES
                        - body_prefix.len()
                        - body_suffix.len();
                    let max_body =
                        format!("{body_prefix}{}{body_suffix}", "\\\"ab".repeat(inner_len / 4));
                    assert_eq!(max_url.len(), 2_048);
                    assert_eq!(max_body.len(), crate::transport::MAX_HTTP_BODY_BYTES);

                    let checked = EndpointUrl::try_new(max_url)
                        .ok()
                        .zip(BearerToken::try_new(max_secret).ok())
                        .zip(HttpBody::try_new(max_body).ok())
                        .and_then(|((url, token), body)| {
                            let headers = HttpHeaders::try_new(vec![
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
                                resp,
                                Ok(HttpResponse {
                                    status_code: HttpStatusCode::OK,
                                    body: "{\"id\":\"resp_max\",\"status\":\"completed\"}"
                                        .to_owned(),
                                })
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
                        .zip(symbiote_adapter_cli::PromptText::try_new(max_prompt).ok())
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

                    let checked =
                        EndpointUrl::from_str("http://api.example.com/v1/responses")
                            .ok()
                            .zip(EndpointUrl::from_str("http://127.0.0.1:8080/v1/responses").ok())
                            .zip(BearerToken::from_str("sk-plaintext-guard").ok())
                            .zip(HttpHeaderName::from_str("X-Api-Key").ok())
                            .zip(HttpHeaderPlainValue::from_str("sk-plain-key").ok())
                            .zip(HttpBody::from_str("{}").ok())
                            .and_then(
                                |(
                                    ((((remote_http, loopback_http), token), api_key), plain_val),
                                    body,
                                )| {
                                    let bearer_headers = HttpHeaders::try_new(vec![
                                        HttpHeader::authorization_bearer(token.clone()),
                                    ])
                                    .ok()?;
                                    let plain_auth_headers =
                                        HttpHeaders::try_new(vec![HttpHeader::plain(
                                            api_key, plain_val,
                                        )])
                                        .ok()?;
                                    let loopback_headers = HttpHeaders::try_new(vec![
                                        HttpHeader::authorization_bearer(token),
                                    ])
                                    .ok()?;
                                    let unauth_headers =
                                        HttpHeaders::try_new(vec![HttpHeader::content_type_json()])
                                            .ok()?;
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
                                handle.try_poll(),
                                Ok(Some(HttpResponse {
                                    status_code: HttpStatusCode::OK,
                                    body: "{\"id\":\"r1\",\"status\":\"completed\"}".to_owned(),
                                }))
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
                Ok(HttpResponse {
                    status_code: HttpStatusCode::OK,
                    body: request.body.as_str().to_owned(),
                })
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
            base_fake.push_json_ok(r#"{"value":"A"}"#);
            base_fake.push_json_ok(r#"{"value":"B"}"#);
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
            fake.push_json_ok(r#"{"id":"first"}"#);
            fake.push_json_ok(r#"{"id":"second"}"#);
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
                            resp_1.map_or_default(|r| r.body),
                            resp_2.map_or_default(|r| r.body),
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
            fake.push_json_ok(r#"{"id":"blocker"}"#);
            fake.push_json_ok(r#"{"id":"first"}"#);
            fake.push_json_ok(r#"{"id":"second"}"#);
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

                    if let (Ok(mut blocker), Ok(mut cancelled)) = (blocker_handle, cancelled_handle)
                    {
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
            fn post_json(
                &mut self,
                _request: &HttpRequest,
            ) -> Result<HttpResponse, TransportError> {
                Err(TransportError::NoScriptedResponse)
            }

            fn prepare_threaded(&mut self, _request: &HttpRequest) -> Self {
                let gate =
                    self.pending_gate.lock().ok().and_then(|mut slot| slot.take()).map(Arc::new);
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

            let checked = sample_request(Vec::new(), r#"{"req":"drop-ok"}"#).map(|req| {
                let (entered_tx, entered_rx) = mpsc::sync_channel::<()>(1);
                let (release_tx, release_rx) = mpsc::sync_channel::<()>(1);
                let expected = HttpResponse {
                    status_code: HttpStatusCode::OK,
                    body: r#"{"after":"drop"}"#.to_owned(),
                };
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

            let checked = sample_request(Vec::new(), r#"{"req":"tls-drop"}"#).map(|req| {
                let (entered_tx, entered_rx) = mpsc::sync_channel::<()>(1);
                let (release_tx, release_rx) = mpsc::sync_channel::<()>(1);
                let expected = HttpResponse {
                    status_code: HttpStatusCode::OK,
                    body: r#"{"after":"tls-drop"}"#.to_owned(),
                };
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
            fn post_json(
                &mut self,
                _request: &HttpRequest,
            ) -> Result<HttpResponse, TransportError> {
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
                Ok(HttpResponse {
                    status_code: HttpStatusCode::OK,
                    body: r#"{"ok":true}"#.to_owned(),
                })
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
                let mut spawner_expired =
                    ThreadedHttpTransportSpawner::new(HttpBudgetSpyTransport {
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
                let mut spawner_reduced =
                    ThreadedHttpTransportSpawner::new(HttpBudgetSpyTransport {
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
                let shared = super::super::SharedHttpTransport::new(HttpBudgetSpyTransport {
                    prepare_delay_ms: 0,
                    observed_budget_ms: Arc::clone(&observed_mutex),
                })
                .with_test_clock(Arc::clone(&clock));
                let mut waiter = shared.clone();
                let hold_until_anchored =
                    |shared_ref: super::super::SharedHttpTransport<HttpBudgetSpyTransport>,
                     clk: Arc<symbiote_runtime::ManualClock>,
                     advance_ms: u64| {
                        let (locked_tx, locked_rx) = std::sync::mpsc::sync_channel::<()>(1);
                        let (anchored_tx, anchored_rx) = std::sync::mpsc::sync_channel::<()>(1);
                        shared_ref.set_after_pre_lock_signal(anchored_tx);
                        let handle = thread::spawn(move || {
                            drop(shared_ref.inspect(|_| {
                                let _ = locked_tx.send(());
                                assert_eq!(
                                    anchored_rx.recv_timeout(Duration::from_secs(5)),
                                    Ok(())
                                );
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

            fn post_json(
                &mut self,
                _request: &HttpRequest,
            ) -> Result<HttpResponse, TransportError> {
                Err(TransportError::NoScriptedResponse)
            }

            fn post_json_with_budget(
                &mut self,
                _request: &HttpRequest,
                budget_ms: u64,
            ) -> Result<HttpResponse, TransportError> {
                self.observed_budget_ms.store(budget_ms, std::sync::atomic::Ordering::Release);
                Ok(HttpResponse {
                    status_code: HttpStatusCode::OK,
                    body: r#"{"ok":true}"#.to_owned(),
                })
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

            let checked =
                sample_request(Vec::new(), r#"{"req":"timeout-anchor"}"#).map(|mut req| {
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
                    let mut shared =
                        super::super::SharedHttpTransport::new(CeilingHttpBudgetSpyTransport {
                            ceiling: Some(t1),
                            observed_budget_ms: Arc::clone(&seen_mutex),
                        })
                        .with_test_clock(Arc::clone(&clock));
                    let hold_and_advance =
                        |transport: super::super::SharedHttpTransport<
                            CeilingHttpBudgetSpyTransport,
                        >,
                         clk: Arc<symbiote_runtime::ManualClock>,
                         advance_ms: u64| {
                            let (locked_tx, locked_rx) = std::sync::mpsc::sync_channel::<()>(1);
                            let (anchored_tx, anchored_rx) = std::sync::mpsc::sync_channel::<()>(1);
                            transport.set_after_pre_lock_signal(anchored_tx);
                            let handle = thread::spawn(move || {
                                drop(transport.inspect(|_| {
                                    let _ = locked_tx.send(());
                                    assert_eq!(
                                        anchored_rx.recv_timeout(Duration::from_secs(5)),
                                        Ok(())
                                    );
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
                Ok(Some(ProcessOutput::new(
                    ProcessExit::SUCCESS,
                    "{\"ok\":true}\n200",
                    String::new(),
                )))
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
                        symbiote_adapter_cli::BoxedSpawnedProcess::new(Box::new(
                            CurlCeilingSpyHandle,
                        )),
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
                // Request expiry is separate from process cleanup grace.
                assert_eq!(super::super::curl_request_budget_ms(&req, Some(cap), None), 4_000);
                assert_eq!(
                    super::super::curl_request_budget_ms(&req, Some(cap), Some(10_000)),
                    4_000
                );
                assert_eq!(super::super::curl_request_budget_ms(&req, Some(cap), Some(750)), 750);
                assert_eq!(
                    super::super::curl_process_limit(750, Some(cap), true),
                    (symbiote_adapter_cli::CliTimeoutSecs::const_new::<1>(), 750)
                );
                assert_eq!(
                    super::super::curl_process_limit(700, Some(cap30), false),
                    (symbiote_adapter_cli::CliTimeoutSecs::const_new::<6>(), 5_700)
                );

                // Deterministic setup-delay tests using ManualClock:
                // 1) 1s request + 30s runner ceiling + 1.2s setup -> rejected BEFORE launch!
                let mut one_sec_req = req.clone();
                one_sec_req.timeout_secs = TimeoutSecs::const_new::<1>();
                let clk1 = Arc::new(symbiote_runtime::ManualClock::new());
                let anchor1 = super::super::SharedHttpBudgetAnchor::Manual {
                    clock: Arc::clone(&clk1),
                    started_at: symbiote_runtime::ClockPort::now(clk1.as_ref()),
                };
                let expired_res = super::super::prepare_curl_dispatch_with_anchor(
                    &ProgramName::CURL,
                    &one_sec_req,
                    Some(cap30),
                    None,
                    &anchor1,
                    || {
                        let _ = clk1.advance_millis(1_200);
                    },
                );
                assert!(matches!(expired_res, Err(TransportError::TimedOut(_))));

                // 2) 1s request + 30s ceiling + 300ms setup -> --max-time 0.700, process budget 5_700ms.
                let clk2 = Arc::new(symbiote_runtime::ManualClock::new());
                let anchor2 = super::super::SharedHttpBudgetAnchor::Manual {
                    clock: Arc::clone(&clk2),
                    started_at: symbiote_runtime::ClockPort::now(clk2.as_ref()),
                };
                let partial_res = super::super::prepare_curl_dispatch_with_anchor(
                    &ProgramName::CURL,
                    &one_sec_req,
                    Some(cap30),
                    None,
                    &anchor2,
                    || {
                        let _ = clk2.advance_millis(300);
                    },
                );
                assert!(partial_res.is_ok());
                if let Ok((spec, timeout, process_budget_ms)) = partial_res {
                    assert!(spec.args.contains(&"0.700".to_owned()));
                    assert_eq!(timeout, symbiote_adapter_cli::CliTimeoutSecs::const_new::<6>());
                    assert_eq!(process_budget_ms, 5_700);
                }

                // 3) Explicit budget exhausted during setup -> rejected BEFORE delegating to runner!
                let clk3 = Arc::new(symbiote_runtime::ManualClock::new());
                let anchor3 = super::super::SharedHttpBudgetAnchor::Manual {
                    clock: Arc::clone(&clk3),
                    started_at: symbiote_runtime::ClockPort::now(clk3.as_ref()),
                };
                let explicit_exhausted = super::super::prepare_curl_dispatch_with_anchor(
                    &ProgramName::CURL,
                    &req,
                    Some(cap),
                    Some(750),
                    &anchor3,
                    || {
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
                    _ => symbiote_adapter_cli::ProcessStopStatus::confirmed_with_output(
                        symbiote_adapter_cli::ProcessOutput::new(
                            symbiote_adapter_cli::ProcessExit::Signaled,
                            String::new(),
                            String::new(),
                        ),
                    ),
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
            ) -> Result<
                Option<symbiote_adapter_cli::ProcessOutput>,
                symbiote_adapter_cli::ProcessFailure,
            > {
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
                    assert_eq!(
                        handle.poll_stop_status(),
                        super::super::HttpStopStatus::StillRunning
                    );
                    state.store(1, Ordering::Release);
                    assert_eq!(
                        handle.poll_stop_status(),
                        super::super::HttpStopStatus::Inconclusive
                    );
                    state.store(2, Ordering::Release);
                    assert_eq!(
                        handle.poll_stop_status(),
                        super::super::HttpStopStatus::ConfirmedStopped
                    );
                }

                // Through ThreadedHttpTransportSpawner, unconfirmed stop handle is preserved.
                let state2 = Arc::new(AtomicU8::new(0));
                let mut threaded = ThreadedHttpTransportSpawner::new(CurlHttpTransport::new(
                    UnconfirmedCurlRunner { state: Arc::clone(&state2) },
                ));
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
                    assert_eq!(
                        h.poll_stop_status(),
                        super::super::HttpStopStatus::ConfirmedStopped
                    );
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

            let checked =
                sample_request(Vec::new(), r#"{"req":"cancel-before-poll"}"#).map(|req| {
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
                                && h.poll_stop_status()
                                    == super::super::HttpStopStatus::StillRunning
                                && h.exited_rx.is_none()
                            {
                                break;
                            }
                            assert!(Instant::now() < deadline);
                            thread::sleep(Duration::from_millis(1));
                        }
                        assert_eq!(
                            h.poll_stop_status(),
                            super::super::HttpStopStatus::StillRunning
                        );
                        state.store(2, Ordering::Release);
                        assert_eq!(
                            h.poll_stop_status(),
                            super::super::HttpStopStatus::ConfirmedStopped
                        );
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
            fn post_json(
                &mut self,
                _request: &HttpRequest,
            ) -> Result<HttpResponse, TransportError> {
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
                        assert_eq!(
                            b.poll_stop_status(),
                            super::super::HttpStopStatus::StillRunning
                        );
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

            let checked =
                sample_request(Vec::new(), r#"{"req":"unconfirmed-no-handle"}"#).map(|req| {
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
                        assert!(matches!(
                            h.try_poll(),
                            Err(TransportError::UnconfirmedTermination(_))
                        ));
                        assert!(matches!(
                            h.cancel(),
                            Err(TransportError::UnconfirmedTermination(_))
                        ));
                        assert_eq!(
                            h.poll_stop_status(),
                            super::super::HttpStopStatus::Inconclusive
                        );
                    }

                    // Case 2: Cancel arrives before outcome delivery; error is NOT suppressed.
                    let (entered_tx, entered_rx) = mpsc::sync_channel::<()>(1);
                    let (release_tx, release_rx) = mpsc::sync_channel::<()>(1);
                    let shared =
                        super::super::SharedHttpTransport::new(GatedNoHandleHttpUnconfirmed {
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
                        assert_eq!(
                            h2.poll_stop_status(),
                            super::super::HttpStopStatus::Inconclusive
                        );
                        assert!(matches!(
                            h2.cancel(),
                            Err(TransportError::UnconfirmedTermination(_))
                        ));
                    }
                });
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn post_json_cancellable_skips_execution_across_mutex_and_curl_wrappers() {
            let checked = sample_request(Vec::new(), r#"{"req":"check"}"#).map(|req| {
                let mut plain = FakeHttpTransport::new();
                plain.push_json_ok(r#"{"never":true}"#);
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
                    curl.post_json_cancellable(&req, &live_flag),
                    Ok(Some(HttpResponse {
                        status_code: HttpStatusCode::OK,
                        body: "{\"id\":\"ok\"}".to_owned(),
                    }))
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
                    Ok(ProcessOutput::new(
                        ProcessExit::SUCCESS,
                        "{\"ok\":true}\n200",
                        String::new(),
                    ))
                }
            }

            let checked = sample_request(vec![], "{}").map(|request| {
                // Non-Clone synchronous ProcessRunner remains supported in CurlHttpTransport.
                let mut non_clone = CurlHttpTransport::new(NonCloneRunner { calls: 0 });
                assert_eq!(
                    non_clone.post_json(&request),
                    Ok(HttpResponse {
                        status_code: HttpStatusCode::OK,
                        body: "{\"ok\":true}".to_owned(),
                    })
                );
                assert_eq!(non_clone.runner().calls, 1);

                // Cloneable scripted FakeProcessRunner advances its queue and records specs.
                let mut runner = FakeProcessRunner::new();
                runner.push_stdout("{}\n200");
                runner.push_stdout("{}\n408");
                let mut wrapped = CurlHttpTransport::new(runner.clone());
                let mut spawner = ThreadedHttpTransportSpawner::new(CurlHttpTransport::new(runner));

                let ok = HttpResponse { status_code: HttpStatusCode::OK, body: "{}".to_owned() };
                let timeout = HttpResponse {
                    status_code: HttpStatusCode::REQUEST_TIMEOUT,
                    body: "{}".to_owned(),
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

            let confirmed_stopped = {
                use symbiote_adapter_cli::{
                    CommandArgs, CommandStdin, FakeProcessRunner, ProgramName,
                    ThreadedProcessSpawner,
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
                            break status;
                        }
                    }
                    assert!(std::time::Instant::now() < deadline);
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
            };

            let checked = sample_request(Vec::new(), r#"{"ok":true}"#).map(|request| {
                let proc_handle = ScriptedStopProcess(VecDeque::from([
                    ProcessStopStatus::StillRunning,
                    ProcessStopStatus::Inconclusive,
                    // Nonzero curl exit (e.g. exit 7) is a confirmed stopped process.
                    ProcessStopStatus::confirmed_with_output(ProcessOutput::new(
                        ProcessExit::Exited(ExitCode::const_new::<7>()),
                        String::new(),
                        "connect failed",
                    )),
                    // Already-reaped process (e.g. TimedOut) is confirmed stopped.
                    confirmed_stopped,
                    // Valid 200 response preserves response interpretation.
                    ProcessStopStatus::confirmed_with_output(ProcessOutput::new(
                        ProcessExit::SUCCESS,
                        "{}\n200",
                        String::new(),
                    )),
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
                        HttpStopStatus::ConfirmedWithResponse(HttpResponse {
                            status_code: HttpStatusCode::OK,
                            body: "{}".to_owned(),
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
                    let expected =
                        HttpResponse { status_code: HttpStatusCode::OK, body: "ok".to_owned() };
                    let mut boxed = BoxedSpawnedHttpRequest::new(Box::new(StubHttpHandle {
                        poll_result: Ok(Some(expected.clone())),
                        cancel_result: Ok(()),
                        stop_status: HttpStopStatus::ConfirmedStopped,
                    }));
                    assert_eq!(boxed.try_poll(), Ok(Some(expected)));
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
                let unconfirmed = TransportFailure::from_error(
                    TransportError::UnconfirmedTermination("still alive".to_owned()),
                );
                assert!(matches!(
                    unconfirmed,
                    TransportFailure::Unconfirmed {
                        error: TransportError::UnconfirmedTermination(ref detail),
                        stop_handle: None,
                    } if detail == "still alive"
                ));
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
                fake.push_json_ok(r#"{"ok":true}"#);
                let shared = SharedHttpTransport::new(fake);
                assert_eq!(shared.inspect(FakeHttpTransport::remaining), Ok(1));
            }
        }

        mod clone {
            use super::*;

            #[expect(
                clippy::module_inception,
                reason = "RTI mirrors trait and method path Clone::clone"
            )]
            mod clone {
                use super::*;

                #[test]
                fn clones_share_inner_state_and_immutable_ceiling() {
                    let ceiling = TimeoutSecs::const_new::<3>();
                    let mut fake = FakeHttpTransport::new();
                    fake.push_json_ok(r#"{"shared":true}"#);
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
                        fake.push_json_ok(r#"{"res":1}"#);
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
                        fake.push_json_ok(r#"{"res":2}"#);
                        let mut shared = SharedHttpTransport::new(fake);
                        assert!(matches!(
                            shared.post_json_with_budget(&req, 0),
                            Err(TransportError::TimedOut(_))
                        ));
                        assert_eq!(
                            shared
                                .post_json_with_budget(&req, 500)
                                .as_ref()
                                .map(|r| r.body.as_str()),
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
                        fake.push_json_ok(r#"{"res":3}"#);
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
                        fake.push_json_ok(r#"{"res":4}"#);
                        let mut shared = SharedHttpTransport::new(fake);
                        assert!(matches!(
                            shared.post_json_cancellable_with_budget(
                                &req,
                                0,
                                &AtomicBool::new(false),
                            ),
                            Err(TransportError::TimedOut(_))
                        ));
                        assert_eq!(
                            shared
                                .post_json_cancellable_with_budget(
                                    &req,
                                    500,
                                    &AtomicBool::new(false),
                                )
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
                        fake.push_json_ok(r#"{"res":5}"#);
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
                    });
                    assert_eq!(checked, Some(()));
                }
            }
        }
    }
}

#[cfg(test)]
mod proptests {
    use core::str::FromStr;

    use proptest::prelude::*;
    use symbiote_adapter_cli::FakeProcessRunner;

    use super::{
        CurlHttpTransport, FakeHttpTransport, HttpBody, HttpHeader, HttpHeaders, HttpRequest,
        HttpResponse, HttpStatusCode, HttpTransport, TransportError,
    };
    use crate::config::{BearerToken, EndpointUrl, TimeoutSecs};

    mod http_status_code {
        use super::*;

        proptest! {
            #[test]
            fn try_new_and_classification_match_http_ranges(raw in any::<u16>()) {
                let parsed = HttpStatusCode::try_new(raw);
                prop_assert_eq!(parsed.is_ok(), (100..=599).contains(&raw));
                if let Ok(code) = parsed {
                    prop_assert_eq!(code.as_u16(), raw);
                    prop_assert_eq!(code.is_success(), (200..=299).contains(&raw));
                    prop_assert_eq!(code.is_timeout(), raw == 408);
                }
            }
        }
    }

    mod fake_http_transport {
        use super::*;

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
                        .filter_map(|raw| HttpStatusCode::try_new(raw).ok())
                        .collect();
                    for &status_code in &statuses {
                        transport.push_response(HttpResponse {
                            status_code,
                            body: format!("status-{}", status_code.as_u16()),
                        });
                    }
                    prop_assert_eq!(transport.remaining(), statuses.len());

                    for &status_code in &statuses {
                        let req = HttpRequest {
                            url: url.clone(),
                            headers: HttpHeaders::empty(),
                            body: body.clone(),
                            timeout_secs: TimeoutSecs::const_new::<10>(),
                        };
                        prop_assert_eq!(
                            transport.post_json(&req),
                            Ok(HttpResponse {
                                status_code,
                                body: format!("status-{}", status_code.as_u16()),
                            })
                        );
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
                if let (Ok(url), Ok(token), Ok(req_body), Ok(status_code)) = (
                    EndpointUrl::from_str("https://api.example.com/v1/responses"),
                    BearerToken::try_new(secret.clone()),
                    HttpBody::from_str("{\"ok\":true}"),
                    HttpStatusCode::try_new(raw_status),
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
                    prop_assert_eq!(resp, Ok(HttpResponse { status_code, body }));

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
                Ok(Some(HttpResponse { status_code: HttpStatusCode::OK, body: self.body.clone() }))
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
                    let ceiling = raw.and_then(|v| TimeoutSecs::try_new(v).ok());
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
                        fake.push_json_ok(format!(r#"{{"i":{idx}}}"#));
                    }
                    let shared = SharedHttpTransport::new(fake);
                    prop_assert_eq!(shared.inspect(FakeHttpTransport::remaining), Ok(count));
                }
            }
        }

        mod clone {
            use super::*;

            #[expect(
                clippy::module_inception,
                reason = "RTI mirrors trait and method path Clone::clone"
            )]
            mod clone {
                use super::*;

                proptest! {
                    #[test]
                    fn preserves_immutable_ceiling_across_clones(raw in prop::option::of(1u16..=600)) {
                        let ceiling = raw.and_then(|v| TimeoutSecs::try_new(v).ok());
                        let shared = SharedHttpTransport::new(PropCappedTransport {
                            ceiling,
                            inner: FakeHttpTransport::new(),
                        });
                        let cloned = shared.clone();
                        prop_assert_eq!(cloned.max_timeout_secs(), ceiling);
                    }
                }
            }
        }

        mod http_transport {
            use super::*;

            mod max_timeout_secs {
                use super::*;

                proptest! {
                    #[test]
                    fn returns_captured_ceiling_for_any_timeout(raw in prop::option::of(1u16..=600)) {
                        let ceiling = raw.and_then(|v| TimeoutSecs::try_new(v).ok());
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
                        if let Some(req) = prop_http_request() {
                            let body = format!(r#"{{"v":"{payload}"}}"#);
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
                use super::*;

                proptest! {
                    #[test]
                    fn rejects_zero_budget_and_forwards_positive_budget(
                        payload in "[a-z0-9]{0,16}",
                        budget_ms in 0u64..=5_000,
                    ) {
                        if let Some(req) = prop_http_request() {
                            let body = format!(r#"{{"v":"{payload}"}}"#);
                            let mut fake = FakeHttpTransport::new();
                            fake.push_json_ok(body.clone());
                            let mut shared = SharedHttpTransport::new(fake);
                            let resp = shared.post_json_with_budget(&req, budget_ms);
                            if budget_ms == 0 {
                                let is_timeout = matches!(resp, Err(TransportError::TimedOut(_)));
                                prop_assert!(is_timeout);
                            } else {
                                prop_assert_eq!(resp.as_ref().map(|r| r.body.as_str()), Ok(body.as_str()));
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
                        if let Some(req) = prop_http_request() {
                            let body = format!(r#"{{"v":"{payload}"}}"#);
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
                use super::*;

                proptest! {
                    #[test]
                    fn enforces_zero_budget_and_cancellation(
                        payload in "[a-z0-9]{0,16}",
                        budget_ms in 0u64..=5_000,
                        is_cancelled in any::<bool>(),
                    ) {
                        if let Some(req) = prop_http_request() {
                            let body = format!(r#"{{"v":"{payload}"}}"#);
                            let mut fake = FakeHttpTransport::new();
                            fake.push_json_ok(body.clone());
                            let mut shared = SharedHttpTransport::new(fake);
                            let resp = shared.post_json_cancellable_with_budget(
                                &req,
                                budget_ms,
                                &AtomicBool::new(is_cancelled),
                            );
                            if is_cancelled {
                                prop_assert_eq!(resp, Ok(None));
                            } else if budget_ms == 0 {
                                let is_timeout = matches!(resp, Err(TransportError::TimedOut(_)));
                                prop_assert!(is_timeout);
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

            mod post_json_with_stop_handle {
                use super::*;

                proptest! {
                    #[test]
                    fn enforces_zero_budget_and_cancellation(
                        payload in "[a-z0-9]{0,16}",
                        budget_ms in prop::option::of(0u64..=5_000),
                        is_cancelled in any::<bool>(),
                    ) {
                        if let Some(req) = prop_http_request() {
                            let body = format!(r#"{{"v":"{payload}"}}"#);
                            let mut fake = FakeHttpTransport::new();
                            fake.push_json_ok(body.clone());
                            let mut shared = SharedHttpTransport::new(fake);
                            let flag = AtomicBool::new(is_cancelled);
                            let resp = shared.post_json_with_stop_handle(
                                &req,
                                budget_ms,
                                Some(&flag),
                            );
                            if is_cancelled {
                                let is_none = matches!(resp, Ok(None));
                                prop_assert!(is_none);
                            } else if budget_ms == Some(0) {
                                let is_timeout = matches!(
                                    resp,
                                    Err(crate::transport::TransportFailure::Terminal(
                                        TransportError::TimedOut(_)
                                    ))
                                );
                                prop_assert!(is_timeout);
                            } else {
                                prop_assert_eq!(
                                    resp.as_ref().ok().and_then(|o| o.as_ref()).map(|v| v.body.as_str()),
                                    Some(body.as_str())
                                );
                            }
                        }
                    }
                }
            }
        }
    }
}
