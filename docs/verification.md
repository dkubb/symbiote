# Verification and TCB Manifest

This document records the Trusted Computing Base (TCB) boundaries and Verus
verification strategy for `symbiote`.

## 1. Zero-Escape Policy

Every crate in `crates/` and `apps/` enforces:

- `#![forbid(unsafe_code)]` across all targets.
- Zero `#[coverage(off)]` annotations.
- Zero Verus soundness escapes: `admit(`, `assume(`, `assume_`, `uninterp`,
    `fndecl`, `verus_verify`, `exec_spec_unverified`, `inline_air_stmt`, and
    `#[verifier::external_body]` are forbidden and mechanically rejected by
    `cargo xtask verify`.
- Zero Verus auto-chosen trigger notes (`cargo xtask verus` fails if
    `automatically chose triggers` appears in stdout or stderr).

## 2. Verus Proof Surface by Crate

Every Verus-enabled crate declares `[package.metadata.verus] verify = true` and
an optional `verus` feature wired to `verin/verus` and `vstd`.

- **`symbiote-petri`:** Bounded IDs, `ConflictsResolved` type invariant on
    `PetriNet`, `WorkflowNet` entry/exit/reachability invariants, exact receipt
    marking preservation on `fire`, input-disjoint commutation, and `splice`
    preservation of `ConflictsResolved`.
- **`symbiote-event-log`:** Bounded `EventId`, disjointness of accepted and
    rejected IDs, permanent rejected-ID consumption, causal closure,
    same-producer causal monotonicity, and view-independent `causal_depth`.
- **`symbiote-context`:** Bounded `Context`, longest-common-prefix
    deduplication, declared port-order preservation, and join bound safety.
- **`symbiote-atlas`:** Bounded normalized `PatternId`, overflow-safe
    `PatternVersion`, combinator place and transition capacity bounds,
    zero-token `NativeTransition` bounds, `NonZeroU32`-backed `TokenBudget`,
    total per-capability `RoutingPolicy` dispatch and `ActionExecutionPlan`
    resolution, `WorkflowCostSummary` count and static per-transition
    token-budget invariants, recursive `ActionTreeNode` summarization
    equivalence to flattened `Seq<WorkflowAction>` accounting, zero-budget pure
    native workflows, and monotonic budget reduction when converting or
    removing LLM transitions (with the mechanical projection from
    `WorkflowNet<WorkflowAction, G>` to `ActionTreeNode` verified by unit,
    property, and mutation tests).
- **`symbiote-kernel`:** Lowering safety (only `Succeed` emits data tokens),
    `ObservedNoSuccess` after cancellation acknowledgment, `RetryAfterEvidence`
    requirement, and revision-transport preservation of open jobs.
- **`symbiote-scheduler`:** Selected batch size within remaining capacity and
    deterministic `(rank, causal_depth, job_id)` ordering stability.
- **`symbiote-runtime`:** Bounded `ArtifactDigest`, closed-set `ArtifactStatus`
    (`is_available`, `is_retryable`), and `TickKind` (`made_progress`,
    `is_terminal`).
- **`symbiote-sim`:** Bounded `Percent` fault-profile domain (`0..=100`).

## 3. TCB Boundaries

- **`verin` kernel (`https://github.com/dkubb/verin.git`, rev
    `125026ed390ff25d6d20344377719a699ed61cb8`):** Refinement constructors and
    Verus `#[verifier::type_invariant]` bindings come from `verin`, audited in
    `dkubb/verin` (`docs/verification.md`).
- **Rust standard library and `vstd`:** Standard Verus runtime and `alloc`
    specifications.
- **No additional local TCB escapes** are recorded at this time.

## 4. Test Execution

- **Unit, integration, and `xtask` suites:** `cargo xtask test` runs all
    non-doc test binaries through `cargo nextest run` using
    `.config/nextest.toml` (`retries = 0`).
- **Doctests:** `cargo-nextest` does not execute doctests, so
    `cargo xtask test` continues running `cargo test --workspace --doc` for
    default and unified optional features.
- **Coverage suites:** `cargo xtask coverage` runs
    `cargo llvm-cov nextest --workspace --all-targets --branch --no-report`
    under the pinned nightly toolchain (`nightly-2026-12-09`) and gates all
    four axes (regions, functions, lines, branches). `cargo xtask dst-cov`
    runs `symbiote-sim` `sim_scenarios` via `cargo llvm-cov nextest`.
- **CI pinning:** GitHub Actions installs pinned `cargo-nextest@0.9.152` and
    runs with `NEXTEST_PROFILE=ci`.
