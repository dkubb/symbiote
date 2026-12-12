Feature: Local CLI provider adapter for agy and codex
  The symbiote-adapter-cli crate drives local agy and codex binaries as
  WorkerPort providers behind an injectable ProcessRunner seam with
  fail-closed Anti-Corruption Layer validation.

  Rule: Coordinator executes agy CLI Sessions with dynamic PatternRef Splices

    @ACLI-01
    Scenario: Coordinator drives an agy CLI Session and admits a PatternRef Splice to Completed
      Given a Coordinator wired with InMemoryEventLogStore, InMemoryPatternCatalog, CliWorkerPort for agy over FakeProcessRunner, DeterministicEnv, SchedulerPolicy, and ContextStore
      And a registered Pattern in PatternCatalog for dynamic expansion
      When FakeProcessRunner returns an agy JSON receipt proposing ExpansionDto::PatternRef followed by a completion receipt for the spliced Transition
      Then Coordinator admits the Splice under a strictly greater RevisionId and executes the spliced Pattern
      And every recorded CommandSpec invokes agy with non-interactive sandbox and print flags
      And the final tick returns Completed with the accumulated Context

  Rule: Coordinator executes codex CLI Sessions with dynamic InlineWorkflow Splices

    @ACLI-02
    Scenario: Coordinator drives a codex CLI Session and admits an InlineWorkflow Splice to Completed
      Given a Coordinator wired with CliWorkerPort for codex over FakeProcessRunner
      When FakeProcessRunner returns a codex JSONL stream proposing a validated InlineWorkflow followed by a completion JSONL stream
      Then Coordinator validates the inline WorkflowNet through the Anti-Corruption Layer and admits the Splice
      And every recorded CommandSpec invokes codex exec with JSONL flags and instruction text on stdin
      And the final tick returns Completed with the accumulated Context

  Rule: CliWorkerPort fails malformed provider outputs closed with ValidationRejected

    @ACLI-03
    Scenario: Coordinator fails a Job with ValidationRejected when CLI output violates wire or domain rules
      Given a Coordinator wired with CliWorkerPort over FakeProcessRunner
      When FakeProcessRunner returns malformed JSON, an out-of-range GuardTag, or an invalid inline WorkflowNet
      Then CliWorkerPort reports WorkerReport::Failed with FailureKind::ValidationRejected
      And Coordinator admits JobFailed without mutating any downstream Place Marking

  Rule: CliWorkerPort maps subprocess and provider operational errors to CapabilityError

    @ACLI-04
    Scenario: Coordinator fails a Job with CapabilityError on non-zero exit code, spawn failure, or provider error
      Given a Coordinator wired with CliWorkerPort over FakeProcessRunner
      When FakeProcessRunner returns a non-zero exit code, a ProcessError::SpawnFailed, or a provider error event
      Then CliWorkerPort reports WorkerReport::Failed with FailureKind::CapabilityError
      And Coordinator admits JobFailed and frees the admission capacity unit

  Rule: Pre-execution cancellation avoids spawning local CLI subprocesses

    @ACLI-05
    Scenario: Coordinator cancels a dispatched Job before execution without invoking ProcessRunner
      Given a Coordinator that submits and dispatches a Job to CliWorkerPort
      When Coordinator calls request_cancel before CliWorkerPort executes the queued Job
      Then CliWorkerPort emits Started, CancelAcknowledged, and Failed with FailureKind::Cancelled
      And Coordinator transitions the Job to JobPhase::Cancelled
      And FakeProcessRunner records zero process invocations

  Rule: CLI provider gateway builds PATH-resolved non-interactive CommandSpecs

    @ACLI-06
    Scenario: build_command_spec uses PATH-resolved binary names and safe instruction delivery
      Given default CliProviderConfig values for agy and codex
      When build_command_spec formats instruction text starting with a leading hyphen
      Then agy uses program agy with --print= attachment and empty stdin
      And codex uses program codex with exec --json --ephemeral --sandbox read-only and stdin delivery

  Rule: Shared structured response schema and instruction rendering remain closed and deterministic

    @ACLI-07
    Scenario: provider_response_json_schema and render_job_prompt expose closed WorkflowNet definitions deterministically
      Given a DispatchedJob with EffectiveInput Context values and registered PatternId catalog names
      When provider_response_json_schema and render_job_prompt execute
      Then the exported JSON Schema has root type object, additionalProperties false, and Pattern plus WorkflowNet definitions
      And render_job_prompt produces byte-identical text listing CapabilityId, Context values, PatternId names, and the JSON Schema

  Rule: StdProcessRunner executes portable local processes without unsafe code

    @ACLI-08
    Scenario: StdProcessRunner pipes stdin, captures stdout and stderr, and reports spawn errors
      Given a StdProcessRunner instance
      When StdProcessRunner executes a portable shell command echoing stdin, a failing command, and a nonexistent binary
      Then stdin bytes round-trip through stdout with exit code 0
      And non-zero exit codes and stderr bytes return intact in ProcessOutput
      And missing binaries return ProcessError::SpawnFailed
