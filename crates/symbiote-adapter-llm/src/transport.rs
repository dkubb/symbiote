//! Injectable `OpenResponses` HTTP transport seam.
//!
//! Separates deterministic scripted testing ([`FakeHttpTransport`]) from real
//! HTTP execution ([`CurlHttpTransport`]) over [`ProcessRunner`] with zero
//! additional HTTP/TLS crate dependencies, zero credentials in process `argv`,
//! and CRLF header injection made unrepresentable by construction.

mod curl_codec;
mod ports;
mod types;
mod wrappers;

use core::fmt;
use std::io;
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
use std::sync::{Arc, mpsc};
use std::thread;

use symbiote_adapter_cli::{
    ChildEnvPolicy, LastStop, ProcessFailure, ProcessRunner, ProcessSpawner, ProgramName,
    SpawnedProcess, without_unwinding,
};
use symbiote_runtime::{ClockPort, SystemClock};

pub use self::ports::{
    BoxedSpawnedHttpRequest, HttpStopStatus, HttpTransport, HttpTransportSpawner,
    SpawnedHttpRequest,
};
pub use self::types::{
    HttpBody, HttpBodyError, HttpHeader, HttpHeaderName, HttpHeaderNameError, HttpHeaderPlainValue,
    HttpHeaderValue, HttpHeaderValueError, HttpHeaders, HttpHeadersError, HttpRequest,
    HttpResponse, HttpResponseBody, HttpResponseBodyError, HttpStatusCode, MAX_HTTP_HEADERS,
    MAX_HTTP_RESPONSE_BODY_BYTES, TransportError, TransportFailure,
};
pub use self::wrappers::{FakeHttpTransport, SharedHttpTransport};

use self::curl_codec::{
    build_curl_command_spec, clamp_cli_timeout_to_http, interpret_curl_output,
    map_curl_stop_status, map_process_error, prepare_curl_dispatch_with_clock,
};
#[cfg(test)]
use self::curl_codec::{
    build_curl_command_spec_with_limit, build_curl_stdin_config, cli_timeout_from_u16,
    curl_process_limit, curl_request_budget_ms, encode_curl_stdin_with_limit, parse_curl_stdout,
    prepare_curl_dispatch_with_clock_and_limit, validate_transport_security,
};
use self::ports::adopt_transport_failure_stop_handle;
#[cfg(test)]
use self::types::{CustomHeaderName, CustomHeaderPlainValue, MAX_HTTP_BODY_BYTES};
use self::wrappers::{remaining_budget_ms, shortest_http_budget_ms};
use crate::config::TimeoutSecs;
use crate::exchange_end::{ExchangeEnd, ExchangeStopped};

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

