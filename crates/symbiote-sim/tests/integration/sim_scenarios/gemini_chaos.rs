//! Seeded Gemini wire, SSE, and synchronous worker contract checks (ALLM-15 through ALLM-17).

use core::fmt::Write as _;

use serde_json::{Value, json};
use symbiote_adapter_cli::{PromptText, provider_response_json_schema};
use symbiote_adapter_llm::{
    FakeHttpTransport, GeminiApiKey, GeminiCachedContentName, GeminiConfig, GeminiConfigError,
    GeminiGateway as Gateway, GeminiGatewayError as Error,
    GeminiGenerateContentResponseDto as Response, GeminiOutput, GeminiWorkerPort, HttpHeaderValue,
    HttpResponse, HttpResponseBody, HttpStatusCode, MAX_HTTP_RESPONSE_BODY_BYTES, MAX_SSE_EVENTS,
    MAX_TOKEN_COUNT, TokenCount, TokenUsage, ToolCall, ToolDefinition, ToolDefinitions,
    TransportError, build_gemini_request, decode_gemini_sse, extract_gemini_output,
    extract_gemini_output_text, extract_gemini_token_usage, extract_gemini_tool_calls,
};
use symbiote_context::{Context, EffectiveInput};
use symbiote_kernel::{CapabilityId, FailureKind, JobId, ROOT_SCOPE_ID};
use symbiote_petri::{GuardTag, TransitionId};
use symbiote_runtime::{DispatchedJob, ManualClock, WorkerPort, WorkerReport};
use symbiote_sim::{OracleError, SimError, SimRng};

const KEY: &str = "dst-gemini-secret-sentinel";
const JOB: JobId = JobId::const_new::<1>();

fn mismatch(field: &'static str) -> SimError {
    SimError::Oracle(OracleError::StateMismatch { field })
}

fn check(ok: bool, field: &'static str) -> Result<(), SimError> {
    if ok { Ok(()) } else { Err(mismatch(field)) }
}

fn fixture<E>(_: E) -> SimError {
    mismatch("gemini_fixture")
}

fn config(seed: u64) -> Result<GeminiConfig, SimError> {
    let model: symbiote_adapter_llm::ModelName = "gemini-test".parse().map_err(fixture)?;
    let key = GeminiApiKey::try_new(KEY).map_err(fixture)?;
    let remote = GeminiConfig::new("http://example.org".parse().map_err(fixture)?, model.clone());
    let Err(GeminiConfigError::InsecureApiKeyEndpoint) = remote.with_api_key(key.clone()) else {
        return Err(mismatch("gemini_plaintext"));
    };
    let base = GeminiConfig::new("https://example.org/v1".parse().map_err(fixture)?, model)
        .with_api_key(key)
        .map_err(fixture)?;
    let input: PromptText = format!("read {seed} 🌐").parse().map_err(fixture)?;
    let mut expected = json!({
        "contents":[{"role":"user","parts":[{"text":input.as_str()}]}],
        "generationConfig":{"responseMimeType":"application/json","responseSchema":provider_response_json_schema()}
    });
    check(build_gemini_request(&base, &input).to_json_value() == expected, "gemini_bare_request")?;
    let cache = format!("cachedContents/test-{seed}");
    let tools = ToolDefinitions::try_new(vec![ToolDefinition::new(
        "lookup".parse().map_err(fixture)?,
        "Lookup".parse().map_err(fixture)?,
        json!({"type":"object"}),
        true,
    )])
    .map_err(fixture)?;
    let cfg = base
        .with_cached_content(GeminiCachedContentName::try_new(cache.clone()).map_err(fixture)?)
        .with_instructions("Respond".parse().map_err(fixture)?)
        .with_tools(tools);
    expected["systemInstruction"] = json!({"parts":[{"text":"Respond"}]});
    expected["cachedContent"] = json!(cache);
    expected["tools"] = json!([{"functionDeclarations":[{"name":"lookup","description":"Lookup","parameters":{"type":"object"}}]}]);
    let request = Gateway::build_request(&cfg, &input);
    let debug = format!("{cfg:?}");
    check(
        debug.contains("<redacted>")
            && !debug.contains(KEY)
            && !serde_json::to_string(&cfg).map_err(fixture)?.contains(KEY)
            && request.to_json_value() == expected
            && serde_json::to_value(&request).map_err(fixture)? == expected
            && serde_json::from_value(expected).ok().as_ref() == Some(&request),
        "gemini_config",
    )?;
    Ok(cfg)
}

