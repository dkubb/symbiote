Feature: Deterministic Simulation Testing world, fault injection, and replay-confluence oracle
  The symbiote-sim crate executes the production Runtime Coordinator against a
  seeded SimWorker under a bounded five-class FaultProfile, verifies invariants
  after every tick, and validates causal replay confluence across random
  topological linearizations of the EventLogSnapshot.

  Rule: DemoScenario executes a hierarchical WorkflowNet with dynamic Splices cleanly

    @SIM-01
    Scenario: Clean hierarchical Splice demo completes with PatternRef and Inline expansions
      Given a DemoScenario initialized with SimSeed 1 and FaultProfile::clean
      And an InMemoryPatternCatalog containing the distilled remediation Pattern
      When run_hierarchical_splice_demo drives Coordinator through Plan, Composite Implement, Verify, and Ship
      Then Coordinator admits both the PatternRef remediation Splice and the Inline post-verification Splice
      And the root WorkflowNet reaches exit with the exact canonical Context
      And ScopeRollup reports both the root ScopeInstance and the child Implement ScopeInstance as Returned and Drained with zero open Jobs

  Rule: Completion reordering preserves deterministic Context join and seed reproducibility

    @SIM-02
    Scenario: Full completion reordering keeps identical seed output and declared port-order Context
      Given a FaultProfile with reorder_pct set to 100 and all other fault probabilities set to 0
      When DemoScenario executes under repeated identical seeds and across distinct seeds
      Then identical seeds produce identical SimReport results
      And every reordered seed produces the exact same canonical Context at root exit regardless of parallel completion order

  Rule: InDoubt Jobs reconcile or retry with RetrySafetyEvidence and isolate LateNotifications

    @SIM-03
    Scenario: Dropped Running acknowledgments trigger InDoubt reconciliation, guarded retries, and isolated LateNotifications
      Given a FaultProfile with in_doubt_pct set to 100 and all other fault probabilities set to 0
      When DemoScenario executes across multiple seeds with SimWorker dropping Running acknowledgments
      Then InDoubt Jobs either reconcile back to Running or present RetrySafetyEvidence and supersede into Retried replacements
      And resurfaced LateNotifications from superseded Jobs persist without mutating any Marking
      And every Session completes with the exact canonical Context and passes replay confluence

  Rule: Cooperative cancellation races enforce ObservedNoSuccess and persist refusals

    @SIM-04
    Scenario: Cancel races refuse stale Succeeded after CancelAcknowledged and refuse late CancelAcknowledged after Succeeded
      Given a SimWorker configured for both AlwaysAckFirst and AlwaysSuccessFirst cancel race orders
      When Coordinator invokes request_cancel on a Running Job in each cancel race mode
      Then AlwaysAckFirst moves the Job to CancelObserved, refuses the stale Succeeded report, consumes its EventId, and admits JobCancelled with zero data Tokens
      And AlwaysSuccessFirst admits JobSucceeded with the output Token and refuses the late CancelAcknowledged report

  Rule: Mid-flight Coordinator crashes recover seamlessly from persisted EventLogSnapshot

    @SIM-05
    Scenario: Dropping and reconstructing Coordinator via Coordinator::recover completes with zero identifier collisions
      Given a FaultProfile with crash_recover_pct set to 100 and all other fault probabilities set to 0
      When DemoScenario drops the live Coordinator mid-flight and reconstructs it via Coordinator::recover with a fresh DeterministicEnv
      Then every recovered tick passes InvariantOracle::check_step_invariants
      And multiple mid-flight crashes recover without identifier collisions
      And the Session completes with the exact canonical Context

  Rule: Missing PatternRef proposals fail closed without crashing the Session

    @SIM-06
    Scenario: Malformed PatternRef fails the proposing Job with ValidationRejected while isolating Terminal side-branches
      Given a FaultProfile with malformed_splice_pct set to 100 and all other fault probabilities set to 0
      When SimWorker proposes a missing PatternRef on an isolated Terminal side-branch Job
      Then Coordinator fails that side-branch Job with FailureKind::ValidationRejected without crashing
      And the root WorkflowNet still completes with the exact canonical Context and zero unmatched guarded Tokens

  Rule: Multi-seed chaos sweeps satisfy per-tick invariants and causal replay confluence

    @SIM-07
    Scenario: Sixty-seed chaos sweep exercises all five fault classes and passes replay-confluence verification
      Given FaultProfile::chaos with non-zero probabilities across all five fault classes
      When run_seed_sweep executes sixty consecutive seeds with per-tick InvariantOracle checks and verify_replay_confluence
      Then every seed completes with the exact canonical Context and both dynamic Splices admitted
      And the sweep triggers completion reordering, InDoubt retries, cancellation races, malformed PatternRef failures, and mid-flight crash recoveries
      And every randomized Kahn causal linearization replays to an identical admission_count, is_root_exited, root_exit_tokens, and scope_rollup

  Rule: Deep nested composite ScopeInstances isolate concurrent invocations and child Splices

    @SIM-08
    Scenario: Three-level nested composite WorkflowNet runs two concurrent same-composite invocations under chaos
      Given a DeepHierarchyScenario with Root, Composite Level1, and Composite Level2 containing fan-out, fan-in, and a child-scope PatternRef Splice
      When two parallel branches feed distinct ContextId values into the same Composite Level1 Transition under FaultProfile::chaos
      Then Runtime creates five isolated ScopeInstances and admits one child-scope Splice inside each Level2 ScopeInstance
      And zero cross-scope Token contamination occurs across interleaved executions and mid-flight Coordinator recoveries
      And the root WorkflowNet exits with the exact canonical twenty-one-item Context and passes causal replay confluence

  Rule: Guarded conflict branching isolates Control ports and diagnoses unmatched tokens as Stuck

    @SIM-09
    Scenario: Dynamic guarded branching executes matched paths with zero Control payload leak and reports Stuck on unmatched GuardTags
      Given a GuardedBranchingScenario embedding a three-path guarded_branch composite behind a downstream PortKind::Control gate and a parallel PortKind::Dependency lane
      When a seeded SimWorker dynamically selects Alpha, Beta, Gamma, an unmatched router GuardTag, or an unmatched Control GuardTag under FaultProfile::chaos
      Then each matched path executes only its single selected branch Transition without conflict and exits with only Dependency Context items
      And each unmatched GuardTag halts cleanly in TickOutcome::Stuck with the exact unmatched Token rather than hanging in Idle
      And both completed and Stuck EventLogSnapshots pass causal replay confluence

  Rule: Capacity saturation and Ranker policies preserve admission bounds and canonical Context

    @SIM-10
    Scenario: Differential policy sweep across Capacity 1, 2, 4 and both Rankers preserves Context and replay confluence
      Given a four-branch fan-out-join WorkflowNet with descending branch CapabilityId values
      When SchedulerStressScenario executes the same seed under Capacity 1, Capacity 2, and Capacity 4 with both CausalFifoRanker and CapabilityPriorityRanker under FaultProfile::chaos
      Then CausalFifoRanker and CapabilityPriorityRanker select distinct submission orders when Created Jobs compete for Capacity
      And TickOutcome::Blocked triggers accurately while admission_count stays less than or equal to Capacity on every tick
      And every policy configuration completes with the exact same canonical Context and passes causal replay confluence

  Rule: ArtifactStore enforces five-state availability fault injection and payload size bounds

    @SIM-11
    Scenario: ArtifactStore fault injection exercises all five ArtifactStatus modes and byte limits
      Given an InMemoryArtifactStore configured with a bounded byte cap
      When run_artifact_store_chaos stores seeded payloads, checks deduplication, overrides every ArtifactStatus mode, clears overrides, and submits an oversized payload
      Then lookups return Available, TransientlyUnavailable, DurablyMissing, Invalid, and Redacted with zero silent data corruption
      And clearing an override restores the exact stored byte sequence
      And oversized payloads fail closed with ArtifactStoreError::PayloadTooLarge

  Rule: Live CLI and OpenResponses adapters fail closed under seeded chaos and Coordinator recovery

    @SIM-12
    Scenario: CliWorkerPort and OpenResponsesWorkerPort survive transport, HTTP, malformed payload, and cancel chaos across Coordinator recovery
      Given an adapter chaos WorkflowNet with a main path proposing dynamic Splices and three isolated Terminal side-branches
      When run_cli_adapter_chaos fuzzes agy and codex FakeProcessRunner outputs and run_llm_adapter_chaos fuzzes OpenResponses FakeHttpTransport responses under mid-flight Coordinator::recover
      Then malformed JSON, refusals, and invalid inline WorkflowNets fail side-branch Jobs with FailureKind::ValidationRejected
      And non-zero exits, spawn failures, provider errors, and HTTP 429 or 500 fail side-branch Jobs with FailureKind::CapabilityError while HTTP 408 and transport timeouts fail with FailureKind::TimedOut
      And pre-execution request_cancel admits JobCancelled with zero subprocess or HTTP calls
      And every Session completes with the exact canonical Context and passes causal replay confluence

  Rule: Continuous multi-scenario chaos sweeps verify every simulation world end to end

    @SIM-13
    Scenario: Continuous chaos sweep runs every scenario track with per-tick invariants and replay confluence
      Given FaultProfile::chaos across DemoScenario, DeepHierarchyScenario, GuardedBranchingScenario, SchedulerStressScenario, ArtifactStore chaos, and CLI and OpenResponses adapter chaos
      When run_continuous_sweep executes consecutive seeds across every scenario track
      Then every seed satisfies every InvariantOracle check, exact canonical Context or Stuck diagnosis, and randomized Kahn causal replay confluence
      And aggregate ContinuousSweepMetrics confirm crashes, store faults, retries, cancel races, splices, Stuck diagnoses, Blocked ticks, and adapter and ArtifactStore faults all execute cleanly

  Rule: Transient EventLogStore persistence faults preserve store parity and WorkerReport durability

    @SIM-14
    Scenario: FaultyEventLogStore injects transient persistence failures while preserving store parity and canonical replay
      Given a FaultProfile with store_fault_pct set to 100 and FaultyEventLogStore capping consecutive faults
      When DemoScenario executes under transient persist_accepted and persist_rejected errors
      Then check_store_parity holds on every failed and succeeded tick
      And pending WorkerReport values remain durable across retries until persisted
      And the Session completes with the exact canonical Context and passes causal replay confluence

  Rule: Oversized inline WorkflowNet expansions trigger SpliceRejected cleanly under chaos

    @SIM-15
    Scenario: Oversized inline expansions and concurrent MAX_PLACES overflow reject via SpliceRejected without crashing
      Given FaultProfile::chaos with oversized_splice_pct enabled and a two-branch concurrent splice overflow workflow
      When DemoScenario injects MAX_PLACES inline expansions on isolated Terminal side-branches and run_concurrent_splice_overflow_chaos races two half-capacity inline nets
      Then Coordinator admits Fact::SpliceRejected with PlaceLimitExceeded without crashing or corrupting the active Revision
      And every Session completes cleanly under transient store faults and mid-flight Coordinator::recover
      And every EventLogSnapshot passes exhaustive fifteen-field StateFingerprint replay confluence

  Rule: Parametric generated WorkflowNets satisfy differential policy equivalence and bimodal chaos

    @SIM-16
    Scenario: Randomly generated compositional WorkflowNets survive bimodal faults, hostile workers, and differential policies
      Given a seeded constructive generator composing sequences, fan-out-joins, guarded branches, nested composites, control-only transitions, multi-port same-place joins, bounded feedback loops, and adversarial Splices
      When run_generated_workflow_chaos executes sixty generated worlds under bimodal FaultProfile sampling, variable-latency hostile SimWorker delivery, and randomized Capacity and Ranker policies
      Then every JobSubmitted tick passes verify_ranked_prefix and every tick preserves step invariants and EventLogStore parity
      And every generated world matches its clean alternate-policy reference Context at root exit
      And every mid-flight and final EventLogSnapshot passes exhaustive fifteen-field StateFingerprint replay confluence

  Rule: Compiled TaskGraph plans execute confluently across filters, capacities, and YAML fuzzing

    @SIM-17
    Scenario: Randomized TaskGraph plans round-trip YAML, compile to WorkflowNets, and preserve capacity equivalence
      Given a seeded acyclic TaskGraph generator covering chains, diamonds, multi-root forks, multi-leaf joins, mixed TaskStatus values, and hostile YAML mutations
      When run_plan_to_petri_chaos parses YAML, rejects malformed YAML and invalid task structures fail-closed, compiles filtered subgraphs, and executes them under bimodal faults and differential capacities
      Then every compiled WorkflowNet retains declared Dependency ports while provenance-aware joins preserve declared causal order and exact duplicate-free Context retention identically across Capacity 1 and Capacity 4
      And every EventLogSnapshot passes context-verified replay_with_contexts confluence

  Rule: Durable on-disk SessionPersistence preserves in-memory parity and fails closed on corruption

    @SIM-18
    Scenario: FileEventLogStore and FileContextLog survive mid-flight disk reopens and reject on-disk corruption
      Given a DemoScenario backed by real on-disk SessionPersistence with FileEventLogStore and FileContextLog
      When run_file_store_chaos drops and reopens Coordinator mid-flight, saves and reloads contexts.json, and injects unacknowledged torn trailing lines, complete-line corruption, unknown fields, duplicates, and OS lock contention
      Then the reopened disk stores match an InMemoryEventLogStore twin identically and pass replay_with_contexts confluence
      And unacknowledged incomplete trailing lines auto-truncate cleanly on writable open while every complete-line corruption and lock-contention probe fails closed without corrupting durable state

  Rule: Concurrent CLI and OpenResponses adapters preserve parallel execution and CancelPending retries

    @SIM-19
    Scenario: ConcurrentCliWorkerPort and ConcurrentOpenResponsesWorkerPort survive parallel polling, routing, and cancel retries
      Given a three-way parallel WorkflowNet with three isolated Terminal side-branches and a CapabilityTaskRouter mixing synthetic and routed CLI capabilities
      When run_concurrent_cli_adapter_chaos and run_concurrent_llm_adapter_chaos inject transient kill and cancel errors, spawn failures, mid-flight Coordinator::recover, and threaded spawner runs
      Then multiple Jobs execute concurrently in flight while CancelPending retries terminate cleanly on subsequent ticks
      And every Session completes with the exact canonical Context and passes replay_with_contexts confluence

  Rule: ProcessControlPort fault injection preserves Coordinator safety and replay confluence

    @SIM-20
    Scenario: SimProcessControlPort exercises kill, permission, probe, reap, abort, and init-cleanup faults through Coordinator
      Given a WorkflowNet combining delivered and broken-pipe stdin main branches with four isolated Terminal side-branches running through StdProcessRunner, SimProcessControlPort, ConcurrentCliWorkerPort, SimClock, and Coordinator
      When run_process_control_chaos injects transient and permanent kill errors, PermissionDenied zombie-only and live-member group kills, inconclusive and restricted-visibility group probes, reap-window errors, confirm_managed_abort retry exhaustion, and stream init-cleanup failures under FaultProfile chaos
      Then every Coordinator tick preserves step invariants while unconfirmed stops retain scheduler capacity until confirmed termination witnesses arrive
      And every Session completes with the canonical Context and passes replay_with_contexts confluence

  Rule: ProcessControlPort DST verifies setsid containment across tiers

    @SIM-21 @DST
    Scenario: SimProcessControlPort verifies both ContainmentTiers with setsid
      Given a WorkflowNet with main branches and setsid Terminal side-branches
      When run_setsid_containment_chaos executes both ContainmentTiers
      Then FullContainment stops every setsid escapee with Contained witnesses
      And ProcessGroupOnly reports EscapeDetected or UnverifiedProcessGroupOnly
      And every Session completes with canonical Context and replay confluence
