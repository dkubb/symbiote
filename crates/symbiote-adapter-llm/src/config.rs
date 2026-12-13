//! Validated configuration domain types for the `OpenResponses` HTTP adapter.

use core::fmt;
use core::net::Ipv6Addr;
use core::str::FromStr;

/// Default per-request HTTP timeout in seconds (`60`).
pub const DEFAULT_TIMEOUT_SECS: u16 = 60;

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

/// Sealed, redacted bearer authentication token (`1..=4096` printable single-line bytes).
///
/// Always formats as `"BearerToken(<redacted>)"` in [`fmt::Debug`], omits
/// [`fmt::Display`] and [`serde::Serialize`] so credentials never leak into
/// logs or serialized JSON, and exposes raw bytes only via
/// [`BearerToken::expose_secret`].
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct BearerToken(ValidBearerToken);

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

    /// Explicitly borrow the underlying secret token string for transport wire encoding.
    #[inline]
    #[must_use]
    pub fn expose_secret(&self) -> &str {
        self.0.as_str()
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

/// Validated top-level system instructions forwarded to `OpenResponses` (`1..=32_768` bytes after trim).
#[verin::domain(normalize(trim_ascii), bytes(1..=32_768))]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SystemInstructions(String);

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

/// Shared validated model identifier re-exported from `symbiote-adapter-cli`.
pub use symbiote_adapter_cli::ModelName;

/// Bounded HTTP request timeout in seconds (`1..=600`).
#[verin::domain(1..=600)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TimeoutSecs(u16);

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
}

impl TryFrom<RawOpenResponsesConfig> for OpenResponsesConfig {
    type Error = OpenResponsesConfigError;

