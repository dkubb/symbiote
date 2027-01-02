# Symbiote Architecture

Symbiote is a Rust-based agentic harness assembled as a framework of deep,
decoupled libraries. Models and humans build, compose, and splice externalized
workflow nets on demand to accomplish a goal.

## 1. Design Principles

- **Framework of deep libraries:** Every subsystem is an independent crate with
    a narrow, hard-to-misuse interface hiding invariant checks and proofs.
- **Constrained Colored Petri Net:** Tokens carry immutable reference color
    `(EventId, ContextId, OutcomeTag)`, never raw payload bytes. Input-arc
    guards are finite, decidable `OutcomeTag` predicates so scheduling never
    decides a branch (`ConflictsResolved`).
- **Scoped Hierarchical Workflow Nets:** A `WorkflowNet` has one unwritten
    `entry` place, one unread `exit` place, and optional non-returning
    `Terminal` side-branches. Composite transitions invoke nested
    `WorkflowNet`s inside isolated per-invocation `ScopeInstance`s, enabling
    recursive pattern reuse, clean decomposition, and rollup observability.
- **GADT-style witnessed state transitions:** Untrusted `Command` proposals
    cross the external boundary. The kernel parses `(ExecutionState, Command)`
    into either a `Refusal` (permanently consuming a fresh `EventId` up to
    `max_rejected`; once rejected capacity is exhausted, additional refusals
    return `Refusal::CapacityExceeded` without recording or persisting the
    `EventId`) or a sealed `WitnessedTransition` that fires the lowered Petri
    net and appends one minimal `Fact` to the `EventLog`.
- **Verin and Verus across the board:** Bounded domain types, closed sets, and
    cross-field models use `verin` (`#[verin::domain]`, `#[verin::closed_set]`,
    `#[verin::model]`, `verin::verus!`) so runtime validation and Z3-verified
    Verus type invariants share one definition.
- **Sans-I/O core and DST seams:** Tiers 0, 1, and 2 (`symbiote-plan` and
    the core `Coordinator` in `symbiote-runtime`) keep state transitions pure
    and clock-free. All external effects enter through injectable `Port` traits
    tracked in `PUBLIC_TRAIT_MANIFEST` (20 `Port` traits across `scheduler`,
    `runtime`, `adapter-cli`, and `adapter-llm`, plus 9 `DomainTrait`
    abstractions across `petri`, `event-log`, `context`, `atlas`, and
    `adapter-cli`), making single-threaded Deterministic Simulation Testing
    (DST) first-class.
- **Three independent graphs aligned at join points:** Symbiote keeps its
    planning DAG (`plan.yaml`), its execution graph (`WorkflowNet` and
    `EventLog`, including `GateLoop` cycles, retries, cancellation, and
    dynamic `Splice`), and its Git artifact DAG (1:1 task branches,
    fine-grained atomic commits, multi-prerequisite joins, and single-`HEAD`
    speculative merge-queue integration) intentionally separate so forcing
    them to overlap does not weaken any of the three. They run as parallel
    streams and align at explicit lifecycle join points: `plan.yaml`
    compilation into `WorkflowNet` (`CompiledPlan` and `TaskBinding`), task
    start (resolving prerequisite Git revisions into a task branch and
    worktree), and task completion and landing (passing verified atomic tips
    through local Stage 4 gates and reconciling `git_head_revision` and
    `evidence` in `plan.yaml` before CI and `cargo xtask pr merge`).

## 2. Crate Dependency DAG

