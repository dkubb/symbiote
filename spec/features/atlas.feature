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
      When PatternVersion construction and next_version run
      Then PatternVersion rejects 0
      And PatternVersion 1 increments to 2
      And PatternVersion 65535 returns None from next_version
