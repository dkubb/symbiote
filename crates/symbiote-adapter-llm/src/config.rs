//! Validated configuration domain types for the `OpenResponses` HTTP adapter.

use core::fmt;
use core::net::Ipv6Addr;
use core::num::NonZeroU16;
use core::str::FromStr;

#[cfg(verus_keep_ghost)]
use vstd::prelude::{Seq, View};

use crate::accounting::{TokenPricing, ToolDefinitions};

verin::verus! {
    /// Default per-request HTTP timeout in seconds (`60`).
    pub const DEFAULT_TIMEOUT_SECS: u16 = 60;

    /// Maximum permitted HTTP request timeout in seconds (`600`).
    pub(crate) const MAX_TIMEOUT_SECS: u16 = 600;

    /// Formal proof that [`DEFAULT_TIMEOUT_SECS`] lies within the [`TimeoutSecs`] domain (`1..=600`).
    proof fn lemma_default_timeout_in_bounds()
        ensures
            1 <= DEFAULT_TIMEOUT_SECS && DEFAULT_TIMEOUT_SECS <= MAX_TIMEOUT_SECS,
    {
    }
}

#[verin::domain(normalize(trim_ascii), bytes(1..=4096), printable_line)]
#[derive(Clone, PartialEq, Eq, Hash)]
struct ValidBearerToken(String);

impl fmt::Debug for ValidBearerToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ValidBearerToken(<redacted>)")
    }
}

/// Typed error returned when constructing a [`BearerToken`] fails validation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BearerTokenError(String);

impl fmt::Display for BearerTokenError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl core::error::Error for BearerTokenError {}

verin::verus! {
    /// Sealed, redacted bearer authentication token (`1..=4096` printable single-line bytes).
    ///
    /// Always formats as `"BearerToken(<redacted>)"` in [`fmt::Debug`], omits
    /// [`fmt::Display`] and [`serde::Serialize`] so credentials never leak into
    /// logs or serialized JSON, and exposes raw bytes only via
    /// [`BearerToken::expose_secret`].
    #[derive(PartialEq, Eq, Hash)]
    pub struct BearerToken(ValidBearerToken);

    #[cfg(verus_keep_ghost)]
    impl View for BearerToken {
        type V = Seq<u8>;

        closed spec fn view(&self) -> Seq<u8> {
            self.0@
        }
    }

    impl BearerToken {
        /// Explicitly borrow the underlying secret token string for transport wire encoding.
        #[inline]
        #[must_use]
        pub fn expose_secret(&self) -> (out: &str)
            ensures
                vstd::utf8::encode_utf8(out@) == self@,
                1 <= vstd::utf8::encode_utf8(out@).len()
                    && vstd::utf8::encode_utf8(out@).len() <= 4096,
        {
            self.0.as_str()
        }
    }
}

impl Clone for BearerToken {
    #[inline]
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl BearerToken {
    /// Validate `raw` and construct a sealed [`BearerToken`].
    ///
    /// Trims leading and trailing ASCII whitespace and rejects empty,
    /// oversized (`> 4096` bytes), or multi-line / control-character values.
    ///
    /// # Errors
    ///
    /// Returns [`BearerTokenError`] when validation fails.
    pub fn try_new(raw: impl Into<String>) -> Result<Self, BearerTokenError> {
        ValidBearerToken::try_new(raw.into())
            .map(Self)
            .map_err(|err| BearerTokenError(err.to_string()))
    }
}

impl fmt::Debug for BearerToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("BearerToken(<redacted>)")
    }
}

impl FromStr for BearerToken {
    type Err = BearerTokenError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::try_new(s)
    }
}

impl TryFrom<&str> for BearerToken {
    type Error = BearerTokenError;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        Self::from_str(value)
    }
}

impl<'de> serde::Deserialize<'de> for BearerToken {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        ValidBearerToken::deserialize(deserializer).map(Self)
    }
}

#[verin::domain(normalize(trim_ascii), bytes(1..=4096), printable_line)]
#[derive(Clone, PartialEq, Eq, Hash)]
struct ValidGeminiApiKey(String);

impl fmt::Debug for ValidGeminiApiKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ValidGeminiApiKey(<redacted>)")
    }
}

/// Typed error returned when constructing a [`GeminiApiKey`] fails validation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GeminiApiKeyError(String);

impl fmt::Display for GeminiApiKeyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl core::error::Error for GeminiApiKeyError {}