impl<T: HttpTransport> SharedHttpTransport<T, SystemClock> {
    /// Wrap `transport` in shared mutex ownership using [`SystemClock`] while
    /// recording its configured timeout ceiling immutably outside the
    /// execution mutex.
    #[must_use]
    pub fn new(transport: T) -> Self {
        Self::with_clock(transport, SystemClock::new())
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

fn reap_joined_http_worker(
    handle_rx: &mpsc::Receiver<thread::JoinHandle<()>>,
    exited_tx: &mpsc::SyncSender<()>,
) {
    if let Ok(worker) = handle_rx.recv() {
        let joined = worker.join();
        let _ = exited_tx.send(());
        // What a panic carries is dropped here, and that may panic as well.
        let _dropped = without_unwinding(move || drop(joined));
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

/// What is known of the call on the background thread.
///
/// A result stays here until it is given away, so a cancel or a question about the stop that
/// comes before the poll can't lose it.
enum ThreadedHttpStopState {
    Running,
    Stopped(ExchangeStopped, Option<Result<HttpResponse, TransportError>>),
    Unconfirmed { error: Option<TransportError>, stop: LastStop<BoxedSpawnedHttpRequest> },
}

impl ThreadedHttpStopState {
    fn of_end(end: ExchangeEnd) -> Self {
        match end {
            ExchangeEnd::Stopped(proof, result) => Self::Stopped(proof, result),
            ExchangeEnd::Unconfirmed(exchange) => {
                Self::Unconfirmed { error: Some(exchange.error), stop: exchange.stop_handle }
            }
        }
    }

    fn of_stop((proof, response): (ExchangeStopped, Option<HttpResponse>)) -> Self {
        Self::Stopped(proof, response.map(Ok))
    }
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
    receiver: Option<mpsc::Receiver<ExchangeEnd>>,
    state: ThreadedHttpStopState,
    exited_rx: mpsc::Receiver<()>,
    cancelled: Arc<AtomicBool>,
}

impl fmt::Debug for ThreadedHttpHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ThreadedHttpHandle")
            .field("cancelled", &self.is_cancelled())
            .field("completed", &matches!(self.state, ThreadedHttpStopState::Stopped(..)))
            .field(
                "has_unconfirmed_stop",
                &matches!(self.state, ThreadedHttpStopState::Unconfirmed { .. }),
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

    /// Take in how the call on the background thread ended. Returns `false` while it still runs.
    ///
    /// The thread sends an end for every call that returns, also for a skipped one. So if there
    /// is none, the transport panicked, and nobody knows whether its exchange still runs.
    fn absorb_end(&mut self) -> bool {
        if matches!(self.state, ThreadedHttpStopState::Running) {
            if !self.check_thread_exited() {
                return false;
            }
            let end = self.receiver.take().and_then(|rx| rx.try_recv().ok());
            self.state = ThreadedHttpStopState::of_end(end.unwrap_or(ExchangeEnd::panicked()));
        }
        true
    }

    fn poll_stop_status_with_policy(&mut self, after_cancel_exhaustion: bool) -> HttpStopStatus {
        if !self.absorb_end() {
            return HttpStopStatus::StillRunning;
        }
        if let ThreadedHttpStopState::Unconfirmed { stop: held, .. } = &mut self.state
            && let Some(stop) = held.as_mut()
        {
            let asked = if after_cancel_exhaustion {
                ExchangeStopped::by_status_after_cancel_exhaustion(stop)
            } else {
                ExchangeStopped::by_status(stop)
            };
            match asked {
                Ok(stopped) => {
                    held.drop_stopped();
                    self.state = ThreadedHttpStopState::of_stop(stopped);
                }
                Err(status) => return status,
            }
        }
        match &mut self.state {
            // The status has no place for an error. It stays for `try_poll`.
            ThreadedHttpStopState::Stopped(_, result) => {
                match result.take_if(|result| result.is_ok()) {
                    Some(Ok(response)) => HttpStopStatus::ConfirmedWithResponse(response),
                    Some(Err(_)) | None => HttpStopStatus::ConfirmedStopped,
                }
            }
            ThreadedHttpStopState::Unconfirmed { .. } | ThreadedHttpStopState::Running => {
                HttpStopStatus::Inconclusive
            }
        }
    }
}

impl SpawnedHttpRequest for ThreadedHttpHandle {
    fn try_poll(&mut self) -> Result<Option<HttpResponse>, TransportError> {
        let was_running = matches!(self.state, ThreadedHttpStopState::Running);
        let _ended = self.absorb_end();
        match &mut self.state {
            ThreadedHttpStopState::Stopped(_, result) => match result.take() {
                Some(result) => result.map(Some),
                None if was_running => Err(TransportError::IoFailed(
                    "HTTP worker thread exited without response".to_owned(),
                )),
                None => Err(TransportError::IoFailed("HTTP handle already completed".to_owned())),
            },
            ThreadedHttpStopState::Unconfirmed { error, .. } => {
                Err(error.take().unwrap_or_else(|| {
                    TransportError::UnconfirmedTermination(
                        "HTTP exchange termination remains unconfirmed".to_owned(),
                    )
                }))
            }
            ThreadedHttpStopState::Running => Ok(None),
        }
    }

    fn cancel(&mut self) -> Result<(), TransportError> {
        self.cancelled.store(true, AtomicOrdering::Release);
        if !self.absorb_end() {
            return Err(TransportError::IoFailed(
                "cooperative cancellation requested while HTTP worker thread is still executing"
                    .to_owned(),
            ));
        }
        let ThreadedHttpStopState::Unconfirmed { stop: held, .. } = &mut self.state else {
            return Ok(());
        };
        let Some(stop) = held.as_mut() else {
            return Err(TransportError::UnconfirmedTermination(
                "HTTP exchange termination remains unconfirmed without a stop handle".to_owned(),
            ));
        };
        let stopped = ExchangeStopped::by_cancel(stop)?;
        held.drop_stopped();
        self.state = ThreadedHttpStopState::of_stop(stopped);
        Ok(())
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
        let (tx, rx) = mpsc::sync_channel::<ExchangeEnd>(1);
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
                drop(tx.send(ExchangeEnd::of_call(Ok(None))));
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
            let mut end = ExchangeEnd::of_call(call_result);
            if cancelled_worker.load(AtomicOrdering::Acquire) {
                end = end.without_result();
            }
            drop(tx.send(end));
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

#[cfg(test)]
#[path = "../tests/unit/transport.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/transport.rs"]
mod proptests;
