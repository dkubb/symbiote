//! Anti-Corruption Layer and `WorkerPort` implementations for native
//! `OpenResponses` `/responses` and Gemini `generateContent` /
//! `streamGenerateContent` HTTP providers.

use core::num::NonZeroU8;
use std::collections::{BTreeMap, VecDeque};

use symbiote_adapter_cli::{RunVerdict, StoppedRun};
use symbiote_atlas::PatternId;
use symbiote_kernel::{FailureKind, JobId};
use symbiote_provider_contract::{
    ModelName, PromptText, ResponseSchemaProfile, parse_provider_response,
    render_job_prompt_for_profile,
};
use symbiote_runtime::{
    CancelSignal, ClockPort, Context, DispatchedJob, EpochMillis, JobDeadlineTarget,
    JobReportCursor, JobReportSeq, JobReportSequencer, MonotonicInstant, OrderedWorkerPort,
    ProducerProvenance, ProviderName, RecordedProducer, SequencedWorkerReport, SessionBinding,
    SteeringGuidance, SystemClock, WorkerError, WorkerJobOwnership, WorkerPort, WorkerReport,
    WorkerRetentionState, WorkerSessionContextSlot, WorkerSessionError,
    verify_worker_session_binding,
};

use crate::accounting::{CostMicros, TokenPricing, TokenUsage, ToolCall};
use crate::config::{
    EndpointUrl, GeminiCachedContentName, GeminiConfig, OpenResponsesConfig, SystemInstructions,
    TimeoutSecs, timeout_secs_saturating_from_u16,
};
use crate::exchange_end::UnconfirmedExchange;
use crate::gateway::{
    GatewayError, PROVIDER_RESPONSE_SCHEMA_NAME, ResponsesResponseDto, build_responses_request,
    decode_open_responses_sse, extract_open_responses_output,
};
use crate::gemini::{
    GeminiGatewayError, GeminiGenerateContentResponseDto, build_gemini_request, decode_gemini_sse,
    extract_gemini_output,
};
use crate::transport::{
    BoxedSpawnedHttpRequest, HttpBody, HttpHeaders, HttpRequest, HttpResponse, HttpStopStatus,
    HttpTransport, HttpTransportSpawner, SpawnedHttpRequest, ThreadedHttpTransportSpawner,
    TransportError,
};

fn assemble_http_request(
    url: EndpointUrl,
    headers: HttpHeaders,
    body_json: String,
    timeout_secs: TimeoutSecs,
) -> Result<HttpRequest, FailureKind> {
    let Ok(body) = HttpBody::try_new(body_json) else {
        return Err(FailureKind::ValidationRejected);
    };
    Ok(HttpRequest { url, headers, body, timeout_secs })
}

fn assemble_open_responses_http_request(
    config: &OpenResponsesConfig,
    url: EndpointUrl,
    body_json: String,
) -> Result<HttpRequest, FailureKind> {
    let headers = HttpHeaders::for_json_request(config.bearer_token().cloned());
    assemble_http_request(url, headers, body_json, config.timeout_secs)
}

/// The prompt of a `Job`, rendered once, paired with the provider configuration.
///
/// Both producer provenance and the outbound HTTP request are derived from this single
/// rendered prompt, and [`NativeProviderConfig::render_job`] is the sole rendering path.
struct RenderedHttpJob<'a, P> {
    config: &'a P,
    prompt: String,
}

impl<P: NativeProviderConfig> RenderedHttpJob<'_, P> {
    fn provenance(&self) -> ProducerProvenance {
        self.config.record_prompt(&self.prompt)
    }

    fn into_request(self) -> Result<HttpRequest, FailureKind> {
        self.config.request_prompt(self.prompt)
    }
}

fn record_producer(
    provider: &str,
    model: &ModelName,
    instructions: Option<&SystemInstructions>,
    outbound_prompt: &serde_json::Value,
) -> ProducerProvenance {
    ProviderName::try_new(provider.to_owned()).map_or(ProducerProvenance::Synthetic, |provider| {
        ProducerProvenance::Recorded(RecordedProducer::new(
            provider,
            Some(model.clone()),
            instructions.map(|text| text.as_str().as_bytes().to_vec()),
            outbound_prompt.to_string().into_bytes(),
        ))
    })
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
                | TransportError::NoScriptedResponse
                | TransportError::TransportPanicked => out == FailureKind::CapabilityError,
            },
    {
        match error {
            TransportError::TimedOut(_) => FailureKind::TimedOut,
            TransportError::InsecureAuthorizationEndpoint
            | TransportError::RequestBodyTooLarge { .. } => FailureKind::ValidationRejected,
            TransportError::IoFailed(_)
            | TransportError::UnconfirmedTermination(_)
            | TransportError::InvalidResponse(_)
            | TransportError::NoScriptedResponse
            | TransportError::TransportPanicked => FailureKind::CapabilityError,
        }
    }
}

#[derive(Debug, Default)]
struct UsageTracker {
    last_usage: Option<TokenUsage>,
    total_usage: TokenUsage,
    last_cost: Option<CostMicros>,
    total_cost: CostMicros,
    last_tool_calls: Vec<ToolCall>,
}

impl UsageTracker {
    const fn new() -> Self {
        Self {
            last_usage: None,
            total_usage: TokenUsage::zero(),
            last_cost: None,
            total_cost: CostMicros::ZERO,
            last_tool_calls: Vec::new(),
        }
    }

    fn record_optional(&mut self, accounting: Option<&TranslatedAccounting>) {
        if let Some(accounting) = accounting {
            self.record(accounting);
        }
    }

    fn record(&mut self, accounting: &TranslatedAccounting) {
        self.last_usage = accounting.usage;
        if let Some(usage) = accounting.usage {
            self.total_usage = self.total_usage.saturating_add(usage);
        }
        self.last_cost = accounting.cost;
        if let Some(cost) = accounting.cost {
            self.total_cost = self.total_cost.saturating_add(cost);
        }
        self.last_tool_calls.clone_from(&accounting.tool_calls);
    }
}

#[derive(Debug, Default)]
struct TranslatedAccounting {
    usage: Option<TokenUsage>,
    cost: Option<CostMicros>,
    tool_calls: Vec<ToolCall>,
}

#[derive(Debug)]
struct TranslatedHttpResponse {
    report: WorkerReport<String>,
    accounting: Option<TranslatedAccounting>,
}

fn translate_payload_to_report(
    job_id: JobId,
    output_text: Option<&str>,
    tool_calls: Vec<ToolCall>,
    usage: Option<TokenUsage>,
    pricing: Option<TokenPricing>,
) -> TranslatedHttpResponse {
    let cost = usage.and_then(|u| pricing.map(|p| p.estimate_cost(u)));
    let structured_json = output_text.map(str::to_owned).or_else(|| {
        tool_calls
            .iter()
            .find(|call| call.name.as_str() == PROVIDER_RESPONSE_SCHEMA_NAME)
            .map(|call| call.arguments.to_string())
    });

    let report = match structured_json.as_deref().map(parse_provider_response) {
        Some(Ok(parsed)) => WorkerReport::Succeeded {
            job: job_id,
            outcome: parsed.outcome,
            context_delta: parsed.context_delta.items().to_vec(),
            expansion: parsed.expansion,
        },
        Some(Err(_)) | None => {
            WorkerReport::Failed { job: job_id, reason: FailureKind::ValidationRejected }
        }
    };

    TranslatedHttpResponse {
        report,
        accounting: Some(TranslatedAccounting { usage, cost, tool_calls }),
    }
}

const fn map_open_responses_gateway_error(error: &GatewayError) -> FailureKind {
    match error {
        GatewayError::ApiError { .. }
        | GatewayError::IncompleteStatus(_)
        | GatewayError::IncompleteStream => FailureKind::CapabilityError,
        GatewayError::Refusal(_)
        | GatewayError::MissingOutputText
        | GatewayError::UnexpectedMessageRole(_)
        | GatewayError::IncompleteMessageStatus(_)
        | GatewayError::IncompleteFunctionCallStatus(_)
        | GatewayError::InvalidToolCall(_)
        | GatewayError::InvalidUsage(_)
        | GatewayError::MalformedStreamEvent(_) => FailureKind::ValidationRejected,
    }
}