verin::verus! {
    /// Sealed, redacted Gemini API key credential (`1..=4096` printable single-line bytes).
    ///
    /// Always formats as `"GeminiApiKey(<redacted>)"` in [`fmt::Debug`], omits
    /// [`fmt::Display`] and [`serde::Serialize`] so credentials never leak into
    /// logs or serialized JSON, and exposes raw bytes only via
    /// [`GeminiApiKey::expose_secret`].
    #[derive(PartialEq, Eq, Hash)]
    pub struct GeminiApiKey(ValidGeminiApiKey);

    #[cfg(verus_keep_ghost)]
    impl View for GeminiApiKey {
        type V = Seq<u8>;

        closed spec fn view(&self) -> Seq<u8> {
            self.0@
        }
    }

    impl GeminiApiKey {
        /// Explicitly borrow the underlying secret API key string for `x-goog-api-key` encoding.
        #[inline]
        #[must_use]
        pub fn expose_secret(&self) -> (out: &str)
            ensures
                vstd::utf8::encode_utf8(out@) == self@,
                1 <= vstd::utf8::encode_utf8(out@).len()
                    && vstd::utf8::encode_utf8(out@).len() <= 4096,
        {
            self.0.as_str()
        }
    }
}

impl Clone for GeminiApiKey {
    #[inline]
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl GeminiApiKey {
    /// Validate `raw` and construct a sealed [`GeminiApiKey`].
    ///
    /// Trims leading and trailing ASCII whitespace and rejects empty,
    /// oversized (`> 4096` bytes), or multi-line / control-character values.
    ///
    /// # Errors
    ///
    /// Returns [`GeminiApiKeyError`] when validation fails.
    pub fn try_new(raw: impl Into<String>) -> Result<Self, GeminiApiKeyError> {
        ValidGeminiApiKey::try_new(raw.into())
            .map(Self)
            .map_err(|err| GeminiApiKeyError(err.to_string()))
    }
}

impl fmt::Debug for GeminiApiKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("GeminiApiKey(<redacted>)")
    }
}

impl FromStr for GeminiApiKey {
    type Err = GeminiApiKeyError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::try_new(s)
    }
}

impl TryFrom<&str> for GeminiApiKey {
    type Error = GeminiApiKeyError;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        Self::from_str(value)
    }
}

impl<'de> serde::Deserialize<'de> for GeminiApiKey {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        ValidGeminiApiKey::deserialize(deserializer).map(Self)
    }
}

/// Typed error returned when constructing a [`GeminiCachedContentName`] fails resource validation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GeminiCachedContentError {
    /// Resource name did not contain a non-empty `cachedContents/<id>` suffix.
    MissingResourceSegment,
    /// Resource name contained disallowed characters outside `[A-Za-z0-9/_.-]`.
    InvalidCharacters,
}

impl fmt::Display for GeminiCachedContentError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingResourceSegment => f.write_str(
                "Gemini cachedContent must contain a non-empty `cachedContents/<id>` segment",
            ),
            Self::InvalidCharacters => {
                f.write_str("Gemini cachedContent may contain only `[A-Za-z0-9/_.-]` characters")
            }
        }
    }
}

impl core::error::Error for GeminiCachedContentError {}

/// Pure `verin` predicate requiring a well-formed Gemini `cachedContents/<id>` resource name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct GeminiCachedContentPredicate;

impl verin::Predicate<str> for GeminiCachedContentPredicate {
    type Error = GeminiCachedContentError;

    fn check(value: &str) -> Result<(), Self::Error> {
        if !value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'_' | b'.' | b'-'))
        {
            return Err(GeminiCachedContentError::InvalidCharacters);
        }
        let Some((_, suffix)) = value.split_once("cachedContents/") else {
            return Err(GeminiCachedContentError::MissingResourceSegment);
        };
        if suffix.is_empty() || suffix.contains('/') {
            return Err(GeminiCachedContentError::MissingResourceSegment);
        }
        Ok(())
    }
}

/// Validated Gemini prompt-cache resource name (`cachedContents/<id>` or
/// `projects/<p>/locations/<l>/cachedContents/<id>`, `1..=512` bytes).
#[verin::domain(
    normalize(trim_ascii),
    bytes(1..=512),
    printable_line,
    predicate(GeminiCachedContentPredicate),
    error_copy
)]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct GeminiCachedContentName(String);

/// Validated top-level system instructions forwarded to `OpenResponses` (`1..=32_768` bytes after trim).
#[verin::domain(normalize(trim_ascii), bytes(1..=32_768))]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SystemInstructions(String);