struct Model {
    delta: String,
    output: GeminiOutput,
    body: String,
    stream: String,
    merged: Value,
    before_stop: usize,
}

fn generate(rng: &mut SimRng) -> Result<Model, SimError> {
    let delta = format!("🦀\n\"\\{}", rng.next_u64());
    let text = json!({"outcome":1,"context_delta":[delta]}).to_string();
    let input = rng.next_u64() % 1000 + 1;
    let cached = rng.next_u64() % (input + 1);
    let candidates = rng.next_u64() % 1000 + 1;
    let thoughts = rng.next_u64() % 1000;
    let usage = json!({"promptTokenCount":input,"cachedContentTokenCount":cached,
        "candidatesTokenCount":candidates,"thoughtsTokenCount":thoughts,"totalTokenCount":input+candidates+thoughts});
    let count = |n| TokenCount::try_from_u64(n).ok_or_else(|| mismatch("gemini_count"));
    let expected = TokenUsage::try_new(
        count(input)?,
        count(cached)?,
        count(candidates + thoughts)?,
        count(thoughts)?,
    )
    .map_err(fixture)?;
    let mut calls = Vec::new();
    let mut parts = Vec::new();
    let mut choices = Vec::new();
    let mut stream = String::from(": comment\r\n\r\nid: 1\r\n\r\n");
    let mut remaining = text.as_str();
    let mut before_stop = 0;
    let turns = 2 + rng.next_usize_below(3);
    for i in 0..turns {
        let last = i + 1 == turns;
        let split = if last {
            remaining.len()
        } else {
            remaining.floor_char_boundary(rng.next_usize_below(remaining.len()))
        };
        let (part, rest) = remaining.split_at(split);
        remaining = rest;
        let id = format!("call_{i}");
        let args = json!({"index":i,"value":rng.next_u64().to_string()});
        calls.push(ToolCall {
            call_id: id.parse().map_err(fixture)?,
            name: "lookup".parse().map_err(fixture)?,
            arguments: args.clone(),
        });
        let pair =
            [json!({"text":part}), json!({"functionCall":{"name":"lookup","args":args,"id":id}})];
        let content = json!({"role":"model","parts":pair});
        parts.extend(pair);
        let mut candidate = json!({"content":content});
        if last {
            before_stop = stream.len();
            candidate["finishReason"] = json!("STOP");
        }
        let cumulative = if last { usage.clone() } else { json!({"promptTokenCount":input}) };
        let event = json!({"candidates":[candidate],"usageMetadata":cumulative});
        if rng.chance_percent(50) {
            for line in serde_json::to_string_pretty(&event).map_err(fixture)?.lines() {
                writeln!(stream, "data: {line}").map_err(fixture)?;
            }
            stream.push('\n');
        } else {
            write!(stream, "data: {event}\r\n\r\n").map_err(fixture)?;
        }
        candidate["finishReason"] = json!("STOP");
        choices.push(candidate);
    }
    stream.push_str("data: [DONE]\n\n");
    let body = json!({"candidates":choices,"usageMetadata":usage,"promptFeedback":{}}).to_string();
    Ok(Model {
        delta,
        output: GeminiOutput { output_text: Some(text), tool_calls: calls, usage: Some(expected) },
        body,
        stream,
        before_stop,
        merged: json!({"candidates":[{"content":{"role":"model","parts":parts},"finishReason":"STOP"}],"usageMetadata":usage}),
    })
}