const fn map_gemini_gateway_error(error: &GeminiGatewayError) -> FailureKind {
    match error {
        GeminiGatewayError::ApiError { .. }
        | GeminiGatewayError::IncompleteFinishReason(_)
        | GeminiGatewayError::IncompleteStream => FailureKind::CapabilityError,
        GeminiGatewayError::PromptBlocked(_)
        | GeminiGatewayError::Refusal(_)
        | GeminiGatewayError::UnexpectedRole(_)
        | GeminiGatewayError::InvalidToolCall(_)
        | GeminiGatewayError::InvalidUsage(_)
        | GeminiGatewayError::MissingOutput
        | GeminiGatewayError::MalformedStreamEvent(_) => FailureKind::ValidationRejected,
    }
}

trait NativeProviderConfig {
    /// Response schema profile embedded in rendered prompts for this provider.
    const SCHEMA_PROFILE: ResponseSchemaProfile;

    fn timeout_secs(&self) -> TimeoutSecs;

    fn render_job(
        &self,
        catalog_ids: &[PatternId],
        job: &DispatchedJob<String>,
    ) -> RenderedHttpJob<'_, Self>
    where
        Self: Sized,
    {
        let prompt = render_job_prompt_for_profile(job, catalog_ids, Self::SCHEMA_PROFILE);
        RenderedHttpJob { config: self, prompt }
    }

    fn record_prompt(&self, prompt: &str) -> ProducerProvenance;
    fn request_prompt(&self, prompt: String) -> Result<HttpRequest, FailureKind>;
    fn translate_http_response(
        &self,
        job_id: JobId,
        response: &HttpResponse,
    ) -> TranslatedHttpResponse;
}

impl NativeProviderConfig for OpenResponsesConfig {
    const SCHEMA_PROFILE: ResponseSchemaProfile = ResponseSchemaProfile::OpenAiStrict;

    fn timeout_secs(&self) -> TimeoutSecs {
        self.timeout_secs
    }

    fn record_prompt(&self, prompt: &str) -> ProducerProvenance {
        let instructions = self.instructions.as_ref();
        let outbound = serde_json::json!({
            "instructions": instructions.map(SystemInstructions::as_str),
            "input": prompt,
        });
        record_producer("openresponses", &self.model, instructions, &outbound)
    }

    fn request_prompt(&self, prompt: String) -> Result<HttpRequest, FailureKind> {
        let prompt = PromptText::try_new(prompt).map_err(|_| FailureKind::ValidationRejected)?;
        let url = self.base_url().responses_url().map_err(|_| FailureKind::CapabilityError)?;
        let request_dto = build_responses_request(self, &prompt);
        assemble_open_responses_http_request(self, url, request_dto.to_json_value().to_string())
    }

    fn translate_http_response(
        &self,
        job_id: JobId,
        response: &HttpResponse,
    ) -> TranslatedHttpResponse {
        if response.status_code.is_timeout() {
            return TranslatedHttpResponse {
                report: WorkerReport::Failed { job: job_id, reason: FailureKind::TimedOut },
                accounting: None,
            };
        }
        if !response.status_code.is_success() {
            return TranslatedHttpResponse {
                report: WorkerReport::Failed { job: job_id, reason: FailureKind::CapabilityError },
                accounting: None,
            };
        }

        let response_dto = if self.stream {
            match decode_open_responses_sse(response.body.as_str()) {
                Ok(dto) => dto,
                Err(err) => {
                    return TranslatedHttpResponse {
                        report: WorkerReport::Failed {
                            job: job_id,
                            reason: map_open_responses_gateway_error(&err),
                        },
                        accounting: None,
                    };
                }
            }
        } else {
            let Ok(dto) = serde_json::from_str::<ResponsesResponseDto>(response.body.as_str())
            else {
                return TranslatedHttpResponse {
                    report: WorkerReport::Failed {
                        job: job_id,
                        reason: FailureKind::ValidationRejected,
                    },
                    accounting: None,
                };
            };
            dto
        };

        let extracted = match extract_open_responses_output(&response_dto) {
            Ok(output) => output,
            Err(err) => {
                return TranslatedHttpResponse {
                    report: WorkerReport::Failed {
                        job: job_id,
                        reason: map_open_responses_gateway_error(&err),
                    },
                    accounting: None,
                };
            }
        };

        translate_payload_to_report(
            job_id,
            extracted.output_text.as_deref(),
            extracted.tool_calls,
            extracted.usage,
            self.pricing,
        )
    }
}

impl NativeProviderConfig for GeminiConfig {
    const SCHEMA_PROFILE: ResponseSchemaProfile = ResponseSchemaProfile::Standard;

    fn timeout_secs(&self) -> TimeoutSecs {
        self.timeout_secs
    }

    fn record_prompt(&self, prompt: &str) -> ProducerProvenance {
        let instructions = self.instructions.as_ref();
        let outbound = serde_json::json!({
            "systemInstruction": instructions.map(SystemInstructions::as_str),
            "cachedContent": self.cached_content.as_ref().map(GeminiCachedContentName::as_str),
            "input": prompt,
        });
        record_producer("gemini", &self.model, instructions, &outbound)
    }

    fn request_prompt(&self, prompt: String) -> Result<HttpRequest, FailureKind> {
        let prompt = PromptText::try_new(prompt).map_err(|_| FailureKind::ValidationRejected)?;
        let url = self.validate_endpoint().map_err(|_| FailureKind::CapabilityError)?;
        let request_dto = build_gemini_request(self, &prompt);
        let headers = HttpHeaders::for_gemini_json_request(self.api_key().cloned());
        assemble_http_request(
            url,
            headers,
            request_dto.to_json_value().to_string(),
            self.timeout_secs,
        )
    }