/// Validated prompt-cache routing key forwarded to `OpenResponses` (`1..=256` printable single-line bytes).
#[verin::domain(normalize(trim_ascii), bytes(1..=256), printable_line)]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PromptCacheKey(String);

/// Typed error returned when an [`EndpointUrl`] fails HTTP scheme or host validation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HttpSchemeError {
    /// URL does not start with `http://` or `https://`.
    UnsupportedScheme,
    /// URL lacks a non-empty host segment immediately after the scheme prefix.
    MissingHost,
    /// URL authority contains an invalid hostname, malformed IPv6 literal, or userinfo (`@`).
    InvalidHost,
    /// URL authority contains an invalid or out-of-range TCP port (`1..=65535`).
    InvalidPort,
    /// URL contains a `#fragment` segment not transmitted over HTTP.
    ContainsFragment,
    /// URL contains ASCII whitespace characters.
    ContainsWhitespace,
}

impl fmt::Display for HttpSchemeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedScheme => {
                write!(f, "endpoint URL must start with http:// or https://")
            }
            Self::MissingHost => write!(f, "endpoint URL must include a non-empty host"),
            Self::InvalidHost => write!(f, "endpoint URL host is invalid"),
            Self::InvalidPort => {
                write!(f, "endpoint URL port must be an integer in 1..=65535")
            }
            Self::ContainsFragment => write!(f, "endpoint URL must not contain a `#` fragment"),
            Self::ContainsWhitespace => write!(f, "endpoint URL must not contain whitespace"),
        }
    }
}

impl core::error::Error for HttpSchemeError {}

fn validate_port(port_str: &str) -> Result<(), HttpSchemeError> {
    if !port_str.is_empty()
        && port_str.bytes().all(|byte| byte.is_ascii_digit())
        && port_str.parse::<u16>().is_ok_and(|port| port > 0)
    {
        Ok(())
    } else {
        Err(HttpSchemeError::InvalidPort)
    }
}

const MAX_DNS_LABEL_LEN: usize = 63;
const MAX_DNS_HOSTNAME_LEN: usize = 253;

fn validate_hostname(host: &str) -> Result<(), HttpSchemeError> {
    let trimmed = host.strip_suffix('.').unwrap_or(host);
    if trimmed.is_empty() || trimmed.len() > MAX_DNS_HOSTNAME_LEN {
        return Err(HttpSchemeError::InvalidHost);
    }
    for label in trimmed.split('.') {
        if label.is_empty()
            || label.len() > MAX_DNS_LABEL_LEN
            || label.starts_with('-')
            || label.ends_with('-')
            || !label.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        {
            return Err(HttpSchemeError::InvalidHost);
        }
    }
    Ok(())
}

fn validate_authority(authority: &str) -> Result<(), HttpSchemeError> {
    if authority.is_empty() {
        return Err(HttpSchemeError::MissingHost);
    }
    if authority.contains('@') {
        return Err(HttpSchemeError::InvalidHost);
    }
    if let Some(after_open) = authority.strip_prefix('[') {
        let Some((ipv6_str, rest)) = after_open.split_once(']') else {
            return Err(HttpSchemeError::InvalidHost);
        };
        if ipv6_str.parse::<Ipv6Addr>().is_err() {
            return Err(HttpSchemeError::InvalidHost);
        }
        if rest.is_empty() {
            return Ok(());
        }
        let Some(port_str) = rest.strip_prefix(':') else {
            return Err(HttpSchemeError::InvalidHost);
        };
        return validate_port(port_str);
    }

    if let Some((host, port_str)) = authority.split_once(':') {
        if host.is_empty() {
            return Err(HttpSchemeError::MissingHost);
        }
        if port_str.contains(':') {
            return Err(HttpSchemeError::InvalidHost);
        }
        validate_hostname(host)?;
        validate_port(port_str)
    } else {
        validate_hostname(authority)
    }
}

/// Pure `verin` predicate requiring an `http://` or `https://` prefix, a
/// valid host (with optional port and IPv6 literal support), zero fragments,
/// and zero ASCII whitespace.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct HttpScheme;

impl verin::Predicate<str> for HttpScheme {
    type Error = HttpSchemeError;

    fn check(value: &str) -> Result<(), Self::Error> {
        if value.bytes().any(|byte| byte.is_ascii_whitespace()) {
            return Err(HttpSchemeError::ContainsWhitespace);
        }
        let rest = value
            .strip_prefix("https://")
            .or_else(|| value.strip_prefix("http://"))
            .ok_or(HttpSchemeError::UnsupportedScheme)?;
        let auth_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        let authority = &rest[..auth_end];
        let tail = &rest[auth_end..];
        validate_authority(authority)?;
        if tail.contains('#') {
            return Err(HttpSchemeError::ContainsFragment);
        }
        Ok(())
    }
}

