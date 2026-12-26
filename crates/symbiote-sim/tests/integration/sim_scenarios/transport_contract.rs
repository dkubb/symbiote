//! Offline HTTP adapter contract checks: generate wire bytes alongside each HTTP call so
//! the oracle never asks the transport to serialize or interpret its own input.

#[path = "transport_contract/curl.rs"]
mod curl;
#[path = "transport_contract/workers.rs"]
mod workers;

use core::fmt::Write as _;
use core::time::Duration;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use symbiote_adapter_llm::{
    BearerToken, GeminiApiKey, HttpBody, HttpHeader, HttpHeaderName as Name,
    HttpHeaderPlainValue as Plain, HttpHeaderValue, HttpHeaders, HttpRequest, HttpResponse,
    HttpResponseBody, HttpStatusCode, TimeoutSecs, TransportError as Error,
};
use symbiote_runtime::{ClockPort, MonotonicInstant};
use symbiote_sim::SimRng;

type Check<T = ()> = Result<T, &'static str>;

fn check(ok: bool, case: &'static str) -> Check {
    if ok { Ok(()) } else { Err(case) }
}

fn fixture<E>(_: E) -> &'static str {
    "transport fixture"
}

#[derive(Clone, Default)]
struct Clock {
    elapsed: Arc<AtomicU64>,
    step: u64,
    cancel: Option<Arc<AtomicBool>>,
}

impl Clock {
    fn new(step: u64) -> Self {
        Self { step, ..Self::default() }
    }
}

impl ClockPort for Clock {
    fn now(&self) -> MonotonicInstant {
        if let Some(flag) = &self.cancel {
            flag.store(true, Ordering::Release);
        }
        MonotonicInstant::from_millis(self.elapsed.fetch_add(self.step, Ordering::Relaxed))
    }

    fn sleep(&self, duration: Duration) {
        self.elapsed
            .fetch_add(u64::try_from(duration.as_millis()).unwrap_or(u64::MAX), Ordering::Relaxed);
    }
}

struct Exchange {
    request: HttpRequest,
    config: String,
    response: HttpResponse,
    secret: String,
    elapsed: u64,
    budget: u64,
}

fn generate(seed: u64) -> Check<Exchange> {
    let mut rng = SimRng::from_u64(seed);
    let secret = format!("fake-token-{seed}");
    let nonce = rng.next_u64();
    let url = format!("https://example.org/v1/{nonce}");
    let mut headers = vec![HttpHeader::plain(
        "X-Trace".parse().map_err(fixture)?,
        format!("a\"\\{nonce}").parse().map_err(fixture)?,
    )];
    let mut config = format!("url = \"{url}\"\n");
    let implicit_content_type = rng.next_usize_below(2) == 0;
    if implicit_content_type {
        config.push_str("header = \"Content-Type: application/json\"\n");
    } else {
        headers.push(HttpHeader::plain(
            "cONTent-TYPE".parse().map_err(fixture)?,
            Plain::APPLICATION_JSON,
        ));
    }
    writeln!(config, "header = \"X-Trace: a\\\"\\\\{nonce}\"").map_err(fixture)?;
    if !implicit_content_type {
        config.push_str("header = \"cONTent-TYPE: application/json\"\n");
    }
    if rng.next_usize_below(2) == 0 {
        headers.push(HttpHeader::authorization_bearer(
            BearerToken::try_new(secret.clone()).map_err(fixture)?,
        ));
        writeln!(config, "header = \"Authorization: Bearer {secret}\"").map_err(fixture)?;
    } else {
        headers.push(HttpHeader::gemini_api_key(
            GeminiApiKey::try_new(secret.clone()).map_err(fixture)?,
        ));
        writeln!(config, "header = \"x-goog-api-key: {secret}\"").map_err(fixture)?;
    }
    let body = format!("{{\r\n\t\"x\":\"🦀\\\\{nonce}\"}}");
    writeln!(config, "data-raw = \"{{\\r\\n\\t\\\"x\\\":\\\"🦀\\\\\\\\{nonce}\\\"}}\"")
        .map_err(fixture)?;
    Ok(Exchange {
        request: HttpRequest {
            url: url.parse().map_err(fixture)?,
            body: HttpBody::try_new(body).map_err(fixture)?,
            headers: HttpHeaders::try_new(headers).map_err(fixture)?,
            timeout_secs: TimeoutSecs::const_new::<7>(),
        },
        config,
        response: HttpResponse {
            status_code: HttpStatusCode::OK,
            body: HttpResponseBody::try_new(format!("line\n{nonce}\n")).map_err(fixture)?,
        },
        secret,
        elapsed: 1 + rng.next_u64() % 499,
        budget: 500 + rng.next_u64() % 2_500,
    })
}

fn hash(value: &impl Hash) -> u64 {
    let mut hasher = DefaultHasher::new();
    value.hash(&mut hasher);
    hasher.finish()
}

fn text_contract<T: Ord + Hash + core::fmt::Display + Clone + core::str::FromStr>(
    value: &T,
    text: &str,
    other: &str,
) -> Check {
    let parsed = format!(" {text}\t").parse::<T>().map_err(fixture)?;
    let next = other.parse::<T>().map_err(fixture)?;
    let order = text.cmp(other);
    check(
        value.clone() == parsed
            && value.to_string() == text
            && hash(value) == hash(&parsed)
            && value.cmp(&next) == order
            && next.partial_cmp(value) == Some(order.reverse())
            && (*value == next) == order.is_eq(),
        "header text, order and hash",
    )
}

