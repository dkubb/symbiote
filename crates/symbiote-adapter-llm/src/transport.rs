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
use std::io;
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
use std::sync::mpsc;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};
use std::thread;

use symbiote_adapter_cli::{
    ChildEnvPolicy, CliTimeoutSecs, CommandArgs, CommandSpec, CommandStdin, ExitCode,
    MAX_CLI_TIMEOUT_SECS, MAX_COMMAND_STDIN_BYTES, ProcessError, ProcessExit, ProcessFailure,
    ProcessOutput, ProcessRunner, ProcessSpawner, ProcessStopStatus, ProgramName, SpawnedProcess,
};
use symbiote_runtime::{ClockPort, MonotonicInstant, SystemClock};

#[cfg(verus_keep_ghost)]
use vstd::prelude::{Seq, View, int, reveal_strlit};

use crate::config::{
    BearerToken, EndpointUrl, GeminiApiKey, MAX_TIMEOUT_SECS, TimeoutSecs, timeout_secs_from_u16,
};

/// Canonical `curl` exit code for operation timeout (`CURLE_OPERATION_TIMEDOUT`).
const CURL_EXIT_TIMED_OUT: ExitCode = ExitCode::const_new::<28>();

verin::verus! {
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

    /// Worst-case byte length of a `curl -K -` stdin config built from any valid [`HttpRequest`]:
    /// - `url = "<escaped>"\n`: `9 + 2 * 2_048 = 4_105` bytes
    /// - optional default `Content-Type` header: `44` bytes
    /// - up to `MAX_HTTP_HEADERS` (64) headers (`header = "<128>: Bearer <2 * 4_096>"\n`): `64 * 8_341` bytes
    /// - `data-raw = "<2 * MAX_HTTP_BODY_BYTES>"\n`: `14 + 2 * 1_048_576 = 2_097_166` bytes
    const MAX_CURL_STDIN_CONFIG_BYTES: usize =
        4_105 + 44 + (MAX_HTTP_HEADERS * 8_341) + 14 + (2 * MAX_HTTP_BODY_BYTES);

    /// Maximum UTF-8 byte length permitted in [`HttpResponseBody`] (`4 MiB`).
    ///
    /// Matches [`symbiote_adapter_cli::MAX_PROCESS_OUTPUT_BYTES`] so any
    /// bounded `curl` standard output payload fits cleanly.
    pub const MAX_HTTP_RESPONSE_BODY_BYTES: usize = 4_194_304;

    /// Formal proof that every worst-case JSON-serialized `ResponsesRequestDto`
    /// fits within [`MAX_HTTP_BODY_BYTES`].
    proof fn lemma_responses_request_fits_in_http_body()
        ensures
            MAX_RESPONSES_REQUEST_JSON_BYTES <= MAX_HTTP_BODY_BYTES,
    {
    }

    /// Formal proof that every escaped `curl -K -` stdin config fits within
    /// [`symbiote_adapter_cli::MAX_COMMAND_STDIN_BYTES`].
    proof fn lemma_curl_stdin_fits_in_command_stdin()
        ensures
            MAX_CURL_STDIN_CONFIG_BYTES <= symbiote_adapter_cli::MAX_COMMAND_STDIN_BYTES,
    {
    }

    /// Formal proof that JSON request header construction (`Content-Type` plus
    /// optional `Authorization`) fits within [`MAX_HTTP_HEADERS`].
    proof fn lemma_json_request_headers_fit_in_max()
        ensures
            2 <= MAX_HTTP_HEADERS,
    {
    }
}

const _: () = assert!(
    symbiote_adapter_cli::MAX_PROCESS_OUTPUT_BYTES <= MAX_HTTP_RESPONSE_BODY_BYTES,
    "MAX_HTTP_RESPONSE_BODY_BYTES must fit every bounded curl stdout response"
);

const _: () = assert!(
    MAX_RESPONSES_REQUEST_JSON_BYTES <= MAX_HTTP_BODY_BYTES,
    "MAX_HTTP_BODY_BYTES must fit every JSON-serialized ResponsesRequestDto"
);

const _: () = assert!(
    MAX_CURL_STDIN_CONFIG_BYTES <= symbiote_adapter_cli::MAX_COMMAND_STDIN_BYTES,
    "MAX_COMMAND_STDIN_BYTES must fit every escaped curl -K - HTTP request"
);

/// Validated numeric HTTP status code (`100..=599`).
///
/// Backed by [`NonZeroU16`] so `0` is unrepresentable in layout and
/// `Option<HttpStatusCode>` carries zero size overhead.
#[verin::domain(100..=599)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct HttpStatusCode(NonZeroU16);

const _: () =
    assert!(core::mem::size_of::<Option<HttpStatusCode>>() == core::mem::size_of::<u16>());

impl HttpStatusCode {
    /// HTTP `200 OK`.
    pub const OK: Self = Self::const_new::<200>();

    /// HTTP `408 Request Timeout`.
    pub const REQUEST_TIMEOUT: Self = Self::const_new::<408>();
}

verin::verus! {
    impl HttpStatusCode {
        /// Return the underlying `u16` status code in `100..=599`.
        #[inline]
        #[must_use]
        pub const fn as_u16(self) -> (out: u16)
            ensures
                out == self@,
                100 <= out && out <= 599,
        {
            self.as_inner().get()
        }

        /// Return `true` if this status code lies in the `2xx` success range (`200..=299`).
        #[inline]
        #[must_use]
        pub const fn is_success(self) -> (out: bool)
            ensures
                out <==> (200 <= self@ && self@ <= 299),
        {
            let code = self.as_u16();
            code >= 200 && code <= 299
        }

        /// Return `true` if this status code is `408 Request Timeout`.
        #[inline]
        #[must_use]
        pub const fn is_timeout(self) -> (out: bool)
            ensures
                out <==> self@ == 408,
                out ==> !(200 <= self@ && self@ <= 299),
        {
            self.as_u16() == 408
        }
    }
}

#[verin::domain(
    normalize(trim_ascii),
    bytes(1..=128),
    each_char(ascii_alphanumeric | '-' | '_')
)]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct CustomHeaderName(String);

/// Typed error returned when constructing an [`HttpHeaderName`] fails validation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpHeaderNameError(String);

impl fmt::Display for HttpHeaderNameError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl core::error::Error for HttpHeaderNameError {}