/// Validated base URL for an `OpenResponses`-compatible HTTP endpoint.
///
/// Trims leading and trailing ASCII whitespace on construction, enforces byte
/// length `8..=2048` and single-line printable characters, and requires an
/// `http://` or `https://` scheme with a valid host, optional port, and no
/// `#fragment`.
#[verin::domain(
    normalize(trim_ascii),
    bytes(8..=2048),
    printable_line,
    predicate(HttpScheme),
    error_copy
)]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct EndpointUrl(String);

impl EndpointUrl {
    /// Compute the canonical validated `<base>/responses` endpoint URL.
    ///
    /// Strips any trailing `/` characters from the URL path before appending
    /// `/responses`, preserves any `?query` string after the path, and
    /// re-validates the combined length bound (`<= 2048` bytes).
    ///
    /// # Errors
    ///
    /// Returns [`EndpointUrlError`] if appending `/responses` exceeds the
    /// `2048`-byte upper bound of [`EndpointUrl`].
    pub fn responses_url(&self) -> Result<Self, EndpointUrlError> {
        let raw = self.as_str();
        let (before_query, query) = match raw.split_once('?') {
            Some((path_part, query_part)) => (path_part, Some(query_part)),
            None => (raw, None),
        };
        let trimmed = before_query.trim_end_matches('/');
        let combined = match query {
            Some(query_part) => format!("{trimmed}/responses?{query_part}"),
            None => format!("{trimmed}/responses"),
        };
        Self::try_new(combined)
    }

    /// Compute the canonical validated Gemini `generateContent` or
    /// `streamGenerateContent?alt=sse` endpoint URL for `model`.
    ///
    /// Strips any trailing `/` from the base URL path and any leading
    /// `models/` prefix from `model` so the normalized path is always
    /// `<base>/models/<model>:generateContent` (or `:streamGenerateContent`
    /// with `alt=sse` query parameter).
    ///
    /// # Errors
    ///
    /// Returns [`EndpointUrlError`] if the normalized URL exceeds the
    /// `2048`-byte upper bound of [`EndpointUrl`].
    pub fn gemini_generate_content_url(
        &self,
        model: &ModelName,
        stream: bool,
    ) -> Result<Self, EndpointUrlError> {
        let raw = self.as_str();
        let (before_query, query) = match raw.split_once('?') {
            Some((path_part, query_part)) => (path_part, Some(query_part)),
            None => (raw, None),
        };
        let trimmed = before_query.trim_end_matches('/');
        let model_id = model.as_str().strip_prefix("models/").unwrap_or(model.as_str());
        let method = if stream { "streamGenerateContent" } else { "generateContent" };
        let combined = match (stream, query) {
            (false, None) => format!("{trimmed}/models/{model_id}:{method}"),
            (false, Some(q)) => format!("{trimmed}/models/{model_id}:{method}?{q}"),
            (true, None) => format!("{trimmed}/models/{model_id}:{method}?alt=sse"),
            (true, Some(q)) => {
                if q.split('&').any(|pair| pair == "alt=sse") {
                    format!("{trimmed}/models/{model_id}:{method}?{q}")
                } else {
                    format!("{trimmed}/models/{model_id}:{method}?{q}&alt=sse")
                }
            }
        };
        Self::try_new(combined)
    }

    /// Return `true` if this URL uses `https://` or targets an explicit loopback
    /// host (`localhost`, `127.0.0.1`, or `[::1]`) where sending a [`BearerToken`]
    /// is permitted.
    #[must_use]
    pub fn allows_bearer_token(&self) -> bool {
        let Some(rest) = self.as_str().strip_prefix("http://") else {
            return true;
        };
        let auth_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        let authority = &rest[..auth_end];
        let host = authority
            .strip_prefix('[')
            .and_then(|after_open| after_open.split_once(']').map(|(ipv6, _)| ipv6))
            .unwrap_or_else(|| authority.split_once(':').map_or(authority, |(h, _)| h));
        let normalized = host.strip_suffix('.').unwrap_or(host);
        normalized.eq_ignore_ascii_case("localhost")
            || normalized == "127.0.0.1"
            || normalized.parse::<Ipv6Addr>().is_ok_and(|addr| addr.is_loopback())
    }
}

/// Shared canonical validated model identifier re-exported from `symbiote-provider-contract`.
pub use symbiote_provider_contract::ModelName;