fn redacted(debug: &str, secret: &str) -> Check {
    check(debug.contains("<redacted>") && !debug.contains(secret), "credential debug")
}

fn headers(x: &Exchange) -> Check {
    for (name, text) in [
        (Name::CONTENT_TYPE, "Content-Type"),
        (Name::AUTHORIZATION, "Authorization"),
        (Name::X_GOOG_API_KEY, "x-goog-api-key"),
    ] {
        text_contract(&name, text, "X-Other")?;
        text_contract(&name, text, text)?;
        check(
            name.as_str() == text && format!("{name:?}") == format!("HttpHeaderName({text:?})"),
            "name representation",
        )?;
    }
    for other in ["a", "application/json", "z"] {
        text_contract(&Plain::APPLICATION_JSON, "application/json", other)?;
    }
    for invalid in ["", " ", "a:b", "a b", "é", &"x".repeat(129)] {
        let err = Name::try_new(invalid).err().ok_or("invalid name accepted")?;
        check(!err.to_string().is_empty(), "name diagnostic")?;
    }
    for invalid in ["", " ", "a\nb", "a\rb", "a\0b", &"x".repeat(4097)] {
        let err = Plain::try_new(invalid).err().ok_or("invalid value accepted")?;
        check(!err.to_string().is_empty(), "value diagnostic")?;
    }
    for raw in ["_", "A-0_b", &"x".repeat(128)] {
        check(Name::try_new(raw).map_err(fixture)?.as_str() == raw, "name bounds")?;
    }
    for raw in ["x", &"x".repeat(4096)] {
        let v = Plain::try_new(raw).map_err(fixture)?;
        check(
            v.as_str() == raw && format!("{v:?}") == format!("HttpHeaderPlainValue({raw:?})"),
            "value bounds",
        )?;
    }
    let json = HttpHeader::content_type_json();
    let full = vec![json.clone(); 64];
    let list = HttpHeaders::try_new(full.clone()).map_err(fixture)?;
    let err = HttpHeaders::try_new(vec![json.clone(); 65]).err().ok_or("65 headers accepted")?;
    check(
        list.clone().as_slice() == full
            && HttpHeaders::default().is_empty()
            && err.clone() == err
            && err.to_string() == "HTTP header count 65 exceeds maximum 64",
        "header count",
    )?;
    let token = BearerToken::try_new(x.secret.clone()).map_err(fixture)?;
    let key = GeminiApiKey::try_new(x.secret.clone()).map_err(fixture)?;
    let bearer =
        HttpHeader { name: Name::AUTHORIZATION, value: HttpHeaderValue::Bearer(token.clone()) };
    let api =
        HttpHeader { name: Name::X_GOOG_API_KEY, value: HttpHeaderValue::ApiKey(key.clone()) };
    check(
        json == HttpHeader::plain(Name::CONTENT_TYPE, Plain::APPLICATION_JSON)
            && *HttpHeaders::for_json_request(None) == [json.clone()]
            && *HttpHeaders::for_gemini_json_request(None) == [json.clone()]
            && *HttpHeaders::for_json_request(Some(token)) == [json.clone(), bearer.clone()]
            && *HttpHeaders::for_gemini_json_request(Some(key)) == [json, api.clone()],
        "JSON headers",
    )?;
    for header in [bearer, api] {
        redacted(&format!("{:?}", header.value), &x.secret)?;
    }
    redacted(&format!("{:?}", x.request), &x.secret)?;
    check(
        format!("{:?}", x.request.headers).contains("X-Trace")
            && format!("{:?}", x.request).contains("X-Trace"),
        "public header",
    )
}

fn diagnostics() -> Check {
    for (error, message) in [
        (Error::TimedOut("limit".into()), "HTTP request timed out: limit"),
        (Error::IoFailed("pipe".into()), "HTTP transport I/O failed: pipe"),
        (Error::InvalidResponse("status".into()), "invalid HTTP transport response: status"),
        (
            Error::UnconfirmedTermination("busy".into()),
            "unconfirmed HTTP transport termination: busy",
        ),
        (
            Error::InsecureAuthorizationEndpoint,
            "refusing to send authorization credentials over plaintext http:// to a non-loopback host",
        ),
        (Error::NoScriptedResponse, "no scripted HTTP response remaining"),
        (
            Error::RequestBodyTooLarge { actual: 9, max: 8 },
            "encoded HTTP request stdin (9 bytes) exceeds maximum 8 bytes",
        ),
    ] {
        check(error.to_string() == message, "transport diagnostic")?;
    }
    Ok(())
}

fn script(seed: u64) -> Check {
    let x = generate(seed)?;
    diagnostics()?;
    headers(&x)?;
    curl::run(&x, seed)?;
    workers::run(&x, seed)
}

#[test]
fn transport_contract_seeded_suite() {
    for seed in 0..32 {
        let result = script(seed);
        assert!(result.is_ok(), "seed={seed} case=script {result:?}");
    }
}

#[test]
fn transport_contract_rejects_wrong_header_text_and_disclosed_secret() {
    assert!(
        text_contract(&Name::AUTHORIZATION, "AuthorizationX", "z").is_err(),
        "seed=1 case=name"
    );
    assert!(redacted("<redacted> fake-token-1", "fake-token-1").is_err(), "seed=1 case=leak");
    assert!(redacted("", "fake-token-1").is_err(), "seed=1 case=missing marker");
}

/// Check one HTTP transport contract seed for the seed-window sweep.
#[cfg(all(feature = "adapters", feature = "file-store", unix))]
pub(crate) fn check_seed(seed: u64) -> Check {
    script(seed)
}
