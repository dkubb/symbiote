Feature: Causal Signal, Claim Lifecycle, and Trade-Off Schema

  Rule: Closed sets and bounded domain wrappers enforce invariant bounds and wire values

    @BABL-01
    Scenario: Closed sets and domain wrappers enforce bounds, normalization, and wire round-trips
      Given closed sets WorkStratum (L4, L3, L2, L1), ClaimStatus (observed, inferred, proposed, accepted, contested, superseded, rejected), PreventionLayer (type_shape, boundary_proof, deterministic_tool, evaluation, guidance), SignalSource (dst_sweep, dst_cov, dst_mutants, soft_limit, run_plan_telemetry, static_verify, cross_review, clean_room_rebuild_drill, human_ruling), and HumanVerdict (accepted, modified, superseded, rejected, contested, deferred)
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

  Rule: SignalEvent enforces cross-field compatibility, distinct tension rules, and causal parent linkage

    @BABL-04
    Scenario: SignalEvent rejects unauthorized sources, incompatible bodies, self-tensions, and unparented rulings
      Given Observation, Proposal, PreferenceTension, and HumanRuling payloads linking GitOid, AffectedCrates, LinkedTags, and CausalParents
      When SignalEvent construction validates cross-field invariants
      Then automated sources attempting Accepted fail with UnauthorizedSourceStatus
      And mismatched body and ClaimStatus combinations fail with IncompatibleBodyStatus
      And PreferenceTension and TradeOffCaseStudy reject identical competing rules
      And ProposalPayload rejects superseding a strictly stronger PreventionLayer
      And HumanRuling fails closed when source is not HumanRuling, target_event is absent from causal_parents, a non-agreeing HumanVerdict carries non-empty RuleTransitions, or explicit RuleTransitions target the TradeOffCaseStudy winning rule

  Rule: ReproWitness captures typed DST, mutant, historical backtest, and artifact evidence

    @BABL-05
    Scenario: ReproWitness preserves DST seed, surviving mutant, backtest clean-catch, and ArtifactDigest semantics
      Given DstSeed, SurvivingMutant, HistoricalBacktest, and ArtifactEvidence witnesses
      When clean-catch classification and JSON round-trip validation execute
      Then HistoricalBacktest reports clean catch iff pre_fix_caught is true and post_fix_false_positives is zero
      And every witness variant preserves its typed GitOid, RequirementTag, CrateName, MutantSpec, and ArtifactDigest fields across serialization

  Rule: SignalLog enforces EventLog causal closure and ClaimStatus transition laws

    @BABL-06
    Scenario: SignalLog admits valid causal chains and refuses missing parents or illegal lifecycle transitions
      Given a SignalLog backed by EventLog admitting Observed, Proposed, Contested, and HumanRuling SignalEvents
      When causal admission and query filters execute
      Then valid causal chains advance CausalDepth deterministically and expose crate, RequirementTag, PreferenceTension, active contested tension, and TradeOffCaseStudy queries
      And active contested tension queries exclude PreferenceTension events already resolved by a HumanRuling
      And missing causal parents fail closed with a missing-cause refusal
      And HumanRuling transitions violating projected ClaimStatus lifecycle laws (including any ruling after terminal Rejected or Superseded) fail closed with a domain-rejected refusal

  Rule: Wire compatibility enforces explicit FormatVersion discrimination across golden V1 fixtures

    @BABL-07
    Scenario: Golden V1 JSON fixtures decode cleanly and round-trip with identical SignalEvent values
      Given checked-in V1 golden JSON fixtures for observation, proposal, preference_tension, and human_ruling payloads
      When the JSON codec decodes and re-encodes each golden fixture
      Then every fixture decodes with FormatVersion V1 and round-trips to an identical SignalEvent

  Rule: Tampered wire payloads fail closed without bypassing FormatVersion or domain invariants

    @BABL-08
    Scenario: Tampered JSON payloads with unsupported FormatVersion or invariant violations fail closed
      Given JSON payloads with omitted format_version, format_version 0, format_version 2, duplicate affected_crates, identical PreferenceTension rules, unparented HumanRuling targets, duplicate, unauthorized, or winner-contradicting RuleTransitions, or unknown fields
      When the JSON codec decodes each tampered payload into SignalEvent
      Then every tampered payload fails closed without constructing a SignalEvent

  Rule: EventLogSoftLimitObserver persists 1x soft-limit crossings as subgraph-bound Observed signals

    @BABL-09
    Scenario: EventLogSoftLimitObserver records 1x soft-limit crossings into a durable causal signal log
      Given an EventLogSoftLimitObserver bound to a local append-only babl JSONL causal log and a validated GitOid
      When bounded Tier 0 resources cross their 1x expected worst-case soft limits ahead of 2x ceilings
      Then every crossing is emitted with SignalSource SoftLimit, ClaimStatus Observed, explicit format_version 1, and owning affected crates and requirement tags
      And reopening the JSONL log replays identical causal depths and continues sequence numbers monotonically

  Rule: Operational run-plan telemetry records one signal per job and threshold breach kind alongside parse rejections and retry or in-doubt episodes

    @BABL-10
    Scenario: Operational telemetry records at most one latency and one token or cost excursion signal per job alongside parse rejection and retry or in-doubt observations
      Given an operational telemetry emitter with an injected clock and bounded latency, token, cost, and active-job limits
      When plan execution polls active jobs across threshold breaches and finishes, fails, cancels, or retries jobs
      And plan execution also records provider parse rejections and retry or in-doubt episodes
      Then each operational event appends to the causal signal log as an observed run-plan telemetry signal with format version 1
      And each job emits at most one latency excursion signal and at most one token or cost excursion signal
      And telemetry reports each excursion at the first breach, even when a job hangs
      And ending or retrying a job removes it from bounded active-job tracking after completion without evicting active jobs
      And control characters including Unicode C1 controls in operational diagnostics become spaces
      And non-control non-ASCII characters in operational diagnostics escape before bounding to 512 bytes without splitting an escape sequence
      And operational telemetry keeps every observation on non-ASCII or control diagnostics
      And every observation carries its owning affected crates and requirement tags for selective invalidation

  Rule: Append-only babl JSONL logs enforce explicit format_version 1 compatibility and fail-closed replay

    @BABL-11
    Scenario: Golden V1 babl JSONL fixtures replay cleanly and tampered or future-format lines fail closed
      Given checked-in golden V1 babl JSONL fixtures covering soft-limit and operational telemetry observations plus an unsupported format_version 2 fixture
      When the append-only JSONL decoder replays the golden fixtures and tampered variants
      Then every golden V1 line decodes with FormatVersion V1, preserves causal depth, and round-trips to an identical record
      And unsupported format_version 2 lines, tampered depths, duplicate EventIds, unknown fields, and over-length lines fail closed

  Rule: Raw telemetry observations cannot mutate specifications or advance claims to Accepted automatically

    @BABL-12
    Scenario: Raw telemetry sources stay confined to Observed and fail closed on auto-acceptance attempts
      Given observations emitted under SignalSource SoftLimit and SignalSource RunPlanTelemetry into a causal SignalLog
      When an automated telemetry source attempts to emit ClaimStatus Accepted or a direct Observed to Accepted transition is proposed without HumanRuling
      Then SignalEvent construction rejects automated acceptance with UnauthorizedSourceStatus
      And SignalLog admission refuses direct Observed to Accepted transitions without mutating existing claims or specifications

  Rule: Deterministic clustering routes recurring Observed weaknesses along the PreventionLayer ladder

    @BABL-13
    Scenario: Recurring Observed weaknesses cluster by FailureClass and twin locations and route to stronger PreventionLayers
      Given recurring Observed signals across twin crates and linked requirement tags covering representation, boundary, static policy, and coverage weaknesses
      When weakness clustering and prevention-ladder routing execute over the SignalLog
      Then twin locations sharing a FailureClass merge into one WeaknessCluster preserving all affected crates, linked tags, and causal parent EventIds
      And every cluster routes to a PreventionLayer at least as strong as its current detection layer without regressing

  Rule: Alignment ranking stays separated from the non-suppressed OrthogonalChallenge lane

    @BABL-14
    Scenario: Alignment ranking scores proposals by active preferences while OrthogonalChallenge preserves dissenting evidence
      Given a SignalLog containing recurring Observed weaknesses, a CrossReview foreign pack finding, a Contested PreferenceTension, and a disconfirming DstSeed counterexample alongside active preference rules
      When promotion planning ranks proposals and extracts orthogonal challenges
      Then promotion proposals carry inspectable event-linked alignment scores ordered deterministically by active preference matches, recurrence, layer gain, stratum, and backtest evidence
      And every foreign pack finding, Contested PreferenceTension, and disconfirming counterexample appears in the separate OrthogonalChallenge lane regardless of alignment score

  Rule: Cross-preference alignment emits mutation-gated compaction and retirement proposals

    @BABL-15
    Scenario: Cross-preference alignment detects stronger-layer supersession and gates retirement on verified mutation exit checks
      Given active preference rules covering the same topic at stronger and weaker PreventionLayers alongside duplicate same-layer rules
      When cross-preference alignment checks evaluate the preference union and SignalLog
      Then duplicate same-layer rules and stronger-layer supersessions emit explicit alignment findings
      And every paired compaction and retirement proposal carries a typed RetirementGateStatus failing closed unless replacement is strictly stronger with positive tested mutants and zero surviving mutants
      And mutation exit evidence accumulates monotonically across backtest and surviving mutant events regardless of log order so a clean backtest never hides an earlier surviving mutant

  Rule: Human rulings validate transitions, enforce retirement gates, and update active preference ranking

    @BABL-16
    Scenario: Applying a HumanRuling validates causal parents, ClaimStatus transitions, retirement gates, and preference supersession
      Given a SignalLog with Observed, Proposed, and Contested claims and active preference rules
      When human rulings apply Accepted, Modified, Superseded, Rejected, Contested, and Deferred verdicts with rationale, optional TradeOffCaseStudy, supersession links, and mutation exit checks
      Then missing target events, illegal ClaimStatus transitions, unsatisfied retirement gates, and self-contradictory rulings that supersede or retire their own TradeOffCaseStudy winner (whether active or contested) fail closed without mutating the SignalLog or preference states
      And a TradeOffCaseStudy changes preference states only when the HumanVerdict is Accepted, Modified, or Superseded (ClaimStatus Accepted or Superseded on replay), while Rejected, Deferred, and Contested rulings retain any TradeOffCaseStudy in the SignalLog as a note without changing preference states live or on replay
      And accepted superseding rulings record explicit RuleTransitions separately from rationale text so superseded or retired preferences transition to absorbing terminal PreferenceStatus values across replay even under maximum-length or marker-quoting rationales and no longer boost future alignment scores

  Rule: The babl-f CLI report command summarizes clusters, preference states, and orthogonal challenges

    @BABL-17
    Scenario: Running babl-f report emits clusters, preference alignment, compaction proposals, and orthogonal challenges in versioned JSON
      Given a causal signal log containing recurring Observed weaknesses, a CrossReview finding, and a Contested PreferenceTension alongside a preferences file
      When the operator invokes babl-f report in text and JSON output modes with an explicit log or the repository default log
      Then the report lists WeaknessClusters, active and contested preference counts, alignment findings, compaction proposals, and OrthogonalChallenges
      And JSON output carries format_version 1 matching the checked-in V1 report golden fixture

  Rule: The babl-f CLI propose command ranks proposals and appends proposed events only when recording is enabled

    @BABL-18
    Scenario: Running babl-f propose stays read-only by default and durably records new Proposal signals when record mode is enabled
      Given a causal signal log containing recurring Observed weaknesses and a preferences file
      When the operator invokes babl-f propose first without recording and then with recording enabled
      Then the read-only invocation emits ranked proposals, paired compaction proposals, and OrthogonalChallenges without modifying the signal log file
      And the recording invocation appends explicit format_version 1 Proposed SignalEvents durably and matches the checked-in V1 propose golden fixture

  Rule: The babl-f CLI decide command records validated human rulings and fails closed on invalid transitions or gates

    @BABL-19
    Scenario: Running babl-f decide records validated human rulings with trade-offs and retirement gates while failing closed on invalid inputs
      Given a causal signal log with Observed, Proposed, and Contested signals and a preferences file
      When the operator invokes babl-f decide with valid verdicts, rationale, optional trade-off studies, rule supersession, and satisfied mutation exit checks
      Then each valid ruling appends a format_version 1 HumanRuling SignalEvent durably, transitions superseded preferences, and matches the checked-in V1 decide golden fixture
      And unknown parent EventIds, illegal ClaimStatus transitions, empty rationale, or unsatisfied retirement gates fail closed without mutating the signal log file

  Rule: Historical backtest verdicts, maintenance footprint, and sandboxed burn-down gates fail closed

    @BABL-20
    Scenario: Historical backtest closed sets, MaintenanceFootprint, and burn-down authorization enforce safety bounds
      Given CandidateDetectorKind (clippy_config, ast_grep_rule, xtask_verify_check, generator_improvement), AutofixToolKind (clippy_fix, ast_grep_rewrite), BurndownMode (disabled, queue_plan_task, draft_branch), BacktestVerdict, DraftBranchSafety, BurndownGateStatus, and bounded MaintenanceFootprint metrics
      When backtest verdict classification, draft branch safety checks, SignalEvent construction, and burn-down authorization execute over a SignalLog
      Then BacktestVerdict reports CleanCatch iff pre_fix_caught is true and post_fix_false_positives is zero
      And BurndownMode Disabled never permits mutation, unratified rules fail closed with UnratifiedRule, and DraftBranch targeting main, master, HEAD, or invalid Git refs fails closed with ProtectedBranchForbidden
      And ratified rules in ClaimStatus Accepted permit QueuePlanTask and SafeDraft DraftBranch execution while ToolCandidateBacktested observations emit explicit format_version 1 signals

  Rule: The babl-f CLI backtest command evaluates candidate detectors in isolated detached worktrees

    @BABL-21
    Scenario: Running babl-f backtest pins detached pre-fix and fix worktrees, cleans up, and logs a backtest observation
      Given a local Git repository with a buggy parent commit and a fix commit alongside a causal signal log
      When the operator invokes babl-f backtest for ClippyConfig, AstGrepRule, XtaskVerifyCheck, and GeneratorImprovement candidates
      Then detached scratch worktrees evaluate the pre-fix parent commit and fix commit using isolated target directories without modifying main or the active working tree
      And omitting an explicit rule identifier derives a bounded default rule identifier with a readable prefix and a short cryptographic digest over the detector kind, candidate specification, and on-disk rule file content so distinct candidates never share one rule identifier
      And omitting an explicit scratch directory isolates default backtest scratch directories per repository under the common Git directory digest
      And a relative scratch directory resolves once against the current working directory so Git worktree commands, isolated target directories, detector working directories, and cleanup all target the same absolute directory
      And every scratch worktree is removed deterministically even when detector execution fails
      And an inline ast-grep pattern candidate runs through ast-grep scan as a JSON-encoded error-severity Rust inline rule so pattern metacharacters cannot alter rule structure and findings exit non-zero while clean runs exit zero
      And an ast-grep YAML rule file resolves strictly relative to the target repository without falling back to the current working directory, fails closed before creating any worktree or branch when missing or not a regular file, stages its exact bytes into a run-unique directory under the scratch directory removed deterministically on exit, and reuses that single snapshot across pre-fix evaluation, post-fix evaluation, rule identification, and MaintenanceFootprint measurement
      And a detector run that terminates by signal, fails to compile, fails to read its rule, or executes zero matching tests or checks fails closed without producing a BacktestVerdict or writing to the signal log
      And a format_version 1 ToolCandidateBacktested observation with ReproWitness HistoricalBacktest, candidate digest, and MaintenanceFootprint is appended durably matching the checked-in V1 backtest golden fixture

  Rule: Opt-in sandboxed burn-down requires a ratified rule and never mutates main

    @BABL-22
    Scenario: Running babl-f backtest with sandboxed burn-down fails closed on unratified rules or protected branches and isolates ratified autofixes
      Given a causal signal log with backtest observations, proposed rules, and human-ratified rules alongside a local Git repository
      When the operator runs babl-f backtest, records proposals with babl-f propose, records human rulings with babl-f decide, and invokes babl-f backtest with burn-down targeting an unratified rule, a legacy unhashed rule identifier, a candidate mismatched with a ratified rule, a protected base branch, an existing draft branch, tracked plan queueing, and a safe draft branch with failing, no-change, and file-changing autofix runs
      Then babl-f propose emits one promotion proposal for each distinct backtested rule identifier whose latest non-terminal backtest verdict is CleanCatch, carrying its detector kind and candidate digest beside cluster proposals so distinct candidates sharing a failure class or tag receive separate proposals and accepting one does not authorize burning down another
      And babl-f propose emits no backtest rule proposal when a candidate's latest non-terminal backtest verdict is MissedPreFix or PostFixFalsePositive or when an active proposal or already-decided proposal for that latest backtest already exists in the signal log
      And accepting a recorded backtest proposal with babl-f decide authorizes subsequent QueuePlanTask or DraftBranch burn-down for that exact derived rule identifier without manual log edits, while subsequent babl-f propose runs preserve the accepted status
      And unratified burn-down refusals name the exact proposal and rule identifier to accept with babl-f decide when a non-terminal proposal exists, or instruct the operator to run babl-f propose with recording first when no proposal is recorded yet or after a terminal rejection or supersession
      And unratified rules, legacy unhashed rule identifiers requiring a new human decision, candidate mismatches, and protected base branches fail closed without modifying the repository, plan file, or signal log
      And ratified QueuePlanTask resolves an omitted plan file relative to the target repository while honoring an explicit plan file path as supplied
      And ratified QueuePlanTask invokes the plan tracker with the canonical file, add, title, description, and collision-resistant digest-suffixed task identifier arguments and reuses an existing task idempotently only when its stored rule and candidate match while failing closed on conflicts
      And ratified DraftBranch enforces closed compatibility between CandidateDetectorKind and AutofixToolKind (ClippyConfig with ClippyFix and AstGrepRule with AstGrepRewrite only), refusing GeneratorImprovement, XtaskVerifyCheck, mismatched AutofixToolKind overrides, inline ast-grep patterns, and ast-grep rule files without a fix rewrite before creating any worktree or branch
      And ratified DraftBranch runs ClippyFix with other warnings suppressed and only the target lint enabled, and runs AstGrepRewrite through ast-grep scan with update-all on the run-staged YAML rule file copy, in a detached scratch worktree without mutating main
      And DraftBranch fails closed before running autofix when the target draft branch already exists and never deletes or moves any pre-existing branch
      And draft-branch burn-down inspects changed files with NUL-delimited Git status and all untracked files listed individually
      And draft-branch burn-down preserves leading spaces, quotes, and UTF-8 paths verbatim
      And draft-branch burn-down reports only destination paths for renamed or copied files
      And malformed Git status output fails closed without staging, committing, or creating a draft branch
      And DraftBranch creates the draft branch only after commit succeeds, leaves no branch behind when autofix, status, staging, commit, or branch creation fails, and leaves no branch behind while reporting no draft branch when autofix changes zero files
      And every detached draft worktree is removed deterministically on both success and failure
      And failed burn-down execution fails closed without appending a duplicate observation to the signal log
      And versioned JSON output carries format_version 1 and candidate verification status matching the checked-in V1 burn-down golden fixture

  Rule: SignalLogStore recovers cleanly from uncommitted torn trailing writes on reopen

    @BABL-23 @DST
    Scenario: SignalLogStore ignores and truncates uncommitted torn trailing writes without losing committed signals
      Given a causal signal log containing committed Observed SignalEvents followed by an incomplete trailing line without a newline
      When read-only replay inspects the log and a single-writer SignalLogStore reopens and appends a subsequent SignalEvent
      Then read-only inspection ignores the incomplete tail and reports torn tail recovery while preserving every committed SignalEvent
      And reopening truncates the incomplete tail durably so subsequent appends continue sequence numbers and causal depth cleanly

  Rule: SignalLogStore refuses failed writes without mutating committed state and poisons on rollback failure

    @BABL-24 @DST
    Scenario: SignalLogStore preserves committed causal state on transient write failure and fails closed if rollback fails
      Given a single-writer SignalLogStore with committed Observed SignalEvents under seeded write and rollback fault injection
      When an append fails transiently with clean rollback and later another append fails with a failed rollback
      Then transient write failure returns an error without mutating the committed causal log or advancing sequence numbers so retry succeeds
      And rollback failure poisons the store so every subsequent append fails closed while preserving all previously committed signals

  Rule: SignalLogStore enforces exclusive single-writer access against concurrent writers

    @BABL-25 @DST
    Scenario: Concurrent SignalLogStore writer attempts fail closed while an active writer holds the exclusive lock
      Given an active single-writer SignalLogStore holding exclusive write access over a causal signal log
      When a second concurrent writer attempts to open or append to the same signal log before the active writer releases the lock
      Then the concurrent writer fails closed with lock contention without mutating committed signals or corrupting causal sequence heads
      And once the active writer releases the exclusive lock a subsequent writer opens and appends monotonically

  Rule: Watch and runner signal log commands recover cleanly from uncommitted torn trailing lines

    @BABL-26
    Scenario: Watch startup and runner appends truncate uncommitted torn trailing lines under the writer lock while refusing damaged complete lines
      Given an append-only causal signal log containing committed signals followed by an uncommitted trailing line without a newline, whether truncated mid-line or syntactically complete
      When watch startup loads the signal log, read-only babl-f inspection reads it, or watch, babl-f, and cross-review commands append new signals
      Then watch startup and runner appends acquire the exclusive writer lock, truncate and sync the signal log after its last newline, and write subsequent signals cleanly on new lines without clobbering concurrent writers
      And read-only inspection ignores the uncommitted trailing line without modifying the log while preserving every committed signal
      And any damaged line that ends with a newline still fails closed and refuses the signal log

  Rule: Shared causal signal logs replay watch records, babl-f records, and bare review signals through one fail-closed decoder

    @BABL-27
    Scenario: Watch and babl-f replay shared signal logs containing watch records, human rulings, proposals, backtests, and bare review events
      Given a shared append-only signal log containing FormatVersion 2 and legacy FormatVersion 1 watch records, FormatVersion 1 causal babl-f ruling, proposal, and backtest records with recorded depths, and bare review SignalEvent lines
      When both sym watch and sym babl-f replay the shared signal log and sym watch resumes evaluation
      Then both commands admit every valid SignalEvent into the causal SignalLog with full event capacity and matching causal depths while rejecting lines with mismatched depth, unsupported format versions, over-length payloads, unknown fields, or causal violations
      And sym watch restores per-commit verification and seed-window state only from watch records while keeping its next watch EventId sequence monotonic across all admitted watch producer events

  Rule: Concurrent runner commands serialize signal log reads, numbering, and appends under one writer lock

    @BABL-28
    Scenario: Concurrent writers acquire the exclusive writer lock before reading and numbering while read-only commands stay non-blocking
      Given an append-only causal signal log shared by concurrent babl-f decide, babl-f propose, babl-f backtest, watch, and cross-review commands
      When a writing command opens the signal log to append while another active writer already holds the exclusive writer lock
      Then the active writer reads the log, validates its transition, allocates the next monotonic producer sequence number, repairs any uncommitted torn trailing line, and appends and syncs under that single held exclusive lock
      And the contending writer fails closed with a signal-log lock error without writing bytes or duplicating any producer event identifier
      And a refused or no-op writing command drops the exclusive lock without mutating the signal log file
      And read-only report and dry-run propose commands still read the committed signal log without acquiring a write lock or modifying the file

  Rule: Operational run-plan telemetry retries transient signal log locks, flushes deferred signals in order, and warns once on unsaved signals

    @BABL-29
    Scenario: Operational telemetry keeps deferred signals across transient signal log locks and warns once when signals cannot be saved
      Given a run-plan Session emitting operational and soft-limit SignalEvents to a local causal signal log
      When the signal log is temporarily held by another writer during earlier observations and becomes free before the run finishes
      Then subsequent observations or end-of-run finalization reopen the signal log, flush bounded deferred observations in their original order before appending later observations, and emit no unsaved-signal warning
      When the signal log remains held by another writer until the end of the run
      Then the Session emits one warning naming the lock reason and the exact count of unsaved signals before releasing the signal log writer
      When the signal log is damaged or otherwise permanently unopenable
      Then the Session stops reopening after the first permanent failure and emits one warning naming the failure reason and the exact count of unsaved signals
      And soft-limit signal persistence failures emit a warning naming the failure reason and the count of unsaved soft-limit signals