/// Bounded HTTP request timeout in seconds (`1..=600`).
///
/// Backed by [`NonZeroU16`] so `0` is unrepresentable in layout and
/// `Option<TimeoutSecs>` carries zero size overhead.
#[verin::domain(1..=600)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TimeoutSecs(NonZeroU16);

const _: () = assert!(core::mem::size_of::<Option<TimeoutSecs>>() == core::mem::size_of::<u16>());

verin::verus! {
    impl TimeoutSecs {
        /// Return the underlying timeout duration in seconds (`1..=600`).
        #[inline]
        #[must_use]
        pub const fn as_u16(self) -> (out: u16)
            ensures
                out == self@,
                1 <= out && out <= 600,
        {
            self.as_inner().get()
        }

        /// Return the timeout duration in milliseconds (`1_000..=600_000`).
        #[inline]
        #[must_use]
        pub const fn as_millis(self) -> (out: u64)
            ensures
                out == self@ * 1_000,
                1_000 <= out && out <= 600_000,
        {
            (self.as_u16() as u64) * 1_000
        }
    }

    pub(crate) fn timeout_secs_from_u16(raw: u16) -> (out: Option<TimeoutSecs>)
        ensures
            (1 <= raw && raw <= MAX_TIMEOUT_SECS) <==> out is Some,
            out matches Some(val) ==> val@ == raw,
    {
        let nz = NonZeroU16::new(raw)?;
        TimeoutSecs::try_new(nz).ok()
    }

    pub(crate) fn timeout_secs_saturating_from_u16(raw: u16) -> (out: TimeoutSecs)
        ensures
            raw == 0 ==> out@ == 1,
            1 <= raw && raw <= MAX_TIMEOUT_SECS ==> out@ == raw,
            raw > MAX_TIMEOUT_SECS ==> out@ == MAX_TIMEOUT_SECS,
    {
        match NonZeroU16::new(raw) {
            None => TimeoutSecs::const_new::<1>(),
            Some(nz) => match TimeoutSecs::try_new(nz) {
                Ok(val) => val,
                Err(_) => TimeoutSecs::const_new::<MAX_TIMEOUT_SECS>(),
            },
        }
    }
}

const fn default_timeout_secs() -> TimeoutSecs {
    TimeoutSecs::const_new::<DEFAULT_TIMEOUT_SECS>()
}

/// Typed error returned when constructing an [`OpenResponsesConfig`] violates a
/// cross-field security invariant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OpenResponsesConfigError {
    /// A [`BearerToken`] cannot be sent over plain `http://` to a non-loopback host.
    InsecureBearerEndpoint,
}

impl fmt::Display for OpenResponsesConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InsecureBearerEndpoint => f.write_str(
                "bearer_token requires an https:// endpoint or explicit loopback http:// host (localhost, 127.0.0.1, or [::1])",
            ),
        }
    }
}

impl core::error::Error for OpenResponsesConfigError {}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct RawOpenResponsesConfig {
    base_url: EndpointUrl,
    model: ModelName,
    #[serde(default)]
    bearer_token: Option<BearerToken>,
    #[serde(default = "default_timeout_secs")]
    timeout_secs: TimeoutSecs,
    #[serde(default)]
    instructions: Option<SystemInstructions>,
    #[serde(default)]
    prompt_cache_key: Option<PromptCacheKey>,
    #[serde(default)]
    stream: bool,
    #[serde(default)]
    pricing: Option<TokenPricing>,
    #[serde(default)]
    tools: ToolDefinitions,
}

/// Configuration for calling an `OpenResponses` `/responses` endpoint.
///
/// The [`fmt::Debug`] implementation always redacts `bearer_token` via
/// [`BearerToken`], [`serde::Serialize`] omits `bearer_token` so secret
/// credentials never leak into logs or serialized configuration dumps, and
/// attaching or deserializing a [`BearerToken`] requires `https://` or an
/// explicit loopback `http://` host (`localhost`, `127.0.0.1`, or `[::1]`).
#[derive(Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(try_from = "RawOpenResponsesConfig")]
pub struct OpenResponsesConfig {
    /// Validated base URL of the `OpenResponses` API server.
    base_url: EndpointUrl,
    /// Validated target model name.
    pub model: ModelName,
    /// Optional sealed bearer token sent in the `Authorization` HTTP header.
    #[serde(skip_serializing)]
    bearer_token: Option<BearerToken>,
    /// Per-request HTTP timeout bound in seconds.
    pub timeout_secs: TimeoutSecs,
    /// Optional validated top-level system instructions forwarded in `ResponsesRequestDto`.
    pub instructions: Option<SystemInstructions>,
    /// Optional validated prompt-cache routing key forwarded in `ResponsesRequestDto`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_cache_key: Option<PromptCacheKey>,
    /// Whether to request Server-Sent Events (`stream: true`) responses.
    #[serde(default, skip_serializing_if = "core::ops::Not::not")]
    pub stream: bool,
    /// Optional micro-USD token pricing table for fine-grained cost accounting.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pricing: Option<TokenPricing>,
    /// Bounded list of validated tool definitions advertised to the provider.
    #[serde(default, skip_serializing_if = "ToolDefinitions::is_empty")]
    pub tools: ToolDefinitions,
}

