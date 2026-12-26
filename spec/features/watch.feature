Feature: Post-Push Watch Listener Over Immutable Detached Worktrees

  Rule: Watch CLI flags enforce bounded domains, safe Git refs, and mutually exclusive cycle limits

    @WATCH-01
    Scenario: Watch CLI parsing applies main ref defaults and rejects unsafe refs or conflicting cycle flags
      Given sym watch invocations with default flags, explicit bounded poll and budget flags, unsafe Git ref names, and conflicting once and max-cycles flags
      When parse_cli_args parses each invocation
      Then the default invocation targets ref main with bounded poll interval, pass budget, DST seed count, and two verification passes
      And unsafe Git refs with leading dashes or double dots and conflicting once and max-cycles flags fail closed

  Rule: Each evaluated commit pins an immutable detached worktree with an isolated build target directory and cleans up deterministically

    @WATCH-02
    Scenario: Detached worktree pinning isolates CARGO_TARGET_DIR and cleans stale scratch worktrees on startup and exit
      Given a local Git repository with a tip commit on main and a stale scratch worktree under the configured scratch directory
      When sym watch evaluates the tip once over injectable process, clock, temporary identifier, and drain-wait ports
      Then stale scratch worktrees are removed on startup before pinning a fresh detached worktree at the commit OID
      And every verification command executes inside the detached worktree with an isolated CARGO_TARGET_DIR outside the active repository
      And the active repository working tree remains unmodified and the detached scratch worktree is removed on exit

  Rule: Budgeted verification passes append FormatVersion 1 Observed SignalEvent lines that replay into SignalLog

    @WATCH-03
    Scenario: Static verify and bounded DST passes emit valid Observed SignalEvent lines to the append-only signal log
      Given a watched commit evaluated through static verify and bounded DST passes under pass budget bounds
      When both passes finish across passing, failing, and timed-out outcomes
      Then each pass appends one FormatVersion 1 Observed SignalEvent line linked to the commit OID in the append-only JSONL signal log
      And replaying the signal log admits every emitted SignalEvent cleanly into SignalLog with intact causal parent links

  Rule: Mid-cycle preemption checkpoints completed signals, cleans up the superseded worktree, and switches to the newer commit

    @WATCH-04
    Scenario: Newer commit OID arriving mid-cycle preempts remaining passes and evaluates the newer tip cleanly
      Given a watched ref that advances from commit S to commit S2 after the first verification pass on S finishes
      When sym watch executes two bounded cycles over the injectable ports
      Then the completed pass observation for S remains checkpointed in the append-only signal log
      And the remaining pass for S is marked preempted, the detached scratch worktree for S is cleaned up, and S2 is evaluated next

  Rule: Watch JSON reports and append-only signal logs preserve FormatVersion 1 compatibility against checked-in golden fixtures

    @WATCH-05
    Scenario: Watch JSON output and JSONL signal log match checked-in V1 golden fixtures and reject unsupported discriminators
      Given checked-in V1 golden fixtures for the sym watch JSON report and append-only JSONL signal log plus tampered payloads with unsupported format discriminators
      When format_watch_report renders the report and parse_and_replay_signal_log decodes valid and tampered logs
      Then the rendered watch JSON matches the checked-in V1 golden fixture with explicit format_version 1
      And the golden JSONL signal log replays cleanly into SignalLog while zero or future format_version discriminators fail closed
