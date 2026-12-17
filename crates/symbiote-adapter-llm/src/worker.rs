//! Anti-Corruption Layer and `WorkerPort` implementation for `OpenResponses` `/responses`.

use core::num::NonZeroU16;
use std::collections::{BTreeMap, VecDeque};

use symbiote_atlas::PatternId;
use symbiote_kernel::{FailureKind, JobId};
use symbiote_provider_contract::{
    PromptText, ResponseSchemaProfile, parse_provider_response, render_job_prompt_for_profile,
};
use symbiote_runtime::{
    ClockPort, DispatchedJob, EpochMillis, JobDeadlineTarget, MonotonicInstant, ProducerProvenance,
    ProviderName, RecordedProducer, SessionBinding, SystemClock, WorkerError, WorkerJobOwnership,
    WorkerPort, WorkerReport, WorkerRetentionState, WorkerSessionError, WorkerSessionSlot,
};

use crate::config::{
    OpenResponsesConfig, SystemInstructions, TimeoutSecs, timeout_secs_saturating_from_u16,
};
use crate::gateway::{
    GatewayError, ResponsesResponseDto, build_responses_request, extract_output_text,
};
use crate::transport::{
    BoxedSpawnedHttpRequest, HttpBody, HttpHeaders, HttpRequest, HttpResponse, HttpStopStatus,
    HttpTransport, HttpTransportSpawner, SpawnedHttpRequest, ThreadedHttpTransportSpawner,
    TransportError, TransportFailure,
};

fn assemble_open_responses_http_request(
    config: &OpenResponsesConfig,
    url: crate::config::EndpointUrl,
    body_json: String,
) -> Result<HttpRequest, FailureKind> {
    let Ok(body) = HttpBody::try_new(body_json) else {
        return Err(FailureKind::ValidationRejected);
    };
    let headers = HttpHeaders::for_json_request(config.bearer_token().cloned());
    Ok(HttpRequest { url, headers, body, timeout_secs: config.timeout_secs })
}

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
    assemble_open_responses_http_request(config, url, request_dto.to_json_value().to_string())
}

fn build_open_responses_producer_provenance(
    config: &OpenResponsesConfig,
    catalog_ids: &[PatternId],
    job: &DispatchedJob<String>,
) -> ProducerProvenance {
    ProviderName::try_new("openresponses".to_owned()).map_or(
        ProducerProvenance::Synthetic,
        |provider| {
            let user_prompt = render_job_prompt_for_profile(
                job,
                catalog_ids,
                ResponseSchemaProfile::OpenAiStrict,
            );
            let standing_instructions =
                config.instructions.as_ref().map(|text| text.as_str().as_bytes().to_vec());
            let outbound_prompt = serde_json::json!({
                "instructions": config.instructions.as_ref().map(SystemInstructions::as_str),
                "input": user_prompt,
            })
            .to_string()
            .into_bytes();
            ProducerProvenance::Recorded(RecordedProducer::new(
                provider,
                Some(config.model.clone()),
                standing_instructions,
                outbound_prompt,
            ))
        },
    )
}