```mermaid
flowchart TB
  subgraph T0["Tier 0: Independent Pure Foundations"]
    petri["symbiote-petri"]
    elog["symbiote-event-log"]
    ctx["symbiote-context"]
  end

  subgraph T1["Tier 1: Pure Sans-I/O Domain Core"]
    atlas["symbiote-atlas"]
    kernel["symbiote-kernel"]
    sched["symbiote-scheduler"]
  end

  subgraph T2["Tier 2: Plan Compiler, Runtime, Signal Schema, and Shared Provider Contract"]
    babl["symbiote-babl"]
    plan["symbiote-plan"]
    runtime["symbiote-runtime"]
    pcontract["symbiote-provider-contract"]
  end

  subgraph T3["Tier 3: Provider Adapters and Wave B/C Orchestration"]
    acli["symbiote-adapter-cli"]
    allm["symbiote-adapter-llm"]
    babl_runner["symbiote-babl-runner"]
  end

  subgraph T4["Tier 4: Deterministic Simulation Harness"]
    sim["symbiote-sim"]
  end

  subgraph T5["Tier 5: Application Composition Root and CLI"]
    app["apps/symbiote (symbiote)"]
  end

  atlas --> petri
  babl --> elog
  babl --> kernel
  kernel --> petri
  kernel --> elog
  kernel --> ctx
  sched --> kernel
  plan --> petri
  plan --> kernel
  runtime --> petri
  runtime --> elog
  runtime --> ctx
  runtime --> atlas
  runtime --> babl
  runtime --> kernel
  runtime --> sched
  pcontract --> petri
  pcontract --> ctx
  pcontract --> atlas
  pcontract --> kernel
  pcontract --> runtime
  acli --> petri
  acli --> ctx
  acli --> atlas
  acli --> kernel
  acli --> runtime
  acli --> pcontract
  allm --> atlas
  allm --> kernel
  allm --> runtime
  allm --> pcontract
  allm -. "narrow curl ProcessRunner debt" .-> acli
  babl_runner --> elog
  babl_runner --> ctx
  babl_runner --> babl
  babl_runner --> kernel
  babl_runner --> runtime
  babl_runner --> acli
  sim --> petri
  sim --> elog
  sim --> ctx
  sim --> atlas
  sim --> babl
  sim --> kernel
  sim --> sched
  sim --> plan
  sim --> runtime
  sim --> acli
  sim --> allm
  sim --> babl_runner
  app --> petri
  app --> elog
  app --> ctx
  app --> atlas
  app --> babl
  app --> kernel
  app --> sched
  app --> plan
  app --> runtime
  app --> acli
  app --> allm
  app --> babl_runner
  app --> sim
```

Tier 0 crates have zero dependencies on one another and zero harness
vocabulary, enforced mechanically by `cargo xtask verify`. Across all tiers,
each workspace package declares `[package.metadata.symbiote] tier = <0..5>` so
`cargo xtask verify` (`check_crate_tier_dependencies`) enforces strictly
downward dependency direction (`dep.tier < pkg.tier`), with two explicit
exceptions:

- **Intentional intra-tier design edges:** `symbiote-scheduler` ->
    `symbiote-kernel` (Tier 1c read-only capacity policy over Tier 1b
    `ExecutionView`), `symbiote-runtime` -> `symbiote-babl` (Tier 2a runtime
    `EventLogSoftLimitObserver` and durable `babl-f` JSONL signal log over Tier
    2 pure causal signal schema), `symbiote-provider-contract` ->
    `symbiote-runtime` (Tier 2b shared provider wire DTOs and prompt rendering
    over Tier 2a `DispatchedJob` and `ExpansionProposal`), and
    `symbiote-babl-runner` -> `symbiote-adapter-cli` (Tier 3 Wave B/C
    orchestration workflows parameterized over Tier 3 `ProcessRunner` and
    `ChildEnvPolicy`).
- **Tracked lateral debt allowlist:** `symbiote-adapter-llm` ->
    `symbiote-adapter-cli` (scoped solely to `CurlHttpTransport`'s
    `ProcessRunner`/`ChildEnvPolicy` seam while shared provider DTOs, strict
    schemas, and ACL helpers live in `symbiote-provider-contract`; decision
    tracked in `T-Q-UNWIRED-ROUTING-AND-GEMINI`, and the dependency persists
    until a follow-up implementation replaces `curl` with native HTTP or
    prunes `CurlHttpTransport`).

## 3. Crate Responsibilities

### Tier 0 — Pure Foundations

- **`symbiote-petri`:** Generic constrained Colored Petri Net (`PlaceId`,
    `TransitionId`, `PortKind::Dependency | Control`, `InputPort`, bounded
    `TransitionOutputs` enforcing `<= 64` output places (`2x` expected worst
    case `32`), `Transition`, `PetriNet` with `ConflictsResolved`, non-FIFO
    receipt `Marking`, `fire`) and Hierarchical `WorkflowNet` (`entry`, `exit`,
    `Terminal`, `Atomic` vs. `Composite` transition bodies, and safe `splice`).
