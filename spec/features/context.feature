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
  Scenario: Context accepts sequences up to MAX_CONTEXT_ITEMS
    Given a sequence of 256 items
    When the caller constructs a Context from that sequence
    Then construction succeeds with all 256 items in exact order

  @CTX-005
  Scenario: Context rejects sequences larger than MAX_CONTEXT_ITEMS
    Given a sequence of 257 items
    When the caller constructs a Context from that sequence
    Then construction returns ContextError::LimitExceeded

  @CTX-006
  Scenario: Context extend appends suffix items immutably
    Given a Context containing items 1 and 2
    When the caller extends the Context with items 3 and 4
    Then the returned Context contains items 1, 2, 3, and 4
    And the original Context still contains only items 1 and 2

  @CTX-007
  Scenario: Context extend rejects combined length above MAX_CONTEXT_ITEMS
    Given a Context containing 255 items
    When the caller extends the Context with 2 items
    Then extend returns ContextError::LimitExceeded

  @CTX-008
  Scenario: common_prefix_len finds the maximal shared prefix across slices
    Given slices [1, 2, 3], [1, 2, 4], and [1, 2, 5, 6]
    When the caller computes common_prefix_len
    Then common_prefix_len returns 2
    And an empty slice list returns 0

  @CTX-009
  Scenario: Context join rejects an empty input slice
    Given an empty list of Context inputs
    When the caller invokes Context::join
    Then join returns ContextError::EmptyJoin

  @CTX-010
  Scenario: Context join on one Context returns an equal Context
    Given one Context containing items 1, 2, and 3
    When the caller invokes Context::join on that single Context
    Then join returns a Context equal to [1, 2, 3]

  @CTX-011
  Scenario: Context join deduplicates the longest common prefix once
    Given Context [1, 2, 3] on port 0 and Context [1, 2, 4] on port 1
    When the caller invokes Context::join in port order
    Then join returns [1, 2, 3, 4]

  @CTX-012
  Scenario: Context join preserves declared input-port order
    Given Context [1, 2] and Context [1, 3]
    When the caller joins [1, 2] before [1, 3]
    Then join returns [1, 2, 3]
    And when the caller joins [1, 3] before [1, 2]
    Then join returns [1, 3, 2]

  @CTX-013
  Scenario: Context join rejects combined length above MAX_CONTEXT_ITEMS
    Given Context A with 200 distinct items and Context B with 100 distinct items sharing no prefix
    When the caller invokes Context::join
    Then join returns ContextError::LimitExceeded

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
    And interning Context [2] returns ContextError::LimitExceeded

  @CTX-018
  Scenario: ContextStore caps distinct entries at MAX_CONTEXT_STORE_ENTRIES with hash-indexed deduplication
    Given an empty ContextStore
    When the caller interns MAX_CONTEXT_STORE_ENTRIES distinct Context values and re-interns an existing value
    Then all MAX_CONTEXT_STORE_ENTRIES distinct Contexts receive ascending ContextIds and the duplicate reuses its existing ContextId
    And interning one additional distinct Context returns ContextError::StoreCapacityExceeded
    And restoring more than MAX_CONTEXT_STORE_ENTRIES entries returns ContextStoreError::CapacityExceeded

  @CTX-019
  Scenario: ContextStore rejects Context values whose payload exceeds MAX_CONTEXT_TOTAL_BYTES
    Given an empty ContextStore
    When the caller interns a Context at MAX_CONTEXT_TOTAL_BYTES and then a Context at MAX_CONTEXT_TOTAL_BYTES + 1 bytes
    Then the Context at MAX_CONTEXT_TOTAL_BYTES interns cleanly
    And the Context exceeding MAX_CONTEXT_TOTAL_BYTES returns ContextError::ByteLimitExceeded without invoking persist or advancing next_id
    And restoring an entry exceeding MAX_CONTEXT_TOTAL_BYTES returns ContextStoreError::ByteLimitExceeded
