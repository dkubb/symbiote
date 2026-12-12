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