- **`symbiote-event-log`:** Timestamp-free causal `EventLog` (`ProducerId`,
    `LocalSeq`, `EventId`, `EventCapacity` `1..=65_536` (`2x` expected worst
    case `32_768`), bounded `RejectedIdSet` returning typed `RejectedIdSetFull`,
    `CausalRecord`, `Proposal`, sealed `Accepted<E>`, permanent rejected-ID
    consumption up to `EventCapacity` with non-persisted
    `Refusal::CapacityExceeded` once rejected capacity is exhausted, causal
    closure, same-producer causal monotonicity, and view-independent
    `causal_depth`).
- **`symbiote-context`:** Bounded immutable `Context<Item>` (enforcing both
    `<= 256` items (`2x` expected worst case `128`) and `<= 2 MiB` total raw
    payload bytes (`2x` expected worst case `1 MiB`) by construction via
    `ContextItemBytes`), `BoundedStaticStr`, `ContextId`, longest-common-prefix
    `join` in declared input-port order, and content-addressed `EffectiveInput`
    keys excluding runtime `JobId` or timing.

### Tier 1 — Pure Execution and Pattern Core

- **`symbiote-atlas`:** Externalized `WorkflowNet` pattern catalog
    (`PatternId`, `PatternVersion`, canonical `ModelName`, `Pattern`,
    `PatternCatalog` trait, combinators `sequence`, `fan_out_join`,
    `guarded_branch`, `composite_step`, and `schemars` JSON Schema export for
    LLM structured output), plus deterministic model routing, action, and SDLC
    pattern modules gated behind the non-default `routing` Cargo feature.
    Depends only on `symbiote-petri`.
- **`symbiote-kernel`:** Lowered Petri execution authority (`SessionId`,
    `SessionStatus`, `SessionRecord`, `RevisionId`, `JobId`, `CapabilityId`,
    `OutcomeTag`, `JobPhase`, `ScopeInstanceId`). Threads multiple concurrent
    `Session`s through one shared `WorkflowNet` with mutable per-`Session`
    `head: ContextId` (updated via a confluent causal-depth join-semilattice)
    and a total reverse `ContextId -> SessionId` ownership map preventing
    cross-`Session` token mixing. Parses `Command` into sealed
    `WitnessedTransition`, emits minimal `Fact`s into `EventLog`, derives
    `ExecutionState` solely via `replay`, computes job `EffectiveInput` from
    `Dependency` ports only, supports scoped sub-net entry/exit, per-`Session`
    pause/guidance/cancellation isolation, and dynamic `splice` with open-job
    transport, enforces `ObservedNoSuccess` on cancellation races, and gates
    retries behind `RetrySafetyEvidence`. Also holds the shared proven rule for
    safe single-line Unicode text (`is_safe_unicode_line`).
- **`symbiote-scheduler`:** Pure read-only capacity planner over
    `ExecutionView`. Computes replay-independent `admission_count`, filters
    paused or inactive `Session`s via `submittable_created_jobs`, ranks
    eligible `Created` jobs through the injectable `Ranker` port (including
    `CausalFifoRanker`, `CapabilityPriorityRanker`, and
    `SessionPriorityRanker`) with deterministic `(rank, causal_depth, job_id)`
    tie-breaking, exposes per-`Session` `plan_session_submissions`, and returns
    four-state `SessionDisposition` (`Selected`, `Blocked`,
    `Stuck(UnmatchedToken)`, `Waiting`).

### Tier 2 — Plan Compiler, Runtime, Signal Schema, and Shared Provider Contract

- **`symbiote-babl`:** Pure `#![no_std]` Sans-I/O causal signal, claim-lifecycle,
    and trade-off domain schema (`FormatVersion`, `WorkStratum`, `ClaimStatus`,
    `PreventionLayer`, `SignalSource`, `HumanVerdict`, `GitOid`,
    `RequirementTag`, `CrateName`, `RuleId`, `SignalSummary`, `RationaleText`,
    `MutantSpec`, `BoundedUniqueList`, `ReproWitness`, `PreferenceTension`,
    `TradeOffCaseStudy`, `SignalBody`, `SignalEvent`, `SignalLog`, and
    Verus-verified lifecycle, ladder-ordering, compatibility, and
    producer-authorization laws). Depends only on `symbiote-event-log` and
    `symbiote-kernel`.
