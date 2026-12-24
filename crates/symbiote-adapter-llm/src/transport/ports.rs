//! Injectable synchronous and non-blocking HTTP transport port traits and type-erased handles.

use core::fmt;
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};

#[cfg(doc)]
use symbiote_adapter_cli::ProcessRunner;
use symbiote_adapter_cli::{FailedTries, LastStop, Orphan};

#[cfg(doc)]
use super::{CurlHttpTransport, CurlSpawnedRequest, FakeHttpTransport};
use super::{HttpRequest, HttpResponse, TransportError, TransportFailure};
use crate::config::TimeoutSecs;
use crate::exchange_end::ExchangeStopped;

impl Orphan for BoxedSpawnedHttpRequest {
    fn try_confirm_stopped(&mut self, failed: FailedTries) -> bool {
        let _tried = self.cancel();
        let asked = match failed {
            FailedTries::Few => ExchangeStopped::by_status(self),
            FailedTries::Many => ExchangeStopped::by_status_after_cancel_exhaustion(self),
        };
        asked.is_ok()
    }
}

pub(super) fn adopt_transport_failure_stop_handle(failure: TransportFailure) -> TransportError {
    match failure {
        TransportFailure::Terminal(error) => error,
        TransportFailure::Unconfirmed { error, stop_handle } => {
            drop(LastStop::new(stop_handle));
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
    /// `Ok` means that nothing of the exchange is left running, not only that it was asked to
    /// stop. From then on [`Self::poll_stop_status`] must confirm the stop: if the two disagree
    /// for a handle that came with a failed call, the status decides and the `Job` stays held.
    ///
    /// # Errors
    ///
    /// Returns [`TransportError`] if terminating or aborting the active
    /// exchange fails unexpectedly.
    fn cancel(&mut self) -> Result<(), TransportError>;

    /// Non-destructively probe whether this handle's underlying exchange has
    /// confirmed termination, without issuing additional cancellation attempts.
    ///
    /// The default only asks [`Self::try_poll`], so it can confirm a stop only with a response. A
    /// cancelled exchange has none. So an implementation that keeps the default can't confirm
    /// a stop after a cancel, and a `Job` that waits for that status stays held.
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