fn verify(dto: &Response, expected: &GeminiOutput) -> Result<(), SimError> {
    check(
        extract_gemini_output(dto).as_ref() == Ok(expected)
            && Gateway::extract_output(dto).as_ref() == Ok(expected)
            && extract_gemini_output_text(dto).ok() == expected.output_text
            && Gateway::extract_output_text(dto).ok() == expected.output_text
            && extract_gemini_tool_calls(dto).as_ref() == Ok(&expected.tool_calls)
            && Gateway::extract_tool_calls(dto).as_ref() == Ok(&expected.tool_calls)
            && extract_gemini_token_usage(dto) == Ok(expected.usage)
            && Gateway::extract_usage(dto) == Ok(expected.usage),
        "gemini_output",
    )
}

fn reject<T>(
    result: Result<T, Error>,
    matches: impl FnOnce(&Error) -> bool,
    field: &'static str,
) -> Result<(), SimError> {
    let Err(err) = result else { return Err(mismatch(field)) };
    check(matches(&err), field)
}

fn malformed(error: &Error) -> bool {
    matches!(error, Error::MalformedStreamEvent(_))
}

fn reject_envelope(body: &Value, expected: &Error) -> Result<(), SimError> {
    let dto = Gateway::decode_response(&body.to_string()).map_err(fixture)?;
    reject(extract_gemini_output(&dto), |e| e == expected, "gemini_envelope")?;
    reject(extract_gemini_output_text(&dto), |e| e == expected, "gemini_text")?;
    reject(extract_gemini_tool_calls(&dto), |e| e == expected, "gemini_calls")?;
    reject(
        decode_gemini_sse(&format!("data: {body}\n\n")),
        |e| e == expected,
        "gemini_stream_envelope",
    )
}

fn tool_only(model: &Model) -> Result<(), SimError> {
    let mut body: Value = serde_json::from_str(&model.body).map_err(fixture)?;
    body["usageMetadata"] = Value::Null;
    for candidate in body["candidates"].as_array_mut().ok_or_else(|| mismatch("gemini_choices"))? {
        candidate["content"]["parts"][0] = json!({"thoughtSignature":"metadata"});
    }
    let dto = Gateway::decode_response(&body.to_string()).map_err(fixture)?;
    check(extract_gemini_output_text(&dto).is_err(), "gemini_no_text")?;
    let expected = GeminiOutput {
        output_text: None,
        tool_calls: model.output.tool_calls.clone(),
        usage: None,
    };
    check(extract_gemini_output(&dto) == Ok(expected), "gemini_tool_only")
}

/// Chunks after the terminal `STOP` may carry usage metadata but never model output.
fn after_stop(rng: &mut SimRng, model: &Model) -> Result<(), SimError> {
    let stopped = model.stream.trim_end_matches("data: [DONE]\n\n");
    let late = json!({"candidates":[{"content":{"parts":[{"text":rng.next_u64().to_string()}]}}]});
    let late_output = format!("{stopped}data: {late}\n\n");
    reject(
        decode_gemini_sse(&late_output),
        |e| *e == Error::IncompleteStream,
        "gemini_output_after_stop",
    )?;
    let mut expected = model.merged.clone();
    expected["usageMetadata"]["promptTokenCount"] = json!(MAX_TOKEN_COUNT);
    let usage_only = json!({"usageMetadata":expected["usageMetadata"]});
    let merged = decode_gemini_sse(&format!("{stopped}data: {usage_only}\n\n")).map_err(fixture)?;
    check(serde_json::to_value(&merged).map_err(fixture)? == expected, "gemini_usage_after_stop")
}