- **`symbiote-plan`:** Pure `#![no_std]` `dag-chart` `plan.yaml` parser,
    acyclic `TaskGraph` validator, `PlanFilter` selector, and `WorkflowNet`
    compiler emitting a `CompiledPlan` with deterministic `CapabilityId`-to-
    `TaskBinding` metadata. Depends only on `symbiote-petri` and
    `symbiote-kernel`.
- **`symbiote-runtime`:** Steppable `Coordinator` (`recover` via replay,
    `tick`), bounded `ProducerDescriptor` provenance records (`ProviderName`,
    canonical `ModelName`, `instruction_digest`, optional `ProducerPatternRef`),
    optional `serde`-gated durable on-disk stores (`FileEventLogStore`,
    `FileContextLog`, `FileArtifactStore`, `FileSignalLogStore`,
    `SessionPersistence`), and ten injectable effect ports (`EventLogStore`,
    `ContextStoreSink`, `WorkerPort`, `RuntimeEnv`, `ClockPort`,
    `DrainWaitPort`, `TempIdPort`, `ArtifactStore`, `SoftLimitObserver`, and
    `SignalLogStore`, plus re-exported `PatternCatalog` from
    `symbiote-atlas`). `Coordinator` persists canonical
    `ProducerDescriptor` payloads through `ArtifactStore` before admitting
    `Fact::JobSubmitted` with `producer_descriptor_id`, and `apps/symbiote`
    persists and audits them via `SessionPersistence`.
- **`symbiote-provider-contract`:** Shared provider wire DTOs
    (`ProviderResponseDto`, `ExpansionDto`), closed `ResponseSchemaProfile`
    strict JSON Schema rendering (`provider_response_json_schema`,
    `provider_response_openai_strict_schema`), fail-closed Anti-Corruption Layer
    response validation (`parse_provider_response`, `ParsedProviderOutput`,
    `ParseError`, `parse_strict_json_value`, `serde_json_error_summary`),
    bounded `PromptText` (`MAX_PROMPT_BYTES`), and re-exported canonical
    `ModelName` from `symbiote-atlas`.

### Tier 3 — Provider Adapters and Wave B/C Orchestration

- **`symbiote-adapter-cli`:** Local CLI provider adapter driving `agy` and
    `codex` subprocesses as `WorkerPort` implementations (`CliWorkerPort`,
    `ConcurrentCliWorkerPort`) behind injectable OS/process and cgroup v2 seams
    (`ProcessRunner`, `ProcessSpawner`, `SpawnedProcess`, `ProcessControlPort`,
    `ManagedChildPort`, `CgroupV2Fs`), bounded `ChildEnvPolicy` filtering,
    capability task routing, and fail-closed `ProviderResponseDto` ACL parsing.
- **`symbiote-adapter-llm`:** `OpenResponses` `/responses` HTTP provider
    adapter implementing `WorkerPort` (`OpenResponsesWorkerPort`,
    `ConcurrentOpenResponsesWorkerPort`) behind injectable HTTP seams
    (`HttpTransport`, `HttpTransportSpawner`, `SpawnedHttpRequest`) with
    validated `verin` configuration, 1:1 Gateway DTOs, and fail-closed ACL
    decoding via `symbiote-provider-contract`. Retains a narrow lateral
    dependency on `symbiote-adapter-cli` for `CurlHttpTransport`'s
    `ProcessRunner`/`ChildEnvPolicy` seam (decision tracked in
    `T-Q-UNWIRED-ROUTING-AND-GEMINI`; persists until a follow-up
    implementation replaces `curl` with native HTTP or prunes it).
- **`symbiote-babl-runner`:** Wave B/C orchestration workflows extracted out of
    Tier 5 `apps/symbiote` behind injectable ports (`SignalLogStore`,
    `ClockPort`, `ProcessRunner`, `TempIdPort`, `DrainWaitPort`): detached-
    worktree `watch` verification, pluggable cross-review pack loading and
    signal recording (`review`), `babl-f` report/propose/decide workflows
    (`babl_f`), historical detector backtesting (`backtest`), and operational
    telemetry recording (`telemetry`). Extracted to Tier 3 so Tier 4
    `symbiote-sim` can directly simulate these workflows in-memory against
    `SimSignalLogStore` while Tier 5 `apps/symbiote` remains a thin composition
    root.

