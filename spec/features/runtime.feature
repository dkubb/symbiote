Feature: Steppable Runtime Coordinator and injectable effect boundaries
  The Runtime Coordinator advances a Session deterministically one tick at a
  time through injectable effect ports (EventLogStore, ContextStoreSink,
  WorkerPort, RuntimeEnv, ClockPort, plus standalone ArtifactStore) and
  PatternCatalog with zero async, network, or filesystem I/O.

  Rule: Coordinator executes atomic WorkflowNet Sessions to completion

    @RT-01
    Scenario: Coordinator drives an atomic WorkflowNet sequence from start_session to Completed
      Given a Coordinator wired with InMemoryEventLogStore, InMemoryPatternCatalog, a mock WorkerPort, DeterministicEnv, SchedulerPolicy, and ContextStore
      And a two-Transition atomic WorkflowNet sequence
      When start_session installs the initial Context and tick advances through CreateJob, SubmitJob, Started, and Succeeded reports
      Then each dispatched Job receives its derived EffectiveInput Context in sequence
      And every accepted Fact persists to EventLogStore
      And the final tick returns Completed with the root exit Token carrying the accumulated Context

  Rule: Coordinator enters and exits hierarchical composite ScopeInstances

    @RT-02
    Scenario: Coordinator enters a composite Transition with joined Dependency Context and exits back to the parent scope
      Given a parent WorkflowNet containing a composite Transition wrapping a child WorkflowNet
      And an outer Dependency Context alongside a Control Token
      When Coordinator ticks through EnterComposite, child Job execution, and ExitComposite
      Then EnterComposite derives the child entry Context strictly from Dependency Tokens
      And the child ScopeInstance runs isolated from the parent Marking
      And ExitComposite emits the child exit Token to the parent output Place until root Completed

  Rule: Coordinator resolves dynamic Splice proposals from PatternCatalog and Inline workflows

    @RT-03
    Scenario: Coordinator admits PatternRef and Inline Splices and fails missing PatternRef cleanly
      Given a PatternCatalog containing a versioned Pattern for dynamic expansion
      When a Running Job reports Succeeded with an ExpansionProposal::PatternRef or ExpansionProposal::Inline
      Then Coordinator admits the Splice under a strictly greater RevisionId and executes the spliced WorkflowNet
      And when a Running Job proposes a missing PatternRef, Coordinator fails that Job with ValidationRejected without crashing

  Rule: Coordinator enforces cooperative cancellation races and persists refusals

    @RT-04
    Scenario: Coordinator refuses a late Succeeded report after CancelAcknowledged and persists the rejected EventId
      Given a Running Job that receives request_cancel and reports CancelAcknowledged
      When the WorkerPort then submits a stale Succeeded report followed by Failed with Cancelled
      Then request_cancel delivers send_cancel to WorkerPort after persisting CancelRequested
      And the stale Succeeded report returns ReportRefused and persists its rejected EventId in EventLogStore
      And the Coordinator keeps executing and admits JobCancelled on the subsequent Failed report

  Rule: Coordinator reconciles InDoubt Jobs and gates retries behind RetrySafetyEvidence

    @RT-05
    Scenario: Coordinator reconciles InDoubt Jobs, retries with RetrySafetyEvidence, and isolates LateNotifications
      Given a Submitted Job that moves to InDoubt
      When WorkerPort supplies RetrySafetyEvidence and Coordinator invokes retry_job
      Then the superseded Job moves to Retried and a fresh replacement Job executes under a new JobId
      And a LateNotification from the superseded Job persists without mutating any Marking
      And an InDoubt replacement Job that reports Reconciled resumes Running and completes the Session

  Rule: ArtifactStore enforces content-addressed digests and five-state availability

    @RT-06
    Scenario: InMemoryArtifactStore deduplicates payloads and reports all five ArtifactStatus states
      Given an InMemoryArtifactStore with content-addressed ArtifactDigest keys
      When identical payloads are stored and availability overrides are applied
      Then identical payloads return the same 32-character lowercase hexadecimal ArtifactDigest
      And get reports Available, TransientlyUnavailable, DurablyMissing, Invalid, and Redacted accurately

  Rule: Coordinator recovers deterministically from persisted EventLogSnapshot after a crash

    @RT-07
    Scenario: Coordinator::recover replays accepted Facts, restores rejected EventIds, and advances DeterministicEnv
      Given a Session that persists accepted Facts and a refused EventId before a mid-flight crash
      When a fresh Coordinator recovers via Coordinator::recover from the persisted EventLogStore
      Then ExecutionState replays to the exact pre-crash Marking and restores all rejected EventIds
      And DeterministicEnv advances strictly past every replayed EventId, JobId, ScopeInstanceId, and RevisionId
      And ticking the recovered Coordinator completes the Session with zero identifier collisions

  Rule: Coordinator surfaces Scheduler Blocked, Stuck, and Idle outcomes without mutating state

    @RT-08
    Scenario: Coordinator reports Idle before start_session, Blocked at full capacity, and Stuck on unmatched guarded Tokens
      Given a fresh Coordinator, a parallel Session at Capacity 1, and a Session with an unmatched guarded Token
      When Coordinator::tick runs on each Session
      Then the unstarted Coordinator returns Idle
      And the saturated Coordinator returns Blocked with exact admitted_count and queued_count
      And the unmatched guarded Session returns Stuck containing the UnmatchedDataToken

  Rule: Coordinator mutates ExecutionState only after EventLogStore persistence succeeds

    @RT-09
    Scenario: Failed EventLogStore persistence leaves ExecutionState unchanged and replayable
      Given a Coordinator wired with an EventLogStore that fails persist_accepted or persist_rejected
      When start_session, tick, request_cancel, or retry_job encounters a StoreError
      Then Coordinator returns RuntimeError::Store without mutating ExecutionState or dispatching unpersisted Jobs
      And a polled WorkerReport remains buffered across transient EventLogStore failures until admission persists
      And subsequent ticks after a failed start_session stay Idle and keep the persisted EventLog replayable
      And retrying after the EventLogStore recovers completes the Session with replay parity

  Rule: Nested composite ScopeInstances execute Terminal side-branches identically to the root WorkflowNet

    @RT-10
    Scenario: Coordinator drains Terminal side-branches inside nested composite ScopeInstances before Completed
      Given a WorkflowNet built with with_terminal_branch containing a main Transition to exit and a side Transition to a Terminal Place
      When Coordinator executes that WorkflowNet at root, wrapped in one composite_step, and wrapped in two nested composite_steps
      Then every nesting depth dispatches and completes both the main Job and the Terminal side-branch Job before TickOutcome::Completed
      And each nested child ScopeInstance reports ScopeOutputState::Returned with ScopeDrainState::Active while draining its side-branch
      And every ScopeInstance reports ScopeOutputState::Returned and ScopeDrainState::Drained at Completed with replay parity

  Rule: Coordinator resolves inadmissible pending Splices once via RejectSplice without looping

    @RT-11
    Scenario: Coordinator rejects oversized and concurrently overflowing pending Splices cleanly
      Given a Coordinator executing a Session whose Job succeeds with an oversized Inline expansion exceeding MAX_PLACES
      When Coordinator::tick resolves that pending expansion
      Then Coordinator admits Fact::SpliceRejected with PlaceLimitExceeded and zero refused EventIds
      And pending_expansions becomes empty so subsequent ticks return TickOutcome::Idle instead of retrying infinitely
      And when two parallel Jobs propose individually valid expansions whose combined places exceed MAX_PLACES, Coordinator admits the first under RevisionId 2 and rejects the second cleanly
      And when a Terminal side-branch proposes an oversized expansion, Coordinator rejects it and still completes the Session with replay parity

  Rule: Coordinator derives EffectiveInput before SubmitJob and retires overflowing joins cleanly

    @RT-12
    Scenario: Coordinator retires an overflowing fan-in Job from Created and rejects incomplete ContextStore recovery
      Given a fan-out-join WorkflowNet whose parallel branches emit Dependency Contexts exceeding MAX_CONTEXT_ITEMS
      When Coordinator::tick prepares to submit the joined Created Job
      Then Coordinator derives EffectiveInput before Command::SubmitJob
      And Coordinator admits Fact::JobFailed with FailureKind::ValidationRejected from Created with zero leaked admission capacity
      And subsequent ticks return TickOutcome::Idle without dispatching the Job or looping
      And when Coordinator::recover receives a ContextStore missing a referenced ContextId, recovery fails closed with RuntimeError::IncompleteContextRecovery

  Rule: Coordinator refuses premature Succeeded and Failed reports without killing active Jobs

    @RT-13
    Scenario: Premature Succeeded or Created Failed reports leave active Jobs intact
      Given a Session with an active Job in Created, Submitted, or InDoubt phase
      When WorkerPort emits WorkerReport::Failed on a Created Job or WorkerReport::Succeeded carrying a missing PatternRef or overflowing Context delta on a non-Running Job
      Then Coordinator returns TickOutcome::ReportRefused without mutating ContextStore
      And the active Job keeps its pre-report JobPhase until it submits, reconciles to Running, and completes the Session

  Rule: Coordinator rejects overflowing composite joins once via RejectCompositeEntry without starving healthy paths

    @RT-14
    Scenario: Overflowing or unpersistable composite join on a Terminal side-branch rejects cleanly and completes the main path
      Given a WorkflowNet whose Terminal side-branch joins two branches exceeding MAX_CONTEXT_ITEMS or durable store record limits into a Composite Transition alongside a healthy main path to exit
      When Coordinator::tick processes the ready Composite Transition
      Then Coordinator emits Command::RejectCompositeEntry with CompositeEntryRejectionReason::ContextLimitExceeded, RecordTooLarge, or InvalidRecord once
      And the overflowing input Tokens are consumed without creating a child ScopeInstance or refusing an EventId
      And the healthy main path executes to TickOutcome::Completed both at root and nested inside a composite ScopeInstance with replay parity
      And when Coordinator::recover receives a ContextStore missing a referenced ContextId, recovery fails closed with RuntimeError::IncompleteContextRecovery

  Rule: Coordinator::recover rejects incomplete ContextStore snapshots before allocating new ContextIds

    @RT-15
    Scenario: Coordinator::recover fails closed when a stale ContextStore lacks a ContextId referenced by accepted Facts
      Given a fan-out-join Session where two parallel branches share ContextId 1 and the left branch persists JobSucceeded under ContextId 2
      When Coordinator::recover receives an earlier ContextStore snapshot that lacks ContextId 2
      Then Coordinator::recover returns RuntimeError::IncompleteContextRecovery for ContextId 2 before constructing a Coordinator
      And recovering with the complete ContextStore preserves the left branch result and joins both branches cleanly

  Rule: Worker dispatch rejection terminates the Submitted Job on the next tick and releases admission capacity

    @RT-16
    Scenario: DispatchRejected returns WorkerError immediately and flushes CapabilityError on the next tick
      Given a fan-out-join Session with SchedulerPolicy Capacity 1 and two queued branch Jobs
      When WorkerPort::dispatch returns WorkerError::DispatchRejected for the first branch Job
      Then Coordinator persists only Fact::JobSubmitted on that tick, records the pending dispatch failure, and returns RuntimeError::Worker
      And the next Coordinator::tick flushes Fact::JobFailed with FailureKind::CapabilityError so admission capacity drops to zero
      And clearing the dispatch rejection lets the queued sibling Job execute to Succeeded

  Rule: Durable on-disk SessionPersistence recovers mid-flight Sessions and fails closed on missing or corrupt Context snapshots

    @RT-17
    Scenario: SessionPersistence recovers a mid-flight multi-Transition Session and fails closed on deleted or truncated contexts.json
      Given a SessionPersistence directory holding event_log.jsonl and contexts.json for a three-Transition WorkflowNet Session
      When Coordinator executes the first Transition, saves contexts.json, drops Coordinator and stores, re-opens FileEventLogStore and ContextStore, and recovers via Coordinator::recover
      Then ticking the recovered Coordinator to Completed produces the exact same canonical Context and replayable EventLog as an uninterrupted Session
      And deleting contexts.json or supplying a stale snapshot causes Coordinator::recover to fail closed with RuntimeError::IncompleteContextRecovery
      And truncating contexts.json causes load_context_store to fail closed with StoreError::Backend

  Rule: Coordinator acknowledges worker reports only after durable persistence and reconciles unowned recovered Jobs

    @RT-18
    Scenario: Failed terminal report persistence recovers by durable redelivery or marks unowned Running Jobs InDoubt
      Given a Session whose Running Job emits WorkerReport::Succeeded and encounters StoreError on EventLogStore::persist_accepted
      When Coordinator crashes and resumes via Coordinator::recover with a retained durable-acknowledgement WorkerPort
      Then Coordinator::tick polls the retained WorkerReport::Succeeded via poll_durable_report, acknowledges it only after persistence succeeds, and completes the Session
      When Coordinator crashes and resumes via Coordinator::recover with a non-retaining WorkerPort or a fresh empty WorkerPort on on-disk SessionPersistence
      Then Coordinator::tick detects WorkerJobOwnership::Unknown and emits Fact::JobInDoubt for the orphaned Running Job instead of stranding in Blocked
      And supplying RetrySafetyEvidence and invoking retry_job completes the Session with replay parity

  Rule: Coordinator guards direct commands against buffered reports and owned worker Jobs

    @RT-19
    Scenario: Coordinator rejects direct commands while a pending WorkerReport or WorkerJobOwnership::Owned exists
      Given a Session whose Running Job has either a buffered pending_report after a StoreError or WorkerJobOwnership::Owned on WorkerPort
      When a caller invokes Coordinator::mark_in_doubt for that Job
      Then Coordinator fails closed with PendingWorkerReport or WorkerStillOwnsJob without mutating the JobPhase
      And the subsequent Coordinator::tick persists the buffered WorkerReport::Succeeded and completes the Session with replay parity
      And when an InDoubt Job has a buffered pending_report such as WorkerReport::Reconciled after a StoreError, Coordinator::record_retry_evidence and Coordinator::retry_job fail closed with PendingWorkerReport so the buffered reconciliation completes without superseding the Job
      And when WorkerPort::job_ownership still reports WorkerJobOwnership::Owned for an InDoubt Job, Coordinator::record_retry_evidence and Coordinator::retry_job fail closed with WorkerStillOwnsJob without consuming a replacement JobId or creating concurrent duplicate execution
      And when a Running Job has a buffered premature WorkerReport::CancelAcknowledged whose refusal write failed with StoreError, Coordinator::request_cancel fails closed with PendingWorkerReport without notifying WorkerPort so flushing first preserves the refusal and permits racing success to complete the Session
      And when Coordinator recovers with a retained durable WorkerPort holding an unacknowledged report, direct commands before the first recovered tick fail closed with PendingWorkerReport until tick flushes that report

  Rule: Coordinator reconciles unowned recovered CancelObserved Jobs to Cancelled and supports direct RetrySafetyEvidence ingress

    @RT-20
    Scenario: Recovered unowned CancelObserved Jobs finalize to Fact::JobCancelled without entering InDoubt while direct record_retry_evidence authorizes InDoubt retries
      Given a Session whose Running Job enters CancelObserved after request_cancel and WorkerReport::CancelAcknowledged before a crash
      When Coordinator recovers with WorkerJobOwnership::Owned
      Then Coordinator::tick preserves CancelObserved until the worker delivers its terminal failure report
      When Coordinator recovers with WorkerJobOwnership::Unknown on InMemoryEventLogStore or on-disk SessionPersistence
      Then Coordinator::tick emits Fact::JobCancelled directly without entering InDoubt or violating ObservedCancellationForbidsSuccess and releases admission capacity
      And when an orphaned Running Job enters InDoubt on recovery, invoking Coordinator::record_retry_evidence and Coordinator::retry_job directly completes the Session with replay parity

  Rule: Coordinator::recover redelivers outstanding CancelRequested signals before polling launches work

    @RT-21
    Scenario: Coordinator::recover idempotently redelivers outstanding CancelRequested to retained workers while preserving buffered terminal reports
      Given a Session whose Submitted or Running Job persisted Fact::CancelRequested before a crash
      When Coordinator recovers via Coordinator::recover with a retained WorkerPort holding the queued Job
      Then Coordinator::recover redelivers WorkerPort::send_cancel before the first tick polls queued work so the retained worker emits CancelAcknowledged and JobCancelled without executing the Job
      And repeating Coordinator::recover across multiple restarts remains idempotent with zero duplicate reports or refused EventIds
      And when a retained WorkerPort already buffered WorkerReport::Succeeded before the crash, redelivering send_cancel preserves that buffered terminal report so ticking completes the Session
      And swapping in a retained pre-cancel WorkerPort via worker_mut redelivers outstanding CancelRequested at the start of tick before polling can execute queued work
      And when Coordinator crashed between persisting CancelAcknowledged or a terminal report and calling acknowledge_report, recovery acknowledges that already-persisted report cleanly with zero refused EventIds

  Rule: Coordinator binds retaining WorkerPorts to a durable SessionBinding and rejects cross-Session reuse

    @RT-22
    Scenario: Coordinator rejects mismatched retained WorkerPorts across recovery, start_session, and worker_mut replacement without consuming foreign reports
      Given two distinct Sessions A and B whose Jobs both start at JobId 1, with either distinct SessionIds or equal SessionIds and distinct initial Contexts
      When Session A retains an unacknowledged WorkerReport::Succeeded for JobId 1 on a WorkerPort bound to Session A
      Then Coordinator::recover for Session B fails closed with WorkerSessionMismatch without polling, cancelling, or acknowledging Session A's WorkerPort
      And replacing Session B's WorkerPort via worker_mut with Session A's WorkerPort causes tick, request_cancel, and mark_in_doubt to fail closed with WorkerSessionMismatch
      And attaching Session A's WorkerPort to an unstarted Coordinator fails closed on start_session and tick without mutating Session A's WorkerPort
      And an unbound retaining WorkerPort that already holds dispatched, queued, in-flight, or buffered work fails closed with DirtyUnboundWorker before mutating EventLogStore
      And identical independent runs persist their optional SessionRunSalt in Fact::SessionStarted so verify_worker_binding, recover, and try_recover_with_context_sink derive the same SessionBinding, reject foreign or unsalted workers without dropping live workers, and forbid post-start with_run_salt changes
      And recovering Session A with its own retained WorkerPort still consumes and completes Session A with replay parity

  Rule: InMemoryEventLogStore enforces identical rejected-event count and reason-byte caps as FileEventLogStore

    @RT-23
    Scenario: InMemoryEventLogStore refuses rejected events past MAX_REJECTED_EVENTS and MAX_REJECTED_REASON_TOTAL_BYTES
      Given an InMemoryEventLogStore and a FileEventLogStore configured with matching rejection bounds
      When persist_rejected records rejected EventIds up to MAX_REJECTED_EVENTS or MAX_REJECTED_REASON_TOTAL_BYTES
      Then both stores accept rejections up to the exact cap and treat repeated rejected EventIds idempotently without double-counting
      And the first fresh EventId past either cap fails closed with StoreError::Backend without mutating stored rejections

  Rule: Coordinator acknowledges and drops capped terminal-job LateNotifications without exhausting the EventLog

    @RT-24
    Scenario: LateNotification flood from a terminal side-branch Job does not wedge a live Session or exhaust EventLog capacity
      Given a fan-out Session with a failed side-branch Job and a healthy main-branch Job
      When a hostile worker floods 70000 WorkerReport::LateNotification messages for the failed Job alongside healthy progress on the main branch
      Then Coordinator persists at most MAX_LATE_NOTIFICATIONS_PER_JOB Fact::LateNotificationRecorded events for the failed Job
      And Coordinator acknowledges and drops excess capped terminal-job LateNotifications in bounded per-tick batches without consuming EventIds or rejected slots
      And premature LateNotifications for non-terminal, Succeeded, or unknown Jobs still refuse cleanly via TickOutcome::ReportRefused
      And the healthy main branch completes the Session with replay parity

  Rule: In-memory and durable ContextStores enforce the identical MAX_CONTEXT_TOTAL_BYTES limit early

    @RT-25
    Scenario: Coordinator handles oversized Contexts identically across in-memory and SessionPersistence stores
      Given both an in-memory Coordinator and a SessionPersistence Coordinator configured with MAX_CONTEXT_TOTAL_BYTES
      When start_session receives an initial Context exceeding MAX_CONTEXT_TOTAL_BYTES
      Then both Coordinators fail early with RuntimeError::Context(ContextError::ByteLimitExceeded) without writing partial durable state
      And when WorkerReport::Succeeded or a fan-in atomic Job exceeds MAX_CONTEXT_TOTAL_BYTES, both Coordinators retire the Job durably with FailureKind::ValidationRejected without stranding pending reports, blocking cancellation or sibling Jobs, writing oversized Contexts, or dispatching oversized inputs
      And when a Terminal side-branch Composite Transition join exceeds MAX_CONTEXT_TOTAL_BYTES, both Coordinators emit CompositeEntryRejectionReason::RecordTooLarge once and complete the healthy main path

  Rule: Coordinator drain-only TickMode finishes in-flight Jobs without submitting new Jobs

    @RT-26
    Scenario: Coordinator::tick_drain_only and tick_with_mode(TickMode::DrainOnly) drain in-flight Jobs without submitting Created Jobs
      Given a parallel WorkflowNet Session with one Running Job and one queued Created sibling Job under Capacity 2
      When Coordinator steps with tick_drain_only and tick_with_mode(TickMode::DrainOnly)
      Then Coordinator admits worker reports and structural transitions for the in-flight Job without submitting or dispatching the queued Created Job
      And once zero in-flight Jobs remain, tick_drain_only reports Blocked with zero admitted Jobs and one queued Job rather than submitting new work
      And on a single-step Session whose final Running Job succeeds during drain, tick_drain_only returns TickOutcome::Completed with the root exit Token

  Rule: A completed Session draining a capped LateNotification flood never emits TickOutcome::Idle

    @RT-27
    Scenario: Completed Session drains more than 2000 capped LateNotifications without emitting TickOutcome::Idle
      Given a completed fan-out Session whose failed side-branch Job already saturated MAX_LATE_NOTIFICATIONS_PER_JOB
      When more than 2000 excess WorkerReport::LateNotification messages arrive and Coordinator drains them across multiple ticks using tick and tick_drain_only
      Then Coordinator emits zero TickOutcome::Idle outcomes and returns TickOutcome::Completed with the root exit Token on every tick until the worker queue is empty
      And EventLog accepted and rejected counts stay unchanged with replay parity