fn hostile(rng: &mut SimRng, model: &Model) -> Result<(), SimError> {
    let cut = model.body.floor_char_boundary(rng.next_usize_below(model.body.len()));
    for bad in [
        &model.body[..cut],
        r#"{"candidates":false}"#,
        r#"{"candidates":[],"candidates":[]}"#,
        r#"{"candidates":[{"content":{},"content":{}}]}"#,
        r#"{"candidates":[{"content":{"parts":[],"parts":[]}}]}"#,
        r#"{"candidates":[{"content":{"parts":[{"text":"a","text":"b"}]}}]}"#,
        r#"{"candidates":[{"content":{"parts":[{"functionCall":{"name":"x","args":{"x":1,"x":2}}}]}}]}"#,
        r#"{"candidates":[{"content":{"parts":[{"text":42}]}}]}"#,
        r#"{"candidates":[{"content":{"parts":[{"functionCall":false}]}}]}"#,
        r#"{"candidates":[{"content":{"parts":[{"functionCall":{}}]}}]}"#,
        r#"{"usageMetadata":{}}"#,
        r#"{"usageMetadata":{"promptTokenCount":1,"promptTokenCount":2}}"#,
        r#"{"promptFeedback":{"blockReason":"a","blockReason":"b"}}"#,
        r#"{"error":{"code":400}}"#,
        r#"{"error":{"message":"a","message":"b"}}"#,
        r#"{"extra":{"key":1,"key":2}}"#,
    ] {
        reject(Gateway::decode_response(bad), malformed, "gemini_json_syntax")?;
        reject(decode_gemini_sse(&format!("data: {bad}\n\n")), malformed, "gemini_sse_json")?;
    }
    for raw in ["", ": only comment\n\n", "data: [DONE]\n\n"] {
        reject(decode_gemini_sse(raw), |e| *e == Error::IncompleteStream, "gemini_sse_empty")?;
    }
    for raw in ["bad line", "bogus: x", "data:\n\n"] {
        reject(decode_gemini_sse(raw), malformed, "gemini_sse_framing")?;
    }
    for line in ["bad line", "bogus: x"] {
        let stream = format!("{line}\n{}", model.stream);
        reject(decode_gemini_sse(&stream), malformed, "gemini_sse_prefix")?;
    }
    reject(
        decode_gemini_sse(&model.stream[..model.before_stop]),
        |e| *e == Error::IncompleteStream,
        "gemini_truncated",
    )?;
    after_stop(rng, model)?;
    for raw in ["{}", r#"{"candidates":[]}"#, r#"{"candidates":[{"finishReason":"STOP"}]}"#] {
        let dto = Gateway::decode_response(raw).map_err(fixture)?;
        reject(Gateway::extract_output(&dto), |e| *e == Error::MissingOutput, "gemini_missing")?;
    }
    let mut body: Value = serde_json::from_str(&model.body).map_err(fixture)?;
    body["promptFeedback"] = json!({"blockReason":"SAFETY"});
    reject_envelope(&body, &Error::PromptBlocked("SAFETY".into()))?;
    body["promptFeedback"] = json!({});
    for (code, status) in [(429, "RESOURCE_EXHAUSTED"), (500, "INTERNAL")] {
        let message = format!("failure {}", rng.next_u64());
        body["error"] = json!({"code":code,"status":status,"message":message});
        reject_envelope(
            &body,
            &Error::ApiError { code: Some(code), status: Some(status.into()), message },
        )?;
    }
    body["error"] = Value::Null;
    let index = rng.next_usize_below(model.output.tool_calls.len());
    for reason in ["SAFETY", "PROHIBITED_CONTENT", "MAX_TOKENS"] {
        body["candidates"][index]["finishReason"] = json!(reason);
        let expected = if reason == "MAX_TOKENS" {
            Error::IncompleteFinishReason(reason.into())
        } else {
            Error::Refusal(reason.into())
        };
        reject_envelope(&body, &expected)?;
    }
    body["candidates"][index]["finishReason"] = json!("STOP");
    body["candidates"][index]["content"]["role"] = json!("user");
    reject_envelope(&body, &Error::UnexpectedRole("user".into()))?;
    body["candidates"][index]["content"]["role"] = json!("model");
    for usage in [
        json!({"promptTokenCount":MAX_TOKEN_COUNT+1}),
        json!({"promptTokenCount":1,"cachedContentTokenCount":2}),
        json!({"promptTokenCount":1,"candidatesTokenCount":MAX_TOKEN_COUNT,"thoughtsTokenCount":1}),
        json!({"promptTokenCount":1,"candidatesTokenCount":u64::MAX,"thoughtsTokenCount":1}),
    ] {
        body["usageMetadata"] = usage;
        let dto = Gateway::decode_response(&body.to_string()).map_err(fixture)?;
        reject(
            extract_gemini_output(&dto),
            |e| matches!(e, Error::InvalidUsage(_)),
            "gemini_usage",
        )?;
        reject(
            extract_gemini_token_usage(&dto),
            |e| matches!(e, Error::InvalidUsage(_)),
            "gemini_usage_only",
        )?;
    }
    body["usageMetadata"] = Value::Null;
    body["candidates"][index]["content"]["parts"][1]["functionCall"]["args"] = json!([]);
    let dto = Gateway::decode_response(&body.to_string()).map_err(fixture)?;
    reject(
        extract_gemini_output(&dto),
        |e| matches!(e, Error::InvalidToolCall(_)),
        "gemini_invalid_call",
    )
}

