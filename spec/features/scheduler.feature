Feature: Pure read-only capacity Scheduler over execution views
  The Scheduler reads an execution view without mutating execution state,
  ranks Created Jobs by rank, CausalDepth, and JobId, computes four-state
  SessionDisposition outputs, and verifies strict ranked-prefix batches.

  Rule: Capacity and disposition priority enforce bounded admission types

    @SCHED-01
    Scenario: Capacity enforces positive bounds and disposition priority defines strict order
      Given raw capacity values 0, 1, 1024, and 1025
      When capacity validation and disposition priority enumeration run
      Then capacity validation rejects 0 and 1025 and accepts 1 and 1024
      And disposition priority lists Selected, Blocked, Stuck, and Waiting in ascending order

  Rule: Job ranking computes a permutation-invariant total submission order

    @SCHED-02
    Scenario: Job ranking orders Created Jobs deterministically under built-in rankers
      Given Created Job summaries with distinct JobIds across mixed CapabilityId and CausalDepth values
      When Job ranking runs over different input permutations
      Then causal-FIFO ranking orders Jobs strictly by ascending CausalDepth then JobId
      And capability-priority ranking orders Jobs strictly by ascending CapabilityId, CausalDepth, then JobId
      And every permutation yields the identical JobId sequence

  Rule: Submission planning enforces four-state SessionDisposition priority

    @SCHED-03
    Scenario: Submission planning returns Selected with the ranked prefix bounded by remaining capacity
      Given an execution view with three Created Jobs and zero admitted Jobs
      When submission planning runs with capacity 2 under causal-FIFO and capability-priority rankers
      Then causal-FIFO ranking selects the first two Jobs ordered by CausalDepth then JobId
      And capability-priority ranking selects the first two Jobs ordered by CapabilityId, CausalDepth, then JobId

    @SCHED-04
    Scenario: Submission planning returns Blocked when capacity is full or admitted Jobs remain in flight
      Given an execution view whose Jobs occupy Submitted, Running, InDoubt, and CancelObserved phases
      When submission planning runs with full capacity or with zero Created Jobs and positive admitted count
      Then submission planning returns Blocked reporting exact admitted and queued counts
      And retrying an InDoubt Job frees one capacity unit so remaining work becomes Selected

    @SCHED-05
    Scenario: Submission planning returns Stuck when unmatched guarded Tokens exist with zero ready work
      Given an execution view holding an unmatched guarded Token with zero Created Jobs, zero admitted Jobs, zero ready Transitions, and zero pending expansions
      When submission planning runs
      Then submission planning returns Stuck containing the unmatched guarded Token

    @SCHED-06
    Scenario: Submission planning returns Waiting when quiescent, exited, or ready work suppresses Stuck
      Given execution views that are unstarted, exited at root, or hold ready atomic Transitions, ready composite entries, ready composite exits, or pending expansions alongside an unmatched guarded Token
      When submission planning runs on each execution view
      Then submission planning returns Waiting for every case

    @SCHED-07
    Scenario: Submission planning is read-only, replay-order independent, and unlogged in EventLog
      Given two execution states built by replaying parallel branch Facts in opposite causal-preserving orders
      When submission planning runs under different Scheduler policies on both execution views
      Then both execution views produce identical SessionDisposition outputs for each Scheduler policy
      And neither execution state nor its EventLog mutates when the Scheduler policy changes

  Rule: Ranked-prefix verification enforces the strict submission contract

    @SCHED-08
    Scenario: Ranked-prefix verification accepts valid prefixes and rejects skips, reorders, duplicates, and capacity overflow
      Given an execution view with three Created Jobs and a Scheduler policy of capacity 2
      When ranked-prefix verification validates candidate JobId submission batches
      Then the empty batch, the first-ranked single Job, and the top-two ranked prefix return true
      And batches that exceed remaining capacity, skip a higher-ranked Job, reorder Jobs, duplicate a JobId, or cite an unknown JobId return false

  Rule: Multi-Session scheduling isolates paused and cancelled Sessions without starving active siblings

    @SCHED-09
    Scenario: Session-priority ranking and per-Session submission planning skip paused or cancelled Sessions while scheduling active sibling Sessions
      Given an execution view with three concurrent Sessions each holding one Created Job where the first Session is Paused and the third Session is Cancelled
      When global submission planning, ranked-prefix verification, and per-Session submission planning evaluate the execution view under Session-priority ranking
      Then global submission planning selects only the active second Session's Job and rejects ranked prefixes containing the paused or cancelled Session's Jobs
      And per-Session submission planning returns Blocked for the paused first Session and cancelled third Session and Selected for the active second Session
