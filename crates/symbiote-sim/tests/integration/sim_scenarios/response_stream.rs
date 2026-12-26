//! `OpenResponses` answers that arrive as an event stream (ALLM-13, ALLM-14).
//!
//! A seeded provider writes one answer in one of the ways that the API has for it: whole in
//! the last event, as finished items, as text deltas, or as a tool call. The stream has line
//! ends, comments, control fields and event types of the wire format. Then one fault may hit
//! it. Both worker ports get the same bytes, one job after another.
//!
//! Oracles:
//! - every request asks for a stream and has the cache key and the declared tool;
//! - a whole stream gives the answer exactly, however it was split, with the tool calls, the
//!   tokens and the cost, each rounded up part by part;
//! - a stream without its last event, or with an error or failure event, fails the job as
//!   `CapabilityError`; a malformed event, a refusal, an unfinished item, impossible token
//!   counts or a wrong answer fail it as `ValidationRejected`;
//! - a wrong answer in a whole stream still counts with its tokens and cost, because the
//!   provider did the work; any other failed job adds nothing;
//! - each report names the job that was given to the port.

use core::num::NonZeroU16;
use std::collections::VecDeque;

use serde_json::{Value, json};
use symbiote_adapter_llm::{
    ConcurrentOpenResponsesWorkerPort, CostMicros, FakeHttpTransport, HttpRequest, HttpResponse,
    HttpResponseBody, HttpStatusCode, HttpTransportSpawner, MicrosPerMillionTokens,
    OpenResponsesConfig, OpenResponsesWorkerPort, PROVIDER_RESPONSE_SCHEMA_NAME, PromptCacheKey,
    SpawnedHttpRequest, TokenPricing, TokenUsage, ToolCall, ToolDefinition, ToolDefinitions,
    TransportError,
};
use symbiote_context::{Context, EffectiveInput};
use symbiote_kernel::{CapabilityId, FailureKind, JobId, ROOT_SCOPE_ID};
use symbiote_petri::TransitionId;
use symbiote_runtime::{DispatchedJob, WorkerPort, WorkerReport};

use symbiote_sim::{OracleError, SimClock, SimError, SimRng};

const JOBS: u64 = 12;
const MILLION: u64 = 1_000_000;
/// The most tokens of one kind, for one answer and as a sum. A number of our own, so that a
/// changed limit of the product shows.
const MAX_TOKENS: u64 = 1_000_000_000;

/// How many jobs of a seed ended in each way.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ResponsesStreamReport {
    /// Jobs whose answer came out of the stream.
    pub answered: usize,
    /// Jobs that failed because the provider did not finish or reported an error.
    pub provider_failures: usize,
    /// Jobs that failed because the stream said something that is not allowed.
    pub rejected: usize,
}

const fn fail(field: &'static str) -> SimError {
    SimError::Oracle(OracleError::StateMismatch { field })
}

fn check(holds: bool, field: &'static str) -> Result<(), SimError> {
    if holds { Ok(()) } else { Err(fail(field)) }
}

fn fixture<E>(_: E) -> SimError {
    fail("responses_stream_fixture")
}

/// Tokens as the provider counts them: input, cached input, output, reasoning.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Tokens([u64; 4]);

impl Tokens {
    fn of(usage: TokenUsage) -> Self {
        Self([
            usage.input_tokens().as_u64(),
            usage.cached_input_tokens().as_u64(),
            usage.output_tokens().as_u64(),
            usage.reasoning_tokens().as_u64(),
        ])
    }

    fn wire(self) -> Value {
        let Self([input, cached, output, reasoning]) = self;
        json!({
            "input_tokens": input, "input_tokens_details": {"cached_tokens": cached},
            "output_tokens": output, "output_tokens_details": {"reasoning_tokens": reasoning},
            "total_tokens": input + output,
        })
    }
}

/// Prices per million tokens: input, cached input, output.
#[derive(Debug, Clone, Copy)]
struct Prices([u64; 3]);

impl Prices {
    /// The documented cost: three parts, each rounded up on its own.
    fn cost(self, tokens: Tokens) -> u64 {
        let (Self([input_price, cached_price, output_price]), Tokens([input, cached, output, _])) =
            (self, tokens);
        (input_price * (input - cached)).div_ceil(MILLION)
            + (cached_price * cached).div_ceil(MILLION)
            + (output_price * output).div_ceil(MILLION)
    }

