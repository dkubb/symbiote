Feature: Symbiote composition root and CLI/session policy binary
  The apps/symbiote package composes symbiote-runtime, symbiote-sim,
  symbiote-atlas, symbiote-plan, symbiote-adapter-cli, and symbiote-adapter-llm
  into the CLI binary with fail-closed argument parsing, plan-runner budget and
  publication policy, offline operator reconciliation, and read-only session
  inspection.

  Rule: The demo subcommand executes the clean hierarchical Splice simulation

    @APP-01
    Scenario: Clean demo emits human-readable metrics, scope rollup, and canonical Context
      Given the sym CLI invoked with the demo subcommand and default options
      When the CLI runs the hierarchical Splice demo with seed 1 and zero faults
      Then the output reports seed 1, two admitted Splices, zero crashes recovered, and twelve passed replay-confluence trials
      And the output displays hierarchical scope rollup lines for both root and child ScopeInstances
      And the output lists the exact canonical Context sequence at root exit

  Rule: The demo subcommand supports chaos injection and JSON output

    @APP-02
    Scenario: Chaos JSON demo emits structured metrics, scope rollup, and canonical Context
      Given the sym CLI invoked with demo --seed 7 --chaos --json
      When the CLI runs the hierarchical Splice demo under chaos faults
      Then the output decodes as valid JSON containing "seed", "ticks", "accepted_events", "rejected_events", "splices_admitted", "retries_executed", "crashes_recovered", and "confluence_trials_passed"
      And the "scope_rollup" array lists both Returned and Drained ScopeInstances with zero open Jobs
      And the "final_context" array equals the exact canonical Context sequence

  Rule: The dst subcommand executes a multi-seed chaos sweep with zero oracle failures

    @APP-03
    Scenario: Multi-seed chaos sweep verifies replay confluence across all seeds in text and JSON
      Given the sym CLI invoked with dst --start-seed 1 --seeds 5 in text and JSON modes
      When the CLI runs the multi-seed chaos sweep
      Then both outputs report five executed seeds, zero "oracle_failures", and ten total admitted Splices
      And the JSON "reports" array contains one complete report per seed

  Rule: The schema subcommand emits the structured provider response JSON Schema

    @APP-04
    Scenario: Schema output provides pretty JSON for structured-output provider integration
      Given the sym CLI invoked with the schema subcommand
      When the CLI formats the provider response JSON Schema
      Then the output decodes as a pretty-printed JSON object schema with root type "object"
      And the schema exposes "outcome", "context_delta", "expansion", and WorkflowNet definitions

  Rule: The run subcommand wires agy and codex through CLI workers and starter PatternCatalog

    @APP-05
    Scenario: Injectable process runner executes agy and codex Sessions with dynamic pattern-reference Splices
      Given run invocations for agy and codex with a valid goal and pre-registered remediation and fan-out-implement Patterns
      When the CLI drives Coordinator through Plan, a spliced pattern-reference Transition, and Verify over an ordered CLI WorkerPort backed by an injectable process runner
      Then Coordinator admits the dynamic pattern-reference Splice under a strictly greater Revision
      And both providers enforce monotonic per-job report ordering and complete with the accumulated Context and Returned, Drained root scope rollup

  Rule: The run subcommand wires openresponses with environment-resolved credentials

    @APP-06
    Scenario: Injectable HTTP and curl transports execute openresponses Sessions without exposing secrets
      Given a run invocation for openresponses with its base URL, model, and API key environment variables
      When the CLI drives Coordinator over an ordered HTTP WorkerPort backed by an injectable HTTP transport and curl HTTP transport
      Then the Session enforces monotonic per-job report ordering and completes with the accumulated Context and Returned, Drained root scope rollup
      And the bearer credential never appears in CLI flags, curl argv, or rendered output

  Rule: CLI argument parsing fails closed on invalid or secret flags

    @APP-07
    Scenario: Invalid subcommands, out-of-bounds values, secret CLI flags, and mismatched provider flags fail closed
      Given malformed CLI argument vectors containing missing subcommands, unknown flags, zero seeds, secret flags, or base-url on a CLI provider
      When CLI argument parsing validates each invocation
      Then argument parsing returns the matching typed CLI parse error without starting any Session

  Rule: The compiled sym binary executes CLI subcommands end-to-end

    @APP-08
    Scenario: Live sym executable completes demo, chaos JSON demo, dst, schema, help, and version with distinct exit codes
      Given the compiled sym executable binary
      When the test process runs demo, demo --chaos --json, dst --seeds 3, schema, --help, --version, an unknown flag, a non-UTF-8 secret flag, and status on a missing directory
      Then valid subcommands, --help, and --version exit with code 0 and emit valid output
      And CLI usage, unknown flag, and secret flag errors exit with code 2 while permanent errors exit with code 1, resumable budget stops exit with code 3, and in-doubt halts exit with code 4

  Rule: Session execution polls through Blocked ticks until completion, terminal halt, or tick budget exhaustion

    @APP-09
    Scenario: Asynchronous WorkerPort with empty polls completes or fails closed on tick budget, Stuck, or Idle
      Given an asynchronous WorkerPort that returns empty poll results while a Job is Running
      When Session execution ticks Coordinator through Blocked outcomes
      Then the Session completes with the accumulated Context and Returned, Drained root scope rollup once the Job succeeds
      And a WorkerPort that remains Blocked past the tick budget fails with tick-budget exhaustion
      And unmatched guarded Tokens or quiescent failure fail with a Session halt classified as Stuck or Idle

  Rule: Completed Sessions join every root exit Token Context in canonical order

    @APP-10
    Scenario: Multi-exit inline fork joins both branch Contexts into Session summary without dropping Tokens
      Given a WorkerPort whose Verify Job proposes an inline fork with two parallel branches emitting distinct Contexts directly to exit
      When Session execution runs the Session to Completed
      Then the Session summary final Context joins both root exit Token Contexts in canonical order with the shared prefix preserved once

  Rule: The run-plan subcommand compiles plan.yaml in dry-run mode without spawning workers

    @APP-11
    Scenario: Dry-run compiles live plan.yaml and emits validated TaskBinding summaries in text and JSON
      Given the workspace plan.yaml file passed to sym run-plan --dry-run
      When the CLI and compiled sym executable compile the filtered TaskGraph into a CompiledPlan
      Then both text and JSON outputs report the compiled WorkflowNet counts and ordered TaskBinding entries
      And zero child processes are spawned and zero Session state files are created

  Rule: The run-plan and status subcommands execute concurrent plans, resume across restarts, and inspect live state

    @APP-12
    Scenario: Diamond TaskGraph runs concurrently via concurrent CLI workers, recovers with --resume, and reports status read-only
      Given a diamond plan.yaml with two parallel PlanTasks joining into a downstream PlanTask and a durable state directory
      When plan execution drives concurrent CLI workers with synthetic PlanFork routing, interrupts mid-plan, and resumes with --resume
      Then the parallel PlanTasks execute concurrently, synthetic PlanFork spawns zero subprocesses, and live NDJSON Fact lines record every transition
      And sym status inspects the durable state directory read-only in text and JSON with SessionId, disposition, scope rollup, per-Job summaries, and final Context

  Rule: Local CLI workers default to read-only sandbox mode with explicit workspace-write opt-in

    @APP-13
    Scenario: --worker-mode forwards workspace-write sandbox flags, persists mode in plan_bindings.json, and fails closed on mismatched resume or openresponses
      Given run and run-plan invocations with explicit --worker-mode workspace-write and a durable state directory
      When plan execution runs agy in workspace-write mode, interrupts, and resumes with mismatched then matched --worker-mode
      Then run --provider openresponses --worker-mode fails closed as an unsupported flag for the provider
      And agy subprocess invocations include --sandbox --output-format json --mode auto while plan_bindings.json persists "worker_mode"
      And resuming with a mismatched --worker-mode fails closed while resuming with the persisted mode completes the Session

  Rule: Compiled TaskBinding lookups in run-plan require the root ScopeInstance and matching CapabilityId

    @APP-14
    Scenario: Resuming a crashed spliced child ScopeInstance Job fails closed without forging RetrySafetyEvidence
      Given a diamond plan.yaml with a root PlanFork Transition at TransitionId 1 and a PlanTask Transition at TransitionId 2
      When a PlanTask admits a composite inline WorkflowNet Splice whose child ScopeInstance interrupts an external Job at TransitionId 1 or 2 and resumes with --resume
      Then Job-created NDJSON emits null "step_kind" and "task_id" fields for child ScopeInstance Jobs
      And --resume halts fail-closed with in-doubt Jobs carrying their ScopeInstanceId without forging RetrySafetyEvidence or spawning subprocesses

  Rule: Live run-plan NDJSON progress surfaces structured Job-failed diagnostics

    @APP-15
    Scenario: Live run-plan stderr NDJSON reports failure class, diagnostic summary, and exit code on Job failure
      Given a plan.yaml executed through plan execution with a failing CLI subprocess
      When a PlanTask fails with a non-zero exit code or schema validation rejection
      Then the live "job_failed" NDJSON line includes "reason", "failure_class", "diagnostic", and "exit_code"
      And operators can identify the exact failure cause without inspecting raw EventLog files

  Rule: The reconcile subcommand unstrands in-doubt Sessions with explicit operator evidence

    @APP-16
    Scenario: Reconciling a mid-flight budget-interrupted Session with torn log tail unstrands InDoubt Jobs and resumes cleanly
      Given a durable run-plan Session interrupted mid-flight so --resume halts with in-doubt Jobs and status reports "in_doubt"
      When a crash also leaves an incomplete trailing line in event_log.jsonl and the operator runs sym reconcile --state-dir <DIR> --all --evidence <REASON>
      Then sym reconcile auto-truncates the torn trailing line, records explicit RetrySafetyEvidence, and queues replacement Jobs
      And sym reconcile scopes RetrySafetyEvidence headroom to the current doubt episode so reconciling a second doubt succeeds even after an earlier doubt exhausted its 16-record budget
      And sym status transitions from "in_doubt" to "active" and run-plan --resume completes the Session to Completed

  Rule: The run-plan subcommand supports opt-in starter PatternCatalog dynamic Splice expansion

    @APP-17
    Scenario: run-plan --catalog starter admits pattern-reference dynamic Splices, persists catalog mode, and rejects workspace-write conflicts
      Given a single-task plan.yaml and sym run-plan configured with --catalog starter
      When the PlanTask worker proposes pattern-reference remediation version 1 in fresh non-persistent and durable --state-dir runs
      Then concurrent CLI workers advertise the starter catalog patterns and Coordinator admits the dynamic Splice and completes the remediation child Job
      And plan_bindings.json persists catalog=starter so --resume with mismatched --catalog none fails closed while --resume with --catalog starter completes
      And combining --catalog starter with --worker-mode workspace-write fails closed before execution

  Rule: The apps/symbiote package installs symbiote as an alias for sym

    @APP-18
    Scenario: Compiled symbiote binary alias matches sym CLI behavior
      Given the compiled sym and symbiote executable binaries
      When both binaries execute --version, --help, schema, and unknown flags
      Then symbiote exits with code 0 on valid subcommands and reports sym
      And symbiote emits identical schema JSON output to sym
      And symbiote exits with code 2 on unknown flags and secret flags

  Rule: Durable run-plan budget stops drain in-flight Jobs before returning resumable exit code 3

    @APP-19
    Scenario: Mid-flight budget exhaustion drains healthy in-flight Jobs to resumable exit code 3 and halts hung workers with exit code 4
      Given a parallel plan.yaml running with --capacity 4 and a durable --state-dir
      When --max-ticks expires while multiple Tasks are in flight with healthy workers
      Then run-plan stops submitting new Jobs, drains the in-flight Jobs in DrainOnly TickMode, and exits with code 3 while sym status reports "active"
      And plain run-plan --resume completes with code 0 with every Task dispatched exactly once
      And when a single-Task Session finishes during drain, run-plan returns Completed with code 0
      And when a Task waits for another try at the tick limit or at the end of the drain, run-plan exits with code 3 and --resume makes the next try
      And when an in-flight worker hangs past the bounded quiesce limit, run-plan never returns code 3 and halts honestly with in-doubt Jobs and code 4

  Rule: Durable run-plan persists Scheduler capacity and status evaluates disposition with it

    @APP-20
    Scenario: sym status uses persisted plan_bindings.json capacity to distinguish active from in-doubt
      Given a durable run-plan Session with three parallel Tasks where two Jobs are InDoubt and one Job is Created
      When plan_bindings.json persists capacity 3
      Then sym status reports disposition "active" because plain --resume can still submit the Created Job
      And when plan_bindings.json persists capacity 2 or omits capacity in a legacy file, sym status reports disposition "in_doubt"

  Rule: sym status reports corrupt instead of active when persisted Context records are missing or corrupt

    @APP-21
    Scenario: Deleted, truncated, or torn contexts.jsonl cutting off referenced ContextIds reports disposition corrupt
      Given a durable run-plan Session with accepted Facts referencing persisted ContextIds
      When contexts.jsonl is deleted, truncated past a referenced ContextId, or ends with a torn trailing line cutting off a referenced ContextId
      Then sym status reports disposition "corrupt" and "context_status" "unavailable" instead of "active"
      And deleted contexts.jsonl reports "context_log_tail_health" "missing" instead of "clean"

  Rule: run-plan injects ClockPort, TempIdPort, and DrainWaitPort from the CLI composition root for deterministic timing, temp naming, and drain waits

    @APP-22
    Scenario: Plan execution drives per-job timeouts, durable deadline recovery, in-process crash-reconcile cycles, temporary file allocation, and drain waits with injectable virtual ports
      Given a plan.yaml executed through plan execution or CLI command dispatch with injectable ClockPort, TempIdPort, and DrainWaitPort seams and zero real-time sleeps
      When a hanging Job advances virtual time past its per-job timeout ceiling, hits a durable tick budget requiring worker draining, or suffers a simulated mid-flight crash followed by sym status, sym reconcile, and run-plan --resume
      Then concurrent CLI workers enforce timeouts without firing early, route blocked-poll and worker-drain pauses through DrainWaitPort, and allocate durable log, plan_bindings.json, artifact, and schema temporary files solely through TempIdPort
      And when a durable Session halts mid-flight with a persisted Job-submitted "deadline_epoch_ms" and resumes with virtual time advanced past that durable deadline, run-plan marks the orphaned Job InDoubt fail-closed while preserving its durable "deadline_epoch_ms" and completes to the exact declared Context after reconciliation

  Rule: Durable plan_bindings.json carries an explicit FormatVersion discriminator across run-plan, status, and reconcile

    @APP-23
    Scenario: Durable plan_bindings.json writes FormatVersion 3, loads legacy version 0 through 2 golden fixtures, and fails closed on unsupported future versions
      Given checked-in golden fixtures for legacy version 0, version 1, version 2, current version 3, and unsupported future versions of plan_bindings.json alongside a durable Session directory
      When run-plan persists plan_bindings.json and run-plan --resume, sym status, and sym reconcile inspect each fixture
      Then newly persisted plan_bindings.json always writes FormatVersion 3
      And legacy version 0, version 1, version 2, and current version 3 golden fixtures resume, inspect, and reconcile cleanly
      And unsupported future versions and malformed FormatVersion values fail closed across run-plan --resume, sym status, and sym reconcile without silently downgrading

  Rule: Durable run-plan persists ProducerDescriptor and prompt artifacts and sym status resolves them read-only

    @APP-24
    Scenario: Durable run-plan stores standing instruction, rendered prompt, and ProducerDescriptor blobs through ArtifactStore and sym status resolves provider, ModelName, instruction digest, and prompt digest
      Given a durable run-plan Session with a pinned provider and ModelName
      When run-plan executes the PlanTask through durable Session persistence
      Then the persisted event log records a content-addressed producer descriptor digest on Job submission
      And durable ArtifactStore persists the standing instruction bytes, rendered prompt bytes, and canonical ProducerDescriptor payload under the session artifacts directory
      And sym status resolves the ProducerDescriptor read-only and reports provider, ModelName, instruction digest, prompt digest, and producer descriptor digest in both text and JSON output

  Rule: sym status reports missing or corrupted ProducerDescriptor integrity cleanly and fails closed on future versions

    @APP-25
    Scenario: Deleted, corrupted, or future-version ProducerDescriptor artifacts are reported accurately by sym status
      Given a completed durable run-plan Session whose Job submission references a persisted ProducerDescriptor digest
      When the persisted artifact file is deleted from the session artifacts directory
      Then sym status reports that Job with unavailable producer status "durably_missing" and preserves the referenced digest
      When the persisted artifact file is overwritten with bytes whose digest mismatches the recorded digest
      Then sym status reports that Job with unavailable producer status "invalid"
      When the persisted artifact is replaced by an unsupported future FormatVersion payload whose digest matches the Job submission
      Then sym status and run-plan --resume both fail closed with an unsupported FormatVersion error

  Rule: Machine-readable CLI JSON and run-plan NDJSON outputs carry explicit format version 1

    @APP-26
    Scenario: sym status JSON, run-plan NDJSON, and other CLI JSON outputs emit format_version 1 matching checked-in golden fixtures
      Given a durable run-plan Session and checked-in version 1 golden fixtures for sym status JSON and run-plan NDJSON
      When run-plan executes a PlanTask emitting live NDJSON progress and sym status inspects the Session in JSON mode
      Then sym status JSON output and every run-plan NDJSON event line emit "format_version" 1
      And sym status JSON output matches the checked-in version 1 status golden fixture schema and canonical snapshot
      And every run-plan NDJSON event variant matches the checked-in version 1 NDJSON golden fixture schema and canonical snapshot
      And demo, dst, run, run-plan, and reconcile JSON outputs each emit "format_version" 1 while schema output remains an unversioned JSON Schema document

  Rule: Concurrent writable run-plan Tasks require exclusive resolved working directories

    @APP-27
    Scenario: Writable plan admission rejects concurrent Tasks sharing a working directory while preserving read-only and dependency-ordered sharing
      Given a plan.yaml containing concurrent Tasks with overlapping resolved working directories alongside dependency-ordered and isolated-worktree variants
      When plan admission validates the compiled plan under workspace-write and read-only worker modes across capacity 1 and capacity 2
      Then workspace-write with capacity 2 fails closed with a configuration error naming the colliding Tasks and working directory
      And read-only with capacity 2, workspace-write with capacity 1, dependency-ordered Tasks sharing a directory, and concurrent Tasks with distinct worktrees are admitted cleanly

  Rule: Plain --resume inherits persisted capacity and budget stops require all Jobs in doubt to be recoverable for exit code 3

    @APP-28
    Scenario: Plain --resume restores persisted capacity, rejects exit code 3 for Jobs that need reconciliation, and agrees with status on synthetic recovery and damaged bindings
      Given a durable run-plan Session started with explicit capacity 3 and a parallel TaskGraph alongside a Session interrupted on a synthetic PlanFork Job
      When two external Jobs become InDoubt without retry evidence while one Job remains Created and plain run-plan --resume runs without --capacity
      Then plain run-plan --resume restores persisted capacity 3, submits the Created Job in agreement with sym status "active", and exits with code 4 instead of resumable code 3 because unowned external InDoubt Jobs remain
      And with a free place, run-plan waits for another try of a failed Task and exits with code 4 only when no more work can proceed
      And resuming with an explicit mismatched --capacity fails closed without mutating the state directory
      And sym status reports "active" for a non-cancelled InDoubt synthetic PlanFork Job that plain run-plan --resume retries automatically
      And corrupt, truncated, deleted, or versioned bindings omitting capacity fail closed across sym status, sym reconcile, and run-plan --resume without appending Facts
      And a state directory with an empty event log and no plan_bindings.json, left by a run stopped before SessionStarted, still reports disposition "not_started"

  Rule: sym status validates artifacts directory health and referenced leaf instruction and prompt artifact integrity

    @APP-29
    Scenario: sym status fails closed on unhealthy artifacts directories and reports corrupt disposition when referenced instruction or prompt leaf artifacts are missing or tampered
      Given a durable run-plan Session with a persisted ProducerDescriptor referencing instruction and prompt leaf artifacts and a pending second PlanTask
      When the referenced ProducerDescriptor, instruction leaf artifact, or prompt leaf artifact is deleted or overwritten with mismatched bytes
      Then sym status reports that Job with unavailable producer status instead of resolved provenance and classifies the Session disposition as "corrupt" instead of "active"
      And run-plan --resume refuses the same Session before submitting Jobs or appending Facts, and leaves the state directory byte-for-byte unchanged
      And unreferenced or temporary artifact files left by a crash before the second PlanTask was submitted change neither the "active" disposition nor the ability of run-plan --resume to complete the Session
      When the Session artifacts directory is replaced by a regular file or made unreadable
      Then both sym status and run-plan --resume fail closed with a runtime store error

  Rule: sym status fails closed immediately when POSIX FIFOs replace durable Session state files

    @APP-30
    Scenario: sym status rejects POSIX FIFOs planted at artifact, plan bindings, event log, and context log paths without blocking
      Given a durable run-plan Session with persisted event log, context log, plan bindings, and producer artifact files
      When a POSIX FIFO is planted at each of the four state paths (artifact digest, plan bindings, event log, and context log) in turn
      Then sym status returns fail-closed immediately within bounded time on every path without hanging
      And a FIFO at the event log or plan bindings fails closed with an error while a FIFO at the context log or a referenced artifact reports corrupt disposition

  Rule: Durable plan_bindings.json enforces typed run configuration parity across run-plan --resume, sym status, and sym reconcile

    @APP-31
    Scenario: Typed persisted run configuration refuses mismatched resume flags without mutating state, rejects invalid persisted fields across all readers, and restores persisted capacity on plain --resume
      Given a durable run-plan Session started with pinned provider, ModelName, worker mode, catalog, and capacity 3 that pauses at a resumable tick budget
      When run-plan --resume is invoked with mismatched provider, ModelName, worker mode, catalog, filter, or explicit capacity
      Then every mismatched resume invocation fails closed with a typed configuration error and leaves the state directory unchanged
      When plan_bindings.json is tampered with an unsupported provider, invalid ModelName, empty base directory, or out-of-range capacity
      Then run-plan --resume, sym status, and sym reconcile all fail closed without accepting invalid configuration fields
      When plain run-plan --resume executes without an explicit capacity flag against the intact state directory
      Then run-plan --resume restores persisted capacity 3 and completes the Session to Completed

  Rule: run-plan --resume and sym status share one read-only session pre-validation pass over persisted logs and Contexts

    @APP-32
    Scenario: Deleted, truncated, torn, corrupt, or non-monotonic contexts.jsonl reports corrupt in sym status and refuses run-plan --resume without mutating state
      Given a durable run-plan Session paused after one succeeded PlanTask with a second pending PlanTask
      When contexts.jsonl is deleted, truncated, torn at a referenced ContextId, corrupted with malformed JSON, or altered to a non-monotonic output Context
      Then sym status classifies the Session disposition as "corrupt" with "context_status" "unavailable"
      And run-plan --resume fails closed before opening writable logs and leaves the state directory byte-for-byte unchanged
      When the intact contexts.jsonl is restored
      Then sym status reports disposition "active" and run-plan --resume completes the Session to Completed

  Rule: Local CLI providers accept explicit opt-in operational and secret environment variable names without leaking values

    @APP-33
    Scenario: --pass-env and --pass-secret-env scope forwarded variables to the active provider, enforce resume parity, and never leak secret values
      Given run and run-plan invocations specifying repeatable --pass-env and --pass-secret-env variable names alongside inline secret-assignment attempts
      When the CLI parses invalid assignments, runs local CLI providers, persists plan_bindings.json, and resumes with mismatched then matched variable lists
      Then inline NAME=VALUE assignments, secret-shaped --pass-env names, oversized lists, and openresponses invocations fail closed without echoing any secret canary value
      And only the declared operational and secret variable names are enabled on the active provider child environment policy while undeclared secrets stay blocked
      And plan_bindings.json stores only validated variable names, refuses mismatched --resume passthrough flags, and completes with matched flags without leaking secret values in outputs or errors

  Rule: CLI help output uses operator-facing terminology free of internal Rust paths or symbol names

    @APP-34
    Scenario: Root and subcommand --help outputs contain zero Rust path separators or internal type names
      Given the compiled sym executable binary
      When the test process runs --help for the root CLI and every supported subcommand
      Then every --help invocation exits with code 0
      And zero help outputs contain Rust double-colon paths or internal implementation symbol names

  Rule: CLI errors emit structured versioned JSON under --json while preserving closed exit codes

    @APP-35
    Scenario: --json error invocations emit format_version 1 JSON error payloads across exit codes 1, 2, 3, and 4
      Given the compiled sym executable binary and failing CLI parse, missing-state, and secret-flag invocations with --json
      When each failing command runs with --json
      Then stderr decodes as a JSON object with "format_version" 1 and "error" containing closed "kind" and "message" fields
      And stdout remains empty, process exit codes preserve the exact closed exit code contract, and secret values never appear in JSON error output

  Rule: Durable run-plan executions record Git worktree start and end commit OIDs per Job and surface them in sym status

    @APP-36
    Scenario: run-plan records Git worktree start and end commit OIDs across commits and linked worktrees, survives power-loss snapshots, and sym status fails closed on tampered commit artifacts
      Given a durable run-plan Session targeting a real Git repository and a linked Git worktree with initial commits
      When run-plan executes a Task whose worker advances the worktree HEAD with a new commit alongside a non-mutating Task in the linked worktree, or records sync-probe power-loss snapshots across plan_bindings.json, provenance.jsonl, artifacts, and logs
      Then sym status text and JSON outputs surface each Job's start commit OID, end commit OID, and change classification matching the actual Git commit hashes
      And sym status surfaces provenance_log_tail_health as "missing", "clean", or "torn_trailing_line" without mutating disk state, while run-plan --resume and sym reconcile sync provenance.jsonl before trusting it, truncate and sync any unterminated trailing line, recover legal post-power-loss snapshots to the exact live Context without losing acknowledged Facts, and fail closed on corrupt complete lines
      And deleting or tampering with a persisted worktree commit artifact causes sym status to report unavailable commit provenance and classify the Session disposition as "corrupt", and run-plan --resume refuses that Session without writing

  Rule: Offline sym reconcile durably persists operator rationale alongside the witness ID and surfaces it in sym status

    @APP-37
    Scenario: sym reconcile durably persists operator rationale text into the Session artifact store so sym status surfaces it across CLI exit and detects tampering
      Given a durable Session containing stranded InDoubt Jobs including a cancel-requested Job
      When the operator runs sym reconcile with explicit --evidence rationale targeting a retried Job and a cancel-requested Job
      Then sym status text and JSON outputs survive CLI exit and surface the persisted reconciliation rationale alongside the derived witness ID for the retried Job and without a witness ID for the cancelled Job
      And deleting or tampering with the persisted reconciliation rationale artifact causes sym status to report unavailable reconciliation provenance and classify the Session disposition as "corrupt", and run-plan --resume refuses that Session without writing

  Rule: run-plan streams per-worker telemetry NDJSON and stops workers on SIGINT and SIGTERM

    @APP-38
    Scenario: run-plan streams worker telemetry and drains workers on SIGINT or SIGTERM without changing admission steering
      Given a run-plan Session configured with a liveness timeout and shared Rust build cache mode
      When run-plan streams active worker progress and formats token and cost accounting alongside steering updates
      Then emitted telemetry and steering NDJSON lines carry format_version 1 with job identifier, elapsed milliseconds, observed bytes, and optional token and cost fields without breaking existing golden fixtures
      And CLI run commands disclose the active process containment tier and observe unconfirmed abandoned-run soft limits
      When a live sym run-plan process with Running admissions and an in-flight worker receives SIGINT or SIGTERM
      Then sym starts no new Jobs and waits for the in-flight worker process group to stop
      And sym reports steering_state "running" and the interruption in NDJSON and exits with status 130
      And sym closes the telemetry of each stopped worker and records neither a pause nor a cancellation request for the signal
      And an earlier cancellation request still applies
      When the operator invokes run-plan with --resume
      Then ready Jobs can start, including a replacement for a Task that had failed

  Rule: sym review and sym babl-f stop on SIGINT and SIGTERM and exit with status 130

    @APP-60
    Scenario: sym review and sym babl-f stop child commands on SIGINT or SIGTERM, clean up backtest scratch state, write nothing to the signal log, and exit 130
      Given a live sym review or sym babl-f command invoked with a signal log
      When SIGINT or SIGTERM arrives before or during an external child command or before signal-log persistence
      Then sym terminates the running child process group, starts no new work commands, and writes nothing to the signal log
      And sym babl-f backtest still runs scratch worktree and temporary directory cleanup and rolls back any unrecorded draft branch before exiting
      And sym exits with status 130

  Rule: run-plan --resume reconstructs durable Paused admission state and queued SteeringGuidance from the EventLog

    @APP-39
    Scenario: run-plan --resume preserves durable Paused admission state without failing open and delivers queued SteeringGuidance once resumed
      Given a durable run-plan Session with a two-Task plan where the first Task has completed and the second Task is materialized as Created
      And durable AdmissionsPaused and SteeringGuidanceQueued Facts are persisted in the Session EventLog
      When the operator invokes run-plan with --resume while admissions remain Paused
      Then run-plan recovers CoordinatorSteeringState Paused, submits zero new Jobs, and exits cleanly with blocked budget exit code 3
      When AdmissionsResumed is persisted and the operator invokes run-plan with --resume again
      Then the second Task executes with the queued SteeringGuidance delivered into its outbound worker Context, clears PendingSteeringGuidance, and finishes with exit code 0

  Rule: Of the provider's answers for a compiled PlanTask, only outcome 1 means done

    @APP-40
    Scenario: run-plan asks once more after an outcome that is neither done nor not done, never starts a dependent PlanTask without outcome 1, and preserves multi-outcome expansion Transitions
      Given a durable run-plan Session in which one PlanTask depends on another
      When a provider reads the prompt of a PlanTask
      Then the prompt says that outcome 1 means done, that outcome 2 means not done, and that no other outcome is valid
      When the provider of the first PlanTask answers another outcome and then outcome 1
      Then run-plan quotes the earlier answer in one second prompt, and the dependent PlanTask runs after the corrected answer
      When the provider answers another outcome twice, or answers outcome 2
      Then the Job is Failed, the provider is not asked again in this run, and the dependent PlanTask does not start
      And a child Transition spliced from a PatternCatalog keeps accepting any valid GuardTag outcome
      And independent plan outcome checks track Jobs by scope and transition place, preserve exact declared Context order without sorting, and fail closed on unknown progress events

    @APP-51
    Scenario: Try failed work again in the same run or on resume
      Given an active plan
      When a provider exits unsuccessfully, reports an error, gives an empty or unreadable answer, or times out without going to gates
      And the accepted failure agrees with the provider failure
      Then run-plan waits 30 seconds from acceptance of the first failure of that step and 2 minutes from acceptance of the second
      And progress names the task, the failure and the time of the next try
      And other ready tasks can run during the wait
      And sym status reports "active" during the wait while run-plan holds the writer lock
      And without a writer, sym status reports the disposition from the log
      And a signal stops the wait at once
      When the wait ends or the user resumes a durable plan after an interruption during the wait
      Then the failed step gets one new Job with the same input and working directory
      And progress names the task and the earlier failure
      And the prompt explains the earlier failure and asks the worker to continue unfinished work
      And when the third failure is accepted, progress reports "retry_limit_reached" once after "job_failed", even if the Session halts for another reason
      And the notice names the task, Job, failure, number of attempts and limit, and no new Job starts for that step
      And if a gate trial halts the Session, its diagnostic takes precedence over the retry limit
      But an unrouted Job, a prompt that is too large, a failure to start or poll the program, a validation refusal and a cancellation do not start another try in the same run
      But an explicit answer of not done stays final even on resume

  Rule: CLI status inspection and operator reconciliation surface and isolate multiple concurrent Sessions in one durable directory

    @APP-41
    Scenario: Multi-Session durable status formatting and offline reconciliation report per-Session heads and reconcile one Session without disturbing a completed sibling Session
      Given a durable state directory containing two concurrent Sessions where the first Session reached SessionStatus Completed and the second Session holds one InDoubt Job
      When read-only Session inspection formats both text and JSON output
      Then both outputs include the multi-Session summary listing each SessionId, SessionStatus, and head ContextId
      When offline reconciliation retries the InDoubt Job
      Then reconciliation resolves only the second Session's InDoubt Job with zero remaining InDoubt Jobs while preserving the completed first Session intact

  Rule: run-plan executes configured immutable external verification gates in a bounded work-gates-feedback loop

    @APP-52
    Scenario: Verify the work left when a worker reaches its task time limit
      Given a PlanTask with external gates and a bounded number of tries
      When the worker reaches --task-timeout
      Then run-plan waits for confirmation that the worker stopped before it runs the gates
      And progress and the Context of the work event say that the worker timed out without reporting done
      And a pass completes the task
      But a refusal gives the next worker the gate output and instructions to continue the work
      And a refusal on the last try reports both the timeout and the refusal without another try
      And other worker failures and inactivity timeouts do not start gates
      And without a gate the timeout fails the Job and the same run can try the task again

    @APP-49
    Scenario: A gate for a fix must fail before work starts
      Given a gate file with fails_before_work set to true for some commands
      When the task prerequisites are complete
      Then run-plan executes each marked command in order in the task worktree with its usual time limit
      And a nonzero exit adds bounded output to the first worker prompt without spending a try
      And a pass, timeout or failure to start stops the task with a nonzero run exit and a sentence naming the gate and reason
      And a resume keeps a completed trial and its Context but retries a trial that timed out or could not run
      And only the last Job of that trial can explain a later halt
      And unmarked commands and --gate-cmd run only after work
      And all commands still run in order after a done claim until one fails

    @APP-42
    Scenario: run-plan enforces immutable external gate authority, feeds gate failure Context into retries, halts cleanly on not done or exhaustion, and preserves resume and reconciliation parity
      Given a multi-Task plan where a dependent PlanTask waits on a prerequisite PlanTask
      And external verification gates configured via --gate-cmd or an external --gate-spec manifest with bounded --max-task-tries
      When a gate specification file, executable, or path argument resolves inside a provider-writable working directory
      Then run-plan rejects the configuration fail-closed before launching any worker process
      When the prerequisite provider claims done and an external gate fails on try 1 before passing on try 2
      Then Symbiote executes the external gate commands directly without provider involvement, appends bounded gate failure details into try 2 Context, and unblocks the dependent PlanTask only after all gates pass
      When the prerequisite provider answers not done or exhausts MaxTaskTries without passing external gates
      Then run-plan halts cleanly without running gates after not done and without starting the dependent PlanTask
      And tampering with a persisted external gate manifest fails closed on --resume while restoring it resumes cleanly with persisted gate feedback
      And an interrupted external gate Job surfaces as InDoubt under status inspection, requires explicit operator reconciliation, and completes cleanly on --resume without re-running completed work

  Rule: sym status, run-plan --resume, and sym reconcile share one unstarted-directory classification when event_log.jsonl is absent

    @APP-43
    Scenario: An unstarted state directory without event_log.jsonl reports not_started in sym status while a missing event log beside other state fails closed as damage across all readers
      Given an existing durable Session state directory without event_log.jsonl
      When the state directory is empty or holds only an empty contexts.jsonl file
      Then sym status reports disposition "not_started" with "event_log_tail_health" "missing", zero accepted events, and no raw file error
      And run-plan --resume and sym reconcile both refuse the unstarted directory as an empty state directory with zero persisted events
      And run-plan without --resume starts a fresh Session cleanly in the unstarted state directory
      When event_log.jsonl is absent beside plan_bindings.json, an artifacts directory, provenance.jsonl, or a non-empty contexts.jsonl file
      Then sym status, run-plan --resume, sym reconcile, and run-plan without --resume all fail closed without mutating the state directory

  Rule: Application crash-resume and power-loss simulation tracks run over the requested seed window

    @APP-44
    Scenario: Application simulation tracks execute the requested seed window, report failing seeds with replay commands, and record window receipts
      Given a requested seed window with a start seed, a seed count, and a confluence trial count
      When the application crash-and-resume and power-loss simulation tracks execute over the requested window
      Then each track executes every seed in the requested window and records a receipt with the window, elapsed duration, and whether it passed or failed when a receipt directory is configured
      And a seed-specific application defect fails the track only when the requested window includes that seed and reports the failing seed, track name, and replay command
      And without a requested window each track executes a bounded default window so ordinary test suites stay fast

  Rule: run-plan --resume refuses each changed setting by name, over each supported version of plan_bindings.json

    @APP-45
    Scenario: A resume with a changed setting is refused by the name of the setting and changes nothing
      Given a run-plan Session that stopped at any point, with a plan_bindings.json of the current version or cut down to what an older version wrote
      When run-plan --resume changes the capacity, task timeout, worker mode, catalog, provider, model or a forwarded variable that the file holds
      Then the resume is refused by the name of that setting, prints no progress, starts no worker and changes no byte in the state directory
      And a file without a base directory is refused unless it has an absolute directory for each task
      When run-plan --resume repeats the settings of the file, leaves out the capacity or task timeout, or names a provider that the file does not hold
      Then the Session goes on to the result of its plan, also after a refused resume
      And a resume uses the saved task timeout if omitted and PT1H if the file has no task_timeout_secs
      When a new run omits --task-timeout
      Then the soft limit is PT30M and the hard limit is PT1H
      When --task-timeout is outside PT1S through PT1H or is not an ISO 8601 duration in whole hours, minutes and seconds
      Then sym refuses it with a valid example such as PT20M30S
      When a user sets --task-timeout to PT2700S or PT45M
      Then the dry run shows PT22M30S and PT45M and a new Session saves 2700 whole seconds in task_timeout_secs
      And at half the limit sym names the task and the hard limit once per try and lets the worker continue
      And at the hard limit sym stops the worker and reports the limit and --task-timeout
      And the process runner allows PT1H and applies the shorter limit of the Job or each --gate-cmd
      And a long poll does not delay a gate timeout or cause a task warning for a gate
      And an extra poll for the soft limit does not shorten the time available to reach the hard limit
      And if the next poll first sees the worker past the soft limit at completion, the warning precedes the result

  Rule: sym status, run-plan --resume and sym reconcile agree on a damaged state directory

    @APP-46
    Scenario: Damage to one file of a state directory is refused by each command that needs the file, and no command makes it worse
      Given a run-plan Session that stopped at any point, of a plan whose PlanTasks all succeed, with one file of its state directory deleted, emptied, cut, changed by one bit, with lines added, lost, doubled or swapped, or with a format version from the future
      When sym status, run-plan --resume and sym reconcile read the state directory
      Then sym status changes nothing, and run-plan --resume and sym reconcile both fail closed without any force override if sym status fails or reports disposition "corrupt"
      And a refused command changes no byte in the state directory and starts no worker
      And each change of an artifact, or any altered, dropped non-final, duplicated, or reordered line in event_log.jsonl or contexts.jsonl, is noticed by its chained digest while legacy pre-version-3 logs report unchecked line-digest status in sym status
      And a Session that is not refused goes on to the exact Context of its plan, after sym reconcile if it asks for one

  Rule: A session outlives any number of process crashes and power losses on one disk

    @APP-47
    Scenario: A Session that loses its process or its power again and again keeps what it printed and ends with the result of its plan
      Given a run-plan Session that goes through up to eight runs that end in a process crash or a power loss, with power losses also during sym reconcile, and each run goes on with the disk that is left
      When sym status, sym reconcile and run-plan --resume work on that disk after each fault
      Then each event ID printed before any of the faults is in the event log
      And sym status reports completed only if each PlanTask succeeded, and idle only if a PlanTask failed
      And only an eligible provider failure permits one more attempt at a PlanTask that ended in the log, in the same run after the wait or on resume
      And a Session that sym status reports as not_started can be started
      And the third accepted failure of a step produces one "retry_limit_reached" notice after "job_failed", including on resume
      And once the faults stop, the Session ends within three runs with the Context of its plan, or halts because a PlanTask failed or reached the retry limit

  Rule: A signal to stop ends the programs of run-plan and leaves a session that can be read

    @APP-48
    Scenario: run-plan that gets a signal at any point starts nothing more, stops its programs and leaves a readable Session
      Given a run-plan Session of a random plan, with programs that may never end by themselves
      When SIGINT or SIGTERM comes at any progress line, and the process may be killed while it cleans up
      Then no program starts after the signal, and each program is stopped when run-plan returns
      And run-plan reports that it was interrupted, unless its plan had ended before
      And sym status reads the Session and does not report it as corrupt
      And after a kill, sym reconcile settles each Job that is in doubt
      And after a clean stop the plan can finish on resume, with reconciliation where needed

  Rule: A Job keeps its place until the worker's processes have stopped

    @APP-50
    Scenario: A worker's stop is still in doubt after the retries
      Given a run-plan worker whose processes may still change files
      When the last attempt to stop them fails and the system cannot confirm the stop
      Then worker_stop_unconfirmed replaces worker_telemetry for that Job
      And it gives the task, try, Job, reason, last safe error, task deadline and remaining polls
      And it says when the worker exited on its own and its answer is held back
      And without --json a single line tells the user what to check
      And reminders come at growing intervals, at most ten notices in an hour
      And the final Job event gives the time spent waiting for confirmation
      But a stop confirmed during the retries gives no warning

    @APP-54
    Scenario: A gate or gate trial keeps its place until its program has stopped
      Given a gate or gate trial whose program may still change files
      When the program fails to start, a check for its exit fails, or the Job is cancelled
      Then run-plan keeps the Job and starts no further command of the gate until it confirms the stop
      And it retries the stop a bounded number of times, then keeps checking for confirmation
      And a successful request to stop the program alone does not confirm the stop
      When the retries end without confirmation or there is no handle to stop the program
      Then run-plan emits worker_stop_unconfirmed for the gate at the same growing intervals as for a worker
      And it gives the task, try, Job, reason, last safe error, remaining polls and time waited
      And without --json it writes one line about the gate for each notice
      And without a handle that line says to interrupt the run instead of waiting for confirmation
      And the notice contains no program output or raw error text
      But a stop confirmed during the retries gives no notice
      When the start or the check for exit fails at or after the command deadline without a confirmed stop
      Then the error is a timeout at the effective limit even if the request to stop the program fails
      But a start or check that fails before the deadline keeps its original error
      When the stop is confirmed
      Then run-plan reports the error unless it received a cancellation request
      And a timeout fails the gate or ends a gate trial as timed out
      And it acknowledges a requested cancellation before reporting the Job as cancelled
      But it reports nothing for a Job retired without a cancellation request
      When an interruption stops a command that left output before the deadline
      Then a failed command or the last command gives its normal result
      But if more commands would follow the Job stays in doubt and no command starts
      And a command that a signal ended leaves the Job in doubt and spends no try

  Rule: Rendered plan task prompts quote control characters uniformly across providers before size enforcement

    @APP-53
    Scenario: Task descriptions with NUL bytes and control characters reach agy and codex identically without changing persisted plan bindings
      Given a durable run-plan Session whose PlanTask description contains an escaped NUL byte, literal backslash-zero text, or another control character
      When run-plan renders instructions and executes the plan across agy and codex providers
      Then both providers receive identical task instructions with control-bearing descriptions marked as quoted and plain descriptions unquoted
      And raw NUL bytes and literal backslash-zero sequences stay distinct in the rendered prompt while zero NUL bytes reach process arguments
      And plan_bindings.json keeps the original decoded task description unchanged so an existing Session resumes without plan drift against the same plan
      And a description whose encoded prompt exceeds the prompt byte limit fails closed before any PlanTask runs

  Rule: A signal that stops run-plan uses none of the tries of a task

    @APP-55
    Scenario: Resume repeats synthetic work and work with current evidence from typed semantics
      Given a signal stopped one or more Jobs without a cancellation request
      When a synthetic Job or a Job with current retry evidence from typed semantics is in doubt
      Then sym status reports an active Session and run-plan retries the Job on resume
      And run-plan supplies its own evidence only for synthetic work

    @APP-56
    Scenario: Work that may have changed the workspace needs reconciliation
      Given a signal stopped a writing worker or a gate without a cancellation request
      When the stop is confirmed without a result
      Then the Job remains in doubt without retry evidence
      And sym reconcile must authorize a retry before run-plan repeats the work

    @APP-57
    Scenario: A signal allows a fixed number of waits for late stops and output
      Given a worker that needs several attempts to stop or time to drain its output
      When run-plan receives a signal
      Then it waits only when nothing advances and a signalled Job has not settled
      And it allows 16 waits for stop retries and 15 for the output grace period
      And each wait is 50 ms regardless of the normal poll interval
      And slow stops, newly ready Jobs and refused reports spend none of those waits
      And it reads reports and retry evidence even after the last wait
      And it saves the result or retry evidence and closes the worktree commit span of each stopped Job
      And a timeout still sends work to its gates
      But it stops after 10000 advancing ticks even if reports keep arriving

    @APP-58
    Scenario: The final interruption message tells the operator what to check
      Given a signal that stops run-plan with a state directory
      When all admitted Jobs have settled or can recover automatically
      Then run-plan reports a clean interruption
      When a Job in doubt needs operator evidence
      Then the message calls for sym reconcile before --resume
      When a Job has not settled by the limit
      Then the message names each such Job and warns that its program may still be running
      And it calls for a check before sym reconcile
      And the interrupted line reports whether reconciliation is required
      When run-plan has no state directory
      Then the interrupted line reports transient even for a Job in doubt
      And neither the message nor the line suggests reconciliation or resume
      But the message still names each unsettled Job and warns that its program may still be running

    @APP-59
    Scenario: Only reconciliation can finish an explicit retry decision
      Given sym reconcile recorded explicit policy evidence for a Job in doubt
      When the writer stops before recording the retry
      Then sym status still reports the doubt and run-plan does not repeat the Job
      And the operator must finish with sym reconcile