verin::verus! {
    proof fn lemma_ascii_encode_utf8_len(chars: Seq<char>)
        requires
            forall|i: int| 0 <= i < chars.len() ==> ((#[trigger] chars[i]) as u32) < 0x80,
        ensures
            vstd::utf8::encode_utf8(chars).len() == chars.len(),
        decreases chars.len(),
    {
        if chars.len() > 0 {
            vstd::utf8::encode_utf8_first_scalar(chars);
            lemma_ascii_encode_utf8_len(chars.skip(1));
        }
    }

    #[derive(Debug)]
    enum HeaderNameRepr {
        ContentType,
        Authorization,
        XGoogApiKey,
        Custom(CustomHeaderName),
    }

    /// Validated HTTP header field name (`1..=128` ASCII token bytes from `[A-Za-z0-9_-]`).
    ///
    /// Rejects whitespace, colons, CR/LF, and control characters at construction time.
    pub struct HttpHeaderName(HeaderNameRepr);

    #[cfg(verus_keep_ghost)]
    impl View for HttpHeaderName {
        type V = Seq<u8>;

        closed spec fn view(&self) -> Seq<u8> {
            match &self.0 {
                HeaderNameRepr::ContentType => vstd::utf8::encode_utf8("Content-Type"@),
                HeaderNameRepr::Authorization => vstd::utf8::encode_utf8("Authorization"@),
                HeaderNameRepr::XGoogApiKey => vstd::utf8::encode_utf8("x-goog-api-key"@),
                HeaderNameRepr::Custom(name) => name@,
            }
        }
    }

    impl HttpHeaderName {
        /// Borrow the validated header field name as `&str`.
        #[inline]
        #[must_use]
        pub fn as_str(&self) -> (out: &str)
            ensures
                vstd::utf8::encode_utf8(out@) == self@,
                1 <= vstd::utf8::encode_utf8(out@).len()
                    && vstd::utf8::encode_utf8(out@).len() <= 128,
        {
            match &self.0 {
                HeaderNameRepr::ContentType => {
                    proof {
                        reveal_strlit("Content-Type");
                        lemma_ascii_encode_utf8_len("Content-Type"@);
                    }
                    "Content-Type"
                }
                HeaderNameRepr::Authorization => {
                    proof {
                        reveal_strlit("Authorization");
                        lemma_ascii_encode_utf8_len("Authorization"@);
                    }
                    "Authorization"
                }
                HeaderNameRepr::XGoogApiKey => {
                    proof {
                        reveal_strlit("x-goog-api-key");
                        lemma_ascii_encode_utf8_len("x-goog-api-key"@);
                    }
                    "x-goog-api-key"
                }
                HeaderNameRepr::Custom(name) => name.as_str(),
            }
        }
    }
}

impl HttpHeaderName {
    /// Canonical `Content-Type` header name.
    pub const CONTENT_TYPE: Self = Self(HeaderNameRepr::ContentType);

    /// Canonical `Authorization` header name.
    pub const AUTHORIZATION: Self = Self(HeaderNameRepr::Authorization);

    /// Canonical `x-goog-api-key` header name for Gemini HTTP API authentication.
    pub const X_GOOG_API_KEY: Self = Self(HeaderNameRepr::XGoogApiKey);
}

impl Clone for HeaderNameRepr {
    #[inline]
    fn clone(&self) -> Self {
        match self {
            Self::ContentType => Self::ContentType,
            Self::Authorization => Self::Authorization,
            Self::XGoogApiKey => Self::XGoogApiKey,
            Self::Custom(name) => Self::Custom(name.clone()),
        }
    }
}

impl Clone for HttpHeaderName {
    #[inline]
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl HttpHeaderName {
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

/// Typed error returned when constructing an [`HttpHeaderPlainValue`] fails validation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpHeaderValueError(String);

impl fmt::Display for HttpHeaderValueError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl core::error::Error for HttpHeaderValueError {}

verin::verus! {
    #[derive(Debug)]
    enum HeaderPlainValueRepr {
        ApplicationJson,
        Custom(CustomHeaderPlainValue),
    }

    /// Validated single-line printable non-secret HTTP header value (`1..=4096` bytes).
    ///
    /// Rejects empty, oversized, and CR/LF or control-character values at construction time.
    pub struct HttpHeaderPlainValue(HeaderPlainValueRepr);

    #[cfg(verus_keep_ghost)]
    impl View for HttpHeaderPlainValue {
        type V = Seq<u8>;

        closed spec fn view(&self) -> Seq<u8> {
            match &self.0 {
                HeaderPlainValueRepr::ApplicationJson => {
                    vstd::utf8::encode_utf8("application/json"@)
                }
                HeaderPlainValueRepr::Custom(value) => value@,
            }
        }
    }

    impl HttpHeaderPlainValue {
        /// Borrow the validated header value as `&str`.
        #[inline]
        #[must_use]
        pub fn as_str(&self) -> (out: &str)
            ensures
                vstd::utf8::encode_utf8(out@) == self@,
                1 <= vstd::utf8::encode_utf8(out@).len()
                    && vstd::utf8::encode_utf8(out@).len() <= 4096,
        {
            match &self.0 {
                HeaderPlainValueRepr::ApplicationJson => {
                    proof {
                        reveal_strlit("application/json");
                        lemma_ascii_encode_utf8_len("application/json"@);
                    }
                    "application/json"
                }
                HeaderPlainValueRepr::Custom(value) => value.as_str(),
            }
        }
    }
}

impl HttpHeaderPlainValue {
    /// Canonical `application/json` media type header value.
    pub const APPLICATION_JSON: Self = Self(HeaderPlainValueRepr::ApplicationJson);
}

impl Clone for HeaderPlainValueRepr {
    #[inline]
    fn clone(&self) -> Self {
        match self {
            Self::ApplicationJson => Self::ApplicationJson,
            Self::Custom(value) => Self::Custom(value.clone()),
        }
    }
}

impl Clone for HttpHeaderPlainValue {
    #[inline]
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl HttpHeaderPlainValue {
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

verin::verus! {
    /// Validated HTTP header value separating plain headers from redacted credentials.
    #[derive(PartialEq, Eq, Hash)]
    pub enum HttpHeaderValue {
        /// Single-line printable non-secret header value.
        Plain(HttpHeaderPlainValue),
        /// Sealed bearer credential encoded on the wire as `Bearer <token>` and always redacted in `Debug`.
        Bearer(BearerToken),
        /// Sealed Gemini API key encoded on the wire as `<key>` and always redacted in `Debug`.
        ApiKey(GeminiApiKey),
    }

    /// Validated single HTTP request header whose name and value cannot contain CR/LF.
    ///
    /// The [`fmt::Debug`] implementation redacts sensitive authentication and cookie
    /// headers (case-insensitive) even when constructed with [`HttpHeaderValue::Plain`].
    #[derive(PartialEq, Eq, Hash)]
    pub struct HttpHeader {
        /// Validated HTTP header field name.
        pub name: HttpHeaderName,
        /// Validated HTTP header value (plain, redacted bearer credential, or redacted API key).
        pub value: HttpHeaderValue,
    }

    impl HttpHeader {
        /// Construct a `Content-Type: application/json` header.
        #[inline]
        #[must_use]
        pub const fn content_type_json() -> (out: Self)
            ensures
                out.name@ == vstd::utf8::encode_utf8("Content-Type"@),
                out.value matches HttpHeaderValue::Plain(v)
                    && v@ == vstd::utf8::encode_utf8("application/json"@),
        {
            Self {
                name: HttpHeaderName(HeaderNameRepr::ContentType),
                value: HttpHeaderValue::Plain(HttpHeaderPlainValue(
                    HeaderPlainValueRepr::ApplicationJson,
                )),
            }
        }

        /// Construct an `Authorization: Bearer <token>` header carrying a sealed [`BearerToken`].
        #[inline]
        #[must_use]
        pub const fn authorization_bearer(token: BearerToken) -> (out: Self)
            ensures
                out.name@ == vstd::utf8::encode_utf8("Authorization"@),
                out.value == HttpHeaderValue::Bearer(token),
        {
            Self {
                name: HttpHeaderName(HeaderNameRepr::Authorization),
                value: HttpHeaderValue::Bearer(token),
            }
        }

        /// Construct an `x-goog-api-key: <api_key>` header carrying a sealed [`GeminiApiKey`].
        #[inline]
        #[must_use]
        pub const fn gemini_api_key(api_key: GeminiApiKey) -> (out: Self)
            ensures
                out.name@ == vstd::utf8::encode_utf8("x-goog-api-key"@),
                out.value == HttpHeaderValue::ApiKey(api_key),
        {
            Self {
                name: HttpHeaderName(HeaderNameRepr::XGoogApiKey),
                value: HttpHeaderValue::ApiKey(api_key),
            }
        }

        /// Construct a validated plain HTTP header.
        #[inline]
        #[must_use]
        pub const fn plain(name: HttpHeaderName, value: HttpHeaderPlainValue) -> (out: Self)
            ensures
                out.name == name,
                out.value == HttpHeaderValue::Plain(value),
        {
            Self { name, value: HttpHeaderValue::Plain(value) }
        }
    }

    /// Typed error returned when constructing [`HttpHeaders`] exceeds [`MAX_HTTP_HEADERS`].
    #[derive(Debug, PartialEq, Eq)]
    pub struct HttpHeadersError {
        actual: usize,
        max: usize,
    }

    impl HttpHeadersError {
        /// Ghost view of the rejected header count.
        pub closed spec fn spec_actual(&self) -> usize {
            self.actual
        }

        /// Ghost view of the maximum permitted header count.
        pub closed spec fn spec_max(&self) -> usize {
            self.max
        }
    }

    /// Bounded ordered list of validated [`HttpHeader`] entries (`0..=64`).
    #[derive(Debug, PartialEq, Eq, Hash)]
    pub struct HttpHeaders {
        items: Vec<HttpHeader>,
    }

    #[cfg(verus_keep_ghost)]
    impl View for HttpHeaders {
        type V = Seq<HttpHeader>;

        closed spec fn view(&self) -> Seq<HttpHeader> {
            self.items@
        }
    }

    impl HttpHeaders {
        #[verifier::type_invariant]
        closed spec fn inv(self) -> bool {
            self.items@.len() <= MAX_HTTP_HEADERS
        }

        /// Construct an empty [`HttpHeaders`] list.
        #[inline]
        #[must_use]
        pub fn empty() -> (out: Self)
            ensures
                out@.len() == 0,
        {
            Self { items: Vec::new() }
        }

        /// Validate `headers.len() <= MAX_HTTP_HEADERS` and construct [`HttpHeaders`].
        ///
        /// # Errors
        ///
        /// Returns [`HttpHeadersError`] if `headers.len() > MAX_HTTP_HEADERS`.
        pub fn try_new(headers: Vec<HttpHeader>) -> (out: Result<Self, HttpHeadersError>)
            ensures
                match out {
                    Ok(valid) => headers@.len() <= MAX_HTTP_HEADERS && valid@ == headers@,
                    Err(err) => {
                        headers@.len() > MAX_HTTP_HEADERS
                            && err.spec_actual() == headers@.len()
                            && err.spec_max() == MAX_HTTP_HEADERS
                    }
                },
        {
            if headers.len() > MAX_HTTP_HEADERS {
                return Err(HttpHeadersError { actual: headers.len(), max: MAX_HTTP_HEADERS });
            }
            Ok(Self { items: headers })
        }

        /// Construct [`HttpHeaders`] for a JSON request with an optional sealed [`BearerToken`].
        ///
        /// Statically verified to fit within [`MAX_HTTP_HEADERS`] with zero silent fallbacks.
        #[must_use]
        pub fn for_json_request(bearer: Option<BearerToken>) -> (out: Self)
            ensures
                out@.len() == if bearer is Some { 2usize } else { 1usize },
                out@.len() <= MAX_HTTP_HEADERS,
                out@[0].name@ == vstd::utf8::encode_utf8("Content-Type"@),
        {
            proof {
                lemma_json_request_headers_fit_in_max();
            }
            let mut items = Vec::with_capacity(if bearer.is_some() { 2 } else { 1 });
            items.push(HttpHeader::content_type_json());
            if let Some(token) = bearer {
                items.push(HttpHeader::authorization_bearer(token));
            }
            Self { items }
        }

        /// Construct [`HttpHeaders`] for a Gemini JSON request with an optional sealed [`GeminiApiKey`].
        ///
        /// Statically verified to fit within [`MAX_HTTP_HEADERS`] with zero silent fallbacks.
        #[must_use]
        pub fn for_gemini_json_request(api_key: Option<GeminiApiKey>) -> (out: Self)
            ensures
                out@.len() == if api_key is Some { 2usize } else { 1usize },
                out@.len() <= MAX_HTTP_HEADERS,
                out@[0].name@ == vstd::utf8::encode_utf8("Content-Type"@),
        {
            proof {
                lemma_json_request_headers_fit_in_max();
            }
            let mut items = Vec::with_capacity(if api_key.is_some() { 2 } else { 1 });
            items.push(HttpHeader::content_type_json());
            if let Some(key) = api_key {
                items.push(HttpHeader::gemini_api_key(key));
            }
            Self { items }
        }

        /// Borrow the underlying [`HttpHeader`] slice.
        #[inline]
        #[must_use]
        pub fn as_slice(&self) -> (out: &[HttpHeader])
            ensures
                out@ == self@,
                out@.len() <= MAX_HTTP_HEADERS,
        {
            proof {
                vstd::prelude::use_type_invariant(self);
            }
            self.items.as_slice()
        }
    }
}

impl Clone for HttpHeaderValue {
    #[inline]
    fn clone(&self) -> Self {
        match self {
            Self::Plain(value) => Self::Plain(value.clone()),
            Self::Bearer(token) => Self::Bearer(token.clone()),
            Self::ApiKey(key) => Self::ApiKey(key.clone()),
        }
    }
}

impl Clone for HttpHeader {
    #[inline]
    fn clone(&self) -> Self {
        Self { name: self.name.clone(), value: self.value.clone() }
    }
}

impl Clone for HttpHeadersError {
    #[inline]
    fn clone(&self) -> Self {
        Self { actual: self.actual, max: self.max }
    }
}

impl Clone for HttpHeaders {
    #[inline]
    fn clone(&self) -> Self {
        Self { items: self.items.clone() }
    }
}

impl Default for HttpHeaders {
    #[inline]
    fn default() -> Self {
        Self::empty()
    }
}

impl fmt::Debug for HttpHeaderValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Plain(value) => f.debug_tuple("Plain").field(value).finish(),
            Self::Bearer(_) => f.write_str("Bearer(<redacted>)"),
            Self::ApiKey(_) => f.write_str("ApiKey(<redacted>)"),
        }
    }
}

fn is_sensitive_header_name(name: &str) -> bool {
    name.eq_ignore_ascii_case("authorization")
        || name.eq_ignore_ascii_case("proxy-authorization")
        || name.eq_ignore_ascii_case("x-api-key")
        || name.eq_ignore_ascii_case("x-goog-api-key")
        || name.eq_ignore_ascii_case("api-key")
        || name.eq_ignore_ascii_case("x-auth-token")
        || name.eq_ignore_ascii_case("cookie")
        || name.eq_ignore_ascii_case("set-cookie")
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

impl fmt::Display for HttpHeadersError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "HTTP header count {} exceeds maximum {}", self.actual, self.max)
    }
}

impl core::error::Error for HttpHeadersError {}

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
                        HttpHeaderValue::Bearer(_) | HttpHeaderValue::ApiKey(_) => "<redacted>",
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

/// Bounded UTF-8 HTTP response body (`0..=4_194_304` bytes).
#[verin::domain(bytes(0..=4_194_304))]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct HttpResponseBody(String);

/// Captured HTTP response status code and bounded UTF-8 body from [`HttpTransport::post_json`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpResponse {
    /// Validated numeric HTTP status code (`100..=599`).
    pub status_code: HttpStatusCode,
    /// Bounded UTF-8 response body (`0..=4_194_304` bytes).
    pub body: HttpResponseBody,
}

