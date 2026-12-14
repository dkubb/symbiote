//! Anti-Corruption Layer and `WorkerPort` implementation for `OpenResponses` `/responses`.

use std::collections::{BTreeMap, VecDeque};

use symbiote_adapter_cli::{
    PromptText, ResponseSchemaProfile, parse_provider_response, render_job_prompt_for_profile,
};
use symbiote_atlas::PatternId;
use symbiote_kernel::{FailureKind, JobId};
use symbiote_runtime::{
    ClockPort, DispatchedJob, EpochMillis, JobDeadlineTarget, MonotonicInstant, SessionBinding,
    SystemClock, WorkerError, WorkerJobOwnership, WorkerPort, WorkerReport, WorkerRetentionState,
    WorkerSessionError, WorkerSessionSlot,
};

use crate::config::{OpenResponsesConfig, TimeoutSecs};
use crate::gateway::{
    GatewayError, ResponsesResponseDto, build_responses_request, extract_output_text,
};
use crate::transport::{
    BoxedSpawnedHttpRequest, HttpBody, HttpHeaders, HttpRequest, HttpResponse, HttpStopStatus,
    HttpTransport, HttpTransportSpawner, SpawnedHttpRequest, ThreadedHttpTransportSpawner,
    TransportError, TransportFailure,
};

fn build_open_responses_http_request(
    config: &OpenResponsesConfig,
    catalog_ids: &[PatternId],
    job: &DispatchedJob<String>,
) -> Result<HttpRequest, FailureKind> {
    let Ok(prompt) = PromptText::try_new(render_job_prompt_for_profile(
        job,
        catalog_ids,
        ResponseSchemaProfile::OpenAiStrict,
    )) else {
        return Err(FailureKind::ValidationRejected);
    };
    let Ok(url) = config.base_url().responses_url() else {
        return Err(FailureKind::CapabilityError);
    };
    let request_dto = build_responses_request(config, &prompt);
    let Ok(body) = HttpBody::try_new(request_dto.to_json_value().to_string()) else {
        return Err(FailureKind::ValidationRejected);
    };
    let headers = HttpHeaders::for_json_request(config.bearer_token().cloned());
    Ok(HttpRequest { url, headers, body, timeout_secs: config.timeout_secs })
}

const fn map_transport_error(error: &TransportError) -> FailureKind {
    match error {
        TransportError::TimedOut(_) => FailureKind::TimedOut,
        TransportError::InsecureAuthorizationEndpoint
        | TransportError::RequestBodyTooLarge { .. } => FailureKind::ValidationRejected,
        TransportError::IoFailed(_)
        | TransportError::UnconfirmedTermination(_)
        | TransportError::InvalidResponse(_)
        | TransportError::NoScriptedResponse => FailureKind::CapabilityError,
    }
}

fn translate_http_response(job_id: JobId, response: &HttpResponse) -> WorkerReport<String> {
    if response.status_code.is_timeout() {
        return WorkerReport::Failed { job: job_id, reason: FailureKind::TimedOut };
    }
    if !response.status_code.is_success() {
        return WorkerReport::Failed { job: job_id, reason: FailureKind::CapabilityError };
    }

    let Ok(response_dto) = serde_json::from_str::<ResponsesResponseDto>(&response.body) else {
        return WorkerReport::Failed { job: job_id, reason: FailureKind::ValidationRejected };
    };

    let output_text = match extract_output_text(&response_dto) {
        Ok(text) => text,
        Err(GatewayError::ApiError { .. } | GatewayError::IncompleteStatus(_)) => {
            return WorkerReport::Failed { job: job_id, reason: FailureKind::CapabilityError };
        }
        Err(
            GatewayError::Refusal(_)
            | GatewayError::MissingOutputText
            | GatewayError::UnexpectedMessageRole(_)
            | GatewayError::IncompleteMessageStatus(_),
        ) => {
            return WorkerReport::Failed { job: job_id, reason: FailureKind::ValidationRejected };
        }
    };

    match parse_provider_response(&output_text) {
        Ok(parsed) => WorkerReport::Succeeded {
            job: job_id,
            outcome: parsed.outcome,
            context_delta: parsed.context_delta.items().to_vec(),
            expansion: parsed.expansion,
        },
        Err(_) => WorkerReport::Failed { job: job_id, reason: FailureKind::ValidationRejected },
    }
}

fn effective_http_timeout(
    config_timeout: TimeoutSecs,
    transport_cap: Option<TimeoutSecs>,
) -> TimeoutSecs {
    match transport_cap {
        Some(cap) if cap < config_timeout => cap,
        _ => config_timeout,
    }
}

fn http_timeout_ms(timeout: TimeoutSecs) -> u64 {
    u64::from(timeout.into_inner()) * 1_000
}

fn http_timeout_secs_for_remaining_ms(remaining_ms: u64, ceiling: TimeoutSecs) -> TimeoutSecs {
    let ceiling_secs = ceiling.into_inner();
    let ceil_secs_u64 = remaining_ms.saturating_add(999) / 1_000;
    let clamped = u16::try_from(ceil_secs_u64).unwrap_or(ceiling_secs).clamp(1, ceiling_secs);
    TimeoutSecs::try_new(clamped).unwrap_or(ceiling)
}

struct UnconfirmedHttpSlot(Option<BoxedSpawnedHttpRequest>);

impl core::fmt::Debug for UnconfirmedHttpSlot {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_tuple("UnconfirmedHttpSlot").field(&self.0.is_some()).finish()
    }
}

fn split_transport_failure(
    failure: TransportFailure,
) -> Result<TransportError, (TransportError, Option<BoxedSpawnedHttpRequest>)> {
    match failure {
        TransportFailure::Unconfirmed { error, stop_handle } => Err((error, stop_handle)),
        TransportFailure::Terminal(err @ TransportError::UnconfirmedTermination(_)) => {
            Err((err, None))
        }
        TransportFailure::Terminal(err) => Ok(err),
    }
}

#[derive(Debug)]
struct UnconfirmedHttpStop {
    handle: UnconfirmedHttpSlot,
    reason: FailureKind,
}

impl UnconfirmedHttpStop {
    fn poll_confirmed(&mut self, job_id: JobId) -> Option<WorkerReport<String>> {
        let handle = self.handle.0.as_mut()?;
        match handle.poll_stop_status() {
            HttpStopStatus::ConfirmedStopped | HttpStopStatus::ConfirmedWithResponse(_) => {
                Some(WorkerReport::Failed { job: job_id, reason: self.reason })
            }
            HttpStopStatus::StillRunning | HttpStopStatus::Inconclusive => None,
        }
    }
}

#[derive(Debug)]
struct PendingHttpJob {
    job: DispatchedJob<String>,
    cancelled: bool,
}

/// [`WorkerPort`] adapter executing atomic `Job`s over an `OpenResponses` `/responses` endpoint.
///
/// Defers HTTP execution until [`WorkerPort::poll_report`] drains the queued
/// `Started` report so pre-execution [`WorkerPort::send_cancel`] calls emit
/// `CancelAcknowledged` and `Failed(Cancelled)` without sending any HTTP request.
#[derive(Debug)]
pub struct OpenResponsesWorkerPort<T, C = SystemClock> {
    config: OpenResponsesConfig,
    transport: T,
    clock: C,
    catalog_ids: Vec<PatternId>,
    session: WorkerSessionSlot,
    pending: VecDeque<PendingHttpJob>,
    unconfirmed_stops: BTreeMap<JobId, UnconfirmedHttpStop>,
    reports: VecDeque<WorkerReport<String>>,
    unacked_report: Option<WorkerReport<String>>,
}

impl<T> OpenResponsesWorkerPort<T, SystemClock> {
    /// Construct an [`OpenResponsesWorkerPort`] with validated config, transport, and catalog IDs.
    #[must_use]
    pub const fn new(
        config: OpenResponsesConfig,
        transport: T,
        catalog_ids: Vec<PatternId>,
    ) -> Self {
        Self::with_clock(config, transport, SystemClock::new(), catalog_ids)
    }
}

impl<T, C> OpenResponsesWorkerPort<T, C> {
    /// Construct an [`OpenResponsesWorkerPort`] with an explicit [`ClockPort`]
    /// driving durable and per-job execution deadlines.
    #[must_use]
    pub const fn with_clock(
        config: OpenResponsesConfig,
        transport: T,
        clock: C,
        catalog_ids: Vec<PatternId>,
    ) -> Self {
        Self {
            config,
            transport,
            clock,
            catalog_ids,
            session: WorkerSessionSlot::new(),
            pending: VecDeque::new(),
            unconfirmed_stops: BTreeMap::new(),
            reports: VecDeque::new(),
            unacked_report: None,
        }
    }

    /// Borrow the active [`ClockPort`].
    #[inline]
    #[must_use]
    pub const fn clock(&self) -> &C {
        &self.clock
    }

    /// Borrow the active [`OpenResponsesConfig`].
    #[inline]
    #[must_use]
    pub const fn config(&self) -> &OpenResponsesConfig {
        &self.config
    }

    /// Borrow the injected [`HttpTransport`].
    #[inline]
    #[must_use]
    pub const fn transport(&self) -> &T {
        &self.transport
    }

    /// Mutably borrow the injected [`HttpTransport`].
    #[inline]
    #[must_use]
    pub const fn transport_mut(&mut self) -> &mut T {
        &mut self.transport
    }

    /// Return the registered `PatternId` list advertised in rendered instructions.
    #[inline]
    #[must_use]
    pub fn catalog_ids(&self) -> &[PatternId] {
        &self.catalog_ids
    }

    /// Replace the advertised `PatternId` list included in subsequent requests.
    pub fn set_catalog_ids(&mut self, catalog_ids: Vec<PatternId>) {
        self.catalog_ids = catalog_ids;
    }

    /// Return the number of dispatched `Job`s still waiting to execute.
    #[inline]
    #[must_use]
    pub fn pending_count(&self) -> usize {
        self.pending.len()
    }
}

impl<T: HttpTransport, C: ClockPort> OpenResponsesWorkerPort<T, C> {
    fn execute_job(&mut self, job: &DispatchedJob<String>) -> Option<WorkerReport<String>> {
        let mut request =
            match build_open_responses_http_request(&self.config, &self.catalog_ids, job) {
                Ok(req) => req,
                Err(reason) => return Some(WorkerReport::Failed { job: job.job_id, reason }),
            };

        let effective_timeout =
            effective_http_timeout(self.config.timeout_secs, self.transport.max_timeout_secs());
        let start_mono = self.clock.now();
        let (budget_ms, live_deadline) = if let Some(deadline_epoch) = job.deadline_epoch_ms {
            let now_epoch = self.clock.now_epoch_millis();
            if now_epoch.has_reached(deadline_epoch) {
                return Some(WorkerReport::Failed {
                    job: job.job_id,
                    reason: FailureKind::TimedOut,
                });
            }
            let remaining_ms = deadline_epoch
                .as_millis()
                .saturating_sub(now_epoch.as_millis())
                .min(http_timeout_ms(effective_timeout));
            request.timeout_secs =
                http_timeout_secs_for_remaining_ms(remaining_ms, effective_timeout);
            let live_deadline = start_mono.saturating_add_millis(remaining_ms);
            (Some(remaining_ms), live_deadline)
        } else {
            request.timeout_secs = effective_timeout;
            (None, start_mono.saturating_add_millis(http_timeout_ms(effective_timeout)))
        };

        let response = self.transport.post_json_with_stop_handle(&request, budget_ms, None);
        let response = match response {
            Ok(Some(resp)) => resp,
            Ok(None) => {
                return Some(WorkerReport::Failed {
                    job: job.job_id,
                    reason: FailureKind::CapabilityError,
                });
            }
            Err(failure) => match split_transport_failure(failure) {
                Err((err, unconfirmed_stop)) => {
                    let expired = self.clock.now().has_reached(live_deadline)
                        || job.deadline_epoch_ms.is_some_and(|deadline| {
                            self.clock.now_epoch_millis().has_reached(deadline)
                        });
                    let reason =
                        if expired { FailureKind::TimedOut } else { map_transport_error(&err) };
                    drop(self.unconfirmed_stops.insert(
                        job.job_id,
                        UnconfirmedHttpStop {
                            handle: UnconfirmedHttpSlot(unconfirmed_stop),
                            reason,
                        },
                    ));
                    return None;
                }
                Ok(err) => {
                    return Some(WorkerReport::Failed {
                        job: job.job_id,
                        reason: map_transport_error(&err),
                    });
                }
            },
        };

        let expired_after_call = self.clock.now().has_reached(live_deadline)
            || job
                .deadline_epoch_ms
                .is_some_and(|deadline| self.clock.now_epoch_millis().has_reached(deadline));
        if expired_after_call {
            return Some(WorkerReport::Failed { job: job.job_id, reason: FailureKind::TimedOut });
        }

        Some(translate_http_response(job.job_id, &response))
    }

    fn poll_unconfirmed_stops(&mut self) -> Option<WorkerReport<String>> {
        let mut confirmed: Option<(JobId, WorkerReport<String>)> = None;
        for (&job_id, stop) in &mut self.unconfirmed_stops {
            if let Some(report) = stop.poll_confirmed(job_id) {
                confirmed = Some((job_id, report));
                break;
            }
        }
        let (job_id, report) = confirmed?;
        drop(self.unconfirmed_stops.remove(&job_id));
        Some(report)
    }
}

impl<T: HttpTransport, C: ClockPort> WorkerPort<String> for OpenResponsesWorkerPort<T, C> {
    fn dispatch(&mut self, job: DispatchedJob<String>) -> Result<(), WorkerError> {
        self.reports.push_back(WorkerReport::Started { job: job.job_id });
        self.pending.push_back(PendingHttpJob { job, cancelled: false });
        Ok(())
    }

    fn send_cancel(&mut self, job: JobId) {
        for entry in &mut self.pending {
            if entry.job.job_id == job {
                entry.cancelled = true;
            }
        }
    }

    fn poll_report(&mut self) -> Option<WorkerReport<String>> {
        if let Some(report) = self.unacked_report.take() {
            return Some(report);
        }
        if let Some(report) = self.reports.pop_front() {
            return Some(report);
        }
        if let Some(report) = self.poll_unconfirmed_stops() {
            return Some(report);
        }

        let entry = self.pending.pop_front()?;
        if entry.cancelled {
            self.reports.push_back(WorkerReport::Failed {
                job: entry.job.job_id,
                reason: FailureKind::Cancelled,
            });
            return Some(WorkerReport::CancelAcknowledged { job: entry.job.job_id });
        }

        self.execute_job(&entry.job)
    }

    fn poll_durable_report(&mut self) -> Option<WorkerReport<String>> {
        if let Some(report) = self.unacked_report.as_ref() {
            return Some(report.clone());
        }
        let next = self.poll_report()?;
        self.unacked_report = Some(next.clone());
        Some(next)
    }

    fn acknowledge_report(&mut self, job: JobId) {
        if self.unacked_report.as_ref().is_some_and(|report| report.job_id() == job) {
            self.unacked_report = None;
        }
    }

    fn unacknowledged_report(&self) -> Option<WorkerReport<String>> {
        self.unacked_report.clone()
    }

    fn job_ownership(&self, job: JobId) -> WorkerJobOwnership {
        if self.unacked_report.as_ref().is_some_and(|report| report.job_id() == job)
            || self.reports.iter().any(|report| report.job_id() == job)
            || self.pending.iter().any(|entry| entry.job.job_id == job)
            || self.unconfirmed_stops.contains_key(&job)
        {
            WorkerJobOwnership::Owned
        } else {
            WorkerJobOwnership::Unknown
        }
    }

    fn session_binding(&self) -> Option<SessionBinding> {
        self.session.binding()
    }

    fn retention_state(&self) -> WorkerRetentionState {
        if self.unacked_report.is_some()
            || !self.reports.is_empty()
            || !self.pending.is_empty()
            || !self.unconfirmed_stops.is_empty()
        {
            WorkerRetentionState::RetainingWork
        } else {
            WorkerRetentionState::Clean
        }
    }

    fn bind_session(&mut self, binding: SessionBinding) -> Result<(), WorkerSessionError> {
        let retention = self.retention_state();
        self.session.bind_or_verify_with_state(binding, retention)
    }

    fn next_job_deadline(&self, _target: JobDeadlineTarget) -> Option<EpochMillis> {
        let effective =
            effective_http_timeout(self.config.timeout_secs, self.transport.max_timeout_secs());
        Some(self.clock.now_epoch_millis().saturating_add_millis(http_timeout_ms(effective)))
    }

    fn current_epoch_millis(&self) -> Option<EpochMillis> {
        Some(self.clock.now_epoch_millis())
    }
}

const MAX_STOPPING_CANCEL_ATTEMPTS: u16 = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HttpStopReason {
    Cancelled,
    TimedOut,
    PollFailure(FailureKind),
}