impl TryFrom<RawOpenResponsesConfig> for OpenResponsesConfig {
    type Error = OpenResponsesConfigError;

    fn try_from(raw: RawOpenResponsesConfig) -> Result<Self, Self::Error> {
        let mut cfg = Self::new(raw.base_url, raw.model)
            .with_timeout_secs(raw.timeout_secs)
            .with_streaming(raw.stream)
            .with_tools(raw.tools);
        cfg.instructions = raw.instructions;
        cfg.prompt_cache_key = raw.prompt_cache_key;
        cfg.pricing = raw.pricing;
        if let Some(token) = raw.bearer_token {
            cfg = cfg.with_bearer_token(token)?;
        }
        Ok(cfg)
    }
}

impl OpenResponsesConfig {
    /// Construct a default [`OpenResponsesConfig`] with `60`-second timeout and no credentials.
    #[must_use]
    pub const fn new(base_url: EndpointUrl, model: ModelName) -> Self {
        Self {
            base_url,
            model,
            bearer_token: None,
            timeout_secs: default_timeout_secs(),
            instructions: None,
            prompt_cache_key: None,
            stream: false,
            pricing: None,
            tools: ToolDefinitions::empty(),
        }
    }

    /// Borrow the validated base [`EndpointUrl`].
    #[inline]
    #[must_use]
    pub const fn base_url(&self) -> &EndpointUrl {
        &self.base_url
    }

    /// Borrow the optional sealed [`BearerToken`].
    #[inline]
    #[must_use]
    pub const fn bearer_token(&self) -> Option<&BearerToken> {
        self.bearer_token.as_ref()
    }

    /// Attach a sealed [`BearerToken`] credential after verifying transport security.
    ///
    /// # Errors
    ///
    /// Returns [`OpenResponsesConfigError::InsecureBearerEndpoint`] if
    /// `self.base_url()` uses plain `http://` to a non-loopback host.
    pub fn with_bearer_token(
        mut self,
        token: BearerToken,
    ) -> Result<Self, OpenResponsesConfigError> {
        if !self.base_url.allows_bearer_token() {
            return Err(OpenResponsesConfigError::InsecureBearerEndpoint);
        }
        self.bearer_token = Some(token);
        Ok(self)
    }

    /// Override the per-request HTTP timeout bound.
    #[must_use]
    pub const fn with_timeout_secs(mut self, timeout_secs: TimeoutSecs) -> Self {
        self.timeout_secs = timeout_secs;
        self
    }

    /// Attach validated top-level provider instructions sent on each request.
    #[must_use]
    pub fn with_instructions(mut self, instructions: SystemInstructions) -> Self {
        self.instructions = Some(instructions);
        self
    }

    /// Attach a validated prompt-cache routing key sent on each request.
    #[must_use]
    pub fn with_prompt_cache_key(mut self, key: PromptCacheKey) -> Self {
        self.prompt_cache_key = Some(key);
        self
    }

    /// Enable or disable SSE streaming mode (`stream: true`) for requests.
    #[must_use]
    pub const fn with_streaming(mut self, stream: bool) -> Self {
        self.stream = stream;
        self
    }

    /// Attach a [`TokenPricing`] table used for deterministic micro-USD cost accounting.
    #[must_use]
    pub const fn with_pricing(mut self, pricing: TokenPricing) -> Self {
        self.pricing = Some(pricing);
        self
    }

    /// Attach validated [`ToolDefinitions`] advertised to the provider on each request.
    #[must_use]
    pub fn with_tools(mut self, tools: ToolDefinitions) -> Self {
        self.tools = tools;
        self
    }

    /// Validate and return the canonical `<base_url>/responses` [`EndpointUrl`].
    ///
    /// # Errors
    ///
    /// Returns [`EndpointUrlError`] if appending `/responses` exceeds the
    /// `2048`-byte upper bound of [`EndpointUrl`].
    pub fn validate_responses_endpoint(&self) -> Result<EndpointUrl, EndpointUrlError> {
        self.base_url.responses_url()
    }
}