    fn pricing(self) -> Result<TokenPricing, SimError> {
        let [input, cached, output] = self.0.map(|price| {
            let price = u32::try_from(price).ok()?;
            MicrosPerMillionTokens::try_new(price).ok()
        });
        match (input, cached, output) {
            (Some(input), Some(cached), Some(output)) => {
                Ok(TokenPricing::new(input, cached, output))
            }
            _ => Err(fail("responses_stream_prices")),
        }
    }
}

/// What the provider does to its own stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fault {
    None,
    /// The connection ends between two events, before the last one.
    Cut,
    /// The connection ends at any character, also inside the last event.
    Torn,
    ErrorEvent,
    ErrorAfterTheEnd,
    Failed,
    Incomplete,
    MalformedEvent,
    UnknownField,
    Refusal,
    UnfinishedItem,
    ImpossibleTokens,
    /// The stream is whole, but its answer is not one that the job may give.
    WrongAnswer,
}

impl Fault {
    fn draw(rng: &mut SimRng) -> Self {
        const FAULTS: [Fault; 12] = [
            Fault::Cut,
            Fault::Torn,
            Fault::ErrorEvent,
            Fault::ErrorAfterTheEnd,
            Fault::Failed,
            Fault::Incomplete,
            Fault::MalformedEvent,
            Fault::UnknownField,
            Fault::Refusal,
            Fault::UnfinishedItem,
            Fault::ImpossibleTokens,
            Fault::WrongAnswer,
        ];
        if rng.chance_percent(40) {
            return Self::None;
        }
        FAULTS[rng.next_usize_below(FAULTS.len())]
    }

    /// The provider ended its work, so its tokens and tool calls count.
    const fn is_charged(self) -> bool {
        matches!(self, Self::None | Self::WrongAnswer)
    }

    /// The reason that the job must fail with. A stream that is cut inside an event can also
    /// look malformed, see [`Exchange::is_cut_inside`].
    const fn reason(self) -> Option<FailureKind> {
        match self {
            Self::None => None,
            Self::Cut
            | Self::Torn
            | Self::ErrorEvent
            | Self::ErrorAfterTheEnd
            | Self::Failed
            | Self::Incomplete => Some(FailureKind::CapabilityError),
            Self::MalformedEvent
            | Self::UnknownField
            | Self::Refusal
            | Self::UnfinishedItem
            | Self::ImpossibleTokens
            | Self::WrongAnswer => Some(FailureKind::ValidationRejected),
        }
    }
}

/// One job as the provider sees it.
#[derive(Debug, Clone)]
struct Exchange {
    fault: Fault,
    body: String,
    note: String,
    outcome: u64,
    /// Id, name and arguments of each tool call.
    calls: Vec<(String, &'static str, Value)>,
    tokens: Option<Tokens>,
    /// The stream ends inside an event, or before the first one.
    is_cut_inside: bool,
}

/// Writes events with the freedom that the wire format leaves.
struct Wire<'a> {
    rng: &'a mut SimRng,
    body: String,
    line_end: &'static str,
}

impl Wire<'_> {
    fn line(&mut self, line: &str) {
        self.body.push_str(line);
        self.body.push_str(self.line_end);
    }

    fn event(&mut self, event: &Value) {
        match self.rng.next_usize_below(5) {
            0 => self.line(": keep-alive"),
            1 => self.line("id: 7"),
            2 => {
                let name = event["type"].as_str().unwrap_or_default().to_owned();
                self.line(&format!("event: {name}"));
            }
            _ => {}
        }
        // Data on several lines is one event.
        let pretty = self.rng.chance_percent(30);
        let text = if pretty { format!("{event:#}") } else { event.to_string() };
        for line in text.lines() {
            self.line(&format!("data: {line}"));
        }
        self.line("");
    }
}

fn message(text: &str) -> Value {
    json!({
        "type": "message", "id": "msg_1", "role": "assistant", "status": "completed",
        "content": [{"type": "output_text", "text": text, "annotations": []}],
    })
}

