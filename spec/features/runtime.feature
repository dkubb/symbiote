Feature: Steppable Runtime Coordinator and injectable effect boundaries
  The Runtime Coordinator advances a Session deterministically one tick at a
  time through injectable effect ports (EventLogStore, ContextStoreSink,
  WorkerPort, RuntimeEnv, ClockPort, and ArtifactStore) and PatternCatalog
  with zero async, network, or filesystem I/O.

  Rule: Coordinator executes atomic WorkflowNet Sessions to completion

    @RT-01
    Scenario: Coordinator drives an atomic WorkflowNet sequence from start to completion
      Given a Coordinator wired with an EventLogStore, PatternCatalog, WorkerPort, RuntimeEnv, Scheduler policy, and ContextStore
      And a two-Transition atomic WorkflowNet sequence
      When Session start installs the initial Context and ticks advance through Job creation, submission, running, and success reports
      Then each dispatched Job receives its derived EffectiveInput Context in sequence
      And every accepted Fact persists to EventLogStore
      And the final tick returns Completed with the root exit Token carrying the accumulated Context

  Rule: Coordinator enters and exits hierarchical composite ScopeInstances

    @RT-02
    Scenario: Coordinator enters a composite Transition with joined Dependency Context and exits back to the parent scope
      Given a parent WorkflowNet containing a composite Transition wrapping a child WorkflowNet
      And an outer Dependency Context alongside a Control Token
      When Coordinator ticks through composite entry, child Job execution, and composite exit
      Then composite entry derives the child entry Context strictly from Dependency Tokens
      And the child ScopeInstance runs isolated from the parent Marking
      And composite exit emits the child exit Token to the parent output Place until root Completed

  Rule: Coordinator resolves dynamic Splice proposals from PatternCatalog and inline workflows

    @RT-03
    Scenario: Coordinator admits pattern-reference and inline Splices and fails missing pattern references cleanly
      Given a PatternCatalog containing a versioned Pattern for dynamic expansion
      When a Running Job reports Succeeded with a pattern-reference or inline expansion proposal
      Then Coordinator admits the Splice under a strictly greater Revision and executes the spliced WorkflowNet
      And when a Running Job proposes a missing pattern reference, Coordinator fails that Job with validation rejection without crashing

  Rule: Coordinator enforces cooperative cancellation races and persists refusals

    @RT-04
    Scenario: Coordinator refuses a late success report after cancel acknowledgement and persists the rejected EventId
      Given a Running Job that receives a cancel signal and reports cancel acknowledgement
      When the WorkerPort then submits a stale success report followed by a cancelled failure report
      Then the cancel signal delivers cancellation to WorkerPort after persisting cancel-requested
      And the stale success report returns report-refused and persists its rejected EventId in EventLogStore
      And the Coordinator keeps executing and admits Job cancellation on the subsequent failure report

  Rule: Coordinator reconciles InDoubt Jobs and gates retries behind RetrySafetyEvidence

    @RT-05
    Scenario: Coordinator reconciles InDoubt Jobs, retries with RetrySafetyEvidence, and isolates late notifications
      Given a Submitted Job that moves to InDoubt
      When WorkerPort supplies RetrySafetyEvidence and Coordinator retries the Job
      Then the superseded Job moves to Retried and a fresh replacement Job executes under a new JobId
      And a late notification from the superseded Job persists without mutating any Marking
      And an InDoubt replacement Job that reports reconciled resumes Running and completes the Session
      And held unsequenced RetrySafetyEvidence repeats from an earlier doubt and repeated unsequenced worker in-doubt reports settle as already recorded without stranding active Jobs
      And when a swapped worker holds a refused or dropped report for an unowned Running Job, Coordinator preserves orphan Job watches so the next tick marks the Job InDoubt

  Rule: ArtifactStore enforces content-addressed digests and five-state availability

    @RT-06
    Scenario: ArtifactStore deduplicates payloads and reports all five availability states
      Given an ArtifactStore with content-addressed digest keys
      When identical payloads are stored and availability overrides are applied
      Then identical payloads return the same 32-character lowercase hexadecimal digest
      And lookup reports Available, TransientlyUnavailable, DurablyMissing, Invalid, and Redacted accurately

  Rule: Coordinator recovers deterministically from persisted EventLog snapshots after a crash

    @RT-07
    Scenario: Coordinator recovery replays accepted Facts, restores rejected EventIds, and advances RuntimeEnv
      Given a Session that persists accepted Facts and a refused EventId before a mid-flight crash
      When a fresh Coordinator recovers from the persisted EventLogStore
      Then execution state replays to the exact pre-crash Marking and restores all rejected EventIds
      And RuntimeEnv advances strictly past every replayed EventId, JobId, ScopeInstanceId, and Revision
      And ticking the recovered Coordinator completes the Session with zero identifier collisions

  Rule: Coordinator surfaces Scheduler Blocked, Stuck, and Idle outcomes without mutating state

    @RT-08
    Scenario: Coordinator reports Idle before Session start, Blocked at full capacity, and Stuck on unmatched guarded Tokens
      Given a fresh Coordinator, a parallel Session at capacity 1, and a Session with an unmatched guarded Token
      When Coordinator ticks each Session
      Then the unstarted Coordinator returns Idle
      And the saturated Coordinator returns Blocked with exact admitted and queued counts
      And the unmatched guarded Session returns Stuck containing the unmatched data Token

  Rule: Coordinator mutates execution state only after EventLogStore persistence succeeds

    @RT-09
    Scenario: Failed EventLogStore persistence leaves execution state unchanged and replayable
      Given a Coordinator wired with an EventLogStore that fails accepted or rejected persistence
      When Session start, tick, cancellation, or Job retry encounters a store error
      Then Coordinator returns a store error without mutating execution state or dispatching unpersisted Jobs
      And a polled worker report remains buffered across transient EventLogStore failures until admission persists
      And subsequent ticks after a failed Session start stay Idle and keep the persisted EventLog replayable
      And retrying after the EventLogStore recovers completes the Session with replay parity

  Rule: Nested composite ScopeInstances execute Terminal side-branches identically to the root WorkflowNet

    @RT-10
    Scenario: Coordinator drains Terminal side-branches inside nested composite ScopeInstances before completion
      Given a WorkflowNet with a main Transition to exit and a side Transition to a Terminal Place
      When Coordinator executes that WorkflowNet at root, wrapped in one composite Transition, and wrapped in two nested composite Transitions
      Then every nesting depth dispatches and completes both the main Job and the Terminal side-branch Job before Completed
      And each nested child ScopeInstance reports Returned ScopeOutputState with Active ScopeDrainState while draining its side-branch
      And every ScopeInstance reports Returned ScopeOutputState and Drained ScopeDrainState at Completed with replay parity

  Rule: Coordinator resolves inadmissible pending Splices once via Splice rejection without looping

    @RT-11
    Scenario: Coordinator rejects oversized and concurrently overflowing pending Splices cleanly
      Given a Coordinator executing a Session whose Job succeeds with an oversized inline expansion exceeding the maximum Place limit
      When Coordinator ticks to resolve that pending expansion
      Then Coordinator admits a Splice-rejected Fact for place limit overflow with zero refused EventIds
      And pending expansions become empty so subsequent ticks return Idle instead of retrying infinitely
      And when two parallel Jobs propose individually valid expansions whose combined places exceed the maximum Place limit, Coordinator admits the first under Revision 2 and rejects the second cleanly
      And when a Terminal side-branch proposes an oversized expansion, Coordinator rejects it and still completes the Session with replay parity

  Rule: Coordinator derives EffectiveInput before Job submission and retires overflowing joins cleanly

    @RT-12
    Scenario: Coordinator retires an overflowing fan-in Job from Created and rejects incomplete ContextStore recovery
      Given a fan-out-join WorkflowNet whose parallel branches emit Dependency Contexts exceeding the Context item limit
      When Coordinator ticks to prepare the joined Created Job for submission
      Then Coordinator derives EffectiveInput before Job submission
      And Coordinator admits a Job-failed Fact with validation rejection from Created with zero leaked admission capacity
      And subsequent ticks return Idle without dispatching the Job or looping
      And when Coordinator recovery receives a ContextStore missing a referenced ContextId, recovery fails closed with an incomplete Context recovery error

  Rule: Coordinator refuses premature success and failure reports without killing active Jobs

    @RT-13
    Scenario: Premature success or Created failure reports leave active Jobs intact
      Given a Session with an active Job in Created, Submitted, or InDoubt phase
      When WorkerPort emits a failure report on a Created Job or a success report carrying a missing pattern reference or overflowing Context delta on a non-Running Job
      Then Coordinator returns report-refused with a typed ReportRefusalReason without mutating ContextStore
      And the active Job keeps its pre-report phase until it submits, reconciles to Running, and completes the Session

  Rule: Coordinator rejects overflowing composite joins once via composite entry rejection without starving healthy paths

    @RT-14
    Scenario: Overflowing or unpersistable composite join on a Terminal side-branch rejects cleanly and completes the main path
      Given a WorkflowNet whose Terminal side-branch joins two branches exceeding the Context item limit or durable store record limits into a Composite Transition alongside a healthy main path to exit
      When Coordinator ticks to process the ready Composite Transition
      Then Coordinator emits a composite-entry-rejected Command with a Context-limit, record-size, or invalid-record CompositeEntryRejectionReason once
      And the overflowing input Tokens are consumed without creating a child ScopeInstance or refusing an EventId
      And the healthy main path executes to Completed both at root and nested inside a composite ScopeInstance with replay parity
      And when Coordinator recovery receives a ContextStore missing a referenced ContextId, recovery fails closed with an incomplete Context recovery error

  Rule: Coordinator recovery rejects incomplete ContextStore snapshots before allocating new ContextIds

    @RT-15
    Scenario: Coordinator recovery fails closed when a stale ContextStore lacks a ContextId referenced by accepted Facts
      Given a fan-out-join Session where two parallel branches share ContextId 1 and the left branch persists Job-succeeded under ContextId 2
      When Coordinator recovery receives an earlier ContextStore snapshot that lacks ContextId 2
      Then Coordinator recovery returns an incomplete Context recovery error for ContextId 2 before constructing a Coordinator
      And recovering with the complete ContextStore preserves the left branch result and joins both branches cleanly

  Rule: Worker dispatch rejection terminates the Submitted Job on the next tick and releases admission capacity

    @RT-16
    Scenario: Dispatch rejection returns a worker error immediately and flushes capability failure on the next tick
      Given a fan-out-join Session with capacity 1 and two queued branch Jobs
      When WorkerPort dispatch rejects the first branch Job
      Then Coordinator persists only Job-submitted on that tick, records the pending dispatch failure, and returns a worker error
      And the next Coordinator tick flushes a Job-failed Fact with capability error so admission capacity drops to zero
      And clearing the dispatch rejection lets the queued sibling Job execute to Succeeded

  Rule: Durable on-disk persistence recovers mid-flight Sessions and fails closed on missing or corrupt Context snapshots

    @RT-17
    Scenario: Durable persistence recovers a mid-flight multi-Transition Session and fails closed on deleted or truncated contexts.json
      Given a durable Session directory holding event_log.jsonl and contexts.json for a three-Transition WorkflowNet Session
      When Coordinator executes the first Transition, saves contexts.json, drops Coordinator and stores, re-opens durable stores, and recovers
      Then ticking the recovered Coordinator to Completed produces the exact same canonical Context and replayable EventLog as an uninterrupted Session
      And deleting contexts.json or supplying a stale snapshot causes Coordinator recovery to fail closed with an incomplete Context recovery error
      And truncating contexts.json causes ContextStore loading to fail closed with a typed StoreError
      And reopening existing durable event_log.jsonl or contexts.jsonl files syncs them before replay, requires sync-proof log writers, and refuses further writes after a failed rollback cut

  Rule: Coordinator acknowledges worker reports only after durable persistence and reconciles unowned recovered Jobs

    @RT-18
    Scenario: Failed terminal report persistence recovers by durable redelivery or marks unowned Running Jobs InDoubt
      Given a Session whose Running Job emits a success report and encounters a store error on accepted persistence
      When Coordinator crashes and resumes via recovery with a retained durable-acknowledgement WorkerPort
      Then Coordinator ticks to poll the retained success report, acknowledges it only after persistence succeeds, and completes the Session
      When Coordinator crashes and resumes via recovery with a non-retaining WorkerPort or a fresh empty WorkerPort on durable disk persistence
      Then Coordinator ticks to detect Unknown WorkerJobOwnership and emits a Job-in-doubt Fact for the orphaned Running Job instead of stranding in Blocked
      And supplying RetrySafetyEvidence and retrying the Job completes the Session with replay parity

  Rule: Coordinator guards direct commands against buffered reports and owned worker Jobs

    @RT-19
    Scenario: Coordinator rejects direct commands while a pending worker report or Owned WorkerJobOwnership exists
      Given a Session whose Running Job has either a buffered pending worker report after a store error or Owned WorkerJobOwnership on WorkerPort
      When a caller marks that Job InDoubt directly
      Then Coordinator fails closed with a pending-worker-report or worker-still-owns-job error without mutating the Job phase
      And the subsequent Coordinator tick persists the buffered success report and completes the Session with replay parity
      And when an InDoubt Job has a buffered reconciled report after a store error, recording RetrySafetyEvidence and retrying the Job fail closed with a pending-worker-report error so the buffered reconciliation completes without superseding the Job
      And when WorkerPort still reports Owned WorkerJobOwnership for an InDoubt Job, unowned-Job commands fail closed through a single typed ownership-probe witness with a worker-still-owns-job error without consuming a replacement JobId or creating concurrent duplicate execution
      And when a Running Job has a buffered premature cancel acknowledgement whose refusal write failed with a store error, direct cancellation fails closed with a pending-worker-report error without notifying WorkerPort so flushing first preserves the refusal and permits racing success to complete the Session
      And when Coordinator recovers with a retained durable WorkerPort holding an unacknowledged report, direct commands before the first recovered tick fail closed with a pending-worker-report error until a tick flushes that report

  Rule: Coordinator reconciles unowned recovered CancelObserved Jobs to Cancelled and supports direct RetrySafetyEvidence ingress

    @RT-20
    Scenario: Recovered unowned CancelObserved Jobs finalize to Cancelled without entering InDoubt while direct RetrySafetyEvidence recording authorizes InDoubt retries
      Given a Session whose Running Job enters CancelObserved after cancellation and cancel acknowledgement before a crash
      When Coordinator recovers with Owned WorkerJobOwnership
      Then Coordinator ticks preserve CancelObserved until the worker delivers its terminal failure report or the CancelObserved bounding deadline expires to timed-out failure
      And when a CancelObserved Job has no expired bounding deadline and its clocked worker sends no terminal report within 30 seconds after acknowledgement, no-progress ticks fail with cancel-terminal-overdue while preserving CancelObserved and admission capacity until a terminal report arrives
      When Coordinator recovers with Unknown WorkerJobOwnership on a non-persistent store or durable disk persistence
      Then Coordinator ticks emit a Job-cancelled Fact directly without entering InDoubt or violating observed cancellation and release admission capacity
      And when an orphaned Running Job enters InDoubt on recovery, recording RetrySafetyEvidence and retrying the Job directly complete the Session with replay parity
      And the Coordinator can replace an unowned Failed Job with its own failure as evidence
      And the persisted worker report digest distinguishes a worker that answered not done from a capability error
      And WorkerPort declares required ownership, deadline, retention, session-binding, cursor-restore, steering, sequenced-report, and typed CancelSignal methods with zero silent fail-open defaults

  Rule: Coordinator recovery redelivers outstanding cancel signals before polling launches work

    @RT-21
    Scenario: Coordinator recovery idempotently redelivers outstanding cancel signals to retained workers while preserving buffered terminal reports
      Given a Session whose Submitted or Running Job persisted a cancel-requested Fact before a crash
      When Coordinator recovers with a retained WorkerPort holding the queued Job
      Then Coordinator recovery redelivers cancellation to WorkerPort before the first tick polls queued work so the retained worker emits cancel acknowledgement and Job cancellation without executing the Job
      And repeating Coordinator recovery across multiple restarts remains idempotent with zero duplicate reports or refused EventIds
      And when a retained WorkerPort already buffered a success report before the crash, redelivering cancellation preserves that buffered terminal report so ticking completes the Session
      And swapping in a retained pre-cancel WorkerPort redelivers outstanding cancel signals at the start of a tick before polling can execute queued work
      And when Coordinator crashed between persisting cancel acknowledgement or a terminal report and acknowledging the report, recovery acknowledges that already-persisted report cleanly with zero refused EventIds
      And numbered report cursor restoration ignores unnumbered reports so a newly swapped numbered worker keeps its first report without loss
      And a second report reusing an already-consumed sequence number across a worker swap is dropped as report-dropped instead of advancing the Job

  Rule: Coordinator binds retaining WorkerPorts to a durable Session binding and rejects cross-Session reuse

    @RT-22
    Scenario: Coordinator rejects mismatched retained WorkerPorts across recovery, Session start, and worker replacement without consuming foreign reports
      Given two distinct Sessions A and B whose Jobs both start at JobId 1, with either distinct SessionIds or equal SessionIds and distinct initial Contexts
      When Session A retains an unacknowledged success report for JobId 1 on a WorkerPort bound to Session A
      Then Coordinator recovery for Session B fails closed with a worker Session mismatch without polling, cancelling, or acknowledging Session A's WorkerPort
      And replacing Session B's WorkerPort with Session A's WorkerPort causes tick, cancellation, and InDoubt marking to fail closed with a worker Session mismatch
      And attaching Session A's WorkerPort to an unstarted Coordinator fails closed on Session start and tick without mutating Session A's WorkerPort
      And an unbound retaining WorkerPort that already holds dispatched, queued, in-flight, or buffered work fails closed with a dirty unbound worker error before mutating EventLogStore
      And identical independent runs persist their optional Session run salt in the session-started Fact so binding verification and recovery derive the same Session binding, reject foreign or unsalted workers without dropping live workers, and forbid post-start run-salt changes
      And recovering Session A with its own retained WorkerPort still consumes and completes Session A with replay parity

  Rule: Non-persistent EventLogStore enforces identical rejected-event count and reason-byte caps as file-backed storage

    @RT-23
    Scenario: Non-persistent EventLogStore refuses rejected events past count and reason-byte limits identically to file-backed storage
      Given a non-persistent EventLogStore and a file-backed EventLogStore configured with matching rejection bounds
      When rejected persistence records rejected EventIds up to the rejected-event count cap or reason-byte cap
      Then both stores accept rejections up to the exact cap and treat repeated rejected EventIds idempotently without double-counting
      And the first fresh EventId past either cap fails closed with a typed StoreError without mutating stored rejections
      And Coordinator caps stored refusals at 32 per Job with a 16-refusal soft limit and drops refused reports once per-Job or log refusal storage is full, persisting the sequence cursor, recycling the unused EventId, and recording valid reports behind them

  Rule: Coordinator acknowledges and drops capped terminal-job late notifications without exhausting the EventLog

    @RT-24
    Scenario: Late-notification flood from a terminal side-branch Job does not wedge a live Session or exhaust EventLog capacity
      Given a fan-out Session with a failed side-branch Job and a healthy main-branch Job
      When a hostile worker floods 70000 late-notification reports for the failed Job alongside healthy progress on the main branch
      Then Coordinator persists at most the per-Job late-notification cap for the failed Job
      And Coordinator acknowledges and drops excess capped terminal-job late notifications in bounded per-tick batches without consuming EventIds or rejected slots
      And premature late notifications for non-terminal, Succeeded, or unknown Jobs still refuse cleanly with report-refused
      And the healthy main branch completes the Session with replay parity

  Rule: Non-persistent and durable ContextStores enforce the identical Context byte limit by construction and observe 1x soft-limit crossings

    @RT-25
    Scenario: Coordinator handles oversized Contexts identically across non-persistent and durable stores
      Given both a non-persistent Coordinator and a durable Coordinator configured with the maximum Context byte limit
      When a caller attempts to construct an initial Context exceeding the maximum Context byte limit
      Then construction fails closed with a Context byte-limit-exceeded error before either Coordinator can write state
      And when a success report or a fan-in atomic Job exceeds the maximum Context byte limit, both Coordinators retire the Job durably with validation rejection without stranding pending reports, blocking cancellation or sibling Jobs, writing oversized Contexts, or dispatching oversized inputs
      And when a Terminal side-branch Composite Transition join exceeds the maximum Context byte limit, both Coordinators emit a record-too-large CompositeEntryRejectionReason once and complete the healthy main path

  Rule: Coordinator DrainOnly TickMode finishes in-flight Jobs without submitting new Jobs

    @RT-26
    Scenario: DrainOnly TickMode drains in-flight Jobs without submitting Created Jobs
      Given a parallel WorkflowNet Session with one Running Job and one queued Created sibling Job under capacity 2
      When Coordinator steps in DrainOnly TickMode
      Then Coordinator admits worker reports and structural transitions for the in-flight Job without submitting or dispatching the queued Created Job
      And once zero in-flight Jobs remain, DrainOnly TickMode reports Blocked with zero admitted Jobs and one queued Job rather than submitting new work
      And on a single-step Session whose final Running Job succeeds during drain, DrainOnly TickMode returns Completed with the root exit Token

  Rule: A completed Session draining a capped late-notification flood never emits Idle

    @RT-27
    Scenario: Completed Session drains more than 2000 capped late notifications without emitting Idle
      Given a completed fan-out Session whose failed side-branch Job already saturated the per-Job late-notification cap
      When more than 2000 excess late-notification reports arrive and Coordinator drains them across multiple ticks in Normal and DrainOnly TickMode
      Then Coordinator emits zero Idle outcomes and returns Completed with the root exit Token on every tick until the worker queue is empty
      And EventLog accepted and rejected counts stay unchanged with replay parity

  Rule: Durable event_log.jsonl, contexts.jsonl, and contexts.json carry explicit FormatVersion discriminators and version 3 cryptographic line digests

    @RT-28
    Scenario: Durable runtime logs and snapshots write FormatVersion 3 with SHA-256 line digests, load legacy version 0 through 2 golden fixtures, and reject corrupt digests or future versions
      Given checked-in golden fixtures for legacy version 0, version 1, version 2, current version 3, and unsupported future versions of event_log.jsonl, contexts.jsonl, and contexts.json
      When durable runtime stores persist a Session through SessionPersistence with an injectable TempIdPort and read-only or writable loaders open each fixture
      Then every newly written event_log.jsonl record, contexts.jsonl record, and contexts.json snapshot carries FormatVersion 3, appends a trailing chained cryptographic SHA-256 line digest to every JSONL record, and allocates temporary file names solely through the injected TempIdPort
      And legacy version 0, version 1, version 2, and current version 3 golden fixtures recover with identical Session state and Context entries while legacy fixtures report unchecked line-digest status
      And any version 3 JSONL record with a missing, malformed, or mismatched line digest, tampered byte, dropped non-final line, duplicated line, or swapped line fails closed with a corrupt-log StoreError while an unterminated torn final line remains classified separately as a torn trailing line
      And every unsupported future version fixture fails closed with an unsupported FormatVersion error

  Rule: Coordinator persists ProducerDescriptor and prompt artifacts in ArtifactStore before admitting Job submission

    @RT-29
    Scenario: Coordinator stores standing instruction, rendered prompt, and ProducerDescriptor content-addressed before submitting a Job and fails closed if artifact persistence fails
      Given a Coordinator wired with an ArtifactStore and a WorkerPort that supplies recorded producer provenance carrying provider, ModelName, standing instruction bytes, rendered prompt bytes, and versioned Pattern reference
      When Coordinator submits a Created Job
      Then Coordinator persists the standing instruction bytes, rendered prompt bytes, and canonical ProducerDescriptor payload in ArtifactStore before admitting Job submission
      And the accepted Job-submitted Fact carries the content-addressed ArtifactDigest matching the stored ProducerDescriptor
      And resolving that ArtifactDigest through ArtifactStore returns the identical ProducerDescriptor whose instruction and prompt digests resolve to the exact stored bytes
      When ArtifactStore rejects persistence before submission
      Then Coordinator returns an artifact store error without emitting a Job-submitted Fact or dispatching the Job

  Rule: Durable ArtifactStore and ProducerDescriptor preserve golden compatibility and content-address integrity

    @RT-30
    Scenario: Durable ArtifactStore resolves versioned ProducerDescriptor golden fixtures, decodes legacy Job-submitted logs, and detects corrupted or future-version artifacts
      Given checked-in golden fixtures for legacy Job-submitted logs without producer provenance, version 1 and version 2 Job-submitted logs with producer descriptor digests, and version 0, version 1, version 2, version 3, and unsupported future ProducerDescriptor payloads
      When durable runtime stores load the legacy, version 1, version 2, and version 3 fixtures through SessionPersistence and durable ArtifactStore
      Then the legacy Job-submitted log replays cleanly with absent producer provenance
      And the version 1 Job-submitted log replays its exact producer descriptor digest and resolves the matching version 1 ProducerDescriptor with absent prompt digest plus its stored instruction artifact through durable ArtifactStore
      And the version 2 Job-submitted log replays its exact producer descriptor digest and resolves the matching version 2 ProducerDescriptor plus its stored instruction and prompt artifacts through durable ArtifactStore
      And overwriting the persisted artifact file with mismatched bytes reports an invalid availability classification while an unsupported future ProducerDescriptor fails closed with an unsupported FormatVersion error

  Rule: Durable ArtifactStore guarantees directory durability on deduplication hits and validates directory health

    @RT-31
    Scenario: Durable ArtifactStore retries directory sync on deduplication hits after a failed sync and rejects unhealthy artifact directories fail-closed
      Given a durable ArtifactStore whose initial artifact write renamed the blob into place before directory sync failed
      When the caller retries storing the identical artifact bytes while directory sync still fails
      Then ArtifactStore fails closed without returning a durable digest
      When directory sync recovers and the caller retries storing the identical artifact bytes
      Then ArtifactStore syncs the artifact directory and returns the exact content-addressed ArtifactDigest
      And checking read-only artifact directory health accepts an absent or readable directory and fails closed when the path is a regular file, a dangling link, or an unreadable directory

  Rule: Durable ArtifactStore enforces calibrated per-artifact and aggregate file-count and total-byte bounds

    @RT-32
    Scenario: Durable ArtifactStore enforces calibrated per-artifact, aggregate file-count, and aggregate total-byte limits while permitting deduplication hits at capacity
      Given a durable ArtifactStore configured with calibrated default bounds and a second durable ArtifactStore configured with explicit file-count and total-byte limits
      When storing fresh artifacts up to the exact per-artifact, file-count, and total-byte ceilings
      Then every artifact within bounds persists cleanly and deduplication hits for already-stored bytes still succeed at exact capacity
      And any fresh artifact exceeding the per-artifact byte ceiling fails closed with payload-too-large without creating files
      And any fresh artifact exceeding the aggregate file-count or total-byte ceiling fails closed without creating files, including after reopening a populated artifact directory
      And a fresh artifact whose directory sync fails still counts toward the aggregate file-count and total-byte ceilings

  Rule: Durable ArtifactStore sweeps stale temporary crash leftovers safely on writable open

    @RT-33
    Scenario: Writable ArtifactStore sweeps dead-process temporary files on open while preserving live-process temps, symlinks, directories, unrelated files, and read-only immutability
      Given an artifact directory containing a valid artifact, a stale dead-process temporary artifact file, a live-process temporary artifact file, a link using a temporary artifact name, a directory using a temporary artifact name, and unrelated sibling files
      When opening the artifact directory read-only
      Then zero files are removed or modified
      When opening the artifact directory writable
      Then only the stale dead-process regular temporary artifact file is removed before aggregate usage accounting
      And Unix PID liveness probing without /proc uses a direct signal-0 system call without spawning an unbounded external helper process
      And the valid artifact, live-process temporary file, link target, link entry, directory entry, and unrelated files remain intact

  Rule: Read-only runtime file openers fail closed immediately on POSIX FIFOs and non-regular files

    @RT-34
    Scenario: Read-only durable loaders reject FIFOs and non-regular files at event log, context log, context snapshot, and artifact paths without blocking
      Given a durable Session directory with POSIX FIFOs or directories planted at event_log.jsonl, contexts.jsonl, contexts.json, and an artifact digest path
      When read-only durable loaders inspect each path
      Then event_log.jsonl, contexts.jsonl, and contexts.json fail closed immediately with typed StoreError values within bounded time
      And the artifact path reports an invalid availability classification immediately within bounded time without blocking

  Rule: Crash-recovery acknowledgment pins the historically resolved PatternRef version across PatternCatalog updates

    @RT-35
    Scenario: Retained versionless PatternRef success report acknowledges cleanly after pattern advances from v1 to v2 before recovery
      Given a Running Job whose Worker emits a Succeeded report proposing a versionless PatternRef for pattern P when PatternCatalog latest is v1
      And the Coordinator persists the JobSucceeded fact with the resolved v1 workflow and historical (P, v1) resolution metadata before crashing prior to worker acknowledgment
      When pattern P advances to v2 in PatternCatalog before recovery
      And a fresh Coordinator recovers from the persisted event log with the retained unacknowledged worker report
      Then recovery verifies the retained report against the persisted historical (P, v1) resolution instead of latest v2
      And the worker report is acknowledged cleanly with zero refused events and execution continues with the v1 spliced workflow

  Rule: Coordinator supports deterministic durable pause, bounded guidance injection, and resume steering

    @RT-36
    Scenario: Pausing admissions persists durable steering Facts, drains in-flight Jobs, buffers bounded steering guidance, and delivers queued guidance on resume
      Given a Coordinator running a sequential two-Job WorkflowNet with the first Job currently Running
      When the operator pauses admissions on the Coordinator and injects bounded SteeringGuidance values
      Then ticking drains the in-flight first Job to completion and materializes the second Job without submitting or dispatching it while Paused
      And attempting to inject guidance beyond the bounded queue capacity fails closed with a typed SteeringError
      When the operator resumes admissions and ticks the Coordinator
      Then the second Job is submitted and dispatched with the exact queued SteeringGuidance delivered in FIFO order and the queue clears on dispatch
      And Coordinator requests producer provenance with the exact queued SteeringGuidance before submission so recorded prompt artifacts match steered outbound prompts
      And the WorkflowNet completes cleanly with zero refused events

    @RT-37
    Scenario: Durable Paused admission state and queued SteeringGuidance survive durable EventLogStore crash recovery
      Given a Coordinator backed by a durable file EventLogStore running a sequential two-Job WorkflowNet with the first Job Running
      When the operator pauses admissions, injects two bounded SteeringGuidance values, drains the first Job to completion, and materializes the second Job
      And a fresh Coordinator recovers from the same durable file EventLogStore before resuming
      Then the recovered Coordinator reconstructs CoordinatorSteeringState Paused and both queued SteeringGuidance values in FIFO order without failing open to submit the second Job
      When the recovered Coordinator resumes admissions and ticks to completion
      Then the second Job receives both queued SteeringGuidance values in FIFO order, clears PendingSteeringGuidance, and finishes the Session cleanly with zero refused events

  Rule: Coordinator drives multiple concurrent Sessions through one shared WorkflowNet with per-Session isolation and durable crash recovery

    @RT-38
    Scenario: Durable multi-Session Coordinator recovers per-Session lifecycle, pause steering, guidance, and cancellation isolation across disk reopen
      Given a Coordinator backed by a durable file EventLogStore running three concurrent Sessions through one shared WorkflowNet
      When the second Session pauses admissions with per-Session SteeringGuidance, the third Session cancels and drains its Created Job, and the first Session succeeds and completes before crash recovery
      And a fresh Coordinator recovers from the same durable file EventLogStore
      Then recovery reconstructs SessionStatus Completed for the first Session, CoordinatorSteeringState Paused with intact SteeringGuidance for the second Session, and SessionStatus Cancelled for the third Session
      When the recovered Coordinator resumes the second Session and ticks to completion
      Then the second Session's Job receives its SteeringGuidance exclusively and transitions cleanly to SessionStatus Completed

  Rule: Coordinator executes bounded acyclic gate-loop WorkflowNets with feedback propagation, crash recovery, and causal replay

    @RT-39 @DST
    Scenario: Gate-loop WorkflowNets propagate gate failure Context across retries, block dependents on halt, and survive crashes with replay confluence
      Given randomized acyclic TaskGraphs compiled in GateLoop CompileMode with bounded MaxTaskTries
      When Coordinator executes the compiled WorkflowNets under mid-flight crash recovery, transient EventLogStore faults, and completion reordering
      Then failing an external gate routes structured gate failure Context into the next try's work Transition before passing and unblocking dependent PlanTasks
      And an unmatched provider outcome halts execution without running the task's external gate or unblocking dependent PlanTasks
      And exhausting MaxTaskTries halts cleanly without unblocking dependent PlanTasks
      And every work attempt, external gate check, and gate-pass transition matches the independent oracle and preserves Context-verified causal replay confluence