verin::verus! {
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

fn try_confirm_http_orphan_stopped(handle: &mut BoxedSpawnedHttpRequest) -> bool {
    handle.cancel().is_ok()
        || matches!(
            handle.poll_stop_status(),
            HttpStopStatus::ConfirmedStopped | HttpStopStatus::ConfirmedWithResponse(_)
        )
}

struct HttpOrphanReaperQueue {
    pending: VecDeque<BoxedSpawnedHttpRequest>,
    worker_running: bool,
}

struct HttpOrphanReaperPool {
    queue: Mutex<HttpOrphanReaperQueue>,
}

impl HttpOrphanReaperPool {
    fn new() -> Self {
        Self {
            queue: Mutex::new(HttpOrphanReaperQueue {
                pending: VecDeque::new(),
                worker_running: false,
            }),
        }
    }

    fn lock_queue(&self) -> MutexGuard<'_, HttpOrphanReaperQueue> {
        self.queue.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn sweep_pending_nonblocking(&self, clear_running_always: bool) -> bool {
        let batch = {
            let mut guard = self.lock_queue();
            core::mem::take(&mut guard.pending)
        };
        let mut remaining = VecDeque::new();
        for mut handle in batch {
            if !try_confirm_http_orphan_stopped(&mut handle) {
                remaining.push_back(handle);
            }
        }
        let mut guard = self.lock_queue();
        for handle in remaining {
            guard.pending.push_back(handle);
        }
        let has_pending = !guard.pending.is_empty();
        if clear_running_always || !has_pending {
            guard.worker_running = false;
        }
        has_pending
    }

    fn run_worker_loop<Clk: ClockPort>(&self, clock: &Clk) {
        while self.sweep_pending_nonblocking(false) {
            clock.sleep(core::time::Duration::from_millis(ORPHAN_HTTP_REAPER_POLL_MS));
        }
    }

    #[cfg(test)]
    fn pending_len(&self) -> usize {
        self.lock_queue().pending.len()
    }
}

static HTTP_ORPHAN_REAPER: LazyLock<Arc<HttpOrphanReaperPool>> =
    LazyLock::new(|| Arc::new(HttpOrphanReaperPool::new()));

fn adopt_orphan_http_with_spawner<Clk: ClockPort + 'static>(
    pool: &Arc<HttpOrphanReaperPool>,
    handle: BoxedSpawnedHttpRequest,
    clock: Clk,
    spawn_worker: &mut dyn FnMut(Box<dyn FnOnce() + Send + 'static>) -> io::Result<()>,
) {
    let should_spawn = {
        let mut guard = pool.lock_queue();
        guard.pending.push_back(handle);
        if guard.worker_running {
            false
        } else {
            guard.worker_running = true;
            true
        }
    };
    if !should_spawn {
        return;
    }
    let worker_pool = Arc::clone(pool);
    let task: Box<dyn FnOnce() + Send + 'static> = Box::new(move || {
        worker_pool.run_worker_loop(&clock);
    });
    if spawn_worker(task).is_err() {
        // Retain ownership of every still-unconfirmed handle in the shared
        // pool rather than dropping it when thread creation fails, and reset
        // `worker_running` so a subsequent adoption spawns the reaper.
        let _ = pool.sweep_pending_nonblocking(true);
    }
}