### Tier 4 — Deterministic Simulation Harness

- **`symbiote-sim`:** Seeded Deterministic Simulation Testing world implementing
    every `Port` in `PUBLIC_TRAIT_MANIFEST`, with fault injection (completion
    reordering, dropped `Running` acknowledgments, resurfaced superseded
    predecessors, cancellation races, malformed LLM splices, hostile YAML/plan
    inputs, process-containment edge cases, mid-flight crashes with replay
    recovery) and a replay-confluence oracle.

### Tier 5 — Application Composition Root and CLI Policy

- **`apps/symbiote` (package `symbiote`, binaries `sym` and `symbiote`):**
    Composition root and CLI/session policy layer wiring concrete adapters,
    durable persistence (`FileSignalLogStore`, `SessionPersistence`),
    `symbiote-babl-runner` workflows, and simulation commands into
    `Coordinator`. Hosts fail-closed `verin`-validated CLI argument parsing
    (`cli`), output formatting (`format.rs`), durable plan compilation and
    resumable concurrent execution (`plan_runner.rs`), lock-free read-only
    `Session` disposition inspection (`status.rs`), offline operator-attested
    `InDoubt` reconciliation (`reconcile.rs`), and starter catalog/session
    orchestration (`session.rs`).

## 4. Injectable Port and Domain Trait Inventory

Every `pub trait` declared under `crates/` is classified in
`PUBLIC_TRAIT_MANIFEST` (`xtask/src/verify_checks/`) and verified mechanically
against both `crates/symbiote-sim/src/` (`check_port_parity`) and this table
(`check_architecture_doc_parity`):

