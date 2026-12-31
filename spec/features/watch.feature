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
      And every verification command executes inside the detached worktree with an isolated build target directory outside the active repository
      And a relative scratch directory resolves once against the current working directory so Git worktree commands, isolated build target directories, command working directories, and cleanup all target the same absolute directory
      And the active repository working tree remains unmodified and the detached scratch worktree is removed on exit

  Rule: Budgeted verification passes append FormatVersion 2 watch records carrying FormatVersion 1 Observed SignalEvent payloads that replay into SignalLog

    @WATCH-03
    Scenario: Static verify and bounded DST passes emit valid Observed SignalEvent lines to the append-only signal log
      Given a watched commit evaluated through static verify and bounded DST passes under pass budget bounds
      When both passes finish across passing, oracle-failing, harness-failing, and timed-out outcomes
      Then each pass appends one watch signal log record with FormatVersion 2 carrying a FormatVersion 1 Observed SignalEvent linked to the commit OID in the append-only JSONL signal log
      And replaying the signal log admits every emitted SignalEvent cleanly into SignalLog with intact causal parent links
      And any failed write or sync rolls the signal log back to its pre-append byte length without advancing the sequence cursor or leaving duplicate EventId sequences, and fails closed if rollback itself fails

  Rule: Mid-cycle preemption checkpoints completed signals, cleans up the superseded worktree, and switches to the newer commit

    @WATCH-04
    Scenario: Newer commit OID arriving mid-cycle preempts remaining passes and evaluates the newer tip cleanly
      Given a watched ref that advances from commit S to commit S2 after the first verification pass on S finishes
      When sym watch executes two bounded cycles over the injectable ports
      Then the completed pass observation for S remains checkpointed in the append-only signal log
      And the remaining pass for S is marked preempted, the detached scratch worktree for S is cleaned up, and S2 is evaluated next

  Rule: Watch JSON reports and append-only signal logs emit FormatVersion 2, preserve legacy FormatVersion 1 signal log read compatibility, and fail closed on unsupported discriminators

    @WATCH-05
    Scenario: Watch JSON output and JSONL signal log match checked-in V2 golden fixtures, read legacy V1 logs, and reject unsupported discriminators
      Given checked-in V2 golden fixtures for the sym watch JSON report and append-only JSONL signal log, checked-in legacy V1 signal log fixtures, and tampered payloads with unsupported format discriminators
      When the watch report formatter renders the report and the signal log replay parser decodes valid V2, legacy V1, and tampered logs
      Then the rendered watch JSON matches the checked-in V2 golden fixture with explicit FormatVersion 2
      And the golden V2 and legacy V1 JSONL signal logs replay cleanly into SignalLog while zero, future, or mismatched FormatVersion seed window payloads fail closed

  Rule: Continuous idle exploration persists per-commit seed cursors in the signal log and resumes non-overlapping seed windows across restarts

    @WATCH-06
    Scenario: Consecutive idle cycles and process restart advance non-overlapping seed windows per commit
      Given a watched local repository in continuous mode with a persistent JSONL signal log
      When consecutive idle cycles evaluate commit S, the listener restarts against the same signal log, and a newer commit S2 later arrives
      Then consecutive sweeps on S execute strictly non-overlapping start-seed and seed-count windows across restarts whenever every track finishes the requested window and persist only those executed window coordinates without derived axis offsets in FormatVersion 2 records
      And replaying legacy FormatVersion 1 continuous signal logs still restores the commit seed cursor while S2 begins cleanly from its own seed cursor without repeating covered windows for S

  Rule: Periodic coverage plateau probes and diff-scoped mutation audits require a scheduled DST seed-window pass and emit Observed signals with reproducible witnesses

    @WATCH-07
    Scenario: Periodic coverage and mutant discovery probes run only with scheduled DST passes and append typed Observed signals to the causal log
      Given a watched commit evaluated with periodic coverage and diff-scoped mutation probe cadences
      When consecutive coverage probes stagnate with uncovered lines and the diff-scoped mutation audit reports a surviving mutant
      Then the signal log appends a coverage plateau Observed signal linked to the commit OID
      And the signal log appends a surviving mutant Observed signal carrying a reproducible surviving mutant witness that replays cleanly into SignalLog
      And a periodic probe cadence N (accepted in 1..=10,000 and rejected outside that range) is due when completed DST seed windows + 1 (saturating at 4,294,967,295) is divisible by N (so cadence 2 first triggers on window 2)
      And each configured periodic cadence (--cov-probe-every or --mutants-probe-every) replaces its corresponding initial budget selection independently (so on a fresh commit --continuous --max-passes 4 --cov-probe-every 2 runs verify, DST, and mutants on window 1 while deferring coverage until window 2)
      And periodic coverage and mutation probes run only when a DST seed-window pass is scheduled in the cycle (seed cursor at or below 1,000,000,000 and max-passes at least 2), can exceed max-passes 2 when due alongside that DST pass, and are skipped when max-passes is 1 or the seed cursor reaches 1,000,000,001
      And without a periodic cadence, initial budget selection applies in single-pass mode or on the first unverified cycle of a commit in continuous mode before static verification is recorded (max-passes 3 selects coverage, max-passes 4 adds mutation, and coverage always precedes mutation whenever both are scheduled) and still runs even when the seed cursor reaches 1,000,000,001
      And retrying a harness-failed or timed-out DST sweep can repeat due periodic probes for the scheduled window without advancing the seed cursor

  Rule: Strict cycle window budgets and mid-exploration preemption bound compute and remove scratch worktrees cleanly

    @WATCH-08
    Scenario: Exhausted cycle budget halts further passes and newer commit arrival preempts idle exploration cleanly
      Given a watched repository configured with an explicit cycle window millisecond budget in continuous mode
      When one cycle exhausts its millisecond budget before the next pass and a later cycle observes a newer commit OID mid-exploration
      Then no pass spawns after the cycle budget is exhausted and the timed-out boundary is logged without advancing the uncovered seed cursor
      And mid-exploration preemption removes the superseded detached scratch worktree and switches cleanly to the newer commit OID

  Rule: Default signal logs live below the repository common Git directory and stay shared across worktrees

    @WATCH-09
    Scenario: Watch and babl-f report share one durable default signal log below the common Git directory
      Given a local Git repository with a linked worktree and a separate system temporary directory
      When sym watch evaluates a commit with no explicit signal log path and sym babl-f report runs without an explicit signal log path
      Then the default watch signal log is written below the repository common Git directory outside the system temporary directory while scratch worktrees stay temporary
      And evaluating from the linked worktree and running babl-f report from either checkout resolve the same durable signal log

  Rule: Failed DST sweeps emit typed seed witnesses for every reported failure and persist bounded content-addressed pass output next to the signal log

    @WATCH-10
    Scenario: Failed DST sweeps emit per-failure seed witnesses and persist bounded SHA-256 output artifacts
      Given a watched local repository where a bounded DST sweep finishes every seed-window track with verbose build output and reports both single-seed and whole-window oracle failures
      When sym watch executes the sweep, emits the failure signals, and cleans up the detached scratch worktree
      Then the signal log appends one FormatVersion 2 watch record carrying a FormatVersion 1 Observed SignalEvent with a DstSeed ReproWitness linked to the DST seed-window requirement tag for each reported failure with track, trial, repeatability or window size, replay command, and SHA-256 ArtifactDigest details and attaches the persisted seed window only to the final failure signal so the commit seed cursor advances only after every failure signal commits
      And if a kill, power loss, or failed append interrupts a multi-failure sweep before its final signal commits, the commit seed cursor stays unchanged so the next run re-executes the seed window and harmlessly re-logs any earlier flushed failure witnesses rather than losing remaining failures
      And the bounded pass output containing the failing lines remains persisted in the content-addressed artifacts directory next to the signal log after scratch worktree cleanup
      And persisting pass output verifies any pre-existing regular file at the target digest path within bounded byte limits and atomically replaces damaged, overlong, unreadable, or non-regular entries with the verified output bytes
      And replaying the signal log, the checked-in V2 golden fixture, and the legacy V1 golden fixture admits every SignalEvent cleanly into SignalLog with intact witnesses and causal parent links

  Rule: Harness failures preserve the uncovered seed window and bound consecutive retries per commit

    @WATCH-11
    Scenario: Build errors, partial sweeps without complete track receipts, and repeated harness failures preserve the seed cursor and bound retries
      Given a watched local repository in continuous mode where a commit fails to build or fails with incomplete seed-window track receipts
      When consecutive watch cycles attempt the commit until the consecutive harness retry ceiling is reached and a newer commit later arrives
      Then no harness-failed sweep advances the persisted commit seed cursor while any reported seed failure witness still persists cleanly
      And once the consecutive harness retry ceiling is reached the broken commit stops spawning further sweeps while the newer commit evaluates from its own seed cursor

  Rule: Consecutive cycles on one commit reuse one pinned worktree and build cache, execute seed-window tracks only after the first completed window, and clean up deterministically

    @WATCH-12
    Scenario: Consecutive cycles on one commit reuse one worktree and target directory, switch to seed-tracks-only after the first completed window, and bound active builds to one across commit changes, preemption, errors, and exit
      Given a watched local repository in continuous mode with a persistent JSONL signal log
      When consecutive cycles evaluate commit S across multiple seed windows, a newer commit S2 later arrives, and another listener encounters a mid-cycle error or preemption
      Then consecutive cycles on commit S execute inside the same detached worktree and isolated build cache directory with at most one active worktree and target directory on disk at any time
      And the first uncompleted sweep on a commit executes the full simulation suite while every sweep after the first completed window on that commit passes the seed-tracks-only option across cycles and restarts
      And commit change, preemption, harness retry exhaustion, mid-cycle error, and normal or interrupted exit each remove the active detached worktree and target directory deterministically

  Rule: Default scratch directories isolate per repository under the common Git directory and hold an exclusive scratch lock for the full run

    @WATCH-13
    Scenario: Distinct repositories receive separate default scratch directories while concurrent watchers targeting the same scratch directory fail closed before cleanup
      Given two distinct local Git repositories, a linked worktree of the first repository, and a shared system temporary directory
      When sym watch evaluates commits without an explicit scratch directory across both repositories and a second watcher starts concurrently against the same scratch directory
      Then the two distinct repositories resolve distinct per-repository default scratch directories under the system temporary directory so neither removes the active worktree of the other
      And the linked worktree resolves the same default scratch directory as its parent repository
      And a concurrent watcher targeting a locked scratch directory fails closed before removing any stale or active worktrees or build caches, while a later watcher after the active watcher exits or drops its lock acquires the lock and cleans stale leftovers

  Rule: Sweeps exceeding the per-sweep failure witness ceiling select witnesses round-robin across failing tracks, emit one overflow notice naming omitted tracks, and still advance the seed cursor

    @WATCH-14
    Scenario: Failed DST sweeps exceeding the witness ceiling select witnesses round-robin across tracks and emit an explicit overflow notice while advancing the seed cursor
      Given a watched local repository where a finished bounded DST sweep prints more distinct failure diagnostics across multiple failing tracks than the per-sweep witness limit
      When sym watch executes the sweep and persists the failure observations
      Then the signal log records up to the witness limit of DstSeed ReproWitness observations selected round-robin across failing tracks so every failing track receives at least one witness while capacity permits
      And the signal log appends one additional Observed overflow notice naming the total printed failures, recorded and omitted counts, and every track with an omitted printed failure while prioritizing zero-witness tracks first
      And the commit seed cursor advances cleanly and replaying the signal log admits every emitted SignalEvent into SignalLog with intact causal parent links

  Rule: Control characters become spaces and non-control non-ASCII characters escape before bounding so watch passes keep running

    @WATCH-15
    Scenario: Failed passes with accented letters, box-drawing characters, emojis, or control characters keep sym watch running
      Given a watched local repository where a failed pass prints accented letters, box-drawing characters, emojis, or control characters
      When sym watch formats the pass summary and records the observation in the signal log
      Then control characters including Unicode C1 controls become spaces
      And non-control non-ASCII characters escape before bounding to 512 bytes without splitting an escape sequence
      And sym watch records the observation and keeps running without stopping on the summary
      And completed seed-window sweeps advance the commit seed cursor while unfinished harness failures keep the cursor unchanged