impl HttpStopReason {
    const fn into_confirmed_completion(self, job_id: JobId) -> CompletedHttpJob {
        match self {
            Self::Cancelled => CompletedHttpJob {
                report: WorkerReport::CancelAcknowledged { job: job_id },
                follow_up: Some(WorkerReport::Failed {
                    job: job_id,
                    reason: FailureKind::Cancelled,
                }),
            },
            Self::TimedOut => CompletedHttpJob {
                report: WorkerReport::Failed { job: job_id, reason: FailureKind::TimedOut },
                follow_up: None,
            },
            Self::PollFailure(failure_reason) => CompletedHttpJob {
                report: WorkerReport::Failed { job: job_id, reason: failure_reason },
                follow_up: None,
            },
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LiveExchangeState {
    Running,
    Stopping { reason: HttpStopReason, attempts_remaining: u16 },
    UnconfirmedStop { reason: HttpStopReason },
}

#[derive(Debug)]
struct CompletedHttpJob {
    report: WorkerReport<String>,
    follow_up: Option<WorkerReport<String>>,
}

#[derive(Debug)]
struct LiveExchange<H> {
    handle: H,
    state: LiveExchangeState,
    deadline: MonotonicInstant,
    deadline_epoch_ms: Option<EpochMillis>,
}

impl<H: SpawnedHttpRequest> LiveExchange<H> {
    fn is_expired<C: ClockPort>(
        deadline: MonotonicInstant,
        deadline_epoch_ms: Option<EpochMillis>,
        clock: &C,
    ) -> bool {
        clock.now().has_reached(deadline)
            || deadline_epoch_ms
                .is_some_and(|epoch_deadline| clock.now_epoch_millis().has_reached(epoch_deadline))
    }

    fn poll_step<C: ClockPort>(&mut self, job_id: JobId, clock: &C) -> Option<CompletedHttpJob> {
        match self.state {
            LiveExchangeState::Running => self.poll_running(job_id, clock),
            LiveExchangeState::Stopping { .. } => self.poll_stopping(job_id, clock),
            LiveExchangeState::UnconfirmedStop { .. } => self.poll_unconfirmed_stop(job_id, clock),
        }
    }

    fn poll_running<C: ClockPort>(&mut self, job_id: JobId, clock: &C) -> Option<CompletedHttpJob> {
        if Self::is_expired(self.deadline, self.deadline_epoch_ms, clock) {
            if self.handle.cancel().is_ok() {
                return Some(HttpStopReason::TimedOut.into_confirmed_completion(job_id));
            }
            self.state = LiveExchangeState::Stopping {
                reason: HttpStopReason::TimedOut,
                attempts_remaining: MAX_STOPPING_CANCEL_ATTEMPTS,
            };
            return None;
        }

        match self.handle.try_poll() {
            Ok(Some(response)) => {
                if Self::is_expired(self.deadline, self.deadline_epoch_ms, clock) {
                    return Some(HttpStopReason::TimedOut.into_confirmed_completion(job_id));
                }
                Some(CompletedHttpJob {
                    report: translate_http_response(job_id, &response),
                    follow_up: None,
                })
            }
            Ok(None) => None,
            Err(err) => {
                let reason = map_transport_error(&err);
                if self.handle.cancel().is_ok() {
                    Some(CompletedHttpJob {
                        report: WorkerReport::Failed { job: job_id, reason },
                        follow_up: None,
                    })
                } else {
                    let stop_reason = if reason == FailureKind::TimedOut {
                        HttpStopReason::TimedOut
                    } else {
                        HttpStopReason::PollFailure(reason)
                    };
                    self.state = LiveExchangeState::Stopping {
                        reason: stop_reason,
                        attempts_remaining: MAX_STOPPING_CANCEL_ATTEMPTS,
                    };
                    None
                }
            }
        }
    }

    fn poll_stopping<C: ClockPort>(
        &mut self,
        job_id: JobId,
        clock: &C,
    ) -> Option<CompletedHttpJob> {
        let LiveExchangeState::Stopping { reason, attempts_remaining } = &mut self.state else {
            return None;
        };

        if self.handle.cancel().is_ok() {
            return Some(Self::complete_after_confirmed_stop(
                job_id,
                *reason,
                clock,
                self.deadline,
                self.deadline_epoch_ms,
            ));
        }

        match self.handle.poll_stop_status() {
            HttpStopStatus::ConfirmedWithResponse(response) => {
                return Some(Self::complete_after_confirmed_exit(
                    job_id,
                    *reason,
                    &response,
                    clock,
                    self.deadline,
                    self.deadline_epoch_ms,
                ));
            }
            HttpStopStatus::ConfirmedStopped => {
                return Some(Self::complete_after_confirmed_stop(
                    job_id,
                    *reason,
                    clock,
                    self.deadline,
                    self.deadline_epoch_ms,
                ));
            }
            HttpStopStatus::StillRunning | HttpStopStatus::Inconclusive => {}
        }

        *attempts_remaining = attempts_remaining.saturating_sub(1);
        if *attempts_remaining == 0 {
            let parked_reason = *reason;
            self.state = LiveExchangeState::UnconfirmedStop { reason: parked_reason };
        }
        None
    }

    fn poll_unconfirmed_stop<C: ClockPort>(
        &mut self,
        job_id: JobId,
        clock: &C,
    ) -> Option<CompletedHttpJob> {
        let LiveExchangeState::UnconfirmedStop { reason } = self.state else {
            return None;
        };

        match self.handle.poll_stop_status() {
            HttpStopStatus::ConfirmedWithResponse(response) => {
                Some(Self::complete_after_confirmed_exit(
                    job_id,
                    reason,
                    &response,
                    clock,
                    self.deadline,
                    self.deadline_epoch_ms,
                ))
            }
            HttpStopStatus::ConfirmedStopped => Some(Self::complete_after_confirmed_stop(
                job_id,
                reason,
                clock,
                self.deadline,
                self.deadline_epoch_ms,
            )),
            HttpStopStatus::StillRunning | HttpStopStatus::Inconclusive => None,
        }
    }

    fn complete_after_confirmed_stop<C: ClockPort>(
        job_id: JobId,
        reason: HttpStopReason,
        clock: &C,
        deadline: MonotonicInstant,
        deadline_epoch_ms: Option<EpochMillis>,
    ) -> CompletedHttpJob {
        match reason {
            HttpStopReason::Cancelled => {
                if Self::is_expired(deadline, deadline_epoch_ms, clock) {
                    HttpStopReason::TimedOut.into_confirmed_completion(job_id)
                } else {
                    HttpStopReason::Cancelled.into_confirmed_completion(job_id)
                }
            }
            HttpStopReason::TimedOut | HttpStopReason::PollFailure(_) => {
                reason.into_confirmed_completion(job_id)
            }
        }
    }

    fn complete_after_confirmed_exit<C: ClockPort>(
        job_id: JobId,
        reason: HttpStopReason,
        response: &HttpResponse,
        clock: &C,
        deadline: MonotonicInstant,
        deadline_epoch_ms: Option<EpochMillis>,
    ) -> CompletedHttpJob {
        match reason {
            HttpStopReason::Cancelled => {
                if Self::is_expired(deadline, deadline_epoch_ms, clock) {
                    HttpStopReason::TimedOut.into_confirmed_completion(job_id)
                } else {
                    CompletedHttpJob {
                        report: translate_http_response(job_id, response),
                        follow_up: None,
                    }
                }
            }
            HttpStopReason::TimedOut | HttpStopReason::PollFailure(_) => {
                reason.into_confirmed_completion(job_id)
            }
        }
    }
}

#[derive(Debug)]
enum InFlightHttpJob<H> {
    Exchange(LiveExchange<H>),
    UnconfirmedInitStop(UnconfirmedHttpStop),
}

/// Non-blocking [`WorkerPort`] adapter executing atomic `Job`s concurrently
/// over an `OpenResponses` `/responses` endpoint via an injectable
/// [`HttpTransportSpawner`] and monotonic [`ClockPort`].
///
/// [`WorkerPort::dispatch`] queues `Started` and starts the HTTP exchange in
/// the background without blocking. [`WorkerPort::poll_report`] drains queued
/// lifecycle reports, enforces per-job wall-clock deadlines via [`ClockPort`],
/// and polls active handles via [`SpawnedHttpRequest::try_poll`] without
/// blocking, returning `None` while all active exchanges remain in flight so
/// `Coordinator` can admit parallel work up to `Capacity(N)` or report
/// `TickOutcome::Blocked`. [`WorkerPort::send_cancel`] cancels the active
/// handle via [`SpawnedHttpRequest::cancel`]; when cancellation succeeds it
/// removes the job and emits `CancelAcknowledged` followed by
/// `Failed(Cancelled)`, and when cancellation fails it keeps the job tracked
/// in flight without fabricating cancellation reports and retries
/// [`SpawnedHttpRequest::cancel`] up to a bounded retry ceiling on subsequent
/// [`WorkerPort::poll_report`] calls. If cancellation still cannot be confirmed
/// after the retry ceiling, the handle remains retained in flight so scheduler
/// capacity is never released until exchange termination is confirmed.
#[derive(Debug)]
pub struct ConcurrentOpenResponsesWorkerPort<S: HttpTransportSpawner, C = SystemClock> {
    config: OpenResponsesConfig,
    spawner: S,
    clock: C,
    catalog_ids: Vec<PatternId>,
    session: WorkerSessionSlot,
    in_flight: BTreeMap<JobId, InFlightHttpJob<S::Handle>>,
    reports: VecDeque<WorkerReport<String>>,
    unacked_report: Option<WorkerReport<String>>,
}

impl<S: HttpTransportSpawner> ConcurrentOpenResponsesWorkerPort<S, SystemClock> {
    /// Construct a [`ConcurrentOpenResponsesWorkerPort`] with validated config,
    /// spawner, catalog IDs, and the real-OS [`SystemClock`].
    #[must_use]
    pub const fn new(config: OpenResponsesConfig, spawner: S, catalog_ids: Vec<PatternId>) -> Self {
        Self::with_clock(config, spawner, SystemClock::new(), catalog_ids)
    }
}

impl<S: HttpTransportSpawner, C> ConcurrentOpenResponsesWorkerPort<S, C> {
    /// Construct a [`ConcurrentOpenResponsesWorkerPort`] with an explicit
    /// [`ClockPort`] driving per-job wall-clock deadlines.
    ///
    /// Clock injection is construction-only so active in-flight deadlines can
    /// never be shifted across unrelated clock origins.
    #[must_use]
    pub const fn with_clock(
        config: OpenResponsesConfig,
        spawner: S,
        clock: C,
        catalog_ids: Vec<PatternId>,
    ) -> Self {
        Self {
            config,
            spawner,
            clock,
            catalog_ids,
            session: WorkerSessionSlot::new(),
            in_flight: BTreeMap::new(),
            reports: VecDeque::new(),
            unacked_report: None,
        }
    }

    /// Borrow the active [`ClockPort`].
    #[inline]
    #[must_use]
    pub const fn clock(&self) -> &C {
        &self.clock
    }

    /// Borrow the active [`OpenResponsesConfig`].
    #[inline]
    #[must_use]
    pub const fn config(&self) -> &OpenResponsesConfig {
        &self.config
    }

    /// Borrow the injected [`HttpTransportSpawner`].
    #[inline]
    #[must_use]
    pub const fn spawner(&self) -> &S {
        &self.spawner
    }

    /// Mutably borrow the injected [`HttpTransportSpawner`].
    #[inline]
    #[must_use]
    pub const fn spawner_mut(&mut self) -> &mut S {
        &mut self.spawner
    }

    /// Return the registered `PatternId` list advertised in rendered instructions.
    #[inline]
    #[must_use]
    pub fn catalog_ids(&self) -> &[PatternId] {
        &self.catalog_ids
    }

    /// Replace the advertised `PatternId` list included in subsequent exchanges.
    pub fn set_catalog_ids(&mut self, catalog_ids: Vec<PatternId>) {
        self.catalog_ids = catalog_ids;
    }

    /// Return the count of currently active in-flight `Job`s.
    #[inline]
    #[must_use]
    pub fn in_flight_count(&self) -> usize {
        self.in_flight.len()
    }
}

impl<T: HttpTransport + Clone + Send + 'static>
    ConcurrentOpenResponsesWorkerPort<ThreadedHttpTransportSpawner<T>, SystemClock>
{
    /// Construct a [`ConcurrentOpenResponsesWorkerPort`] wrapping a cloneable
    /// [`HttpTransport`] in a [`ThreadedHttpTransportSpawner`].
    #[must_use]
    pub fn from_transport(
        config: OpenResponsesConfig,
        transport: T,
        catalog_ids: Vec<PatternId>,
    ) -> Self {
        Self::new(config, ThreadedHttpTransportSpawner::new(transport), catalog_ids)
    }
}

impl<S: HttpTransportSpawner, C: ClockPort> WorkerPort<String>
    for ConcurrentOpenResponsesWorkerPort<S, C>
{
    fn dispatch(&mut self, job: DispatchedJob<String>) -> Result<(), WorkerError> {
        if self.in_flight.contains_key(&job.job_id) {
            return Err(WorkerError::DispatchRejected(format!(
                "job {} is already in flight",
                job.job_id
            )));
        }

        let exchange =
            match build_open_responses_http_request(&self.config, &self.catalog_ids, &job) {
                Ok(mut request) => {
                    let effective_timeout = effective_http_timeout(
                        self.config.timeout_secs,
                        self.spawner.max_timeout_secs(),
                    );
                    let start_mono = self.clock.now();
                    let (budget_ms, live_deadline) = if let Some(deadline_epoch) =
                        job.deadline_epoch_ms
                    {
                        let now_epoch = self.clock.now_epoch_millis();
                        if now_epoch.has_reached(deadline_epoch) {
                            self.reports.push_back(WorkerReport::Failed {
                                job: job.job_id,
                                reason: FailureKind::TimedOut,
                            });
                            return Ok(());
                        }
                        let remaining_ms = deadline_epoch
                            .as_millis()
                            .saturating_sub(now_epoch.as_millis())
                            .min(http_timeout_ms(effective_timeout));
                        request.timeout_secs =
                            http_timeout_secs_for_remaining_ms(remaining_ms, effective_timeout);
                        let live_deadline = start_mono.saturating_add_millis(remaining_ms);
                        (Some(remaining_ms), live_deadline)
                    } else {
                        request.timeout_secs = effective_timeout;
                        (None, start_mono.saturating_add_millis(http_timeout_ms(effective_timeout)))
                    };

                    let spawn_result =
                        self.spawner.spawn_post_json_with_stop_handle(&request, budget_ms);
                    match spawn_result {
                        Ok(handle) => InFlightHttpJob::Exchange(LiveExchange {
                            handle,
                            state: LiveExchangeState::Running,
                            deadline: live_deadline,
                            deadline_epoch_ms: job.deadline_epoch_ms,
                        }),
                        Err(failure) => match split_transport_failure(failure) {
                            Err((err, unconfirmed_stop)) => {
                                InFlightHttpJob::UnconfirmedInitStop(UnconfirmedHttpStop {
                                    handle: UnconfirmedHttpSlot(unconfirmed_stop),
                                    reason: map_transport_error(&err),
                                })
                            }
                            Ok(err) => {
                                self.reports.push_back(WorkerReport::Failed {
                                    job: job.job_id,
                                    reason: map_transport_error(&err),
                                });
                                return Ok(());
                            }
                        },
                    }
                }
                Err(reason) => {
                    self.reports.push_back(WorkerReport::Failed { job: job.job_id, reason });
                    return Ok(());
                }
            };

        self.reports.push_back(WorkerReport::Started { job: job.job_id });
        drop(self.in_flight.insert(job.job_id, exchange));
        Ok(())
    }

    fn send_cancel(&mut self, job: JobId) {
        let Some(in_flight_job) = self.in_flight.get_mut(&job) else {
            return;
        };
        let InFlightHttpJob::Exchange(live) = in_flight_job else {
            return;
        };
        match live.state {
            LiveExchangeState::Stopping {
                reason: HttpStopReason::PollFailure(_) | HttpStopReason::TimedOut,
                ..
            }
            | LiveExchangeState::UnconfirmedStop { .. } => return,
            LiveExchangeState::Stopping {
                reason: HttpStopReason::Cancelled,
                ref mut attempts_remaining,
            } => {
                if live.handle.cancel().is_err() {
                    *attempts_remaining = attempts_remaining.saturating_sub(1);
                    if *attempts_remaining == 0 {
                        live.state = LiveExchangeState::UnconfirmedStop {
                            reason: HttpStopReason::Cancelled,
                        };
                    }
                    return;
                }
            }
            LiveExchangeState::Running => {
                if live.handle.cancel().is_err() {
                    live.state = LiveExchangeState::Stopping {
                        reason: HttpStopReason::Cancelled,
                        attempts_remaining: MAX_STOPPING_CANCEL_ATTEMPTS,
                    };
                    return;
                }
            }
        }
        let done = LiveExchange::<S::Handle>::complete_after_confirmed_stop(
            job,
            HttpStopReason::Cancelled,
            &self.clock,
            live.deadline,
            live.deadline_epoch_ms,
        );
        drop(self.in_flight.remove(&job));
        self.reports.push_back(done.report);
        if let Some(follow_up) = done.follow_up {
            self.reports.push_back(follow_up);
        }
    }

    fn poll_report(&mut self) -> Option<WorkerReport<String>> {
        if let Some(report) = self.unacked_report.take() {
            return Some(report);
        }
        if let Some(report) = self.reports.pop_front() {
            return Some(report);
        }

        let mut completed: Option<(JobId, CompletedHttpJob)> = None;
        for (&job_id, in_flight_job) in &mut self.in_flight {
            let maybe_done = match in_flight_job {
                InFlightHttpJob::Exchange(live) => live.poll_step(job_id, &self.clock),
                InFlightHttpJob::UnconfirmedInitStop(stop) => stop
                    .poll_confirmed(job_id)
                    .map(|report| CompletedHttpJob { report, follow_up: None }),
            };
            if let Some(done) = maybe_done {
                completed = Some((job_id, done));
                break;
            }
        }

        let (job_id, done) = completed?;
        drop(self.in_flight.remove(&job_id));

        if let Some(next_report) = done.follow_up {
            self.reports.push_back(next_report);
        }
        Some(done.report)
    }

    fn poll_durable_report(&mut self) -> Option<WorkerReport<String>> {
        if let Some(report) = self.unacked_report.as_ref() {
            return Some(report.clone());
        }
        let next = self.poll_report()?;
        self.unacked_report = Some(next.clone());
        Some(next)
    }

    fn acknowledge_report(&mut self, job: JobId) {
        if self.unacked_report.as_ref().is_some_and(|report| report.job_id() == job) {
            self.unacked_report = None;
        }
    }

    fn unacknowledged_report(&self) -> Option<WorkerReport<String>> {
        self.unacked_report.clone()
    }

    fn job_ownership(&self, job: JobId) -> WorkerJobOwnership {
        if self.unacked_report.as_ref().is_some_and(|report| report.job_id() == job)
            || self.reports.iter().any(|report| report.job_id() == job)
            || self.in_flight.contains_key(&job)
        {
            WorkerJobOwnership::Owned
        } else {
            WorkerJobOwnership::Unknown
        }
    }

    fn session_binding(&self) -> Option<SessionBinding> {
        self.session.binding()
    }

    fn retention_state(&self) -> WorkerRetentionState {
        if self.unacked_report.is_some() || !self.reports.is_empty() || !self.in_flight.is_empty() {
            WorkerRetentionState::RetainingWork
        } else {
            WorkerRetentionState::Clean
        }
    }

    fn bind_session(&mut self, binding: SessionBinding) -> Result<(), WorkerSessionError> {
        let retention = self.retention_state();
        self.session.bind_or_verify_with_state(binding, retention)
    }

    fn next_job_deadline(&self, _target: JobDeadlineTarget) -> Option<EpochMillis> {
        let effective =
            effective_http_timeout(self.config.timeout_secs, self.spawner.max_timeout_secs());
        Some(self.clock.now_epoch_millis().saturating_add_millis(http_timeout_ms(effective)))
    }

    fn current_epoch_millis(&self) -> Option<EpochMillis> {
        Some(self.clock.now_epoch_millis())
    }
}

#[cfg(test)]
mod tests {
    use core::str::FromStr;
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
    use std::sync::{Arc, Barrier, Mutex};
    use std::thread;
    use std::time::{Duration, Instant};

    use serde_json::json;
    use symbiote_atlas::{PatternId, sequence};
    use symbiote_context::{Context, EffectiveInput};
    use symbiote_kernel::{CapabilityId, FailureKind, JobId, ROOT_SCOPE_ID};
    use symbiote_petri::{GuardTag, TransitionId};
    use symbiote_runtime::{
        ClockPort, DispatchedJob, ExpansionProposal, ManualClock, MonotonicInstant, WorkerError,
        WorkerJobOwnership, WorkerPort, WorkerReport,
    };

    use super::{
        ConcurrentOpenResponsesWorkerPort, MAX_STOPPING_CANCEL_ATTEMPTS, OpenResponsesWorkerPort,
    };
    use crate::config::{BearerToken, EndpointUrl, ModelName, OpenResponsesConfig, TimeoutSecs};
    use crate::transport::{
        FakeHttpTransport, HttpHeaderName, HttpHeaderValue, HttpRequest, HttpResponse,
        HttpStatusCode, HttpTransport, HttpTransportSpawner, SpawnedHttpRequest, TransportError,
    };

    fn sample_config(with_token: bool) -> Option<OpenResponsesConfig> {
        EndpointUrl::from_str("https://api.example.com/v1/")
            .ok()
            .zip(ModelName::from_str("gpt-5.4").ok())
            .and_then(|(base_url, model)| {
                let cfg = OpenResponsesConfig::new(base_url, model);
                if with_token {
                    BearerToken::from_str("sk-test-token")
                        .ok()
                        .and_then(|tok| cfg.with_bearer_token(tok).ok())
                } else {
                    Some(cfg)
                }
            })
    }

    fn make_job(
        job_id: JobId,
        capability: CapabilityId,
        items: Vec<&str>,
    ) -> DispatchedJob<String> {
        let ctx = Context::try_new(items.into_iter().map(ToOwned::to_owned).collect())
            .unwrap_or_default();
        DispatchedJob {
            job_id,
            scope: ROOT_SCOPE_ID,
            transition: TransitionId::const_new::<1>(),
            input: EffectiveInput::new(capability, ctx),
            deadline_epoch_ms: None,
        }
    }

    fn completed_envelope(output_text: &str) -> String {
        json!({
            "id": "resp_test",
            "status": "completed",
            "output": [
                {"type": "reasoning", "summary": []},
                {
                    "type": "message",
                    "content": [
                        {"type": "output_text", "text": output_text}
                    ]
                }
            ]
        })
        .to_string()
    }

    mod open_responses_worker_port {
        use super::*;

        #[test]
        fn exposes_accessors_and_updates_catalog_ids() {
            let checked = sample_config(false)
                .zip(PatternId::try_new("core/expand".to_owned()).ok())
                .map(|(cfg, pid)| {
                    let mut port =
                        OpenResponsesWorkerPort::new(cfg, FakeHttpTransport::new(), Vec::new());
                    assert_eq!(port.config().model.as_str(), "gpt-5.4");
                    assert_eq!(port.transport().remaining(), 0);
                    port.transport_mut().push_json_ok("{}");
                    assert_eq!(port.transport().remaining(), 1);
                    assert_eq!(port.catalog_ids(), &[]);
                    assert_eq!(port.pending_count(), 0);

                    port.set_catalog_ids(vec![pid.clone()]);
                    assert_eq!(port.catalog_ids(), &[pid]);
                });
            assert_eq!(checked, Some(()));
        }

        mod worker_port {
            use super::*;

            #[test]
            fn executes_success_with_bearer_header_reasoning_ignored_and_inline_expansion() {
                let setup =
                    sample_config(true).zip(sequence(vec![CapabilityId::const_new::<9>()]).ok());
                let checked = setup.and_then(|(cfg, workflow)| {
                    serde_json::to_value(&workflow).ok().map(|wf_json| {
                        let provider_payload = json!({
                            "outcome": 1,
                            "context_delta": ["step-done"],
                            "expansion": { "InlineWorkflow": wf_json }
                        });

                        let mut transport = FakeHttpTransport::new();
                        transport.push_json_ok(completed_envelope(&provider_payload.to_string()));
                        let mut port = OpenResponsesWorkerPort::new(cfg, transport, Vec::new());

                        let job = make_job(
                            JobId::const_new::<1>(),
                            CapabilityId::const_new::<2>(),
                            vec!["seed"],
                        );
                        assert_eq!(port.dispatch(job), Ok(()));
                        assert_eq!(port.pending_count(), 1);
                        assert_eq!(
                            port.poll_report(),
                            Some(WorkerReport::Started { job: JobId::const_new::<1>() })
                        );
                        assert_eq!(
                            port.poll_report(),
                            Some(WorkerReport::Succeeded {
                                job: JobId::const_new::<1>(),
                                outcome: GuardTag::const_new::<1>(),
                                context_delta: vec!["step-done".to_owned()],
                                expansion: Some(ExpansionProposal::Inline(workflow)),
                            })
                        );
                        assert_eq!(port.poll_report(), None);

                        let recorded = port.transport().recorded();
                        assert_eq!(recorded.len(), 1);
                        assert_eq!(
                            recorded[0].url.as_str(),
                            "https://api.example.com/v1/responses"
                        );
                        assert!(recorded[0].headers.iter().any(|header| {
                            header.name == HttpHeaderName::AUTHORIZATION
                                && matches!(
                                    &header.value,
                                    HttpHeaderValue::Bearer(tok) if tok.expose_secret() == "sk-test-token"
                                )
                        }));
                    })
                });
                assert_eq!(checked, Some(()));
            }

            #[test]
            fn maps_transport_http_gateway_and_validation_failures_accurately() {
                let checked = sample_config(false).map(|cfg| {
                    let mut transport = FakeHttpTransport::new();
                    // Job 1: transport timeout -> TimedOut.
                    transport.push_error(TransportError::TimedOut("deadline".to_owned()));
                    // Job 2: transport IO failure -> CapabilityError.
                    transport.push_error(TransportError::IoFailed("connection reset".to_owned()));
                    // Job 3: HTTP 408 -> TimedOut.
                    transport.push_response(HttpResponse {
                        status_code: HttpStatusCode::REQUEST_TIMEOUT,
                        body: "timeout".to_owned(),
                    });
                    // Job 4: HTTP 429 -> CapabilityError.
                    transport.push_response(HttpResponse {
                        status_code: HttpStatusCode::const_new::<429>(),
                        body: "rate limited".to_owned(),
                    });
                    // Job 5: HTTP 500 -> CapabilityError.
                    transport.push_response(HttpResponse {
                        status_code: HttpStatusCode::const_new::<500>(),
                        body: "server error".to_owned(),
                    });
                    // Job 6: HTTP 200 non-JSON body -> ValidationRejected.
                    transport.push_json_ok("not-json");
                    // Job 7: HTTP 200 API error object -> CapabilityError.
                    transport.push_json_ok(
                        json!({
                            "id": "r7",
                            "status": "failed",
                            "error": {"code": "overloaded", "message": "busy"}
                        })
                        .to_string(),
                    );
                    // Job 8: HTTP 200 refusal content part -> ValidationRejected.
                    transport.push_json_ok(
                        json!({
                            "id": "r8",
                            "status": "completed",
                            "output": [{
                                "type": "message",
                                "content": [{"type": "refusal", "refusal": "policy"}]
                            }]
                        })
                        .to_string(),
                    );
                    // Job 9: HTTP 200 invalid GuardTag (0) -> ValidationRejected.
                    transport
                        .push_json_ok(completed_envelope(r#"{"outcome":0,"context_delta":[]}"#));
                    // Job 10: HTTP 100 informational -> CapabilityError (not TimedOut).
                    transport.push_response(HttpResponse {
                        status_code: HttpStatusCode::const_new::<100>(),
                        body: "continue".to_owned(),
                    });

                    let mut port = OpenResponsesWorkerPort::new(cfg, transport, Vec::new());
                    let expected = [
                        (JobId::const_new::<1>(), FailureKind::TimedOut),
                        (JobId::const_new::<2>(), FailureKind::CapabilityError),
                        (JobId::const_new::<3>(), FailureKind::TimedOut),
                        (JobId::const_new::<4>(), FailureKind::CapabilityError),
                        (JobId::const_new::<5>(), FailureKind::CapabilityError),
                        (JobId::const_new::<6>(), FailureKind::ValidationRejected),
                        (JobId::const_new::<7>(), FailureKind::CapabilityError),
                        (JobId::const_new::<8>(), FailureKind::ValidationRejected),
                        (JobId::const_new::<9>(), FailureKind::ValidationRejected),
                        (JobId::const_new::<10>(), FailureKind::CapabilityError),
                    ];

                    for (job_id, reason) in expected {
                        assert_eq!(
                            port.dispatch(make_job(job_id, CapabilityId::const_new::<1>(), vec![])),
                            Ok(())
                        );
                        assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: job_id }));
                        assert_eq!(
                            port.poll_report(),
                            Some(WorkerReport::Failed { job: job_id, reason })
                        );
                    }
                    assert_eq!(port.poll_report(), None);
                    assert_eq!(port.transport().recorded().len(), 10);
                });
                assert_eq!(checked, Some(()));
            }

            #[test]
            fn pre_execution_cancel_emits_cancel_acknowledged_and_failed_without_http_call() {
                let checked = sample_config(false).map(|cfg| {
                    let mut transport = FakeHttpTransport::new();
                    transport
                        .push_json_ok(completed_envelope(r#"{"outcome":1,"context_delta":[]}"#));
                    let mut port = OpenResponsesWorkerPort::new(cfg, transport, Vec::new());

                    let job_id = JobId::const_new::<11>();
                    assert_eq!(
                        port.dispatch(make_job(job_id, CapabilityId::const_new::<1>(), vec![])),
                        Ok(())
                    );
                    port.send_cancel(job_id);

                    assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: job_id }));
                    assert_eq!(
                        port.poll_report(),
                        Some(WorkerReport::CancelAcknowledged { job: job_id })
                    );
                    assert_eq!(
                        port.poll_report(),
                        Some(WorkerReport::Failed { job: job_id, reason: FailureKind::Cancelled })
                    );
                    assert_eq!(port.poll_report(), None);
                    assert_eq!(port.transport().recorded(), []);
                    assert_eq!(port.transport().remaining(), 1);
                });
                assert_eq!(checked, Some(()));
            }

            #[test]
            fn retains_unacknowledged_reports_and_tracks_job_ownership() {
                let checked = sample_config(false).map(|cfg| {
                    let mut transport = FakeHttpTransport::new();
                    transport.push_json_ok(completed_envelope(
                        r#"{"outcome":1,"context_delta":["llm-ok"]}"#,
                    ));
                    let mut port = OpenResponsesWorkerPort::new(cfg, transport, Vec::new());
                    let j1 = JobId::const_new::<1>();
                    let other = JobId::const_new::<99>();

                    assert_eq!(port.job_ownership(j1), WorkerJobOwnership::Unknown);
                    assert_eq!(port.poll_durable_report(), None);
                    port.acknowledge_report(j1);

                    assert_eq!(
                        port.dispatch(make_job(j1, CapabilityId::const_new::<1>(), vec!["seed"])),
                        Ok(())
                    );
                    assert_eq!(port.job_ownership(j1), WorkerJobOwnership::Owned);
                    assert_eq!(port.job_ownership(other), WorkerJobOwnership::Unknown);

                    let started = WorkerReport::Started { job: j1 };
                    assert_eq!(port.poll_durable_report(), Some(started.clone()));
                    assert_eq!(port.poll_durable_report(), Some(started.clone()));
                    port.acknowledge_report(other);
                    assert_eq!(port.poll_durable_report(), Some(started));
                    port.acknowledge_report(j1);
                    assert_eq!(port.job_ownership(j1), WorkerJobOwnership::Owned);

                    let succeeded = WorkerReport::Succeeded {
                        job: j1,
                        outcome: GuardTag::const_new::<1>(),
                        context_delta: vec!["llm-ok".to_owned()],
                        expansion: None,
                    };
                    assert_eq!(port.poll_durable_report(), Some(succeeded.clone()));
                    assert_eq!(port.job_ownership(j1), WorkerJobOwnership::Owned);
                    assert_eq!(port.poll_durable_report(), Some(succeeded.clone()));
                    assert_eq!(port.poll_report(), Some(succeeded));
                    assert_eq!(port.job_ownership(j1), WorkerJobOwnership::Unknown);
                    assert_eq!(port.poll_durable_report(), None);
                });
                assert_eq!(checked, Some(()));
            }

            #[test]
            fn enforces_propagated_deadline_budget_and_transport_timeout_clamp() {
                use symbiote_runtime::{EpochMillis, JobDeadlineTarget};

                struct BudgetRecordingTransport {
                    cap: TimeoutSecs,
                    clock: Arc<ManualClock>,
                    advance_on_call_ms: u64,
                    observed: Vec<(TimeoutSecs, u64)>,
                    invocations: usize,
                }

                impl HttpTransport for BudgetRecordingTransport {
                    fn max_timeout_secs(&self) -> Option<TimeoutSecs> {
                        Some(self.cap)
                    }

                    fn post_json(
                        &mut self,
                        _request: &HttpRequest,
                    ) -> Result<HttpResponse, TransportError> {
                        self.invocations += 1;
                        let _ = self.clock.advance_millis(self.advance_on_call_ms);
                        Ok(HttpResponse {
                            status_code: HttpStatusCode::OK,
                            body: completed_envelope(r#"{"outcome":1,"context_delta":["late"]}"#),
                        })
                    }

                    fn post_json_with_budget(
                        &mut self,
                        request: &HttpRequest,
                        budget_ms: u64,
                    ) -> Result<HttpResponse, TransportError> {
                        self.observed.push((request.timeout_secs, budget_ms));
                        self.post_json(request)
                    }
                }

                let checked = sample_config(false).map(|mut cfg| {
                    let origin = EpochMillis::from_millis(1_700_000_000_000);
                    let clock = Arc::new(ManualClock::at_epoch(MonotonicInstant::ZERO, origin));
                    cfg.timeout_secs = TimeoutSecs::const_new::<10>();
                    let cap = TimeoutSecs::const_new::<1>();
                    let transport = BudgetRecordingTransport {
                        cap,
                        clock: Arc::clone(&clock),
                        advance_on_call_ms: 300,
                        observed: Vec::new(),
                        invocations: 0,
                    };
                    let mut port = OpenResponsesWorkerPort::with_clock(
                        cfg,
                        transport,
                        Arc::clone(&clock),
                        Vec::new(),
                    );
                    let target = JobDeadlineTarget {
                        scope: ROOT_SCOPE_ID,
                        transition: TransitionId::const_new::<1>(),
                        capability: CapabilityId::const_new::<1>(),
                    };
                    let durable_deadline = port.next_job_deadline(target);
                    assert_eq!(durable_deadline, Some(origin.saturating_add_millis(1_000)));
                    assert_eq!(port.current_epoch_millis(), Some(origin));

                    // 800 ms elapse before execution starts -> transport gets 200 ms budget;
                    // +300 ms call time reaches 1_100 ms -> TimedOut.
                    let j1 = JobId::const_new::<1>();
                    let mut job1 = make_job(j1, CapabilityId::const_new::<1>(), vec!["seed"]);
                    job1.deadline_epoch_ms = durable_deadline;
                    assert_eq!(port.dispatch(job1), Ok(()));
                    assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: j1 }));
                    let _ = clock.advance_millis(800);
                    assert_eq!(
                        port.poll_report(),
                        Some(WorkerReport::Failed { job: j1, reason: FailureKind::TimedOut })
                    );
                    assert_eq!(port.transport().observed, vec![(cap, 200)]);
                    assert_eq!(port.transport().invocations, 1);

                    // Pre-expired job fails TimedOut without invoking transport.
                    let j2 = JobId::const_new::<2>();
                    let mut job2 = make_job(j2, CapabilityId::const_new::<1>(), vec!["expired"]);
                    job2.deadline_epoch_ms = durable_deadline;
                    assert_eq!(port.dispatch(job2), Ok(()));
                    assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: j2 }));
                    assert_eq!(
                        port.poll_report(),
                        Some(WorkerReport::Failed { job: j2, reason: FailureKind::TimedOut })
                    );
                    assert_eq!(port.transport().invocations, 1);
                });
                assert_eq!(checked, Some(()));
            }
        }
    }

    mod concurrent_open_responses_worker_port {
        use super::*;

        #[derive(Debug)]
        struct ScriptedHttpHandle {
            ready: Option<Result<HttpResponse, TransportError>>,
            cancelled: Arc<AtomicBool>,
            cancel_results: VecDeque<Result<(), TransportError>>,
        }

        impl ScriptedHttpHandle {
            fn new(
                ready: Option<Result<HttpResponse, TransportError>>,
                cancelled: Arc<AtomicBool>,
            ) -> Self {
                Self { ready, cancelled, cancel_results: VecDeque::new() }
            }
        }

        impl SpawnedHttpRequest for ScriptedHttpHandle {
            fn try_poll(&mut self) -> Result<Option<HttpResponse>, TransportError> {
                match self.ready.take() {
                    Some(res) => res.map(Some),
                    None => Ok(None),
                }
            }

            fn cancel(&mut self) -> Result<(), TransportError> {
                if let Some(res) = self.cancel_results.pop_front() {
                    if res.is_ok() {
                        self.cancelled.store(true, AtomicOrdering::Release);
                    }
                    return res;
                }
                self.cancelled.store(true, AtomicOrdering::Release);
                Ok(())
            }
        }

        #[derive(Debug, Default)]
        struct ScriptedHttpSpawner {
            next: VecDeque<Result<ScriptedHttpHandle, TransportError>>,
        }

        impl HttpTransportSpawner for ScriptedHttpSpawner {
            type Handle = ScriptedHttpHandle;

            fn spawn_post_json(
                &mut self,
                _request: &HttpRequest,
            ) -> Result<Self::Handle, TransportError> {
                self.next.pop_front().unwrap_or(Err(TransportError::NoScriptedResponse))
            }
        }

        #[derive(Clone)]
        struct BarrierHttpRunner {
            barrier: Arc<Barrier>,
            gate_rx: Arc<Mutex<Option<std::sync::mpsc::Receiver<()>>>>,
        }

        impl HttpTransport for BarrierHttpRunner {
            fn post_json(&mut self, request: &HttpRequest) -> Result<HttpResponse, TransportError> {
                let _ = self.barrier.wait();
                if let Ok(guard) = self.gate_rx.lock()
                    && let Some(rx) = guard.as_ref()
                {
                    let _ = rx.recv();
                }
                let tag = if request.body.as_str().contains("CapabilityId: 1") {
                    "http-1"
                } else {
                    "http-2"
                };
                Ok(HttpResponse {
                    status_code: HttpStatusCode::OK,
                    body: completed_envelope(&format!(
                        "{{\"outcome\":1,\"context_delta\":[\"{tag}\"]}}"
                    )),
                })
            }
        }

        fn poll_next_report<W: WorkerPort<String>>(
            port: &mut W,
            timeout: Duration,
        ) -> Option<WorkerReport<String>> {
            let deadline = Instant::now() + timeout;
            loop {
                if let Some(report) = port.poll_report() {
                    return Some(report);
                }
                if Instant::now() >= deadline {
                    return None;
                }
                thread::sleep(Duration::from_millis(5));
            }
        }

        #[test]
        fn exposes_accessors_rejects_duplicate_dispatch_and_cancels_cleanly() {
            let checked = sample_config(true).map(|cfg| {
                let cancelled = Arc::new(AtomicBool::new(false));
                let mut spawner = ScriptedHttpSpawner::default();
                spawner.next.push_back(Ok(ScriptedHttpHandle::new(None, Arc::clone(&cancelled))));

                let mut port = ConcurrentOpenResponsesWorkerPort::new(cfg, spawner, Vec::new());
                assert_eq!(port.config().model.as_str(), "gpt-5.4");
                assert_eq!(port.catalog_ids(), &[]);
                assert_eq!(port.in_flight_count(), 0);
                let _ = port.spawner();
                let _ = port.spawner_mut();

                if let Ok(pid) = PatternId::try_new("core/llm".to_owned()) {
                    port.set_catalog_ids(vec![pid.clone()]);
                    assert_eq!(port.catalog_ids(), &[pid]);
                }

                let job = make_job(JobId::const_new::<1>(), CapabilityId::const_new::<1>(), vec![]);
                assert_eq!(port.dispatch(job.clone()), Ok(()));
                assert_eq!(port.in_flight_count(), 1);
                assert!(matches!(port.dispatch(job), Err(WorkerError::DispatchRejected(_))));

                port.send_cancel(JobId::const_new::<99>());
                assert!(!cancelled.load(AtomicOrdering::Acquire));

                port.send_cancel(JobId::const_new::<1>());
                port.send_cancel(JobId::const_new::<1>());
                assert!(cancelled.load(AtomicOrdering::Acquire));
                assert_eq!(port.in_flight_count(), 0);

                assert_eq!(
                    port.poll_report(),
                    Some(WorkerReport::Started { job: JobId::const_new::<1>() })
                );
                assert_eq!(
                    port.poll_report(),
                    Some(WorkerReport::CancelAcknowledged { job: JobId::const_new::<1>() })
                );
                assert_eq!(
                    port.poll_report(),
                    Some(WorkerReport::Failed {
                        job: JobId::const_new::<1>(),
                        reason: FailureKind::Cancelled,
                    })
                );
                assert_eq!(port.poll_report(), None);
            });
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn handles_out_of_order_completion_and_spawn_or_poll_errors() {
            let checked = sample_config(false).map(|cfg| {
                let cancelled_1 = Arc::new(AtomicBool::new(false));
                let mut spawner = ScriptedHttpSpawner::default();
                spawner.next.push_back(Ok(ScriptedHttpHandle::new(None, Arc::clone(&cancelled_1))));
                spawner.next.push_back(Ok(ScriptedHttpHandle::new(
                    Some(Ok(HttpResponse {
                        status_code: HttpStatusCode::OK,
                        body: completed_envelope(r#"{"outcome":1,"context_delta":["fast"]}"#),
                    })),
                    Arc::new(AtomicBool::new(false)),
                )));
                spawner.next.push_back(Err(TransportError::TimedOut("connect timeout".to_owned())));
                spawner.next.push_back(Ok(ScriptedHttpHandle::new(
                    Some(Err(TransportError::IoFailed("reset".to_owned()))),
                    Arc::new(AtomicBool::new(false)),
                )));

                let mut port = ConcurrentOpenResponsesWorkerPort::new(cfg, spawner, Vec::new());
                for id in [JobId::const_new::<1>(), JobId::const_new::<2>()] {
                    assert_eq!(
                        port.dispatch(make_job(id, CapabilityId::const_new::<1>(), vec![])),
                        Ok(())
                    );
                    assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: id }));
                }
                // Job 3 fails immediately at spawn: does not emit Started, is not inserted
                // into in_flight, and cannot have its original failure erased by send_cancel.
                let job3 = JobId::const_new::<3>();
                assert_eq!(
                    port.dispatch(make_job(job3, CapabilityId::const_new::<1>(), vec![])),
                    Ok(())
                );
                assert_eq!(port.in_flight_count(), 2);
                assert_eq!(port.job_ownership(job3), WorkerJobOwnership::Owned);
                port.send_cancel(job3);
                assert_eq!(
                    port.poll_report(),
                    Some(WorkerReport::Failed { job: job3, reason: FailureKind::TimedOut })
                );

                let job4 = JobId::const_new::<4>();
                assert_eq!(
                    port.dispatch(make_job(job4, CapabilityId::const_new::<1>(), vec![])),
                    Ok(())
                );
                assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: job4 }));

                assert_eq!(
                    port.poll_report(),
                    Some(WorkerReport::Succeeded {
                        job: JobId::const_new::<2>(),
                        outcome: GuardTag::const_new::<1>(),
                        context_delta: vec!["fast".to_owned()],
                        expansion: None,
                    })
                );
                assert_eq!(
                    port.poll_report(),
                    Some(WorkerReport::Failed { job: job4, reason: FailureKind::CapabilityError })
                );
                assert_eq!(port.poll_report(), None);

                port.send_cancel(JobId::const_new::<1>());
                assert!(cancelled_1.load(AtomicOrdering::Acquire));
                assert_eq!(
                    port.poll_report(),
                    Some(WorkerReport::CancelAcknowledged { job: JobId::const_new::<1>() })
                );
                assert_eq!(
                    port.poll_report(),
                    Some(WorkerReport::Failed {
                        job: JobId::const_new::<1>(),
                        reason: FailureKind::Cancelled,
                    })
                );
                assert_eq!(port.poll_report(), None);
            });
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn executes_two_barrier_synchronized_http_jobs_concurrently() {
            let checked = sample_config(false).map(|cfg| {
                let barrier = Arc::new(Barrier::new(2));
                let (gate_tx, gate_rx) = std::sync::mpsc::channel::<()>();
                let transport =
                    BarrierHttpRunner { barrier, gate_rx: Arc::new(Mutex::new(Some(gate_rx))) };

                let mut port =
                    ConcurrentOpenResponsesWorkerPort::from_transport(cfg, transport, Vec::new());

                assert_eq!(
                    port.dispatch(make_job(
                        JobId::const_new::<1>(),
                        CapabilityId::const_new::<1>(),
                        vec![]
                    )),
                    Ok(())
                );
                assert_eq!(
                    port.dispatch(make_job(
                        JobId::const_new::<2>(),
                        CapabilityId::const_new::<2>(),
                        vec![]
                    )),
                    Ok(())
                );
                assert_eq!(
                    port.poll_report(),
                    Some(WorkerReport::Started { job: JobId::const_new::<1>() })
                );
                assert_eq!(
                    port.poll_report(),
                    Some(WorkerReport::Started { job: JobId::const_new::<2>() })
                );
                assert_eq!(port.in_flight_count(), 2);
                assert_eq!(port.poll_report(), None);

                drop(gate_tx);

                let first = poll_next_report(&mut port, Duration::from_secs(5));
                let second = poll_next_report(&mut port, Duration::from_secs(5));
                let mut done = Vec::new();
                for report in [first, second] {
                    if let Some(WorkerReport::Succeeded { job, outcome, .. }) = report {
                        assert_eq!(outcome, GuardTag::const_new::<1>());
                        done.push(job);
                    }
                }
                done.sort();
                assert_eq!(done, vec![JobId::const_new::<1>(), JobId::const_new::<2>()]);
                assert_eq!(port.in_flight_count(), 0);
            });
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn failed_cancel_keeps_job_in_flight_and_retries_during_poll_report() {
            let checked = sample_config(false).map(|cfg| {
                let cancelled = Arc::new(AtomicBool::new(false));
                let mut spawner = ScriptedHttpSpawner::default();
                spawner.next.push_back(Ok(ScriptedHttpHandle {
                    ready: None,
                    cancelled: Arc::clone(&cancelled),
                    cancel_results: VecDeque::from([
                        Err(TransportError::IoFailed("kill failed".to_owned())),
                        Err(TransportError::IoFailed("still busy".to_owned())),
                        Ok(()),
                    ]),
                }));

                let mut port = ConcurrentOpenResponsesWorkerPort::new(cfg, spawner, Vec::new());
                let job_id = JobId::const_new::<8>();
                assert_eq!(
                    port.dispatch(make_job(job_id, CapabilityId::const_new::<1>(), vec![])),
                    Ok(())
                );
                assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: job_id }));

                // First cancel fails: job remains in flight with zero cancellation reports.
                port.send_cancel(job_id);
                assert!(!cancelled.load(AtomicOrdering::Acquire));
                assert_eq!(port.in_flight_count(), 1);

                // First poll retries cancel(), still fails transiently, and keeps job in flight.
                assert_eq!(port.poll_report(), None);
                assert!(!cancelled.load(AtomicOrdering::Acquire));
                assert_eq!(port.in_flight_count(), 1);

                // Next poll retries cancel() automatically, succeeds, and emits cancellation.
                assert_eq!(
                    port.poll_report(),
                    Some(WorkerReport::CancelAcknowledged { job: job_id })
                );
                assert!(cancelled.load(AtomicOrdering::Acquire));
                assert_eq!(port.in_flight_count(), 0);
                assert_eq!(
                    port.poll_report(),
                    Some(WorkerReport::Failed { job: job_id, reason: FailureKind::Cancelled })
                );
                assert_eq!(port.poll_report(), None);
            });
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn failed_cancel_emits_natural_outcome_when_exchange_finishes_before_retry_succeeds() {
            let checked = sample_config(false).map(|cfg| {
                let cancelled = Arc::new(AtomicBool::new(false));
                let mut spawner = ScriptedHttpSpawner::default();
                spawner.next.push_back(Ok(ScriptedHttpHandle {
                    ready: Some(Ok(HttpResponse {
                        status_code: HttpStatusCode::OK,
                        body: completed_envelope(r#"{"outcome":1,"context_delta":["natural"]}"#),
                    })),
                    cancelled: Arc::clone(&cancelled),
                    cancel_results: VecDeque::from([
                        Err(TransportError::IoFailed("EPERM".to_owned())),
                        Err(TransportError::IoFailed("EPERM".to_owned())),
                    ]),
                }));

                let mut port = ConcurrentOpenResponsesWorkerPort::new(cfg, spawner, Vec::new());
                let job_id = JobId::const_new::<9>();
                assert_eq!(
                    port.dispatch(make_job(job_id, CapabilityId::const_new::<1>(), vec![])),
                    Ok(())
                );
                assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: job_id }));

                port.send_cancel(job_id);
                assert_eq!(port.in_flight_count(), 1);

                // Retry cancel() still fails, so poll_report() emits natural completion.
                assert_eq!(
                    port.poll_report(),
                    Some(WorkerReport::Succeeded {
                        job: job_id,
                        outcome: GuardTag::const_new::<1>(),
                        context_delta: vec!["natural".to_owned()],
                        expansion: None,
                    })
                );
                assert!(!cancelled.load(AtomicOrdering::Acquire));
                assert_eq!(port.in_flight_count(), 0);
                assert_eq!(port.poll_report(), None);
            });
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn failed_cancel_plus_poll_io_error_retains_handle_until_stop_confirmed() {
            let checked = sample_config(false).map(|cfg| {
                let cancelled = Arc::new(AtomicBool::new(false));
                let mut spawner = ScriptedHttpSpawner::default();
                spawner.next.push_back(Ok(ScriptedHttpHandle {
                    ready: Some(Err(TransportError::IoFailed("wait unavailable".to_owned()))),
                    cancelled: Arc::clone(&cancelled),
                    cancel_results: VecDeque::from([
                        Err(TransportError::IoFailed("stop refused".to_owned())),
                        Err(TransportError::IoFailed("stop refused again".to_owned())),
                        Ok(()),
                    ]),
                }));

                let mut port = ConcurrentOpenResponsesWorkerPort::new(cfg, spawner, Vec::new());
                let job_id = JobId::const_new::<10>();
                assert_eq!(
                    port.dispatch(make_job(job_id, CapabilityId::const_new::<1>(), vec![])),
                    Ok(())
                );
                assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: job_id }));

                port.send_cancel(job_id);
                assert_eq!(port.in_flight_count(), 1);
                assert_eq!(port.job_ownership(job_id), WorkerJobOwnership::Owned);

                // Poll fails cancel AND try_poll returns IoFailed: MUST keep handle in flight.
                assert_eq!(port.poll_report(), None);
                assert_eq!(port.in_flight_count(), 1);
                assert_eq!(port.job_ownership(job_id), WorkerJobOwnership::Owned);

                // Next poll succeeds cancel and emits CancelAcknowledged + Failed(Cancelled).
                assert_eq!(
                    port.poll_report(),
                    Some(WorkerReport::CancelAcknowledged { job: job_id })
                );
                assert!(cancelled.load(AtomicOrdering::Acquire));
                assert_eq!(port.in_flight_count(), 0);
                assert_eq!(
                    port.poll_report(),
                    Some(WorkerReport::Failed { job: job_id, reason: FailureKind::Cancelled })
                );
                assert_eq!(port.poll_report(), None);
            });
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn running_poll_error_with_failed_cancel_retains_handle_until_stop_succeeds() {
            let checked = sample_config(false).map(|cfg| {
                let cancelled = Arc::new(AtomicBool::new(false));
                let mut spawner = ScriptedHttpSpawner::default();
                spawner.next.push_back(Ok(ScriptedHttpHandle {
                    ready: Some(Err(TransportError::TimedOut("deadline".to_owned()))),
                    cancelled: Arc::clone(&cancelled),
                    cancel_results: VecDeque::from([
                        Err(TransportError::IoFailed("EPERM".to_owned())),
                        Ok(()),
                    ]),
                }));

                let mut port = ConcurrentOpenResponsesWorkerPort::new(cfg, spawner, Vec::new());
                let job_id = JobId::const_new::<11>();
                assert_eq!(
                    port.dispatch(make_job(job_id, CapabilityId::const_new::<1>(), vec![])),
                    Ok(())
                );
                assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: job_id }));

                // Running try_poll errors AND cancel fails: stays in Stopping(PollFailure).
                assert_eq!(port.poll_report(), None);
                assert_eq!(port.in_flight_count(), 1);

                // Next poll succeeds cancel and emits Failed(TimedOut).
                assert_eq!(
                    port.poll_report(),
                    Some(WorkerReport::Failed { job: job_id, reason: FailureKind::TimedOut })
                );
                assert!(cancelled.load(AtomicOrdering::Acquire));
                assert_eq!(port.in_flight_count(), 0);
            });
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn from_transport_with_fake_http_transport_advances_scripted_queue_and_records_calls() {
            let checked = sample_config(false).map(|cfg| {
                let mut fake = FakeHttpTransport::new();
                fake.push_json_ok(completed_envelope(r#"{"outcome":1,"context_delta":["A"]}"#));
                fake.push_json_ok(completed_envelope(r#"{"outcome":1,"context_delta":["B"]}"#));
                let sync_fake = fake.clone();

                let mut concurrent = ConcurrentOpenResponsesWorkerPort::from_transport(
                    cfg.clone(),
                    fake,
                    Vec::new(),
                );
                let mut sync_port = OpenResponsesWorkerPort::new(cfg, sync_fake, Vec::new());

                for (raw_id, expected_item) in [(1u64, "A"), (2u64, "B")] {
                    let job_id = JobId::try_new(raw_id).unwrap_or(JobId::const_new::<1>());
                    let job = make_job(job_id, CapabilityId::const_new::<1>(), vec![]);

                    assert_eq!(concurrent.dispatch(job.clone()), Ok(()));
                    assert_eq!(
                        concurrent.poll_report(),
                        Some(WorkerReport::Started { job: job_id })
                    );
                    assert_eq!(
                        poll_next_report(&mut concurrent, Duration::from_secs(5)),
                        Some(WorkerReport::Succeeded {
                            job: job_id,
                            outcome: GuardTag::const_new::<1>(),
                            context_delta: vec![expected_item.to_owned()],
                            expansion: None,
                        })
                    );

                    assert_eq!(sync_port.dispatch(job), Ok(()));
                    assert_eq!(
                        sync_port.poll_report(),
                        Some(WorkerReport::Started { job: job_id })
                    );
                    assert_eq!(
                        sync_port.poll_report(),
                        Some(WorkerReport::Succeeded {
                            job: job_id,
                            outcome: GuardTag::const_new::<1>(),
                            context_delta: vec![expected_item.to_owned()],
                            expansion: None,
                        })
                    );
                }

                assert_eq!(concurrent.spawner().transport().remaining(), 0);
                assert_eq!(concurrent.spawner().transport().recorded().len(), 2);
                assert_eq!(sync_port.transport().remaining(), 0);
                assert_eq!(sync_port.transport().recorded().len(), 2);
            });
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn concurrent_port_retains_unacknowledged_reports_and_tracks_job_ownership() {
            let checked = sample_config(false).map(|cfg| {
                let mut transport = FakeHttpTransport::new();
                transport.push_json_ok(completed_envelope(
                    r#"{"outcome":1,"context_delta":["conc-llm-ok"]}"#,
                ));
                let mut port =
                    ConcurrentOpenResponsesWorkerPort::from_transport(cfg, transport, Vec::new());
                let j1 = JobId::const_new::<1>();
                let other = JobId::const_new::<77>();

                assert_eq!(port.job_ownership(j1), WorkerJobOwnership::Unknown);
                assert_eq!(port.poll_durable_report(), None);
                port.acknowledge_report(j1);

                assert_eq!(
                    port.dispatch(make_job(j1, CapabilityId::const_new::<1>(), vec!["seed"])),
                    Ok(())
                );
                assert_eq!(port.job_ownership(j1), WorkerJobOwnership::Owned);
                assert_eq!(port.job_ownership(other), WorkerJobOwnership::Unknown);

                let started = WorkerReport::Started { job: j1 };
                assert_eq!(port.poll_durable_report(), Some(started.clone()));
                assert_eq!(port.poll_durable_report(), Some(started.clone()));
                port.acknowledge_report(other);
                assert_eq!(port.poll_durable_report(), Some(started));
                port.acknowledge_report(j1);
                assert_eq!(port.job_ownership(j1), WorkerJobOwnership::Owned);

                let deadline = Instant::now() + Duration::from_secs(5);
                let terminal = loop {
                    if let Some(report) = port.poll_durable_report() {
                        break report;
                    }
                    assert!(Instant::now() < deadline, "timed out waiting for concurrent report");
                    thread::sleep(Duration::from_millis(5));
                };
                assert!(matches!(terminal, WorkerReport::Succeeded { job, .. } if job == j1));
                assert_eq!(port.job_ownership(j1), WorkerJobOwnership::Owned);
                assert_eq!(port.poll_durable_report(), Some(terminal.clone()));
                assert_eq!(port.poll_report(), Some(terminal));
                assert_eq!(port.job_ownership(j1), WorkerJobOwnership::Unknown);
                assert_eq!(port.poll_durable_report(), None);
            });
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn both_llm_ports_bind_session_once_and_reject_mismatches() {
            let checked = sample_config(false).map(|cfg| {
                let b_a = symbiote_runtime::SessionBinding::new(
                    symbiote_kernel::SessionId::const_new::<41>(),
                    symbiote_runtime::SessionOriginDigest::from_bytes(b"llm-a"),
                );
                let b_b = symbiote_runtime::SessionBinding::new(
                    symbiote_kernel::SessionId::const_new::<42>(),
                    symbiote_runtime::SessionOriginDigest::from_bytes(b"llm-b"),
                );

                let mut sync_port =
                    OpenResponsesWorkerPort::new(cfg.clone(), FakeHttpTransport::new(), Vec::new());
                assert_eq!(sync_port.session_binding(), None);
                assert_eq!(sync_port.bind_session(b_a), Ok(()));
                assert_eq!(sync_port.session_binding(), Some(b_a));
                assert_eq!(sync_port.bind_session(b_a), Ok(()));
                assert_eq!(
                    sync_port.bind_session(b_b),
                    Err(symbiote_runtime::WorkerSessionError::AlreadyBound(b_a))
                );
                assert_eq!(sync_port.session_binding(), Some(b_a));

                let mut dirty_sync =
                    OpenResponsesWorkerPort::new(cfg.clone(), FakeHttpTransport::new(), Vec::new());
                assert_eq!(
                    dirty_sync.dispatch(make_job(
                        JobId::const_new::<1>(),
                        CapabilityId::const_new::<1>(),
                        vec![]
                    )),
                    Ok(())
                );
                assert_eq!(
                    dirty_sync.bind_session(b_a),
                    Err(symbiote_runtime::WorkerSessionError::DirtyUnbound)
                );
                assert_eq!(dirty_sync.session_binding(), None);

                let mut conc_port = ConcurrentOpenResponsesWorkerPort::from_transport(
                    cfg.clone(),
                    FakeHttpTransport::new(),
                    Vec::new(),
                );
                assert_eq!(conc_port.session_binding(), None);
                assert_eq!(conc_port.bind_session(b_a), Ok(()));
                assert_eq!(conc_port.session_binding(), Some(b_a));
                assert_eq!(conc_port.bind_session(b_a), Ok(()));
                assert_eq!(
                    conc_port.bind_session(b_b),
                    Err(symbiote_runtime::WorkerSessionError::AlreadyBound(b_a))
                );
                assert_eq!(conc_port.session_binding(), Some(b_a));

                let mut dirty_conc = ConcurrentOpenResponsesWorkerPort::from_transport(
                    cfg,
                    FakeHttpTransport::new(),
                    Vec::new(),
                );
                assert_eq!(
                    dirty_conc.dispatch(make_job(
                        JobId::const_new::<1>(),
                        CapabilityId::const_new::<1>(),
                        vec![]
                    )),
                    Ok(())
                );
                assert_eq!(
                    dirty_conc.bind_session(b_a),
                    Err(symbiote_runtime::WorkerSessionError::DirtyUnbound)
                );
                assert_eq!(dirty_conc.session_binding(), None);
            });
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn stopping_poll_failure_preserves_timeout_even_when_late_response_arrives() {
            struct TimeoutThenLateOkHandle {
                polls: VecDeque<Result<Option<HttpResponse>, TransportError>>,
            }

            impl SpawnedHttpRequest for TimeoutThenLateOkHandle {
                fn try_poll(&mut self) -> Result<Option<HttpResponse>, TransportError> {
                    self.polls.pop_front().unwrap_or(Ok(None))
                }

                fn cancel(&mut self) -> Result<(), TransportError> {
                    Err(TransportError::IoFailed("cancel failed".to_owned()))
                }
            }

            struct SingleExchangeSpawner(Option<TimeoutThenLateOkHandle>);

            impl HttpTransportSpawner for SingleExchangeSpawner {
                type Handle = TimeoutThenLateOkHandle;

                fn spawn_post_json(
                    &mut self,
                    _request: &HttpRequest,
                ) -> Result<Self::Handle, TransportError> {
                    self.0.take().ok_or(TransportError::NoScriptedResponse)
                }
            }

            let checked = sample_config(false).map(|cfg| {
                let handle = TimeoutThenLateOkHandle {
                    polls: VecDeque::from([
                        Err(TransportError::TimedOut("request timed out".to_owned())),
                        Ok(Some(HttpResponse {
                            status_code: HttpStatusCode::OK,
                            body: completed_envelope(
                                r#"{"outcome":1,"context_delta":["late-http-ok"]}"#,
                            ),
                        })),
                    ]),
                };
                let mut port = ConcurrentOpenResponsesWorkerPort::new(
                    cfg,
                    SingleExchangeSpawner(Some(handle)),
                    Vec::new(),
                );
                let job_id = JobId::const_new::<29>();
                assert_eq!(
                    port.dispatch(make_job(job_id, CapabilityId::const_new::<1>(), vec![])),
                    Ok(())
                );
                assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: job_id }));

                // First poll times out and cancel() fails -> Stopping(PollFailure(TimedOut)).
                assert_eq!(port.poll_report(), None);
                assert_eq!(port.in_flight_count(), 1);

                // Second poll: cancel() still fails and late HTTP 200 arrives;
                // MUST preserve TimedOut rather than reporting Succeeded.
                assert_eq!(
                    port.poll_report(),
                    Some(WorkerReport::Failed { job: job_id, reason: FailureKind::TimedOut })
                );
                assert_eq!(port.in_flight_count(), 0);
            });
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn send_cancel_does_not_overwrite_stopping_poll_failure_state() {
            struct ScriptedHttpPollFailureHandle {
                polls: VecDeque<Result<Option<HttpResponse>, TransportError>>,
                cancels: VecDeque<Result<(), TransportError>>,
            }

            impl SpawnedHttpRequest for ScriptedHttpPollFailureHandle {
                fn try_poll(&mut self) -> Result<Option<HttpResponse>, TransportError> {
                    self.polls.pop_front().unwrap_or(Ok(None))
                }

                fn cancel(&mut self) -> Result<(), TransportError> {
                    self.cancels.pop_front().unwrap_or(Ok(()))
                }
            }

            struct OneShotHttpSpawner(Option<ScriptedHttpPollFailureHandle>);

            impl HttpTransportSpawner for OneShotHttpSpawner {
                type Handle = ScriptedHttpPollFailureHandle;

                fn spawn_post_json(
                    &mut self,
                    _request: &HttpRequest,
                ) -> Result<Self::Handle, TransportError> {
                    self.0.take().ok_or(TransportError::NoScriptedResponse)
                }
            }

            let checked = sample_config(false).map(|cfg| {
                // Case 1: send_cancel arrives after Stopping(PollFailure(TimedOut)), cancel
                // keeps failing, late HTTP 200 arrives -> MUST preserve TimedOut, never Succeeded.
                let handle_late = ScriptedHttpPollFailureHandle {
                    polls: VecDeque::from([
                        Err(TransportError::TimedOut("deadline".to_owned())),
                        Ok(Some(HttpResponse {
                            status_code: HttpStatusCode::OK,
                            body: completed_envelope(
                                r#"{"outcome":1,"context_delta":["late-http-ok"]}"#,
                            ),
                        })),
                    ]),
                    cancels: VecDeque::from([
                        Err(TransportError::IoFailed("busy".to_owned())),
                        Err(TransportError::IoFailed("busy".to_owned())),
                    ]),
                };
                let mut port_late = ConcurrentOpenResponsesWorkerPort::new(
                    cfg.clone(),
                    OneShotHttpSpawner(Some(handle_late)),
                    Vec::new(),
                );
                let job_late = JobId::const_new::<31>();
                assert_eq!(
                    port_late.dispatch(make_job(job_late, CapabilityId::const_new::<1>(), vec![])),
                    Ok(())
                );
                assert_eq!(port_late.poll_report(), Some(WorkerReport::Started { job: job_late }));
                assert_eq!(port_late.poll_report(), None);
                port_late.send_cancel(job_late);
                assert_eq!(
                    port_late.poll_report(),
                    Some(WorkerReport::Failed { job: job_late, reason: FailureKind::TimedOut })
                );
                assert_eq!(port_late.poll_report(), None);

                // Case 2: send_cancel arrives after Stopping(PollFailure), next poll's cancel
                // succeeds -> MUST emit TimedOut, never CancelAcknowledged or Cancelled.
                let handle_cancel = ScriptedHttpPollFailureHandle {
                    polls: VecDeque::from([Err(TransportError::TimedOut("deadline".to_owned()))]),
                    cancels: VecDeque::from([
                        Err(TransportError::IoFailed("busy".to_owned())),
                        Ok(()),
                    ]),
                };
                let mut port_cancel = ConcurrentOpenResponsesWorkerPort::new(
                    cfg,
                    OneShotHttpSpawner(Some(handle_cancel)),
                    Vec::new(),
                );
                let job_cancel = JobId::const_new::<32>();
                assert_eq!(
                    port_cancel.dispatch(make_job(
                        job_cancel,
                        CapabilityId::const_new::<1>(),
                        vec![]
                    )),
                    Ok(())
                );
                assert_eq!(
                    port_cancel.poll_report(),
                    Some(WorkerReport::Started { job: job_cancel })
                );
                assert_eq!(port_cancel.poll_report(), None);
                port_cancel.send_cancel(job_cancel);
                assert_eq!(
                    port_cancel.poll_report(),
                    Some(WorkerReport::Failed { job: job_cancel, reason: FailureKind::TimedOut })
                );
                assert_eq!(port_cancel.poll_report(), None);
            });
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn unknown_and_post_drain_cancels_keep_sync_llm_port_clean() {
            let checked = sample_config(false).map(|cfg| {
                let mut transport = FakeHttpTransport::new();
                transport.push_error(TransportError::IoFailed("boom".to_owned()));
                let mut port = OpenResponsesWorkerPort::new(cfg, transport, Vec::new());

                for raw in 1_000u64..1_050 {
                    if let Ok(unknown) = JobId::try_new(raw) {
                        port.send_cancel(unknown);
                    }
                }
                assert_eq!(port.retention_state(), symbiote_runtime::WorkerRetentionState::Clean);

                let j1 = JobId::const_new::<1>();
                assert_eq!(
                    port.dispatch(make_job(j1, CapabilityId::const_new::<1>(), vec![])),
                    Ok(())
                );
                assert_eq!(
                    port.retention_state(),
                    symbiote_runtime::WorkerRetentionState::RetainingWork
                );
                assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: j1 }));
                assert_eq!(
                    port.poll_report(),
                    Some(WorkerReport::Failed { job: j1, reason: FailureKind::CapabilityError })
                );
                assert_eq!(port.poll_report(), None);
                assert_eq!(port.retention_state(), symbiote_runtime::WorkerRetentionState::Clean);

                port.send_cancel(j1);
                assert_eq!(port.retention_state(), symbiote_runtime::WorkerRetentionState::Clean);
            });
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn concurrent_llm_port_enforces_wall_clock_deadline_via_manual_clock() {
            let checked = sample_config(false).map(|cfg| {
                let cfg = cfg.with_timeout_secs(TimeoutSecs::const_new::<2>());
                let clock = Arc::new(ManualClock::new());
                let cancelled = Arc::new(AtomicBool::new(false));
                let mut spawner = ScriptedHttpSpawner::default();
                spawner.next.push_back(Ok(ScriptedHttpHandle::new(None, Arc::clone(&cancelled))));

                let mut port = ConcurrentOpenResponsesWorkerPort::with_clock(
                    cfg,
                    spawner,
                    Arc::clone(&clock),
                    Vec::new(),
                );
                assert_eq!(port.clock().now(), MonotonicInstant::ZERO);

                let job = JobId::const_new::<1>();
                assert_eq!(
                    port.dispatch(make_job(job, CapabilityId::const_new::<1>(), vec![])),
                    Ok(())
                );
                assert_eq!(port.poll_report(), Some(WorkerReport::Started { job }));

                assert_eq!(clock.advance_millis(1_999), MonotonicInstant::from_millis(1_999));
                assert_eq!(port.poll_report(), None);
                assert!(!cancelled.load(AtomicOrdering::Acquire));
                assert_eq!(port.in_flight_count(), 1);

                assert_eq!(clock.advance_millis(1), MonotonicInstant::from_millis(2_000));
                assert_eq!(
                    port.poll_report(),
                    Some(WorkerReport::Failed { job, reason: FailureKind::TimedOut })
                );
                assert!(cancelled.load(AtomicOrdering::Acquire));
                assert_eq!(port.in_flight_count(), 0);
            });
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn send_cancel_does_not_overwrite_stopping_timed_out_state() {
            let checked = sample_config(false).map(|cfg| {
                let cfg = cfg.with_timeout_secs(TimeoutSecs::const_new::<1>());
                let clock = Arc::new(ManualClock::new());
                let cancelled = Arc::new(AtomicBool::new(false));
                let mut handle = ScriptedHttpHandle::new(None, Arc::clone(&cancelled));
                handle.cancel_results.push_back(Err(TransportError::IoFailed("busy".to_owned())));
                handle.cancel_results.push_back(Ok(()));

                let mut spawner = ScriptedHttpSpawner::default();
                spawner.next.push_back(Ok(handle));
                let mut port = ConcurrentOpenResponsesWorkerPort::with_clock(
                    cfg,
                    spawner,
                    Arc::clone(&clock),
                    Vec::new(),
                );

                let job = JobId::const_new::<1>();
                assert_eq!(
                    port.dispatch(make_job(job, CapabilityId::const_new::<1>(), vec![])),
                    Ok(())
                );
                assert_eq!(port.poll_report(), Some(WorkerReport::Started { job }));

                assert_eq!(clock.advance_millis(1_000), MonotonicInstant::from_millis(1_000));
                assert_eq!(port.poll_report(), None);
                assert_eq!(port.in_flight_count(), 1);

                // Late cancel must preserve Stopping(TimedOut).
                port.send_cancel(job);
                assert_eq!(
                    port.poll_report(),
                    Some(WorkerReport::Failed { job, reason: FailureKind::TimedOut })
                );
                assert_eq!(port.poll_report(), None);
                assert!(cancelled.load(AtomicOrdering::Acquire));
            });
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn stopping_state_cancel_retries_are_bounded_and_never_fabricate_cancel_ack() {
            #[derive(Clone)]
            struct CountingRefuseCancelHandle {
                cancel_calls: Arc<std::sync::atomic::AtomicUsize>,
                released: Arc<AtomicBool>,
            }
            impl SpawnedHttpRequest for CountingRefuseCancelHandle {
                fn try_poll(&mut self) -> Result<Option<HttpResponse>, TransportError> {
                    if self.released.load(AtomicOrdering::Acquire) {
                        Ok(Some(HttpResponse {
                            status_code: HttpStatusCode::const_new::<503>(),
                            body: String::new(),
                        }))
                    } else {
                        Ok(None)
                    }
                }
                fn cancel(&mut self) -> Result<(), TransportError> {
                    let _ = self.cancel_calls.fetch_add(1, AtomicOrdering::AcqRel);
                    Err(TransportError::IoFailed("refused".to_owned()))
                }
            }
            struct CountingRefuseSpawner(Option<CountingRefuseCancelHandle>);
            impl HttpTransportSpawner for CountingRefuseSpawner {
                type Handle = CountingRefuseCancelHandle;
                fn spawn_post_json(
                    &mut self,
                    _: &HttpRequest,
                ) -> Result<Self::Handle, TransportError> {
                    self.0.take().ok_or_else(|| TransportError::IoFailed("empty".to_owned()))
                }
            }

            let checked = sample_config(false).map(|cfg| {
                let cancel_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
                let released = Arc::new(AtomicBool::new(false));
                let spawner = CountingRefuseSpawner(Some(CountingRefuseCancelHandle {
                    cancel_calls: Arc::clone(&cancel_calls),
                    released: Arc::clone(&released),
                }));
                let mut port = ConcurrentOpenResponsesWorkerPort::new(cfg, spawner, Vec::new());

                let job = JobId::const_new::<1>();
                assert_eq!(
                    port.dispatch(make_job(job, CapabilityId::const_new::<1>(), vec![])),
                    Ok(())
                );
                assert_eq!(port.poll_report(), Some(WorkerReport::Started { job }));

                port.send_cancel(job);
                assert_eq!(cancel_calls.load(AtomicOrdering::Acquire), 1);

                // Exhaust all MAX_STOPPING_CANCEL_ATTEMPTS retries plus extra polls:
                // cancel() stops retrying and ownership/capacity stays held.
                for _ in 0..usize::from(MAX_STOPPING_CANCEL_ATTEMPTS) + 8 {
                    assert_eq!(port.poll_report(), None);
                    assert_eq!(port.in_flight_count(), 1);
                    assert_eq!(port.job_ownership(job), WorkerJobOwnership::Owned);
                    assert_eq!(
                        port.retention_state(),
                        symbiote_runtime::WorkerRetentionState::RetainingWork
                    );
                }
                assert_eq!(
                    cancel_calls.load(AtomicOrdering::Acquire),
                    1 + usize::from(MAX_STOPPING_CANCEL_ATTEMPTS)
                );

                // Once parked in UnconfirmedStop, send_cancel does not retry cancel().
                port.send_cancel(job);
                assert_eq!(
                    cancel_calls.load(AtomicOrdering::Acquire),
                    1 + usize::from(MAX_STOPPING_CANCEL_ATTEMPTS)
                );
                assert_eq!(port.in_flight_count(), 1);

                // Once the exchange finally terminates, poll_report emits the confirmed
                // terminal failure (never CancelAcknowledged) and releases capacity.
                released.store(true, AtomicOrdering::Release);
                assert_eq!(
                    port.poll_report(),
                    Some(WorkerReport::Failed { job, reason: FailureKind::CapabilityError })
                );
                assert_eq!(port.poll_report(), None);
                assert_eq!(port.in_flight_count(), 0);
                assert_eq!(port.job_ownership(job), WorkerJobOwnership::Unknown);
                assert_eq!(port.retention_state(), symbiote_runtime::WorkerRetentionState::Clean);
            });
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn unconfirmed_stop_uses_poll_stop_status_to_release_capacity_without_extra_cancels() {
            use crate::config::TimeoutSecs;
            use crate::transport::HttpStopStatus;

            #[derive(Clone)]
            struct StopStatusHttpHandle {
                cancel_calls: Arc<std::sync::atomic::AtomicUsize>,
                try_poll_calls: Arc<std::sync::atomic::AtomicUsize>,
                status: Arc<Mutex<HttpStopStatus>>,
            }
            impl SpawnedHttpRequest for StopStatusHttpHandle {
                fn try_poll(&mut self) -> Result<Option<HttpResponse>, TransportError> {
                    let _ = self.try_poll_calls.fetch_add(1, AtomicOrdering::AcqRel);
                    Err(TransportError::IoFailed("curl exited nonzero".to_owned()))
                }
                fn cancel(&mut self) -> Result<(), TransportError> {
                    let _ = self.cancel_calls.fetch_add(1, AtomicOrdering::AcqRel);
                    Err(TransportError::IoFailed("EPERM".to_owned()))
                }
                fn poll_stop_status(&mut self) -> HttpStopStatus {
                    self.status.lock().map_or(HttpStopStatus::Inconclusive, |guard| guard.clone())
                }
            }
            struct StopStatusHttpSpawner(Option<StopStatusHttpHandle>);
            impl HttpTransportSpawner for StopStatusHttpSpawner {
                type Handle = StopStatusHttpHandle;
                fn spawn_post_json(
                    &mut self,
                    _: &HttpRequest,
                ) -> Result<Self::Handle, TransportError> {
                    self.0.take().ok_or(TransportError::NoScriptedResponse)
                }
            }

            let checked = sample_config(false).map(|cfg| {
                let cfg = cfg.with_timeout_secs(TimeoutSecs::const_new::<2>());
                let cancel_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
                let try_poll_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
                let status = Arc::new(Mutex::new(HttpStopStatus::StillRunning));
                let clock = Arc::new(ManualClock::new());
                let mut port = ConcurrentOpenResponsesWorkerPort::with_clock(
                    cfg,
                    StopStatusHttpSpawner(Some(StopStatusHttpHandle {
                        cancel_calls: Arc::clone(&cancel_calls),
                        try_poll_calls: Arc::clone(&try_poll_calls),
                        status: Arc::clone(&status),
                    })),
                    Arc::clone(&clock),
                    Vec::new(),
                );
                let job = JobId::const_new::<192>();
                assert_eq!(
                    port.dispatch(make_job(job, CapabilityId::const_new::<1>(), vec![])),
                    Ok(())
                );
                assert_eq!(port.poll_report(), Some(WorkerReport::Started { job }));

                port.send_cancel(job);
                for _ in 0..usize::from(MAX_STOPPING_CANCEL_ATTEMPTS) + 6 {
                    assert_eq!(port.poll_report(), None);
                }
                assert_eq!(
                    cancel_calls.load(AtomicOrdering::Acquire),
                    1 + usize::from(MAX_STOPPING_CANCEL_ATTEMPTS)
                );
                assert_eq!(try_poll_calls.load(AtomicOrdering::Acquire), 0);
                assert_eq!(port.in_flight_count(), 1);

                // Inconclusive keeps capacity held without extra cancels.
                if let Ok(mut guard) = status.lock() {
                    *guard = HttpStopStatus::Inconclusive;
                }
                assert_eq!(port.poll_report(), None);
                assert_eq!(port.in_flight_count(), 1);

                // ConfirmedStopped after deadline emits TimedOut and frees capacity.
                assert_eq!(clock.advance_millis(2_500), MonotonicInstant::from_millis(2_500));
                if let Ok(mut guard) = status.lock() {
                    *guard = HttpStopStatus::ConfirmedStopped;
                }
                assert_eq!(
                    port.poll_report(),
                    Some(WorkerReport::Failed { job, reason: FailureKind::TimedOut })
                );
                assert_eq!(port.in_flight_count(), 0);
                assert_eq!(port.job_ownership(job), WorkerJobOwnership::Unknown);
                assert_eq!(
                    cancel_calls.load(AtomicOrdering::Acquire),
                    1 + usize::from(MAX_STOPPING_CANCEL_ATTEMPTS)
                );
                assert_eq!(try_poll_calls.load(AtomicOrdering::Acquire), 0);
            });
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn threaded_http_cancel_retains_capacity_until_worker_thread_exits() {
            use crate::transport::{HttpStatusCode, HttpTransport};

            #[derive(Clone)]
            struct GatedHttpTransport {
                entered: Arc<Barrier>,
                release: Arc<Barrier>,
            }
            impl HttpTransport for GatedHttpTransport {
                fn post_json(&mut self, _: &HttpRequest) -> Result<HttpResponse, TransportError> {
                    let _ = self.entered.wait();
                    let _ = self.release.wait();
                    Ok(HttpResponse { status_code: HttpStatusCode::OK, body: "{}".to_owned() })
                }
            }

            let checked = sample_config(false).map(|cfg| {
                let entered = Arc::new(Barrier::new(2));
                let release = Arc::new(Barrier::new(2));
                let mut port = ConcurrentOpenResponsesWorkerPort::from_transport(
                    cfg,
                    GatedHttpTransport {
                        entered: Arc::clone(&entered),
                        release: Arc::clone(&release),
                    },
                    Vec::new(),
                );
                let job = JobId::const_new::<193>();
                assert_eq!(
                    port.dispatch(make_job(job, CapabilityId::const_new::<1>(), vec![])),
                    Ok(())
                );
                assert_eq!(port.poll_report(), Some(WorkerReport::Started { job }));

                let _ = entered.wait();

                // Cancel while the worker thread is still blocked on the barrier:
                // capacity and ownership MUST remain occupied until the thread exits.
                port.send_cancel(job);
                for _ in 0..usize::from(MAX_STOPPING_CANCEL_ATTEMPTS) + 4 {
                    assert_eq!(port.poll_report(), None);
                    assert_eq!(port.in_flight_count(), 1);
                    assert_eq!(port.job_ownership(job), WorkerJobOwnership::Owned);
                    assert_eq!(
                        port.retention_state(),
                        symbiote_runtime::WorkerRetentionState::RetainingWork
                    );
                }

                // Release the worker thread; once it exits, cancellation completes.
                let _ = release.wait();
                assert_eq!(
                    poll_next_report(&mut port, Duration::from_secs(5)),
                    Some(WorkerReport::CancelAcknowledged { job })
                );
                assert_eq!(
                    port.poll_report(),
                    Some(WorkerReport::Failed { job, reason: FailureKind::Cancelled })
                );
                assert_eq!(port.in_flight_count(), 0);
                assert_eq!(port.job_ownership(job), WorkerJobOwnership::Unknown);
                assert_eq!(port.retention_state(), symbiote_runtime::WorkerRetentionState::Clean);
            });
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn poll_crossing_deadline_classifies_late_http_response_as_timed_out_without_extra_cancel()
        {
            use crate::config::TimeoutSecs;
            use crate::transport::HttpStatusCode;

            struct ClockAdvancingHttpHandle {
                clock: Arc<ManualClock>,
                advance_ms: u64,
                cancel_calls: Arc<std::sync::atomic::AtomicUsize>,
                return_response: bool,
            }
            impl SpawnedHttpRequest for ClockAdvancingHttpHandle {
                fn try_poll(&mut self) -> Result<Option<HttpResponse>, TransportError> {
                    let _ = self.clock.advance_millis(self.advance_ms);
                    if !self.return_response {
                        return Ok(None);
                    }
                    let body = r#"{"id":"resp_late","status":"completed","output":[{"type":"message","role":"assistant","status":"completed","content":[{"type":"output_text","text":"{\"outcome\":1,\"context_delta\":[\"late\"]}"}]}]}"#.to_owned();
                    Ok(Some(HttpResponse { status_code: HttpStatusCode::OK, body }))
                }
                fn cancel(&mut self) -> Result<(), TransportError> {
                    let _ = self.cancel_calls.fetch_add(1, AtomicOrdering::AcqRel);
                    Ok(())
                }
            }
            struct ClockAdvancingHttpSpawner(VecDeque<ClockAdvancingHttpHandle>);
            impl HttpTransportSpawner for ClockAdvancingHttpSpawner {
                type Handle = ClockAdvancingHttpHandle;
                fn spawn_post_json(
                    &mut self,
                    _: &HttpRequest,
                ) -> Result<Self::Handle, TransportError> {
                    self.0.pop_front().ok_or(TransportError::NoScriptedResponse)
                }
            }

            let checked = sample_config(false).map(|cfg| {
                let cfg = cfg.with_timeout_secs(TimeoutSecs::const_new::<2>());
                // Case 1: try_poll crosses deadline while returning Ok(Some(response)).
                let clock = Arc::new(ManualClock::new());
                let cancel_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
                let mut port = ConcurrentOpenResponsesWorkerPort::with_clock(
                    cfg.clone(),
                    ClockAdvancingHttpSpawner(VecDeque::from([ClockAdvancingHttpHandle {
                        clock: Arc::clone(&clock),
                        advance_ms: 5,
                        cancel_calls: Arc::clone(&cancel_calls),
                        return_response: true,
                    }])),
                    Arc::clone(&clock),
                    Vec::new(),
                );
                let j1 = JobId::const_new::<194>();
                assert_eq!(
                    port.dispatch(make_job(j1, CapabilityId::const_new::<1>(), vec![])),
                    Ok(())
                );
                assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: j1 }));
                assert_eq!(clock.advance_millis(1_999), MonotonicInstant::from_millis(1_999));
                assert_eq!(
                    port.poll_report(),
                    Some(WorkerReport::Failed { job: j1, reason: FailureKind::TimedOut })
                );
                assert_eq!(port.in_flight_count(), 0);
                assert_eq!(cancel_calls.load(AtomicOrdering::Acquire), 0);

                // Case 2: First job advances clock past second job's deadline during traversal.
                let clock2 = Arc::new(ManualClock::new());
                let cancels_a = Arc::new(std::sync::atomic::AtomicUsize::new(0));
                let cancels_b = Arc::new(std::sync::atomic::AtomicUsize::new(0));
                let mut port2 = ConcurrentOpenResponsesWorkerPort::with_clock(
                    cfg,
                    ClockAdvancingHttpSpawner(VecDeque::from([
                        ClockAdvancingHttpHandle {
                            clock: Arc::clone(&clock2),
                            advance_ms: 10,
                            cancel_calls: Arc::clone(&cancels_a),
                            return_response: false,
                        },
                        ClockAdvancingHttpHandle {
                            clock: Arc::clone(&clock2),
                            advance_ms: 0,
                            cancel_calls: Arc::clone(&cancels_b),
                            return_response: true,
                        },
                    ])),
                    Arc::clone(&clock2),
                    Vec::new(),
                );
                let (ja, jb) = (JobId::const_new::<195>(), JobId::const_new::<196>());
                for job in [ja, jb] {
                    assert_eq!(
                        port2.dispatch(make_job(job, CapabilityId::const_new::<1>(), vec![])),
                        Ok(())
                    );
                    assert_eq!(port2.poll_report(), Some(WorkerReport::Started { job }));
                }
                assert_eq!(clock2.advance_millis(1_995), MonotonicInstant::from_millis(1_995));
                assert_eq!(
                    port2.poll_report(),
                    Some(WorkerReport::Failed { job: jb, reason: FailureKind::TimedOut })
                );
                assert_eq!(cancels_b.load(AtomicOrdering::Acquire), 1);
            });
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn concurrent_port_enforces_propagated_deadline_across_persistence_and_spawn_lag() {
            use symbiote_runtime::{EpochMillis, JobDeadlineTarget};

            struct SlowHttpHandle {
                response: Option<HttpResponse>,
            }

            impl SpawnedHttpRequest for SlowHttpHandle {
                fn try_poll(&mut self) -> Result<Option<HttpResponse>, TransportError> {
                    Ok(self.response.take())
                }

                fn cancel(&mut self) -> Result<(), TransportError> {
                    Ok(())
                }
            }

            struct LaggyBudgetHttpSpawner {
                cap: TimeoutSecs,
                clock: Arc<ManualClock>,
                spawn_lag_ms: u64,
                observed: Vec<(TimeoutSecs, u64)>,
            }

            impl HttpTransportSpawner for LaggyBudgetHttpSpawner {
                type Handle = SlowHttpHandle;

                fn max_timeout_secs(&self) -> Option<TimeoutSecs> {
                    Some(self.cap)
                }

                fn spawn_post_json(
                    &mut self,
                    _request: &HttpRequest,
                ) -> Result<Self::Handle, TransportError> {
                    let _ = self.clock.advance_millis(self.spawn_lag_ms);
                    Ok(SlowHttpHandle {
                        response: Some(HttpResponse {
                            status_code: HttpStatusCode::OK,
                            body: completed_envelope(r#"{"outcome":1,"context_delta":["late"]}"#),
                        }),
                    })
                }

                fn spawn_post_json_with_budget(
                    &mut self,
                    request: &HttpRequest,
                    budget_ms: u64,
                ) -> Result<Self::Handle, TransportError> {
                    self.observed.push((request.timeout_secs, budget_ms));
                    self.spawn_post_json(request)
                }
            }

            let checked = sample_config(false).map(|mut cfg| {
                let origin = EpochMillis::from_millis(1_700_000_000_000);
                let clock = Arc::new(ManualClock::at_epoch(MonotonicInstant::ZERO, origin));
                cfg.timeout_secs = TimeoutSecs::const_new::<10>();
                let cap = TimeoutSecs::const_new::<1>();
                let spawner = LaggyBudgetHttpSpawner {
                    cap,
                    clock: Arc::clone(&clock),
                    spawn_lag_ms: 100,
                    observed: Vec::new(),
                };
                let mut port = ConcurrentOpenResponsesWorkerPort::with_clock(
                    cfg,
                    spawner,
                    Arc::clone(&clock),
                    Vec::new(),
                );

                let target = JobDeadlineTarget {
                    scope: ROOT_SCOPE_ID,
                    transition: TransitionId::const_new::<1>(),
                    capability: CapabilityId::const_new::<1>(),
                };
                let durable_deadline = port.next_job_deadline(target);
                assert_eq!(durable_deadline, Some(origin.saturating_add_millis(1_000)));

                // Persistence lag 800 ms + spawn lag 100 ms; live deadline stays at 1_000 ms.
                let _ = clock.advance_millis(800);
                let j1 = JobId::const_new::<1>();
                let mut job1 = make_job(j1, CapabilityId::const_new::<1>(), vec!["seed"]);
                job1.deadline_epoch_ms = durable_deadline;
                assert_eq!(port.dispatch(job1), Ok(()));
                assert_eq!(port.spawner().observed, vec![(cap, 200)]);
                assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: j1 }));

                let _ = clock.advance_millis(200);
                assert_eq!(
                    port.poll_report(),
                    Some(WorkerReport::Failed { job: j1, reason: FailureKind::TimedOut })
                );
                assert_eq!(port.in_flight_count(), 0);

                // Pre-expired job fails TimedOut immediately without spawning.
                let j2 = JobId::const_new::<2>();
                let mut job2 = make_job(j2, CapabilityId::const_new::<1>(), vec!["expired"]);
                job2.deadline_epoch_ms = durable_deadline;
                assert_eq!(port.dispatch(job2), Ok(()));
                assert_eq!(port.spawner().observed.len(), 1);
                assert_eq!(
                    port.poll_report(),
                    Some(WorkerReport::Failed { job: j2, reason: FailureKind::TimedOut })
                );
                assert_eq!(port.in_flight_count(), 0);
            });
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn open_responses_workers_embed_strict_schema_matching_text_format() {
            let checked = sample_config(false).map(|cfg| {
                let expected = symbiote_adapter_cli::provider_response_openai_strict_schema();
                let marker = "Return only one JSON object matching this schema:\n";
                let ok_body = serde_json::json!({
                    "id": "resp_schema_parity",
                    "status": "completed",
                    "output": [{
                        "type": "message",
                        "content": [{
                            "type": "output_text",
                            "text": "{\"outcome\":1,\"context_delta\":[\"ok\"],\"expansion\":null}"
                        }]
                    }]
                })
                .to_string();

                let mut sync_transport = FakeHttpTransport::new();
                sync_transport.push_json_ok(ok_body.clone());
                let mut sync_port =
                    OpenResponsesWorkerPort::new(cfg.clone(), sync_transport, Vec::new());
                let sync_job =
                    make_job(JobId::const_new::<1>(), CapabilityId::const_new::<1>(), vec![]);
                assert_eq!(sync_port.dispatch(sync_job), Ok(()));
                assert_eq!(
                    sync_port.poll_report(),
                    Some(WorkerReport::Started { job: JobId::const_new::<1>() })
                );
                assert!(matches!(sync_port.poll_report(), Some(WorkerReport::Succeeded { .. })));

                let mut conc_transport = FakeHttpTransport::new();
                conc_transport.push_json_ok(ok_body);
                let mut conc_port = ConcurrentOpenResponsesWorkerPort::from_transport(
                    cfg,
                    conc_transport,
                    Vec::new(),
                );
                let conc_job =
                    make_job(JobId::const_new::<2>(), CapabilityId::const_new::<1>(), vec![]);
                assert_eq!(conc_port.dispatch(conc_job), Ok(()));
                assert_eq!(
                    conc_port.poll_report(),
                    Some(WorkerReport::Started { job: JobId::const_new::<2>() })
                );
                let conc_terminal = loop {
                    if let Some(report) = conc_port.poll_report() {
                        break report;
                    }
                    std::thread::yield_now();
                };
                assert!(matches!(conc_terminal, WorkerReport::Succeeded { .. }));

                for recorded in
                    [sync_port.transport().recorded(), conc_port.spawner().transport().recorded()]
                {
                    assert_eq!(recorded.len(), 1);
                    let request_json =
                        serde_json::from_str::<serde_json::Value>(recorded[0].body.as_str()).ok();
                    let text_format_schema = request_json
                        .as_ref()
                        .and_then(|v| v.pointer("/text/format/schema"))
                        .cloned();
                    let prompt_schema = request_json
                        .as_ref()
                        .and_then(|v| v.get("input"))
                        .and_then(serde_json::Value::as_str)
                        .and_then(|prompt| prompt.split_once(marker))
                        .and_then(|(_, body)| serde_json::from_str::<serde_json::Value>(body).ok());

                    assert_eq!(text_format_schema.as_ref(), Some(&expected));
                    assert_eq!(prompt_schema, text_format_schema);
                    let input_port =
                        prompt_schema.as_ref().and_then(|s| s.pointer("/$defs/InputPort"));
                    let required = input_port
                        .and_then(|d| d.get("required"))
                        .and_then(serde_json::Value::as_array);
                    assert!(required.is_some_and(|req| req.contains(&serde_json::json!("guard"))));
                    assert!(
                        input_port
                            .and_then(|d| d.pointer("/properties/guard/anyOf"))
                            .and_then(serde_json::Value::as_array)
                            .is_some_and(|variants| {
                                variants.iter().any(|v| v == &serde_json::json!({"type": "null"}))
                            })
                    );
                }
            });
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn repeated_send_cancel_consumes_llm_stop_retry_budget() {
            #[derive(Clone)]
            struct CountingFailCancelHandle {
                cancel_calls: Arc<std::sync::atomic::AtomicUsize>,
            }
            impl SpawnedHttpRequest for CountingFailCancelHandle {
                fn try_poll(&mut self) -> Result<Option<HttpResponse>, TransportError> {
                    Ok(None)
                }
                fn cancel(&mut self) -> Result<(), TransportError> {
                    let _ = self.cancel_calls.fetch_add(1, AtomicOrdering::AcqRel);
                    Err(TransportError::IoFailed("refused".to_owned()))
                }
            }
            struct SingleSpawner(Option<CountingFailCancelHandle>);
            impl HttpTransportSpawner for SingleSpawner {
                type Handle = CountingFailCancelHandle;
                fn spawn_post_json(
                    &mut self,
                    _: &HttpRequest,
                ) -> Result<Self::Handle, TransportError> {
                    self.0.take().ok_or_else(|| TransportError::IoFailed("empty".to_owned()))
                }
            }

            let checked = sample_config(false).map(|cfg| {
                let cancel_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
                let mut port = ConcurrentOpenResponsesWorkerPort::new(
                    cfg,
                    SingleSpawner(Some(CountingFailCancelHandle {
                        cancel_calls: Arc::clone(&cancel_calls),
                    })),
                    Vec::new(),
                );
                let job = JobId::const_new::<1>();
                assert_eq!(
                    port.dispatch(make_job(job, CapabilityId::const_new::<1>(), vec![])),
                    Ok(())
                );
                assert_eq!(port.poll_report(), Some(WorkerReport::Started { job }));

                for _ in 0..usize::from(MAX_STOPPING_CANCEL_ATTEMPTS) + 10 {
                    port.send_cancel(job);
                }
                assert_eq!(
                    cancel_calls.load(AtomicOrdering::Acquire),
                    1 + usize::from(MAX_STOPPING_CANCEL_ATTEMPTS)
                );
                assert_eq!(port.poll_report(), None);
                assert_eq!(
                    cancel_calls.load(AtomicOrdering::Acquire),
                    1 + usize::from(MAX_STOPPING_CANCEL_ATTEMPTS)
                );
                assert_eq!(port.in_flight_count(), 1);
                assert_eq!(port.job_ownership(job), WorkerJobOwnership::Owned);
            });
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn late_poll_after_deadline_rejects_succeeding_http_response() {
            let checked = sample_config(false).map(|cfg| {
                let cfg = cfg.with_timeout_secs(TimeoutSecs::const_new::<2>());
                let clock = Arc::new(ManualClock::new());
                let cancelled = Arc::new(AtomicBool::new(false));
                let ready = HttpResponse {
                    status_code: HttpStatusCode::OK,
                    body: completed_envelope(r#"{"outcome":1,"context_delta":["late"]}"#),
                };
                let mut spawner = ScriptedHttpSpawner::default();
                spawner.next.push_back(Ok(ScriptedHttpHandle::new(
                    Some(Ok(ready)),
                    Arc::clone(&cancelled),
                )));

                let mut port = ConcurrentOpenResponsesWorkerPort::with_clock(
                    cfg,
                    spawner,
                    Arc::clone(&clock),
                    Vec::new(),
                );

                let job = JobId::const_new::<1>();
                assert_eq!(
                    port.dispatch(make_job(job, CapabilityId::const_new::<1>(), vec![])),
                    Ok(())
                );
                assert_eq!(port.poll_report(), Some(WorkerReport::Started { job }));

                assert_eq!(clock.advance_millis(2_500), MonotonicInstant::from_millis(2_500));
                assert_eq!(
                    port.poll_report(),
                    Some(WorkerReport::Failed { job, reason: FailureKind::TimedOut })
                );
                assert!(cancelled.load(AtomicOrdering::Acquire));
                assert_eq!(port.in_flight_count(), 0);
            });
            assert_eq!(checked, Some(()));
        }

        struct CappedBlockingTransport {
            ceiling: TimeoutSecs,
            gate: Option<(std::sync::mpsc::SyncSender<()>, std::sync::mpsc::Receiver<()>)>,
        }

        impl HttpTransport for CappedBlockingTransport {
            fn max_timeout_secs(&self) -> Option<TimeoutSecs> {
                Some(self.ceiling)
            }

            fn post_json(&mut self, _req: &HttpRequest) -> Result<HttpResponse, TransportError> {
                if let Some((entered_tx, release_rx)) = self.gate.take() {
                    let _ = entered_tx.send(());
                    let _ = release_rx.recv();
                }
                Ok(HttpResponse {
                    status_code: HttpStatusCode::OK,
                    body: json!({
                        "id": "resp_nonblocking",
                        "status": "completed",
                        "output": [{
                            "type": "message",
                            "content": [{
                                "type": "output_text",
                                "text": r#"{"outcome":1,"context_delta":["done"]}"#
                            }]
                        }]
                    })
                    .to_string(),
                })
            }
        }

        #[test]
        fn next_job_deadline_does_not_block_while_shared_transport_mutex_is_held() {
            use std::sync::mpsc;

            use symbiote_runtime::{EpochMillis, JobDeadlineTarget};

            use crate::transport::{SharedHttpTransport, ThreadedHttpTransportSpawner};

            let checked = sample_config(false)
                .zip(TimeoutSecs::try_new(4).ok())
                .zip(TimeoutSecs::try_new(30).ok())
                .map(|((cfg, ceiling), cfg_timeout)| {
                    let origin = EpochMillis::from_millis(1_700_000_000_000);
                    let clock = Arc::new(ManualClock::at_epoch(MonotonicInstant::ZERO, origin));
                    let (entered_tx, entered_rx) = mpsc::sync_channel::<()>(1);
                    let (release_tx, release_rx) = mpsc::sync_channel::<()>(1);
                    let shared = SharedHttpTransport::new(CappedBlockingTransport {
                        ceiling,
                        gate: Some((entered_tx, release_rx)),
                    });
                    let spawner = ThreadedHttpTransportSpawner::new(shared.clone());
                    let mut port = ConcurrentOpenResponsesWorkerPort::with_clock(
                        cfg.clone().with_timeout_secs(cfg_timeout),
                        spawner,
                        Arc::clone(&clock),
                        Vec::new(),
                    );
                    let sync_port = OpenResponsesWorkerPort::with_clock(
                        cfg.with_timeout_secs(cfg_timeout),
                        shared.clone(),
                        Arc::clone(&clock),
                        Vec::new(),
                    );

                    let job_a = JobId::const_new::<1>();
                    let job_b = JobId::const_new::<2>();
                    assert_eq!(
                        port.dispatch(make_job(job_a, CapabilityId::const_new::<1>(), vec![])),
                        Ok(())
                    );
                    assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: job_a }));
                    assert_eq!(entered_rx.recv_timeout(Duration::from_secs(5)), Ok(()));

                    // While Job A holds the execution mutex, ceiling remains identical lock-free
                    // on the transport, sync worker, concurrent worker, and newly built spawners.
                    let target_b = JobDeadlineTarget {
                        scope: ROOT_SCOPE_ID,
                        transition: TransitionId::const_new::<2>(),
                        capability: CapabilityId::const_new::<2>(),
                    };
                    let expected_deadline = Some(origin.saturating_add_millis(4_000));
                    assert_eq!(shared.max_timeout_secs(), Some(ceiling));
                    assert_eq!(sync_port.next_job_deadline(target_b), expected_deadline);
                    assert_eq!(port.next_job_deadline(target_b), expected_deadline);
                    let contended_spawner = ThreadedHttpTransportSpawner::new(shared.clone());
                    assert_eq!(contended_spawner.max_timeout_secs(), Some(ceiling));
                    assert_eq!(
                        port.dispatch(make_job(job_b, CapabilityId::const_new::<2>(), vec![])),
                        Ok(())
                    );
                    assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: job_b }));

                    let _ = release_tx.send(());
                    let mut finished = 0usize;
                    let wait_limit = Instant::now() + Duration::from_secs(5);
                    while finished < 2 {
                        assert!(Instant::now() < wait_limit, "timed out waiting for HTTP jobs");
                        if let Some(WorkerReport::Succeeded { .. }) = port.poll_report() {
                            finished += 1;
                        } else {
                            thread::sleep(Duration::from_millis(1));
                        }
                    }
                    assert_eq!(port.in_flight_count(), 0);
                    assert_eq!(shared.max_timeout_secs(), Some(ceiling));
                    assert_eq!(sync_port.next_job_deadline(target_b), expected_deadline);
                });
            assert_eq!(checked, Some(()));
        }

        struct GatedUnconfirmedHttpHandle(Arc<std::sync::atomic::AtomicU8>);

        impl SpawnedHttpRequest for GatedUnconfirmedHttpHandle {
            fn try_poll(&mut self) -> Result<Option<HttpResponse>, TransportError> {
                Ok(None)
            }

            fn cancel(&mut self) -> Result<(), TransportError> {
                Err(TransportError::IoFailed("EPERM".to_owned()))
            }

            fn poll_stop_status(&mut self) -> crate::transport::HttpStopStatus {
                match self.0.load(std::sync::atomic::Ordering::Acquire) {
                    0 => crate::transport::HttpStopStatus::StillRunning,
                    1 => crate::transport::HttpStopStatus::Inconclusive,
                    _ => crate::transport::HttpStopStatus::ConfirmedStopped,
                }
            }
        }

        #[test]
        fn sync_open_responses_worker_retains_capacity_until_unconfirmed_stop_confirms() {
            use std::sync::atomic::{AtomicU8, Ordering};

            use symbiote_runtime::WorkerRetentionState;

            struct UnconfirmedSyncTransport {
                clock: Arc<ManualClock>,
                advance_ms: u64,
                state: Arc<AtomicU8>,
            }

            impl HttpTransport for UnconfirmedSyncTransport {
                fn post_json(
                    &mut self,
                    _req: &HttpRequest,
                ) -> Result<HttpResponse, TransportError> {
                    Err(TransportError::UnconfirmedTermination("EPERM".to_owned()))
                }

                fn post_json_with_stop_handle(
                    &mut self,
                    _req: &HttpRequest,
                    _budget_ms: Option<u64>,
                    _cancelled: Option<&std::sync::atomic::AtomicBool>,
                ) -> Result<Option<HttpResponse>, crate::transport::TransportFailure>
                {
                    if self.advance_ms > 0 {
                        let _ = self.clock.advance_millis(self.advance_ms);
                    }
                    Err(crate::transport::TransportFailure::with_unconfirmed_stop(
                        TransportError::UnconfirmedTermination("EPERM".to_owned()),
                        crate::transport::BoxedSpawnedHttpRequest::new(Box::new(
                            GatedUnconfirmedHttpHandle(Arc::clone(&self.state)),
                        )),
                    ))
                }
            }

            let checked =
                sample_config(false).zip(TimeoutSecs::try_new(2).ok()).map(|(cfg, timeout)| {
                    let clock = Arc::new(ManualClock::new());
                    let state = Arc::new(AtomicU8::new(0));
                    let mut port = OpenResponsesWorkerPort::with_clock(
                        cfg.clone().with_timeout_secs(timeout),
                        UnconfirmedSyncTransport {
                            clock: Arc::clone(&clock),
                            advance_ms: 5_000,
                            state: Arc::clone(&state),
                        },
                        Arc::clone(&clock),
                        Vec::new(),
                    );
                    let job = JobId::const_new::<1>();
                    assert_eq!(
                        port.dispatch(make_job(job, CapabilityId::const_new::<1>(), vec![])),
                        Ok(())
                    );
                    assert_eq!(port.poll_report(), Some(WorkerReport::Started { job }));
                    assert_eq!(port.poll_report(), None);
                    assert_eq!(port.job_ownership(job), WorkerJobOwnership::Owned);
                    assert_eq!(port.retention_state(), WorkerRetentionState::RetainingWork);
                    port.send_cancel(job);
                    assert_eq!(port.poll_report(), None);
                    state.store(1, Ordering::Release);
                    assert_eq!(port.poll_report(), None);

                    state.store(2, Ordering::Release);
                    assert_eq!(
                        port.poll_report(),
                        Some(WorkerReport::Failed { job, reason: FailureKind::TimedOut })
                    );
                    assert_eq!(port.job_ownership(job), WorkerJobOwnership::Unknown);
                    assert_eq!(port.retention_state(), WorkerRetentionState::Clean);

                    // Non-expired UnconfirmedTermination reports CapabilityError after stop confirms.
                    let clock_init = Arc::new(ManualClock::at_epoch(
                        MonotonicInstant::ZERO,
                        symbiote_kernel::EpochMillis::from_millis(1_000),
                    ));
                    let state_init = Arc::new(AtomicU8::new(0));
                    let mut init_port = OpenResponsesWorkerPort::with_clock(
                        cfg.with_timeout_secs(timeout),
                        UnconfirmedSyncTransport {
                            clock: Arc::clone(&clock_init),
                            advance_ms: 0,
                            state: Arc::clone(&state_init),
                        },
                        Arc::clone(&clock_init),
                        Vec::new(),
                    );
                    let job2 = JobId::const_new::<2>();
                    let mut dispatched2 = make_job(job2, CapabilityId::const_new::<1>(), vec![]);
                    dispatched2.deadline_epoch_ms =
                        Some(symbiote_kernel::EpochMillis::from_millis(3_000));
                    assert_eq!(init_port.dispatch(dispatched2), Ok(()));
                    assert_eq!(init_port.poll_report(), Some(WorkerReport::Started { job: job2 }));
                    assert_eq!(init_port.poll_report(), None);
                    state_init.store(2, Ordering::Release);
                    assert_eq!(
                        init_port.poll_report(),
                        Some(WorkerReport::Failed {
                            job: job2,
                            reason: FailureKind::CapabilityError,
                        })
                    );
                    assert_eq!(init_port.retention_state(), WorkerRetentionState::Clean);
                });
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn concurrent_open_responses_worker_retains_capacity_on_unconfirmed_spawn_init_error() {
            use std::sync::atomic::{AtomicU8, Ordering};

            use symbiote_runtime::WorkerRetentionState;

            struct InitFailHttpSpawner {
                state: Arc<AtomicU8>,
            }

            impl HttpTransportSpawner for InitFailHttpSpawner {
                type Handle = GatedUnconfirmedHttpHandle;

                fn spawn_post_json(
                    &mut self,
                    _req: &HttpRequest,
                ) -> Result<Self::Handle, TransportError> {
                    Err(TransportError::UnconfirmedTermination("init EPERM".to_owned()))
                }

                fn spawn_post_json_with_stop_handle(
                    &mut self,
                    _req: &HttpRequest,
                    _budget_ms: Option<u64>,
                ) -> Result<Self::Handle, crate::transport::TransportFailure> {
                    Err(crate::transport::TransportFailure::with_unconfirmed_stop(
                        TransportError::UnconfirmedTermination("init EPERM".to_owned()),
                        crate::transport::BoxedSpawnedHttpRequest::new(Box::new(
                            GatedUnconfirmedHttpHandle(Arc::clone(&self.state)),
                        )),
                    ))
                }
            }

            let checked = sample_config(false).map(|cfg| {
                let state = Arc::new(AtomicU8::new(0));
                let mut port = ConcurrentOpenResponsesWorkerPort::new(
                    cfg,
                    InitFailHttpSpawner { state: Arc::clone(&state) },
                    Vec::new(),
                );
                let job = JobId::const_new::<2>();
                assert_eq!(
                    port.dispatch(make_job(job, CapabilityId::const_new::<1>(), vec![])),
                    Ok(())
                );
                assert_eq!(port.poll_report(), Some(WorkerReport::Started { job }));
                assert_eq!(port.in_flight_count(), 1);
                assert_eq!(port.job_ownership(job), WorkerJobOwnership::Owned);
                assert_eq!(port.retention_state(), WorkerRetentionState::RetainingWork);
                port.send_cancel(job);
                assert_eq!(port.poll_report(), None);

                state.store(2, Ordering::Release);
                assert_eq!(
                    port.poll_report(),
                    Some(WorkerReport::Failed { job, reason: FailureKind::CapabilityError })
                );
                assert_eq!(port.in_flight_count(), 0);
                assert_eq!(port.retention_state(), WorkerRetentionState::Clean);
            });
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn sync_open_responses_worker_retains_live_stop_handle_for_non_unconfirmed_error() {
            use std::sync::atomic::{AtomicU8, Ordering};

            use symbiote_runtime::WorkerRetentionState;

            struct IoPipeHttpRunner {
                state: Arc<AtomicU8>,
                terminal_unconfirmed: bool,
            }

            impl HttpTransport for IoPipeHttpRunner {
                fn post_json(
                    &mut self,
                    _req: &HttpRequest,
                ) -> Result<HttpResponse, TransportError> {
                    Err(TransportError::IoFailed("pipe".to_owned()))
                }

                fn post_json_with_stop_handle(
                    &mut self,
                    _req: &HttpRequest,
                    _budget_ms: Option<u64>,
                    _cancelled: Option<&std::sync::atomic::AtomicBool>,
                ) -> Result<Option<HttpResponse>, crate::transport::TransportFailure>
                {
                    if self.terminal_unconfirmed {
                        Err(crate::transport::TransportFailure::Terminal(
                            TransportError::UnconfirmedTermination("direct terminal".to_owned()),
                        ))
                    } else {
                        Err(crate::transport::TransportFailure::with_unconfirmed_stop(
                            TransportError::IoFailed("pipe".to_owned()),
                            crate::transport::BoxedSpawnedHttpRequest::new(Box::new(
                                GatedUnconfirmedHttpHandle(Arc::clone(&self.state)),
                            )),
                        ))
                    }
                }
            }

            let checked = sample_config(false).map(|cfg| {
                let state = Arc::new(AtomicU8::new(0));
                let mut port = OpenResponsesWorkerPort::new(
                    cfg.clone(),
                    IoPipeHttpRunner { state: Arc::clone(&state), terminal_unconfirmed: false },
                    Vec::new(),
                );
                let job = JobId::const_new::<10>();
                assert_eq!(
                    port.dispatch(make_job(job, CapabilityId::const_new::<1>(), vec![])),
                    Ok(())
                );
                assert_eq!(port.poll_report(), Some(WorkerReport::Started { job }));
                assert_eq!(port.poll_report(), None);
                assert_eq!(port.job_ownership(job), WorkerJobOwnership::Owned);
                assert_eq!(port.retention_state(), WorkerRetentionState::RetainingWork);
                state.store(2, Ordering::Release);
                assert_eq!(
                    port.poll_report(),
                    Some(WorkerReport::Failed { job, reason: FailureKind::CapabilityError })
                );
                assert_eq!(port.job_ownership(job), WorkerJobOwnership::Unknown);
                assert_eq!(port.retention_state(), WorkerRetentionState::Clean);

                let mut conservative = OpenResponsesWorkerPort::new(
                    cfg,
                    IoPipeHttpRunner {
                        state: Arc::new(AtomicU8::new(0)),
                        terminal_unconfirmed: true,
                    },
                    Vec::new(),
                );
                let direct_job = JobId::const_new::<11>();
                assert_eq!(
                    conservative.dispatch(make_job(
                        direct_job,
                        CapabilityId::const_new::<1>(),
                        vec![]
                    )),
                    Ok(())
                );
                assert_eq!(
                    conservative.poll_report(),
                    Some(WorkerReport::Started { job: direct_job })
                );
                assert_eq!(conservative.poll_report(), None);
                assert_eq!(conservative.job_ownership(direct_job), WorkerJobOwnership::Owned);
                assert_eq!(conservative.retention_state(), WorkerRetentionState::RetainingWork);
            });
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn concurrent_open_responses_worker_retains_live_stop_handle_for_non_unconfirmed_error() {
            use std::sync::atomic::{AtomicU8, Ordering};

            use symbiote_runtime::WorkerRetentionState;

            struct IoPipeHttpSpawner {
                state: Arc<AtomicU8>,
            }

            impl HttpTransportSpawner for IoPipeHttpSpawner {
                type Handle = GatedUnconfirmedHttpHandle;

                fn spawn_post_json(
                    &mut self,
                    _req: &HttpRequest,
                ) -> Result<Self::Handle, TransportError> {
                    Err(TransportError::IoFailed("pipe".to_owned()))
                }

                fn spawn_post_json_with_stop_handle(
                    &mut self,
                    _req: &HttpRequest,
                    _budget_ms: Option<u64>,
                ) -> Result<Self::Handle, crate::transport::TransportFailure> {
                    Err(crate::transport::TransportFailure::with_unconfirmed_stop(
                        TransportError::IoFailed("pipe".to_owned()),
                        crate::transport::BoxedSpawnedHttpRequest::new(Box::new(
                            GatedUnconfirmedHttpHandle(Arc::clone(&self.state)),
                        )),
                    ))
                }
            }

            let checked = sample_config(false).map(|cfg| {
                let state = Arc::new(AtomicU8::new(0));
                let mut port = ConcurrentOpenResponsesWorkerPort::new(
                    cfg,
                    IoPipeHttpSpawner { state: Arc::clone(&state) },
                    Vec::new(),
                );
                let job = JobId::const_new::<12>();
                assert_eq!(
                    port.dispatch(make_job(job, CapabilityId::const_new::<1>(), vec![])),
                    Ok(())
                );
                assert_eq!(port.poll_report(), Some(WorkerReport::Started { job }));
                assert_eq!(port.in_flight_count(), 1);
                assert_eq!(port.job_ownership(job), WorkerJobOwnership::Owned);
                assert_eq!(port.retention_state(), WorkerRetentionState::RetainingWork);
                assert_eq!(port.poll_report(), None);
                state.store(2, Ordering::Release);
                assert_eq!(
                    port.poll_report(),
                    Some(WorkerReport::Failed { job, reason: FailureKind::CapabilityError })
                );
                assert_eq!(port.in_flight_count(), 0);
                assert_eq!(port.retention_state(), WorkerRetentionState::Clean);
            });
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn concurrent_open_responses_worker_retains_capacity_on_threaded_unconfirmed_without_handle()
         {
            use std::sync::mpsc;

            use symbiote_runtime::WorkerRetentionState;

            #[derive(Clone)]
            struct HttpWorkerDropSignal(Option<mpsc::SyncSender<()>>);

            impl Drop for HttpWorkerDropSignal {
                fn drop(&mut self) {
                    if let Some(tx) = self.0.take() {
                        let _ = tx.send(());
                    }
                }
            }

            #[derive(Clone)]
            struct DropSignalingUnconfirmedTransport {
                worker_done_tx: Option<mpsc::SyncSender<()>>,
                _drop_signal: HttpWorkerDropSignal,
            }

            impl HttpTransport for DropSignalingUnconfirmedTransport {
                fn post_json(
                    &mut self,
                    _req: &HttpRequest,
                ) -> Result<HttpResponse, TransportError> {
                    Err(TransportError::UnconfirmedTermination("no stop handle".to_owned()))
                }

                fn prepare_threaded(&mut self, _request: &HttpRequest) -> Self {
                    Self {
                        worker_done_tx: None,
                        _drop_signal: HttpWorkerDropSignal(self.worker_done_tx.take()),
                    }
                }
            }

            let checked = sample_config(false).map(|cfg| {
                let (done_tx, done_rx) = mpsc::sync_channel::<()>(1);
                let transport = DropSignalingUnconfirmedTransport {
                    worker_done_tx: Some(done_tx),
                    _drop_signal: HttpWorkerDropSignal(None),
                };
                let mut port =
                    ConcurrentOpenResponsesWorkerPort::from_transport(cfg, transport, Vec::new());
                let job = JobId::const_new::<7>();
                assert_eq!(
                    port.dispatch(make_job(job, CapabilityId::const_new::<1>(), vec![])),
                    Ok(())
                );
                assert_eq!(port.poll_report(), Some(WorkerReport::Started { job }));

                // Wait deterministically until the background worker has sent the outcome and exited.
                assert_eq!(done_rx.recv_timeout(Duration::from_secs(5)), Ok(()));
                assert_eq!(port.poll_report(), None);
                assert_eq!(port.poll_report(), None);
                assert_eq!(port.job_ownership(job), WorkerJobOwnership::Owned);
                assert_eq!(port.retention_state(), WorkerRetentionState::RetainingWork);
                assert_eq!(port.in_flight_count(), 1);

                port.send_cancel(job);
                assert_eq!(port.poll_report(), None);
                assert_eq!(port.job_ownership(job), WorkerJobOwnership::Owned);
                assert_eq!(port.retention_state(), WorkerRetentionState::RetainingWork);
                assert_eq!(port.in_flight_count(), 1);
            });
            assert_eq!(checked, Some(()));
        }

        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        enum HttpClockReadKind {
            Mono,
            Epoch,
        }

        struct ScriptedHttpClock {
            steps: Mutex<VecDeque<(HttpClockReadKind, u64)>>,
            transcript: Mutex<Vec<HttpClockReadKind>>,
        }

        impl ScriptedHttpClock {
            fn new(steps: impl IntoIterator<Item = (HttpClockReadKind, u64)>) -> Self {
                Self {
                    steps: Mutex::new(steps.into_iter().collect()),
                    transcript: Mutex::new(Vec::new()),
                }
            }

            fn next_value(&self, expected: HttpClockReadKind) -> u64 {
                if let Ok(mut log) = self.transcript.lock() {
                    log.push(expected);
                }
                self.steps
                    .lock()
                    .ok()
                    .and_then(|mut q| {
                        let (kind, value) = q.front().copied()?;
                        if kind != expected {
                            return None;
                        }
                        if q.len() > 1 {
                            let _ = q.pop_front();
                        }
                        Some(value)
                    })
                    .unwrap_or(0)
            }

            fn transcript(&self) -> Vec<HttpClockReadKind> {
                self.transcript.lock().map_or_default(|log| log.clone())
            }
        }

        impl ClockPort for ScriptedHttpClock {
            fn now(&self) -> MonotonicInstant {
                MonotonicInstant::from_millis(self.next_value(HttpClockReadKind::Mono))
            }

            fn now_epoch_millis(&self) -> symbiote_runtime::EpochMillis {
                symbiote_runtime::EpochMillis::from_millis(
                    self.next_value(HttpClockReadKind::Epoch),
                )
            }

            fn sleep(&self, _duration: Duration) {}
        }

        struct ReadyHttpHandle {
            response: Option<HttpResponse>,
            cancelled: Arc<AtomicBool>,
        }

        impl SpawnedHttpRequest for ReadyHttpHandle {
            fn try_poll(&mut self) -> Result<Option<HttpResponse>, TransportError> {
                Ok(self.response.take())
            }

            fn cancel(&mut self) -> Result<(), TransportError> {
                self.cancelled.store(true, std::sync::atomic::Ordering::Release);
                Ok(())
            }
        }

        struct ReadyHttpSpawner(VecDeque<ReadyHttpHandle>);

        impl HttpTransportSpawner for ReadyHttpSpawner {
            type Handle = ReadyHttpHandle;

            fn spawn_post_json(
                &mut self,
                _req: &HttpRequest,
            ) -> Result<Self::Handle, TransportError> {
                self.0.pop_front().ok_or(TransportError::NoScriptedResponse)
            }
        }

        #[test]
        fn concurrent_open_responses_worker_rejects_response_after_durable_deadline() {
            use std::sync::atomic::Ordering;

            use symbiote_runtime::EpochMillis;

            use HttpClockReadKind::{Epoch, Mono};

            let checked =
                sample_config(false).zip(TimeoutSecs::try_new(5).ok()).map(|(cfg, timeout)| {
                    let valid_response = HttpResponse {
                        status_code: HttpStatusCode::OK,
                        body: json!({
                            "id": "resp_durable",
                            "status": "completed",
                            "output": [{
                                "type": "message",
                                "content": [{
                                    "type": "output_text",
                                    "text": r#"{"outcome":1,"context_delta":["late"]}"#
                                }]
                            }]
                        })
                        .to_string(),
                    };

                    // Case 1 (Pass 41 table): durable=1000, dispatch mono=800 then epoch=800,
                    // poll mono=950 then epoch=1050 -> MUST reject as TimedOut.
                    let clock1 = Arc::new(ScriptedHttpClock::new([
                        (Mono, 800),
                        (Epoch, 800),
                        (Mono, 950),
                        (Epoch, 1_050),
                    ]));
                    let cancelled1 = Arc::new(AtomicBool::new(false));
                    let mut port1 = ConcurrentOpenResponsesWorkerPort::with_clock(
                        cfg.clone().with_timeout_secs(timeout),
                        ReadyHttpSpawner(VecDeque::from([ReadyHttpHandle {
                            response: Some(valid_response.clone()),
                            cancelled: Arc::clone(&cancelled1),
                        }])),
                        Arc::clone(&clock1),
                        Vec::new(),
                    );
                    let mut job1 =
                        make_job(JobId::const_new::<1>(), CapabilityId::const_new::<1>(), vec![]);
                    job1.deadline_epoch_ms = Some(EpochMillis::from_millis(1_000));
                    assert_eq!(port1.dispatch(job1), Ok(()));
                    assert_eq!(
                        port1.poll_report(),
                        Some(WorkerReport::Started { job: JobId::const_new::<1>() })
                    );
                    assert_eq!(
                        port1.poll_report(),
                        Some(WorkerReport::Failed {
                            job: JobId::const_new::<1>(),
                            reason: FailureKind::TimedOut,
                        })
                    );
                    assert!(cancelled1.load(Ordering::Acquire));
                    assert_eq!(clock1.transcript(), vec![Mono, Epoch, Mono, Epoch]);

                    // Case 2: Preemption between monotonic anchor (800) and epoch sample (950)
                    // anchors live_deadline=850 so poll at mono=900 rejects immediately.
                    let clock2 =
                        Arc::new(ScriptedHttpClock::new([(Mono, 800), (Epoch, 950), (Mono, 900)]));
                    let cancelled2 = Arc::new(AtomicBool::new(false));
                    let mut port2 = ConcurrentOpenResponsesWorkerPort::with_clock(
                        cfg.with_timeout_secs(timeout),
                        ReadyHttpSpawner(VecDeque::from([ReadyHttpHandle {
                            response: Some(valid_response),
                            cancelled: Arc::clone(&cancelled2),
                        }])),
                        Arc::clone(&clock2),
                        Vec::new(),
                    );
                    let mut job2 =
                        make_job(JobId::const_new::<2>(), CapabilityId::const_new::<1>(), vec![]);
                    job2.deadline_epoch_ms = Some(EpochMillis::from_millis(1_000));
                    assert_eq!(port2.dispatch(job2), Ok(()));
                    assert_eq!(
                        port2.poll_report(),
                        Some(WorkerReport::Started { job: JobId::const_new::<2>() })
                    );
                    assert_eq!(
                        port2.poll_report(),
                        Some(WorkerReport::Failed {
                            job: JobId::const_new::<2>(),
                            reason: FailureKind::TimedOut,
                        })
                    );
                    assert!(cancelled2.load(Ordering::Acquire));
                    assert_eq!(clock2.transcript(), vec![Mono, Epoch, Mono]);
                });
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn cancel_retry_succeeding_past_deadline_reports_timed_out_consistently() {
            struct RetryCancelHandle {
                cancels: VecDeque<Result<(), TransportError>>,
            }

            impl SpawnedHttpRequest for RetryCancelHandle {
                fn try_poll(&mut self) -> Result<Option<HttpResponse>, TransportError> {
                    Ok(None)
                }

                fn cancel(&mut self) -> Result<(), TransportError> {
                    self.cancels.pop_front().unwrap_or(Ok(()))
                }
            }

            struct RetryCancelSpawner(VecDeque<RetryCancelHandle>);

            impl HttpTransportSpawner for RetryCancelSpawner {
                type Handle = RetryCancelHandle;

                fn spawn_post_json(
                    &mut self,
                    _req: &HttpRequest,
                ) -> Result<Self::Handle, TransportError> {
                    self.0.pop_front().ok_or(TransportError::NoScriptedResponse)
                }
            }

            let checked =
                sample_config(false).zip(TimeoutSecs::try_new(1).ok()).map(|(cfg, timeout)| {
                    let clock1 = Arc::new(ManualClock::new());
                    let mut port1 = ConcurrentOpenResponsesWorkerPort::with_clock(
                        cfg.clone().with_timeout_secs(timeout),
                        RetryCancelSpawner(VecDeque::from([RetryCancelHandle {
                            cancels: VecDeque::from([
                                Err(TransportError::IoFailed("EPERM".to_owned())),
                                Ok(()),
                            ]),
                        }])),
                        Arc::clone(&clock1),
                        Vec::new(),
                    );
                    let job1 = JobId::const_new::<1>();
                    assert_eq!(
                        port1.dispatch(make_job(job1, CapabilityId::const_new::<1>(), vec![])),
                        Ok(())
                    );
                    assert_eq!(port1.poll_report(), Some(WorkerReport::Started { job: job1 }));
                    assert_eq!(clock1.advance_millis(999), MonotonicInstant::from_millis(999));
                    port1.send_cancel(job1);
                    assert_eq!(clock1.advance_millis(2), MonotonicInstant::from_millis(1_001));
                    assert_eq!(
                        port1.poll_report(),
                        Some(WorkerReport::Failed { job: job1, reason: FailureKind::TimedOut })
                    );
                    assert_eq!(port1.poll_report(), None);

                    let clock2 = Arc::new(ManualClock::new());
                    let mut port2 = ConcurrentOpenResponsesWorkerPort::with_clock(
                        cfg.with_timeout_secs(timeout),
                        RetryCancelSpawner(VecDeque::from([RetryCancelHandle {
                            cancels: VecDeque::from([
                                Err(TransportError::IoFailed("EPERM".to_owned())),
                                Ok(()),
                            ]),
                        }])),
                        Arc::clone(&clock2),
                        Vec::new(),
                    );
                    let job2 = JobId::const_new::<2>();
                    assert_eq!(
                        port2.dispatch(make_job(job2, CapabilityId::const_new::<1>(), vec![])),
                        Ok(())
                    );
                    assert_eq!(port2.poll_report(), Some(WorkerReport::Started { job: job2 }));
                    assert_eq!(clock2.advance_millis(999), MonotonicInstant::from_millis(999));
                    port2.send_cancel(job2);
                    assert_eq!(clock2.advance_millis(2), MonotonicInstant::from_millis(1_001));
                    port2.send_cancel(job2);
                    assert_eq!(
                        port2.poll_report(),
                        Some(WorkerReport::Failed { job: job2, reason: FailureKind::TimedOut })
                    );
                    assert_eq!(port2.poll_report(), None);
                });
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn cancelled_http_job_exiting_with_response_past_deadline_reports_timed_out() {
            use crate::transport::HttpStopStatus;

            struct LateResponseOnStopHandle {
                response: Option<HttpResponse>,
            }

            impl SpawnedHttpRequest for LateResponseOnStopHandle {
                fn try_poll(&mut self) -> Result<Option<HttpResponse>, TransportError> {
                    Ok(None)
                }

                fn cancel(&mut self) -> Result<(), TransportError> {
                    Err(TransportError::IoFailed("EPERM".to_owned()))
                }

                fn poll_stop_status(&mut self) -> HttpStopStatus {
                    self.response
                        .take()
                        .map_or(HttpStopStatus::StillRunning, HttpStopStatus::ConfirmedWithResponse)
                }
            }

            struct LateResponseOnStopSpawner(Option<LateResponseOnStopHandle>);

            impl HttpTransportSpawner for LateResponseOnStopSpawner {
                type Handle = LateResponseOnStopHandle;

                fn spawn_post_json(
                    &mut self,
                    _req: &HttpRequest,
                ) -> Result<Self::Handle, TransportError> {
                    self.0.take().ok_or(TransportError::NoScriptedResponse)
                }
            }

            let checked =
                sample_config(false).zip(TimeoutSecs::try_new(1).ok()).map(|(cfg, timeout)| {
                    let clock = Arc::new(ManualClock::new());
                    let mut port = ConcurrentOpenResponsesWorkerPort::with_clock(
                        cfg.with_timeout_secs(timeout),
                        LateResponseOnStopSpawner(Some(LateResponseOnStopHandle {
                            response: Some(HttpResponse {
                                status_code: HttpStatusCode::OK,
                                body: r#"{"output":[{"type":"message","content":[{"type":"output_text","text":"{\"outcome\":1,\"context_delta\":[]}"}]}]}"#.to_owned(),
                            }),
                        })),
                        Arc::clone(&clock),
                        Vec::new(),
                    );
                    let job = JobId::const_new::<1>();
                    assert_eq!(
                        port.dispatch(make_job(job, CapabilityId::const_new::<1>(), vec![])),
                        Ok(())
                    );
                    assert_eq!(port.poll_report(), Some(WorkerReport::Started { job }));
                    assert_eq!(clock.advance_millis(500), MonotonicInstant::from_millis(500));
                    port.send_cancel(job);
                    assert_eq!(clock.advance_millis(600), MonotonicInstant::from_millis(1_100));
                    assert_eq!(
                        port.poll_report(),
                        Some(WorkerReport::Failed { job, reason: FailureKind::TimedOut })
                    );
                    assert_eq!(port.poll_report(), None);
                });
            assert_eq!(checked, Some(()));
        }
    }
}

#[cfg(test)]
mod proptests {
    use proptest::prelude::*;
    use serde_json::json;
    use symbiote_context::{Context, EffectiveInput};
    use symbiote_kernel::{CapabilityId, FailureKind, JobId, ROOT_SCOPE_ID};
    use symbiote_petri::TransitionId;
    use symbiote_runtime::{DispatchedJob, WorkerJobOwnership, WorkerPort, WorkerReport};

    use super::{ConcurrentOpenResponsesWorkerPort, OpenResponsesWorkerPort};
    use crate::config::{EndpointUrl, ModelName, OpenResponsesConfig};
    use crate::transport::{FakeHttpTransport, HttpResponse, HttpStatusCode};

    mod open_responses_worker_port {
        use super::*;

        proptest! {
            #[test]
            fn valid_outcomes_succeed_and_invalid_outcomes_fail_validation(
                raw_outcome in any::<u16>(),
            ) {
                let valid = (1..=1024).contains(&raw_outcome);
                if let (Ok(url), Ok(model)) = (
                    EndpointUrl::try_new("https://api.example.com/v1".to_owned()),
                    ModelName::try_new("gpt-5.4".to_owned()),
                ) {
                    let inner = format!("{{\"outcome\":{raw_outcome},\"context_delta\":[\"p\"]}}");
                    let body = json!({
                        "id": "resp_prop",
                        "status": "completed",
                        "output": [{
                            "type": "message",
                            "content": [{"type": "output_text", "text": inner}]
                        }]
                    })
                    .to_string();

                    let mut transport = FakeHttpTransport::new();
                    transport.push_json_ok(body);
                    let mut port = OpenResponsesWorkerPort::new(
                        OpenResponsesConfig::new(url, model),
                        transport,
                        Vec::new(),
                    );

                    let job_id = JobId::const_new::<1>();
                    let job = DispatchedJob {
                        job_id,
                        scope: ROOT_SCOPE_ID,
                        transition: TransitionId::const_new::<1>(),
                        input: EffectiveInput::new(
                            CapabilityId::const_new::<1>(),
                            Context::empty(),
                        ),
                        deadline_epoch_ms: None,
                    };
                    prop_assert_eq!(port.dispatch(job), Ok(()));
                    prop_assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: job_id }));

                    let second = port.poll_report();
                    if valid {
                        let matched = matches!(
                            second,
                            Some(WorkerReport::Succeeded { outcome, .. })
                                if outcome.into_inner() == raw_outcome
                        );
                        prop_assert!(matched);
                    } else {
                        prop_assert_eq!(
                            second,
                            Some(WorkerReport::Failed {
                                job: job_id,
                                reason: FailureKind::ValidationRejected,
                            })
                        );
                    }
                }
            }

            #[test]
            fn non_2xx_http_status_maps_to_timed_out_for_408_and_capability_error_otherwise(
                raw_status in prop_oneof![
                    Just(100u16),
                    100u16..=199,
                    Just(408u16),
                    300u16..=599,
                ],
            ) {
                let url = EndpointUrl::try_new("https://api.example.com/v1".to_owned());
                let model = ModelName::try_new("gpt-5.4".to_owned());
                let status_code = HttpStatusCode::try_new(raw_status);
                prop_assert!(url.is_ok());
                prop_assert!(model.is_ok());
                prop_assert!(status_code.is_ok());
                if let (Ok(url), Ok(model), Ok(status_code)) = (url, model, status_code) {
                    let mut transport = FakeHttpTransport::new();
                    transport.push_response(HttpResponse {
                        status_code,
                        body: "error".to_owned(),
                    });
                    let mut port = OpenResponsesWorkerPort::new(
                        OpenResponsesConfig::new(url, model),
                        transport,
                        Vec::new(),
                    );
                    let job_id = JobId::const_new::<2>();
                    let job = DispatchedJob {
                        job_id,
                        scope: ROOT_SCOPE_ID,
                        transition: TransitionId::const_new::<1>(),
                        input: EffectiveInput::new(
                            CapabilityId::const_new::<1>(),
                            Context::empty(),
                        ),
                        deadline_epoch_ms: None,
                    };
                    prop_assert_eq!(port.dispatch(job), Ok(()));
                    prop_assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: job_id }));
                    let expected_reason = if raw_status == 408 {
                        FailureKind::TimedOut
                    } else {
                        FailureKind::CapabilityError
                    };
                    prop_assert_eq!(
                        port.poll_report(),
                        Some(WorkerReport::Failed { job: job_id, reason: expected_reason })
                    );
                }
            }

            #[test]
            fn durable_poll_redelivers_until_acknowledged_for_any_job_id(
                raw_job in 1u64..=10_000,
                use_concurrent in any::<bool>(),
            ) {
                if let (Ok(url), Ok(model), Ok(job_id)) = (
                    EndpointUrl::try_new("https://api.example.com/v1".to_owned()),
                    ModelName::try_new("gpt-5.4".to_owned()),
                    JobId::try_new(raw_job),
                ) {
                    let body = json!({
                        "id": "resp_prop",
                        "status": "completed",
                        "output": [{
                            "type": "message",
                            "content": [{"type": "output_text", "text": "{\"outcome\":1,\"context_delta\":[\"p\"]}"}]
                        }]
                    })
                    .to_string();
                    let mut transport = FakeHttpTransport::new();
                    transport.push_json_ok(body);
                    let job = DispatchedJob {
                        job_id,
                        scope: ROOT_SCOPE_ID,
                        transition: TransitionId::const_new::<1>(),
                        input: EffectiveInput::new(
                            CapabilityId::const_new::<1>(),
                            Context::empty(),
                        ),
                        deadline_epoch_ms: None,
                    };
                    let cfg = OpenResponsesConfig::new(url, model);
                    if use_concurrent {
                        let mut port = ConcurrentOpenResponsesWorkerPort::from_transport(
                            cfg,
                            transport,
                            Vec::new(),
                        );
                        prop_assert_eq!(port.dispatch(job), Ok(()));
                        prop_assert_eq!(port.job_ownership(job_id), WorkerJobOwnership::Owned);
                        let first = port.poll_durable_report();
                        prop_assert_eq!(first.clone(), Some(WorkerReport::Started { job: job_id }));
                        prop_assert_eq!(port.poll_durable_report(), first);
                        port.acknowledge_report(job_id);
                        let terminal = loop {
                            if let Some(report) = port.poll_durable_report() {
                                break report;
                            }
                            std::thread::yield_now();
                        };
                        prop_assert_eq!(port.poll_durable_report(), Some(terminal));
                        prop_assert_eq!(port.job_ownership(job_id), WorkerJobOwnership::Owned);
                        port.acknowledge_report(job_id);
                        prop_assert_eq!(port.job_ownership(job_id), WorkerJobOwnership::Unknown);
                    } else {
                        let mut port = OpenResponsesWorkerPort::new(cfg, transport, Vec::new());
                        prop_assert_eq!(port.dispatch(job), Ok(()));
                        prop_assert_eq!(port.job_ownership(job_id), WorkerJobOwnership::Owned);
                        let first = port.poll_durable_report();
                        prop_assert_eq!(first.clone(), Some(WorkerReport::Started { job: job_id }));
                        prop_assert_eq!(port.poll_durable_report(), first);
                        port.acknowledge_report(job_id);
                        let terminal = port.poll_durable_report();
                        prop_assert!(terminal.is_some());
                        prop_assert_eq!(port.poll_durable_report(), terminal);
                        prop_assert_eq!(port.job_ownership(job_id), WorkerJobOwnership::Owned);
                        port.acknowledge_report(job_id);
                        prop_assert_eq!(port.job_ownership(job_id), WorkerJobOwnership::Unknown);
                    }
                }
            }

            #[test]
            fn both_ports_enforce_write_once_session_binding(
                sid_a_raw in 1u64..=10_000,
                sid_b_raw in 1u64..=10_000,
                digest_a in any::<u128>(),
                digest_b in any::<u128>(),
                use_concurrent in any::<bool>(),
            ) {
                if let (Ok(url), Ok(model), Ok(sid_a), Ok(sid_b)) = (
                    EndpointUrl::try_new("https://api.example.com/v1".to_owned()),
                    ModelName::try_new("gpt-5.4".to_owned()),
                    symbiote_kernel::SessionId::try_new(sid_a_raw),
                    symbiote_kernel::SessionId::try_new(sid_b_raw),
                ) {
                    let cfg = OpenResponsesConfig::new(url, model);
                    let b_a = symbiote_runtime::SessionBinding::new(
                        sid_a,
                        symbiote_runtime::SessionOriginDigest::from_u128(digest_a),
                    );
                    let b_b = symbiote_runtime::SessionBinding::new(
                        sid_b,
                        symbiote_runtime::SessionOriginDigest::from_u128(digest_b),
                    );
                    if use_concurrent {
                        let mut port = ConcurrentOpenResponsesWorkerPort::from_transport(
                            cfg,
                            FakeHttpTransport::new(),
                            Vec::new(),
                        );
                        prop_assert_eq!(port.session_binding(), None);
                        prop_assert_eq!(port.bind_session(b_a), Ok(()));
                        prop_assert_eq!(port.session_binding(), Some(b_a));
                        prop_assert_eq!(port.bind_session(b_a), Ok(()));
                        prop_assert_eq!(
                            port.bind_session(b_b),
                            if b_a == b_b {
                                Ok(())
                            } else {
                                Err(symbiote_runtime::WorkerSessionError::AlreadyBound(b_a))
                            }
                        );
                        prop_assert_eq!(port.session_binding(), Some(b_a));
                    } else {
                        let mut port =
                            OpenResponsesWorkerPort::new(cfg, FakeHttpTransport::new(), Vec::new());
                        prop_assert_eq!(port.session_binding(), None);
                        prop_assert_eq!(port.bind_session(b_a), Ok(()));
                        prop_assert_eq!(port.session_binding(), Some(b_a));
                        prop_assert_eq!(port.bind_session(b_a), Ok(()));
                        prop_assert_eq!(
                            port.bind_session(b_b),
                            if b_a == b_b {
                                Ok(())
                            } else {
                                Err(symbiote_runtime::WorkerSessionError::AlreadyBound(b_a))
                            }
                        );
                        prop_assert_eq!(port.session_binding(), Some(b_a));
                    }
                }
            }
        }
    }

    mod concurrent_open_responses_worker_port {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicU8, Ordering};

        use symbiote_context::{Context, EffectiveInput};
        use symbiote_kernel::{CapabilityId, FailureKind, JobId, ROOT_SCOPE_ID};
        use symbiote_petri::TransitionId;
        use symbiote_runtime::{
            DispatchedJob, WorkerJobOwnership, WorkerPort, WorkerReport, WorkerRetentionState,
        };

        use super::*;
        use crate::transport::{
            BoxedSpawnedHttpRequest, HttpRequest, HttpResponse, HttpStopStatus, HttpTransport,
            HttpTransportSpawner, SpawnedHttpRequest, TransportError, TransportFailure,
        };

        struct PropGatedHttpHandle(Arc<AtomicU8>);

        impl SpawnedHttpRequest for PropGatedHttpHandle {
            fn try_poll(&mut self) -> Result<Option<HttpResponse>, TransportError> {
                Ok(None)
            }

            fn cancel(&mut self) -> Result<(), TransportError> {
                Err(TransportError::IoFailed("EPERM".to_owned()))
            }

            fn poll_stop_status(&mut self) -> HttpStopStatus {
                match self.0.load(Ordering::Acquire) {
                    0 => HttpStopStatus::StillRunning,
                    1 => HttpStopStatus::Inconclusive,
                    _ => HttpStopStatus::ConfirmedStopped,
                }
            }
        }

        fn prop_transport_error(kind: u8) -> (TransportError, FailureKind) {
            match kind % 5 {
                0 => (TransportError::IoFailed("pipe".to_owned()), FailureKind::CapabilityError),
                1 => (TransportError::TimedOut("slow".to_owned()), FailureKind::TimedOut),
                2 => (
                    TransportError::RequestBodyTooLarge { actual: 10, max: 5 },
                    FailureKind::ValidationRejected,
                ),
                3 => (TransportError::NoScriptedResponse, FailureKind::CapabilityError),
                _ => (
                    TransportError::UnconfirmedTermination("eperm".to_owned()),
                    FailureKind::CapabilityError,
                ),
            }
        }

        struct PropStopHandleTransport {
            err: TransportError,
            state: Arc<AtomicU8>,
        }

        impl HttpTransport for PropStopHandleTransport {
            fn post_json(&mut self, _req: &HttpRequest) -> Result<HttpResponse, TransportError> {
                Err(self.err.clone())
            }

            fn post_json_with_stop_handle(
                &mut self,
                _req: &HttpRequest,
                _budget_ms: Option<u64>,
                _cancelled: Option<&std::sync::atomic::AtomicBool>,
            ) -> Result<Option<HttpResponse>, TransportFailure> {
                Err(TransportFailure::with_unconfirmed_stop(
                    self.err.clone(),
                    BoxedSpawnedHttpRequest::new(Box::new(PropGatedHttpHandle(Arc::clone(
                        &self.state,
                    )))),
                ))
            }
        }

        struct PropStopHandleHttpSpawner {
            err: TransportError,
            state: Arc<AtomicU8>,
        }

        impl HttpTransportSpawner for PropStopHandleHttpSpawner {
            type Handle = PropGatedHttpHandle;

            fn spawn_post_json(
                &mut self,
                _req: &HttpRequest,
            ) -> Result<Self::Handle, TransportError> {
                Err(self.err.clone())
            }

            fn spawn_post_json_with_stop_handle(
                &mut self,
                _req: &HttpRequest,
                _budget_ms: Option<u64>,
            ) -> Result<Self::Handle, TransportFailure> {
                Err(TransportFailure::with_unconfirmed_stop(
                    self.err.clone(),
                    BoxedSpawnedHttpRequest::new(Box::new(PropGatedHttpHandle(Arc::clone(
                        &self.state,
                    )))),
                ))
            }
        }

        proptest! {
            #[test]
            fn sync_and_concurrent_http_ports_always_retain_live_stop_handles(
                err_kind in 0u8..10,
                use_concurrent in any::<bool>(),
            ) {
                if let (Ok(url), Ok(model)) = (
                    EndpointUrl::try_new("https://api.example.com/v1".to_owned()),
                    ModelName::try_new("gpt-5.4".to_owned()),
                ) {
                    let cfg = OpenResponsesConfig::new(url, model);
                    let (err, expected_reason) = prop_transport_error(err_kind);
                    let state = Arc::new(AtomicU8::new(0));
                    let job_id = JobId::const_new::<77>();
                    let job = DispatchedJob {
                        job_id,
                        scope: ROOT_SCOPE_ID,
                        transition: TransitionId::const_new::<1>(),
                        input: EffectiveInput::new(CapabilityId::const_new::<1>(), Context::default()),
                        deadline_epoch_ms: None,
                    };
                    if use_concurrent {
                        let mut port = ConcurrentOpenResponsesWorkerPort::new(
                            cfg,
                            PropStopHandleHttpSpawner { err, state: Arc::clone(&state) },
                            Vec::new(),
                        );
                        prop_assert_eq!(port.dispatch(job), Ok(()));
                        prop_assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: job_id }));
                        prop_assert_eq!(port.poll_report(), None);
                        prop_assert_eq!(port.job_ownership(job_id), WorkerJobOwnership::Owned);
                        prop_assert_eq!(port.retention_state(), WorkerRetentionState::RetainingWork);
                        state.store(1, Ordering::Release);
                        prop_assert_eq!(port.poll_report(), None);
                        state.store(2, Ordering::Release);
                        prop_assert_eq!(
                            port.poll_report(),
                            Some(WorkerReport::Failed { job: job_id, reason: expected_reason })
                        );
                        prop_assert_eq!(port.retention_state(), WorkerRetentionState::Clean);
                    } else {
                        let mut port = OpenResponsesWorkerPort::new(
                            cfg,
                            PropStopHandleTransport { err, state: Arc::clone(&state) },
                            Vec::new(),
                        );
                        prop_assert_eq!(port.dispatch(job), Ok(()));
                        prop_assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: job_id }));
                        prop_assert_eq!(port.poll_report(), None);
                        prop_assert_eq!(port.job_ownership(job_id), WorkerJobOwnership::Owned);
                        prop_assert_eq!(port.retention_state(), WorkerRetentionState::RetainingWork);
                        state.store(1, Ordering::Release);
                        prop_assert_eq!(port.poll_report(), None);
                        state.store(2, Ordering::Release);
                        prop_assert_eq!(
                            port.poll_report(),
                            Some(WorkerReport::Failed { job: job_id, reason: expected_reason })
                        );
                        prop_assert_eq!(port.retention_state(), WorkerRetentionState::Clean);
                    }
                }
            }
        }
    }
}