    fn try_from(raw: RawOpenResponsesConfig) -> Result<Self, Self::Error> {
        let mut cfg = Self::new(raw.base_url, raw.model).with_timeout_secs(raw.timeout_secs);
        cfg.instructions = raw.instructions;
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
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use core::str::FromStr;

    use verin::Predicate;

    use super::{
        BearerToken, DEFAULT_TIMEOUT_SECS, EndpointUrl, HttpScheme, HttpSchemeError, ModelName,
        OpenResponsesConfig, SystemInstructions, TimeoutSecs,
    };

    mod bearer_token {
        use super::*;

        #[test]
        fn validates_redacts_debug_and_rejects_control_characters() {
            let token = BearerToken::try_new("  sk-secret-token-123  ");
            assert_eq!(token.as_ref().map(BearerToken::expose_secret), Ok("sk-secret-token-123"));
            assert_eq!(
                BearerToken::from_str("sk-abc").as_ref().map(BearerToken::expose_secret),
                Ok("sk-abc")
            );
            assert_eq!(
                BearerToken::try_from("sk-xyz").as_ref().map(BearerToken::expose_secret),
                Ok("sk-xyz")
            );
            if let Ok(tok) = &token {
                let debug = format!("{tok:?}");
                assert_eq!(debug, "BearerToken(<redacted>)");
                assert!(!debug.contains("sk-secret-token-123"));
                let inner_debug = format!("{:?}", tok.0);
                assert_eq!(inner_debug, "ValidBearerToken(<redacted>)");
                assert!(!inner_debug.contains("sk-secret-token-123"));
            }

            for bad in [
                String::new(),
                "   ".to_owned(),
                "sk-part1\r\nX-Injected: 1".to_owned(),
                "a".repeat(4097),
            ] {
                let err = BearerToken::try_new(bad);
                assert!(err.as_ref().is_err_and(|e| !e.to_string().is_empty()));
                if let Err(e) = err {
                    let dyn_err: &dyn core::error::Error = &e;
                    assert_eq!(dyn_err.to_string(), e.to_string());
                }
            }

            assert_eq!(
                serde_json::from_str::<BearerToken>("\"sk-json\"")
                    .ok()
                    .as_ref()
                    .map(BearerToken::expose_secret),
                Some("sk-json")
            );
            assert!(serde_json::from_str::<BearerToken>("\"bad\\nline\"").is_err());
        }
    }

    mod system_instructions {
        use super::*;

        #[test]
        fn trims_and_enforces_non_empty_upper_bound() {
            let ok = SystemInstructions::try_new("  Return strict JSON.  ".to_owned());
            assert_eq!(ok.as_ref().map(SystemInstructions::as_str), Ok("Return strict JSON."));
            assert!(SystemInstructions::try_new(String::new()).is_err());
            assert!(SystemInstructions::try_new("   ".to_owned()).is_err());
            assert!(SystemInstructions::try_new("a".repeat(32_769)).is_err());
            assert!(schemars::schema_for!(SystemInstructions).as_object().is_some());
        }
    }

    mod http_scheme_error {
        use super::*;

        #[test]
        fn displays_all_variants() {
            let variants = [
                HttpSchemeError::UnsupportedScheme,
                HttpSchemeError::MissingHost,
                HttpSchemeError::InvalidHost,
                HttpSchemeError::InvalidPort,
                HttpSchemeError::ContainsFragment,
                HttpSchemeError::ContainsWhitespace,
            ];
            for err in variants {
                assert_ne!(err.to_string(), "");
                let dyn_err: &dyn core::error::Error = &err;
                assert_eq!(dyn_err.to_string(), err.to_string());
            }
        }
    }

    mod http_scheme {
        use super::*;

        mod predicate {
            use super::*;

            mod check {
                use super::*;

                #[test]
                fn accepts_http_and_https_hosts_and_rejects_invalid_schemes_or_whitespace() {
                    assert_eq!(HttpScheme::check("http://127.0.0.1:8080"), Ok(()));
                    assert_eq!(HttpScheme::check("https://api.example.com/v1"), Ok(()));
                    assert_eq!(HttpScheme::check("https://api.example.com./v1?x=1"), Ok(()));
                    assert_eq!(HttpScheme::check("http://[::1]:8080/v1"), Ok(()));
                    assert_eq!(HttpScheme::check("https://[2001:db8::1]/v1%20a?k=v"), Ok(()));
                    assert_eq!(
                        HttpScheme::check("ftp://example.com"),
                        Err(HttpSchemeError::UnsupportedScheme)
                    );
                    assert_eq!(
                        HttpScheme::check("http:///path"),
                        Err(HttpSchemeError::MissingHost)
                    );
                    assert_eq!(HttpScheme::check("https://"), Err(HttpSchemeError::MissingHost));
                    assert_eq!(
                        HttpScheme::check("https://?q=1"),
                        Err(HttpSchemeError::MissingHost)
                    );
                    assert_eq!(
                        HttpScheme::check("https://#frag"),
                        Err(HttpSchemeError::MissingHost)
                    );
                    assert_eq!(
                        HttpScheme::check("https://:8080/v1"),
                        Err(HttpSchemeError::MissingHost)
                    );
                    assert_eq!(
                        HttpScheme::check("https://user@example.com/v1"),
                        Err(HttpSchemeError::InvalidHost)
                    );
                    assert_eq!(
                        HttpScheme::check("https://./v1"),
                        Err(HttpSchemeError::InvalidHost)
                    );
                    assert_eq!(
                        HttpScheme::check("https://bad..host/v1"),
                        Err(HttpSchemeError::InvalidHost)
                    );
                    assert_eq!(
                        HttpScheme::check("https://-bad/v1"),
                        Err(HttpSchemeError::InvalidHost)
                    );
                    assert_eq!(
                        HttpScheme::check("https://[::1/v1"),
                        Err(HttpSchemeError::InvalidHost)
                    );
                    assert_eq!(
                        HttpScheme::check("https://[not-ipv6]/v1"),
                        Err(HttpSchemeError::InvalidHost)
                    );
                    assert_eq!(
                        HttpScheme::check("https://[::1]junk/v1"),
                        Err(HttpSchemeError::InvalidHost)
                    );
                    assert_eq!(
                        HttpScheme::check("https://a:b:c/v1"),
                        Err(HttpSchemeError::InvalidHost)
                    );
                    assert_eq!(
                        HttpScheme::check("https://example.com:0/v1"),
                        Err(HttpSchemeError::InvalidPort)
                    );
                    assert_eq!(
                        HttpScheme::check("https://example.com:70000/v1"),
                        Err(HttpSchemeError::InvalidPort)
                    );
                    assert_eq!(
                        HttpScheme::check("https://example.com:/v1"),
                        Err(HttpSchemeError::InvalidPort)
                    );
                    assert_eq!(
                        HttpScheme::check("https://[::1]:0/v1"),
                        Err(HttpSchemeError::InvalidPort)
                    );
                    assert_eq!(
                        HttpScheme::check("https://example.com/v1#frag"),
                        Err(HttpSchemeError::ContainsFragment)
                    );
                    assert_eq!(
                        HttpScheme::check("https://api.example.com/v1 bad"),
                        Err(HttpSchemeError::ContainsWhitespace)
                    );
                }

                #[test]
                fn enforces_rfc_1035_dns_label_and_hostname_length_bounds() {
                    assert_eq!(
                        HttpScheme::check("https://example.com../v1"),
                        Err(HttpSchemeError::InvalidHost)
                    );
                    assert_eq!(
                        HttpScheme::check("https://.example.com/v1"),
                        Err(HttpSchemeError::InvalidHost)
                    );
                    assert_eq!(
                        HttpScheme::check("https://bad-/v1"),
                        Err(HttpSchemeError::InvalidHost)
                    );

                    // RFC 1035 DNS label (<= 63) and total hostname (<= 253) bounds.
                    let lbl63 = "a".repeat(63);
                    let lbl64 = "a".repeat(64);
                    assert_eq!(HttpScheme::check(&format!("https://{lbl63}/v1")), Ok(()));
                    assert_eq!(
                        HttpScheme::check(&format!("https://{lbl64}/v1")),
                        Err(HttpSchemeError::InvalidHost)
                    );
                    let host_253 = format!("{lbl63}.{lbl63}.{lbl63}.{}", "b".repeat(61));
                    let host_254 = format!("{lbl63}.{lbl63}.{lbl63}.{}", "b".repeat(62));
                    assert_eq!(host_253.len(), 253);
                    assert_eq!(host_254.len(), 254);
                    assert_eq!(HttpScheme::check(&format!("https://{host_253}/v1")), Ok(()));
                    assert_eq!(HttpScheme::check(&format!("https://{host_253}./v1")), Ok(()));
                    assert_eq!(
                        HttpScheme::check(&format!("https://{host_254}/v1")),
                        Err(HttpSchemeError::InvalidHost)
                    );
                    assert_eq!(
                        HttpScheme::check(&format!("https://{host_254}./v1")),
                        Err(HttpSchemeError::InvalidHost)
                    );
                }
            }
        }
    }

    mod endpoint_url {
        use super::*;

        #[test]
        fn validates_trims_and_serializes_bounds() {
            let url = EndpointUrl::try_new("  https://api.example.com/v1/  ".to_owned());
            assert_eq!(url.as_ref().map(EndpointUrl::as_str), Ok("https://api.example.com/v1/"));
            assert_eq!(
                url.as_ref().map(ToString::to_string).as_deref(),
                Ok("https://api.example.com/v1/")
            );
            assert_eq!(
                EndpointUrl::from_str("http://a").as_ref().map(EndpointUrl::as_str),
                Ok("http://a")
            );
            assert_eq!(
                EndpointUrl::try_from("http://localhost:8080").as_ref().map(EndpointUrl::as_str),
                Ok("http://localhost:8080")
            );
            for bad in [
                "http://".to_owned(),
                "ftp://example.com".to_owned(),
                "https://example.com/\nline".to_owned(),
                "https://example.com/ has space".to_owned(),
                format!("https://example.com/{}", "a".repeat(2040)),
            ] {
                let err = EndpointUrl::try_new(bad);
                assert!(err.as_ref().is_err_and(|e| !e.to_string().is_empty()));
            }

            let encoded = url.as_ref().ok().and_then(|u| serde_json::to_string(u).ok());
            assert_eq!(encoded.as_deref(), Some("\"https://api.example.com/v1/\""));
            assert_eq!(
                serde_json::from_str::<EndpointUrl>("\"https://api.example.com/v1/\"").ok(),
                url.ok()
            );
            assert!(serde_json::from_str::<EndpointUrl>("\"ftp://bad.example\"").is_err());
            assert!(schemars::schema_for!(EndpointUrl).as_object().is_some());
        }

        mod responses_url {
            use super::*;

            #[test]
            fn strips_trailing_slashes_and_appends_responses() {
                let plain = EndpointUrl::from_str("http://127.0.0.1:8080");
                assert_eq!(
                    plain.and_then(|u| u.responses_url()).as_ref().map(EndpointUrl::as_str),
                    Ok("http://127.0.0.1:8080/responses")
                );

                let single_slash = EndpointUrl::from_str("https://api.example.com/v1/");
                assert_eq!(
                    single_slash.and_then(|u| u.responses_url()).as_ref().map(EndpointUrl::as_str),
                    Ok("https://api.example.com/v1/responses")
                );

                let multi_slash = EndpointUrl::from_str("https://api.example.com/v1///");
                assert_eq!(
                    multi_slash.and_then(|u| u.responses_url()).as_ref().map(EndpointUrl::as_str),
                    Ok("https://api.example.com/v1/responses")
                );

                let with_query = EndpointUrl::from_str("https://api.example.com/v1?x=1&tenant=t");
                assert_eq!(
                    with_query.and_then(|u| u.responses_url()).as_ref().map(EndpointUrl::as_str),
                    Ok("https://api.example.com/v1/responses?x=1&tenant=t")
                );

                let slash_and_query = EndpointUrl::from_str("https://api.example.com/v1///?x=1");
                assert_eq!(
                    slash_and_query
                        .and_then(|u| u.responses_url())
                        .as_ref()
                        .map(EndpointUrl::as_str),
                    Ok("https://api.example.com/v1/responses?x=1")
                );

                let root_query = EndpointUrl::from_str("https://api.example.com?x=1");
                assert_eq!(
                    root_query.and_then(|u| u.responses_url()).as_ref().map(EndpointUrl::as_str),
                    Ok("https://api.example.com/responses?x=1")
                );

                let ipv6_escaped = EndpointUrl::from_str("https://[::1]:8080/v1%20a/?tenant=t");
                assert_eq!(
                    ipv6_escaped.and_then(|u| u.responses_url()).as_ref().map(EndpointUrl::as_str),
                    Ok("https://[::1]:8080/v1%20a/responses?tenant=t")
                );

                let near_limit =
                    EndpointUrl::try_new(format!("https://api.example.com/{}", "a".repeat(2020)));
                assert!(near_limit.is_ok_and(|u| u.responses_url().is_err()));
            }
        }
    }

    mod model_name {
        use super::*;

        #[test]
        fn validates_allowed_characters_and_length_bounds() {
            let trimmed = ModelName::try_new("  openai/gpt-5.4:latest_v1  ".to_owned());
            assert_eq!(trimmed.as_ref().map(ModelName::as_str), Ok("openai/gpt-5.4:latest_v1"));
            assert_eq!(
                trimmed.as_ref().map(ToString::to_string).as_deref(),
                Ok("openai/gpt-5.4:latest_v1")
            );
            assert_eq!(
                ModelName::from_str("gpt-5.4").as_ref().map(ModelName::as_str),
                Ok("gpt-5.4")
            );
            assert_eq!(
                ModelName::try_from("gpt-5.4").as_ref().map(ModelName::as_str),
                Ok("gpt-5.4")
            );
            let max = "a".repeat(128);
            assert_eq!(
                ModelName::try_new(max.clone()).as_ref().map(ModelName::as_str),
                Ok(max.as_str())
            );

            for bad in [
                String::new(),
                "   ".to_owned(),
                "a".repeat(129),
                "bad model".to_owned(),
                "bad@model".to_owned(),
            ] {
                let err = ModelName::try_new(bad);
                assert!(err.as_ref().is_err_and(|e| !e.to_string().is_empty()));
            }
            assert!(schemars::schema_for!(ModelName).as_object().is_some());
        }
    }

    mod timeout_secs {
        use super::*;

        #[test]
        fn validates_inclusive_range_1_to_600() {
            let min = TimeoutSecs::const_new::<1>();
            let max = TimeoutSecs::const_new::<600>();
            assert_eq!(min.into_inner(), 1);
            assert_eq!(max.into_inner(), 600);
            assert_eq!(min.to_string(), "1");
            assert_eq!(TimeoutSecs::from_str("60").map(TimeoutSecs::into_inner), Ok(60));
            assert_eq!(TimeoutSecs::try_from(60u16).map(TimeoutSecs::into_inner), Ok(60));
            assert_eq!(
                TimeoutSecs::try_new(DEFAULT_TIMEOUT_SECS).map(TimeoutSecs::into_inner),
                Ok(60)
            );
            assert!(TimeoutSecs::try_new(0).as_ref().is_err_and(|e| !e.to_string().is_empty()));
            assert!(TimeoutSecs::try_new(601).as_ref().is_err_and(|e| !e.to_string().is_empty()));
            assert!(TimeoutSecs::from_str("not-a-num").is_err());
            assert!(schemars::schema_for!(TimeoutSecs).as_object().is_some());
        }
    }

    mod open_responses_config {
        use super::*;

        #[test]
        fn validate_responses_endpoint_rejects_near_limit_base_url() {
            let prefix = "https://api.example.com/";
            let near_limit = format!("{prefix}{}", "a".repeat(2_044 - prefix.len()));
            let checked = EndpointUrl::try_new(near_limit)
                .ok()
                .zip(ModelName::from_str("gpt-5.4").ok())
                .map(|(url, model)| {
                    let cfg = OpenResponsesConfig::new(url, model);
                    assert!(cfg.validate_responses_endpoint().is_err());
                });
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn constructs_config_redacts_debug_and_skips_serializing_bearer_token() {
            let built = EndpointUrl::from_str("https://api.example.com/v1")
                .ok()
                .zip(ModelName::from_str("gpt-5.4").ok())
                .zip(BearerToken::from_str("sk-super-secret-token-999").ok())
                .zip(SystemInstructions::from_str("Return strict JSON.").ok())
                .map(|(((url, model), token), instructions)| {
                    let base = OpenResponsesConfig::new(url, model);
                    assert_eq!(base.timeout_secs.into_inner(), DEFAULT_TIMEOUT_SECS);
                    assert_eq!(base.bearer_token, None);
                    assert_eq!(base.instructions, None);
                    assert_eq!(
                        base.validate_responses_endpoint().as_ref().map(EndpointUrl::as_str),
                        Ok("https://api.example.com/v1/responses")
                    );

                    let without_token_debug = format!("{base:?}");
                    assert!(without_token_debug.contains("bearer_token: None"));

                    let configured = base
                        .with_bearer_token(token)
                        .ok()
                        .map(|c| {
                            c.with_timeout_secs(TimeoutSecs::const_new::<30>())
                                .with_instructions(instructions)
                        });
                    assert!(configured.is_some());
                    if let Some(configured) = configured {
                        assert_eq!(configured.timeout_secs.into_inner(), 30);
                        assert_eq!(
                            configured.base_url().as_str(),
                            "https://api.example.com/v1"
                        );
                        assert_eq!(
                            configured.bearer_token().map(BearerToken::expose_secret),
                            Some("sk-super-secret-token-999")
                        );
                        assert_eq!(
                            configured.instructions.as_ref().map(SystemInstructions::as_str),
                            Some("Return strict JSON.")
                        );

                        let debug_text = format!("{configured:?}");
                        assert!(!debug_text.contains("sk-super-secret-token-999"));
                        assert!(debug_text.contains("BearerToken(<redacted>)"));

                        // Serializing OpenResponsesConfig MUST omit bearer_token so secrets never leak.
                        let encoded = serde_json::to_string(&configured).ok();
                        assert!(encoded.as_deref().is_some_and(|s| {
                            !s.contains("sk-super-secret-token-999") && !s.contains("bearer_token")
                        }));
                        let mut expected_without_secret = configured;
                        expected_without_secret.bearer_token = None;
                        assert_eq!(
                            encoded
                                .as_deref()
                                .and_then(|s| serde_json::from_str::<OpenResponsesConfig>(s).ok()),
                            Some(expected_without_secret)
                        );
                    }

                    // Deserializing JSON containing a bearer_token still validates it into BearerToken.
                    let deserialized_with_token = serde_json::from_str::<OpenResponsesConfig>(
                        r#"{"base_url":"http://127.0.0.1:8080","model":"gpt-5.4","bearer_token":"sk-from-json"}"#,
                    );
                    assert_eq!(
                        deserialized_with_token
                            .as_ref()
                            .ok()
                            .and_then(OpenResponsesConfig::bearer_token)
                            .map(BearerToken::expose_secret),
                        Some("sk-from-json")
                    );

                    // Default timeout when omitted in JSON.
                    let minimal = serde_json::from_str::<OpenResponsesConfig>(
                        r#"{"base_url":"http://127.0.0.1:8080","model":"gpt-5.4"}"#,
                    );
                    assert_eq!(
                        minimal.as_ref().map(|cfg| cfg.timeout_secs.into_inner()).ok(),
                        Some(DEFAULT_TIMEOUT_SECS)
                    );
                    assert!(
                        serde_json::from_str::<OpenResponsesConfig>(
                            r#"{"base_url":"http://127.0.0.1:8080","model":"gpt-5.4","extra":1}"#
                        )
                        .is_err()
                    );
                    assert!(serde_json::from_str::<OpenResponsesConfig>("{}").is_err());
                    assert!(
                        serde_json::from_str::<OpenResponsesConfig>(
                            r#"{"base_url":"http://127.0.0.1:8080"}"#
                        )
                        .is_err()
                    );
                    assert!(serde_json::from_str::<ModelName>("\"gpt-5.4\"").is_ok());
                    assert!(serde_json::from_str::<ModelName>("123").is_err());
                    assert!(serde_json::from_str::<EndpointUrl>("123").is_err());
                });
            assert_eq!(built, Some(()));
        }

        #[test]
        fn rejects_bearer_token_over_non_loopback_http_and_allows_https_or_loopback() {
            use super::super::OpenResponsesConfigError;

            let err = OpenResponsesConfigError::InsecureBearerEndpoint;
            let dyn_err: &dyn core::error::Error = &err;
            assert_eq!(dyn_err.to_string(), err.to_string());
            assert!(err.to_string().contains("https://"));

            let checked = ModelName::from_str("gpt-5.4")
                .ok()
                .zip(BearerToken::from_str("sk-loopback-or-tls").ok())
                .map(|(model, token)| {
                    for allowed_url in [
                        "https://api.example.com/v1",
                        "https://10.0.0.1:8443/v1",
                        "http://localhost/v1",
                        "http://LOCALHOST:8080/v1",
                        "http://localhost.:8080/v1",
                        "http://127.0.0.1/v1",
                        "http://127.0.0.1:8080/v1",
                        "http://[::1]/v1",
                        "http://[::1]:8080/v1",
                        "http://[0:0:0:0:0:0:0:1]:8080/v1",
                    ] {
                        let url = EndpointUrl::from_str(allowed_url);
                        assert!(url.as_ref().is_ok_and(EndpointUrl::allows_bearer_token));
                        if let Ok(parsed_url) = url {
                            assert!(
                                OpenResponsesConfig::new(parsed_url, model.clone())
                                    .with_bearer_token(token.clone())
                                    .is_ok(),
                                "expected bearer token allowed for `{allowed_url}`"
                            );
                        }
                        let raw_json = serde_json::json!({
                            "base_url": allowed_url,
                            "model": "gpt-5.4",
                            "bearer_token": "sk-loopback-or-tls",
                        })
                        .to_string();
                        assert!(
                            serde_json::from_str::<OpenResponsesConfig>(&raw_json).is_ok(),
                            "expected serde allowed for `{allowed_url}`"
                        );
                    }

                    for rejected_url in [
                        "http://api.example.com/v1",
                        "http://api.example.com:8080/v1",
                        "http://10.0.0.1:8080/v1",
                        "http://127.0.0.2:8080/v1",
                        "http://localhost.evil.com/v1",
                        "http://[2001:db8::1]:8080/v1",
                    ] {
                        let url = EndpointUrl::from_str(rejected_url);
                        assert!(url.as_ref().is_ok_and(|u| !u.allows_bearer_token()));
                        if let Ok(parsed_url) = url {
                            // Plain http without bearer token remains valid.
                            let without_token =
                                OpenResponsesConfig::new(parsed_url.clone(), model.clone());
                            assert_eq!(without_token.bearer_token(), None);
                            // Attaching a bearer token MUST fail closed.
                            assert_eq!(
                                OpenResponsesConfig::new(parsed_url, model.clone())
                                    .with_bearer_token(token.clone()),
                                Err(OpenResponsesConfigError::InsecureBearerEndpoint),
                                "expected bearer token rejected for `{rejected_url}`"
                            );
                        }
                        let raw_json = serde_json::json!({
                            "base_url": rejected_url,
                            "model": "gpt-5.4",
                            "bearer_token": "sk-loopback-or-tls",
                        })
                        .to_string();
                        assert!(
                            serde_json::from_str::<OpenResponsesConfig>(&raw_json).is_err(),
                            "expected serde rejected for `{rejected_url}`"
                        );
                    }
                });
            assert_eq!(checked, Some(()));
        }
    }
}

#[cfg(test)]
mod proptests {
    use proptest::prelude::*;
    use verin::Predicate;

    use super::{
        BearerToken, EndpointUrl, HttpScheme, ModelName, OpenResponsesConfig, TimeoutSecs,
    };

    mod bearer_token {
        use super::*;

        proptest! {
            #[test]
            fn debug_redacts_bearer_token_and_inner_domain_value(
                secret in "tok-[a-zA-Z0-9]{8,24}",
            ) {
                let token = BearerToken::try_new(secret.clone());
                prop_assert!(token.is_ok());
                if let Ok(tok) = token {
                    let outer_debug = format!("{tok:?}");
                    prop_assert_eq!(outer_debug.as_str(), "BearerToken(<redacted>)");
                    prop_assert!(!outer_debug.contains(&secret));

                    let inner_debug = format!("{:?}", tok.0);
                    prop_assert_eq!(inner_debug.as_str(), "ValidBearerToken(<redacted>)");
                    prop_assert!(!inner_debug.contains(&secret));
                }
            }
        }
    }

    mod http_scheme {
        use super::*;

        mod predicate {
            use super::*;

            mod check {
                use super::*;

                proptest! {
                    #[test]
                    fn accepts_valid_http_and_https_urls(
                        https in any::<bool>(),
                        host in "[a-z0-9]{1,8}(\\.[a-z0-9]{1,8}){0,2}",
                        port in prop::option::of(1u16..=65535),
                        path in "[a-z0-9/_-]{0,24}",
                        query in prop::option::of("[a-z0-9=&_-]{1,16}"),
                    ) {
                        let scheme = if https { "https://" } else { "http://" };
                        let authority = match port {
                            Some(p) => format!("{host}:{p}"),
                            None => host,
                        };
                        let base = if path.is_empty() {
                            format!("{scheme}{authority}")
                        } else {
                            format!("{scheme}{authority}/{path}")
                        };
                        let url = match query {
                            Some(q) => format!("{base}?{q}"),
                            None => base,
                        };
                        prop_assert_eq!(HttpScheme::check(&url), Ok(()));
                    }

                    #[test]
                    fn enforces_rfc_1035_label_and_hostname_length_bounds(
                        label_len in 1usize..=80,
                        tail_len in 55usize..=63,
                        trailing_dot in any::<bool>(),
                    ) {
                        let single_label = "a".repeat(label_len);
                        let single_url = format!("https://{single_label}/v1");
                        prop_assert_eq!(HttpScheme::check(&single_url).is_ok(), label_len <= 63);
                        prop_assert_eq!(EndpointUrl::try_new(single_url).is_ok(), label_len <= 63);

                        let lbl63 = "a".repeat(63);
                        let base_host = format!("{lbl63}.{lbl63}.{lbl63}.{}", "b".repeat(tail_len));
                        let dot = if trailing_dot { "." } else { "" };
                        let total_url = format!("https://{base_host}{dot}/v1");
                        let expected_ok = base_host.len() <= 253;
                        prop_assert_eq!(HttpScheme::check(&total_url).is_ok(), expected_ok);
                        prop_assert_eq!(EndpointUrl::try_new(total_url).is_ok(), expected_ok);
                    }
                }
            }
        }
    }

    mod endpoint_url {
        use super::*;

        mod responses_url {
            use super::*;

            proptest! {
                #[test]
                fn always_ends_with_single_slash_responses(
                    https in any::<bool>(),
                    host in "[a-z0-9]{1,8}(\\.[a-z0-9]{1,8}){0,2}",
                    slashes in 0usize..=4,
                    query in prop::option::of("[a-z0-9=&_-]{1,16}"),
                ) {
                    let scheme = if https { "https://" } else { "http://" };
                    let suffix = "/".repeat(slashes);
                    let raw = match &query {
                        Some(q) => format!("{scheme}{host}/v1{suffix}?{q}"),
                        None => format!("{scheme}{host}/v1{suffix}"),
                    };
                    if let Ok(url) = EndpointUrl::try_new(raw) {
                        let computed = url.responses_url();
                        let expected = match &query {
                            Some(q) => format!("{scheme}{host}/v1/responses?{q}"),
                            None => format!("{scheme}{host}/v1/responses"),
                        };
                        prop_assert_eq!(
                            computed.as_ref().map(EndpointUrl::as_str).ok(),
                            Some(expected.as_str())
                        );
                    }
                }
            }
        }
    }

    mod model_name {
        use super::*;

        fn is_allowed_byte(byte: u8) -> bool {
            byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b':' | b'/')
        }

        proptest! {
            #[test]
            fn try_new_matches_trimmed_alphabet_and_bounds(raw in "[A-Za-z0-9._:/@ \\t-]{0,140}") {
                let trimmed = raw.trim_ascii().to_owned();
                let expected_ok = !trimmed.is_empty()
                    && trimmed.len() <= 128
                    && trimmed.bytes().all(is_allowed_byte);
                let result = ModelName::try_new(raw);
                prop_assert_eq!(result.is_ok(), expected_ok);
                if let Ok(name) = result {
                    prop_assert_eq!(name.as_str(), trimmed.as_str());
                }
            }
        }
    }

    mod timeout_secs {
        use super::*;

        proptest! {
            #[test]
            fn try_new_matches_inclusive_range(raw in any::<u16>()) {
                let expected_ok = (1..=600).contains(&raw);
                prop_assert_eq!(TimeoutSecs::try_new(raw).is_ok(), expected_ok);
            }
        }
    }

    mod open_responses_config {
        use super::*;

        proptest! {
            #[test]
            fn debug_never_exposes_non_empty_bearer_token(
                secret in "tok-[a-zA-Z0-9]{8,24}",
            ) {
                if let (Ok(url), Ok(model), Ok(token)) = (
                    EndpointUrl::try_new("https://api.example.com/v1".to_owned()),
                    ModelName::try_new("gpt-5.4".to_owned()),
                    BearerToken::try_new(secret.clone()),
                ) {
                    let cfg = OpenResponsesConfig::new(url, model).with_bearer_token(token);
                    prop_assert!(cfg.is_ok());
                    if let Ok(cfg) = cfg {
                        let rendered = format!("{cfg:?}");
                        prop_assert!(!rendered.contains(&secret));
                        prop_assert!(rendered.contains("BearerToken(<redacted>)"));
                        if let Ok(encoded) = serde_json::to_string(&cfg) {
                            prop_assert!(!encoded.contains(&secret));
                        }
                    }
                }
            }
        }
    }
}
