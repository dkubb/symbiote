Feature: Externalized WorkflowNet Pattern Catalog and Combinators

  Rule: PatternId enforces bounded lowercase identifiers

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
