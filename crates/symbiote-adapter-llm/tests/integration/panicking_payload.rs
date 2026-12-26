//! A response isn't lost when a panic after it carries something that panics too.

#![forbid(unsafe_code)]
#![expect(
    clippy::disallowed_methods,
    reason = "tests exercise real OS clocks, threads, or subprocess fixtures"
)]

use core::str::FromStr as _;
use std::panic::resume_unwind;
use std::thread::ThreadId;
use std::time::{Duration, Instant};

use symbiote_adapter_llm::{
    EndpointUrl, HttpBody, HttpHeaders, HttpRequest, HttpResponse, HttpResponseBody,
    HttpStatusCode, HttpTransport, HttpTransportSpawner as _, SpawnedHttpRequest as _,
    ThreadedHttpTransportSpawner, TimeoutSecs, TransportError,
};

const LIMIT: Duration = Duration::from_secs(10);

/// Panics when it is dropped, also as what another panic carries.
struct PanicsWhenDropped;

impl Drop for PanicsWhenDropped {
    fn drop(&mut self) {
        resume_unwind(Box::new("planted panic of a payload"));
    }
}

/// Gives an answer. In the thread of the call its destructor then panics with such a payload.
#[derive(Clone)]
struct PanicsAfterItsResponse(ThreadId);

impl Drop for PanicsAfterItsResponse {
    fn drop(&mut self) {
        if std::thread::current().id() != self.0 {
            resume_unwind(Box::new(PanicsWhenDropped));
        }
    }
}

impl HttpTransport for PanicsAfterItsResponse {
    fn post_json(&mut self, _: &HttpRequest) -> Result<HttpResponse, TransportError> {
        let body = HttpResponseBody::from_str("{}");
        body.map(|body| HttpResponse { status_code: HttpStatusCode::OK, body })
            .map_err(|_| TransportError::NoScriptedResponse)
    }
}

fn request() -> Option<HttpRequest> {
    Some(HttpRequest {
        url: EndpointUrl::from_str("https://api.example.com/v1/").ok()?,
        headers: HttpHeaders::try_new(Vec::new()).ok()?,
        body: HttpBody::from_str("{}").ok()?,
        timeout_secs: TimeoutSecs::const_new::<30>(),
    })
}

#[test]
fn response_is_given_though_the_payload_of_a_later_panic_panics() {
    let checked = (|| -> Option<()> {
        let transport = PanicsAfterItsResponse(std::thread::current().id());
        let mut spawner = ThreadedHttpTransportSpawner::new(transport);
        let mut handle = spawner.spawn_post_json(&request()?).ok()?;
        let started = Instant::now();
        let response = loop {
            assert!(started.elapsed() < LIMIT, "the call never ends for its handle");
            match handle.try_poll() {
                Ok(Some(response)) => break response,
                polled => assert_eq!(polled, Ok(None)),
            }
            std::thread::sleep(Duration::from_millis(1));
        };
        assert_eq!(response.status_code, HttpStatusCode::OK);
        Some(())
    })();
    assert_eq!(checked, Some(()));
}
