Feature: OpenResponses HTTP provider adapter for Symbiote
  The symbiote-adapter-llm crate drives OpenResponses /responses endpoints as
  WorkerPort providers behind an injectable HTTP transport seam with validated
  configuration, 1:1 Gateway DTOs, and fail-closed Anti-Corruption Layer
  validation.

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
      When the HTTP transport returns malformed JSON, positional JSON arrays, duplicate JSON object keys, a non-assistant or incomplete output message, an out-of-range GuardTag, an invalid inline WorkflowNet, or a refusal content part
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
      When the HTTP transport returns HTTP 408 or a transport timeout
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
      Then the concurrent OpenResponses WorkerPort cancels the held handle and emits cancel acknowledgement and cancelled failure reports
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
      And curl does not receive CODEX_HOME or declared provider secrets
      And transport errors never leak proxy credentials or bearer tokens