fn response(status_code: HttpStatusCode, raw: &str) -> Result<HttpResponse, SimError> {
    let body = HttpResponseBody::try_new(raw.to_owned()).map_err(fixture)?;
    Ok(HttpResponse { status_code, body })
}

fn dispatch(
    port: &mut GeminiWorkerPort<FakeHttpTransport, ManualClock>,
    job: JobId,
) -> Result<(), SimError> {
    let ctx = Context::try_singleton("read".to_owned()).map_err(fixture)?;
    port.dispatch(DispatchedJob {
        job_id: job,
        scope: ROOT_SCOPE_ID,
        transition: TransitionId::const_new::<1>(),
        input: EffectiveInput::new(CapabilityId::const_new::<1>(), ctx),
        deadline_epoch_ms: None,
    })
    .map_err(fixture)?;
    check(port.poll_report() == Some(WorkerReport::Started { job }), "gemini_started")
}

fn exchange(
    cfg: &GeminiConfig,
    stream: bool,
    reply: Result<HttpResponse, TransportError>,
    expected: Result<&Model, FailureKind>,
) -> Result<(), SimError> {
    let mut transport = FakeHttpTransport::new();
    match reply {
        Ok(resp) => transport.push_response(resp),
        Err(err) => transport.push_error(err),
    }
    let mut port = GeminiWorkerPort::with_clock(
        cfg.clone().with_streaming(stream),
        transport,
        ManualClock::new(),
        vec![],
    );
    dispatch(&mut port, JOB)?;
    let terminal = port.poll_report();
    match expected {
        Ok(model) => {
            check(
                port.last_tool_calls() == model.output.tool_calls
                    && port.last_usage() == model.output.usage
                    && Some(port.total_usage()) == model.output.usage,
                "gemini_accounting",
            )?;
            let report = WorkerReport::Succeeded {
                job: JOB,
                outcome: GuardTag::const_new::<1>(),
                context_delta: vec![model.delta.clone()],
                expansion: None,
            };
            check(terminal == Some(report), "gemini_success")?;
        }
        Err(reason) => {
            check(terminal == Some(WorkerReport::Failed { job: JOB, reason }), "gemini_failed")?;
            check(
                port.last_usage().is_none()
                    && port.last_tool_calls().is_empty()
                    && port.total_usage() == TokenUsage::zero(),
                "gemini_failed_accounting",
            )?;
        }
    }
    check(port.poll_report().is_none(), "gemini_extra_report")?;
    let [request] = port.transport().recorded() else { return Err(mismatch("gemini_post_count")) };
    let suffix = if stream { "streamGenerateContent?alt=sse" } else { "generateContent" };
    let debug = format!("{request:?}");
    let body: Value = serde_json::from_str(request.body.as_str()).map_err(fixture)?;
    check(
        request.url.as_str() == format!("https://example.org/v1/models/gemini-test:{suffix}")
            && debug.contains("<redacted>")
            && !debug.contains(KEY)
            && !request.body.as_str().contains(KEY)
            && request.headers.as_slice().iter().any(|h| {
                h.name.as_str().eq_ignore_ascii_case("x-goog-api-key")
                    && matches!(&h.value, HttpHeaderValue::ApiKey(key) if key.expose_secret() == KEY)
            })
            && body["generationConfig"]["responseSchema"] == provider_response_json_schema()
            && body["generationConfig"]["responseMimeType"] == "application/json"
            && body["tools"][0]["functionDeclarations"][0]["name"] == "lookup"
            && body["cachedContent"]
                == cfg.cached_content.as_ref().map_or("", GeminiCachedContentName::as_str),
        "gemini_http",
    )
}

