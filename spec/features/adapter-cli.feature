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
      And every recorded CommandSpec invokes codex exec with JSONL flags, --output-schema, and instruction text on stdin
      And the final tick returns Completed with the accumulated Context

  Rule: CliWorkerPort fails malformed provider outputs closed with ValidationRejected

    @ACLI-03
    Scenario: Coordinator fails a Job with ValidationRejected when CLI output violates wire or domain rules
      Given a Coordinator wired with CliWorkerPort over FakeProcessRunner
      When FakeProcessRunner returns malformed JSON, positional JSON arrays, duplicate JSON object keys, an out-of-range GuardTag, or an invalid inline WorkflowNet
      Then CliWorkerPort reports WorkerReport::Failed with FailureKind::ValidationRejected
      And Coordinator admits JobFailed without mutating any downstream Place Marking or admitting a Splice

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
    Scenario: build_command_spec uses PATH-resolved binary names, sandbox modes, and safe instruction delivery
      Given default CliProviderConfig values for agy and codex in ReadOnly and WorkspaceWrite CliExecutionModes
      When build_command_spec formats instruction text starting with a leading hyphen
      Then agy uses --sandbox --output-format json with --mode plan in ReadOnly, --mode auto in WorkspaceWrite, --json-schema carrying provider_response_json_schema, --print= attachment, and empty stdin
      And codex uses exec --json --ephemeral with --sandbox read-only in ReadOnly, --sandbox workspace-write in WorkspaceWrite, and stdin delivery

  Rule: Shared structured response schema and instruction rendering remain closed and deterministic

    @ACLI-07
    Scenario: provider_response_json_schema and render_job_prompt expose closed WorkflowNet definitions deterministically
      Given a DispatchedJob with EffectiveInput Context values and registered PatternId catalog names
      When provider_response_json_schema and render_job_prompt execute
      Then the exported JSON Schema has root type object, additionalProperties false, bounded outcome, context_delta, and PatternRef fields, and ExpansionDto InlineWorkflow referencing WorkflowNet in $defs alongside Pattern
      And render_job_prompt produces byte-identical text listing CapabilityId, Context values, PatternId names, and the JSON Schema

  Rule: StdProcessRunner executes portable local processes without unsafe code

    @ACLI-08
    Scenario: StdProcessRunner pipes stdin, captures stdout and stderr, and reports spawn errors
      Given a StdProcessRunner instance
      When StdProcessRunner executes a portable shell command echoing stdin, a failing command, and a nonexistent binary
      Then stdin bytes round-trip through stdout with exit code 0
      And non-zero exit codes and stderr bytes return intact in ProcessOutput
      And missing binaries return ProcessError::SpawnFailed

  Rule: ConcurrentCliWorkerPort dispatches and polls multiple CLI Jobs concurrently without blocking

    @ACLI-09
    Scenario: Coordinator executes two parallel CLI Jobs under Capacity 2 with non-blocking polling
      Given a parallel WorkflowNet with two ready atomic Transitions and a Coordinator with Capacity 2
      And a ConcurrentCliWorkerPort backed by a two-party barrier ProcessRunner that completes only when both Jobs execute concurrently
      When Coordinator ticks while both Jobs remain in flight
      Then Coordinator admits both Jobs as Running concurrently and returns TickOutcome::Blocked without blocking poll_report
      And after the barrier releases both Jobs complete and the Session returns Completed with both Context outputs

  Rule: ConcurrentCliWorkerPort terminates active subprocesses on cooperative cancellation

    @ACLI-10
    Scenario: Coordinator cancels one running CLI subprocess while a concurrent sibling Job succeeds
      Given a parallel WorkflowNet with two ready atomic Transitions and a Coordinator with Capacity 2
      And a ConcurrentCliWorkerPort backed by StdProcessRunner running one long-lived child process and one succeeding child process
      When Coordinator calls request_cancel on the long-lived Job while both Jobs are Running
      Then ConcurrentCliWorkerPort terminates the cancelled child process and emits CancelAcknowledged and Failed with FailureKind::Cancelled
      And Coordinator transitions the cancelled Job to JobPhase::Cancelled while the concurrent sibling Job finishes as Succeeded

  Rule: ConcurrentCliWorkerPort routes scoped transitions to per-task instructions, WorkingDir overrides, and synthetic outcomes

    @ACLI-11
    Scenario: Coordinator routes parallel tasks to isolated WorkingDir paths and resolves structural fork and join Transitions synthetically
      Given a fork-join WorkflowNet with structural fork and join Capabilities plus two parallel task Capabilities
      And a ConcurrentCliWorkerPort configured with a CapabilityTaskRouter mapping root TaskRouteKey triples for fork and join to SyntheticOutcome and each task to distinct instructions and WorkingDir paths
      When Coordinator drives the Session to Completed
      Then the structural fork and join Transitions finish without spawning any subprocess
      And each task subprocess receives its routed instructions and isolated WorkingDir

  Rule: CapabilityTaskRouter isolates root routes from child ScopeInstances and spliced Transitions

    @ACLI-12
    Scenario: Child ScopeInstance and spliced root Transitions cannot hijack root synthetic or WorkingDir routes
      Given a Coordinator with a CapabilityTaskRouter mapping a root fork TaskRouteKey to SyntheticOutcome and a root task TaskRouteKey to custom instructions and WorkingDir
      When a root task admits a composite child ScopeInstance Splice and a flat root Splice whose atomic Transitions reuse the root fork and task CapabilityIds
      Then CliWorkerPort and ConcurrentCliWorkerPort ignore the root synthetic and WorkingDir routes for both spliced Jobs
      And each spliced Job executes through the default CLI invocation without hijacking root routes

  Rule: CLI workers retain structured CliFailureDiagnostic details for failed Jobs

    @ACLI-13
    Scenario: CliWorkerPort and ConcurrentCliWorkerPort classify exit, provider, gateway, and validation failures
      Given CliWorkerPort and ConcurrentCliWorkerPort wired over scripted runners and spawners
      When Jobs fail due to non-zero process exit, spawn error, provider error, empty output, malformed output, missing assistant text, invalid response JSON, and cancellation
      Then failure_diagnostic returns the matching CliFailureClass, FailureKind, optional ProcessExit, and sanitized single-line summary for each failed Job

  Rule: CLI workers enforce bounded per-job wall-clock timeouts via ClockPort

    @ACLI-14
    Scenario: CliWorkerPort and ConcurrentCliWorkerPort terminate hung subprocesses at the configured wall-clock timeout
      Given CliWorkerPort and ConcurrentCliWorkerPort configured with a bounded CliTimeoutSecs deadline
      When a child process exceeds the configured wall-clock deadline without completing
      Then the worker terminates the subprocess process group and emits Failed with FailureKind::TimedOut
      And failure_diagnostic records CliFailureClass::TimedOut and releases in-flight capacity

  Rule: ResponseSchemaProfile aligns embedded schemas with provider flags

    @ACLI-15
    Scenario: CLI workers embed the JSON Schema enforced by each provider
      Given CliProviderConfig values for agy and codex
      When ResponseSchemaProfile renders Job instructions for each provider
      Then CliProviderKind::schema_profile selects Standard for agy
      And CliProviderKind::schema_profile selects OpenAiStrict for codex
      And agy workers embed the Standard schema matching --json-schema
      And codex workers embed OpenAiStrict matching --output-schema
      And OpenAiStrict requires nullable InputPort.guard unlike Standard

    @ACLI-16
    Scenario: Default StdProcessRunner strips secrets and keeps baseline
      Given a parent environment with secret keys and proxy variables
      When StdProcessRunner executes a child with default ChildEnvPolicy
      Then the child receives only minimal non-secret baseline variables
      And the child does not receive proxy, CA, or secret variables

    @ACLI-17
    Scenario: Operational ChildEnvPolicy forwards proxy and CA safely
      Given a parent environment with proxy URLs, CA paths, and secrets
      When StdProcessRunner runs a child with proxy and CA profiles
      Then the child receives proxy and CA bundle environment variables
      And the child does not receive undeclared secret variables
      And no forwarded value appears in Debug, Display, or errors

    @ACLI-18
    Scenario: Declared provider secrets stay isolated across providers
      Given a shared StdProcessRunner with proxy, CA, and provider secrets
      When codex declares OPENAI_API_KEY and agy declares zero secrets
      Then codex receives proxy, CA, CODEX_HOME, and OPENAI_API_KEY only
      And agy receives proxy and CA without CODEX_HOME or OPENAI_API_KEY
      And failure diagnostics never leak secret or proxy values

  Rule: Process outcomes carry StdinDeliveryState and ConfirmedTermination witnesses

    @ACLI-19
    Scenario: ProcessOutput records StdinDeliveryState and ProcessStopStatus carries ConfirmedTermination
      Given a StdProcessRunner and a validated PromptText payload
      When PromptText converts infallibly into CommandStdin and StdProcessRunner runs commands with empty stdin, consumed stdin, and early-exit broken-pipe stdin
      Then ProcessOutput records StdinDeliveryState as NotProvided, Delivered, and ChildExitedEarly respectively
      And ProcessStopStatus returns ConfirmedStopped carrying a sealed ConfirmedTermination witness only after process-group termination and reaping complete

  Rule: StdProcessRunner exposes injectable ProcessControlPort and ManagedChildPort seams

    @ACLI-20
    Scenario: Injectable ProcessControlPort exercises kill, permission, probe, reap, abort, and init-cleanup faults
      Given a StdProcessRunner constructed with ManualClock and an injectable ProcessControlPort returning ManagedChildPort handles
      When the ProcessControlPort injects transient and permanent kill errors, PermissionDenied zombie-only and live-member group kills, inconclusive and restricted-visibility group probes, reap-window failures, abort retry exhaustion, and stream setup init failures
      Then zombie-only PermissionDenied and restricted-visibility post-reap absence confirm termination with sealed ConfirmedTermination witnesses
      And live-member PermissionDenied, inconclusive probes, reap errors, abort exhaustion, and unconfirmed init-cleanup retain stop handles fail-closed without releasing capacity prematurely

  Rule: Termination witnesses and outputs report ContainmentTier honestly

    @ACLI-21
    Scenario: Delegated cgroup v2 proves FullContainment while fallback stays honest
      Given a StdProcessRunner with ProcessControlPort and CgroupV2Leaf over CgroupV2Fs
      When delegated cgroup.kill terminates a subtree and removes its leaf
      Then ConfirmedTermination records CgroupV2Empty, FullContainment, and Contained
      And ProcessOutput records FullContainment while ProcessGroupOnly never claims Contained

    @ACLI-22
    Scenario: Real Unix setsid escape leaves OsProcessControl in ProcessGroupOnly
      Given a StdProcessRunner backed by OsProcessControl without delegated cgroup v2
      When a Unix child spawns a same-group grandchild and a setsid grandchild
      Then handle.kill stops the same-group grandchild cleanly
      And ConfirmedTermination reports ProcessGroupOnly and UnverifiedProcessGroupOnly
      And the test stops the escaped grandchild through its PID file without leaks
