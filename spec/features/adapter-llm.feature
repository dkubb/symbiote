Feature: OpenResponses HTTP provider adapter for Symbiote
  The symbiote-adapter-llm crate drives OpenResponses /responses endpoints as
  WorkerPort providers behind an injectable HttpTransport seam with validated
  configuration, 1:1 Gateway DTOs, and fail-closed Anti-Corruption Layer
  validation.

  Rule: Coordinator executes OpenResponses Sessions with dynamic PatternRef Splices

    @ALLM-01
    Scenario: Coordinator drives an OpenResponses Session and admits a PatternRef Splice to Completed
      Given a Coordinator wired with InMemoryEventLogStore, InMemoryPatternCatalog, OpenResponsesWorkerPort over FakeHttpTransport, DeterministicEnv, SchedulerPolicy, and ContextStore
      And a registered Pattern in PatternCatalog for dynamic expansion
      When FakeHttpTransport returns a completed OpenResponses JSON payload containing a reasoning element plus an OutputItemDto::Message proposing ExpansionDto::PatternRef followed by a completion response for the spliced Transition
      Then Coordinator admits the Splice under a strictly greater RevisionId and executes the spliced Pattern
      And every recorded HttpRequest targets the normalized /responses URL with strict json_schema format
      And the final tick returns Completed with the accumulated Context

  Rule: Coordinator executes OpenResponses Sessions with dynamic InlineWorkflow Splices

    @ALLM-02
    Scenario: Coordinator drives an OpenResponses Session and admits an InlineWorkflow Splice to Completed
      Given a Coordinator wired with OpenResponsesWorkerPort over FakeHttpTransport
      When FakeHttpTransport returns a completed OpenResponses JSON payload proposing a validated InlineWorkflow followed by a completion payload
      Then Coordinator validates the inline WorkflowNet through the Anti-Corruption Layer and admits the Splice
      And the final tick returns Completed with the accumulated Context

  Rule: OpenResponsesWorkerPort fails malformed or refused outputs closed with ValidationRejected

    @ALLM-03
    Scenario: Coordinator fails a Job with ValidationRejected when provider output violates wire or domain rules
      Given a Coordinator wired with OpenResponsesWorkerPort over FakeHttpTransport
      When FakeHttpTransport returns malformed JSON, positional JSON arrays, duplicate JSON object keys, a non-assistant or incomplete output message, an out-of-range GuardTag, an invalid inline WorkflowNet, or a ContentPartDto::Refusal
      Then OpenResponsesWorkerPort reports WorkerReport::Failed with FailureKind::ValidationRejected
      And Coordinator admits JobFailed without mutating any downstream Place Marking

  Rule: OpenResponsesWorkerPort maps HTTP 429, 5xx, transport errors, and API errors to CapabilityError

    @ALLM-04
    Scenario: Coordinator fails a Job with CapabilityError on rate limits, server errors, transport I/O errors, or ApiErrorDto
      Given a Coordinator wired with OpenResponsesWorkerPort over FakeHttpTransport
      When FakeHttpTransport returns HTTP 429, HTTP 500, TransportError::IoFailed, or a response carrying ApiErrorDto
      Then OpenResponsesWorkerPort reports WorkerReport::Failed with FailureKind::CapabilityError
      And Coordinator admits JobFailed and frees the admission capacity unit

  Rule: OpenResponsesWorkerPort maps HTTP 408 and transport timeouts to TimedOut

    @ALLM-05
    Scenario: Coordinator fails a Job with TimedOut on HTTP 408 or TransportError::TimedOut
      Given a Coordinator wired with OpenResponsesWorkerPort over FakeHttpTransport
      When FakeHttpTransport returns HTTP 408 or TransportError::TimedOut
      Then OpenResponsesWorkerPort reports WorkerReport::Failed with FailureKind::TimedOut
      And Coordinator admits JobFailed and frees the admission capacity unit

  Rule: Pre-execution cancellation avoids sending HTTP requests

    @ALLM-06
    Scenario: Coordinator cancels a dispatched Job before execution without calling HttpTransport
      Given a Coordinator that submits and dispatches a Job to OpenResponsesWorkerPort
      When Coordinator calls request_cancel before OpenResponsesWorkerPort executes the queued Job
      Then OpenResponsesWorkerPort emits Started, CancelAcknowledged, and Failed with FailureKind::Cancelled
      And Coordinator transitions the Job to JobPhase::Cancelled
      And FakeHttpTransport records zero HTTP requests

  Rule: Credentials stay redacted in Debug output and isolated from curl argv

    @ALLM-07
    Scenario: Bearer tokens are redacted in Debug output and passed via curl stdin config
      Given an OpenResponsesConfig with a bearer token and a CurlHttpTransport over FakeProcessRunner
      When Debug formats OpenResponsesConfig and HttpRequest and CurlHttpTransport sends a JSON POST
      Then Debug output contains <redacted> and omits the raw bearer token
      And CurlHttpTransport invokes curl with -K - and passes the Authorization header strictly on stdin without exposing it in process argv

  Rule: Validated configuration types enforce bounds and normalize endpoint URLs

    @ALLM-08
    Scenario: EndpointUrl, ModelName, and TimeoutSecs enforce domain bounds and compute /responses URLs
      Given raw endpoint URL, model identifier, and timeout inputs
      When callers construct EndpointUrl, ModelName, and TimeoutSecs
      Then valid trimmed values succeed and EndpointUrl::responses_url normalizes trailing slashes and appends /responses to the path before any query string
      And invalid schemes, missing or invalid hosts, invalid ports, URL fragments, whitespace, disallowed characters, and out-of-range timeouts fail closed

  Rule: ConcurrentOpenResponsesWorkerPort dispatches and polls multiple HTTP Jobs concurrently without blocking

    @ALLM-09
    Scenario: Coordinator executes two parallel OpenResponses Jobs under Capacity 2 with non-blocking polling
      Given a parallel WorkflowNet with two ready atomic Transitions and a Coordinator with Capacity 2
      And a ConcurrentOpenResponsesWorkerPort backed by a two-party barrier HttpTransport that completes only when both Jobs execute concurrently
      When Coordinator ticks while both Jobs remain in flight
      Then Coordinator admits both Jobs as Running concurrently and returns TickOutcome::Blocked without blocking poll_report
      And after the barrier releases both Jobs complete and the Session returns Completed with both Context outputs

  Rule: ConcurrentOpenResponsesWorkerPort cancels active HTTP Jobs without disrupting concurrent sibling Jobs

    @ALLM-10
    Scenario: Coordinator cancels one in-flight OpenResponses Job while a concurrent sibling Job succeeds
      Given a parallel WorkflowNet with two ready atomic Transitions and a Coordinator with Capacity 2
      And a ConcurrentOpenResponsesWorkerPort backed by an injectable HttpTransportSpawner with one held exchange and one completing exchange
      When Coordinator calls request_cancel on the held Job while both Jobs are Running
      Then ConcurrentOpenResponsesWorkerPort cancels the held handle and emits CancelAcknowledged and Failed with FailureKind::Cancelled
      And Coordinator transitions the cancelled Job to JobPhase::Cancelled while the concurrent sibling Job finishes as Succeeded

  Rule: OpenResponses workers embed the OpenAiStrict JSON Schema in input

    @ALLM-11
    Scenario: OpenResponses workers align embedded schema with text.format
      Given OpenResponsesWorkerPort and ConcurrentOpenResponsesWorkerPort
      When each worker dispatches a Job to FakeHttpTransport
      Then the schema embedded in request input equals text.format.schema
      And both schemas equal provider_response_openai_strict_schema
      And InputPort requires guard with a nullable anyOf schema

  Rule: CurlHttpTransport forwards proxy and CA without provider secrets

    @ALLM-12
    Scenario: CurlHttpTransport forwards proxy and CA while isolating secrets
      Given a shared StdProcessRunner with proxy, CA, and provider secrets
      When CurlHttpTransport and a codex worker share the runner
      Then curl receives proxy and CA bundle environment variables
      And curl does not receive CODEX_HOME or declared provider secrets
      And transport errors never leak proxy credentials or bearer tokens