fn split<'t>(rng: &mut SimRng, text: &'t str) -> Vec<&'t str> {
    let (mut parts, mut rest) = (Vec::new(), text);
    while !rest.is_empty() {
        let at = rest.ceil_char_boundary(1 + rng.next_usize_below(rest.len()));
        let (part, left) = rest.split_at(at);
        parts.push(part);
        rest = left;
    }
    parts
}

fn draw_tokens(rng: &mut SimRng) -> Tokens {
    let input = if rng.chance_percent(10) { MAX_TOKENS } else { 1 + rng.next_u64() % 100_000 };
    let output = 1 + rng.next_u64() % 10_000;
    Tokens([input, rng.next_u64() % (input + 1), output, rng.next_u64() % (output + 1)])
}

#[allow(clippy::too_many_lines, reason = "one linear script of a provider's stream")]
fn exchange(rng: &mut SimRng, id: u64) -> Exchange {
    let fault = Fault::draw(rng);
    let note = format!("réponse {id} 🦀 \"{}\"\n", rng.next_u64());
    let outcome = 1 + id % 3;
    let answer = if fault == Fault::WrongAnswer {
        json!({"context_delta": [note]})
    } else {
        json!({"outcome": outcome, "context_delta": [note]})
    };
    let arguments = answer.clone();
    let answer = answer.to_string();
    let mut tokens = rng.chance_percent(80).then(|| draw_tokens(rng));
    let mut usage = tokens.map_or(Value::Null, Tokens::wire);

    let way = rng.next_usize_below(4);
    let mut items = Vec::new();
    if rng.chance_percent(40) {
        items.push(json!({"type": "reasoning", "id": "rs_1", "summary": []}));
    }
    let mut calls = Vec::new();
    let as_call = way == 3;
    if as_call {
        let call_id = format!("call_{id}");
        items.push(json!({
            "type": "function_call", "id": "fc_1", "call_id": call_id, "status": "completed",
            "name": PROVIDER_RESPONSE_SCHEMA_NAME, "arguments": answer,
        }));
        calls.push((call_id, PROVIDER_RESPONSE_SCHEMA_NAME, arguments));
    } else {
        items.push(message(&answer));
    }
    let last = items.len() - 1;
    match fault {
        Fault::Refusal => {
            items[last] = message("");
            items[last]["content"] = json!([{"type": "refusal", "refusal": "no"}]);
        }
        Fault::UnfinishedItem => items[last]["status"] = json!("incomplete"),
        Fault::ImpossibleTokens => {
            usage = match rng.next_usize_below(3) {
                0 => Tokens([1, 2, 1, 0]).wire(),
                1 => Tokens([1, 0, 1, 2]).wire(),
                _ => Tokens([MAX_TOKENS + 1, 0, 1, 0]).wire(),
            };
        }
        Fault::None
        | Fault::Cut
        | Fault::Torn
        | Fault::ErrorEvent
        | Fault::ErrorAfterTheEnd
        | Fault::Failed
        | Fault::Incomplete
        | Fault::MalformedEvent
        | Fault::UnknownField
        | Fault::WrongAnswer => {}
    }

    // A fault in an item has to travel in an item.
    let needs_items = as_call || matches!(fault, Fault::Refusal | Fault::UnfinishedItem);
    let deltas_only = way == 2 && !needs_items;
    let whole_at_the_end = way == 0;
    let line_end = if rng.chance_percent(50) { "\n" } else { "\r\n" };
    let mut wire = Wire { rng, body: String::new(), line_end };
    wire.event(&json!({"type": "response.created", "response": {"id": "r", "status": "queued"}}));
    let parts = split(wire.rng, &answer);
    let breaks = [Fault::ErrorEvent, Fault::MalformedEvent, Fault::UnknownField, Fault::Failed];
    let break_at = if breaks.contains(&fault) || fault == Fault::Incomplete {
        Some(wire.rng.next_usize_below(parts.len() + 1))
    } else {
        None
    };
    for (at, part) in parts.iter().enumerate() {
        if break_at == Some(at) {
            break;
        }
        wire.event(&if as_call {
            json!({"type": "response.function_call_arguments.delta", "item_id": "fc_1", "delta": part})
        } else {
            json!({"type": "response.output_text.delta", "item_id": "msg_1", "delta": part})
        });
    }
    match fault {
        Fault::ErrorEvent => {
            // Both shapes are in use.
            let flat = json!({"type": "error", "code": "overloaded", "message": "later"});
            let nested = json!({"type": "error", "error": {"code": null, "message": "later"}});
            let event = if wire.rng.chance_percent(50) { flat } else { nested };
            wire.event(&event);
        }
        Fault::Failed => wire.event(&json!({"type": "response.failed", "response": {
            "id": "r", "status": "failed", "error": {"code": "server_error", "message": "broken"},
        }})),
        Fault::Incomplete => wire.event(&json!({"type": "response.incomplete", "response": {
            "id": "r", "status": "incomplete", "output": items, "usage": usage,
        }})),
        Fault::MalformedEvent => {
            let bad = [
                r#"{"type":"response.output_text.delta"}"#,
                r#"{"type":"response.output_text.delta","delta":7}"#,
                r#"{"type":"response.output_text.delta","delta":"a","delta":"b"}"#,
                r#"{"type":"response.function_call_arguments.delta","delta":"a"}"#,
                r#"{"type":"response.output_item.done"}"#,
                r#"{"delta":"a"}"#,
                r#"["response.completed"]"#,
                r#"{"type":"#,
            ];
            let line = bad[wire.rng.next_usize_below(bad.len())];
            wire.line(&format!("data: {line}"));
            wire.line("");
        }
        Fault::UnknownField => wire.line("datum: {}"),
        Fault::None
        | Fault::Cut
        | Fault::Torn
        | Fault::ErrorAfterTheEnd
        | Fault::Refusal
        | Fault::UnfinishedItem
        | Fault::ImpossibleTokens
        | Fault::WrongAnswer => {}
    }
    if !whole_at_the_end && !deltas_only {
        for item in &items {
            wire.event(&json!({"type": "response.output_item.done", "item": item}));
        }
    }
    let output = if whole_at_the_end { json!(items) } else { json!([]) };
    let before_the_end = wire.body.len();
    wire.event(&json!({"type": "response.completed", "response": {
        "id": "r", "status": "completed", "output": output, "usage": usage,
    }}));
    // Without its last brace, the last event is not whole.
    let whole_from = wire.body.rfind('}').unwrap_or(0);
    let torn_at = wire.rng.next_usize_below(whole_from + 1);
    if fault == Fault::ErrorAfterTheEnd {
        wire.event(&json!({"type": "error", "message": "connection lost"}));
    }
    if wire.rng.chance_percent(30) {
        wire.line("data: [DONE]");
        wire.line("");
    }
    let mut body = wire.body;
    if fault == Fault::Cut {
        body.truncate(before_the_end);
    }
    if fault == Fault::Torn {
        body.truncate(body.floor_char_boundary(torn_at));
    }
    // Known flaw: `T-BUG-EMPTY-STREAM-BLAMED-ON-MODEL`. A stream without any event is called
    // malformed. Remove the test for an empty body with the fix.
    let is_whole_part = body.ends_with(&line_end.repeat(2));
    let is_cut_inside = fault == Fault::Torn && (body.is_empty() || !is_whole_part);
    if !fault.is_charged() {
        tokens = None;
        calls.clear();
    }
    Exchange { fault, body, note, outcome, calls, tokens, is_cut_inside }
}