fn limits(model: &Model) -> Result<(), SimError> {
    for len in [MAX_HTTP_RESPONSE_BODY_BYTES - 1, MAX_HTTP_RESPONSE_BODY_BYTES] {
        let padded = format!("{}{}", model.body, " ".repeat(len - model.body.len()));
        let body = HttpResponseBody::try_new(padded).map_err(fixture)?;
        verify(&Gateway::decode_response(body.as_str()).map_err(fixture)?, &model.output)?;
    }
    let Err(_) = HttpResponseBody::try_new("x".repeat(MAX_HTTP_RESPONSE_BODY_BYTES + 1)) else {
        return Err(mismatch("gemini_oversize"));
    };
    for n in [MAX_SSE_EVENTS - 1, MAX_SSE_EVENTS, MAX_SSE_EVENTS + 1] {
        let stream = format!("{}data: {}\n\n", "data: {}\n\n".repeat(n - 1), model.body);
        let result = decode_gemini_sse(&stream);
        if n > MAX_SSE_EVENTS {
            reject(result, malformed, "gemini_event_limit")?;
        } else {
            verify(&result.map_err(fixture)?, &model.output)?;
        }
    }
    Ok(())
}

fn run_gemini_chaos(seed: u64) -> Result<(), SimError> {
    let mut rng = SimRng::from_u64(seed);
    let cfg = config(seed)?;
    let model = generate(&mut rng)?;
    let dto = Gateway::decode_response(&model.body).map_err(fixture)?;
    check(
        serde_json::to_value(&dto).map_err(fixture)?
            == serde_json::from_str::<Value>(&model.body).map_err(fixture)?,
        "gemini_wire",
    )?;
    verify(&dto, &model.output)?;
    for result in [decode_gemini_sse(&model.stream), Gateway::decode_sse_response(&model.stream)] {
        let merged = result.map_err(fixture)?;
        check(serde_json::to_value(&merged).map_err(fixture)? == model.merged, "gemini_merge")?;
        verify(&merged, &model.output)?;
    }
    tool_only(&model)?;
    hostile(&mut rng, &model)?;
    for (stream, body) in [(false, &model.body), (true, &model.stream)] {
        exchange(&cfg, stream, Ok(response(HttpStatusCode::OK, body)?), Ok(&model))?;
        for (reply, reason) in [
            (Err(TransportError::TimedOut("deadline".into())), FailureKind::TimedOut),
            (
                Err(TransportError::IoFailed("connection refused".into())),
                FailureKind::CapabilityError,
            ),
            (Ok(response(HttpStatusCode::REQUEST_TIMEOUT, body)?), FailureKind::TimedOut),
            (Ok(response(HttpStatusCode::const_new::<429>(), body)?), FailureKind::CapabilityError),
            (Ok(response(HttpStatusCode::const_new::<500>(), body)?), FailureKind::CapabilityError),
            (
                Ok(response(HttpStatusCode::OK, if stream { "data: {" } else { "{" })?),
                FailureKind::ValidationRejected,
            ),
        ] {
            exchange(&cfg, stream, reply, Err(reason))?;
        }
    }
    if seed % 16 == 1 {
        limits(&model)?;
    }
    Ok(())
}

#[test]
fn gemini_model_replays_exact_wire_bytes() -> Result<(), SimError> {
    let first = generate(&mut SimRng::from_u64(1))?;
    let replay = generate(&mut SimRng::from_u64(1))?;
    assert_eq!(first.body, replay.body);
    assert_eq!(first.stream, replay.stream);
    assert_eq!(first.output, replay.output);
    Ok(())
}

