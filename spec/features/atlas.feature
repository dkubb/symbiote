Feature: Externalized WorkflowNet Pattern Catalog and Combinators

  Rule: PatternId and PatternVersion enforce bounded identifiers

    @ATLAS-01
    Scenario: PatternId trims ASCII whitespace and accepts valid lowercase identifiers
      Given raw PatternId strings with surrounding ASCII spaces and allowed lowercase characters
      When PatternId construction runs
      Then PatternId construction succeeds with the trimmed identifier

    @ATLAS-02
    Scenario: PatternId rejects empty, oversized, uppercase, and non-ASCII identifiers
      Given raw PatternId strings that are empty, whitespace-only, over 64 bytes, uppercase, or non-ASCII
      When PatternId construction runs
      Then PatternId construction fails for each invalid input

    @ATLAS-03
    Scenario: PatternVersion enforces positive bounds and overflow-safe incrementing
      Given raw PatternVersion values 0, 1, and 65535
      When PatternVersion construction and version incrementing run
      Then PatternVersion rejects 0
      And PatternVersion 1 increments to 2
      And incrementing PatternVersion 65535 returns absence

  Rule: Pattern validates externalized WorkflowNet values across JSON and JSON Schema

    @ATLAS-04
    Scenario: Pattern round-trips through JSON and preserves identity, version, and WorkflowNet
      Given a valid Pattern containing a PatternId, PatternVersion, and WorkflowNet
      When Pattern serializes to JSON and deserializes back
      Then deserialization succeeds with an equal Pattern

    @ATLAS-05
    Scenario: Pattern JSON deserialization rejects unknown fields and invalid WorkflowNet payloads
      Given JSON payloads with an unknown top-level field, an invalid PatternId, an invalid PatternVersion, or an unguarded PetriNet conflict
      When Pattern JSON deserialization runs on each payload
      Then deserialization fails for every invalid payload

    @ATLAS-06
    Scenario: Pattern JSON Schema export produces a closed JSON Schema for Pattern
      When Pattern JSON Schema export runs for string actions and GuardTag guards
      Then the schema title is "Pattern" with "additionalProperties" set to false
      And the schema defines "id", "version", and "workflow" properties

  Rule: Pure combinators produce validated WorkflowNet values with verified bounds

    @ATLAS-07
    Scenario: Sequence combinator builds a linear WorkflowNet and rejects empty or oversized inputs
      Given action lists of length 0, 3, 1023, and 1024
      When the sequence combinator runs on each action list
      Then length 3 produces a linear WorkflowNet with 4 places and 3 transitions
      And length 1023 succeeds at the maximum Place limit
      And length 0 fails with an empty-steps rejection
      And length 1024 fails with a place-limit-exceeded rejection

    @ATLAS-08
    Scenario: Fan-out-join combinator forks parallel branches and rejoins in declared branch order
      Given a starter action, three parallel branch actions, and a joiner action
      When the fan-out-join combinator builds the WorkflowNet and branches fire out of order
      Then the joiner consumes Dependency tokens in declared branch order
      And empty or oversized branch lists fail with empty-branches or branch-limit-exceeded rejections

    @ATLAS-09
    Scenario: Guarded-branch combinator builds conflict-resolved decisions with or without a joiner
      Given a router action and branches paired with distinct GuardTag values
      When the guarded-branch combinator builds WorkflowNets without a joiner and with a joiner
      Then both WorkflowNets enforce ConflictsResolved on the shared decision Place
      And duplicate GuardTag values fail with a duplicate-guard rejection
      And empty or oversized branch lists fail with empty-branches or branch-limit-exceeded rejections

    @ATLAS-10
    Scenario: Composite combinator nests a child WorkflowNet inside a Composite Transition
      Given a validated child WorkflowNet built as a linear sequence
      When the composite combinator wraps the child WorkflowNet
      Then the enclosing WorkflowNet contains one Composite Transition from entry to exit
      And the Composite Transition preserves the exact child WorkflowNet body

    @ATLAS-11
    Scenario: Terminal-branch combinator forks a non-returning Terminal side-branch alongside exit
      Given a main action and a side action
      When the terminal-branch combinator constructs the WorkflowNet and the main Transition fires
      Then the exit Place receives a Token without waiting for the side Transition
      And firing the side Transition deposits a Token into the single Terminal Place

  Rule: PatternCatalog stores versioned Pattern entries deterministically

    @ATLAS-12
    Scenario: PatternCatalog registers versions, resolves exact and latest versions, and lists sorted IDs
      Given an empty PatternCatalog
      When patterns for zeta/plan v1 and alpha/plan v3, v1, and v2 register out of order
      Then exact lookup returns each registered version
      And latest lookup returns alpha/plan v3 and zeta/plan v1
      And listing identifiers returns alpha/plan before zeta/plan

    @ATLAS-13
    Scenario: PatternCatalog rejects duplicate PatternId and PatternVersion registration
      Given a PatternCatalog containing core/review at version 1
      When a second Pattern with core/review at version 1 registers
      Then registration fails with a duplicate-version rejection
      And the original Pattern remains stored unchanged

  Rule: WorkflowAction separates zero-token native transitions from routed LLM transitions

    @ATLAS-14
    Scenario: WorkflowAction distinguishes NativeTransition and LlmTransition in JSON and JSON Schema
      Given a NativeTransition with a label and NativeOperation and an LlmTransition with a label and CapabilityClass
      When both WorkflowAction values serialize to JSON and deserialize back
      Then both round-trip with kind tags "native" and "llm"
      And NativeTransition has a zero token cost bound
      And Pattern JSON Schema export for WorkflowAction closes "additionalProperties" on both variants

    @ATLAS-15
    Scenario: WorkflowAction rejects unknown fields, duplicate keys, and invalid domain values
      Given JSON payloads with an LLM field on a native variant, a raw model on an LLM variant, duplicate keys, or invalid label values
      When WorkflowAction deserialization runs on each payload
      Then deserialization fails for every invalid payload

  Rule: RoutingPolicy maps every CapabilityClass deterministically and accounts for workflow token budgets

    @ATLAS-16
    Scenario: RoutingPolicy resolves every CapabilityClass totally and plans NativeTransition at zero tokens
      Given a validated RoutingPolicy assigning a ModelRoute with positive token budget to each CapabilityClass
      When RoutingPolicy resolves NativeTransition and LlmTransition actions
      Then every NativeTransition resolves to a native execution plan with zero token cost
      And every LlmTransition resolves to an LLM execution plan with the exact ModelRoute for its CapabilityClass

    @ATLAS-17
    Scenario: WorkflowCostSummary proves zero-token native workflows and monotonic static budget reduction
      Given a pure native WorkflowNet and a mixed WorkflowNet with native and LLM transitions
      When RoutingPolicy summarizes each WorkflowNet
      Then native plus LLM Transition counts equal total atomic Transitions for both workflows
      And the pure native WorkflowNet reports zero LLM Transitions and zero static LLM token budget
      And converting an LlmTransition to a NativeTransition strictly reduces the static per-transition LLM token budget sum

  Rule: Built-in SDLC patterns provide validated reusable WorkflowNets for PatternCatalog

    @ATLAS-18
    Scenario: Built-in SDLC patterns satisfy WorkflowNet soundness, JSON round-trip, and cost invariants
      When all four built-in SDLC Patterns are constructed
      Then core/sdlc-implement-gate contains five native and one LLM Transition
      And core/sdlc-review-fixup routes clean and findings branches with conflict-resolved guards
      And core/sdlc-integrate contains three native and zero LLM Transitions with zero static LLM token budget
      And core/sdlc-full-pipeline contains more native Transitions than LLM Transitions and round-trips through JSON

    @ATLAS-19
    Scenario: Built-in SDLC registration seeds a PatternCatalog deterministically and rejects duplicate seeding
      Given an empty PatternCatalog for WorkflowAction
      When built-in SDLC Pattern registration runs once and then runs a second time
      Then the first registration installs all four version 1 SDLC Patterns in sorted PatternId order
      And the second registration fails with a duplicate-version rejection
      And preflighting a partially seeded catalog fails with a duplicate-version rejection without mutating the catalog

  Rule: Pattern JSON Schema identity prevents generic parameter collisions

    @ATLAS-20
    Scenario: Length-prefixed Pattern schema identifier stays disjoint for delimiters
      Given Pattern types with comma-bearing and colon-bearing parameter identifiers
      When Pattern JSON Schema generation runs
      Then the Pattern schema identifier encodes action and guard identifiers as <len>:<id>
      And distinct parameter splits produce distinct Pattern schema identifier values
      And combined Pattern tuple schemas keep separate valid definitions