fn adopt_orphan_http_stop_handle(handle: BoxedSpawnedHttpRequest) {
    adopt_orphan_http_with_spawner(&HTTP_ORPHAN_REAPER, handle, SystemClock::new(), &mut |task| {
        thread::Builder::new().name("symbiote-http-orphan-reaper".to_owned()).spawn(task).map(drop)
    });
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

    /// Non-destructively probe termination confirmation after all cancellation
    /// retries have been exhausted.
    ///
    /// Defaults to [`Self::poll_stop_status`]. Subprocess-backed handles such
    /// as [`CurlSpawnedRequest`] delegate to
    /// [`symbiote_adapter_cli::SpawnedProcess::poll_stop_status_after_kill_exhaustion`]
    /// so an already-exited `curl` leader under restricted `/proc` is not
    /// permanently stranded.
    #[must_use]
    fn poll_stop_status_after_cancel_exhaustion(&mut self) -> HttpStopStatus {
        self.poll_stop_status()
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

    fn poll_stop_status_after_cancel_exhaustion(&mut self) -> HttpStopStatus {
        self.0.poll_stop_status_after_cancel_exhaustion()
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

    /// Enqueue an HTTP `200 OK` [`HttpResponse`] with validated `body`.
    pub fn push_json_ok(&mut self, body: HttpResponseBody) {
        self.push_response(HttpResponse { status_code: HttpStatusCode::OK, body });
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

fn remaining_budget_ms<Clk: ClockPort>(
    started_at: MonotonicInstant,
    clock: &Clk,
    budget_ms: u64,
) -> u64 {
    let elapsed_ms = clock.now().saturating_duration_since(started_at);
    budget_ms.saturating_sub(elapsed_ms)
}

verin::verus! {
    const fn shortest_http_budget_ms(
        request_timeout: TimeoutSecs,
        ceiling: Option<TimeoutSecs>,
        budget_ms: Option<u64>,
    ) -> (out: u64)
        ensures
            out <= request_timeout@ * 1_000,
            out <= (MAX_TIMEOUT_SECS as u64) * 1_000,
            match ceiling {
                Some(cap) => out <= cap@ * 1_000,
                None => true,
            },
            match budget_ms {
                Some(ms) => out <= ms,
                None => true,
            },
    {
        let req_secs = request_timeout.as_u16();
        let eff_secs = match ceiling {
            Some(cap) => {
                let cap_secs = cap.as_u16();
                if cap_secs < req_secs { cap_secs } else { req_secs }
            }
            None => req_secs,
        };
        let timeout_ms = (eff_secs as u64) * 1_000;
        match budget_ms {
            Some(ms) => {
                if ms < timeout_ms { ms } else { timeout_ms }
            }
            None => timeout_ms,
        }
    }
}

/// Cloneable, mutex-serialized [`HttpTransport`] wrapper that stores the
/// configured timeout ceiling outside the execution mutex as an immutable
/// invariant so deadline queries remain lock-free and cannot drift under
/// contention.
#[derive(Debug)]
pub struct SharedHttpTransport<T, C = SystemClock> {
    inner: Arc<Mutex<T>>,
    max_timeout_secs: Option<TimeoutSecs>,
    clock: C,
    #[cfg(test)]
    after_pre_lock_tx: Arc<Mutex<Option<mpsc::SyncSender<()>>>>,
}

impl<T: HttpTransport> SharedHttpTransport<T, SystemClock> {
    /// Wrap `transport` in shared mutex ownership using [`SystemClock`] while
    /// recording its configured timeout ceiling immutably outside the
    /// execution mutex.
    #[must_use]
    pub fn new(transport: T) -> Self {
        Self::with_clock(transport, SystemClock::new())
    }
}

impl<T: HttpTransport, C> SharedHttpTransport<T, C> {
    /// Wrap `transport` in shared mutex ownership with an explicit
    /// [`ClockPort`] driving pre-lock deadline budget deduction.
    #[must_use]
    pub fn with_clock(transport: T, clock: C) -> Self {
        let max_timeout_secs = transport.max_timeout_secs();
        Self {
            inner: Arc::new(Mutex::new(transport)),
            max_timeout_secs,
            clock,
            #[cfg(test)]
            after_pre_lock_tx: Arc::new(Mutex::new(None)),
        }
    }
}

impl<T, C> SharedHttpTransport<T, C> {
    /// Borrow the injected [`ClockPort`].
    #[inline]
    #[must_use]
    pub const fn clock(&self) -> &C {
        &self.clock
    }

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
    fn set_after_pre_lock_signal(&self, tx: mpsc::SyncSender<()>) {
        *self.after_pre_lock_tx.lock().unwrap_or_else(PoisonError::into_inner) = Some(tx);
    }

    #[cfg(test)]
    fn notify_after_pre_lock(&self) {
        if let Some(tx) =
            self.after_pre_lock_tx.lock().unwrap_or_else(PoisonError::into_inner).take()
        {
            let _ = tx.send(());
        }
    }
}

impl<T: HttpTransport, C: ClockPort> SharedHttpTransport<T, C> {
    fn post_locked_response(
        &self,
        request: &HttpRequest,
        budget_ms: Option<u64>,
    ) -> Result<HttpResponse, TransportError> {
        let started_at = self.clock.now();
        #[cfg(test)]
        self.notify_after_pre_lock();
        let mut guard = self.inner.lock().map_err(|_| {
            TransportError::IoFailed("shared HTTP transport lock poisoned".to_owned())
        })?;
        let limit_ms =
            shortest_http_budget_ms(request.timeout_secs, self.max_timeout_secs, budget_ms);
        let remaining_ms = remaining_budget_ms(started_at, &self.clock, limit_ms);
        if remaining_ms == 0 {
            return Err(TransportError::TimedOut("request deadline budget exhausted".to_owned()));
        }
        guard.post_json_with_budget(request, remaining_ms)
    }
}

impl<T, C: Clone> Clone for SharedHttpTransport<T, C> {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
            max_timeout_secs: self.max_timeout_secs,
            clock: self.clock.clone(),
            #[cfg(test)]
            after_pre_lock_tx: Arc::clone(&self.after_pre_lock_tx),
        }
    }
}

impl<T: HttpTransport, C: ClockPort> HttpTransport for SharedHttpTransport<T, C> {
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
        let started_at = self.clock.now();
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
        let remaining_ms = remaining_budget_ms(started_at, &self.clock, limit_ms);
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
pub struct CurlHttpTransport<R, C = SystemClock> {
    program: ProgramName,
    runner: R,
    clock: C,
}

impl<R> CurlHttpTransport<R, SystemClock> {
    /// Construct a [`CurlHttpTransport`] resolving `curl` from `PATH` and
    /// using [`SystemClock`] for setup-time budget deduction.
    #[must_use]
    pub const fn new(runner: R) -> Self {
        Self::with_program(ProgramName::CURL, runner)
    }

    /// Construct a [`CurlHttpTransport`] using a validated [`ProgramName`] and
    /// [`SystemClock`].
    #[must_use]
    pub const fn with_program(program: ProgramName, runner: R) -> Self {
        Self::with_program_and_clock(program, runner, SystemClock::new())
    }
}

impl<R, C> CurlHttpTransport<R, C> {
    /// Construct a [`CurlHttpTransport`] resolving `curl` from `PATH` with an
    /// explicit [`ClockPort`] driving setup-time budget deduction.
    #[must_use]
    pub const fn with_clock(runner: R, clock: C) -> Self {
        Self::with_program_and_clock(ProgramName::CURL, runner, clock)
    }

    /// Construct a [`CurlHttpTransport`] using a validated [`ProgramName`] and
    /// explicit [`ClockPort`].
    #[must_use]
    pub const fn with_program_and_clock(program: ProgramName, runner: R, clock: C) -> Self {
        Self { program, runner, clock }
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

    /// Borrow the injected [`ClockPort`].
    #[inline]
    #[must_use]
    pub const fn clock(&self) -> &C {
        &self.clock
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
        matches!(header.value, HttpHeaderValue::Bearer(_) | HttpHeaderValue::ApiKey(_))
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
) -> CommandSpec {
    let args = CommandArgs::from_array([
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
    ]);
    CommandSpec { program: program.clone(), args, stdin, working_dir: None }
}

fn build_curl_command_spec(
    program: &ProgramName,
    request: &HttpRequest,
) -> Result<CommandSpec, TransportError> {
    validate_transport_security(request)?;
    let stdin_raw = build_curl_stdin_config(request);
    let stdin = encode_curl_stdin_with_limit(stdin_raw, MAX_COMMAND_STDIN_BYTES)?;
    Ok(build_curl_command_spec_with_max_time(
        program,
        stdin,
        request.timeout_secs.into_inner().to_string(),
    ))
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

verin::verus! {
    const CURL_MAX_CLI_TIMEOUT_SECS: u16 = 3_600;
    const CURL_MAX_CLI_TIMEOUT_MS: u64 = 3_600_000;

    proof fn lemma_curl_timeout_ms_constants()
        ensures
            CURL_MAX_CLI_TIMEOUT_MS == (CURL_MAX_CLI_TIMEOUT_SECS as u64) * 1_000,
    {
    }
}

const _: () = assert!(
    CURL_MAX_CLI_TIMEOUT_SECS == MAX_CLI_TIMEOUT_SECS,
    "CURL_MAX_CLI_TIMEOUT_SECS must match symbiote_adapter_cli::MAX_CLI_TIMEOUT_SECS"
);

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

verin::verus! {
    fn clamp_cli_timeout_to_http(runner_cap: Option<CliTimeoutSecs>) -> (out: Option<TimeoutSecs>)
        ensures
            match (runner_cap, out) {
                (None, None) => true,
                (Some(cap), Some(clamped)) =>
                    clamped@ <= cap@
                    && clamped@ <= MAX_TIMEOUT_SECS
                    && (cap@ <= MAX_TIMEOUT_SECS ==> clamped@ == cap@)
                    && (cap@ > MAX_TIMEOUT_SECS ==> clamped@ == MAX_TIMEOUT_SECS),
                _ => false,
            },
    {
        let cap = runner_cap?;
        let cap_secs = cap.as_u16();
        let raw = if cap_secs <= MAX_TIMEOUT_SECS { cap_secs } else { MAX_TIMEOUT_SECS };
        timeout_secs_from_u16(raw)
    }

    fn cli_timeout_from_u16(raw: u16) -> (out: Option<CliTimeoutSecs>)
        ensures
            (1 <= raw && raw <= 3_600) <==> out is Some,
            out matches Some(val) ==> val@ == raw,
    {
        let nz = NonZeroU16::new(raw)?;
        CliTimeoutSecs::try_new(nz).ok()
    }
}

fn curl_request_budget_ms(
    request: &HttpRequest,
    runner_cap: Option<CliTimeoutSecs>,
    budget_ms: Option<u64>,
) -> u64 {
    shortest_http_budget_ms(request.timeout_secs, clamp_cli_timeout_to_http(runner_cap), budget_ms)
}

verin::verus! {
    #[expect(
        clippy::cast_possible_truncation,
        clippy::manual_div_ceil,
        reason = "Verus proves process_budget_ms <= cap_ms <= 3_600_000 so (process_budget_ms + 999) / 1_000 <= 3_600 fits losslessly in u16; manual expression lets Verus reason over integer division"
    )]
    fn curl_process_limit_with_fallback(
        remaining_request_ms: u64,
        runner_cap: Option<CliTimeoutSecs>,
        max_cli_timeout: CliTimeoutSecs,
    ) -> (out: (CliTimeoutSecs, u64))
        ensures
            1 <= out.0@ && out.0@ <= CURL_MAX_CLI_TIMEOUT_SECS,
            out.1 <= remaining_request_ms,
            out.1 <= (CURL_MAX_CLI_TIMEOUT_SECS as u64) * 1_000,
            match runner_cap {
                Some(cap) => out.0@ <= cap@ && out.1 <= cap@ * 1_000,
                None => true,
            },
    {
        let max_cli_ms: u64 = CURL_MAX_CLI_TIMEOUT_MS;
        let cap_ms = match runner_cap {
            Some(cap) => cap.as_millis(),
            None => max_cli_ms,
        };
        let process_budget_ms =
            if remaining_request_ms <= cap_ms { remaining_request_ms } else { cap_ms };
        let ceil_secs = ((process_budget_ms + 999) / 1_000) as u16;
        let secs = if ceil_secs < 1 { 1u16 } else { ceil_secs };
        let derived = cli_timeout_from_u16(secs).unwrap_or(max_cli_timeout);
        let process_timeout = match runner_cap {
            Some(cap) => {
                if derived.as_u16() <= cap.as_u16() {
                    derived
                } else {
                    cap
                }
            }
            None => derived,
        };
        (process_timeout, process_budget_ms)
    }

    proof fn lemma_curl_process_limit_never_exceeds_request_budget(
        remaining_request_ms: u64,
        cap_ms: u64,
    )
        requires
            cap_ms <= CURL_MAX_CLI_TIMEOUT_MS,
        ensures
            (if remaining_request_ms <= cap_ms { remaining_request_ms } else { cap_ms })
                <= remaining_request_ms,
            (if remaining_request_ms <= cap_ms { remaining_request_ms } else { cap_ms })
                <= cap_ms,
    {
    }

    proof fn lemma_curl_process_limit_ceil_secs_bounds(process_budget_ms: u64)
        requires
            process_budget_ms <= CURL_MAX_CLI_TIMEOUT_MS,
        ensures
            ((process_budget_ms + 999) / 1_000) <= CURL_MAX_CLI_TIMEOUT_SECS as u64,
            process_budget_ms <= ((process_budget_ms + 999) / 1_000) * 1_000,
    {
    }

    proof fn lemma_curl_process_limit_cap_clamps_ceil_secs(
        process_budget_ms: u64,
        cap_secs: u16,
    )
        requires
            1 <= cap_secs <= CURL_MAX_CLI_TIMEOUT_SECS,
            process_budget_ms <= (cap_secs as u64) * 1_000,
        ensures
            ((process_budget_ms + 999) / 1_000) <= cap_secs as u64,
    {
    }

    proof fn lemma_curl_process_limit_positive_remaining_never_rounds_to_zero(
        process_budget_ms: u64,
    )
        requires
            1 <= process_budget_ms <= CURL_MAX_CLI_TIMEOUT_MS,
        ensures
            1 <= ((process_budget_ms + 999) / 1_000),
    {
    }
}

fn curl_process_limit(
    remaining_request_ms: u64,
    runner_cap: Option<CliTimeoutSecs>,
) -> (CliTimeoutSecs, u64) {
    curl_process_limit_with_fallback(remaining_request_ms, runner_cap, CliTimeoutSecs::MAX)
}

fn prepare_curl_dispatch_with_clock<Clk: ClockPort>(
    program: &ProgramName,
    request: &HttpRequest,
    runner_cap: Option<CliTimeoutSecs>,
    budget_ms: Option<u64>,
    started_at: MonotonicInstant,
    clock: &Clk,
    setup_hook: &mut dyn FnMut(),
) -> Result<(CommandSpec, CliTimeoutSecs, u64), TransportError> {
    let request_budget_ms = curl_request_budget_ms(request, runner_cap, budget_ms);
    if request_budget_ms == 0 {
        return Err(TransportError::TimedOut("request deadline budget exhausted".to_owned()));
    }
    validate_transport_security(request)?;
    let stdin_raw = build_curl_stdin_config(request);
    let stdin = encode_curl_stdin_with_limit(stdin_raw, MAX_COMMAND_STDIN_BYTES)?;
    setup_hook();
    let remaining_request_ms = remaining_budget_ms(started_at, clock, request_budget_ms);
    if remaining_request_ms == 0 {
        return Err(TransportError::TimedOut("request deadline budget exhausted".to_owned()));
    }
    let spec = build_curl_command_spec_with_max_time(
        program,
        stdin,
        format_curl_max_time(remaining_request_ms),
    );
    let (timeout, process_budget_ms) = curl_process_limit(remaining_request_ms, runner_cap);
    Ok((spec, timeout, process_budget_ms))
}

impl<R: ProcessRunner, C: ClockPort> CurlHttpTransport<R, C> {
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

impl<R: ProcessRunner, C: ClockPort> HttpTransport for CurlHttpTransport<R, C> {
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
        Self { program: fallback.program, runner, clock: fallback.clock }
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
        let started_at = self.clock.now();
        let runner_cap = self.runner.max_timeout();
        let (spec, timeout, process_budget_ms) = prepare_curl_dispatch_with_clock(
            &self.program,
            request,
            runner_cap,
            budget_ms,
            started_at,
            &self.clock,
            &mut || {},
        )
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

fn map_curl_stop_status(status: ProcessStopStatus) -> HttpStopStatus {
    match status {
        ProcessStopStatus::ConfirmedWithOutput { output, .. } => interpret_curl_output(&output)
            .map_or(HttpStopStatus::ConfirmedStopped, HttpStopStatus::ConfirmedWithResponse),
        ProcessStopStatus::ConfirmedStopped(_) => HttpStopStatus::ConfirmedStopped,
        ProcessStopStatus::StillRunning => HttpStopStatus::StillRunning,
        ProcessStopStatus::Inconclusive => HttpStopStatus::Inconclusive,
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
        map_curl_stop_status(self.handle.poll_stop_status())
    }

    fn poll_stop_status_after_cancel_exhaustion(&mut self) -> HttpStopStatus {
        map_curl_stop_status(self.handle.poll_stop_status_after_kill_exhaustion())
    }
}

impl<S: ProcessSpawner, C: ClockPort> HttpTransportSpawner for CurlHttpTransport<S, C> {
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
        let started_at = self.clock.now();
        let runner_cap = self.runner.max_timeout();
        let (spec, timeout, process_budget_ms) = prepare_curl_dispatch_with_clock(
            &self.program,
            request,
            runner_cap,
            budget_ms,
            started_at,
            &self.clock,
            &mut || {},
        )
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
    result: Result<HttpResponse, TransportFailure>,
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

fn reap_joined_http_worker_with_signal(
    handle_rx: &mpsc::Receiver<thread::JoinHandle<()>>,
    exited_tx: &mpsc::SyncSender<()>,
    #[cfg(test)] join_done_tx: Option<mpsc::SyncSender<()>>,
) {
    reap_joined_http_worker(handle_rx, exited_tx);
    #[cfg(test)]
    if let Some(tx) = join_done_tx {
        let _ = tx.send(());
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
    exited_rx: mpsc::Receiver<()>,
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

    fn check_thread_exited(&self) -> bool {
        self.exited_rx.try_recv().is_ok()
    }

    fn absorb_outcome_from_receiver(&mut self) -> Option<Result<HttpResponse, TransportError>> {
        match self.receiver.take().and_then(|rx| rx.try_recv().ok()) {
            Some(ThreadedHttpOutcome {
                result: Err(TransportFailure::Unconfirmed { error, stop_handle: Some(stop) }),
            }) => {
                self.state = ThreadedHttpStopState::UnconfirmedWithHandle(stop);
                Some(Err(error))
            }
            Some(ThreadedHttpOutcome {
                result: Err(TransportFailure::Unconfirmed { error, stop_handle: None }),
            }) => {
                self.state = ThreadedHttpStopState::UnconfirmedPermanent;
                Some(Err(error))
            }
            Some(ThreadedHttpOutcome { result: Err(TransportFailure::Terminal(error)) }) => {
                self.state = ThreadedHttpStopState::ConfirmedStopped;
                Some(Err(error))
            }
            Some(ThreadedHttpOutcome { result: Ok(response) }) => {
                self.state = ThreadedHttpStopState::ConfirmedStopped;
                Some(Ok(response))
            }
            None => {
                self.state = ThreadedHttpStopState::ConfirmedStopped;
                None
            }
        }
    }

    fn poll_stop_status_with_policy(&mut self, after_cancel_exhaustion: bool) -> HttpStopStatus {
        if matches!(self.state, ThreadedHttpStopState::Running) {
            if !self.check_thread_exited() {
                return HttpStopStatus::StillRunning;
            }
            drop(self.absorb_outcome_from_receiver());
        }
        match &mut self.state {
            ThreadedHttpStopState::ConfirmedStopped => HttpStopStatus::ConfirmedStopped,
            ThreadedHttpStopState::UnconfirmedWithHandle(stop) => {
                let status = if after_cancel_exhaustion {
                    stop.poll_stop_status_after_cancel_exhaustion()
                } else {
                    stop.poll_stop_status()
                };
                match status {
                    HttpStopStatus::ConfirmedStopped | HttpStopStatus::ConfirmedWithResponse(_) => {
                        self.state = ThreadedHttpStopState::ConfirmedStopped;
                        HttpStopStatus::ConfirmedStopped
                    }
                    HttpStopStatus::StillRunning => HttpStopStatus::StillRunning,
                    HttpStopStatus::Inconclusive => HttpStopStatus::Inconclusive,
                }
            }
            ThreadedHttpStopState::UnconfirmedPermanent | ThreadedHttpStopState::Running => {
                HttpStopStatus::Inconclusive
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
        self.poll_stop_status_with_policy(false)
    }

    fn poll_stop_status_after_cancel_exhaustion(&mut self) -> HttpStopStatus {
        self.poll_stop_status_with_policy(true)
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
pub struct ThreadedHttpTransportSpawner<T, C = SystemClock> {
    transport: T,
    clock: C,
}

impl<T> ThreadedHttpTransportSpawner<T, SystemClock> {
    /// Wrap a cloneable [`HttpTransport`] for concurrent background execution
    /// using [`SystemClock`] for worker scheduling budget deduction.
    #[inline]
    #[must_use]
    pub const fn new(transport: T) -> Self {
        Self::with_clock(transport, SystemClock::new())
    }
}

impl<T, C> ThreadedHttpTransportSpawner<T, C> {
    /// Wrap a cloneable [`HttpTransport`] with an explicit [`ClockPort`] for
    /// deterministic worker scheduling budget deduction.
    #[inline]
    #[must_use]
    pub const fn with_clock(transport: T, clock: C) -> Self {
        Self { transport, clock }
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

    /// Borrow the injected [`ClockPort`].
    #[inline]
    #[must_use]
    pub const fn clock(&self) -> &C {
        &self.clock
    }
}

impl<T: HttpTransport + Clone + Send + 'static, C: ClockPort + Clone + Send + 'static>
    HttpTransportSpawner for ThreadedHttpTransportSpawner<T, C>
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

impl<T: HttpTransport + Clone + Send + 'static, C: ClockPort + Clone + Send + 'static>
    ThreadedHttpTransportSpawner<T, C>
{
    #[cfg(test)]
    pub(crate) fn spawn_post_json_with_join_signal(
        &mut self,
        request: &HttpRequest,
        budget_ms: Option<u64>,
        join_done_tx: mpsc::SyncSender<()>,
    ) -> Result<ThreadedHttpHandle, TransportError> {
        self.spawn_inner_with_join_signal(request, budget_ms, Some(join_done_tx))
    }

    fn spawn_inner(
        &mut self,
        request: &HttpRequest,
        budget_ms: Option<u64>,
    ) -> Result<ThreadedHttpHandle, TransportError> {
        self.spawn_inner_with_join_signal(
            request,
            budget_ms,
            #[cfg(test)]
            None,
        )
    }

    fn spawn_inner_with_join_signal(
        &mut self,
        request: &HttpRequest,
        budget_ms: Option<u64>,
        #[cfg(test)] join_done_tx: Option<mpsc::SyncSender<()>>,
    ) -> Result<ThreadedHttpHandle, TransportError> {
        self.spawn_inner_with_thread_spawner(
            request,
            budget_ms,
            #[cfg(test)]
            join_done_tx,
            &mut |task| thread::Builder::new().spawn(task),
        )
    }

    fn spawn_inner_with_thread_spawner(
        &mut self,
        request: &HttpRequest,
        budget_ms: Option<u64>,
        #[cfg(test)] join_done_tx: Option<mpsc::SyncSender<()>>,
        spawn_thread: &mut dyn FnMut(
            Box<dyn FnOnce() + Send + 'static>,
        ) -> io::Result<thread::JoinHandle<()>>,
    ) -> Result<ThreadedHttpHandle, TransportError> {
        let started_at = self.clock.now();
        let worker_clock = self.clock.clone();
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

        let _reaper = spawn_thread(Box::new(move || {
            reap_joined_http_worker_with_signal(
                &handle_rx,
                &exited_tx,
                #[cfg(test)]
                join_done_tx,
            );
        }))
        .map_err(|err| TransportError::IoFailed(err.to_string()))?;

        let worker_handle = spawn_thread(Box::new(move || {
            if cancelled_worker.load(AtomicOrdering::Acquire) {
                return;
            }
            let remaining_ms = remaining_budget_ms(started_at, &worker_clock, limit_ms);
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
            let outcome = match call_result {
                Ok(Some(response)) => Ok(response),
                Ok(None) => return,
                Err(failure) => Err(failure),
            };
            let must_deliver = matches!(outcome, Err(TransportFailure::Unconfirmed { .. }));
            if must_deliver || !cancelled_worker.load(AtomicOrdering::Acquire) {
                drop(tx.send(ThreadedHttpOutcome { result: outcome }));
            }
        }))
        .map_err(|err| TransportError::IoFailed(err.to_string()))?;
        drop(handle_tx.send(worker_handle));

        Ok(ThreadedHttpHandle {
            receiver: Some(rx),
            state: ThreadedHttpStopState::Running,
            exited_rx,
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
            HttpHeaderValue::ApiKey(key) => escape_curl_config_value(key.expose_secret()),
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
    let status_code = NonZeroU16::new(raw_code)
        .and_then(|nz| HttpStatusCode::try_new(nz).ok())
        .ok_or_else(|| {
            TransportError::InvalidResponse(format!(
                "HTTP status code {raw_code} outside 100..=599"
            ))
        })?;
    let body = HttpResponseBody::try_new(body.to_owned()).map_err(|err| {
        TransportError::InvalidResponse(format!("HTTP response body invalid: {err}"))
    })?;
    Ok(HttpResponse { status_code, body })
}

#[cfg(test)]
#[path = "../tests/unit/transport.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/transport.rs"]
mod proptests;
