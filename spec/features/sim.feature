Feature: Deterministic Simulation Testing world, fault injection, and replay-confluence oracle
  The symbiote-sim crate executes the production Runtime Coordinator against a
  seeded simulation worker under a bounded five-class fault profile, verifies
  invariants after every tick, and validates causal replay confluence across
  random topological linearizations of the EventLog snapshot.

  Rule: Hierarchical demo scenario executes a WorkflowNet with dynamic Splices cleanly

    @SIM-01 @DST
    Scenario: Clean hierarchical Splice demo completes with pattern-reference and inline expansions
      Given a hierarchical Splice demo initialized with seed 1 and zero faults
      And a PatternCatalog containing the distilled remediation Pattern
      When the hierarchical Splice simulation drives Coordinator through Plan, Composite Implement, Verify, and Ship
      Then Coordinator admits both the pattern-reference remediation Splice and the inline post-verification Splice
      And the root WorkflowNet reaches exit with the exact canonical Context
      And scope rollup reports both the root ScopeInstance and the child Implement ScopeInstance as Returned and Drained with zero open Jobs

  Rule: Completion reordering preserves deterministic Context join and seed reproducibility

    @SIM-02 @DST
    Scenario: Full completion reordering keeps identical seed output and declared port-order Context
      Given a fault profile with completion reordering at 100 percent and all other fault probabilities at 0 percent
      When the hierarchical Splice simulation executes under repeated identical seeds and across distinct seeds
      Then identical seeds produce identical simulation reports
      And every reordered seed produces the exact same canonical Context at root exit regardless of parallel completion order

  Rule: InDoubt Jobs reconcile or retry with RetrySafetyEvidence and isolate late notifications

    @SIM-03 @DST
    Scenario: Dropped Running acknowledgments trigger InDoubt reconciliation, guarded retries, and isolated late notifications
      Given a fault profile with in-doubt injection at 100 percent and all other fault probabilities at 0 percent
      When the hierarchical Splice simulation executes across multiple seeds with dropped Running acknowledgments
      Then InDoubt Jobs either reconcile back to Running or present RetrySafetyEvidence and supersede into Retried replacements
      And resurfaced late notifications from superseded Jobs persist without mutating any Marking
      And every Session completes with the exact canonical Context and passes replay confluence

  Rule: Cooperative cancellation races enforce observed-cancel no-success and persist refusals

    @SIM-04 @DST
    Scenario: Cancel races refuse stale success after cancel acknowledgement and refuse late cancel acknowledgement after success
      Given a simulation worker configured for both acknowledge-first and success-first cancel race orders
      When Coordinator requests cancellation on a Running Job in each cancel race mode
      Then acknowledge-first moves the Job to CancelObserved, refuses the stale success report, consumes its EventId, and admits Job cancellation with zero data Tokens
      And success-first admits Job success with the output Token and refuses the late cancel acknowledgement report

    @SIM-58 @DST
    Scenario: An interrupted simulated Job stays in doubt
      Given a dispatched or running simulated Job without a cancellation request
      When the worker receives an interruption
      Then the worker reports the Job in doubt and does not enter a cancellation race

  Rule: Mid-flight Coordinator crashes recover seamlessly from persisted EventLog snapshots

    @SIM-05 @DST
    Scenario: Dropping and reconstructing Coordinator during recovery completes with zero identifier collisions
      Given a fault profile with crash recovery at 100 percent and all other fault probabilities at 0 percent
      When the simulation drops the live Coordinator mid-flight and recovers it with a fresh RuntimeEnv
      Then every recovered tick passes per-step invariant verification
      And multiple mid-flight crashes recover without identifier collisions
      And the Session completes with the exact canonical Context

  Rule: Missing pattern-reference proposals fail closed without crashing the Session

    @SIM-06 @DST
    Scenario: Malformed pattern reference fails the proposing Job with validation rejection while isolating Terminal side-branches
      Given a fault profile with malformed Splice injection at 100 percent and all other fault probabilities at 0 percent
      When the simulation worker proposes a missing pattern reference on an isolated Terminal side-branch Job
      Then Coordinator fails that side-branch Job with validation rejection without crashing
      And the root WorkflowNet still completes with the exact canonical Context and zero unmatched guarded Tokens

  Rule: Multi-seed chaos sweeps satisfy per-tick invariants and causal replay confluence

    @SIM-07 @DST
    Scenario: Sixty-seed chaos sweep exercises all five fault classes and passes replay-confluence verification
      Given a chaos fault profile with non-zero probabilities across all five fault classes
      When the multi-seed sweep executes sixty consecutive seeds with per-tick invariant checks and replay-confluence verification
      Then every seed completes with the exact canonical Context and both dynamic Splices admitted
      And the sweep triggers completion reordering, InDoubt retries, cancellation races, malformed pattern-reference failures, and mid-flight crash recoveries
      And every randomized causal linearization replays to an identical admitted Job count, root exit status, root exit Tokens, and scope rollup

  Rule: Deep nested composite ScopeInstances isolate concurrent invocations and child Splices

    @SIM-08 @DST
    Scenario: Three-level nested composite WorkflowNet runs two concurrent same-composite invocations under chaos
      Given a deep hierarchy WorkflowNet with Root, Composite Level1, and Composite Level2 containing fan-out, fan-in, and a child-scope pattern-reference Splice
      When two parallel branches feed distinct ContextId values into the same Composite Level1 Transition under chaos faults
      Then Runtime creates five isolated ScopeInstances and admits one child-scope Splice inside each Level2 ScopeInstance
      And zero cross-scope Token contamination occurs across interleaved executions and mid-flight Coordinator recoveries
      And the root WorkflowNet exits with the exact canonical twenty-one-item Context and passes causal replay confluence

  Rule: Guarded conflict branching isolates Control ports and diagnoses unmatched Tokens as Stuck

    @SIM-09 @DST
    Scenario: Dynamic guarded branching executes matched paths with zero Control payload leak and reports Stuck on unmatched GuardTags
      Given a guarded branching WorkflowNet embedding a three-path guarded composite behind a downstream Control PortKind gate and a parallel Dependency PortKind lane
      When a seeded simulation worker dynamically selects Alpha, Beta, Gamma, an unmatched router GuardTag, or an unmatched Control GuardTag under chaos faults
      Then each matched path executes only its single selected branch Transition without conflict and exits with only Dependency Context items
      And each unmatched GuardTag halts cleanly in Stuck with the exact unmatched Token rather than hanging in Idle
      And both completed and Stuck EventLog snapshots pass causal replay confluence

  Rule: Capacity saturation and ranker policies preserve admission bounds and canonical Context

    @SIM-10 @DST
    Scenario: Differential policy sweep across capacity 1, 2, 4 and both rankers preserves Context and replay confluence
      Given a four-branch fan-out-join WorkflowNet with descending branch CapabilityId values
      When the Scheduler stress scenario executes the same seed under capacity 1, capacity 2, and capacity 4 with both causal-FIFO and capability-priority rankers under chaos faults
      Then causal-FIFO and capability-priority rankers select distinct submission orders when Created Jobs compete for capacity
      And Blocked triggers accurately while the admitted Job count stays less than or equal to capacity on every tick
      And every policy configuration completes with the exact same canonical Context and passes causal replay confluence

  Rule: ArtifactStore enforces five-state availability fault injection and payload size bounds

    @SIM-11 @DST
    Scenario: ArtifactStore fault injection exercises all five availability modes and byte limits
      Given an ArtifactStore configured with a bounded byte cap
      When ArtifactStore chaos testing stores seeded payloads, checks deduplication, overrides every availability mode, clears overrides, and submits an oversized payload
      Then lookups return Available, TransientlyUnavailable, DurablyMissing, Invalid, and Redacted with zero silent data corruption
      And clearing an override restores the exact stored byte sequence
      And oversized payloads fail closed with a payload-too-large error

  Rule: Live CLI and OpenResponses adapters fail closed under seeded chaos and Coordinator recovery

    @SIM-12 @DST
    Scenario: CLI and OpenResponses workers survive transport, HTTP, malformed payload, and cancel chaos across Coordinator recovery
      Given an adapter chaos WorkflowNet with a main path proposing dynamic Splices and three isolated Terminal side-branches
      When CLI adapter chaos fuzzes agy and codex process outputs and LLM adapter chaos fuzzes OpenResponses HTTP responses under mid-flight Coordinator recovery
      Then malformed JSON, refusals, and invalid inline WorkflowNets fail side-branch Jobs with validation rejection
      And non-zero exits, spawn failures, provider errors, and HTTP 429 or 500 fail side-branch Jobs with capability error while HTTP 408 and transport timeouts fail with timed-out failure
      And pre-execution cancellation admits Job cancellation with zero subprocess or HTTP calls
      And every Session completes with the exact canonical Context and passes causal replay confluence

  Rule: Continuous multi-scenario chaos sweeps verify every simulation world end to end

    @SIM-13 @DST
    Scenario: Continuous chaos sweep runs every scenario track with per-tick invariants and replay confluence
      Given chaos faults across hierarchical demo, deep hierarchy, guarded branching, Scheduler stress, ArtifactStore chaos, and CLI and OpenResponses adapter chaos
      When the continuous chaos sweep executes consecutive seeds across every scenario track
      Then every seed satisfies every invariant check, exact canonical Context or Stuck diagnosis, and randomized causal replay confluence
      And aggregate sweep metrics confirm crashes, store faults, retries, cancel races, Splices, Stuck diagnoses, Blocked ticks, and adapter and ArtifactStore faults all execute cleanly

  Rule: Transient EventLogStore persistence faults preserve store parity and worker report durability

    @SIM-14 @DST
    Scenario: Fault-injecting EventLogStore injects transient persistence failures while preserving store parity and canonical replay
      Given a fault profile with store fault injection at 100 percent and a fault-injecting EventLogStore capping consecutive faults
      When the hierarchical Splice simulation executes under transient accepted and rejected persistence errors
      Then store parity holds on every failed and succeeded tick with exhaustive StoreFailureClass classification
      And pending worker reports remain durable across retries until persisted
      And the Session completes with the exact canonical Context and passes causal replay confluence

  Rule: Oversized inline WorkflowNet expansions trigger Splice rejection cleanly under chaos

    @SIM-15 @DST
    Scenario: Oversized inline expansions and concurrent place-limit overflow reject via Splice rejection without crashing
      Given chaos faults with oversized Splice injection enabled and a two-branch concurrent Splice overflow WorkflowNet
      When the simulation injects maximum-place inline expansions on isolated Terminal side-branches and races two half-capacity inline WorkflowNets
      Then Coordinator admits a Splice-rejected Fact for place-limit overflow without crashing or corrupting the active Revision
      And every Session completes cleanly under transient store faults and mid-flight Coordinator recovery
      And every EventLog snapshot passes exhaustive fifteen-field state-fingerprint replay confluence

  Rule: Parametric generated WorkflowNets satisfy differential policy equivalence and bimodal chaos

    @SIM-16 @DST
    Scenario: Randomly generated compositional WorkflowNets survive bimodal faults, hostile workers, and differential policies
      Given a seeded constructive generator composing sequences, fan-out-joins, guarded branches, nested composites, control-only transitions, multi-port same-place joins, bounded feedback loops, and adversarial Splices
      When generated-workflow chaos executes sixty generated worlds under bimodal fault sampling, variable-latency hostile worker delivery, and randomized capacity and ranker policies
      Then every Job-submitted tick passes ranked-prefix verification and every tick preserves step invariants and EventLogStore parity
      And every generated world matches its clean alternate-policy reference Context at root exit
      And every mid-flight and final EventLog snapshot passes exhaustive fifteen-field state-fingerprint replay confluence

  Rule: Compiled TaskGraph plans execute confluently across filters, capacities, and YAML fuzzing

    @SIM-17 @DST
    Scenario: Randomized TaskGraph plans round-trip YAML, compile to WorkflowNets, and preserve capacity equivalence
      Given a seeded acyclic TaskGraph generator covering chains, diamonds, multi-root forks, multi-leaf joins, mixed TaskStatus values, and hostile YAML mutations
      When plan-to-Petri chaos parses YAML, rejects malformed YAML and invalid task structures fail-closed, compiles filtered subgraphs, and executes them under bimodal faults and differential capacities
      Then every compiled WorkflowNet retains declared Dependency ports while provenance-aware joins preserve declared causal order and exact duplicate-free Context retention identically across capacity 1 and capacity 4
      And every EventLog snapshot passes Context-checked replay confluence

  Rule: Durable on-disk persistence preserves non-persistent store parity and fails closed on corruption

    @SIM-18 @DST
    Scenario: File-backed EventLog and Context logs survive mid-flight disk reopens and reject on-disk corruption
      Given a hierarchical Splice simulation backed by real durable disk persistence
      When file-store chaos drops and reopens Coordinator mid-flight, saves and reloads contexts.json, and injects unacknowledged torn trailing lines, complete-line corruption, unknown fields, duplicates, and OS lock contention
      Then the reopened disk stores match a non-persistent EventLogStore twin identically and pass Context-checked replay confluence
      And unacknowledged incomplete trailing lines auto-truncate cleanly on writable open while every complete-line corruption and lock-contention probe fails closed without corrupting durable state

  Rule: Concurrent CLI and OpenResponses adapters preserve parallel execution and cancel retries

    @SIM-19 @DST
    Scenario: Concurrent CLI and OpenResponses workers survive parallel polling, routing, and cancel retries
      Given a three-way parallel WorkflowNet with three isolated Terminal side-branches and a capability task router mixing synthetic and routed CLI capabilities
      When concurrent CLI and LLM adapter chaos inject transient kill and cancel errors, spawn failures, mid-flight Coordinator recovery, and threaded spawner runs
      Then multiple Jobs execute concurrently in flight while pending cancel retries terminate cleanly on subsequent ticks
      And every Session completes with the exact canonical Context and passes Context-checked replay confluence

  Rule: ProcessControlPort fault injection preserves Coordinator safety and replay confluence

    @SIM-20 @DST
    Scenario: Simulated ProcessControlPort exercises kill, permission, probe, reap, abort, and init-cleanup faults through Coordinator
      Given a WorkflowNet combining delivered and broken-pipe stdin main branches with four isolated Terminal side-branches running through a standard process runner, an injectable ProcessControlPort, concurrent CLI workers, an injectable clock, and Coordinator
      When process-control chaos injects transient and permanent kill errors, permission-denied zombie-only and live-member group kills, inconclusive and restricted-visibility group probes, reap-window errors, managed-abort retry exhaustion, and stream init-cleanup failures under chaos faults
      Then every Coordinator tick preserves step invariants while unconfirmed stops retain Scheduler capacity until confirmed termination witnesses arrive
      And every Session completes with the canonical Context and passes Context-checked replay confluence

  Rule: ProcessControlPort DST verifies setsid containment across tiers

    @SIM-21 @DST
    Scenario: Simulated ProcessControlPort verifies both ContainmentTiers with setsid
      Given a WorkflowNet with main branches and setsid Terminal side-branches
      When setsid containment chaos executes both ContainmentTiers
      Then FullContainment stops every setsid escapee with Contained witnesses
      And ProcessGroupOnly reports EscapeDetected or UnverifiedProcessGroupOnly
      And every Session completes with canonical Context and replay confluence

  Rule: Child environment isolation DST oracle verifies forwarding boundaries and provider isolation

    @SIM-22 @DST
    Scenario: Seeded child environment chaos verifies ChildEnvPolicy decisions, bounds, worker hand-off, and real child environments
      Given seeded environment variable names across baseline, operational profile, secret-shaped, near-miss, and invalid classes
      When the child environment isolation oracle validates generated ChildEnvPolicy configurations, JSON round trips, provider defaults, worker policy hand-offs, and child process environments against an independent specification model
      Then every secret-shaped variable reaches a child only when declared in explicit opt-in secrets
      And sibling providers stay isolated for both secret-shaped and custom declared secret names while codex isolates its home directory variable from agy
      And collection bounds fail closed during construction and streaming JSON deserialization while real child environments match the model with zero secret leaks

  Rule: Independent three-seed separation isolates workflow, schedule, and fault streams with per-dimension shrinking

    @SIM-23 @DST
    Scenario: Three-seed simulation triples isolate workflow topology, schedule policy, and fault streams and shrink each dimension independently
      Given an explicit three-seed simulation triple with distinct workflow, schedule, and fault seeds
      When generated worlds and hierarchical splice simulations execute while varying one seed dimension at a time and shrinking failing triples
      Then varying only the fault seed preserves the generated WorkflowNet topology and scheduler policy identically while changing injected faults
      And varying only the schedule seed preserves the generated WorkflowNet topology identically while independently exploring scheduling policies
      And per-dimension shrinking converges monotonically to the exact minimal failing three-seed triple while preserving the normalized failure class rather than substituting a different error class, with structured reporting in simulation and sweep reports

  Rule: Strict default DST oracles fail closed on cancel lineage, splice isolation, worker ownership, stranded jobs, secret echo, working directory, and fault-fired floors

    @SIM-24 @DST
    Scenario: Strict default simulation oracles reject injected defects and pass across chaos runs
      Given strict default DST oracles enabled across simulation drivers and negative-control defect fixtures
      When chaos simulations run alongside negative-control probes for cancel lineage, splice revision collision, worker ownership retention, stranded non-terminal Jobs, partial-secret echo and exact redaction, typed simulated-crash sentinels, real ENOSPC exhaustion verification, process-group and scoped-path leak isolation, stale-success expansion release, working directory mismatch, and under-fired fault sweeps
      Then every valid chaos simulation satisfies all strict default oracles cleanly
      And every negative-control defect fails closed with its exact typed oracle error while unrelated panics are never swallowed as simulated crashes

  Rule: Tier 0 direct reference models and precondition-aware kernel fuzzing enforce boundary conformance

    @SIM-25 @DST
    Scenario: Tier 0 Petri, EventLog, Context, and Scheduler models and targeted kernel refusal fuzzing satisfy independent reference contracts
      Given seeded Tier 0 conformance models for PetriNet, EventLog, Context, and Scheduler alongside a precondition-aware kernel refusal fuzzer
      When each Tier 0 model executes randomized operations, boundary cap checks, and persistence rollback probes across bounded seed windows
      Then PetriNet firing and splice rewrites match the independent multiset model while invalid nets and depth overflows fail closed
      And EventLog causal depths, rejected-set saturation, and restore paths match the independent causal model identically
      And Context joins, ContextStore bijections, Scheduler four-state dispositions, and targeted kernel refusals preserve state fingerprints and replay confluence

  Rule: Grammar-aware YAML round-trips, exact plan-DAG Context oracles, and Atlas routing/SDLC conformance hold under seeded chaos

    @SIM-26 @DST
    Scenario: Grammar-aware YAML, structured plan-DAG exact Context oracle, and Atlas routing and SDLC patterns satisfy independent models
      Given seeded grammar-aware YAML plans, hostile YAML mutations, diverse TaskGraph topologies, and randomized Atlas RoutingPolicy configurations
      When the plan-grammar, plan-DAG exact Context, and Atlas combinator and routing tracks execute across bounded seed windows
      Then every grammar-rendered plan YAML round-trips identically while hostile YAML fails closed with deterministic diagnostics
      And every compiled TaskGraph topology preserves permutation invariance, filter parity, and exact independent lineage Context equality under clean and chaos runs
      And Atlas combinators, multi-version catalogs, RoutingPolicy resolution, WorkflowCostSummary identities, and built-in SDLC patterns satisfy every algebraic law

    @SIM-27 @DST
    Scenario: Durable file-store multi-crash recovery, power-loss disk modeling, torn trailing log lines, and artifact-store parity fail closed
      Given a durable on-disk SessionPersistence directory with an EventLog, ContextStore log, and content-addressed artifact store
      When multi-crash disk reopen sessions, sync-probe power-loss recordings under Posix and journaled directory ordering, torn trailing JSONL probes, artifact parity writes, and hostile filesystem damage probes execute across bounded seed windows
      Then every multi-crash and sampled power-loss disk state preserves all acknowledged Facts, recovers cleanly with replay confluence and zero stranded jobs, and refuses to excuse unrelated non-storage errors behind a failed sync
      And torn trailing JSONL lines are detected and healed with exact log parity while tampered artifact digests, directory blockers, oversized blobs, and unsupported future format versions fail closed
      And every valid artifact payload reads identically across the writable file store, memory reference store, and read-only reopened store

    @SIM-28 @DST
    Scenario: Simulated-clock deadlines, virtual-time orphan draining, ordered per-job reports across worker replacement, real child stop confirmation, cancel tokens, provider JSON edge cases, and Coordinator misuse boundaries hold
      Given simulated-clock worker deadlines, a simulated DrainWaitPort driving virtual-time OrphanPool drains without wall-clock sleeps, an ordered per-job report decorator with worker crash-and-replacement recovery and cancel-token enforcement, bounded real child process providers, provider wire parsers, and Coordinator recovery misuse probes
      When the clock-deadline, port-lifecycle orphan-drain, ordered-report cancel-token, real-process stop-confirmation, provider JSON edge, and Coordinator misuse tracks execute across bounded seed windows
      Then deadlines never time out early, never succeed after timeout, hold worker ownership until stop confirmation, honor routed working directories, and avoid echoing full or partial secrets
      And virtual-time OrphanPool draining drives bounded retry backoffs to completion without real sleeps, real child processes confirm stop termination with isolated process-group leak checks, and replaced ordered-report workers resume per-job cursors cleanly after refusal
      And out-of-order reports buffer up to capacity and deliver in strict ascending order while mismatched cancel acknowledgements and Coordinator misuse calls fail without mutating accepted state, and all forwarding simulation WorkerPort wrappers implement required port methods explicitly with zero silent fail-open defaults
      And valid provider JSON envelopes parse identically while hostile JSON payloads reject deterministically without leaking secrets

  Rule: Concurrent multi-Session colored PetriNet execution preserves per-Session isolation, reverse ContextId ownership, crash recovery, and replay confluence under seeded chaos

    @SIM-29 @DST
    Scenario: Multi-Session colored PetriNet chaos verifies concurrent execution, per-Session pause and cancellation isolation, monotonic head Context updates, and causal replay confluence
      Given three concurrent Sessions threaded through one shared fan-out and fan-in WorkflowNet under bounded capacities 1 and 4 with seeded store faults, delivery reordering, and mid-flight Coordinator crash recovery
      When the second Session pauses with per-Session SteeringGuidance and resumes, the third Session cancels mid-flight, and the first Session performs a monotonic head Context update before completion
      Then every tick preserves total reverse ContextId ownership and Session head invariants with zero cross-Session SteeringGuidance leakage
      And both capacities converge to identical completed Session head Contexts, cancelled third Session state, and randomized causal replay confluence

  Rule: A requested seed window reaches every seeded simulation track, and a failure names the seed that reproduces it

    @SIM-30 @DST
    Scenario: Seeded tracks run exactly the requested seed window and report each failing seed
      Given a requested window with a start seed, a seed count, and a confluence trial count
      When every seeded simulation track runs over the window
      Then each track sweeps each seed in the window one time and no seed outside it
      And no seed waits for a real disk sync, unless its track puts its own sync in place
      And a defect that only some seeds reach fails the track when the window contains those seeds, and passes when it does not
      And a failed track states the number of failed seeds and, for the first eight, the command that replays the seed and whether the seed fails again when it runs alone
      And a window of ten or more seeds in which the sweep fires too few faults fails with the command that replays the whole window
      And a partial, malformed, or out-of-range window stops the run before any seed runs
      And each track that finishes the window records the window, elapsed duration, and whether it passed or failed

  Rule: Opening the logs of a Session never damages or replaces a file, whatever fails during the open

    @SIM-31 @DST
    Scenario: A failed open of the Session logs leaves the directory as it was
      Given a Session directory where each log is absent, complete, or ends in a torn line
      When a sync fails, another process replaces a log or the directory, the directory becomes read-only, or the caller refuses the open
      Then the open fails with the error of its cause
      And every earlier file keeps its bytes, except that the torn end of a line can be gone
      And no new log or temporary file stays, and a file of another process is not changed
      And only an open that cannot remove its new file leaves it, without any line, and says that the repair failed
      And after a fault without a replacement, the same directory opens with exactly its complete lines

  Rule: An OpenResponses answer that arrives as an event stream is accepted only whole

    @SIM-32 @DST
    Scenario: A stream gives the exact answer or the failure of its fault
      Given a provider that streams an answer as whole output, finished items, text deltas, or a tool call
      When the stream is split at any character and one fault can cut it, break an event, or report an error
      Then a whole stream gives the exact answer, tool calls, token counts, and cost in both worker ports
      And a stream that has a fault fails its Job with the FailureKind of that fault
      And a stream that is whole but has a wrong answer fails its Job, and its tokens and cost still count
      And a Job that fails for another reason adds no tokens and no cost to the totals

  Rule: An inactivity limit stops a CLI worker process only for silence

    @SIM-33 @DST
    Scenario: Silent processes are stopped at the limit and active ones are not
      Given CLI worker processes on a virtual clock with a hard time limit and an optional inactivity limit
      When they write output, stay silent, get heartbeats, end, or refuse a kill, close to either limit
      Then a process that is silent for the whole inactivity limit is killed at that poll and its Job fails as TimedOut
      And a process with new output or a heartbeat inside the inactivity limit runs until the hard limit
      And a Job stays owned and unreported while the kill of its process is refused
      And the telemetry gives the exact output bytes, elapsed time, and idle time of each Job

  Rule: A durable artifact is given back whole or with the reason why it is not

    @SIM-34 @DST
    Scenario: Damaged artifacts and failed syncs are never hidden
      Given an artifact directory with limits on the size of an artifact, the number of files, and their total size
      When artifacts are stored, damaged, linked, locked, stored again, and opened again in any order
      Then each artifact is given back whole, or as missing, invalid, or not readable at this time, as its damage says
      And an artifact is accepted only after its file and its directory are synced
      And a damaged artifact is never replaced, and an artifact that is missing can be stored again
      And a store never counts fewer files than its directory has, and accepts nothing past its limits
      And an open removes only the temporary files of processes that ended, and a store opened to read writes nothing

  Rule: A producer descriptor is read back exactly or refused with its reason

    @SIM-35 @DST
    Scenario: Descriptors from other versions and damaged descriptors are never misread
      Given producer descriptors in each format version, documents with one or more bad parts, and descriptors with changed bytes
      When each one is decoded directly and through the artifact store
      Then a good descriptor comes back the same, with the exact bytes of its prompt and instructions
      And a document from a later version is reported as unsupported, and each other bad document as invalid
      And the strict decoder accepts exactly the good documents that are written in the canonical form
      And a digest with an algorithm label is refused before format version 2

  Rule: A worker that sends many refused reports cannot fill the log or lose a good report

    @SIM-36 @DST
    Scenario: Refusals past a limit are dropped and told, and every good report is recorded
      Given a worker that sends reports with or without numbers, many of them refused, and a log with room for few or many refusals
      When the refusals of a Job or of the whole log reach their limit, and the coordinator dies between reports
      Then each report is settled one time and in order, and no good report is dropped
      And a refusal is stored while there is room for it, and the last one of a Job says that later ones are not stored
      And each dropped report is told with its Job, its reason, and the limit that it met

  Rule: Opt-in planted-defect canaries verify end-to-end DST hunting, witness logging, standalone replay, and babl-f reporting

    @SIM-37 @DST
    Scenario: Planted defects reachable only at a chosen seed fail in the target window, log a DstSeed witness, replay identically, and surface in babl-f report
      Given a disposable worktree with a planted defect reachable only at a chosen seed in a kernel, file store, or application track
      When continuous watch sweeps consecutive shared seed windows and executes the logged replay command and babl-f report
      Then the first seed window passes without triggering the planted defect
      And the target seed window fails with a DstSeed ReproWitness naming the track, failing seed, and replay command
      And executing the logged replay command reproduces the same track and seed failure
      And babl-f report surfaces the recorded DstSeed finding while disposable worktrees and temporary branches are removed on exit

  Rule: Preference rules change only as the evidence and the human rulings in the signal log say

    @SIM-38 @DST
    Scenario: Rulings on random evidence change claims and rules at once as a replay of the log does
      Given preference rules, and a log of observations, proposals and tensions from many sources
      When a person rules on claims that are open, decided, or unknown, with trade-offs, supersessions and mutation evidence
      Then a ruling that the lifecycle or the retirement gate forbids is refused and changes nothing
      And the rules after a recorded ruling are the rules that a replay of the written log gives
      And each open observation is in one cluster with its evidence, and proposals are scored by active rules only
      And each contested, foreign, or disconfirming signal is told as a challenge, also after it is decided
      And a rule may retire only for a stronger replacement that was tested and let no mutant survive

  Rule: Extra arguments of a provider command never set what Symbiote sets itself

    @SIM-39 @DST
    Scenario: Lists of extra arguments are refused if one is hostile, and reach the command unchanged if not
      Given lists of extra arguments in many spellings, of which it is known if they set the mode, model, directory, prompt or output
      When each list is given in code and in a JSON configuration, and a job runs with it
      Then a list with one hostile argument is refused by both, and no error shows its value
      And a harmless list of at most 64 arguments comes last in the command, complete and in order
      And the rest of the command and the recorded model are those of the configuration

  Rule: A worker keeps a Job until the stop of its run is confirmed

    @SIM-40 @DST
    Scenario: Queued Jobs of the one-at-a-time workers end once, in time, and only after a confirmed stop
      Given a queue of Jobs for the CLI worker and the same queue for the Open Responses worker, with deadlines and cancels
      When runs answer, fail, use up their time, or fail while their process or exchange may still live
      Then a Job that is cancelled, or past its deadline at its turn, is never started
      And each other run gets the time left to its deadline, or the configured timeout if that is shorter
      And a Job without a confirmed stop stays owned and unreported while the Jobs behind it run
      And it ends once after the stop is confirmed, with the reason of its failed run

  Rule: The stop of a run in a leaf cgroup is confirmed only when the leaf is empty and removed

    @SIM-41 @DST
    Scenario: Leaf cgroups with slow deaths and filesystem faults never give an early or a wrong claim
      Given leaf cgroups whose killed members take time to die, on a filesystem with a limited number of faults
      When a leaf is attached, killed, probed, cleaned, removed from outside and dropped in any order, or holds the child of a process runner
      Then a probe says what the leaf holds, or fails
      And a leaf counts as cleaned up only if its directory is gone, and a refused cleanup changes nothing
      And a leaf whose attachment fails refuses re-attachment and remains eligible for cleanup until its directory is removed, while a failed prepare removal reports the leftover directory
      And an output or a confirmed stop comes only after the last member died and the leaf was removed
      And full containment is claimed only for a child that started inside its leaf
      And the stop of each run is confirmed in the end

  Rule: Reports of one Job settle once and in order, whether their workers number them or not

    @SIM-42 @DST
    Scenario: Workers with and without report numbers take one Job over from each other
      Given Jobs whose reports come first without numbers, then with numbers from 1, then without again, with each part possibly empty
      When another worker takes over after a crash or a swap, sends its reports again, loses an acknowledgement, or gives a used number to another report
      Then each report is settled exactly once and in order
      And the store holds exactly the cursor after the last number of each Job, and none for a Job without numbers
      And a second report with a used number is dropped with its number, and with whether the first one was recorded
      But it is dropped without a word if the first one was refused, and the coordinator died or settled other reports after that

  Rule: A cancelled Job ends only when its worker says so, or at its own deadline

    @SIM-43 @DST
    Scenario: Cancelled Jobs whose workers end late or not at all are neither forgotten nor ended early
      Given up to three running Jobs with one simulated clock, some with a deadline
      When they are cancelled, acknowledge the right or a wrong request, and send their ends early, late, twice or not at all, and the Coordinator dies now and then
      Then an acknowledgement counts only for a running Job and with the request of that Job, and the Job can't succeed after it
      And an acknowledged Job fails as timed out exactly from its deadline on
      And a tick without progress fails as overdue exactly from the end of the wait on, which starts again on recovery, and changes nothing
      And each Job that did not end keeps its place in the admission count

  Rule: The run of a real child gives exactly what the child did

    @SIM-44 @DST
    Scenario: Seeded shell programs run as real children, and their exit, output and input are reported exactly
      Given shell programs that print pieces of any size on both streams, read, return or ignore their input, leave a descendant behind, and end with an exit code or by a signal
      When StdProcessRunner runs each of them directly, with a cancel flag, in the background, or on a thread
      Then the exit and the decoded output are the ones of the program
      But stderr may lack its end if a descendant holds the pipes or the machine gives its reader no time
      And a stream one byte over its limit is an error, and one at its limit is not
      And input counts as delivered if it was read, and as cut off if more was left than a pipe holds
      And neither the program nor its descendant is left when the run is over

  Rule: The watch neither forgets a failure nor leaves out a seed

    @SIM-45 @DST
    Scenario: Many runs of sym watch over one signal log keep each failure and the position of each commit
      Given a repository whose watched ref moves to newer and older commits, and whose sweeps pass, fail with or without a receipt, reach their time limit, or are interrupted
      When sym watch runs over it several times with one signal log, rulings and proposals are recorded between runs, git fails now and then, and some runs are killed
      Then the commands of each cycle run as planned, in a worktree of the commit that git named last
      And each sweep starts where the last finished sweep of its commit ended, and a commit gets no more cycles of commands in one run after three sweeps that broke without a finished one between
      And the log keeps all recorded rulings and proposals alongside the failures that each command reports, with an artifact that has its output
      And a kill loses nothing else than a torn last line
      And each run that ends reports what it did, and leaves no worktree and no target directory behind

  Rule: The commands that share the signal log can read each other

    @SIM-46 @DST
    Scenario: A mix of sym watch, sym review and sym babl-f keeps one signal log whole
      Given a repository in which sym watch, sym review and sym babl-f use the same signal log
      When they run in any order or at the same time, with rulings that may not be allowed, and kills that cut the last lines of a command at any byte
      Then each command uses that log, and sym watch and sym babl-f read what every other one wrote
      And a command adds exactly its own signals, with their content, and changes no earlier one, and a refused or reading command writes nothing
      And commands that run at the same time never write the same event identifier twice, with any contended writer refused cleanly and read-only commands still succeeding
      And the claims and preference rules that a later command sees follow from the rulings
      And each undecided observation has one proposal, which is recorded once

  Rule: A backtest changes something only for a result and an accepted rule

    @SIM-47 @DST
    Scenario: Many backtests over one repository and one signal log keep to what the detector and a person said
      Given detectors that find something, find nothing or are broken, commands that fail at any point, and rules that a person accepts, rejects or contests
      When sym babl-f backtest runs many times with one signal log, with and without a burn-down, while others save the rule file or propose the rule again
      Then a run has a result exactly if both detector runs worked, each command that counts worked, and the burn-down is allowed before and after them
      And the detector sees the parent and then the fix, each in a worktree of its own, with the rule file as it was at the start
      And a result adds one signal with what the detector told, and a run without a result adds none
      And a branch or a task is made only for a rule that was accepted for this candidate, and no other one changes
      And no worktree, target directory or copy of the rule file is left

  Rule: A review tells what the commits have, and nothing else

    @SIM-48 @DST
    Scenario: Many reviews of a branch that others commit to find what is in its commits
      Given commits with names, lines and kinds of changes that are hard to read in a diff, and more crates and tags than a signal can have
      When sym review runs many times with one signal log, while commands fail, patches are cut off and others commit
      Then a review has a result exactly if each command worked and the patch was whole
      And its files, crates, tags and findings are those of the commit, with the number of what was left out
      And each finding of a file names a file that has it, with the tags of that file
      And a result adds exactly its signals to the log, and a review without a result adds none

  Rule: Each signal of a run is saved, waits, or counts as not saved

    @SIM-49 @DST
    Scenario: Runs with jobs over their budgets share a signal log with other programs
      Given jobs that take too long, cost too much, fail, are cancelled or tried again, and a log that is free, in use or damaged
      When sym run-plan looks at its jobs many times while others open, use and close the log
      Then a job is one signal for its time and one for its cost, however often the run looks at it
      And each signal is in the log in the order of the events, waits for the log, or counts as not saved
      And the end of a run tells once how many signals are not saved, and nothing if all are
      And the signals of other programs and a damaged log stay as they are

  Rule: A review sees each changed file and each added line

    @SIM-51 @DST
    Scenario: The output of git is read for files with unusual names and lines
      Given changed files whose names and lines have spaces, quotes, control characters and parts that look like a header
      When sym review reads the list of names and the patch that git writes for them
      Then each file is there once with its status and old name, and each added line belongs to its file
      And the crates and requirement tags are those of the changed files and their added lines
      And an output that is cut or changed is refused

  Rule: A plan means the same in each form that YAML has for it

    @SIM-50 @DST
    Scenario: Plans are written in many forms, and with one thing that is wrong
      Given plans whose texts have the characters that matter to YAML, and the fields that dag-chart writes
      When each plan is written with each kind of quote, block, fold, escape, comment, marker and line end, and is read
      Then each form gives the same plan with the exact text of each field
      And a plan with one wrong key, field, value, dependency or character is refused for that thing

  Rule: A review pack is read as it is written, or refused

    @SIM-52 @DST
    Scenario: The manifest of a pack is written in many forms, and with one thing that is wrong
      Given review packs with rules, rubric files, detectors and reviewers whose texts have the characters that matter to YAML
      When each manifest is written with block and flow lists, quotes, comments and fields in any order, and is read
      Then each field is read as it was written, in order
      And a manifest with one missing, wrong, repeated or extra thing, or with a path out of the pack, is refused for that thing

  Rule: A printed failure of a DST sweep is not lost

    @SIM-53 @DST
    Scenario: The output of a failed sweep has failures of many tracks between other lines
      Given tracks of which some seeds or the whole window fail, with texts that look like parts of the line itself
      When sym watch reads the output that the tracks, cargo nextest and cargo xtask dst make together
      Then each printed failure has a signal with its seed and the command to run it again, or is counted as left out with its track
      And a line that is cut or has a wrong field is not read as a failure
      And the seed position moves only when each track finished the window of this sweep

  Rule: The babl-f commands do the same on a log in a file and in memory

    @SIM-54 @DST
    Scenario: Reports, proposals and rulings run on both kinds of log
      Given preference rules in a file, and a log in a file and one in memory with the same signals
      When sym babl-f reports, proposes and decides on both, after writers that died, syncs that failed and choices that must be refused
      Then each command gives the same answer or is refused on both, and both logs have the same signals
      And a refused command or a damaged preferences file changes nothing in the log

  Rule: A signal that was written stays when the power is lost

    @SIM-55 @DST
    Scenario: The commands that share a signal log run on a disk that loses its power again and again
      Given one signal log on a disk that keeps what was synced, and maybe a part of the rest
      When sym watch, reviews, proposals and rulings write to it and the power is lost at any sync, over several lives of the disk
      Then each disk has all signals of the commands that had ended, and only whole lines of the log besides a cut last one
      And the commands of the next life read that log and add to it

  Rule: The answer of a worker survives a long log and any split between reads

    @SIM-56 @DST
    Scenario: A simulated worker writes a log and diagnostics in separate streams
      Given a seed that chooses the turns, their answers and errors, and the sizes of the writes
      When the reader receives the log and diagnostics a piece at a time
      Then the last answer of the last turn or the reason it failed agrees with the generated case
      And a command longer than 4 MiB can be skipped but an answer that long is refused
      And the reader counts both streams including skipped commands and names the limit above 40 MiB

  Rule: A simulator process-group probe treats ended members as dead and fails closed on broken output

    @SIM-57 @DST
    Scenario: The process-group probe separates living members from ended ones and rejects unreadable output
      Given a valid process-group identifier from 1 through 2147483647
      And process table rows with living, ended, multi-thread Z or X, zero-thread, other-group, vanished, or malformed entries
      When the simulator probes the process group with one immediate process table read
      Then a group with no members or only single-thread Z or X members counts as dead
      And a group with any living member, or multi-thread Linux Z or X, counts as alive
      And valid rows for other groups or vanished processes do not change the verdict
      And Linux treats group 4294967295 as a vanished process if the thread count and state are valid
      And changing the row order does not change the probe result
      And Linux rejects group -1, other groups above 2147483647, and zero threads for a process that has not vanished
      And any row with a wrong dialect modifier or broken format returns a probe error
      And empty output, a missing line ending, a timeout, or a helper error fails closed beside living members
