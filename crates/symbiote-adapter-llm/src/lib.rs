//! `OpenResponses` HTTP provider adapter for Symbiote.
//!
//! This Tier 3 crate implements an `OpenResponses` `/responses` `WorkerPort`
//! using validated `verin` configuration, 1:1 Gateway DTOs, an injectable
//! `HttpTransport` seam, and fail-closed Anti-Corruption Layer validation.

#![forbid(unsafe_code)]

mod config;
mod gateway;
mod transport;
mod worker;

pub use crate::config::{
    BearerToken, BearerTokenError, DEFAULT_TIMEOUT_SECS, EndpointUrl, EndpointUrlError, HttpScheme,
    HttpSchemeError, ModelName, OpenResponsesConfig, OpenResponsesConfigError, SystemInstructions,
    TimeoutSecs,
};
pub use crate::gateway::{
    ApiErrorDto, ContentPartDto, GatewayError, OutputItemDto, PROVIDER_RESPONSE_SCHEMA_NAME,
    ResponsesRequestDto, ResponsesResponseDto, TextConfigDto, TextFormatDto,
    build_responses_request, extract_output_text,
};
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
