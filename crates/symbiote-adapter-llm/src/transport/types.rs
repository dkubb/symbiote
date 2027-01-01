//! Validated HTTP status codes, CRLF-safe headers, bounded bodies, and transport error types.

use core::borrow::Borrow;
use core::cmp::Ordering;
use core::fmt;
use core::hash::{Hash, Hasher};
use core::num::NonZeroU16;
use core::ops::Deref;
use core::str::FromStr;

#[cfg(verus_keep_ghost)]
use vstd::prelude::{Seq, View, int, reveal_strlit, use_type_invariant};

use super::BoxedSpawnedHttpRequest;
#[cfg(doc)]
use super::{FakeHttpTransport, HttpTransport};
use crate::config::{BearerToken, EndpointUrl, GeminiApiKey, TimeoutSecs};

verin::verus! {
    /// Maximum number of HTTP request headers permitted in [`HttpHeaders`].
    pub const MAX_HTTP_HEADERS: usize = 64;

    /// Maximum UTF-8 byte length permitted in [`HttpBody`] (`1 MiB`).
    ///
    /// Fits the worst-case JSON-escaped `ResponsesRequestDto` built from maximum
    /// `PromptText` (`131_072 * 6`), `SystemInstructions` (`32_768 * 6`),
    /// `ModelName`, and the structured response JSON Schema.
    pub(super) const MAX_HTTP_BODY_BYTES: usize = 1_048_576;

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
pub(super) struct CustomHeaderName(String);

/// Typed error returned when constructing an [`HttpHeaderName`] fails validation.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct HttpHeaderNameError(String);

verin::verus! {
    proof fn lemma_ascii_encode_utf8_len(chars: Seq<char>)
        requires
            forall|i: int| 0 <= i < chars.len() ==> ((#[trigger] chars[i]) as u32) < 0x80,
        ensures
            vstd::utf8::encode_utf8(chars).len() == chars.len(),
            forall|i: int|
                0 <= i < chars.len()
                    ==> (#[trigger] vstd::utf8::encode_utf8(chars)[i]) == (chars[i] as u8),
        decreases chars.len(),
    {
        if chars.len() > 0 {
            vstd::utf8::encode_utf8_first_scalar(chars);
            let cp = chars[0] as u32;
            assert(vstd::utf8::leading_byte_width_1(cp) == (cp as u8)) by (bit_vector)
                requires cp < 0x80u32;
            lemma_ascii_encode_utf8_len(chars.skip(1));
        }
    }

    /// Specification predicate: `true` when `byte` is a valid HTTP header name
    /// token byte (`[A-Za-z0-9_-]`).
    pub open spec fn spec_is_http_header_name_byte(byte: u8) -> bool {
        (b'0' <= byte && byte <= b'9')
            || (b'A' <= byte && byte <= b'Z')
            || (b'a' <= byte && byte <= b'z')
            || byte == b'-'
            || byte == b'_'
    }

    /// Specification predicate: `true` when every byte in `bytes` belongs to
    /// `[A-Za-z0-9_-]`.
    pub open spec fn spec_http_header_name_bytes(bytes: Seq<u8>) -> bool {
        forall|i: int| 0 <= i < bytes.len() ==> spec_is_http_header_name_byte(#[trigger] bytes[i])
    }

    /// Specification predicate: `true` when every byte in `bytes` is printable
    /// single-line ASCII (`0x20..=0x7e`).
    pub open spec fn spec_http_bytes_printable_ascii(bytes: Seq<u8>) -> bool {
        forall|i: int|
            0 <= i < bytes.len() ==> 0x20u8 <= (#[trigger] bytes[i]) && bytes[i] <= 0x7eu8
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
                spec_http_header_name_bytes(vstd::utf8::encode_utf8(out@)),
                spec_http_bytes_nul_free(vstd::utf8::encode_utf8(out@)),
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
pub(super) struct CustomHeaderPlainValue(String);

/// Typed error returned when constructing an [`HttpHeaderPlainValue`] fails validation.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct HttpHeaderValueError(String);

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
                spec_http_bytes_printable_ascii(vstd::utf8::encode_utf8(out@)),
                spec_http_bytes_nul_free(vstd::utf8::encode_utf8(out@)),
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

pub(super) fn is_sensitive_header_name(name: &str) -> bool {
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

verin::verus! {
    /// Spec predicate asserting `bytes` contains no embedded NUL (`0x00`) byte.
    pub open spec fn spec_http_bytes_nul_free(bytes: Seq<u8>) -> bool {
        forall|i: int| 0 <= i < bytes.len() ==> (#[trigger] bytes[i]) != 0u8
    }

    /// Spec predicate asserting `offset` is the first embedded NUL (`0x00`) byte in `bytes`.
    pub open spec fn spec_first_http_nul_byte(bytes: Seq<u8>, offset: int) -> bool {
        0 <= offset < bytes.len()
            && bytes[offset] == 0u8
            && forall|j: int| 0 <= j < offset ==> (#[trigger] bytes[j]) != 0u8
    }

    /// Return the UTF-8 byte offset of the first embedded NUL (`0x00`) byte in `bytes`, or `None`.
    pub(super) fn first_http_nul_byte(bytes: &[u8]) -> (out: Option<usize>)
        ensures
            match out {
                None => spec_http_bytes_nul_free(bytes@),
                Some(offset) => spec_first_http_nul_byte(bytes@, offset as int),
            },
    {
        let mut i: usize = 0;
        while i < bytes.len()
            invariant
                0 <= i <= bytes.len(),
                forall|j: int| 0 <= j < i ==> (#[trigger] bytes@[j]) != 0u8,
            decreases bytes.len() - i,
        {
            if bytes[i] == 0 {
                return Some(i);
            }
            i += 1;
        }
        None
    }

    /// Validate borrowed UTF-8 bytes against `1..=MAX_HTTP_BODY_BYTES` and NUL-byte freedom
    /// without allocating.
    fn validate_http_body_bytes(bytes: &[u8]) -> (out: Result<(), HttpBodyError>)
        ensures
            match out {
                Ok(()) => {
                    1 <= bytes@.len() <= MAX_HTTP_BODY_BYTES && spec_http_bytes_nul_free(bytes@)
                }
                Err(HttpBodyError::ByteLen { actual, max }) => {
                    actual == bytes@.len()
                        && max == MAX_HTTP_BODY_BYTES
                        && (actual == 0 || actual > MAX_HTTP_BODY_BYTES)
                }
                Err(HttpBodyError::EmbeddedNul { byte_offset }) => {
                    1 <= bytes@.len() <= MAX_HTTP_BODY_BYTES
                        && spec_first_http_nul_byte(bytes@, byte_offset as int)
                }
            },
    {
        let actual = bytes.len();
        if actual == 0 || actual > MAX_HTTP_BODY_BYTES {
            return Err(HttpBodyError::ByteLen { actual, max: MAX_HTTP_BODY_BYTES });
        }
        match first_http_nul_byte(bytes) {
            Some(byte_offset) => Err(HttpBodyError::EmbeddedNul { byte_offset }),
            None => Ok(()),
        }
    }

    /// Typed error returned when constructing an [`HttpBody`] fails validation.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub enum HttpBodyError {
        /// UTF-8 byte length fell outside `1..=MAX_HTTP_BODY_BYTES`.
        ByteLen {
            /// Observed UTF-8 byte length.
            actual: usize,
            /// Maximum permitted UTF-8 byte length.
            max: usize,
        },
        /// Body contained an embedded NUL (`\0`) byte.
        EmbeddedNul {
            /// First UTF-8 byte offset containing a NUL (`\0`) byte.
            byte_offset: usize,
        },
    }

    /// Bounded non-empty, NUL-free UTF-8 JSON HTTP request body (`1..=1_048_576` bytes).
    #[derive(Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
    pub struct HttpBody {
        inner: String,
    }

    #[cfg(verus_keep_ghost)]
    impl View for HttpBody {
        type V = Seq<u8>;

        closed spec fn view(&self) -> Seq<u8> {
            vstd::utf8::encode_utf8(self.inner@)
        }
    }

    impl HttpBody {
        #[verifier::type_invariant]
        closed spec fn inv(self) -> bool {
            1 <= vstd::utf8::encode_utf8(self.inner@).len() <= MAX_HTTP_BODY_BYTES
                && spec_http_bytes_nul_free(vstd::utf8::encode_utf8(self.inner@))
        }

        /// Validate `raw` against `1..=MAX_HTTP_BODY_BYTES` and NUL-byte freedom
        /// and construct an [`HttpBody`].
        ///
        /// # Errors
        ///
        /// Returns [`HttpBodyError::ByteLen`] if `raw` is empty or exceeds
        /// `1_048_576` bytes, or [`HttpBodyError::EmbeddedNul`] if `raw` contains
        /// an embedded NUL (`\0`) byte, without echoing request body contents.
        pub fn try_new(raw: String) -> (out: Result<Self, HttpBodyError>)
            ensures
                match out {
                    Ok(body) => {
                        body@ == vstd::utf8::encode_utf8(raw@)
                            && 1 <= body@.len() <= 1_048_576
                            && spec_http_bytes_nul_free(body@)
                    }
                    Err(HttpBodyError::ByteLen { actual, max }) => {
                        actual == vstd::utf8::encode_utf8(raw@).len()
                            && max == 1_048_576
                            && (actual == 0 || actual > 1_048_576)
                    }
                    Err(HttpBodyError::EmbeddedNul { byte_offset }) => {
                        1 <= vstd::utf8::encode_utf8(raw@).len() <= 1_048_576
                            && spec_first_http_nul_byte(
                                vstd::utf8::encode_utf8(raw@),
                                byte_offset as int,
                            )
                    }
                },
        {
            #[expect(
                clippy::redundant_as_str,
                reason = "Verus specs str::as_bytes on String via as_str"
            )]
            match validate_http_body_bytes(raw.as_str().as_bytes()) {
                Ok(()) => Ok(Self { inner: raw }),
                Err(err) => Err(err),
            }
        }

        /// Validate borrowed `raw` before allocating and construct an [`HttpBody`].
        fn try_from_borrowed(raw: &str) -> (out: Result<Self, HttpBodyError>)
            ensures
                match out {
                    Ok(body) => {
                        body@ == vstd::utf8::encode_utf8(raw@)
                            && 1 <= body@.len() <= MAX_HTTP_BODY_BYTES
                            && spec_http_bytes_nul_free(body@)
                    }
                    Err(HttpBodyError::ByteLen { actual, max }) => {
                        actual == vstd::utf8::encode_utf8(raw@).len()
                            && max == MAX_HTTP_BODY_BYTES
                            && (actual == 0 || actual > MAX_HTTP_BODY_BYTES)
                    }
                    Err(HttpBodyError::EmbeddedNul { byte_offset }) => {
                        1 <= vstd::utf8::encode_utf8(raw@).len() <= MAX_HTTP_BODY_BYTES
                            && spec_first_http_nul_byte(
                                vstd::utf8::encode_utf8(raw@),
                                byte_offset as int,
                            )
                    }
                },
        {
            match validate_http_body_bytes(raw.as_bytes()) {
                Ok(()) => Ok(Self { inner: raw.to_owned() }),
                Err(err) => Err(err),
            }
        }

        /// Borrow the validated NUL-free HTTP request body as `&str`.
        #[inline]
        #[must_use]
        pub fn as_str(&self) -> (out: &str)
            ensures
                vstd::utf8::encode_utf8(out@) == self@,
                1 <= vstd::utf8::encode_utf8(out@).len() <= 1_048_576,
                spec_http_bytes_nul_free(vstd::utf8::encode_utf8(out@)),
        {
            proof {
                use_type_invariant(self);
            }
            self.inner.as_str()
        }

        /// Borrow the underlying validated [`String`].
        #[inline]
        #[must_use]
        pub const fn as_inner(&self) -> (out: &String)
            ensures
                vstd::utf8::encode_utf8(out@) == self@,
                1 <= vstd::utf8::encode_utf8(out@).len() <= 1_048_576,
                spec_http_bytes_nul_free(vstd::utf8::encode_utf8(out@)),
        {
            proof {
                use_type_invariant(self);
            }
            &self.inner
        }

        /// Consume this [`HttpBody`] and return the underlying validated [`String`].
        #[inline]
        #[must_use]
        pub fn into_inner(self) -> (out: String)
            ensures
                vstd::utf8::encode_utf8(out@) == self@,
                1 <= vstd::utf8::encode_utf8(out@).len() <= 1_048_576,
                spec_http_bytes_nul_free(vstd::utf8::encode_utf8(out@)),
        {
            proof {
                use_type_invariant(&self);
            }
            self.inner
        }
    }
}

impl Clone for HttpBody {
    #[inline]
    fn clone(&self) -> Self {
        Self { inner: self.inner.clone() }
    }
}

impl fmt::Display for HttpBodyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ByteLen { actual, max } => {
                write!(f, "HTTP request body byte length {actual} is outside 1..={max}")
            }
            Self::EmbeddedNul { byte_offset } => {
                write!(f, "HTTP request body contains a NUL byte at byte offset {byte_offset}")
            }
        }
    }
}

impl core::error::Error for HttpBodyError {}

impl AsRef<str> for HttpBody {
    #[inline]
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl Borrow<str> for HttpBody {
    #[inline]
    fn borrow(&self) -> &str {
        self.as_str()
    }
}

impl fmt::Display for HttpBody {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for HttpBody {
    type Err = HttpBodyError;

    #[inline]
    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        Self::try_from_borrowed(raw)
    }
}

impl TryFrom<String> for HttpBody {
    type Error = HttpBodyError;

    #[inline]
    fn try_from(raw: String) -> Result<Self, Self::Error> {
        Self::try_new(raw)
    }
}

impl TryFrom<&str> for HttpBody {
    type Error = HttpBodyError;

    #[inline]
    fn try_from(raw: &str) -> Result<Self, Self::Error> {
        Self::try_from_borrowed(raw)
    }
}

impl serde::Serialize for HttpBody {
    #[inline]
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> serde::Deserialize<'de> for HttpBody {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = verin::serde_caps::deserialize_capped_string(
            deserializer,
            verin::serde_caps::StrCap::Bytes(MAX_HTTP_BODY_BYTES),
        )?;
        Self::try_new(raw).map_err(serde::de::Error::custom)
    }
}

impl schemars::JsonSchema for HttpBody {
    fn inline_schema() -> bool {
        true
    }

    fn schema_name() -> std::borrow::Cow<'static, str> {
        std::borrow::Cow::Borrowed("HttpBody")
    }

    fn schema_id() -> std::borrow::Cow<'static, str> {
        std::borrow::Cow::Borrowed("symbiote_adapter_llm::HttpBody")
    }

    fn json_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
        schemars::json_schema!({
            "type": "string",
            "minLength": 1,
            "maxLength": MAX_HTTP_BODY_BYTES,
            "pattern": "^[^\\u0000]*$"
        })
    }
}

impl verin::Value for HttpBody {}
impl verin::WireInjective for HttpBody {}
impl verin::NonNullWire for HttpBody {}

const _: () = {
    struct AssertStandardTraits<T>(core::marker::PhantomData<T>)
    where
        T: Clone
            + Eq
            + Ord
            + core::hash::Hash
            + fmt::Debug
            + fmt::Display
            + AsRef<str>
            + Borrow<str>
            + FromStr<Err = HttpBodyError>
            + TryFrom<String, Error = HttpBodyError>
            + for<'a> TryFrom<&'a str, Error = HttpBodyError>
            + serde::Serialize
            + for<'de> serde::Deserialize<'de>
            + schemars::JsonSchema
            + verin::Value
            + verin::WireInjective
            + verin::NonNullWire;
    if let Some(value) = Option::<&HttpBody>::None {
        let _: &String = value.as_inner();
    }
    let _: Option<AssertStandardTraits<HttpBody>> = None;
};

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
        /// The transport panicked during the exchange, so the exchange may still run.
        TransportPanicked,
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
            Self::TransportPanicked => {
                write!(f, "HTTP transport panicked; its exchange may still run")
            }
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
    /// An error that leaves open whether the exchange still runs maps to
    /// [`Self::Unconfirmed`] with `stop_handle: None`; all others to [`Self::Terminal`].
    #[inline]
    #[must_use]
    pub fn from_error(error: TransportError) -> Self {
        if error.confirms_stop() {
            Self::Terminal(error)
        } else {
            Self::Unconfirmed { error, stop_handle: None }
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

#[cfg(test)]
#[path = "../../tests/unit/transport_types.rs"]
mod tests;

#[cfg(test)]
#[path = "../../tests/property/transport_types.rs"]
mod proptests;
