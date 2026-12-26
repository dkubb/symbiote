//! A threaded HTTP call that has ended keeps its response when its cancel comes later.

#![forbid(unsafe_code)]
#![expect(
    clippy::disallowed_methods,
    reason = "tests exercise real OS clocks, threads, or subprocess fixtures"
)]

use core::str::FromStr as _;
use core::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::{Duration, Instant};

use symbiote_adapter_llm::{
    BoxedSpawnedHttpRequest, ConcurrentOpenResponsesWorkerPort, EndpointUrl, HttpRequest,
    HttpResponse, HttpResponseBody, HttpStatusCode, HttpStopStatus, HttpTransport,
    HttpTransportSpawner, ModelName, OpenResponsesConfig, SpawnedHttpRequest, ThreadedHttpHandle,
    ThreadedHttpTransportSpawner, TokenCount, TransportError, TransportFailure,
};
use symbiote_context::{Context, EffectiveInput};
use symbiote_kernel::{CapabilityId, FailureKind, JobId, ROOT_SCOPE_ID};
use symbiote_petri::TransitionId;
use symbiote_runtime::{CancelSignal, DispatchedJob, ManualClock, WorkerPort, WorkerReport};

const JOB: JobId = JobId::const_new::<1>();
const LIMIT: Duration = Duration::from_secs(10);
const BODY: &str = r#"{"id":"r","object":"response","status":"completed","output":[{"id":"m","type":"message","role":"assistant","status":"completed","content":[{"type":"output_text","text":"{\"outcome\":1,\"context_delta\":[],\"expansion\":null}","annotations":[]}]}],"usage":{"input_tokens":3,"output_tokens":4,"total_tokens":7}}"#;

/// How the call says that it has ended.
#[derive(Debug, Clone)]
enum Ends {
    WithResponse(HttpResponse),
    /// The call fails, and the handle that it leaves then confirms the stop with a response.
    ThroughItsHandle(HttpResponse),
}

impl SpawnedHttpRequest for Ends {
    fn try_poll(&mut self) -> Result<Option<HttpResponse>, TransportError> {
        Ok(None)
    }

    fn cancel(&mut self) -> Result<(), TransportError> {
        Ok(())
    }

    fn poll_stop_status(&mut self) -> HttpStopStatus {
        match self {
            Self::WithResponse(_) => HttpStopStatus::Inconclusive,
            Self::ThroughItsHandle(response) => {
                HttpStopStatus::ConfirmedWithResponse(response.clone())
            }
        }
    }
}

/// Ends at once. Each thread that runs it holds a clone of `_alive` until it has ended.
#[derive(Debug, Clone)]
struct Answers {
    ends: Ends,
    _alive: Arc<()>,
}

impl HttpTransport for Answers {
    fn post_json(&mut self, _request: &HttpRequest) -> Result<HttpResponse, TransportError> {
        Err(TransportError::NoScriptedResponse)
    }

    fn post_json_with_stop_handle(
        &mut self,
        _request: &HttpRequest,
        _budget_ms: Option<u64>,
        _cancelled: Option<&AtomicBool>,
    ) -> Result<Option<HttpResponse>, TransportFailure> {
        match &self.ends {
            Ends::WithResponse(response) => Ok(Some(response.clone())),
            Ends::ThroughItsHandle(_) => Err(TransportFailure::Unconfirmed {
                error: TransportError::UnconfirmedTermination("it may still run".to_owned()),
                stop_handle: Some(BoxedSpawnedHttpRequest::new(Box::new(self.ends.clone()))),
            }),
        }
    }
}

/// When a cancel of a call that has ended is confirmed.
#[derive(Debug, Clone, Copy)]
enum Confirmed {
    AtTheFirstCancel,
    AtTheSecondCancel,
}

struct Handle {
    call: ThreadedHttpHandle,
    confirmed: Confirmed,
}

impl SpawnedHttpRequest for Handle {
    fn try_poll(&mut self) -> Result<Option<HttpResponse>, TransportError> {
        self.call.try_poll()
    }

    /// Only for a call that has ended: it waits until its handle knows that.
    fn cancel(&mut self) -> Result<(), TransportError> {
        if matches!(self.confirmed, Confirmed::AtTheSecondCancel) {
            self.confirmed = Confirmed::AtTheFirstCancel;
            return Err(TransportError::IoFailed("not yet".to_owned()));
        }
        let started = Instant::now();
        while let Err(error) = self.call.cancel() {
            if started.elapsed() > LIMIT {
                return Err(error);
            }
            std::thread::yield_now();
        }
        Ok(())
    }

