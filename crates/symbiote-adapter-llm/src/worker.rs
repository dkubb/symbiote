//! Anti-Corruption Layer and `WorkerPort` implementations for native
//! `OpenResponses` `/responses` and Gemini `generateContent` /
//! `streamGenerateContent` HTTP providers.

use core::num::NonZeroU8;
use std::collections::{BTreeMap, VecDeque};

use symbiote_atlas::PatternId;
use symbiote_kernel::{FailureKind, JobId};
use symbiote_provider_contract::{
    PromptText, ResponseSchemaProfile, parse_provider_response, render_job_prompt_for_profile,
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
    TransportError, TransportFailure,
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

fn build_gemini_http_request(
    config: &GeminiConfig,
    catalog_ids: &[PatternId],
    job: &DispatchedJob<String>,
) -> Result<HttpRequest, FailureKind> {
    let Ok(prompt) = PromptText::try_new(render_job_prompt_for_profile(
        job,
        catalog_ids,
        ResponseSchemaProfile::Standard,
    )) else {
        return Err(FailureKind::ValidationRejected);
    };
    let Ok(url) = config.validate_endpoint() else {
        return Err(FailureKind::CapabilityError);
    };
    let request_dto = build_gemini_request(config, &prompt);
    let headers = HttpHeaders::for_gemini_json_request(config.api_key().cloned());
    assemble_http_request(
        url,
        headers,
        request_dto.to_json_value().to_string(),
        config.timeout_secs,
    )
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

fn build_gemini_producer_provenance(
    config: &GeminiConfig,
    catalog_ids: &[PatternId],
    job: &DispatchedJob<String>,
) -> ProducerProvenance {
    ProviderName::try_new("gemini".to_owned()).map_or(ProducerProvenance::Synthetic, |provider| {
        let user_prompt =
            render_job_prompt_for_profile(job, catalog_ids, ResponseSchemaProfile::Standard);
        let standing_instructions =
            config.instructions.as_ref().map(|text| text.as_str().as_bytes().to_vec());
        let outbound_prompt = serde_json::json!({
            "systemInstruction": config.instructions.as_ref().map(SystemInstructions::as_str),
            "cachedContent": config.cached_content.as_ref().map(GeminiCachedContentName::as_str),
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
    fn timeout_secs(&self) -> TimeoutSecs;
    fn build_http_request(
        &self,
        catalog_ids: &[PatternId],
        job: &DispatchedJob<String>,
    ) -> Result<HttpRequest, FailureKind>;
    fn build_producer_provenance(
        &self,
        catalog_ids: &[PatternId],
        job: &DispatchedJob<String>,
    ) -> ProducerProvenance;
    fn translate_http_response(
        &self,
        job_id: JobId,
        response: &HttpResponse,
    ) -> TranslatedHttpResponse;
}

impl NativeProviderConfig for OpenResponsesConfig {
    fn timeout_secs(&self) -> TimeoutSecs {
        self.timeout_secs
    }

    fn build_http_request(
        &self,
        catalog_ids: &[PatternId],
        job: &DispatchedJob<String>,
    ) -> Result<HttpRequest, FailureKind> {
        build_open_responses_http_request(self, catalog_ids, job)
    }

    fn build_producer_provenance(
        &self,
        catalog_ids: &[PatternId],
        job: &DispatchedJob<String>,
    ) -> ProducerProvenance {
        build_open_responses_producer_provenance(self, catalog_ids, job)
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
    fn timeout_secs(&self) -> TimeoutSecs {
        self.timeout_secs
    }

    fn build_http_request(
        &self,
        catalog_ids: &[PatternId],
        job: &DispatchedJob<String>,
    ) -> Result<HttpRequest, FailureKind> {
        build_gemini_http_request(self, catalog_ids, job)
    }

    fn build_producer_provenance(
        &self,
        catalog_ids: &[PatternId],
        job: &DispatchedJob<String>,
    ) -> ProducerProvenance {
        build_gemini_producer_provenance(self, catalog_ids, job)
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
    job: DispatchedJob<String>,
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
    fn execute_job(&mut self, job: &DispatchedJob<String>) -> Option<WorkerReport<String>>
    where
        P: NativeProviderConfig,
    {
        let mut request = match self.config.build_http_request(&self.catalog_ids, job) {
            Ok(req) => req,
            Err(reason) => return Some(WorkerReport::Failed { job: job.job_id, reason }),
        };

        let effective_timeout =
            effective_http_timeout(self.config.timeout_secs(), self.transport.max_timeout_secs());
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

        let translated = self.config.translate_http_response(job.job_id, &response);
        self.usage.record_optional(translated.accounting.as_ref());
        Some(translated.report)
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

    fn dispatch_impl(&mut self, job: DispatchedJob<String>) {
        self.report_latch.register_job(job.job_id);
        self.reports.push_back(WorkerReport::Started { job: job.job_id });
        self.pending.push_back(PendingHttpJob { job, cancel_state: PendingCancelState::Active });
    }

    fn send_cancel_impl(&mut self, job: JobId, signal: CancelSignal) {
        for entry in &mut self.pending {
            if entry.job.job_id == job {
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
                        job: entry.job.job_id,
                        reason: FailureKind::Cancelled,
                    });
                    Some(WorkerReport::CancelAcknowledged { job: entry.job.job_id, cancel_event })
                }
                CancelSignal::FenceRetired => Some(WorkerReport::Failed {
                    job: entry.job.job_id,
                    reason: FailureKind::Cancelled,
                }),
            };
        }

        self.execute_job(&entry.job)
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
            || self.pending.iter().any(|entry| entry.job.job_id == job)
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
        self.dispatch_impl(job);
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
        self.config.build_producer_provenance(&self.catalog_ids, job)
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
        self.dispatch_impl(job);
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
        self.config.build_producer_provenance(&self.catalog_ids, job)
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
    fn is_expired<C: ClockPort>(
        deadline: MonotonicInstant,
        deadline_epoch_ms: Option<EpochMillis>,
        clock: &C,
    ) -> bool {
        clock.now().has_reached(deadline)
            || deadline_epoch_ms
                .is_some_and(|epoch_deadline| clock.now_epoch_millis().has_reached(epoch_deadline))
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
                let translated = config.translate_http_response(job_id, &response);
                Some(CompletedHttpJob {
                    report: translated.report,
                    follow_up: None,
                    accounting: translated.accounting,
                })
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
                    config,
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

    fn poll_unconfirmed_stop<C: ClockPort, P: NativeProviderConfig>(
        &mut self,
        job_id: JobId,
        reason: HttpStopReason,
        clock: &C,
        config: &P,
    ) -> Option<CompletedHttpJob> {
        match self.handle.poll_stop_status_after_cancel_exhaustion() {
            HttpStopStatus::ConfirmedWithResponse(response) => {
                Some(Self::complete_after_confirmed_exit(
                    job_id,
                    reason,
                    &response,
                    clock,
                    config,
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
            HttpStopReason::Cancelled(signal) => {
                if Self::is_expired(deadline, deadline_epoch_ms, clock) {
                    HttpStopReason::TimedOut.into_confirmed_completion(job_id)
                } else {
                    HttpStopReason::Cancelled(signal).into_confirmed_completion(job_id)
                }
            }
            HttpStopReason::TimedOut | HttpStopReason::PollFailure(_) => {
                reason.into_confirmed_completion(job_id)
            }
        }
    }

    fn complete_after_confirmed_exit<C: ClockPort, P: NativeProviderConfig>(
        job_id: JobId,
        reason: HttpStopReason,
        response: &HttpResponse,
        clock: &C,
        config: &P,
        deadline: MonotonicInstant,
        deadline_epoch_ms: Option<EpochMillis>,
    ) -> CompletedHttpJob {
        match reason {
            HttpStopReason::Cancelled(_) => {
                if Self::is_expired(deadline, deadline_epoch_ms, clock) {
                    HttpStopReason::TimedOut.into_confirmed_completion(job_id)
                } else {
                    let translated = config.translate_http_response(job_id, response);
                    CompletedHttpJob {
                        report: translated.report,
                        follow_up: None,
                        accounting: translated.accounting,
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
        let exchange = match self.config.build_http_request(&self.catalog_ids, job) {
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

    fn send_cancel_impl(&mut self, job: JobId, signal: CancelSignal) {
        let Some(in_flight_job) = self.in_flight.get_mut(&job) else {
            return;
        };
        let InFlightHttpJob::Exchange(live) = in_flight_job else {
            return;
        };
        let effective_signal = match live.state {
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
                if live.handle.cancel().is_err() {
                    if let Some(next) = attempts_remaining.decrement() {
                        *attempts_remaining = next;
                    } else {
                        live.state = LiveExchangeState::UnconfirmedStop {
                            reason: HttpStopReason::Cancelled(merged),
                        };
                    }
                    return;
                }
                merged
            }
            LiveExchangeState::Running => {
                if live.handle.cancel().is_err() {
                    live.state = LiveExchangeState::Stopping {
                        reason: HttpStopReason::Cancelled(signal),
                        attempts_remaining: StoppingCancelAttempts::MAX,
                    };
                    return;
                }
                signal
            }
        };
        let done = LiveExchange::<S::Handle>::complete_after_confirmed_stop(
            job,
            HttpStopReason::Cancelled(effective_signal),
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
        self.config.build_producer_provenance(&self.catalog_ids, job)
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
        self.config.build_producer_provenance(&self.catalog_ids, job)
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
