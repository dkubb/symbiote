Feature: Native OpenResponses and Gemini HTTP provider adapters for Symbiote
  The symbiote-adapter-llm crate drives OpenResponses /responses and Gemini
  generateContent / streamGenerateContent endpoints as WorkerPort providers
  behind an injectable HTTP transport seam with validated configuration, 1:1
  Gateway DTOs, SSE streaming, tool-calling, prompt caching, fine-grained
  token/cost accounting, and fail-closed Anti-Corruption Layer validation.

  Rule: Coordinator executes OpenResponses Sessions with dynamic pattern-reference Splices

    @ALLM-01
    Scenario: Coordinator drives an OpenResponses Session and admits a pattern-reference Splice to completion
      Given a Coordinator wired with an EventLogStore, PatternCatalog, an OpenResponses WorkerPort over an injectable HTTP transport, RuntimeEnv, Scheduler policy, and ContextStore
      And a registered Pattern in PatternCatalog for dynamic expansion
      When the HTTP transport returns a completed OpenResponses JSON payload containing a reasoning element plus an assistant message proposing a pattern-reference expansion followed by a completion response for the spliced Transition
      Then Coordinator admits the Splice under a strictly greater Revision and executes the spliced Pattern
      And every recorded HTTP exchange targets the normalized /responses URL with strict "json_schema" format
      And the final tick returns Completed with the accumulated Context

  Rule: Coordinator executes OpenResponses Sessions with dynamic inline WorkflowNet Splices

    @ALLM-02
    Scenario: Coordinator drives an OpenResponses Session and admits an inline WorkflowNet Splice to completion
      Given a Coordinator wired with an OpenResponses WorkerPort over an injectable HTTP transport
      When the HTTP transport returns a completed OpenResponses JSON payload proposing a validated inline WorkflowNet followed by a completion payload
      Then Coordinator validates the inline WorkflowNet through the Anti-Corruption Layer and admits the Splice
      And the final tick returns Completed with the accumulated Context

  Rule: OpenResponses WorkerPort fails malformed or refused outputs closed with validation rejection

    @ALLM-03
    Scenario: Coordinator fails a Job with validation rejection when provider output violates wire or domain rules
      Given a Coordinator wired with an OpenResponses WorkerPort over an injectable HTTP transport
      When the HTTP transport returns an empty body, malformed JSON, positional JSON arrays, duplicate JSON object keys, a non-assistant or incomplete output message, an out-of-range GuardTag, an invalid inline WorkflowNet, or a refusal content part
      Then the OpenResponses WorkerPort reports failure with validation rejection
      And Coordinator admits Job failure without mutating any downstream Place Marking

  Rule: OpenResponses WorkerPort maps HTTP 429, 5xx, transport errors, and API errors to capability error

    @ALLM-04
    Scenario: Coordinator fails a Job with capability error on rate limits, server errors, transport I/O errors, or API errors
      Given a Coordinator wired with an OpenResponses WorkerPort over an injectable HTTP transport
      When the HTTP transport returns HTTP 429, HTTP 500, a transport I/O error, or a response carrying an API error object
      Then the OpenResponses WorkerPort reports failure with capability error
      And Coordinator admits Job failure and frees the admission capacity unit

  Rule: OpenResponses WorkerPort maps HTTP 408 and transport timeouts to timed-out failure

    @ALLM-05
    Scenario: Coordinator fails a Job with timed-out failure on HTTP 408 or transport timeout
      Given a Coordinator wired with an OpenResponses WorkerPort over an injectable HTTP transport
      When the HTTP transport returns HTTP 408, a transport timeout, or a concurrent worker start failure after the job deadline
      Then the OpenResponses WorkerPort reports failure with timed-out kind
      And Coordinator admits Job failure and frees the admission capacity unit

  Rule: Pre-execution cancellation avoids sending HTTP exchanges

    @ALLM-06
    Scenario: Coordinator cancels a dispatched Job before execution without calling the HTTP transport
      Given a Coordinator that submits and dispatches a Job to an OpenResponses WorkerPort
      When Coordinator requests cancellation before the OpenResponses WorkerPort executes the queued Job
      Then the OpenResponses WorkerPort emits started, cancel acknowledgement, and cancelled failure reports
      And Coordinator transitions the Job to Cancelled
      And the HTTP transport records zero HTTP exchanges

  Rule: Credentials stay redacted in debug formatting and isolated from curl argv

    @ALLM-07
    Scenario: Bearer tokens are redacted in debug formatting and passed via curl stdin config
      Given an OpenResponses configuration with a bearer token and a curl HTTP transport over an injectable process runner
      When debug formatting renders the configuration and HTTP exchange and the curl transport sends a JSON POST
      Then debug output contains "<redacted>" and omits the raw bearer token
      And the curl transport invokes curl with -K - and passes the Authorization header strictly on stdin without exposing it in process argv
      And HTTP request bodies reject embedded NUL bytes at construction and JSON decoding without echoing body text while curl stdin config escaping accepts only validated NUL-free values

  Rule: Validated configuration types enforce bounds and normalize endpoint URLs

    @ALLM-08
    Scenario: Endpoint URL, ModelName, and timeout configuration enforce domain bounds and compute /responses URLs
      Given raw endpoint URL, model identifier, and timeout inputs
      When callers construct the endpoint URL, ModelName, and timeout values
      Then valid trimmed values succeed and /responses URL normalization strips trailing slashes and appends /responses to the path before any query string
      And invalid schemes, missing or invalid hosts, invalid ports, URL fragments, whitespace, disallowed characters, and out-of-range timeouts fail closed

  Rule: Concurrent OpenResponses WorkerPort dispatches and polls multiple HTTP Jobs concurrently without blocking

    @ALLM-09
    Scenario: Coordinator executes two parallel OpenResponses Jobs under capacity 2 with non-blocking polling
      Given a parallel WorkflowNet with two ready atomic Transitions and a Coordinator with capacity 2
      And a concurrent OpenResponses WorkerPort backed by a two-party barrier HTTP transport that completes only when both Jobs execute concurrently
      When Coordinator ticks while both Jobs remain in flight
      Then Coordinator admits both Jobs as Running concurrently and returns Blocked without blocking worker polling
      And after the barrier releases both Jobs complete and the Session returns Completed with both Context outputs

  Rule: Concurrent OpenResponses WorkerPort cancels active HTTP Jobs without disrupting concurrent sibling Jobs

    @ALLM-10
    Scenario: Coordinator cancels one in-flight OpenResponses Job while a concurrent sibling Job succeeds
      Given a parallel WorkflowNet with two ready atomic Transitions and a Coordinator with capacity 2
      And a concurrent OpenResponses WorkerPort backed by an injectable HTTP transport spawner with one held exchange and one completing exchange
      When Coordinator requests cancellation on the held Job while both Jobs are Running
      Then the concurrent OpenResponses WorkerPort cancels the held handle only after stop confirmation, preserves finished responses when cancellation arrives after completion, routes abandoned unconfirmed handles into the panic-isolated orphan cleanup pool, and emits correlated cancel acknowledgement for the requested CancelSignal and cancelled failure reports in monotonic per-job sequence order
      And Coordinator transitions the cancelled Job to Cancelled while the concurrent sibling Job finishes as Succeeded

  Rule: OpenResponses workers embed the OpenAI-strict JSON Schema in input

    @ALLM-11
    Scenario: OpenResponses workers align embedded schema with text.format
      Given sequential and concurrent OpenResponses WorkerPorts
      When each worker dispatches a Job to an injectable HTTP transport
      Then the schema embedded in the exchange input equals "text.format.schema"
      And both schemas equal the OpenAI-strict provider response JSON Schema
      And input ports require "guard" with a nullable "anyOf" schema

  Rule: Curl HTTP transport forwards proxy and CA without provider secrets

    @ALLM-12
    Scenario: Curl HTTP transport forwards proxy and CA while isolating secrets
      Given a shared standard process runner with proxy, CA, and provider secrets
      When the curl HTTP transport and a codex worker share the runner
      Then curl receives proxy and CA bundle environment variables
      And curl does not receive the codex home directory variable or declared provider secrets
      And transport errors never leak proxy credentials or bearer tokens

  Rule: OpenResponses WorkerPort decodes SSE streams with prompt caching and fine-grained token/cost accounting

    @ALLM-13
    Scenario: Coordinator drives a streaming OpenResponses Session with prompt cache key and tracks token usage and cost
      Given a Coordinator wired with an OpenResponses WorkerPort configured for SSE streaming, a prompt cache key, and TokenPricing over an injectable HTTP transport
      When the HTTP transport returns OpenResponses SSE frames containing text deltas and a final response.completed payload with cached input and reasoning token usage
      Then every recorded HTTP exchange sets stream true and includes prompt_cache_key
      And Coordinator completes the Session with the accumulated Context
      And the OpenResponses WorkerPort records cached input tokens, reasoning tokens, and discounted micro-dollar cost totals
      And a stream that closes before emitting any event or before a completion event fails closed with capability error

  Rule: OpenResponses WorkerPort validates structured function_call tool-calling outputs through the Anti-Corruption Layer

    @ALLM-14
    Scenario: Coordinator executes an OpenResponses Session driven by a structured tool call and records validated tool calls
      Given a Coordinator wired with an OpenResponses WorkerPort configured with declared tool definitions over an injectable HTTP transport
      When the HTTP transport returns a completed OpenResponses response containing validated function_call items including the structured provider response tool call
      Then the outbound HTTP exchange includes the declared function tool schemas
      And Coordinator completes the Session using the validated structured tool-call payload
      And the OpenResponses WorkerPort retains the validated tool calls with parsed JSON object arguments

  Rule: Native Gemini WorkerPort executes generateContent Sessions with prompt caching, JSON schema output, Splices, and token/cost accounting

    @ALLM-15
    Scenario: Coordinator drives a native Gemini Session with cachedContent, structured JSON schema output, and a dynamic Splice
      Given a Coordinator wired with an EventLogStore, PatternCatalog, a Gemini WorkerPort configured with cachedContent and TokenPricing over an injectable HTTP transport, RuntimeEnv, Scheduler policy, and ContextStore
      And a registered Pattern in PatternCatalog for dynamic expansion
      When the HTTP transport returns Gemini generateContent payloads with usageMetadata including cachedContentTokenCount and thoughtsTokenCount proposing a pattern-reference Splice followed by completion
      Then every recorded HTTP exchange targets the normalized models/<model>:generateContent URL with x-goog-api-key header, cachedContent, responseMimeType "application/json", and responseSchema
      And Coordinator admits the Splice under a strictly greater Revision and completes the Session with the accumulated Context
      And the Gemini WorkerPort accumulates cached input tokens, reasoning tokens, and micro-dollar cost totals

  Rule: Native Gemini WorkerPort decodes streamGenerateContent SSE frames and functionCall tool calls

    @ALLM-16
    Scenario: Coordinator executes a streaming Gemini Session with functionCall tool-calling output
      Given a Coordinator wired with a Gemini WorkerPort configured for SSE streaming and declared function declarations over an injectable HTTP transport
      When the HTTP transport returns streamGenerateContent SSE chunks merging incremental text/tool parts and usageMetadata across events
      Then every recorded HTTP exchange targets models/<model>:streamGenerateContent?alt=sse with functionDeclarations
      And Coordinator completes the Session from the decoded streaming functionCall payload
      And a stream that closes before emitting any event or whose last chunk of model output is not covered by a STOP finish reason fails closed as an incomplete stream with capability error, while a usage-only chunk after STOP is accepted
      And the Gemini WorkerPort retains the validated Gemini tool calls and accumulated token usage

  Rule: Native Gemini credentials stay redacted, isolated to curl stdin, and forbidden on plaintext non-loopback endpoints

    @ALLM-17
    Scenario: Gemini API keys are redacted in debug output, passed via curl stdin x-goog-api-key header, and rejected on plaintext remote endpoints
      Given a Gemini configuration with an API key and a curl HTTP transport over an injectable process runner
      When debug formatting renders the configuration and HTTP exchange, curl sends a JSON POST, and a caller pairs an API key with a plaintext non-loopback endpoint
      Then debug output contains "<redacted>" and omits the raw API key
      And curl receives x-goog-api-key strictly on stdin via -K - without exposing the key in the request URL or process argv
      And pairing a Gemini API key with a plaintext non-loopback HTTP endpoint fails closed

  Rule: Concurrent Gemini WorkerPort executes parallel Jobs and supports direct cooperative HTTP cancellation

    @ALLM-18
    Scenario: Coordinator cancels one in-flight concurrent Gemini Job while a concurrent sibling Gemini Job succeeds
      Given a parallel WorkflowNet with two ready atomic Transitions and a Coordinator with capacity 2
      And a concurrent Gemini WorkerPort backed by an injectable HTTP transport spawner with one held exchange and one completing exchange
      When Coordinator requests cancellation on the held Gemini Job while both Jobs are Running
      Then the concurrent Gemini WorkerPort cancels the held HTTP handle directly without spawning external CLI binaries and emits correlated cancel acknowledgement for the requested CancelSignal and cancelled failure reports in monotonic per-job sequence order
      And Coordinator transitions the cancelled Job to Cancelled while the concurrent sibling Gemini Job finishes as Succeeded with recorded token usage

  Rule: An interruption stops the exchange without cancelling the Job

    @ALLM-19
    Scenario: A confirmed stop preserves an HTTP result or failure
      Given an interrupted HTTP exchange
      When the stop is confirmed
      Then a failure sym observed before the signal or a reached deadline still applies
      And otherwise a complete response counts, also one that reports an error
      But a missing response or a transport failure first discovered while stopping the exchange leaves the Job in doubt

  Rule: Curl HTTP transport disables URL globbing so each request targets one literal URL

    @ALLM-20
    Scenario: Glob-bearing endpoint URLs issue one literal POST without URL expansion
      Given a curl HTTP transport sending a JSON POST to an endpoint URL containing brace or bracket glob expressions
      When the curl transport executes the HTTP exchange against a local loopback server
      Then the curl transport invokes curl with --globoff in process argv
      And the local loopback server receives exactly one POST request carrying the literal unexpanded URL
      And the curl transport parses the single response cleanly
