//! `OpenResponses` HTTP provider adapter for Symbiote.
//!
//! This Tier 3 crate implements an `OpenResponses` `/responses` `WorkerPort`
//! using validated `verin` configuration, 1:1 Gateway DTOs, an injectable
//! `HttpTransport` seam, and fail-closed Anti-Corruption Layer validation.

#![forbid(unsafe_code)]

mod accounting;
mod config;
mod gateway;
mod sse;
mod transport;
mod worker;

pub use crate::accounting::{
    CostMicros, MAX_COST_MICROS, MAX_MICROS_PER_MILLION_TOKENS, MAX_TOKEN_COUNT,
    MAX_TOOL_DEFINITIONS, MicrosPerMillionTokens, TokenCount, TokenPricing, TokenUsage,
    TokenUsageError, ToolCall, ToolCallDto, ToolCallError, ToolCallId, ToolDefinition,
    ToolDefinitions, ToolDefinitionsError, ToolDescription, ToolName, parse_tool_call_dto,
};
pub use crate::config::{
    BearerToken, BearerTokenError, DEFAULT_TIMEOUT_SECS, EndpointUrl, EndpointUrlError, HttpScheme,
    HttpSchemeError, ModelName, OpenResponsesConfig, OpenResponsesConfigError, PromptCacheKey,
    SystemInstructions, TimeoutSecs,
};
pub use crate::gateway::{
    ApiErrorDto, ContentPartDto, GatewayError, InputTokensDetailsDto, OpenResponsesOutput,
    OpenResponsesStreamEvent, OpenResponsesToolDto, OutputItemDto, OutputTokensDetailsDto,
    PROVIDER_RESPONSE_SCHEMA_NAME, ResponsesRequestDto, ResponsesResponseDto, ResponsesUsageDto,
    TextConfigDto, TextFormatDto, build_responses_request, decode_open_responses_sse,
    extract_open_responses_output, extract_output_text, extract_token_usage, extract_tool_calls,
    parse_open_responses_stream_event,
};
pub use crate::sse::{MAX_SSE_EVENTS, SseEvent, SseParseError, parse_sse_events};
pub use crate::transport::{
    BoxedSpawnedHttpRequest, CurlHttpTransport, CurlSpawnedRequest, FakeHttpTransport, HttpBody,
    HttpHeader, HttpHeaderName, HttpHeaderNameError, HttpHeaderPlainValue, HttpHeaderValue,
    HttpHeaderValueError, HttpHeaders, HttpHeadersError, HttpRequest, HttpResponse,
    HttpResponseBody, HttpResponseBodyError, HttpStatusCode, HttpStopStatus, HttpTransport,
    HttpTransportSpawner, MAX_HTTP_HEADERS, MAX_HTTP_RESPONSE_BODY_BYTES, SharedHttpTransport,
    SpawnedHttpRequest, ThreadedHttpHandle, ThreadedHttpTransportSpawner, TransportError,
    TransportFailure,
};
pub use crate::worker::{ConcurrentOpenResponsesWorkerPort, OpenResponsesWorkerPort};