impl fmt::Debug for OpenResponsesConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpenResponsesConfig")
            .field("base_url", &self.base_url)
            .field("model", &self.model)
            .field("bearer_token", &self.bearer_token)
            .field("timeout_secs", &self.timeout_secs)
            .field("instructions", &self.instructions)
            .field("prompt_cache_key", &self.prompt_cache_key)
            .field("stream", &self.stream)
            .field("pricing", &self.pricing)
            .field("tools", &self.tools)
            .finish()
    }
}

/// Typed error returned when constructing a [`GeminiConfig`] violates a
/// cross-field security invariant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GeminiConfigError {
    /// A [`GeminiApiKey`] cannot be sent over plain `http://` to a non-loopback host.
    InsecureApiKeyEndpoint,
}

impl fmt::Display for GeminiConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InsecureApiKeyEndpoint => f.write_str(
                "api_key requires an https:// endpoint or explicit loopback http:// host (localhost, 127.0.0.1, or [::1])",
            ),
        }
    }
}

impl core::error::Error for GeminiConfigError {}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct RawGeminiConfig {
    base_url: EndpointUrl,
    model: ModelName,
    #[serde(default)]
    api_key: Option<GeminiApiKey>,
    #[serde(default = "default_timeout_secs")]
    timeout_secs: TimeoutSecs,
    #[serde(default)]
    instructions: Option<SystemInstructions>,
    #[serde(default)]
    cached_content: Option<GeminiCachedContentName>,
    #[serde(default)]
    stream: bool,
    #[serde(default)]
    pricing: Option<TokenPricing>,
    #[serde(default)]
    tools: ToolDefinitions,
}

/// Configuration for calling a native Gemini `generateContent` or
/// `streamGenerateContent` endpoint.
///
/// The [`fmt::Debug`] implementation always redacts `api_key` via
/// [`GeminiApiKey`], [`serde::Serialize`] omits `api_key` so credentials never
/// leak into logs or serialized configuration dumps, and attaching or
/// deserializing a [`GeminiApiKey`] requires `https://` or an explicit
/// loopback `http://` host (`localhost`, `127.0.0.1`, or `[::1]`).
#[derive(Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(try_from = "RawGeminiConfig")]
pub struct GeminiConfig {
    /// Validated base URL of the Gemini API server (e.g. `https://generativelanguage.googleapis.com/v1beta`).
    base_url: EndpointUrl,
    /// Validated target Gemini model name (e.g. `gemini-2.5-pro`).
    pub model: ModelName,
    /// Optional sealed Gemini API key sent in the `x-goog-api-key` HTTP header.
    #[serde(skip_serializing)]
    api_key: Option<GeminiApiKey>,
    /// Per-request HTTP timeout bound in seconds.
    pub timeout_secs: TimeoutSecs,
    /// Optional validated top-level `systemInstruction` text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instructions: Option<SystemInstructions>,
    /// Optional validated Gemini `cachedContent` resource reference.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached_content: Option<GeminiCachedContentName>,
    /// Whether to target `:streamGenerateContent?alt=sse` instead of `:generateContent`.
    #[serde(default, skip_serializing_if = "core::ops::Not::not")]
    pub stream: bool,
    /// Optional micro-USD token pricing table for fine-grained cost accounting.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pricing: Option<TokenPricing>,
    /// Bounded list of validated tool definitions forwarded as `functionDeclarations`.
    #[serde(default, skip_serializing_if = "ToolDefinitions::is_empty")]
    pub tools: ToolDefinitions,
}

impl TryFrom<RawGeminiConfig> for GeminiConfig {
    type Error = GeminiConfigError;

    fn try_from(raw: RawGeminiConfig) -> Result<Self, Self::Error> {
        let mut cfg = Self::new(raw.base_url, raw.model)
            .with_timeout_secs(raw.timeout_secs)
            .with_streaming(raw.stream)
            .with_tools(raw.tools);
        cfg.instructions = raw.instructions;
        cfg.cached_content = raw.cached_content;
        cfg.pricing = raw.pricing;
        if let Some(key) = raw.api_key {
            cfg = cfg.with_api_key(key)?;
        }
        Ok(cfg)
    }
}

