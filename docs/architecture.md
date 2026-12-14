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
- **Sans-I/O core and DST seams:** Tiers 0 and 1 are pure, deterministic, and
    clock-free. All I/O enters through five injectable traits in `runtime`,
    making single-threaded Deterministic Simulation Testing (DST) first-class.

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

  subgraph T2["Tier 2: Injectable Effect Boundary"]
    runtime["symbiote-runtime"]
  end

  subgraph T3["Tier 3: DST and Thin Application"]
    sim["symbiote-sim"]
    app["apps/symbiote"]
  end

  atlas --> petri
  kernel --> petri
  kernel --> elog
  kernel --> ctx
  sched --> kernel
  runtime --> kernel
  runtime --> sched
  runtime --> atlas
  sim --> runtime
  app --> runtime
  app --> sim
```

Tier 0 crates have zero dependencies on one another and zero harness
vocabulary, enforced mechanically by `cargo xtask verify`.

## 3. Crate Responsibilities

### Tier 0 — Pure Foundations

- **`symbiote-petri`:** Generic constrained Colored Petri Net (`PlaceId`,
    `TransitionId`, `PortKind::Dependency | Control`, `InputPort`, `Transition`,
    `PetriNet` with `ConflictsResolved`, non-FIFO receipt `Marking`, `fire`) and
    Hierarchical `WorkflowNet` (`entry`, `exit`, `Terminal`, `Atomic` vs.
    `Composite` transition bodies, and safe `splice`).
- **`symbiote-event-log`:** Timestamp-free causal `EventLog` (`ProducerId`,
    `LocalSeq`, `EventId`, `CausalRecord`, `Proposal`, sealed `Accepted<E>`,
    permanent rejected-ID consumption up to `max_rejected` with non-persisted
    `Refusal::CapacityExceeded` once rejected capacity is exhausted, causal
    closure, same-producer causal monotonicity, and view-independent
    `causal_depth`).
- **`symbiote-context`:** Bounded immutable `Context<Item>`, `ContextId`,
    longest-common-prefix `join` in declared input-port order, and
    content-addressed `EffectiveInput` keys excluding runtime `JobId` or timing.

### Tier 1 — Pure Execution and Pattern Core

- **`symbiote-atlas`:** Externalized `WorkflowNet` pattern catalog
    (`PatternId`, `Pattern`, `PatternCatalog` trait, combinators `sequence`,
    `fan_out_join`, `guarded_branch`, `composite_step`, and `schemars` JSON
    Schema export for LLM structured output). Depends only on `symbiote-petri`.
- **`symbiote-kernel`:** Lowered Petri execution authority (`SessionId`,
    `RevisionId`, `JobId`, `CapabilityId`, `OutcomeTag`, `JobPhase`,
    `ScopeInstanceId`). Parses `Command` into sealed `WitnessedTransition`,
    emits minimal `Fact`s into `EventLog`, derives `ExecutionState` solely via
    `replay`, computes job `EffectiveInput` from `Dependency` ports only,
    supports scoped sub-net entry/exit and dynamic `splice` with open-job
    transport, enforces `ObservedNoSuccess` on cancellation races, and gates
    retries behind `RetrySafetyEvidence`.
- **`symbiote-scheduler`:** Pure read-only capacity planner over
    `ExecutionView`. Computes replay-independent `admission_count`, ranks
    eligible `Created` jobs with deterministic `(rank, causal_depth, job_id)`
    tie-breaking, and returns four-state `SessionDisposition` (`Selected`,
    `Blocked`, `Stuck(UnmatchedToken)`, `Waiting`).

### Tier 2 and Tier 3 — Runtime, DST, and Thin Binary

- **`symbiote-runtime`:** Five injectable port traits (`EventLogStore`,
    `ArtifactStore`, `PatternCatalog`, `WorkerPort`, `RuntimeEnv`) and a
    steppable `Coordinator` (`recover` via replay, `tick`).
- **`symbiote-sim`:** Seeded Deterministic Simulation Testing world with fault
    injection (completion reordering, dropped `Running` acknowledgments,
    resurfaced superseded predecessors, cancellation races, malformed LLM
    splices, mid-flight crashes with replay recovery) and a replay-confluence
    oracle.
- **`apps/symbiote`:** Thin composition root wiring concrete adapters into
    `Coordinator` with zero domain logic of its own.

## 4. Provisional Decisions Recorded for Review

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
