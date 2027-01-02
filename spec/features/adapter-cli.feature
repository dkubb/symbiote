Feature: Local CLI provider adapter for agy and codex
  The symbiote-adapter-cli crate drives local agy and codex binaries as
  WorkerPort providers behind an injectable process-runner seam with
  fail-closed Anti-Corruption Layer validation.

  Rule: Coordinator executes agy CLI Sessions with dynamic pattern-reference Splices

    @ACLI-01
    Scenario: Coordinator drives an agy CLI Session and admits a pattern-reference Splice to completion
      Given a Coordinator wired with an EventLogStore, PatternCatalog, a CLI WorkerPort for agy over an injectable process runner, RuntimeEnv, Scheduler policy, and ContextStore
      And a registered Pattern in PatternCatalog for dynamic expansion
      When the process runner returns an agy JSON receipt proposing a pattern-reference expansion followed by a completion receipt for the spliced Transition
      Then Coordinator admits the Splice under a strictly greater Revision and executes the spliced Pattern
      And every recorded process invocation runs agy with non-interactive sandbox and print flags
      And the final tick returns Completed with the accumulated Context

  Rule: Coordinator executes codex CLI Sessions with dynamic inline WorkflowNet Splices

    @ACLI-02
    Scenario: Coordinator drives a codex CLI Session and admits an inline WorkflowNet Splice to completion
      Given a Coordinator wired with a CLI WorkerPort for codex over an injectable process runner
      When the process runner returns a codex JSONL stream proposing a validated inline WorkflowNet followed by a completion JSONL stream
      Then Coordinator validates the inline WorkflowNet through the Anti-Corruption Layer and admits the Splice
      And every recorded process invocation runs codex exec with JSONL flags, --output-schema, and instruction text on stdin
      And the final tick returns Completed with the accumulated Context

  Rule: CLI WorkerPort fails malformed provider outputs closed with validation rejection

    @ACLI-03
    Scenario: Coordinator fails a Job with validation rejection when CLI output violates wire or domain rules
      Given a Coordinator wired with a CLI WorkerPort over an injectable process runner
      When the process runner returns malformed JSON, positional JSON arrays, duplicate JSON object keys, an out-of-range GuardTag, or an invalid inline WorkflowNet
      Then the CLI WorkerPort reports failure with validation rejection
      And Coordinator admits Job failure without mutating any downstream Place Marking or admitting a Splice

  Rule: CLI WorkerPort maps subprocess and provider operational errors to capability error

    @ACLI-04
    Scenario: Coordinator fails a Job with capability error on non-zero exit code, spawn failure, or provider error
      Given a Coordinator wired with a CLI WorkerPort over an injectable process runner
      When the process runner returns a non-zero exit code, a spawn failure, or a provider error event
      Then the CLI WorkerPort reports failure with capability error
      And Coordinator admits Job failure and frees the admission capacity unit

  Rule: Pre-execution cancellation avoids spawning local CLI subprocesses

    @ACLI-05
    Scenario: Coordinator cancels a dispatched Job before execution without invoking the process runner
      Given a Coordinator that submits and dispatches a Job to a CLI WorkerPort
      When Coordinator requests cancellation before the CLI WorkerPort executes the queued Job
      Then the CLI WorkerPort emits started, correlated cancel acknowledgement for a requested CancelSignal, and cancelled failure reports in monotonic per-job report sequence order while a fence-retired CancelSignal suppresses cancel acknowledgement
      And Coordinator transitions the Job to Cancelled
      And the process runner records zero process invocations

  Rule: CLI provider gateway builds PATH-resolved non-interactive process commands

    @ACLI-06
    Scenario: Command specification builder uses PATH-resolved binary names, sandbox modes, and safe instruction delivery
      Given default CLI provider configurations for agy and codex in read-only and workspace-write execution modes
      When command building formats instruction text starting with a leading hyphen
      Then agy uses --sandbox --output-format json with --mode plan in read-only mode, --mode auto in workspace-write mode, --json-schema carrying the provider response JSON Schema, --print= attachment, and empty stdin
      And codex uses exec --json --ephemeral with --sandbox read-only in read-only mode, --sandbox workspace-write in workspace-write mode, and stdin delivery
      And every option that Symbiote passes, and the listed other extra CLI arguments that set the sandbox, execution or approval mode, working directory, model, instructions, prompt, or output of either provider are refused with an error that says what Symbiote controls and names a setting to use instead if there is one
      And extra CLI arguments come after every argument that Symbiote passes, so that an option among them cannot take the instruction text as its value
      And command arguments and extra CLI arguments reject embedded NUL bytes at construction and JSON decoding without echoing argument contents
      And command arguments reject single entries exceeding the Linux per-argument ceiling (131,071 UTF-8 bytes plus trailing NUL) without echoing argument contents
      And agy accepts prompt payloads up to 131,063 bytes (131,072 bytes including --print= and trailing NUL) and rejects 131,064-byte prompts fail-closed before dispatch while codex preserves 131,072-byte prompts on stdin
      And bounded probe helpers require validated ProgramName and CommandArgs so NUL-bearing helper commands are unrepresentable

  Rule: Shared structured response schema and instruction rendering remain closed and deterministic

    @ACLI-07
    Scenario: Provider response JSON Schema and instruction rendering expose closed WorkflowNet definitions deterministically
      Given a dispatched Job with EffectiveInput Context values and registered PatternId catalog names
      When provider response JSON Schema generation and Job instruction rendering execute
      Then the exported JSON Schema has root type "object", "additionalProperties" false, bounded "outcome", "context_delta", and pattern-reference fields, and inline expansion referencing WorkflowNet in "$defs" alongside Pattern
      And Job instruction rendering produces byte-identical text listing CapabilityId, Context values, PatternId names, and the JSON Schema

  Rule: Standard process runner executes portable local processes without unsafe code

    @ACLI-08
    Scenario: Standard process runner pipes stdin, captures stdout and stderr, and reports spawn errors
      Given a standard process runner
      When the process runner executes a portable shell command echoing stdin, a failing command, and a nonexistent binary
      Then stdin bytes round-trip through stdout with exit code 0
      And non-zero exit codes and stderr bytes return intact in the process output
      And missing binaries return a spawn failure

  Rule: Concurrent CLI WorkerPort dispatches and polls multiple CLI Jobs concurrently without blocking

    @ACLI-09
    Scenario: Coordinator executes two parallel CLI Jobs under capacity 2 with non-blocking polling
      Given a parallel WorkflowNet with two ready atomic Transitions and a Coordinator with capacity 2
      And a concurrent CLI WorkerPort backed by a two-party barrier process runner that completes only when both Jobs execute concurrently
      When Coordinator ticks while both Jobs remain in flight
      Then Coordinator admits both Jobs as Running concurrently and returns Blocked without blocking worker polling
      And after the barrier releases both Jobs complete and the Session returns Completed with both Context outputs

  Rule: Concurrent CLI WorkerPort terminates active subprocesses on cooperative cancellation

    @ACLI-10
    Scenario: Coordinator cancels one running CLI subprocess while a concurrent sibling Job succeeds
      Given a parallel WorkflowNet with two ready atomic Transitions and a Coordinator with capacity 2
      And a concurrent CLI WorkerPort backed by a standard process runner running one long-lived child process and one succeeding child process
      When Coordinator requests cancellation on the long-lived Job while both Jobs are Running
      Then the concurrent CLI WorkerPort terminates the cancelled child process and emits cancel acknowledgement and cancelled failure reports
      And Coordinator transitions the cancelled Job to Cancelled while the concurrent sibling Job finishes as Succeeded

  Rule: Concurrent CLI WorkerPort routes scoped Transitions to per-task instructions, working directory overrides, and synthetic outcomes

    @ACLI-11
    Scenario: Coordinator routes parallel tasks to isolated working directory paths and resolves structural fork and join Transitions synthetically
      Given a fork-join WorkflowNet with structural fork and join Capabilities plus two parallel task Capabilities
      And a concurrent CLI WorkerPort configured with a capability task router mapping root fork and join route keys to synthetic outcomes and each task to distinct instructions and working directory paths
      When Coordinator drives the Session to Completed
      Then the structural fork and join Transitions finish without spawning any subprocess
      And each task subprocess receives its routed instructions and isolated working directory

  Rule: Capability task router isolates root routes from child ScopeInstances and spliced Transitions

    @ACLI-12
    Scenario: Child ScopeInstance and spliced root Transitions cannot hijack root synthetic or working directory routes
      Given a Coordinator with a capability task router mapping a root fork route key to a synthetic outcome and a root task route key to custom instructions and a working directory
      When a root task admits a composite child ScopeInstance Splice and a flat root Splice whose atomic Transitions reuse the root fork and task CapabilityIds
      Then sequential and concurrent CLI WorkerPorts ignore the root synthetic and working directory routes for both spliced Jobs
      And each spliced Job executes through the default CLI invocation without hijacking root routes

  Rule: CLI workers retain structured failure diagnostics for failed Jobs

    @ACLI-13
    Scenario: Sequential and concurrent CLI WorkerPorts classify exit, provider, gateway, and validation failures
      Given sequential and concurrent CLI WorkerPorts wired over injectable process runners and spawners
      When Jobs fail due to non-zero process exit, spawn error, provider error, empty output, malformed output, missing assistant text, invalid response JSON, and cancellation
      Then failure diagnostic lookup returns the matching failure class, failure kind, optional process exit code, and sanitized single-line summary for each failed Job

  Rule: CLI workers enforce bounded per-job wall-clock timeouts via an injectable clock

    @ACLI-14
    Scenario: Sequential and concurrent CLI WorkerPorts terminate hung subprocesses at the configured wall-clock timeout
      Given sequential and concurrent CLI WorkerPorts configured with a bounded timeout deadline
      When a child process exceeds the configured wall-clock deadline without completing
      Then the worker terminates the subprocess process group and emits failure with timed-out kind
      And failure diagnostic lookup records a timed-out failure class and releases in-flight capacity

  Rule: Response schema profile aligns embedded schemas with provider flags

    @ACLI-15
    Scenario: CLI workers embed the JSON Schema enforced by each provider
      Given CLI provider configurations for agy and codex
      When Job instructions render for each provider
      Then agy selects the standard schema profile
      And codex selects the OpenAI-strict schema profile
      And agy workers embed the standard schema matching --json-schema
      And codex workers embed the OpenAI-strict schema matching --output-schema
      And the OpenAI-strict schema requires a nullable "guard" property on input ports unlike the standard schema

    @ACLI-16 @DST
    Scenario: Default process runner strips secrets and keeps baseline
      Given a parent environment with secret keys and proxy variables
      When the standard process runner executes a child with default ChildEnvPolicy
      Then the child receives only minimal non-secret baseline variables
      And the child does not receive proxy, CA, or secret variables

    @ACLI-17 @DST
    Scenario: Operational ChildEnvPolicy forwards proxy and CA safely
      Given a parent environment with proxy URLs, CA paths, and secrets
      When the standard process runner runs a child with proxy and CA profiles
      Then the child receives proxy and CA bundle environment variables
      And the child does not receive undeclared secret variables
      And no forwarded value appears in debug formatting, display formatting, or errors

    @ACLI-18 @DST
    Scenario: Declared provider secrets stay isolated across providers
      Given a shared standard process runner with proxy, CA, and provider secrets
      When codex declares an OpenAI API key secret and agy declares zero secrets
      Then codex receives proxy, CA, its codex home directory variable, and its declared OpenAI API key only
      And agy receives proxy and CA without the codex home directory variable or OpenAI API key
      And failure diagnostics never leak secret or proxy values

  Rule: Process outcomes carry StdinDeliveryState and ConfirmedTermination witnesses

    @ACLI-19
    Scenario: Process output records StdinDeliveryState and stop status carries ConfirmedTermination
      Given a standard process runner and validated instruction text
      When the instruction text converts infallibly into command stdin and the process runner executes commands with empty stdin, consumed stdin, unread stdin, and early-exit broken-pipe stdin
      Then the process output records StdinDeliveryState as NotProvided, Delivered, and ChildExitedEarly respectively without hanging stdin writer threads when a child leaves stdin unread
      And process output is returned only once the complete stdout and stderr streams finish draining rather than returning partial output after a grace period
      And process stop status returns confirmed termination carrying a sealed ConfirmedTermination witness only after process-group termination and reaping complete, preserving finished child outputs when cancellation or kill arrives after completion

  Rule: Standard process runner exposes injectable ProcessControlPort and ManagedChildPort seams

    @ACLI-20
    Scenario: Injectable ProcessControlPort exercises kill, permission, probe, reap, abort, and init-cleanup faults
      Given a standard process runner constructed with an injectable clock and an injectable ProcessControlPort returning ManagedChildPort handles
      When the ProcessControlPort injects transient and permanent kill errors, permission-denied zombie-only and exiting-member and live-member group kills, clock or control panics, inconclusive and restricted-visibility group probes, reap-window failures, abort retry exhaustion, and stream setup init failures
      Then zombie-only or exiting-member permission-denied and restricted-visibility post-reap absence confirm termination with sealed ConfirmedTermination witnesses while panicking clock or control paths still kill and reap the child
      And live-member permission-denied, inconclusive probes, reap errors, abort exhaustion, unconfirmed init-cleanup, and lost threaded runs retain stop handles fail-closed, keep temporary schema files alive until stop is confirmed, route abandoned handles into the panic-isolated exponential-backoff orphan pool with bounded admission limits, and never release capacity prematurely
      And after the last stop attempt the concurrent worker exposes the stop reason, a safe summary of the last error and whether the leader exited on its own

  Rule: Termination witnesses and outputs report ContainmentTier honestly

    @ACLI-21
    Scenario: Pre-exec delegated cgroup v2 proves FullContainment while fallback stays honest
      Given a standard process runner with ProcessControlPort and a pre-exec delegated cgroup v2 leaf
      When delegated cgroup.kill terminates a subtree and removes its leaf
      Then ConfirmedTermination records cgroup-v2-empty evidence, FullContainment, and Contained SessionEscapeStatus
      And process output records FullContainment while ProcessGroupOnly never claims Contained

    @ACLI-22
    Scenario: Real Unix setsid escape leaves OS process control in ProcessGroupOnly
      Given a standard process runner backed by OS process control without delegated cgroup v2
      When a Unix child spawns a same-group grandchild and a setsid grandchild
      Then child termination stops the same-group grandchild cleanly
      And Linux pre-exec delegated cgroup v2 launchers enforce full subtree containment when verified while non-delegated or non-Linux hosts report ProcessGroupOnly and UnverifiedProcessGroupOnly SessionEscapeStatus
      And the test stops the escaped grandchild through its PID file without leaks

    @ACLI-23
    Scenario: Post-spawn cgroup attachment race stays ProcessGroupOnly and never claims FullContainment
      Given a standard process runner with ProcessControlPort whose child is migrated into a cgroup v2 leaf via post-spawn CgroupAttachmentTiming after spawning
      When the child forks a setsid descendant during the spawn-to-attach window before post-spawn attachment completes
      Then delegated cgroup.kill terminates attached members and cleans up the leaf directory
      And ConfirmedTermination reports ProcessGroupOnly and never claims FullContainment or Contained SessionEscapeStatus

  Rule: Concurrent CLI workers enforce liveness inactivity timeouts and closed shared Rust build-cache injection

    @ACLI-24
    Scenario: Active workers continue up to the hard timeout while stalled workers fail with liveness_timed_out and shared build cache injects only closed non-secret variables
      Given a ConcurrentCliWorkerPort configured with a hard CliTimeoutSecs, a shorter LivenessTimeoutSecs, and a SharedBuildCacheMode
      When a worker makes periodic output or heartbeat progress past the liveness threshold without exceeding the hard timeout
      Then the active worker completes cleanly and records non-zero observed telemetry
      When a second worker remains silent past the liveness threshold before the hard timeout
      Then the stalled worker is terminated cleanly and reports Failed with TimedOut and CliFailureClass LivenessTimedOut
      And child commands constructed with SharedTargetDir or Sccache inject only the shared target-directory or compiler-wrapper environment variable without weakening secret isolation

  Rule: Linux process-group scans pass over reaped processes while failing closed on malformed process files

    @ACLI-25
    Scenario: Linux process-group scan passes over processes reaped between open and read without masking malformed process files
      Given a Linux process tree with an unrestricted proc filesystem containing a zombie process-group leader alongside another process
      When the other process is reaped after its stat file opens so its process group reads as -1, or a group member is reaped after its status file opens so its thread count reads as 0
      Then the process-group stop scan passes over the reaped process and confirms that no live members remain
      And genuinely malformed stat or status files still fail the process-group scan closed with an error

  Rule: Finished process answers survive slow-exiting descendants without counting as inactivity

    @ACLI-26
    Scenario: Standard process runner and concurrent CLI worker keep a finished answer while confirming a slow descendant stops
      Given a standard process runner and a concurrent CLI worker configured with a wall-clock timeout and a shorter liveness timeout
      When a child leader exits normally with its whole answer read while a killed descendant remains live across multiple termination confirmation polls within the bounded retry limit and wall-clock deadline
      Then polling continues confirming process-group termination without releasing output early and without counting the post-exit wait as worker inactivity
      And once process-group termination is confirmed, both synchronous executions and concurrent worker polls return the finished answer intact
      And if live process-group members remain past the bounded retry limit, execution fails closed with unconfirmed termination without releasing output
      And if the wall-clock deadline expires while confirming process-group termination, execution still fails as timed out

  Rule: CLI workers quote control characters and multiline entries in operator steering guidance across providers

    @ACLI-27
    Scenario: Steering guidance with embedded NUL bytes or line breaks renders quoted and uniformly across agy and codex
      Given CLI worker ports configured for agy and codex
      When a job dispatches with single-line plain steering guidance, multiline steering guidance, and steering guidance containing an embedded NUL byte and an escape byte
      Then single-line plain steering guidance renders verbatim without quoting for both providers
      And multiline or control-bearing steering guidance renders losslessly quoted on one line without raw NUL bytes for both providers
      And steering guidance lists containing a raw NUL byte stay distinct from literal backslash-zero, plain quoted-prefix, and multiline lookalike entries

  Rule: An interruption stops a program without cancelling its Job

    @ACLI-28
    Scenario: Only a confirmed stop of a read-only worker supplies retry evidence
      Given a CLI worker receives an interruption without a cancellation request
      When the stop is unconfirmed
      Then the worker keeps the handle and reports no result
      When the stop is confirmed
      Then a complete valid answer counts, including a final answer of not done
      And otherwise the worker reports the Job in doubt without a failure or cancellation acknowledgement
      And only for a read-only program it immediately follows that report with retry evidence for the Job
      And this includes a read-only Job refused before the program started
      But a failure sym observed before the signal, a reached deadline or a cancellation request still applies
      And a failure first discovered while stopping the program leaves the Job in doubt