#[test]
fn gemini_stop_must_be_terminal() {
    let raw = concat!(
        "data: {\"candidates\":[{\"finishReason\":\"STOP\",\"content\":{\"parts\":[{\"text\":\"done\"}]}}]}\n\n",
        "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"unfinished\"}]}}]}\n\n",
    );
    assert_eq!(decode_gemini_sse(raw), Err(Error::IncompleteStream));
}

#[test]
fn gemini_verify_rejects_each_incorrect_expectation() -> Result<(), SimError> {
    let model = generate(&mut SimRng::from_u64(1))?;
    let dto = Gateway::decode_response(&model.body).map_err(fixture)?;
    verify(&dto, &model.output)?;

    let mut wrong = model.output.clone();
    wrong.tool_calls[0].arguments["value"] = json!("changed");
    assert!(verify(&dto, &wrong).is_err());

    let mut wrong = model.output.clone();
    wrong.output_text.as_mut().ok_or_else(|| mismatch("missing_text"))?.push('!');
    assert!(verify(&dto, &wrong).is_err());

    let mut wrong = model.output;
    let usage = wrong.usage.ok_or_else(|| mismatch("missing_usage"))?;
    wrong.usage = Some(
        TokenUsage::try_new(
            TokenCount::const_new::<1001>(),
            usage.cached_input_tokens(),
            usage.output_tokens(),
            usage.reasoning_tokens(),
        )
        .map_err(fixture)?,
    );
    assert!(verify(&dto, &wrong).is_err());
    Ok(())
}

#[test]
fn gemini_multiline_data_preserves_newlines_and_indentation() -> Result<(), SimError> {
    let raw = "data: {\ndata:   \"candidates\": []\ndata: }\n\n";
    let events = symbiote_adapter_llm::parse_sse_events(raw).map_err(fixture)?;
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].data, "{\n  \"candidates\": []\n}");
    Ok(())
}

#[test]
fn gemini_seeded_gateway_and_worker_agree_with_model() {
    for seed in 1..=48 {
        let result = run_gemini_chaos(seed);
        assert!(result.is_ok(), "seed={seed} {result:?}");
    }
}

#[test]
fn gemini_streaming_worker_accumulates_usage_across_jobs() -> Result<(), SimError> {
    for seed in 1..=48 {
        let mut rng = SimRng::from_u64(seed);
        let first = generate(&mut rng)?;
        let second = generate(&mut rng)?;
        let mut port = GeminiWorkerPort::with_clock(
            config(seed)?.with_streaming(true),
            FakeHttpTransport::new(),
            ManualClock::new(),
            vec![],
        );
        for (job, model) in [(JOB, &first), (JobId::const_new::<2>(), &second)] {
            port.transport_mut().push_response(response(HttpStatusCode::OK, &model.stream)?);
            dispatch(&mut port, job)?;
            assert_eq!(
                port.poll_report(),
                Some(WorkerReport::Succeeded {
                    job,
                    outcome: GuardTag::const_new::<1>(),
                    context_delta: vec![model.delta.clone()],
                    expansion: None,
                }),
                "seed={seed}"
            );
            assert_eq!(port.last_usage(), model.output.usage, "seed={seed}");
        }
        let a = first.output.usage.ok_or_else(|| mismatch("missing_usage"))?;
        let b = second.output.usage.ok_or_else(|| mismatch("missing_usage"))?;
        let total = port.total_usage();
        for counter in [
            TokenUsage::input_tokens,
            TokenUsage::cached_input_tokens,
            TokenUsage::output_tokens,
            TokenUsage::reasoning_tokens,
        ] {
            assert_eq!(
                counter(total).as_u64(),
                counter(a).as_u64() + counter(b).as_u64(),
                "seed={seed}"
            );
        }
    }
    Ok(())
}

/// Check one Gemini wire seed for the seed-window sweep.
#[cfg(all(feature = "adapters", feature = "file-store", unix))]
pub(crate) fn check_seed(seed: u64) -> Result<(), SimError> {
    run_gemini_chaos(seed)
}
