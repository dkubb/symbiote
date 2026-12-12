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