verin::verus! {
    const fn map_transport_error(error: &TransportError) -> (out: FailureKind)
        ensures
            match error {
                TransportError::TimedOut(_) => out == FailureKind::TimedOut,
                TransportError::InsecureAuthorizationEndpoint
                | TransportError::RequestBodyTooLarge { .. } => {
                    out == FailureKind::ValidationRejected
                }
                TransportError::IoFailed(_)
                | TransportError::UnconfirmedTermination(_)
                | TransportError::InvalidResponse(_)
                | TransportError::NoScriptedResponse => out == FailureKind::CapabilityError,
            },
    {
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
}

fn translate_http_response(job_id: JobId, response: &HttpResponse) -> WorkerReport<String> {
    if response.status_code.is_timeout() {
        return WorkerReport::Failed { job: job_id, reason: FailureKind::TimedOut };
    }
    if !response.status_code.is_success() {
        return WorkerReport::Failed { job: job_id, reason: FailureKind::CapabilityError };
    }

    let Ok(response_dto) = serde_json::from_str::<ResponsesResponseDto>(response.body.as_str())
    else {
        return WorkerReport::Failed { job: job_id, reason: FailureKind::ValidationRejected };
    };

    let output_text = match extract_output_text(&response_dto) {
        Ok(text) => text,
        Err(
            GatewayError::ApiError { .. }
            | GatewayError::IncompleteStatus(_)
            | GatewayError::IncompleteStream,
        ) => {
            return WorkerReport::Failed { job: job_id, reason: FailureKind::CapabilityError };
        }
        Err(
            GatewayError::Refusal(_)
            | GatewayError::MissingOutputText
            | GatewayError::UnexpectedMessageRole(_)
            | GatewayError::IncompleteMessageStatus(_)
            | GatewayError::IncompleteFunctionCallStatus(_)
            | GatewayError::InvalidToolCall(_)
            | GatewayError::InvalidUsage(_)
            | GatewayError::MalformedStreamEvent(_),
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

verin::verus! {
    fn effective_http_timeout(
        config_timeout: TimeoutSecs,
        transport_cap: Option<TimeoutSecs>,
    ) -> (out: TimeoutSecs)
        ensures
            out@ <= config_timeout@,
            match transport_cap {
                Some(cap) => {
                    out@ <= cap@ && (out@ == cap@ || out@ == config_timeout@)
                }
                None => out@ == config_timeout@,
            },
    {
        match transport_cap {
            Some(cap) if cap.as_u16() < config_timeout.as_u16() => cap,
            _ => config_timeout,
        }
    }

    const fn http_timeout_ms(timeout: TimeoutSecs) -> (out: u64)
        ensures
            1 <= timeout@ && timeout@ <= 600,
            out == timeout@ * 1_000,
            1_000 <= out && out <= 600_000,
    {
        timeout.as_millis()
    }

    #[expect(
        clippy::cast_possible_truncation,
        clippy::manual_div_ceil,
        reason = "Verus proves remaining_ms < ceiling_ms <= 600_000 so (remaining_ms + 999) / 1_000 <= 600 fits losslessly in u16; manual expression is used so Verus can reason over integer division"
    )]
    fn http_timeout_secs_for_remaining_ms(
        remaining_ms: u64,
        ceiling: TimeoutSecs,
    ) -> (out: TimeoutSecs)
        ensures
            1 <= out@ && out@ <= ceiling@,
            remaining_ms == 0 ==> out@ == 1,
            remaining_ms >= ceiling@ * 1_000 ==> out@ == ceiling@,
            remaining_ms <= ceiling@ * 1_000 ==> out@ * 1_000 >= remaining_ms,
    {
        let ceiling_ms = http_timeout_ms(ceiling);
        if remaining_ms >= ceiling_ms {
            return ceiling;
        }
        let ceil_secs = ((remaining_ms + 999) / 1_000) as u16;
        timeout_secs_saturating_from_u16(ceil_secs)
    }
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
        match handle.poll_stop_status_after_cancel_exhaustion() {
            HttpStopStatus::ConfirmedStopped | HttpStopStatus::ConfirmedWithResponse(_) => {
                Some(WorkerReport::Failed { job: job_id, reason: self.reason })
            }
            HttpStopStatus::StillRunning | HttpStopStatus::Inconclusive => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PendingCancelState {
    Active,
    Cancelled,
}

#[derive(Debug)]
struct PendingHttpJob {
    job: DispatchedJob<String>,
    cancel_state: PendingCancelState,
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
        self.pending.push_back(PendingHttpJob { job, cancel_state: PendingCancelState::Active });
        Ok(())
    }

    fn send_cancel(&mut self, job: JobId) {
        for entry in &mut self.pending {
            if entry.job.job_id == job {
                entry.cancel_state = PendingCancelState::Cancelled;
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
        if entry.cancel_state == PendingCancelState::Cancelled {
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

    fn producer_provenance(&self, job: &DispatchedJob<String>) -> ProducerProvenance {
        build_open_responses_producer_provenance(&self.config, &self.catalog_ids, job)
    }

    fn current_epoch_millis(&self) -> Option<EpochMillis> {
        Some(self.clock.now_epoch_millis())
    }
}

const MAX_STOPPING_CANCEL_ATTEMPTS: u16 = 16;

#[verin::domain(1..=16)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct StoppingCancelAttempts(NonZeroU16);

impl StoppingCancelAttempts {
    const MAX: Self = Self::const_new::<MAX_STOPPING_CANCEL_ATTEMPTS>();
}

verin::verus! {
    impl StoppingCancelAttempts {
        const fn as_u16(self) -> (out: u16)
            ensures
                out == self@,
                1 <= out && out <= 16,
        {
            self.as_inner().get()
        }

        fn decrement(self) -> (out: Option<Self>)
            ensures
                self@ == 1 <==> out is None,
                out matches Some(next) ==> next@ == self@ - 1 && 1 <= next@ && next@ < 16,
        {
            let prev = self.as_u16() - 1;
            let nz = NonZeroU16::new(prev)?;
            Self::try_new(nz).ok()
        }
    }
}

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
    Stopping { reason: HttpStopReason, attempts_remaining: StoppingCancelAttempts },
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
            LiveExchangeState::Stopping { reason, attempts_remaining } => {
                self.poll_stopping(job_id, reason, attempts_remaining, clock)
            }
            LiveExchangeState::UnconfirmedStop { reason } => {
                self.poll_unconfirmed_stop(job_id, reason, clock)
            }
        }
    }

    fn poll_running<C: ClockPort>(&mut self, job_id: JobId, clock: &C) -> Option<CompletedHttpJob> {
        if Self::is_expired(self.deadline, self.deadline_epoch_ms, clock) {
            if self.handle.cancel().is_ok() {
                return Some(HttpStopReason::TimedOut.into_confirmed_completion(job_id));
            }
            self.state = LiveExchangeState::Stopping {
                reason: HttpStopReason::TimedOut,
                attempts_remaining: StoppingCancelAttempts::MAX,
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
                        attempts_remaining: StoppingCancelAttempts::MAX,
                    };
                    None
                }
            }
        }
    }

    fn poll_stopping<C: ClockPort>(
        &mut self,
        job_id: JobId,
        reason: HttpStopReason,
        attempts_remaining: StoppingCancelAttempts,
        clock: &C,
    ) -> Option<CompletedHttpJob> {
        if self.handle.cancel().is_ok() {
            return Some(Self::complete_after_confirmed_stop(
                job_id,
                reason,
                clock,
                self.deadline,
                self.deadline_epoch_ms,
            ));
        }

        match self.handle.poll_stop_status() {
            HttpStopStatus::ConfirmedWithResponse(response) => {
                return Some(Self::complete_after_confirmed_exit(
                    job_id,
                    reason,
                    &response,
                    clock,
                    self.deadline,
                    self.deadline_epoch_ms,
                ));
            }
            HttpStopStatus::ConfirmedStopped => {
                return Some(Self::complete_after_confirmed_stop(
                    job_id,
                    reason,
                    clock,
                    self.deadline,
                    self.deadline_epoch_ms,
                ));
            }
            HttpStopStatus::StillRunning | HttpStopStatus::Inconclusive => {}
        }

        if let Some(next) = attempts_remaining.decrement() {
            self.state = LiveExchangeState::Stopping { reason, attempts_remaining: next };
        } else {
            self.state = LiveExchangeState::UnconfirmedStop { reason };
        }
        None
    }

    fn poll_unconfirmed_stop<C: ClockPort>(
        &mut self,
        job_id: JobId,
        reason: HttpStopReason,
        clock: &C,
    ) -> Option<CompletedHttpJob> {
        match self.handle.poll_stop_status_after_cancel_exhaustion() {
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
                    if let Some(next) = attempts_remaining.decrement() {
                        *attempts_remaining = next;
                    } else {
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
                        attempts_remaining: StoppingCancelAttempts::MAX,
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

    fn producer_provenance(&self, job: &DispatchedJob<String>) -> ProducerProvenance {
        build_open_responses_producer_provenance(&self.config, &self.catalog_ids, job)
    }

    fn current_epoch_millis(&self) -> Option<EpochMillis> {
        Some(self.clock.now_epoch_millis())
    }
}

#[cfg(test)]
#[path = "../tests/unit/worker.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/worker.rs"]
mod proptests;