/// Answers each request with the next scripted body, on the second poll.
#[derive(Debug, Default)]
struct Spawner {
    bodies: VecDeque<HttpResponse>,
    recorded: Vec<HttpRequest>,
}

#[derive(Debug)]
struct Handle {
    response: Option<HttpResponse>,
    waited: bool,
}

impl SpawnedHttpRequest for Handle {
    fn try_poll(&mut self) -> Result<Option<HttpResponse>, TransportError> {
        if !core::mem::replace(&mut self.waited, true) {
            return Ok(None);
        }
        self.response.take().map(Some).ok_or(TransportError::NoScriptedResponse)
    }

    fn cancel(&mut self) -> Result<(), TransportError> {
        Ok(())
    }
}

impl HttpTransportSpawner for Spawner {
    type Handle = Handle;

    fn spawn_post_json(&mut self, request: &HttpRequest) -> Result<Handle, TransportError> {
        self.recorded.push(request.clone());
        let response = self.bodies.pop_front().ok_or(TransportError::NoScriptedResponse)?;
        Ok(Handle { response: Some(response), waited: false })
    }
}

fn config(prices: Prices) -> Result<OpenResponsesConfig, SimError> {
    let tool = ToolDefinition::new(
        "lookup".parse().map_err(fixture)?,
        "Find a fact".parse().map_err(fixture)?,
        json!({"type": "object", "properties": {}}),
        true,
    );
    let url = "https://api.example.com/v1".parse().map_err(fixture)?;
    Ok(OpenResponsesConfig::new(url, "gpt-5.4".parse().map_err(fixture)?)
        .with_streaming(true)
        .with_prompt_cache_key("session-1".parse::<PromptCacheKey>().map_err(fixture)?)
        .with_tools(ToolDefinitions::try_new(vec![tool]).map_err(fixture)?)
        .with_pricing(prices.pricing()?))
}

