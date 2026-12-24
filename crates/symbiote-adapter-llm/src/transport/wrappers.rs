//! Scripted fake transport and mutex-serialized shared transport wrapper.

use std::collections::VecDeque;
#[cfg(test)]
use std::sync::PoisonError;
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
#[cfg(test)]
use std::sync::mpsc;
use std::sync::{Arc, Mutex};

use symbiote_runtime::{ClockPort, MonotonicInstant, SystemClock};

use super::ports::adopt_transport_failure_stop_handle;
use super::{
    HttpRequest, HttpResponse, HttpResponseBody, HttpStatusCode, HttpTransport, TransportError,
    TransportFailure,
};
#[cfg(verus_keep_ghost)]
use crate::config::MAX_TIMEOUT_SECS;
use crate::config::TimeoutSecs;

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

pub(super) fn remaining_budget_ms<Clk: ClockPort>(
    started_at: MonotonicInstant,
    clock: &Clk,
    budget_ms: u64,
) -> u64 {
    let elapsed_ms = clock.now().saturating_duration_since(started_at);
    budget_ms.saturating_sub(elapsed_ms)
}

verin::verus! {
    pub(super) const fn shortest_http_budget_ms(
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
            out == request_timeout@ * 1_000
                || (ceiling matches Some(cap) && out == cap@ * 1_000)
                || (budget_ms matches Some(ms) && out == ms),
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
    pub(super) fn set_after_pre_lock_signal(&self, tx: mpsc::SyncSender<()>) {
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
