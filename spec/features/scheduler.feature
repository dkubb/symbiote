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
