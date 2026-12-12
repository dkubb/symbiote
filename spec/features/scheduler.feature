Feature: Pure read-only capacity Scheduler over ExecutionView
  The Scheduler reads ExecutionView without mutating ExecutionState,
  ranks Created Jobs by (rank, causal_depth, job_id), computes four-state
  SessionDisposition outputs, and verifies strict ranked-prefix batches.

  Rule: Capacity and DispositionKind enforce bounded admission types

    @SCHED-01
    Scenario: Capacity enforces positive bounds and DispositionKind defines strict priority order
      Given raw Capacity values 0, 1, 1024, and 1025
      When Capacity construction and DispositionKind enumeration run
      Then Capacity rejects 0 and 1025 and accepts 1 and 1024
      And DispositionKind lists Selected, Blocked, Stuck, and Waiting in ascending priority order

  Rule: rank_created_jobs computes a permutation-invariant total submission order

    @SCHED-02
    Scenario: rank_created_jobs orders Created Jobs deterministically under built-in Rankers
      Given CreatedJobSummary entries with distinct JobIds across mixed CapabilityId and CausalDepth values
      When rank_created_jobs runs over different input slice permutations
      Then CausalFifoRanker orders Jobs strictly by ascending (causal_depth, job_id)
      And CapabilityPriorityRanker orders Jobs strictly by ascending (capability, causal_depth, job_id)
      And every permutation yields the identical JobId sequence

  Rule: plan_submissions enforces four-state SessionDisposition priority over ExecutionView

    @SCHED-03
    Scenario: plan_submissions returns Selected with the ranked prefix bounded by remaining capacity
      Given an ExecutionView with three Created Jobs and zero admitted Jobs
      When plan_submissions runs with Capacity 2 under CausalFifoRanker and CapabilityPriorityRanker
      Then CausalFifoRanker selects the first two Jobs ordered by (causal_depth, job_id)
      And CapabilityPriorityRanker selects the first two Jobs ordered by (capability, causal_depth, job_id)

    @SCHED-04
    Scenario: plan_submissions returns Blocked when capacity is full or admitted Jobs remain in flight
      Given an ExecutionView whose Jobs occupy Submitted, Running, InDoubt, and CancelObserved phases
      When plan_submissions runs with full Capacity or with zero Created Jobs and positive admission_count
      Then plan_submissions returns Blocked reporting exact admitted_count and queued_count
      And retrying an InDoubt Job frees one capacity unit so remaining work becomes Selected

    @SCHED-05
    Scenario: plan_submissions returns Stuck when unmatched guarded Tokens exist with zero ready work
      Given an ExecutionView holding an unmatched guarded Token with zero Created Jobs, zero admitted Jobs, zero ready Transitions, and zero pending expansions
      When plan_submissions runs
      Then plan_submissions returns Stuck containing the unmatched guarded Token

    @SCHED-06
    Scenario: plan_submissions returns Waiting when quiescent, exited, or ready work suppresses Stuck
      Given ExecutionViews that are unstarted, exited at root, or hold ready atomic Transitions, ready composite entries, ready composite exits, or pending expansions alongside an unmatched guarded Token
      When plan_submissions runs on each ExecutionView
      Then plan_submissions returns Waiting for every case

    @SCHED-07
    Scenario: plan_submissions is read-only, replay-order independent, and unlogged in EventLog
      Given two ExecutionStates built by replaying parallel branch Facts in opposite causal-preserving orders
      When plan_submissions runs under different SchedulerPolicy values on both ExecutionViews
      Then both ExecutionViews produce identical SessionDisposition outputs for each SchedulerPolicy
      And neither ExecutionState nor its EventLog mutates when SchedulerPolicy changes

  Rule: verify_ranked_prefix enforces the strict ranked-prefix submission contract

    @SCHED-08
    Scenario: verify_ranked_prefix accepts valid prefixes and rejects skips, reorders, duplicates, and capacity overflow
      Given an ExecutionView with three Created Jobs and a SchedulerPolicy of Capacity 2
      When verify_ranked_prefix validates candidate JobId submission batches
      Then the empty batch, the first-ranked single Job, and the top-two ranked prefix return true
      And batches that exceed remaining capacity, skip a higher-ranked Job, reorder Jobs, duplicate a JobId, or cite an unknown JobId return false