| Crate | Trait | Kind | Role |
| --- | --- | --- | --- |
| `symbiote-adapter-cli` | `CgroupV2Fs` | `Port` | Injectable cgroup v2 filesystem operations for delegated leaf containment. |
| `symbiote-adapter-cli` | `CommandArgBoundedStrPredicate` | `DomainTrait` | Sealed compile-time marker proving a `verin` string predicate bounds UTF-8 bytes for `CommandArg::from_domain` and `ShortCommandArg::from_domain`. |
| `symbiote-adapter-cli` | `ManagedChildPort` | `Port` | Injectable per-child handle for leader polling, reaping, and process-group probes. |
| `symbiote-adapter-cli` | `NulFreeChar` | `DomainTrait` | Sealed compile-time marker proving a `verin` character predicate excludes embedded NUL bytes. |
| `symbiote-adapter-cli` | `NulFreeSealed` | `DomainTrait` | Private sealing supertrait preventing external crates from forging NUL-free predicate proofs. |
| `symbiote-adapter-cli` | `NulFreeStrPredicate` | `DomainTrait` | Sealed compile-time marker proving a `verin` string predicate excludes embedded NUL bytes for `CommandArg::from_domain`. |
| `symbiote-adapter-cli` | `Orphan` | `DomainTrait` | How to end a run that nobody holds any more and whose stop is not confirmed. |
| `symbiote-adapter-cli` | `ProcessControlPort` | `Port` | Injectable OS process spawning, stream setup, signaling, and group inspection seam. |
| `symbiote-adapter-cli` | `ProcessRunner` | `Port` | Synchronous bounded subprocess execution seam for CLI provider commands. |
| `symbiote-adapter-cli` | `ProcessSpawner` | `Port` | Non-blocking subprocess spawner seam for concurrent CLI worker execution. |
| `symbiote-adapter-cli` | `SpawnedProcess` | `Port` | Handle to one spawned non-blocking subprocess supporting polling and cancellation. |
| `symbiote-adapter-cli` | `StaticCommandArg` | `DomainTrait` | Compile-time `&'static str` witness verified free of embedded NUL bytes for `CommandArg::from_static`. |
| `symbiote-adapter-llm` | `HttpTransport` | `Port` | Synchronous bounded HTTP POST JSON transport seam for `OpenResponses` requests. |
| `symbiote-adapter-llm` | `HttpTransportSpawner` | `Port` | Non-blocking HTTP request spawner seam for concurrent `OpenResponses` execution. |
| `symbiote-adapter-llm` | `SpawnedHttpRequest` | `Port` | Handle to one in-flight HTTP request supporting polling and cancellation. |
| `symbiote-atlas` | `PatternCatalog` | `DomainTrait` | Read-only catalog abstraction resolving versioned `Pattern` definitions for `Splice`. |
| `symbiote-context` | `ContextItemBytes` | `DomainTrait` | Pure byte-length measurement contract for bounded `Context` item accounting. |
| `symbiote-event-log` | `CausalRecord` | `DomainTrait` | Pure causal ancestor accessor contract for `EventLog` payloads. |
| `symbiote-petri` | `GuardedToken` | `DomainTrait` | Pure guard-tag accessor contract for colored `Token` matching in `PetriNet`. |
| `symbiote-runtime` | `ArtifactStore` | `Port` | Content-addressed artifact storage port wired into `Coordinator`, `apps/symbiote`, and `symbiote-sim` for `ProducerDescriptor` provenance persistence and read-only audit resolution. |
| `symbiote-runtime` | `ClockPort` | `Port` | Monotonic clock seam for bounded retry/deadline timing without wall-clock coupling. |
| `symbiote-runtime` | `ContextStoreSink` | `Port` | Append-only durable sink persisting newly derived `Context` values. |
| `symbiote-runtime` | `DrainWaitPort` | `Port` | Injectable deterministic wait seam for blocked-poll, worker-draining, and orphan-cleanup loops. |
| `symbiote-runtime` | `EventLogStore` | `Port` | Durable persistence boundary for `Accepted` facts, rejected `EventId`s, and snapshots. |
| `symbiote-runtime` | `RuntimeEnv` | `Port` | Injectable ID/salt allocator and diagnostic environment boundary for `Coordinator`. |
| `symbiote-runtime` | `SignalLogStore` | `Port` | Single-writer append-only causal `SignalEvent` persistence boundary with exclusive locking, atomic rollback, and torn-tail recovery. |
| `symbiote-runtime` | `SoftLimitObserver` | `Port` | Injectable telemetry observer recording `1x` expected worst-case crossings ahead of `2x` bounded Tier 0 ceilings. |
| `symbiote-runtime` | `TempIdPort` | `Port` | Injectable temporary directory, owner ID, sequence, and nonce allocator for deterministic temp naming. |
| `symbiote-runtime` | `WorkerPort` | `Port` | Provider dispatch, cancellation, ownership-query, and report-polling boundary. |
| `symbiote-scheduler` | `Ranker` | `Port` | Injectable read-only priority ranker over `Created` `Job` candidates. |

## 5. Provisional Decisions Recorded for Review

- **Scoped `WorkflowNet` `Terminal` branches and output return:** Allowed at any
    nesting depth; a `Terminal` has exactly one direct predecessor, cannot be a
    prerequisite or `exit` contributor, and does not gate `exit`. Failure or
    cancellation on a `Terminal` side-branch is isolated to that branch.
    Returning a child `ScopeInstance`'s `exit` output (`ExitComposite` /
    `ScopeOutputState::Returned`) is monotone (`Pending -> Returned -> Returned`)
    so multi-token child `exit` places forward every `Token` to the parent scope
    isomorphically to root and `Splice`, and is strictly separate from work
    draining (`ScopeDrainState::Drained`). A `ScopeInstance` remains
    `ScopeDrainState::Active` while any `exit` `Token`, enabled `Transition`,
    open `Job`, nested composite, pending `Splice`, or `Terminal` side-branch
    remains, so nested `WorkflowNet`s behave isomorphically to the root
    `WorkflowNet` and concurrent `CompositeExited` events replay confluently.
    `Coordinator::tick` reports `TickOutcome::Completed` only after the root
    `WorkflowNet` reaches `exit` and every `ScopeInstance` has drained.