fn check_request(request: &HttpRequest) -> Result<(), SimError> {
    let body: Value = serde_json::from_str(request.body.as_str()).map_err(fixture)?;
    check(body["stream"] == json!(true), "responses_stream_not_asked")?;
    check(body["prompt_cache_key"] == json!("session-1"), "responses_stream_cache_key")?;
    let tool = json!([{
        "type": "function", "name": "lookup", "description": "Find a fact", "strict": true,
        "parameters": {"type": "object", "properties": {}},
    }]);
    check(body["tools"] == tool, "responses_stream_tools")
}

/// What a port knows after a job.
#[derive(Debug)]
struct Books<'a> {
    last: Option<TokenUsage>,
    total: TokenUsage,
    last_cost: Option<u64>,
    total_cost: u64,
    calls: &'a [ToolCall],
}

/// Sums of the jobs so far, kept by the track.
#[derive(Debug, Clone, Copy, Default)]
struct Sums {
    tokens: Tokens,
    cost: u64,
}

fn check_books(
    books: &Books<'_>,
    exchange: &Exchange,
    sums: Sums,
    prices: Prices,
) -> Result<(), SimError> {
    check(Tokens::of(books.total) == sums.tokens, "responses_stream_total_tokens")?;
    check(books.total_cost == sums.cost, "responses_stream_total_cost")?;
    if !exchange.fault.is_charged() {
        return Ok(());
    }
    check(books.last.map(Tokens::of) == exchange.tokens, "responses_stream_tokens")?;
    let cost = exchange.tokens.map(|tokens| prices.cost(tokens));
    check(books.last_cost == cost, "responses_stream_cost")?;
    let calls = books
        .calls
        .iter()
        .map(|call| (call.call_id.to_string(), call.name.to_string(), call.arguments.clone()));
    let expected = exchange.calls.iter().cloned();
    check(
        calls.eq(expected.map(|(id, name, arguments)| (id, name.to_owned(), arguments))),
        "responses_stream_tool_calls",
    )
}

fn check_end(
    reports: &[WorkerReport<String>],
    id: u64,
    exchange: &Exchange,
) -> Result<(), SimError> {
    let names_job = |report: &WorkerReport<String>| report.job_id().as_u64() == id;
    check(reports.iter().all(names_job), "responses_stream_other_job")?;
    let [WorkerReport::Started { .. }, end] = reports else {
        return Err(fail("responses_stream_reports"));
    };
    match (exchange.fault.reason(), end) {
        (None, WorkerReport::Succeeded { outcome, context_delta, expansion: None, .. }) => {
            let right = u64::from(outcome.as_u16()) == exchange.outcome;
            check(right, "responses_stream_outcome")?;
            check(*context_delta == [exchange.note.as_str()], "responses_stream_answer")
        }
        (Some(want), WorkerReport::Failed { reason, .. }) => {
            let torn = exchange.is_cut_inside && *reason == FailureKind::ValidationRejected;
            check(torn || *reason == want, "responses_stream_reason")
        }
        (None, _) => Err(fail("responses_stream_lost_answer")),
        (Some(_), _) => Err(fail("responses_stream_bad_stream_accepted")),
    }
}