    fn poll_stop_status(&mut self) -> HttpStopStatus {
        self.call.poll_stop_status()
    }
}

struct Spawner {
    threads: ThreadedHttpTransportSpawner<Answers>,
    confirmed: Confirmed,
}

impl HttpTransportSpawner for Spawner {
    type Handle = Handle;

    fn spawn_post_json(&mut self, request: &HttpRequest) -> Result<Handle, TransportError> {
        Ok(Handle { call: self.threads.spawn_post_json(request)?, confirmed: self.confirmed })
    }
}

/// The reports of a call, and the tokens that its worker counted.
type Outcome = (Vec<WorkerReport<String>>, TokenCount);

/// Return what comes of a call that ended before `after_the_end` was done with its worker.
fn outcome_after(
    ends: impl FnOnce(HttpResponse) -> Ends,
    confirmed: Confirmed,
    after_the_end: impl FnOnce(&mut dyn WorkerPort<String>, &ManualClock),
) -> Option<Outcome> {
    let body = HttpResponseBody::from_str(BODY).ok()?;
    let response = HttpResponse { status_code: HttpStatusCode::OK, body };
    let (alive, clock) = (Arc::new(()), Arc::new(ManualClock::new()));
    let transport = Answers { ends: ends(response), _alive: Arc::clone(&alive) };
    let config = OpenResponsesConfig::new(
        EndpointUrl::from_str("https://api.example.com/v1/").ok()?,
        ModelName::from_str("model").ok()?,
    );
    let threads = ThreadedHttpTransportSpawner::new(transport);
    let spawner = Spawner { threads, confirmed };
    let mut port = ConcurrentOpenResponsesWorkerPort::with_clock(
        config,
        spawner,
        Arc::clone(&clock),
        Vec::new(),
    );
    port.dispatch(DispatchedJob {
        job_id: JOB,
        scope: ROOT_SCOPE_ID,
        transition: TransitionId::const_new::<1>(),
        input: EffectiveInput::new(CapabilityId::const_new::<1>(), Context::empty()),
        deadline_epoch_ms: None,
    })
    .ok()?;
    assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: JOB }));

    let started = Instant::now();
    // One is ours, and one is in the transport of the spawner.
    while Arc::strong_count(&alive) > 2 {
        assert!(started.elapsed() < LIMIT, "the call did not end");
        std::thread::yield_now();
    }
    after_the_end(&mut port, &clock);

    let mut reports = Vec::new();
    while port.in_flight_count() > 0 {
        assert!(started.elapsed() < LIMIT, "no end was reported");
        reports.extend(port.poll_report());
    }
    reports.extend(core::iter::from_fn(|| port.poll_report()));
    Some((reports, port.total_usage().total_tokens()))
}

#[test]
fn finished_call_keeps_its_response_and_usage_when_the_cancel_comes_later() {
    let not_cancelled = outcome_after(Ends::WithResponse, Confirmed::AtTheFirstCancel, |_, _| {});
    let succeeded = not_cancelled.as_ref().is_some_and(|(reports, tokens)| {
        matches!(reports.as_slice(), [WorkerReport::Succeeded { .. }])
            && *tokens == TokenCount::const_new::<7>()
    });
    assert!(succeeded, "not cancelled: {not_cancelled:?}");
    for confirmed in [Confirmed::AtTheFirstCancel, Confirmed::AtTheSecondCancel] {
        for ends in [Ends::WithResponse, Ends::ThroughItsHandle] {
            let cancelled = outcome_after(ends, confirmed, |port, _| {
                port.send_cancel(JOB, CancelSignal::FenceRetired);
            });
            assert_eq!(cancelled, not_cancelled, "{confirmed:?}");
        }
    }
}

#[test]
fn finished_call_that_is_cancelled_after_its_time_limit_has_timed_out() {
    let outcome = outcome_after(Ends::WithResponse, Confirmed::AtTheFirstCancel, |port, clock| {
        let _ = clock.advance_millis(60 * 60 * 1_000);
        port.send_cancel(JOB, CancelSignal::FenceRetired);
    });
    let timed_out = WorkerReport::Failed { job: JOB, reason: FailureKind::TimedOut };
    assert_eq!(outcome, Some((vec![timed_out], TokenCount::ZERO)));
}
