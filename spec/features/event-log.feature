Feature: Causal EventLog admission
  The EventLog maintains an append-only causal history of Accepted facts
  and permanently consumed rejected EventIds with zero semantic wall clock.

  @EL-01
  Scenario: Admit a fresh root Proposal with CausalDepth zero
    Given an empty EventLog
    When a producer submits a fresh Proposal with EventId 1:1 and zero causes
    Then EventLog::admit returns a sealed Accepted fact with EventId 1:1
    And the Accepted fact has CausalDepth 0
    And EventLog contains EventId 1:1 in accepted history

  @EL-02
  Scenario: Refuse a Proposal with a missing causal ancestor and consume its EventId
    Given an empty EventLog
    When a producer submits a Proposal with EventId 1:1 citing missing cause 2:1
    Then EventLog::admit returns Refusal::MissingCause for EventId 2:1
    And EventLog leaves accepted history empty
    And EventLog permanently records EventId 1:1 as rejected
    And resubmitting EventId 1:1 returns Refusal::RepeatedRejectedId for EventId 1:1

  @EL-03
  Scenario: Enforce same-producer causal monotonicity directly and transitively
    Given an EventLog containing accepted root EventId 1:5 and child EventId 2:1 caused by 1:5
    When producer 1 submits a Proposal with EventId 1:4 citing direct cause 1:5
    Then EventLog::admit returns Refusal::NonMonotonicProducerCause for proposed 1:4 and cause 1:5
    And EventLog permanently records EventId 1:4 as rejected
    When producer 1 submits a Proposal with EventId 1:3 citing transitive cause 2:1
    Then EventLog::admit returns Refusal::NonMonotonicProducerCause for proposed 1:3 and cause 1:5
    And EventLog permanently records EventId 1:3 as rejected

  @EL-04
  Scenario: Refuse repeated accepted EventId without marking it rejected
    Given an EventLog containing accepted root EventId 1:1
    When producer 1 resubmits a Proposal with EventId 1:1
    Then EventLog::admit returns Refusal::RepeatedAcceptedId for EventId 1:1
    And EventLog keeps EventId 1:1 absent from the rejected set
    And EventLog::admit_with_persist skips persistence for RepeatedAcceptedId and RepeatedRejectedId

  @EL-05
  Scenario: Refuse a Proposal when the domain check fails and consume its EventId
    Given an empty EventLog
    When a producer submits a Proposal with EventId 1:1 that fails the domain check
    Then EventLog::admit returns Refusal::DomainRejected with the domain error
    And EventLog leaves accepted history empty
    And EventLog permanently records EventId 1:1 as rejected

  @EL-06
  Scenario: Strip DiagnosticTimestamp before minting Accepted
    Given two empty EventLogs
    When each EventLog admits EventId 1:1 with identical payload and different DiagnosticTimestamps
    Then both EventLogs mint identical Accepted facts with zero wall-clock state

  @EL-07
  Scenario: Enforce EventLog event capacity and maximum CausalDepth
    Given an EventLog configured with maximum capacity 1 containing EventId 1:1
    When a producer submits a fresh Proposal with EventId 1:2
    Then EventLog::admit returns Refusal::CapacityExceeded
    And EventLog permanently records EventId 1:2 as rejected

  @EL-08
  Scenario: Preserve earlier CausalDepth values when appending new events
    Given an EventLog containing root 1:1 and child 2:1 caused by 1:1
    When producer 1 admits EventId 1:2 caused by 2:1
    Then EventId 1:1 keeps CausalDepth 0
    And EventId 2:1 keeps CausalDepth 1
    And EventId 1:2 receives CausalDepth 2

  @EL-09
  Scenario: Validate causal linearizations and verify view-independent CausalDepth
    Given an EventLog containing root 1:1, concurrent branches 2:1 and 3:1 caused by 1:1, and join 4:1 caused by 2:1 and 3:1
    Then EventLog::is_valid_causal_order accepts [1:1, 2:1, 3:1, 4:1] and [1:1, 3:1, 2:1, 4:1]
    And EventLog::is_valid_causal_order rejects missing, unknown, duplicate, or out-of-order sequences
    And replaying the same events in [1:1, 3:1, 2:1, 4:1] yields identical CausalDepth for every EventId

  @EL-10
  Scenario: Restore accepted facts through verified replay loading
    Given an empty EventLog
    When recovery calls EventLog::restore_accepted for root 1:1 and child 2:1 caused by 1:1
    Then EventLog mints sealed Accepted facts with CausalDepth 0 and 1
    And EventLog::restore_accepted refuses a missing cause and consumes that EventId

  @EL-11
  Scenario: Record rejected EventIds during recovery while preserving disjointness
    Given an EventLog containing accepted root EventId 1:1
    When recovery calls EventLog::record_rejected for EventId 2:1 twice
    Then both calls succeed and EventId 2:1 is permanently rejected
    And submitting EventId 2:1 returns Refusal::RepeatedRejectedId
    And calling EventLog::record_rejected for accepted EventId 1:1 returns Refusal::RepeatedAcceptedId

  @EL-12
  Scenario: Snapshot accepted and rejected EventIds for recovery verification
    Given an EventLog containing accepted EventIds 1:1 and 2:1 and rejected EventId 3:1
    When the caller calls EventLog::snapshot_ids
    Then the snapshot exposes accepted [1:1, 2:1] and rejected {3:1}
    And restoring into a fresh EventLog reproduces an identical EventLogIdSnapshot

  @EL-13
  Scenario: Bound rejected EventId set growth after rejected capacity is reached
    Given an EventLog configured with maximum capacity 2 containing accepted EventIds 1:1 and 1:2
    When a producer submits fresh Proposals with EventIds 2:1, 2:2, 2:3, and 2:4
    Then EventLog::admit returns Refusal::CapacityExceeded for every overflow Proposal
    And EventLog records only EventIds 2:1 and 2:2 in the rejected set up to max_rejected
    And EventLog::admit_with_persist skips persistence once rejected capacity is reached
    And EventLog::record_rejected returns Refusal::CapacityExceeded for fresh EventIds past max_rejected while remaining idempotent for existing rejected EventIds
