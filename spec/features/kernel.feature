Feature: Lowered Petri execution authority and replayable kernel state
  The kernel validates untrusted Command proposals into sealed
  WitnessedTransition values, admits minimal Fact events into an
  EventLog, derives ExecutionState purely by replay, and exposes a
  read-only ExecutionView.

  Rule: Session start and lowered atomic Job lifecycle enforce admission accounting

    @KERNEL-01
    Scenario: Start a Session and execute an atomic Job to root exit
      Given a valid WorkflowNet with one atomic Transition from entry to exit
      When StartSession is admitted at EventId 1:1
      Then ExecutionView exposes the atomic Transition as ready
      And admission_count equals 0 and is_root_exited is false
      When CreateJob materializes Job 1 at EventId 1:2
      Then Fact::JobCreated stores input tokens without duplicating Context
      And created_jobs lists Job 1 with admission_count equal to 0
      When SubmitJob, MarkRunning, and ReportSuccess without expansion are admitted for Job 1
      Then admission_count moves from 0 to 1 on SubmitJob, stays 1 on MarkRunning, and returns to 0 on ReportSuccess
      And root_exit_tokens contains the output Token and is_root_exited is true

    @KERNEL-02
    Scenario: Refused Commands leave ExecutionState unchanged and consume fresh EventIds
      Given an unstarted ExecutionState
      When CreateJob is proposed at EventId 1:1 before StartSession
      Then apply returns Refusal::DomainRejected with SessionNotStarted
      And EventId 1:1 is permanently rejected
      When StartSession is admitted at EventId 1:2
      And StartSession is proposed again at EventId 1:3
      Then apply returns Refusal::DomainRejected with SessionAlreadyStarted
      And resubmitting accepted EventId 1:2 returns Refusal::RepeatedAcceptedId
      And resubmitting rejected EventId 1:3 returns Refusal::RepeatedRejectedId
      And apply_with_persist skips persistence for RepeatedAcceptedId and RepeatedRejectedId

  Rule: EffectiveInput joins Dependency ports in declared order and ignores Control ports

    @KERNEL-03
    Scenario: Derive EffectiveInput from Dependency ports only in declared port order
      Given a WorkflowNet whose atomic Transition has two Dependency ports and one Control port
      And a ContextStore holding shared-prefix Context values for each port
      When two distinct Jobs materialize on the atomic Transition with different Control Contexts
      Then derive_effective_input joins only the two Dependency Contexts in declared port order
      And both Jobs produce equal EffectiveInput values regardless of JobId or Control Context

  Rule: Composite Transitions isolate concurrent ScopeInstances and expose hierarchical rollup

    @KERNEL-04
    Scenario: Enter and exit two concurrent ScopeInstances of the same Composite Transition
      Given a parent WorkflowNet with a Composite Transition wrapping a child WorkflowNet
      And two tokens available on the parent entry Place
      When EnterComposite opens child ScopeInstance 2 and child ScopeInstance 3 concurrently
      Then each child ScopeInstance holds an isolated Marking without token collision
      And scope_rollup reports open and completed counts for root and both child scopes
      When each child ScopeInstance finishes its internal atomic Job and executes ExitComposite
      Then ExitComposite emits each child exit Token onto the parent Composite Transition output Place
      And both child scopes report ScopeOutputState::Returned and ScopeDrainState::Drained in scope_rollup

  Rule: Dynamic Splice advances RevisionId strictly and transports open work safely

    @KERNEL-05
    Scenario: Admit a proposed Splice while transporting an open sibling Job across revisions
      Given a WorkflowNet with parallel atomic Transitions T1 and T2
      And T2 has an open Running Job while T1 succeeds with a proposed child WorkflowNet expansion
      When ReportSuccess is admitted for T1 with proposed_expansion
      Then pending_expansions lists T1's JobSucceeded EventId and T1's outputs remain unemitted
      When AdmitSplice rejects a non-increasing RevisionId and then admits RevisionId 2
      Then pending_expansions becomes empty and root scope revision advances to 2
      And the held result Token appears on spliced_entry so the spliced child Transition executes
      And the open sibling Job on T2 finishes cleanly under its transported revision
      And the spliced child exit forwards onto T1's original output Place
      And SpliceAdmitted cites prior same-scope JobCreated and CompositeEntered structural readers at the superseded RevisionId
      And a subsequent SpliceAdmitted in another ScopeInstance cites the prior SpliceAdmitted EventId

  Rule: Cooperative cancellation enforces ObservedNoSuccess and strict failure reasons

    @KERNEL-06
    Scenario: Racing success wins before AcknowledgeCancel and fails after CancelObserved
      Given two Running Jobs with active RequestCancel signals
      When Job 1 admits ReportSuccess before AcknowledgeCancel
      Then Job 1 transitions to Succeeded and emits its output Token
      And Fact::JobSucceeded cites the CancelRequested EventId
      When Job 2 admits AcknowledgeCancel and enters CancelObserved
      Then admission_count still counts Job 2 until terminal completion
      And ReportSuccess for Job 2 fails with ObservedCancellationForbidsSuccess
      And ReportFailure with CapabilityError fails with InvalidObservedCancelFailure
      When ReportFailure is admitted with Cancelled for Job 2
      Then Job 2 transitions to Cancelled with zero data tokens emitted
      And Fact::JobCancelled cites the CancelAcknowledged EventId
      And admission_count decreases by 1
      And RequestCancel admitted while Submitted causes subsequent JobRunning to cite CancelRequested

  Rule: InDoubt reconciliation, evidence-gated retry, and late notifications preserve safety

    @KERNEL-07
    Scenario: Reconcile InDoubt, retry with RetrySafetyEvidence, and audit late notifications
      Given two Submitted Jobs marked InDoubt while admission_count equals 2
      When ReportSuccess is attempted directly on InDoubt Job 1
      Then apply rejects it with InvalidPhaseTransition until ReconcileRunning is admitted
      When RecordRetryEvidence and ReconcileRunning move Job 1 to Running
      And MarkInDoubt moves Running Job 1 back to InDoubt with zero admission delta before ReconcileRunning and ReportSuccess
      Then Fact::JobRunning cites the RetryEvidenceRecorded EventId
      And Job 1 reaches Succeeded and admission_count decreases to 1
      And MarkInDoubt on a CancelObserved Job is rejected with InvalidPhaseTransition so ObservedCancellationForbidsSuccess holds
      When RetryJob is attempted for InDoubt Job 2 without accepted RetrySafetyEvidence
      Then apply rejects it with RetryEvidenceNotFound
      When RecordRetryEvidence and RetryJob are admitted for Job 2 with replacement Job 3
      Then Job 2 moves to Retried, freeing its admission unit so admission_count equals 0
      And replacement Job 3 materializes in Created with identical input tokens
      And Fact::JobRetried cites both RetryEvidenceRecorded and JobInDoubt
      When RecordLateNotification is admitted for Retried Job 2
      Then late_notifications retains the event without modifying any Marking

  Rule: Guarded places report unmatched data tokens for stuck detection

    @KERNEL-08
    Scenario: Detect an unmatched guarded Token on a guarded branch Place
      Given a WorkflowNet with a branch Place whose outgoing arcs all carry guards G1 and G2
      When a Token with GuardTag G3 arrives on that branch Place
      Then unmatched_guarded_tokens reports that Token on the branch Place

  Rule: ExecutionState derives purely from EventLog replay

    @KERNEL-09
    Scenario: Replay accepted Facts into an identical ExecutionState and reject tampered history
      Given an ExecutionState with composite scopes, a Splice, a cancellation, a retry, and a late notification
      When ExecutionState::replay executes over event_log().accepted()
      Then the replayed ExecutionState matches every scope, Marking, Job, admission_count, and view
      And ExecutionState::replay_with_max_events preserves configured EventLog capacity bounds
      And ExecutionState::replay rejects missing, causally invalid, or tampered-CausalDepth Fact slices

    @KERNEL-10
    Scenario: Restore permanently rejected EventIds fail-closed during recovery
      Given a replayed ExecutionState with an accepted SessionStarted EventId 1:1
      When ExecutionState::restore_rejected records fresh EventId 1:2 twice
      Then both calls succeed idempotently and resubmitting EventId 1:2 returns Refusal::RepeatedRejectedId
      When ExecutionState::restore_rejected is called with accepted EventId 1:1
      Then it returns KernelError::EventIdConflict without marking EventId 1:1 rejected

  Rule: ExecutionView exposes direct read-only access to active scope WorkflowNets

    @KERNEL-11
    Scenario: Query active WorkflowNet for root, child, spliced, and unknown scopes
      Given an unstarted ExecutionState
      Then ExecutionView::scope_workflow returns None for ROOT_SCOPE_ID
      When StartSession, EnterComposite, and AdmitSplice execute
      Then ExecutionView::scope_workflow returns the active WorkflowNet for ROOT_SCOPE_ID and the child ScopeInstance
      And ExecutionView::scope_workflow reflects the spliced WorkflowNet after AdmitSplice
      And ExecutionView::scope_workflow returns None for an unknown ScopeInstanceId

  Rule: Returning composite output forwards every exit Token without retiring remaining scope work

    @KERNEL-12
    Scenario: Child ScopeInstance forwards all exit Tokens and executes remaining atomic, composite, and Splice work after ExitComposite
      Given a child ScopeInstance whose WorkflowNet forks to exit alongside an atomic Terminal branch, a composite Terminal branch, and a guarded Terminal branch
      When ExitComposite returns the child exit Token to the parent ScopeInstance
      Then a second ExitComposite on an empty child exit Place fails with KernelError::MissingExitToken
      And scope_rollup reports ScopeOutputState::Returned and ScopeDrainState::Active for the child and root ScopeInstances
      And CreateJob, AdmitSplice, EnterComposite, and unmatched_guarded_tokens continue to operate in that child ScopeInstance
      And when a child WorkflowNet writes two Tokens to its exit Place, ExitComposite forwards both Tokens to the parent ScopeInstance while keeping ScopeDrainState::Active until all exit Tokens drain
      And ExecutionState::replay reproduces an identical ExecutionState across all admitted Facts and confluent ExitComposite linearizations

  Rule: Inadmissible pending Splices resolve at most once via RejectSplice without mutating state

    @KERNEL-13
    Scenario: RejectSplice clears inadmissible pending expansions and forbids rejecting admissible ones
      Given a ScopeInstance with pending Splice expansions including an oversized expansion, two concurrently overflowing expansions, and a valid expansion after RevisionId::MAX is admitted
      When ExecutionView::pending_splice_admissibility inspects each pending expansion
      Then admissible expansions report SpliceAdmissibility::Admissible and fail RejectSplice with KernelError::SpliceStillAdmissible
      And inadmissible expansions including RevisionId::MAX exhaustion report SpliceAdmissibility::Inadmissible and admit Fact::SpliceRejected with SpliceRejectionReason
      And Fact::SpliceRejected removes the pending expansion, emits zero data Tokens, leaves active RevisionId unchanged, and rejects repeat AdmitSplice or RejectSplice with PendingExpansionNotFound
      And ExecutionState::replay reproduces an identical ExecutionState across single, concurrent-overflow, revision-exhaustion, and post-ExitComposite SpliceRejected histories

  Rule: RejectCompositeEntry consumes overflowing composite inputs without opening a child ScopeInstance

    @KERNEL-14
    Scenario: RejectCompositeEntry consumes composite inputs, tracks structural readers, and replays confluently
      Given a ScopeInstance holding enabled input Tokens for a Composite Transition
      When Command::RejectCompositeEntry targets a non-composite Transition or unknown ScopeInstance
      Then apply returns ExpectedCompositeTransition or UnknownScope without modifying any Marking
      When Command::RejectCompositeEntry targets a Composite Transition with ContextLimitExceeded whose consumed Dependency Tokens all share one EventId origin and ContextId
      Then apply returns CompositeEntryStillAdmissible without modifying any Marking
      When Command::RejectCompositeEntry targets an enabled Composite Transition with ContextLimitExceeded, RecordTooLarge, or InvalidRecord in a Pending or Returned ScopeInstance
      Then Fact::CompositeEntryRejected records the consumed Tokens, active RevisionId, and CompositeEntryRejectionReason
      And the matched Tokens are removed without creating a child ScopeInstance, advancing RevisionId, or emitting output Tokens
      And a subsequent same-scope SpliceAdmitted cites the CompositeEntryRejected EventId so all valid causal linearizations with CompositeExited replay confluently

  Rule: EnterComposite derives entry_outcome authoritatively and verifies entry_context_id

    @KERNEL-15
    Scenario: EnterComposite derives entry_outcome from consumed parent Tokens and rejects tampered replay
      Given a parent WorkflowNet with a Composite Transition whose child WorkflowNet branches on GuardTag 1 and GuardTag 2
      And a parent Token with GuardTag 1 enables the Composite Transition
      When EnterComposite opens the child ScopeInstance
      Then Fact::CompositeEntered records derived entry_outcome GuardTag 1 and enables only child branch 1
      And ExecutionState::replay rejects a tampered Fact::CompositeEntered carrying forged entry_outcome GuardTag 2
      And EnterComposite rejects an unrelated entry_context_id on a single-dependency Composite Transition with CompositeEntryContextMismatch in both apply and replay
      And ExecutionState::apply_with_contexts verifies entry_context_id against ContextStore across 0-port, 1-port, and multi-port Composite Transitions and rejects inadmissible RejectCompositeEntry claims with CompositeEntryStillAdmissible
      And ExecutionState::replay_with_contexts reproduces valid multi-port histories and rejects tampered multi-port CompositeEntered Facts carrying forged ContextIds

  Rule: Checked kernel validation enforces monotonic append-only Job output Contexts

    @KERNEL-16
    Scenario: apply_with_contexts and replay_with_contexts require Job output Contexts to extend derived EffectiveInput
      Given a Running Job whose derived EffectiveInput carries Context items from its Dependency input Tokens
      When Command::ReportSuccess supplies an output_context_id whose Context does not start with the derived EffectiveInput Context
      Then ExecutionState::apply_with_contexts rejects the Proposal with KernelError::JobOutputNotMonotonic without modifying ExecutionState
      And ExecutionState::replay_with_contexts rejects a tampered Fact::JobSucceeded carrying a non-monotonic output_context_id with KernelError::JobOutputNotMonotonic
      When Command::ReportSuccess supplies an output_context_id equal to or appending items after the derived EffectiveInput Context
      Then ExecutionState::apply_with_contexts accepts the Proposal and ExecutionState::replay_with_contexts reproduces an identical ExecutionState

  Rule: Provenance-aware context join deduplicates shared ancestor events across overlapping paths

    @KERNEL-17
    Scenario: Overlapping diamonds emit shared ancestor Context items once while preserving sibling events
      Given a WorkflowNet with an overlapping non-transitive diamond where an ancestor Job feeds two merging branches
      And a second WorkflowNet with two parallel independent Jobs emitting identical text items
      When ExecutionState::derive_effective_input joins each converging Transition in declared port order
      Then the overlapping diamond emits the shared ancestor Job's Context items once in declared port order without duplicating them
      And the parallel independent Jobs retain both equal text items because each originates from a distinct EventId
      And equal-text sibling Jobs feeding a Composite Transition enter with the joined Context or reject overflow cleanly
      And overflowing provenance-deduplicated Context joins still fail closed with ContextError::LimitExceeded

  Rule: Active CancelRequested forbids RetryJob across the Job lifecycle

    @KERNEL-18
    Scenario: RetryJob fails closed when CancelRequested is active on the superseded InDoubt Job
      Given a Submitted or Running Job that admits Fact::CancelRequested and later enters JobPhase::InDoubt
      When accepted RetrySafetyEvidence exists for that Job and Command::RetryJob proposes a replacement Job
      Then apply rejects Command::RetryJob with KernelError::CancelRequestedForbidsRetry without materializing a replacement Job
      And ExecutionState::replay rejects a tampered Fact::JobRetried superseding a CancelRequested Job with KernelError::CancelRequestedForbidsRetry
      And reconciling the InDoubt Job via ReconcileRunning preserves cancel_requested so AcknowledgeCancel and ReportFailure Cancelled complete cancellation cleanly

  Rule: Accepted late notifications are bounded per terminal Job

    @KERNEL-19
    Scenario: RecordLateNotification enforces MAX_LATE_NOTIFICATIONS_PER_JOB per terminal Job
      Given a terminal Retried, Failed, or Cancelled Job in ExecutionState
      When RecordLateNotification is admitted 64 times for that Job
      Then ExecutionView::late_notification_count reaches 64 and late_notifications retains all 64 EventIds
      When a 65th RecordLateNotification is proposed for the same Job
      Then apply rejects the Proposal with KernelError::LateNotificationLimitExceeded without mutating ExecutionState
      And ExecutionState::replay rejects a tampered log containing 65 LateNotificationRecorded Facts for one Job with KernelError::LateNotificationLimitExceeded
      And a second terminal Job retains its own independent budget of 64 late notifications

  Rule: Dynamic splices are isolated per firing so same-transition siblings never cross-contaminate continuations

    @KERNEL-20
    Scenario: Concurrent and sequential sibling Jobs on the same Transition keep dynamic splices isolated and structurally valid
      Given a WorkflowNet where two Tokens reach the same atomic Transition T outputting to P_exit or a Terminal Place
      When sibling Job A and sibling Job B both fire T and propose distinct child WorkflowNets C_A and C_B
      Then AdmitSplice for Job A and AdmitSplice for Job B keep every scope_workflow and scope_continuations WorkflowNet valid under WorkflowNet::try_new, serde round-trip, and exact Terminal in-degree 1
      And Job A's Token executes only C_A while Job B's Token executes only C_B without chaining through each other, with exact replay parity
      When Job A splices C_A before a subsequent sibling Job B fires T without proposing an expansion
      Then Job B's output Token lands directly on T's original outputs without executing C_A
      And nested dynamic splices, Composite Transitions, and unmatched guarded Tokens inside isolated continuations execute and replay cleanly