/// Run the job on `port`. Both ports need two polls at most for a report.
fn drive(
    port: &mut impl WorkerPort<String>,
    id: u64,
) -> Result<Vec<WorkerReport<String>>, SimError> {
    port.dispatch(DispatchedJob {
        job_id: JobId::try_from_u64(id).ok_or_else(|| fail("responses_stream_job"))?,
        scope: ROOT_SCOPE_ID,
        transition: TransitionId::const_new::<1>(),
        input: EffectiveInput::new(
            CapabilityId::const_new::<7>(),
            Context::try_new(vec!["goal".to_owned()]).unwrap_or_default(),
        ),
        deadline_epoch_ms: None,
    })
    .map_err(|_| fail("responses_stream_dispatch"))?;
    Ok((0..6).filter_map(|_| port.poll_report()).collect())
}

/// Stream seeded answers through both `OpenResponses` worker ports.
///
/// # Errors
///
/// Returns [`SimError`] when an oracle of this module fails.
pub fn run_responses_stream_chaos(seed: u64) -> Result<ResponsesStreamReport, SimError> {
    let mut rng = SimRng::from_u64(seed ^ 0x55e0_57e4_a0c1_d00d);
    let prices = Prices([0; 3].map(|_| rng.next_u64() % 20_000_000));
    let config = config(prices)?;
    let mut one = OpenResponsesWorkerPort::with_clock(
        config.clone(),
        FakeHttpTransport::new(),
        SimClock::new(),
        Vec::new(),
    );
    let mut many = ConcurrentOpenResponsesWorkerPort::with_clock(
        config,
        Spawner::default(),
        SimClock::new(),
        Vec::new(),
    );
    let ok = NonZeroU16::new(200).and_then(|code| HttpStatusCode::try_new(code).ok());
    let status_code = ok.ok_or_else(|| fail("responses_stream_status"))?;
    let mut report = ResponsesStreamReport::default();
    let mut sums = Sums::default();
    for id in 1..=JOBS {
        let exchange = exchange(&mut rng, id);
        if let Some(tokens) = exchange.tokens {
            for (sum, more) in sums.tokens.0.iter_mut().zip(tokens.0) {
                // A sum stops at the limit.
                *sum = (*sum + more).min(MAX_TOKENS);
            }
            sums.cost += prices.cost(tokens);
        }
        let body = HttpResponseBody::try_new(exchange.body.clone()).map_err(fixture)?;
        let response = HttpResponse { status_code, body };
        one.transport_mut().push_response(response.clone());
        many.spawner_mut().bodies.push_back(response);

        check_end(&drive(&mut one, id)?, id, &exchange)?;
        let books = Books {
            last: one.last_usage(),
            total: one.total_usage(),
            last_cost: one.last_cost().map(CostMicros::as_u64),
            total_cost: one.total_cost().as_u64(),
            calls: one.last_tool_calls(),
        };
        check_books(&books, &exchange, sums, prices)?;

        check_end(&drive(&mut many, id)?, id, &exchange)?;
        let books = Books {
            last: many.last_usage(),
            total: many.total_usage(),
            last_cost: many.last_cost().map(CostMicros::as_u64),
            total_cost: many.total_cost().as_u64(),
            calls: many.last_tool_calls(),
        };
        check_books(&books, &exchange, sums, prices)?;

        match exchange.fault.reason() {
            None => report.answered += 1,
            Some(FailureKind::CapabilityError) => report.provider_failures += 1,
            Some(_) => report.rejected += 1,
        }
    }
    let recorded = one.transport().recorded().iter().chain(&many.spawner().recorded);
    check(recorded.clone().count() as u64 == 2 * JOBS, "responses_stream_requests")?;
    recorded.into_iter().try_for_each(check_request)?;
    Ok(report)
}

/// `@SIM-32`
#[test]
fn response_streams_give_whole_answers_or_the_right_failure() -> Result<(), SimError> {
    let mut total = ResponsesStreamReport::default();
    for seed in 1..=32 {
        let report = run_responses_stream_chaos(seed)?;
        total.answered += report.answered;
        total.provider_failures += report.provider_failures;
        total.rejected += report.rejected;
    }
    assert!(total.answered > 0 && total.provider_failures > 0 && total.rejected > 0, "{total:?}");
    Ok(())
}

#[test]
fn each_part_of_a_cost_is_rounded_up() {
    let prices = Prices([1, 1, 1]);
    assert_eq!(prices.cost(Tokens([2, 1, 1, 0])), 3);
    assert_eq!(prices.cost(Tokens([1, 1, 0, 0])), 1);
    assert_eq!(prices.cost(Tokens([0, 0, 0, 0])), 0);
}