impl GeminiConfig {
    /// Construct a default [`GeminiConfig`] with `60`-second timeout and no credentials.
    #[must_use]
    pub const fn new(base_url: EndpointUrl, model: ModelName) -> Self {
        Self {
            base_url,
            model,
            api_key: None,
            timeout_secs: default_timeout_secs(),
            instructions: None,
            cached_content: None,
            stream: false,
            pricing: None,
            tools: ToolDefinitions::empty(),
        }
    }

    /// Borrow the validated base [`EndpointUrl`].
    #[inline]
    #[must_use]
    pub const fn base_url(&self) -> &EndpointUrl {
        &self.base_url
    }

    /// Borrow the optional sealed [`GeminiApiKey`].
    #[inline]
    #[must_use]
    pub const fn api_key(&self) -> Option<&GeminiApiKey> {
        self.api_key.as_ref()
    }

    /// Attach a sealed [`GeminiApiKey`] credential after verifying transport security.
    ///
    /// # Errors
    ///
    /// Returns [`GeminiConfigError::InsecureApiKeyEndpoint`] if
    /// `self.base_url()` uses plain `http://` to a non-loopback host.
    pub fn with_api_key(mut self, api_key: GeminiApiKey) -> Result<Self, GeminiConfigError> {
        if !self.base_url.allows_bearer_token() {
            return Err(GeminiConfigError::InsecureApiKeyEndpoint);
        }
        self.api_key = Some(api_key);
        Ok(self)
    }

    /// Override the per-request HTTP timeout bound.
    #[must_use]
    pub const fn with_timeout_secs(mut self, timeout_secs: TimeoutSecs) -> Self {
        self.timeout_secs = timeout_secs;
        self
    }

    /// Attach validated top-level `systemInstruction` text sent on each request.
    #[must_use]
    pub fn with_instructions(mut self, instructions: SystemInstructions) -> Self {
        self.instructions = Some(instructions);
        self
    }

    /// Attach a validated Gemini `cachedContent` prompt-cache resource reference.
    #[must_use]
    pub fn with_cached_content(mut self, cached_content: GeminiCachedContentName) -> Self {
        self.cached_content = Some(cached_content);
        self
    }

    /// Enable or disable SSE streaming mode (`:streamGenerateContent?alt=sse`).
    #[must_use]
    pub const fn with_streaming(mut self, stream: bool) -> Self {
        self.stream = stream;
        self
    }

    /// Attach a [`TokenPricing`] table used for deterministic micro-USD cost accounting.
    #[must_use]
    pub const fn with_pricing(mut self, pricing: TokenPricing) -> Self {
        self.pricing = Some(pricing);
        self
    }

    /// Attach validated [`ToolDefinitions`] forwarded as Gemini `functionDeclarations`.
    #[must_use]
    pub fn with_tools(mut self, tools: ToolDefinitions) -> Self {
        self.tools = tools;
        self
    }

    /// Validate and return the canonical `<base_url>/models/<model>:generateContent` [`EndpointUrl`].
    ///
    /// # Errors
    ///
    /// Returns [`EndpointUrlError`] if the normalized URL exceeds the `2048`-byte bound.
    pub fn validate_generate_content_endpoint(&self) -> Result<EndpointUrl, EndpointUrlError> {
        self.base_url.gemini_generate_content_url(&self.model, false)
    }

    /// Validate and return the canonical `<base_url>/models/<model>:streamGenerateContent?alt=sse` [`EndpointUrl`].
    ///
    /// # Errors
    ///
    /// Returns [`EndpointUrlError`] if the normalized URL exceeds the `2048`-byte bound.
    pub fn validate_stream_generate_content_endpoint(
        &self,
    ) -> Result<EndpointUrl, EndpointUrlError> {
        self.base_url.gemini_generate_content_url(&self.model, true)
    }

    /// Validate and return the active Gemini endpoint URL matching `self.stream`.
    ///
    /// # Errors
    ///
    /// Returns [`EndpointUrlError`] if the normalized URL exceeds the `2048`-byte bound.
    pub fn validate_endpoint(&self) -> Result<EndpointUrl, EndpointUrlError> {
        self.base_url.gemini_generate_content_url(&self.model, self.stream)
    }
}

impl fmt::Debug for GeminiConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GeminiConfig")
            .field("base_url", &self.base_url)
            .field("model", &self.model)
            .field("api_key", &self.api_key)
            .field("timeout_secs", &self.timeout_secs)
            .field("instructions", &self.instructions)
            .field("cached_content", &self.cached_content)
            .field("stream", &self.stream)
            .field("pricing", &self.pricing)
            .field("tools", &self.tools)
            .finish()
    }
}

#[cfg(test)]
#[path = "../tests/unit/config.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/config.rs"]
mod proptests;
