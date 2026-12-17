Feature: Bounded Context values, join, and EffectiveInput keys

  @CTX-001
  Scenario: ContextId accepts valid identifiers
    Given raw identifier values 1 and 9223372036854775807
    When the caller constructs each ContextId
    Then each ContextId succeeds with the original integer value

  @CTX-002
  Scenario: ContextId rejects out-of-range identifiers
    Given raw identifier values 0 and 9223372036854775808
    When the caller constructs each ContextId
    Then each ContextId construction fails

  @CTX-003
  Scenario: Empty Context starts with zero items
    When the caller constructs an empty Context
    Then the Context reports length 0
    And the Context reports empty status

  @CTX-004
  Scenario: Context accepts sequences up to the item limit
    Given a sequence of 256 items
    When the caller constructs a Context from that sequence
    Then construction succeeds with all 256 items in exact order

  @CTX-005
  Scenario: Context rejects sequences larger than the item limit
    Given a sequence of 257 items
    When the caller constructs a Context from that sequence
    Then construction fails with a limit-exceeded error

  @CTX-006
  Scenario: Context extension appends suffix items immutably
    Given a Context containing items 1 and 2
    When the caller extends the Context with items 3 and 4
    Then the returned Context contains items 1, 2, 3, and 4
    And the original Context still contains only items 1 and 2

  @CTX-007
  Scenario: Context extension rejects combined length above the item limit
    Given a Context containing 255 items
    When the caller extends the Context with 2 items
    Then extension fails with a limit-exceeded error

  @CTX-008
  Scenario: Shared prefix length finds the maximal common prefix across sequences
    Given sequences [1, 2, 3], [1, 2, 4], and [1, 2, 5, 6]
    When the caller computes the maximal shared prefix length
    Then the shared prefix length equals 2
    And an empty list of sequences returns 0

  @CTX-009
  Scenario: Context join rejects an empty input list
    Given an empty list of Context inputs
    When the caller joins the Context inputs
    Then joining fails with an empty-join error

  @CTX-010
  Scenario: Context join on one Context returns an equal Context
    Given one Context containing items 1, 2, and 3
    When the caller joins that single Context
    Then joining returns a Context equal to [1, 2, 3]

  @CTX-011
  Scenario: Context join deduplicates the longest common prefix once
    Given Context [1, 2, 3] on port 0 and Context [1, 2, 4] on port 1
    When the caller joins the Contexts in port order
    Then joining returns [1, 2, 3, 4]

  @CTX-012
  Scenario: Context join preserves declared input-port order
    Given Context [1, 2] and Context [1, 3]
    When the caller joins [1, 2] before [1, 3]
    Then joining returns [1, 2, 3]
    And when the caller joins [1, 3] before [1, 2]
    Then joining returns [1, 3, 2]

  @CTX-013
  Scenario: Context join rejects combined length above the item limit
    Given Context A with 200 distinct items and Context B with 100 distinct items sharing no prefix
    When the caller joins Context A and Context B
    Then joining fails with a limit-exceeded error

  @CTX-014
  Scenario: EffectiveInput keys with equal capability and Context are equal
    Given two EffectiveInput values built with capability "summarize" and equal Context [1, 2]
    When the caller compares the two EffectiveInput values
    Then both EffectiveInput values compare equal and produce equal hashes

  @CTX-015
  Scenario: EffectiveInput keys with differing capability or Context are unequal
    Given an EffectiveInput with capability "summarize" and Context [1, 2]
    When the caller compares it against capability "translate" or Context [1, 3]
    Then both comparisons report inequality

  @CTX-016
  Scenario: ContextStore allocates deterministic ContextIds and deduplicates content
    Given an empty ContextStore
    When the caller interns Context [1, 2], Context [1, 3], and Context [1, 2] again
    Then the first Context receives ContextId 1
    And the second Context receives ContextId 2
    And the repeated Context returns ContextId 1
    And ContextStore lookup by ContextId returns each stored Context

  @CTX-017
  Scenario: ContextStore rejects new Context values after ContextId exhaustion
    Given a ContextStore started at ContextId 9223372036854775807
    When the caller interns Context [1] and then interns Context [2]
    Then the first intern returns ContextId 9223372036854775807
    And interning Context [1] again returns ContextId 9223372036854775807
    And interning Context [2] fails with a limit-exceeded error

  @CTX-018
  Scenario: ContextStore caps distinct entries at the store entry limit with hash-indexed deduplication
    Given an empty ContextStore
    When the caller interns the maximum distinct Context entries and re-interns an existing value
    Then all distinct Contexts receive ascending ContextIds and the duplicate reuses its existing ContextId
    And interning one additional distinct Context fails with a store-capacity-exceeded error
    And restoring more than the maximum distinct Context entries fails with a store-capacity-exceeded error

  # Bounds Policy (1x expected worst case -> 2x hard ceiling):
  # - Context item count: expected worst case 128 items -> hard ceiling 256 items.
  # - Context payload bytes: expected worst case 1 MiB -> hard ceiling 2 MiB (enforced by construction).
  # - ContextStore distinct entries: expected worst case 32,769 entries -> hard ceiling 65,537 entries (derived from maximum event capacity + 1).

  @CTX-019
  Scenario: Context enforces the maximum Context payload byte limit by construction across creation, extend, join, and storage
    Given an empty ContextStore
    When the caller constructs and interns a Context at the maximum Context byte limit and attempts to construct, extend, or join Contexts exceeding the limit
    Then the Context at the maximum byte limit constructs and interns cleanly
    And constructing, extending, or joining any Context exceeding the maximum byte limit fails immediately with a byte-limit-exceeded error without mutating or advancing the ContextStore
