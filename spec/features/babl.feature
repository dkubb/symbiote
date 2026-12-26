Feature: Causal Signal, Claim Lifecycle, and Trade-Off Schema

  Rule: Closed sets and bounded domain wrappers enforce invariant bounds and wire values

    @BABL-01
    Scenario: Closed sets and domain wrappers enforce bounds, normalization, and wire round-trips
      Given closed sets WorkStratum (L4, L3, L2, L1), ClaimStatus (observed, inferred, proposed, accepted, contested, superseded, rejected), PreventionLayer (type_shape, boundary_proof, deterministic_tool, evaluation, guidance), SignalSource (dst_sweep, dst_cov, dst_mutants, soft_limit, run_plan_telemetry, static_verify, cross_review, clean_room_rebuild_drill, human_ruling), and HumanVerdict (accepted, modified, rejected, contested, deferred)
      And bounded domain types FormatVersion (1), GitOid (exact 40-hex SHA-1 or 64-hex SHA-256), RequirementTag (@PREFIX-NN), CrateName (lowercase ASCII identifier), RuleId, SignalSummary, RationaleText, and MutantSpec
      When domain construction, parsing, and closed-set serialization execute
      Then valid inputs normalize and round-trip across wire strings and JSON
      And zero or future FormatVersion discriminators, intermediate GitOid lengths (41..=63), malformed RequirementTag strings, non-lowercase leading CrateName bytes, and out-of-bounds payloads fail closed

  Rule: ClaimStatus lifecycle transitions enforce terminal absorption and human ruling boundaries

    @BABL-02
    Scenario: Claim lifecycle transitions block terminal exits and raw auto-acceptance
      Given every pair of ClaimStatus states and every SignalSource paired with every ClaimStatus
      When lifecycle transition and producer authorization laws evaluate
      Then Superseded and Rejected permit zero outgoing transitions
      And Observed never transitions directly to Accepted and no ClaimStatus self-transitions
      And automated SignalSource variants never authorize Accepted, Superseded, or Rejected
      And HumanRuling authorizes every HumanVerdict outcome without authorizing raw Observed or Inferred

  Rule: WorkStratum and PreventionLayer enforce strict ordering and non-regressing supersession

    @BABL-03
    Scenario: WorkStratum and PreventionLayer ordering laws are strict total orders
      Given all WorkStratum levels from L4 down to L1 and all PreventionLayer levels from TypeShape down to Guidance
      When rank comparison and prevention-ladder supersession checks execute
      Then WorkStratum ranks strictly decrease from L4 (4) to L1 (1)
      And PreventionLayer strength ranks strictly decrease from TypeShape (5) to Guidance (1)
      And PreventionLayer supersession succeeds iff the proposed layer is at least as strong as the older layer