    fn translate_http_response(
        &self,
        job_id: JobId,
        response: &HttpResponse,
    ) -> TranslatedHttpResponse {
        if response.status_code.is_timeout() {
            return TranslatedHttpResponse {
                report: WorkerReport::Failed { job: job_id, reason: FailureKind::TimedOut },
                accounting: None,
            };
        }
        if !response.status_code.is_success() {
            return TranslatedHttpResponse {
                report: WorkerReport::Failed { job: job_id, reason: FailureKind::CapabilityError },
                accounting: None,
            };
        }

        let response_dto = if self.stream {
            match decode_gemini_sse(response.body.as_str()) {
                Ok(dto) => dto,
                Err(err) => {
                    return TranslatedHttpResponse {
                        report: WorkerReport::Failed {
                            job: job_id,
                            reason: map_gemini_gateway_error(&err),
                        },
                        accounting: None,
                    };
                }
            }
        } else {
            let Ok(dto) =
                serde_json::from_str::<GeminiGenerateContentResponseDto>(response.body.as_str())
            else {
                return TranslatedHttpResponse {
                    report: WorkerReport::Failed {
                        job: job_id,
                        reason: FailureKind::ValidationRejected,
                    },
                    accounting: None,
                };
            };
            dto
        };

        let extracted = match extract_gemini_output(&response_dto) {
            Ok(output) => output,
            Err(err) => {
                return TranslatedHttpResponse {
                    report: WorkerReport::Failed {
                        job: job_id,
                        reason: map_gemini_gateway_error(&err),
                    },
                    accounting: None,
                };
            }
        };

        translate_payload_to_report(
            job_id,
            extracted.output_text.as_deref(),
            extracted.tool_calls,
            extracted.usage,
            self.pricing,
        )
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
            out@ > 1 ==> (out@ - 1) * 1_000 < remaining_ms,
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

/// Return whether either time limit of a `Job` has passed on `clock`.
fn is_expired(
    deadline: MonotonicInstant,
    deadline_epoch_ms: Option<EpochMillis>,
    clock: &dyn ClockPort,
) -> bool {
    clock.now().has_reached(deadline)
        || deadline_epoch_ms
            .is_some_and(|epoch_deadline| clock.now_epoch_millis().has_reached(epoch_deadline))
}

#[derive(Debug)]
struct UnconfirmedHttpStop {
    handle: UnconfirmedHttpSlot,
    reason: FailureKind,
}

impl UnconfirmedHttpStop {
    /// Keep an exchange that failed and whose stop is not confirmed. If a time limit of its
    /// `Job` has been reached by now, it is kept as timed out, whatever the error says.
    fn after_failed_exchange(
        error: &TransportError,
        handle: Option<BoxedSpawnedHttpRequest>,
        deadline: MonotonicInstant,
        deadline_epoch_ms: Option<EpochMillis>,
        clock: &dyn ClockPort,
    ) -> Self {
        let reason = if is_expired(deadline, deadline_epoch_ms, clock) {
            FailureKind::TimedOut
        } else {
            map_transport_error(error)
        };
        Self { handle: UnconfirmedHttpSlot(handle), reason }
    }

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
    Cancelled(CancelSignal),
}

const fn merge_cancel_signal(
    existing: Option<CancelSignal>,
    incoming: CancelSignal,
) -> CancelSignal {
    match (existing, incoming) {
        (Some(CancelSignal::Requested(ev)), CancelSignal::FenceRetired) => {
            CancelSignal::Requested(ev)
        }
        _ => incoming,
    }
}

#[derive(Debug)]
struct PendingHttpJob {
    job_id: JobId,
    deadline_epoch_ms: Option<EpochMillis>,
    /// The finished request, so the sent prompt matches what was recorded at dispatch.
    request: Result<HttpRequest, FailureKind>,
    cancel_state: PendingCancelState,
}

#[derive(Debug)]
struct HttpReportLatch {
    unacked: Option<(WorkerReport<String>, Option<JobReportSeq>)>,
    sequencer: JobReportSequencer,
}

impl HttpReportLatch {
    const fn new() -> Self {
        Self { unacked: None, sequencer: JobReportSequencer::new() }
    }

    fn register_job(&mut self, job: JobId) {
        self.sequencer.register_job(job);
    }

    fn restore_cursor(&mut self, job: JobId, cursor: JobReportCursor) {
        self.sequencer.restore_cursor(job, cursor);
    }

    fn take_unacked(&mut self) -> Option<WorkerReport<String>> {
        self.unacked.take().map(|(report, _)| report)
    }

    fn consume_next(&mut self, report: WorkerReport<String>) -> WorkerReport<String> {
        let _ = self.sequencer.next_seq(report.job_id(), report.is_terminal());
        report
    }

    fn peek_unacked(&self) -> Option<WorkerReport<String>> {
        self.unacked.as_ref().map(|(report, _)| report.clone())
    }

    fn peek_unacked_seq(&self) -> Option<JobReportSeq> {
        self.unacked.as_ref().and_then(|(_, seq)| *seq)
    }

    fn peek_unacked_sequenced(&self) -> Option<SequencedWorkerReport<String>> {
        self.unacked.as_ref().and_then(|(report, seq)| {
            seq.map(|s| SequencedWorkerReport { seq: s, report: report.clone() })
        })
    }

    fn latch_next(&mut self, report: WorkerReport<String>) -> WorkerReport<String> {
        let seq = self.sequencer.next_seq(report.job_id(), report.is_terminal());
        self.unacked = Some((report.clone(), seq));
        report
    }

    fn acknowledge(&mut self, job: JobId) {
        if self.unacked.as_ref().is_some_and(|(report, _)| report.job_id() == job) {
            self.unacked = None;
        }
    }

    fn owns_job(&self, job: JobId) -> bool {
        self.unacked.as_ref().is_some_and(|(report, _)| report.job_id() == job)
    }

    const fn is_unacked(&self) -> bool {
        self.unacked.is_some()
    }
}

/// [`WorkerPort`] adapter executing atomic `Job`s over an `OpenResponses`
/// `/responses` endpoint (or a native Gemini `generateContent` /
/// `streamGenerateContent` endpoint via [`GeminiWorkerPort`]).
///
/// Defers HTTP execution until [`WorkerPort::poll_report`] drains the queued
/// `Started` report so pre-execution [`WorkerPort::send_cancel`] calls emit
/// `CancelAcknowledged` (for [`CancelSignal::Requested`]) and
/// `Failed(Cancelled)` without sending any HTTP request.
#[derive(Debug)]
pub struct OpenResponsesWorkerPort<T, C = SystemClock, P = OpenResponsesConfig> {
    config: P,
    transport: T,
    clock: C,
    catalog_ids: Vec<PatternId>,
    session: WorkerSessionContextSlot<String>,
    pending: VecDeque<PendingHttpJob>,
    unconfirmed_stops: BTreeMap<JobId, UnconfirmedHttpStop>,
    reports: VecDeque<WorkerReport<String>>,
    report_latch: HttpReportLatch,
    usage: UsageTracker,
}

/// Native Gemini [`WorkerPort`] adapter executing atomic `Job`s over
/// `generateContent` or `streamGenerateContent?alt=sse` via an injectable
/// [`HttpTransport`] and [`ClockPort`].
pub type GeminiWorkerPort<T, C = SystemClock> = OpenResponsesWorkerPort<T, C, GeminiConfig>;

/// Type alias for an [`OpenResponsesWorkerPort`] wrapped in [`OrderedWorkerPort`]
/// to enforce monotonic per-job report delivery.
pub type OrderedOpenResponsesWorkerPort<T, C = SystemClock, P = OpenResponsesConfig> =
    OrderedWorkerPort<OpenResponsesWorkerPort<T, C, P>, String>;

/// Type alias for a [`GeminiWorkerPort`] wrapped in [`OrderedWorkerPort`] to
/// enforce monotonic per-job report delivery.
pub type OrderedGeminiWorkerPort<T, C = SystemClock> =
    OrderedOpenResponsesWorkerPort<T, C, GeminiConfig>;

impl<T, P> OpenResponsesWorkerPort<T, SystemClock, P> {
    /// Construct a native HTTP worker with validated config, transport, and catalog IDs.
    #[must_use]
    pub const fn new(config: P, transport: T, catalog_ids: Vec<PatternId>) -> Self {
        Self::with_clock(config, transport, SystemClock::new(), catalog_ids)
    }
}

impl<T, C, P> OpenResponsesWorkerPort<T, C, P> {
    /// Construct a native HTTP worker with an explicit [`ClockPort`] driving
    /// durable and per-job execution deadlines.
    #[must_use]
    pub const fn with_clock(
        config: P,
        transport: T,
        clock: C,
        catalog_ids: Vec<PatternId>,
    ) -> Self {
        Self {
            config,
            transport,
            clock,
            catalog_ids,
            session: WorkerSessionContextSlot::new(),
            pending: VecDeque::new(),
            unconfirmed_stops: BTreeMap::new(),
            reports: VecDeque::new(),
            report_latch: HttpReportLatch::new(),
            usage: UsageTracker::new(),
        }
    }

    /// Wrap this [`OpenResponsesWorkerPort`] in an [`OrderedWorkerPort`]
    /// enforcing monotonic per-job report delivery.
    #[inline]
    #[must_use]
    pub const fn into_ordered(self) -> OrderedOpenResponsesWorkerPort<T, C, P> {
        OrderedWorkerPort::new(self)
    }

    /// Borrow the active [`ClockPort`].
    #[inline]
    #[must_use]
    pub const fn clock(&self) -> &C {
        &self.clock
    }

    /// Borrow the active provider configuration.
    #[inline]
    #[must_use]
    pub const fn config(&self) -> &P {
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

    /// Replace the advertised `PatternId` list included in the requests of jobs dispatched
    /// from now on. Jobs that already wait keep the list they were dispatched with.
    pub fn set_catalog_ids(&mut self, catalog_ids: Vec<PatternId>) {
        self.catalog_ids = catalog_ids;
    }

    /// Return the number of dispatched `Job`s still waiting to execute.
    #[inline]
    #[must_use]
    pub fn pending_count(&self) -> usize {
        self.pending.len()
    }

    /// Return the validated [`TokenUsage`] from the most recently completed HTTP exchange.
    #[inline]
    #[must_use]
    pub const fn last_usage(&self) -> Option<TokenUsage> {
        self.usage.last_usage
    }

    /// Return the cumulative saturating [`TokenUsage`] across completed HTTP exchanges.
    #[inline]
    #[must_use]
    pub const fn total_usage(&self) -> TokenUsage {
        self.usage.total_usage
    }

    /// Return the estimated [`CostMicros`] from the most recently completed HTTP exchange.
    #[inline]
    #[must_use]
    pub const fn last_cost(&self) -> Option<CostMicros> {
        self.usage.last_cost
    }

    /// Return the cumulative saturating [`CostMicros`] across completed HTTP exchanges.
    #[inline]
    #[must_use]
    pub const fn total_cost(&self) -> CostMicros {
        self.usage.total_cost
    }

    /// Return validated [`ToolCall`] invocations captured from the most recently completed exchange.
    #[inline]
    #[must_use]
    pub fn last_tool_calls(&self) -> &[ToolCall] {
        &self.usage.last_tool_calls
    }
}

impl<T: HttpTransport, C: ClockPort, P> OpenResponsesWorkerPort<T, C, P> {
    fn execute_job(
        &mut self,
        job_id: JobId,
        deadline_epoch_ms: Option<EpochMillis>,
        request: Result<HttpRequest, FailureKind>,
    ) -> Option<WorkerReport<String>>
    where
        P: NativeProviderConfig,
    {
        let mut request = match request {
            Ok(req) => req,
            Err(reason) => return Some(WorkerReport::Failed { job: job_id, reason }),
        };

        let effective_timeout =
            effective_http_timeout(self.config.timeout_secs(), self.transport.max_timeout_secs());
        let start_mono = self.clock.now();
        let (budget_ms, live_deadline) = if let Some(deadline_epoch) = deadline_epoch_ms {
            let now_epoch = self.clock.now_epoch_millis();
            if now_epoch.has_reached(deadline_epoch) {
                return Some(WorkerReport::Failed { job: job_id, reason: FailureKind::TimedOut });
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
                    job: job_id,
                    reason: FailureKind::CapabilityError,
                });
            }
            Err(failure) => match failure.confirm_stop() {
                Err(UnconfirmedExchange { error: err, stop_handle }) => {
                    let stop = UnconfirmedHttpStop::after_failed_exchange(
                        &err,
                        stop_handle,
                        live_deadline,
                        deadline_epoch_ms,
                        &self.clock,
                    );
                    drop(self.unconfirmed_stops.insert(job_id, stop));
                    return None;
                }
                Ok((err, _)) => {
                    return Some(WorkerReport::Failed {
                        job: job_id,
                        reason: map_transport_error(&err),
                    });
                }
            },
        };

        let expired = is_expired(live_deadline, deadline_epoch_ms, &self.clock);
        let run = StoppedRun::Finished(&response);
        let done = complete_stopped_exchange(job_id, run, expired, &self.config);
        self.usage.record_optional(done.accounting.as_ref());
        Some(done.report)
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

    fn dispatch_impl(&mut self, job: &DispatchedJob<String>)
    where
        P: NativeProviderConfig,
    {
        let request = self.config.render_job(&self.catalog_ids, job).into_request();
        self.report_latch.register_job(job.job_id);
        self.reports.push_back(WorkerReport::Started { job: job.job_id });
        self.pending.push_back(PendingHttpJob {
            job_id: job.job_id,
            deadline_epoch_ms: job.deadline_epoch_ms,
            request,
            cancel_state: PendingCancelState::Active,
        });
    }

    fn send_cancel_impl(&mut self, job: JobId, signal: CancelSignal)
    where
        P: NativeProviderConfig,
    {
        for entry in &mut self.pending {
            if entry.job_id == job {
                let existing = match entry.cancel_state {
                    PendingCancelState::Active => None,
                    PendingCancelState::Cancelled(sig) => Some(sig),
                };
                entry.cancel_state =
                    PendingCancelState::Cancelled(merge_cancel_signal(existing, signal));
            }
        }
    }

    fn poll_next_report_raw(&mut self) -> Option<WorkerReport<String>>
    where
        P: NativeProviderConfig,
    {
        if let Some(report) = self.reports.pop_front() {
            return Some(report);
        }
        if let Some(report) = self.poll_unconfirmed_stops() {
            return Some(report);
        }

        let entry = self.pending.pop_front()?;
        if let PendingCancelState::Cancelled(signal) = entry.cancel_state {
            return match signal {
                CancelSignal::Requested(cancel_event) => {
                    self.reports.push_back(WorkerReport::Failed {
                        job: entry.job_id,
                        reason: FailureKind::Cancelled,
                    });
                    Some(WorkerReport::CancelAcknowledged { job: entry.job_id, cancel_event })
                }
                CancelSignal::FenceRetired => {
                    Some(WorkerReport::Failed { job: entry.job_id, reason: FailureKind::Cancelled })
                }
            };
        }

        self.execute_job(entry.job_id, entry.deadline_epoch_ms, entry.request)
    }

    fn poll_report_impl(&mut self) -> Option<WorkerReport<String>>
    where
        P: NativeProviderConfig,
    {
        if let Some(report) = self.report_latch.take_unacked() {
            return Some(report);
        }
        let report = self.poll_next_report_raw()?;
        Some(self.report_latch.consume_next(report))
    }

    fn poll_durable_report_impl(&mut self) -> Option<WorkerReport<String>>
    where
        P: NativeProviderConfig,
    {
        if let Some(report) = self.report_latch.peek_unacked() {
            return Some(report);
        }
        let next = self.poll_next_report_raw()?;
        Some(self.report_latch.latch_next(next))
    }

    fn poll_sequenced_report_impl(&mut self) -> Option<SequencedWorkerReport<String>>
    where
        P: NativeProviderConfig,
    {
        drop(self.poll_durable_report_impl());
        self.report_latch.peek_unacked_sequenced()
    }

    fn acknowledge_report_impl(&mut self, job: JobId) {
        self.report_latch.acknowledge(job);
    }

    fn unacknowledged_report_impl(&self) -> Option<WorkerReport<String>> {
        self.report_latch.peek_unacked()
    }

    fn unacknowledged_report_seq_impl(&self) -> Option<JobReportSeq> {
        self.report_latch.peek_unacked_seq()
    }

    fn restore_job_report_cursor_impl(&mut self, job: JobId, cursor: JobReportCursor) {
        self.report_latch.restore_cursor(job, cursor);
    }

    fn job_ownership_impl(&self, job: JobId) -> WorkerJobOwnership {
        if self.report_latch.owns_job(job)
            || self.reports.iter().any(|report| report.job_id() == job)
            || self.pending.iter().any(|entry| entry.job_id == job)
            || self.unconfirmed_stops.contains_key(&job)
        {
            WorkerJobOwnership::Owned
        } else {
            WorkerJobOwnership::Unknown
        }
    }

    fn retention_state_impl(&self) -> WorkerRetentionState {
        if self.report_latch.is_unacked()
            || !self.reports.is_empty()
            || !self.pending.is_empty()
            || !self.unconfirmed_stops.is_empty()
        {
            WorkerRetentionState::RetainingWork
        } else {
            WorkerRetentionState::Clean
        }
    }

    fn verify_session_binding_impl(
        &self,
        expected: SessionBinding,
    ) -> Result<(), WorkerSessionError> {
        verify_worker_session_binding(self.session.binding(), self.retention_state_impl(), expected)
    }

    fn bind_session_impl(&mut self, binding: SessionBinding) -> Result<(), WorkerSessionError> {
        let retention = self.retention_state_impl();
        self.session.bind_or_verify_binding_with_state(binding, retention)
    }

    fn verify_session_binding_with_context_impl(
        &self,
        expected: SessionBinding,
        initial_context: &Context<String>,
    ) -> Result<(), WorkerSessionError> {
        self.session.verify_with_state(expected, initial_context, self.retention_state_impl())
    }

    fn bind_session_with_context_impl(
        &mut self,
        binding: SessionBinding,
        initial_context: &Context<String>,
    ) -> Result<(), WorkerSessionError> {
        let retention = self.retention_state_impl();
        self.session.bind_or_verify_with_state(binding, initial_context, retention)
    }

    fn next_job_deadline_impl(&self) -> EpochMillis
    where
        P: NativeProviderConfig,
    {
        let effective =
            effective_http_timeout(self.config.timeout_secs(), self.transport.max_timeout_secs());
        self.clock.now_epoch_millis().saturating_add_millis(http_timeout_ms(effective))
    }
}

impl<T: HttpTransport, C: ClockPort> WorkerPort<String>
    for OpenResponsesWorkerPort<T, C, OpenResponsesConfig>
{
    fn dispatch(&mut self, job: DispatchedJob<String>) -> Result<(), WorkerError> {
        self.dispatch_impl(&job);
        Ok(())
    }

    fn send_cancel(&mut self, job: JobId, signal: CancelSignal) {
        self.send_cancel_impl(job, signal);
    }

    fn poll_report(&mut self) -> Option<WorkerReport<String>> {
        self.poll_report_impl()
    }

    fn poll_durable_report(&mut self) -> Option<WorkerReport<String>> {
        self.poll_durable_report_impl()
    }

    fn poll_sequenced_report(&mut self) -> Option<SequencedWorkerReport<String>> {
        self.poll_sequenced_report_impl()
    }

    fn acknowledge_report(&mut self, job: JobId) {
        self.acknowledge_report_impl(job);
    }

    fn unacknowledged_report(&self) -> Option<WorkerReport<String>> {
        self.unacknowledged_report_impl()
    }

    fn unacknowledged_report_seq(&self) -> Option<JobReportSeq> {
        self.unacknowledged_report_seq_impl()
    }

    fn job_ownership(&self, job: JobId) -> WorkerJobOwnership {
        self.job_ownership_impl(job)
    }

    fn session_binding(&self) -> Option<SessionBinding> {
        self.session.binding()
    }

    fn retention_state(&self) -> WorkerRetentionState {
        self.retention_state_impl()
    }

    fn verify_session_binding(&self, expected: SessionBinding) -> Result<(), WorkerSessionError> {
        self.verify_session_binding_impl(expected)
    }

    fn bind_session(&mut self, binding: SessionBinding) -> Result<(), WorkerSessionError> {
        self.bind_session_impl(binding)
    }

    fn session_initial_context(&self) -> Option<&Context<String>> {
        self.session.initial_context()
    }

    fn verify_session_binding_with_context(
        &self,
        expected: SessionBinding,
        initial_context: &Context<String>,
    ) -> Result<(), WorkerSessionError> {
        self.verify_session_binding_with_context_impl(expected, initial_context)
    }

    fn bind_session_with_context(
        &mut self,
        binding: SessionBinding,
        initial_context: &Context<String>,
    ) -> Result<(), WorkerSessionError> {
        self.bind_session_with_context_impl(binding, initial_context)
    }

    fn next_job_deadline(&self, _target: JobDeadlineTarget) -> Option<EpochMillis> {
        Some(self.next_job_deadline_impl())
    }

    fn producer_provenance(&self, job: &DispatchedJob<String>) -> ProducerProvenance {
        self.config.render_job(&self.catalog_ids, job).provenance()
    }

    fn current_epoch_millis(&self) -> Option<EpochMillis> {
        Some(self.clock.now_epoch_millis())
    }

    fn restore_job_report_cursor(&mut self, job: JobId, cursor: JobReportCursor) {
        self.restore_job_report_cursor_impl(job, cursor);
    }

    fn deliver_steering_guidance(&mut self, _job: JobId, _guidance: &[SteeringGuidance]) {}
}

impl<T: HttpTransport, C: ClockPort> WorkerPort<String>
    for OpenResponsesWorkerPort<T, C, GeminiConfig>
{
    fn dispatch(&mut self, job: DispatchedJob<String>) -> Result<(), WorkerError> {
        self.dispatch_impl(&job);
        Ok(())
    }

    fn send_cancel(&mut self, job: JobId, signal: CancelSignal) {
        self.send_cancel_impl(job, signal);
    }

    fn poll_report(&mut self) -> Option<WorkerReport<String>> {
        self.poll_report_impl()
    }

    fn poll_durable_report(&mut self) -> Option<WorkerReport<String>> {
        self.poll_durable_report_impl()
    }

    fn poll_sequenced_report(&mut self) -> Option<SequencedWorkerReport<String>> {
        self.poll_sequenced_report_impl()
    }

    fn acknowledge_report(&mut self, job: JobId) {
        self.acknowledge_report_impl(job);
    }

    fn unacknowledged_report(&self) -> Option<WorkerReport<String>> {
        self.unacknowledged_report_impl()
    }

    fn unacknowledged_report_seq(&self) -> Option<JobReportSeq> {
        self.unacknowledged_report_seq_impl()
    }

    fn job_ownership(&self, job: JobId) -> WorkerJobOwnership {
        self.job_ownership_impl(job)
    }

    fn session_binding(&self) -> Option<SessionBinding> {
        self.session.binding()
    }

    fn retention_state(&self) -> WorkerRetentionState {
        self.retention_state_impl()
    }

    fn verify_session_binding(&self, expected: SessionBinding) -> Result<(), WorkerSessionError> {
        self.verify_session_binding_impl(expected)
    }

    fn bind_session(&mut self, binding: SessionBinding) -> Result<(), WorkerSessionError> {
        self.bind_session_impl(binding)
    }

    fn session_initial_context(&self) -> Option<&Context<String>> {
        self.session.initial_context()
    }

    fn verify_session_binding_with_context(
        &self,
        expected: SessionBinding,
        initial_context: &Context<String>,
    ) -> Result<(), WorkerSessionError> {
        self.verify_session_binding_with_context_impl(expected, initial_context)
    }

    fn bind_session_with_context(
        &mut self,
        binding: SessionBinding,
        initial_context: &Context<String>,
    ) -> Result<(), WorkerSessionError> {
        self.bind_session_with_context_impl(binding, initial_context)
    }

    fn next_job_deadline(&self, _target: JobDeadlineTarget) -> Option<EpochMillis> {
        Some(self.next_job_deadline_impl())
    }

    fn producer_provenance(&self, job: &DispatchedJob<String>) -> ProducerProvenance {
        self.config.render_job(&self.catalog_ids, job).provenance()
    }

    fn current_epoch_millis(&self) -> Option<EpochMillis> {
        Some(self.clock.now_epoch_millis())
    }

    fn restore_job_report_cursor(&mut self, job: JobId, cursor: JobReportCursor) {
        self.restore_job_report_cursor_impl(job, cursor);
    }

    fn deliver_steering_guidance(&mut self, _job: JobId, _guidance: &[SteeringGuidance]) {}
}

const MAX_STOPPING_CANCEL_ATTEMPTS: u8 = 16;

#[verin::domain(1..=16)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct StoppingCancelAttempts(NonZeroU8);

const _: () = assert!(
    core::mem::size_of::<Option<StoppingCancelAttempts>>()
        == core::mem::size_of::<StoppingCancelAttempts>()
);

impl StoppingCancelAttempts {
    const MAX: Self = Self::const_new::<MAX_STOPPING_CANCEL_ATTEMPTS>();
}

verin::verus! {
    impl StoppingCancelAttempts {
        const fn as_u8(self) -> (out: u8)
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
            let prev = self.as_u8() - 1;
            let nz = NonZeroU8::new(prev)?;
            Self::try_new(nz).ok()
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HttpStopReason {
    Cancelled(CancelSignal),
    TimedOut,
    PollFailure(FailureKind),
}

impl HttpStopReason {
    /// Return how an exchange ended that was stopped for this reason, and that may have left a
    /// `response`.
    const fn stopped_run(self, response: Option<&HttpResponse>) -> StoppedRun<&HttpResponse, Self> {
        match (self, response) {
            (Self::Cancelled(_), Some(response)) => StoppedRun::Finished(response),
            (Self::Cancelled(_), None) => StoppedRun::Cancelled(self),
            (Self::TimedOut | Self::PollFailure(_), _) => StoppedRun::Failed(self),
        }
    }

    const fn into_confirmed_completion(self, job_id: JobId) -> CompletedHttpJob {
        match self {
            Self::Cancelled(CancelSignal::Requested(cancel_event)) => CompletedHttpJob {
                report: WorkerReport::CancelAcknowledged { job: job_id, cancel_event },
                follow_up: Some(WorkerReport::Failed {
                    job: job_id,
                    reason: FailureKind::Cancelled,
                }),
                accounting: None,
            },
            Self::Cancelled(CancelSignal::FenceRetired) => CompletedHttpJob {
                report: WorkerReport::Failed { job: job_id, reason: FailureKind::Cancelled },
                follow_up: None,
                accounting: None,
            },
            Self::TimedOut => CompletedHttpJob {
                report: WorkerReport::Failed { job: job_id, reason: FailureKind::TimedOut },
                follow_up: None,
                accounting: None,
            },
            Self::PollFailure(failure_reason) => CompletedHttpJob {
                report: WorkerReport::Failed { job: job_id, reason: failure_reason },
                follow_up: None,
                accounting: None,
            },
        }
    }
}

/// Build the report of an exchange that left nothing running.
fn complete_stopped_exchange<P: NativeProviderConfig>(
    job_id: JobId,
    run: StoppedRun<&HttpResponse, HttpStopReason>,
    time_limit_reached: bool,
    config: &P,
) -> CompletedHttpJob {
    match run.verdict(time_limit_reached) {
        RunVerdict::Result(response) => {
            let translated = config.translate_http_response(job_id, response);
            CompletedHttpJob {
                report: translated.report,
                follow_up: None,
                accounting: translated.accounting,
            }
        }
        RunVerdict::TimedOut => HttpStopReason::TimedOut.into_confirmed_completion(job_id),
        RunVerdict::StoppedFor(reason) => reason.into_confirmed_completion(job_id),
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
    accounting: Option<TranslatedAccounting>,
}

#[derive(Debug)]
struct LiveExchange<H> {
    handle: H,
    state: LiveExchangeState,
    deadline: MonotonicInstant,
    deadline_epoch_ms: Option<EpochMillis>,
}

impl<H: SpawnedHttpRequest> LiveExchange<H> {
    /// Cancel the exchange, and return the response if it had already finished.
    fn cancel_and_take_response(handle: &mut H) -> Result<Option<HttpResponse>, TransportError> {
        handle.cancel()?;
        Ok(match handle.poll_stop_status() {
            HttpStopStatus::ConfirmedWithResponse(response) => Some(response),
            HttpStopStatus::ConfirmedStopped
            | HttpStopStatus::StillRunning
            | HttpStopStatus::Inconclusive => None,
        })
    }

    fn poll_step<C: ClockPort, P: NativeProviderConfig>(
        &mut self,
        job_id: JobId,
        clock: &C,
        config: &P,
    ) -> Option<CompletedHttpJob> {
        match self.state {
            LiveExchangeState::Running => self.poll_running(job_id, clock, config),
            LiveExchangeState::Stopping { reason, attempts_remaining } => {
                self.poll_stopping(job_id, reason, attempts_remaining, clock, config)
            }
            LiveExchangeState::UnconfirmedStop { reason } => {
                self.poll_unconfirmed_stop(job_id, reason, clock, config)
            }
        }
    }

    fn poll_running<C: ClockPort, P: NativeProviderConfig>(
        &mut self,
        job_id: JobId,
        clock: &C,
        config: &P,
    ) -> Option<CompletedHttpJob> {
        if is_expired(self.deadline, self.deadline_epoch_ms, clock) {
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
                let expired = is_expired(self.deadline, self.deadline_epoch_ms, clock);
                let run = StoppedRun::Finished(&response);
                Some(complete_stopped_exchange(job_id, run, expired, config))
            }
            Ok(None) => None,
            Err(err) => {
                let reason = map_transport_error(&err);
                if self.handle.cancel().is_ok() {
                    Some(CompletedHttpJob {
                        report: WorkerReport::Failed { job: job_id, reason },
                        follow_up: None,
                        accounting: None,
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

    fn poll_stopping<C: ClockPort, P: NativeProviderConfig>(
        &mut self,
        job_id: JobId,
        reason: HttpStopReason,
        attempts_remaining: StoppingCancelAttempts,
        clock: &C,
        config: &P,
    ) -> Option<CompletedHttpJob> {
        if let Ok(response) = Self::cancel_and_take_response(&mut self.handle) {
            return Some(Self::complete_after_confirmed_stop(
                job_id,
                reason,
                response.as_ref(),
                clock,
                config,
                self.deadline,
                self.deadline_epoch_ms,
            ));
        }

        match self.handle.poll_stop_status() {
            HttpStopStatus::ConfirmedWithResponse(response) => {
                return Some(Self::complete_after_confirmed_stop(
                    job_id,
                    reason,
                    Some(&response),
                    clock,
                    config,
                    self.deadline,
                    self.deadline_epoch_ms,
                ));
            }
            HttpStopStatus::ConfirmedStopped => {
                return Some(Self::complete_after_confirmed_stop(
                    job_id,
                    reason,
                    None,
                    clock,
                    config,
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

    fn poll_unconfirmed_stop<C: ClockPort, P: NativeProviderConfig>(
        &mut self,
        job_id: JobId,
        reason: HttpStopReason,
        clock: &C,
        config: &P,
    ) -> Option<CompletedHttpJob> {
        match self.handle.poll_stop_status_after_cancel_exhaustion() {
            HttpStopStatus::ConfirmedWithResponse(response) => {
                Some(Self::complete_after_confirmed_stop(
                    job_id,
                    reason,
                    Some(&response),
                    clock,
                    config,
                    self.deadline,
                    self.deadline_epoch_ms,
                ))
            }
            HttpStopStatus::ConfirmedStopped => Some(Self::complete_after_confirmed_stop(
                job_id,
                reason,
                None,
                clock,
                config,
                self.deadline,
                self.deadline_epoch_ms,
            )),
            HttpStopStatus::StillRunning | HttpStopStatus::Inconclusive => None,
        }
    }

    fn complete_after_confirmed_stop<C: ClockPort, P: NativeProviderConfig>(
        job_id: JobId,
        reason: HttpStopReason,
        response: Option<&HttpResponse>,
        clock: &C,
        config: &P,
        deadline: MonotonicInstant,
        deadline_epoch_ms: Option<EpochMillis>,
    ) -> CompletedHttpJob {
        let run = reason.stopped_run(response);
        // A failure stands at any time, so the time limits are not read for it.
        let expired =
            !matches!(run, StoppedRun::Failed(_)) && is_expired(deadline, deadline_epoch_ms, clock);
        complete_stopped_exchange(job_id, run, expired, config)
    }
}

#[derive(Debug)]
enum InFlightHttpJob<H> {
    Exchange(LiveExchange<H>),
    UnconfirmedInitStop(UnconfirmedHttpStop),
}

/// Non-blocking [`WorkerPort`] adapter executing atomic `Job`s concurrently
/// over an `OpenResponses` `/responses` endpoint (or a native Gemini endpoint
/// via [`ConcurrentGeminiWorkerPort`]) using an injectable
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
pub struct ConcurrentOpenResponsesWorkerPort<
    S: HttpTransportSpawner,
    C = SystemClock,
    P = OpenResponsesConfig,
> {
    config: P,
    spawner: S,
    clock: C,
    catalog_ids: Vec<PatternId>,
    session: WorkerSessionContextSlot<String>,
    in_flight: BTreeMap<JobId, InFlightHttpJob<S::Handle>>,
    reports: VecDeque<WorkerReport<String>>,
    report_latch: HttpReportLatch,
    usage: UsageTracker,
}

/// Concurrent non-blocking Gemini [`WorkerPort`] adapter executing atomic `Job`s
/// concurrently over `generateContent` / `streamGenerateContent?alt=sse` via
/// an injectable [`HttpTransportSpawner`] and [`ClockPort`].
pub type ConcurrentGeminiWorkerPort<S, C = SystemClock> =
    ConcurrentOpenResponsesWorkerPort<S, C, GeminiConfig>;

/// Type alias for a [`ConcurrentOpenResponsesWorkerPort`] wrapped in
/// [`OrderedWorkerPort`] to enforce monotonic per-job report delivery.
pub type OrderedConcurrentOpenResponsesWorkerPort<S, C = SystemClock, P = OpenResponsesConfig> =
    OrderedWorkerPort<ConcurrentOpenResponsesWorkerPort<S, C, P>, String>;

/// Type alias for a [`ConcurrentGeminiWorkerPort`] wrapped in
/// [`OrderedWorkerPort`] to enforce monotonic per-job report delivery.
pub type OrderedConcurrentGeminiWorkerPort<S, C = SystemClock> =
    OrderedConcurrentOpenResponsesWorkerPort<S, C, GeminiConfig>;

impl<S: HttpTransportSpawner, P> ConcurrentOpenResponsesWorkerPort<S, SystemClock, P> {
    /// Construct a concurrent native HTTP worker with validated config,
    /// spawner, catalog IDs, and the real-OS [`SystemClock`].
    #[must_use]
    pub const fn new(config: P, spawner: S, catalog_ids: Vec<PatternId>) -> Self {
        Self::with_clock(config, spawner, SystemClock::new(), catalog_ids)
    }
}

impl<S: HttpTransportSpawner, C, P> ConcurrentOpenResponsesWorkerPort<S, C, P> {
    /// Construct a concurrent native HTTP worker with an explicit
    /// [`ClockPort`] driving per-job wall-clock deadlines.
    ///
    /// Clock injection is construction-only so active in-flight deadlines can
    /// never be shifted across unrelated clock origins.
    #[must_use]
    pub const fn with_clock(config: P, spawner: S, clock: C, catalog_ids: Vec<PatternId>) -> Self {
        Self {
            config,
            spawner,
            clock,
            catalog_ids,
            session: WorkerSessionContextSlot::new(),
            in_flight: BTreeMap::new(),
            reports: VecDeque::new(),
            report_latch: HttpReportLatch::new(),
            usage: UsageTracker::new(),
        }
    }

    /// Wrap this [`ConcurrentOpenResponsesWorkerPort`] in an [`OrderedWorkerPort`]
    /// enforcing monotonic per-job report delivery.
    #[inline]
    #[must_use]
    pub const fn into_ordered(self) -> OrderedConcurrentOpenResponsesWorkerPort<S, C, P> {
        OrderedWorkerPort::new(self)
    }

    /// Borrow the active [`ClockPort`].
    #[inline]
    #[must_use]
    pub const fn clock(&self) -> &C {
        &self.clock
    }

    /// Borrow the active provider configuration.
    #[inline]
    #[must_use]
    pub const fn config(&self) -> &P {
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

    /// Replace the advertised `PatternId` list included in the requests of jobs dispatched
    /// from now on.
    pub fn set_catalog_ids(&mut self, catalog_ids: Vec<PatternId>) {
        self.catalog_ids = catalog_ids;
    }

    /// Return the count of currently active in-flight `Job`s.
    #[inline]
    #[must_use]
    pub fn in_flight_count(&self) -> usize {
        self.in_flight.len()
    }

    /// Return the validated [`TokenUsage`] from the most recently completed HTTP exchange.
    #[inline]
    #[must_use]
    pub const fn last_usage(&self) -> Option<TokenUsage> {
        self.usage.last_usage
    }

    /// Return the cumulative saturating [`TokenUsage`] across completed HTTP exchanges.
    #[inline]
    #[must_use]
    pub const fn total_usage(&self) -> TokenUsage {
        self.usage.total_usage
    }

    /// Return the estimated [`CostMicros`] from the most recently completed HTTP exchange.
    #[inline]
    #[must_use]
    pub const fn last_cost(&self) -> Option<CostMicros> {
        self.usage.last_cost
    }

    /// Return the cumulative saturating [`CostMicros`] across completed HTTP exchanges.
    #[inline]
    #[must_use]
    pub const fn total_cost(&self) -> CostMicros {
        self.usage.total_cost
    }

    /// Return validated [`ToolCall`] invocations captured from the most recently completed exchange.
    #[inline]
    #[must_use]
    pub fn last_tool_calls(&self) -> &[ToolCall] {
        &self.usage.last_tool_calls
    }
}

impl<T: HttpTransport + Clone + Send + 'static, P>
    ConcurrentOpenResponsesWorkerPort<ThreadedHttpTransportSpawner<T>, SystemClock, P>
{
    /// Construct a concurrent native HTTP worker wrapping a cloneable
    /// [`HttpTransport`] in a [`ThreadedHttpTransportSpawner`].
    #[must_use]
    pub fn from_transport(config: P, transport: T, catalog_ids: Vec<PatternId>) -> Self {
        Self::new(config, ThreadedHttpTransportSpawner::new(transport), catalog_ids)
    }
}

impl<S: HttpTransportSpawner, C: ClockPort, P> ConcurrentOpenResponsesWorkerPort<S, C, P> {
    fn dispatch_impl(&mut self, job: &DispatchedJob<String>) -> Result<(), WorkerError>
    where
        P: NativeProviderConfig,
    {
        if self.in_flight.contains_key(&job.job_id) {
            return Err(WorkerError::DispatchRejected(format!(
                "job {} is already in flight",
                job.job_id
            )));
        }

        self.report_latch.register_job(job.job_id);
        let exchange = match self.config.render_job(&self.catalog_ids, job).into_request() {
            Ok(mut request) => {
                let effective_timeout = effective_http_timeout(
                    self.config.timeout_secs(),
                    self.spawner.max_timeout_secs(),
                );
                let start_mono = self.clock.now();
                let (budget_ms, live_deadline) = if let Some(deadline_epoch) = job.deadline_epoch_ms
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
                    Err(failure) => match failure.confirm_stop() {
                        Err(UnconfirmedExchange { error: err, stop_handle }) => {
                            InFlightHttpJob::UnconfirmedInitStop(
                                UnconfirmedHttpStop::after_failed_exchange(
                                    &err,
                                    stop_handle,
                                    live_deadline,
                                    job.deadline_epoch_ms,
                                    &self.clock,
                                ),
                            )
                        }
                        Ok((err, _)) => {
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

    fn send_cancel_impl(&mut self, job: JobId, signal: CancelSignal)
    where
        P: NativeProviderConfig,
    {
        let Some(in_flight_job) = self.in_flight.get_mut(&job) else {
            return;
        };
        let InFlightHttpJob::Exchange(live) = in_flight_job else {
            return;
        };
        let (effective_signal, response) = match live.state {
            LiveExchangeState::Stopping {
                reason: HttpStopReason::PollFailure(_) | HttpStopReason::TimedOut,
                ..
            }
            | LiveExchangeState::UnconfirmedStop { .. } => return,
            LiveExchangeState::Stopping {
                reason: HttpStopReason::Cancelled(ref mut held),
                ref mut attempts_remaining,
            } => {
                *held = merge_cancel_signal(Some(*held), signal);
                let merged = *held;
                let Ok(response) = LiveExchange::cancel_and_take_response(&mut live.handle) else {
                    if let Some(next) = attempts_remaining.decrement() {
                        *attempts_remaining = next;
                    } else {
                        live.state = LiveExchangeState::UnconfirmedStop {
                            reason: HttpStopReason::Cancelled(merged),
                        };
                    }
                    return;
                };
                (merged, response)
            }
            LiveExchangeState::Running => {
                let Ok(response) = LiveExchange::cancel_and_take_response(&mut live.handle) else {
                    live.state = LiveExchangeState::Stopping {
                        reason: HttpStopReason::Cancelled(signal),
                        attempts_remaining: StoppingCancelAttempts::MAX,
                    };
                    return;
                };
                (signal, response)
            }
        };
        let done = LiveExchange::<S::Handle>::complete_after_confirmed_stop(
            job,
            HttpStopReason::Cancelled(effective_signal),
            response.as_ref(),
            &self.clock,
            &self.config,
            live.deadline,
            live.deadline_epoch_ms,
        );
        drop(self.in_flight.remove(&job));
        self.usage.record_optional(done.accounting.as_ref());
        self.reports.push_back(done.report);
        if let Some(follow_up) = done.follow_up {
            self.reports.push_back(follow_up);
        }
    }

    fn poll_next_report_raw(&mut self) -> Option<WorkerReport<String>>
    where
        P: NativeProviderConfig,
    {
        if let Some(report) = self.reports.pop_front() {
            return Some(report);
        }

        let mut completed: Option<(JobId, CompletedHttpJob)> = None;
        for (&job_id, in_flight_job) in &mut self.in_flight {
            let maybe_done = match in_flight_job {
                InFlightHttpJob::Exchange(live) => {
                    live.poll_step(job_id, &self.clock, &self.config)
                }
                InFlightHttpJob::UnconfirmedInitStop(stop) => stop
                    .poll_confirmed(job_id)
                    .map(|report| CompletedHttpJob { report, follow_up: None, accounting: None }),
            };
            if let Some(done) = maybe_done {
                completed = Some((job_id, done));
                break;
            }
        }

        let (job_id, done) = completed?;
        drop(self.in_flight.remove(&job_id));

        self.usage.record_optional(done.accounting.as_ref());
        if let Some(next_report) = done.follow_up {
            self.reports.push_back(next_report);
        }
        Some(done.report)
    }

    fn poll_report_impl(&mut self) -> Option<WorkerReport<String>>
    where
        P: NativeProviderConfig,
    {
        if let Some(report) = self.report_latch.take_unacked() {
            return Some(report);
        }
        let report = self.poll_next_report_raw()?;
        Some(self.report_latch.consume_next(report))
    }

    fn poll_durable_report_impl(&mut self) -> Option<WorkerReport<String>>
    where
        P: NativeProviderConfig,
    {
        if let Some(report) = self.report_latch.peek_unacked() {
            return Some(report);
        }
        let next = self.poll_next_report_raw()?;
        Some(self.report_latch.latch_next(next))
    }

    fn poll_sequenced_report_impl(&mut self) -> Option<SequencedWorkerReport<String>>
    where
        P: NativeProviderConfig,
    {
        drop(self.poll_durable_report_impl());
        self.report_latch.peek_unacked_sequenced()
    }

    fn acknowledge_report_impl(&mut self, job: JobId) {
        self.report_latch.acknowledge(job);
    }

    fn unacknowledged_report_impl(&self) -> Option<WorkerReport<String>> {
        self.report_latch.peek_unacked()
    }

    fn unacknowledged_report_seq_impl(&self) -> Option<JobReportSeq> {
        self.report_latch.peek_unacked_seq()
    }

    fn restore_job_report_cursor_impl(&mut self, job: JobId, cursor: JobReportCursor) {
        self.report_latch.restore_cursor(job, cursor);
    }

    fn job_ownership_impl(&self, job: JobId) -> WorkerJobOwnership {
        if self.report_latch.owns_job(job)
            || self.reports.iter().any(|report| report.job_id() == job)
            || self.in_flight.contains_key(&job)
        {
            WorkerJobOwnership::Owned
        } else {
            WorkerJobOwnership::Unknown
        }
    }

    fn retention_state_impl(&self) -> WorkerRetentionState {
        if self.report_latch.is_unacked() || !self.reports.is_empty() || !self.in_flight.is_empty()
        {
            WorkerRetentionState::RetainingWork
        } else {
            WorkerRetentionState::Clean
        }
    }

    fn verify_session_binding_impl(
        &self,
        expected: SessionBinding,
    ) -> Result<(), WorkerSessionError> {
        verify_worker_session_binding(self.session.binding(), self.retention_state_impl(), expected)
    }

    fn bind_session_impl(&mut self, binding: SessionBinding) -> Result<(), WorkerSessionError> {
        let retention = self.retention_state_impl();
        self.session.bind_or_verify_binding_with_state(binding, retention)
    }

    fn verify_session_binding_with_context_impl(
        &self,
        expected: SessionBinding,
        initial_context: &Context<String>,
    ) -> Result<(), WorkerSessionError> {
        self.session.verify_with_state(expected, initial_context, self.retention_state_impl())
    }

    fn bind_session_with_context_impl(
        &mut self,
        binding: SessionBinding,
        initial_context: &Context<String>,
    ) -> Result<(), WorkerSessionError> {
        let retention = self.retention_state_impl();
        self.session.bind_or_verify_with_state(binding, initial_context, retention)
    }

    fn next_job_deadline_impl(&self) -> EpochMillis
    where
        P: NativeProviderConfig,
    {
        let effective =
            effective_http_timeout(self.config.timeout_secs(), self.spawner.max_timeout_secs());
        self.clock.now_epoch_millis().saturating_add_millis(http_timeout_ms(effective))
    }
}

impl<S: HttpTransportSpawner, C: ClockPort> WorkerPort<String>
    for ConcurrentOpenResponsesWorkerPort<S, C, OpenResponsesConfig>
{
    fn dispatch(&mut self, job: DispatchedJob<String>) -> Result<(), WorkerError> {
        self.dispatch_impl(&job)
    }

    fn send_cancel(&mut self, job: JobId, signal: CancelSignal) {
        self.send_cancel_impl(job, signal);
    }

    fn poll_report(&mut self) -> Option<WorkerReport<String>> {
        self.poll_report_impl()
    }

    fn poll_durable_report(&mut self) -> Option<WorkerReport<String>> {
        self.poll_durable_report_impl()
    }

    fn poll_sequenced_report(&mut self) -> Option<SequencedWorkerReport<String>> {
        self.poll_sequenced_report_impl()
    }

    fn acknowledge_report(&mut self, job: JobId) {
        self.acknowledge_report_impl(job);
    }

    fn unacknowledged_report(&self) -> Option<WorkerReport<String>> {
        self.unacknowledged_report_impl()
    }

    fn unacknowledged_report_seq(&self) -> Option<JobReportSeq> {
        self.unacknowledged_report_seq_impl()
    }

    fn job_ownership(&self, job: JobId) -> WorkerJobOwnership {
        self.job_ownership_impl(job)
    }

    fn session_binding(&self) -> Option<SessionBinding> {
        self.session.binding()
    }

    fn retention_state(&self) -> WorkerRetentionState {
        self.retention_state_impl()
    }

    fn verify_session_binding(&self, expected: SessionBinding) -> Result<(), WorkerSessionError> {
        self.verify_session_binding_impl(expected)
    }

    fn bind_session(&mut self, binding: SessionBinding) -> Result<(), WorkerSessionError> {
        self.bind_session_impl(binding)
    }

    fn session_initial_context(&self) -> Option<&Context<String>> {
        self.session.initial_context()
    }

    fn verify_session_binding_with_context(
        &self,
        expected: SessionBinding,
        initial_context: &Context<String>,
    ) -> Result<(), WorkerSessionError> {
        self.verify_session_binding_with_context_impl(expected, initial_context)
    }

    fn bind_session_with_context(
        &mut self,
        binding: SessionBinding,
        initial_context: &Context<String>,
    ) -> Result<(), WorkerSessionError> {
        self.bind_session_with_context_impl(binding, initial_context)
    }

    fn next_job_deadline(&self, _target: JobDeadlineTarget) -> Option<EpochMillis> {
        Some(self.next_job_deadline_impl())
    }

    fn producer_provenance(&self, job: &DispatchedJob<String>) -> ProducerProvenance {
        self.config.render_job(&self.catalog_ids, job).provenance()
    }

    fn current_epoch_millis(&self) -> Option<EpochMillis> {
        Some(self.clock.now_epoch_millis())
    }

    fn restore_job_report_cursor(&mut self, job: JobId, cursor: JobReportCursor) {
        self.restore_job_report_cursor_impl(job, cursor);
    }

    fn deliver_steering_guidance(&mut self, _job: JobId, _guidance: &[SteeringGuidance]) {}
}

impl<S: HttpTransportSpawner, C: ClockPort> WorkerPort<String>
    for ConcurrentOpenResponsesWorkerPort<S, C, GeminiConfig>
{
    fn dispatch(&mut self, job: DispatchedJob<String>) -> Result<(), WorkerError> {
        self.dispatch_impl(&job)
    }

    fn send_cancel(&mut self, job: JobId, signal: CancelSignal) {
        self.send_cancel_impl(job, signal);
    }

    fn poll_report(&mut self) -> Option<WorkerReport<String>> {
        self.poll_report_impl()
    }

    fn poll_durable_report(&mut self) -> Option<WorkerReport<String>> {
        self.poll_durable_report_impl()
    }

    fn poll_sequenced_report(&mut self) -> Option<SequencedWorkerReport<String>> {
        self.poll_sequenced_report_impl()
    }

    fn acknowledge_report(&mut self, job: JobId) {
        self.acknowledge_report_impl(job);
    }

    fn unacknowledged_report(&self) -> Option<WorkerReport<String>> {
        self.unacknowledged_report_impl()
    }

    fn unacknowledged_report_seq(&self) -> Option<JobReportSeq> {
        self.unacknowledged_report_seq_impl()
    }

    fn job_ownership(&self, job: JobId) -> WorkerJobOwnership {
        self.job_ownership_impl(job)
    }

    fn session_binding(&self) -> Option<SessionBinding> {
        self.session.binding()
    }

    fn retention_state(&self) -> WorkerRetentionState {
        self.retention_state_impl()
    }

    fn verify_session_binding(&self, expected: SessionBinding) -> Result<(), WorkerSessionError> {
        self.verify_session_binding_impl(expected)
    }

    fn bind_session(&mut self, binding: SessionBinding) -> Result<(), WorkerSessionError> {
        self.bind_session_impl(binding)
    }

    fn session_initial_context(&self) -> Option<&Context<String>> {
        self.session.initial_context()
    }

    fn verify_session_binding_with_context(
        &self,
        expected: SessionBinding,
        initial_context: &Context<String>,
    ) -> Result<(), WorkerSessionError> {
        self.verify_session_binding_with_context_impl(expected, initial_context)
    }

    fn bind_session_with_context(
        &mut self,
        binding: SessionBinding,
        initial_context: &Context<String>,
    ) -> Result<(), WorkerSessionError> {
        self.bind_session_with_context_impl(binding, initial_context)
    }

    fn next_job_deadline(&self, _target: JobDeadlineTarget) -> Option<EpochMillis> {
        Some(self.next_job_deadline_impl())
    }

    fn producer_provenance(&self, job: &DispatchedJob<String>) -> ProducerProvenance {
        self.config.render_job(&self.catalog_ids, job).provenance()
    }

    fn current_epoch_millis(&self) -> Option<EpochMillis> {
        Some(self.clock.now_epoch_millis())
    }

    fn restore_job_report_cursor(&mut self, job: JobId, cursor: JobReportCursor) {
        self.restore_job_report_cursor_impl(job, cursor);
    }

    fn deliver_steering_guidance(&mut self, _job: JobId, _guidance: &[SteeringGuidance]) {}
}

#[cfg(test)]
#[path = "../tests/unit/worker.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/worker.rs"]
mod proptests;
