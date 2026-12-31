Feature: Lowered Petri execution authority and replayable kernel state
  The kernel validates untrusted Command proposals into sealed
  WitnessedTransition values, admits minimal Fact events into an
  EventLog, derives execution state purely by replay, and exposes a
  read-only execution view.

  Rule: Session start and lowered atomic Job lifecycle enforce admission accounting

    @KERNEL-01
    Scenario: Start a Session and execute an atomic Job to root exit
      Given a valid WorkflowNet with one atomic Transition from entry to exit
      When session start is admitted at EventId 1:1
      Then the execution view exposes the atomic Transition as ready
      And the admitted Job count equals 0 and root exit status is false
      When Job creation materializes Job 1 at EventId 1:2
      Then the Job-created Fact stores input Tokens without duplicating Context
      And created Jobs list Job 1 with admitted Job count equal to 0
      When submission, running transition, and success without expansion are admitted for Job 1
      Then the admitted Job count moves from 0 to 1 on submission, stays 1 when running, and returns to 0 on success
      And root exit Tokens contain the output Token and root exit status is true

    @KERNEL-02
    Scenario: Refused Commands leave execution state unchanged and consume fresh EventIds
      Given an unstarted Session execution state
      When Job creation is proposed at EventId 1:1 before session start
      Then Command admission returns a domain-rejected Refusal for an unstarted Session
      And EventId 1:1 is permanently rejected
      When session start is admitted at EventId 1:2
      And session start is proposed again at EventId 1:3
      Then Command admission returns a domain-rejected Refusal for an already-started Session
      And resubmitting accepted EventId 1:2 returns a repeated-accepted-id Refusal
      And resubmitting rejected EventId 1:3 returns a repeated-rejected-id Refusal
      And persisted Command admission skips persistence for repeated-accepted-id and repeated-rejected-id Refusals

  Rule: EffectiveInput joins Dependency ports in declared order and ignores Control ports

    @KERNEL-03
    Scenario: Derive EffectiveInput from Dependency ports only in declared port order
      Given a WorkflowNet whose atomic Transition has two Dependency ports and one Control port
      And a ContextStore holding shared-prefix Context values for each port
      When two distinct Jobs materialize on the atomic Transition with different Control Contexts
      Then EffectiveInput derivation joins only the two Dependency Contexts in declared port order
      And both Jobs produce equal EffectiveInput values regardless of JobId or Control Context

  Rule: Composite Transitions isolate concurrent ScopeInstances and expose hierarchical rollup

    @KERNEL-04
    Scenario: Enter and exit two concurrent ScopeInstances of the same Composite Transition
      Given a parent WorkflowNet with a Composite Transition wrapping a child WorkflowNet
      And two Tokens available on the parent entry Place
      When composite entry opens child ScopeInstance 2 and child ScopeInstance 3 concurrently
      Then each child ScopeInstance holds an isolated Marking without Token collision
      And the scope rollup reports open and completed counts for root and both child scopes
      When each child ScopeInstance finishes its internal atomic Job and performs composite exit
      Then composite exit emits each child exit Token onto the parent Composite Transition output Place
      And both child scopes report Returned ScopeOutputState and Drained ScopeDrainState in the scope rollup

  Rule: Dynamic Splice advances Revision strictly and transports open work safely

    @KERNEL-05
    Scenario: Admit a proposed Splice while transporting an open sibling Job across Revisions
      Given a WorkflowNet with parallel atomic Transitions T1 and T2
      And T2 has an open Running Job while T1 succeeds with a proposed child WorkflowNet expansion
      When success is admitted for T1 with a proposed expansion
      Then pending expansions list T1's Job-succeeded EventId and T1's outputs remain unemitted
      When Splice admission rejects a non-increasing Revision and then admits Revision 2
      Then pending expansions become empty and root scope Revision advances to 2
      And the held result Token appears on the spliced entry Place so the spliced child Transition executes
      And the open sibling Job on T2 finishes cleanly under its transported Revision
      And the spliced child exit forwards onto T1's original output Place
      And the Splice-admitted Fact cites prior same-scope Job-created and composite-entered structural readers at the superseded Revision
      And a subsequent Splice-admitted Fact in another ScopeInstance cites the prior Splice-admitted EventId

  Rule: Cooperative cancellation enforces observed-cancel no-success and strict failure reasons

    @KERNEL-06
    Scenario: Racing success wins before cancel acknowledgement and fails after CancelObserved
      Given two Running Jobs with active cancel signals
      When Job 1 admits success before cancel acknowledgement
      Then Job 1 transitions to Succeeded and emits its output Token
      And the Job-succeeded Fact cites the cancel-requested EventId
      When Job 2 admits cancel acknowledgement carrying the matching cancel-requested EventId and enters CancelObserved
      Then the admitted Job count still counts Job 2 until terminal completion
      And cancel acknowledgement carrying a mismatched EventId is rejected without entering CancelObserved
      And reporting success for Job 2 fails because observed cancellation forbids success
      And reporting a capability failure for Job 2 fails with an invalid observed-cancel failure reason
      When failure with cancellation reason is admitted for Job 2
      Then Job 2 transitions to Cancelled with zero data Tokens emitted
      And the Job-cancelled Fact cites the cancel-acknowledged EventId
      And the admitted Job count decreases by 1
      And a cancel signal admitted while Submitted causes the subsequent Job-running Fact to cite the cancel-requested EventId

  Rule: InDoubt reconciliation, evidence-gated retry, and late notifications preserve safety

    @KERNEL-07
    Scenario: Reconcile InDoubt, retry with RetrySafetyEvidence, and audit late notifications
      Given two Submitted Jobs marked InDoubt while the admitted Job count equals 2
      When reporting success is attempted directly on InDoubt Job 1
      Then Command admission rejects it with an invalid phase transition until running reconciliation is admitted
      When RetrySafetyEvidence recording and running reconciliation move Job 1 to Running
      And marking InDoubt moves Running Job 1 back to InDoubt with zero admission delta before running reconciliation and success
      Then the Job-running Fact cites the RetrySafetyEvidence-recorded EventId
      And Job 1 reaches Succeeded and the admitted Job count decreases to 1
      And marking a CancelObserved Job InDoubt is rejected with an invalid phase transition so observed cancellation still forbids success
      When Job retry is attempted for InDoubt Job 2 without accepted RetrySafetyEvidence
      Then Command admission rejects it with a missing RetrySafetyEvidence error
      And live Job retry rejects RetrySafetyEvidence recorded in an earlier doubt episode while kernel replay still accepts historical logs
      And each new doubt episode starts with a fresh 16-record RetrySafetyEvidence budget after reconciling back to Running
      And read-only refusal checking with ContextStore validates Commands and Contexts without mutating execution state
      When RetrySafetyEvidence recording and Job retry are admitted for Job 2 with replacement Job 3
      Then Job 2 moves to Retried, freeing its admission unit so the admitted Job count equals 0
      And replacement Job 3 materializes in Created with identical input Tokens
      And the Job-retried Fact cites both the RetrySafetyEvidence-recorded and Job-in-doubt EventIds
      When a late notification is admitted for Retried Job 2
      Then late notifications retain the event without modifying any Marking

    @KERNEL-25
    Scenario: Replace a Failed Job once with its own failure as evidence
      Given a Failed Job without an active cancel signal in an Active Session
      When a retry cites its accepted failure even after a late notification
      Then the old Job becomes Retried and the new Created Job keeps its scope and input Tokens
      And no Token is emitted and the admitted Job count does not change
      And a different event, a second replacement or an active cancel signal prevents retry

  Rule: Guarded places report unmatched data Tokens for stuck detection

    @KERNEL-08
    Scenario: Detect an unmatched guarded Token on a guarded branch Place
      Given a WorkflowNet with a branch Place whose outgoing arcs all carry guards G1 and G2
      When a Token with GuardTag G3 arrives on that branch Place
      Then unmatched guarded Tokens report that Token on the branch Place

  Rule: Execution state derives purely from EventLog replay

    @KERNEL-09
    Scenario: Replay accepted Facts into an identical execution state and reject tampered history
      Given an execution state with composite scopes, a Splice, a cancellation, a retry, and a late notification
      When kernel replay executes over all accepted EventLog Facts
      Then the replayed execution state matches every scope, Marking, Job, admitted Job count, and execution view
      And bounded-capacity replay preserves configured EventLog capacity bounds
      And kernel replay rejects missing, causally invalid, or tampered-CausalDepth Fact sequences

    @KERNEL-10
    Scenario: Restore permanently rejected EventIds fail-closed during recovery
      Given a replayed execution state with an accepted session-started EventId 1:1
      When rejected-event restoration records fresh EventId 1:2 twice
      Then both operations succeed idempotently and resubmitting EventId 1:2 returns a repeated-rejected-id Refusal
      When rejected-event restoration runs with accepted EventId 1:1
      Then restoration fails with an EventId conflict without marking EventId 1:1 rejected

  Rule: Execution view exposes direct read-only access to active scope WorkflowNets

    @KERNEL-11
    Scenario: Query active WorkflowNet for root, child, spliced, and unknown scopes
      Given an unstarted execution state
      Then the active WorkflowNet lookup returns absence for the root ScopeInstance
      When session start, composite entry, and Splice admission execute
      Then the active WorkflowNet lookup returns the active WorkflowNet for the root ScopeInstance and the child ScopeInstance
      And the active WorkflowNet lookup reflects the spliced WorkflowNet after Splice admission
      And the active WorkflowNet lookup returns absence for an unknown ScopeInstance

  Rule: Returning composite output forwards every exit Token without retiring remaining scope work

    @KERNEL-12
    Scenario: Child ScopeInstance forwards all exit Tokens and executes remaining atomic, composite, and Splice work after composite exit
      Given a child ScopeInstance whose WorkflowNet forks to exit alongside an atomic Terminal branch, a composite Terminal branch, and a guarded Terminal branch
      When composite exit returns the child exit Token to the parent ScopeInstance
      Then a second composite exit on an empty child exit Place fails with a missing exit Token rejection
      And the scope rollup reports Returned ScopeOutputState and Active ScopeDrainState for the child and root ScopeInstances
      And Job creation, Splice admission, composite entry, and unmatched guarded Token detection continue to operate in that child ScopeInstance
      And when a child WorkflowNet writes two Tokens to its exit Place, composite exit forwards both Tokens to the parent ScopeInstance while keeping Active ScopeDrainState until all exit Tokens drain
      And kernel replay reproduces an identical execution state across all admitted Facts and confluent composite-exit linearizations

  Rule: Inadmissible pending Splices resolve at most once via Splice rejection without mutating state

    @KERNEL-13
    Scenario: Splice rejection clears inadmissible pending expansions and forbids rejecting admissible ones
      Given a ScopeInstance with pending Splice expansions including an oversized expansion, two concurrently overflowing expansions, and a valid expansion after the maximum Revision is admitted
      When pending Splice admissibility inspection checks each pending expansion
      Then admissible expansions report Admissible SpliceAdmissibility and fail Splice rejection because the Splice is still admissible
      And inadmissible expansions including maximum Revision exhaustion report Inadmissible SpliceAdmissibility and admit a Splice-rejected Fact with a SpliceRejectionReason
      And the Splice-rejected Fact removes the pending expansion, emits zero data Tokens, leaves the active Revision unchanged, and rejects repeat Splice admission or rejection with a missing pending-expansion error
      And kernel replay reproduces an identical execution state across single, concurrent-overflow, Revision-exhaustion, and post-exit Splice-rejected histories

  Rule: Composite entry rejection consumes overflowing composite inputs without opening a child ScopeInstance

    @KERNEL-14
    Scenario: Composite entry rejection consumes composite inputs, tracks structural readers, and replays confluently
      Given a ScopeInstance holding enabled input Tokens for a Composite Transition
      When composite entry rejection targets a non-composite Transition or unknown ScopeInstance
      Then Command admission rejects the Command for a non-composite Transition or unknown ScopeInstance without modifying any Marking
      When composite entry rejection targets a Composite Transition for Context limit overflow whose consumed Dependency Tokens all share one EventId origin and ContextId
      Then Command admission rejects the Command because composite entry is still admissible without modifying any Marking
      When composite entry rejection targets an enabled Composite Transition with a Context-limit, record-size, or invalid-record CompositeEntryRejectionReason in a Pending or Returned ScopeInstance
      Then the composite-entry-rejected Fact records the consumed Tokens, active Revision, and CompositeEntryRejectionReason
      And the matched Tokens are removed without creating a child ScopeInstance, advancing Revision, or emitting output Tokens
      And a subsequent same-scope Splice-admitted Fact cites the composite-entry-rejected EventId so all valid causal linearizations with composite exit replay confluently

  Rule: Composite entry derives entry outcome authoritatively and verifies entry ContextId

    @KERNEL-15
    Scenario: Composite entry derives entry outcome from consumed parent Tokens and rejects tampered replay
      Given a parent WorkflowNet with a Composite Transition whose child WorkflowNet branches on GuardTag 1 and GuardTag 2
      And a parent Token with GuardTag 1 enables the Composite Transition
      When composite entry opens the child ScopeInstance
      Then the composite-entered Fact records derived entry outcome GuardTag 1 and enables only child branch 1
      And kernel replay rejects a tampered composite-entered Fact carrying forged entry outcome GuardTag 2
      And composite entry rejects an unrelated entry ContextId on a single-dependency Composite Transition with a composite entry Context mismatch in both admission and replay
      And Context-checked admission verifies the entry ContextId against ContextStore across 0-port, 1-port, and multi-port Composite Transitions and rejects inadmissible composite-entry rejections because composite entry is still admissible
      And Context-checked replay reproduces valid multi-port histories and rejects tampered multi-port composite-entered Facts carrying forged ContextIds

  Rule: Checked kernel validation enforces monotonic append-only Job output Contexts

    @KERNEL-16
    Scenario: Context-checked admission and replay require Job output Contexts to extend derived EffectiveInput
      Given a Running Job whose derived EffectiveInput carries Context items from its Dependency input Tokens
      When Job success supplies an output ContextId whose Context does not start with the derived EffectiveInput Context
      Then Context-checked admission rejects the Proposal for a non-monotonic Job output Context without modifying execution state
      And Context-checked replay rejects a tampered Job-succeeded Fact carrying a non-monotonic output ContextId for a non-monotonic Job output Context
      When Job success supplies an output ContextId equal to or appending items after the derived EffectiveInput Context
      Then Context-checked admission accepts the Proposal and Context-checked replay reproduces an identical execution state

  Rule: Provenance-aware Context join deduplicates shared ancestor events across overlapping paths

    @KERNEL-17
    Scenario: Overlapping diamonds emit shared ancestor Context items once while preserving sibling events
      Given a WorkflowNet with an overlapping non-transitive diamond where an ancestor Job feeds two merging branches
      And a second WorkflowNet with two parallel independent Jobs emitting identical text items
      When EffectiveInput derivation joins each converging Transition in declared port order
      Then the overlapping diamond emits the shared ancestor Job's Context items once in declared port order without duplicating them
      And the parallel independent Jobs retain both equal text items because each originates from a distinct EventId
      And equal-text sibling Jobs feeding a Composite Transition enter with the joined Context or reject overflow cleanly
      And overflowing provenance-deduplicated Context joins still fail closed with a Context limit-exceeded error

  Rule: JobLifecycle encodes cancel state directly so active cancellation forbids Job retry

    @KERNEL-18
    Scenario: Job retry fails closed when cancellation is active on the superseded InDoubt Job
      Given a Submitted or Running Job that admits a cancel-requested Fact and later enters InDoubt inside JobLifecycle
      When accepted RetrySafetyEvidence exists for that Job and Job retry proposes a replacement Job
      Then Command admission rejects the retry because JobLifecycle defines retry only on InDoubt or Failed without an active cancel signal and materializes zero replacement Jobs
      And kernel replay rejects a tampered Job-retried Fact superseding a cancel-requested Job because active cancellation forbids retry
      And reconciling the InDoubt Job back to Running preserves the held cancel-requested EventId so correlated cancel acknowledgement and cancelled failure complete cancellation cleanly

  Rule: Accepted late notifications are bounded per terminal Job

    @KERNEL-19
    Scenario: Late-notification recording enforces the 64-event cap per terminal Job
      Given a terminal Retried, Failed, or Cancelled Job in execution state
      When late-notification recording is admitted 64 times for that Job
      Then the per-Job late-notification count reaches 64 and late notifications retain all 64 EventIds
      When a 65th late notification is proposed for the same Job
      Then Command admission rejects the Proposal for exceeding the late-notification limit without mutating execution state
      And kernel replay rejects a tampered EventLog containing 65 late-notification Facts for one Job for exceeding the late-notification limit
      And a second terminal Job retains its own independent budget of 64 late notifications

  Rule: Dynamic Splices are isolated per firing so same-Transition siblings never cross-contaminate continuations

    @KERNEL-20
    Scenario: Concurrent and sequential sibling Jobs on the same Transition keep dynamic Splices isolated and structurally valid
      Given a WorkflowNet where two Tokens reach the same atomic Transition T outputting to exit or a Terminal Place
      When sibling Job A and sibling Job B both fire T and propose distinct child WorkflowNets C1 and C2
      Then Splice admission for Job A and Splice admission for Job B keep every scope WorkflowNet and continuation WorkflowNet valid under WorkflowNet validation, JSON round-trip, and exact Terminal in-degree 1
      And Job A's Token executes only C1 while Job B's Token executes only C2 without chaining through each other, with exact replay parity
      When Job A splices C1 before a subsequent sibling Job B fires T without proposing an expansion
      Then Job B's output Token lands directly on T's original outputs without executing C1
      And nested dynamic Splices, Composite Transitions, and unmatched guarded Tokens inside isolated continuations execute and replay cleanly

  Rule: Job submission preserves optional content-addressed producer provenance through replay

    @KERNEL-21
    Scenario: Job submission admits and replays an optional content-addressed producer descriptor digest while preserving legacy wire decoding
      Given a started Session with a Created Job in execution state
      When Job submission admits a valid content-addressed ArtifactDigest for that Job
      Then the accepted Job-submitted Fact and the derived Job state both retain the exact ArtifactDigest
      And kernel replay reproduces the identical ArtifactDigest on the derived Job state
      And a legacy Job-submitted Fact serialized without a producer descriptor digest decodes cleanly with absent producer provenance

  Rule: Durable steering pause, resume, and bounded guidance transitions replay deterministically and confluently

    @KERNEL-22
    Scenario: Admissions pause, resume, and bounded SteeringGuidance queue transitions persist as Facts and replay identically across causal linearizations
      Given a started Session with sequential Jobs in execution state
      When admissions are paused, redundant pause is proposed, and bounded SteeringGuidance values are queued while Paused
      Then Command admission enforces strict Running and Paused alternation, rejects Job submission while Paused, and enforces the 64-value PendingSteeringGuidance cap
      When admissions are resumed and the next Created Job is submitted
      Then the Job-submitted Fact records ConsumedGuidanceCount matching the queued FIFO SteeringGuidance values and clears PendingSteeringGuidance
      And replaying the EventLog in both persisted order and reversed independent causal order reproduces identical CoordinatorSteeringState, PendingSteeringGuidance, and per-Job consumed SteeringGuidance
      And a legacy Job-submitted Fact serialized without ConsumedGuidanceCount decodes cleanly with zero consumed SteeringGuidance

  Rule: Multiple concurrent Sessions thread through one shared WorkflowNet with mutable head ContextId and total reverse ContextId ownership

    @KERNEL-23
    Scenario: Parallel Sessions advance independently inside one shared WorkflowNet while maintaining total reverse ContextId ownership and monotonic head updates
      Given an execution state initialized with two concurrent Sessions sharing one WorkflowNet and distinct initial ContextIds
      When both Sessions fire Transitions concurrently inside the same Places
      Then cross-Session Token synchronization fails closed without mutating execution state
      And every registered ContextId resolves back to its owning SessionId and that Session's current head ContextId
      When the first Session reaches exit, proposes a non-monotonic head Context update, then proposes a monotonic head Context update and completes
      Then the non-monotonic Context update fails closed while the monotonic Context update advances the Session head ContextId and completion transitions the Session to SessionStatus Completed
      And full EventLog replay with Contexts reproduces identical Sessions, head ContextIds, and reverse ContextId ownership

    @KERNEL-24
    Scenario: Per-Session pause, SteeringGuidance, and cancellation remain isolated across concurrent Sessions and replay cleanly
      Given an execution state with three concurrent Sessions each holding a Created Job in the shared WorkflowNet
      When the second Session pauses admissions with per-Session SteeringGuidance and the third Session cancels
      Then submitting the second Session's Job fails closed for paused admissions and submitting the third Session's Job fails closed for inactive SessionStatus Cancelled
      And the first Session submits its Job without consuming the second Session's PendingSteeringGuidance
      When the second Session resumes admissions and submits its Job
      Then the second Session's Job consumes only the second Session's SteeringGuidance and EventLog replay reproduces identical state

  Rule: Paths may use the letters of every language

    @KERNEL-26
    Scenario: Path types based on PathText share one rule
      Given a path with letters of any language, for example "/work/Müller"
      When a path type based on PathText checks it
      Then the rule accepts it
      But it refuses control characters, line separators and bidirectional controls and says that only printable characters are allowed
      And it reports the first disallowed character and its byte offset in the trimmed path
      And it refuses the replacement character and explains that it stands for bytes that are not valid UTF-8
      And it removes ASCII whitespace from both ends before checking the path
      And it refuses an empty path or one that exceeds its UTF-8 byte limit