- **Admitted `Job` phases and `InDoubt` reconciliation:** `ExecutionView::admission_count`
    counts `{Submitted, Running, InDoubt, CancelObserved}` (every post-`SubmitJob`,
    pre-terminal phase holds one admission unit so `RetryJob` genuinely frees a
    capacity unit). `ReportSuccess` requires `JobPhase::Running`; an `InDoubt`
    `Job` must pass through `ReconcileRunning` first.
    SIGINT and SIGTERM stop `run-plan` without requesting cancellation.
    The drain allows 16 waits for stop retries and 15 for late output.
    Each wait is 50 ms, independent of `--poll-ms`. Only a blocked poll with
    a signalled program still outstanding spends a wait. Stop attempts can
    take additional time. The drain reads reports even after the last wait.
    A separate limit of 10,000 advancing ticks bounds continuous progress.
    A confirmed interruption closes the worktree commit span. The span of a
    `Job` in doubt from an earlier run stays open, since its program may still
    commit. A worker
    failure that `sym` observed before the signal stands. A reached deadline
    takes precedence over a complete answer. Otherwise, a worker failure
    discovered only during the stop leaves the `Job` in doubt. A complete HTTP
    response counts, also one that reports an error.
    A valid answer includes a final CLI response of `not done`.
    On resume, a synthetic `Job` can supply its own retry evidence. A read-only
    CLI worker supplies `TypedSemantics` evidence after a confirmed stop without
    a valid result. Only current evidence of that kind permits automatic retry.
    Finish an incomplete `ExplicitPolicy` decision with `sym reconcile`.
    A cancellation request always forbids a retry. For unresolved work the
    `interrupted` NDJSON line reports `reconcile_required` in a durable run.
    Without a state directory it always reports `transient`. In either case,
    check that each program named in a stop warning has stopped.
- **Verus primary, Lean sparing:** Core domain types, bounds, and state-machine
    laws are proved directly in Rust via `verin` and Verus; sparing Lean models
    are reserved for cross-cutting edge laws where needed.
- **At-most-once pending `Splice` resolution:** Every proposed dynamic
    expansion enters `ExpansionState::Pending` and resolves at most once into
    either `ExpansionState::Admitted` (`Command::AdmitSplice` ->
    `Fact::SpliceAdmitted`) or `ExpansionState::Rejected`
    (`Command::RejectSplice` -> `Fact::SpliceRejected` carrying a closed
    `SpliceRejectionReason`). Kernel validation verifies structural
    `SpliceAdmissibility` directly against the scope's active `WorkflowNet`
    before admitting either outcome: admissible proposals reject
    `RejectSplice` fail-closed (`KernelError::SpliceStillAdmissible`), while
    inadmissible proposals clear from `pending_expansions` with zero data
    tokens emitted and no revision mutation. Same-scope `SpliceAdmitted` cites
    all prior structural readers at the superseded revision (`JobCreated`,
    `CompositeEntered`, `CompositeEntryRejected`, and `SpliceRejected`) in
    canonical `EventId` order so
    every valid causal linearization under pure `Fact::causes()` replays
    confluently. `Coordinator::tick` inspects
    `ExecutionView::pending_splice_admissibility` before allocating a
    `RevisionId` and emits `Command::RejectSplice` for inadmissible pending
    expansions so runtime ticks resolve every proposal once without looping.
- **Composite entry rejection on context join overflow:** When entering a
    multi-input composite `Transition` cannot form a valid child entry
    `Context` (joining `Dependency` input `Context`s exceeds
    `MAX_CONTEXT_ITEMS`), `Command::RejectCompositeEntry` emits
    `Fact::CompositeEntryRejected` carrying a closed
    `CompositeEntryRejectionReason`. Kernel validation verifies the target
    `Transition` is composite and consumes the matched input `Token`s without
    creating a child `ScopeInstance`, mutating `RevisionId`, or emitting output
    `Token`s, while recording the event as a structural reader at the active
    revision for pure `Fact::causes()` replay confluence.
    `ScopeAction::RejectCompositeEntry` remains valid in both `Pending` and
    `Returned` scopes so nested `Terminal` side-branches drain cleanly after
    `ExitComposite`. `Coordinator::tick` catches deterministic
    `ContextError::LimitExceeded` during composite entry input derivation and
    emits `Command::RejectCompositeEntry` once (preserving `MissingContext`
    storage errors without consuming tokens), isolating overflowing `Terminal`
    composite joins so healthy main workflow paths still complete.
