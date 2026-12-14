# Symbiote Engineering Preferences

This file records Dan's ratified engineering preferences for `symbiote`.
Preferences migrate upward into automated Clippy, `dylint`, `xtask verify`, or
Verus gates over time.

## 1. Domain Modeling and Verification

- **Verin and Verus first:** Use `verin` (`#[verin::domain]`,
    `#[verin::closed_set]`, `#[verin::model]`, `verin::verus!`) across the
    board so domain bounds and cross-field invariants are verified by Verus and
    cannot drift during design evolution.
- **Tightest integer and `NonZero*` backing for `#[verin::domain]`:** Always
    pick the smallest integer width that covers the declared `min..=max` range
    (for example, `u16` for `0..=65_535` such as `CausalDepth`, `u32` for
    `0..=1_000_000`), and whenever the domain excludes `0` (`1..=` or
    `100..=599`), use the matching `NonZero*` inner type (`NonZeroU16`,
    `NonZeroU32`, `NonZeroU64`, etc.), which `verin` supports natively across
    Verus, `const_new`, and `proptest`, minimizing representable state space and
    eliminating `Option<T>` size overhead.
- **Zero primitive obsession inside the inner system:** Confine raw primitives
    (`String`, bare integers, raw booleans, raw paths/bytes) to outer system
    boundaries (ingress/egress wire DTOs, CLI parsing, and syscall/FFI
    arguments and returns). Once data passes a boundary and is parsed as valid,
    wrap it in a constrained domain type with a smart constructor (and matching
    `#[verifier::type_invariant]`) and carry that typed witness inward without
    unwrapping until egress. Audit today via `cargo xtask primitive-audit`
    (report mode); blocking enforcement via
    `cargo xtask primitive-audit --strict` with exceptions scoped strictly to
    explicit boundary modules is planned
    (`T-VERIFY-CONSTRAINT-PROVENANCE-SWEEP`).
- **Verus constraint completeness (`state-space-minimization`):** Apply
    `state-space-minimization` and `state-space-minimization-formal` to every
    data model and function signature. Always specify `requires` when a
    function's accepted input domain is more constrained than its Rust type,
    and always specify `ensures` when its promised output range or
    input-to-output relation (including pure queries and boolean predicates
    such as `is_success` or `is_timeout`) is stricter than an unconstrained
    return value. Omit redundant clauses that only restate a type or its type
    invariant. Always declare a `#[verifier::type_invariant]` whenever a smart
    constructor constrains inner values more tightly than the raw inner types
    permit.
- **Proof-preserving unwrappers and accessors:** Verus verifies `exec`
    functions modularly and never inherits callee `ensures` through thin
    wrapper functions. Verus carries a return type's own
    `#[verifier::type_invariant]` automatically, so omit redundant `ensures`
    when returning a constrained type whose invariant already captures the
    guarantee. Verus does not carry `Self`'s `#[verifier::type_invariant]` onto
    a raw or wider return type (`u64`, `&str`, `String`, etc.). Prefer calling
    `#[verin::domain]`'s generated `as_inner`, `into_inner`, and `as_str`
    methods directly (which already emit full `ensures`), or on any custom
    unwrapper/wrapper (`as_u16()`, `get()`, `to_string()`, etc.) call
    `proof { use_type_invariant(self); }` (or delegate to a verified accessor)
    and declare `ensures` clauses matching the full set of constraints known
    from the type's provenance (exact view/value relation and every carried
    invariant, never a weakened subset).
- **Verus and plain-Rust `cfg`-split trait parity:** Whenever a type is split
    behind `verus_keep_ghost`, keep its public traits and feature-gated impls
    (`serde`, `schemars`, etc.) identical on both branches, verified by the
    compiler across declared feature combinations in `cargo xtask verus`.
- **Sparing Lean at the edges:** Reserve Lean for subtle cross-cutting edge
    laws that outgrow local Verus proofs.
- **Gherkin first:** Write behavioral `.feature` scenarios before
    implementation code, cross-check and iterate until code and spec agree at
    each medium's level of specificity, and bind 100% of `@TAG` scenarios to
    executable tests.
- **Oracle honesty:** Replay-confluence oracles and fingerprints must compare
    raw `ExecutionView` outputs directly without local `.sort()` or ad-hoc
    normalization that masks arrival-order divergence, and must cover every
    arrival-order-invariant `ExecutionView` accessor.
- **Exhaustive enum matching in `symbiote-sim` — planned
    (`T-VERIFY-SIM-EXHAUSTIVE-MATCH`):** Enforce
    `#![deny(clippy::wildcard_enum_match_arm)]` in `crates/symbiote-sim`
    generators, oracles, scenario runners, and fault injectors so adding any
    variant to a product `#[verin::closed_set]` or product enum fails simulator
    compilation until both generator coverage and oracle expectations are
    updated. Permit explicit Rust 2024
    `#[expect(clippy::wildcard_enum_match_arm, reason = "...")]` strictly for
    genuinely non-exhaustive external enums (such as `std::io::ErrorKind`).
- **Mechanical `@DST` contract tags — planned (`T-VERIFY-DST-FEATURE-TAGS`):**
    Tag observable contract scenarios governed by DST oracles (exit codes,
    refusal semantics, status or disposition classification, caps and limits,
    and recovery outcomes) with `@DST` alongside their scenario `@TAG` ID in
    `spec/features/*.feature`. Once active, any change to a `@DST`-tagged
    scenario requires updating and verifying the bound `crates/symbiote-sim`
    oracle in the same task, enforced mechanically by `cargo xtask verify`.
- **Shared constructive and bimodal generators:** Place constructive and
    bimodal `proptest` generators behind each owning crate's `proptest` feature
    surface so crate proptests, RTI, and DST share and continuously strengthen
    the same generators instead of duplicating static test topologies.
- **Common DDD terms:** Prefer standard, well-known names from Petri net theory
    and event-sourced systems over bespoke terminology. Enforce one canonical
    term per concept in `spec/GLOSSARY.md` (scoped by architectural layer so
    mechanical checks avoid false positives on external adapter boundaries).

## 2. Architecture and Modularity

- **Framework of deep libraries:** Design the harness as independently useful
    deep modules assembled into a thin application binary.
- **Strict layer isolation:** Keep Tier 0 libraries (`symbiote-petri`,
    `symbiote-event-log`, `symbiote-context`) mutually independent and free of
    harness vocabulary.
- **Injectable I/O and DST seams:** Keep Tiers 0 and 1 pure and Sans-I/O so
    Deterministic Simulation Testing runs the exact production kernel and
    scheduler under seeded faults.
- **Composition-root isolation for concrete ports:** Maintain a canonical closed
    manifest of injectable port traits (`RuntimeEnv`, `ClockPort`, `WorkerPort`,
    `ProcessRunner`, `ProcessSpawner`, `SpawnedProcess`, `HttpTransport`,
    `HttpTransportSpawner`, `SpawnedHttpRequest`, `EventLogStore`,
    `ContextStoreSink`, `ArtifactStore`, `Ranker`, and any future ports) with
    simulator implementations in `crates/symbiote-sim`. Confine direct
    construction of concrete real-world implementations (`SystemClock`, OS
    process runners and spawners, HTTP transports, and file-backed stores) to an
    explicit allowlist of composition roots. Non-root library and application
    code must accept injected port traits, enforced mechanically by
    `cargo xtask verify`.

## 3. Code Quality and Tooling

- **Zero `unsafe`:** Enforce `#![forbid(unsafe_code)]` everywhere.
- **Zero Python:** Implement all repo checks and helpers in Rust (`xtask`) or
    strict POSIX/bash wrappers.
- **Mirror `vs-next` repo baseline:** Use `cargo xtask` router, `mado`
    Markdown linting, strict Clippy (`all`, `pedantic`, no `unwrap`/`expect`/
    `panic`/`todo`/`unimplemented`/`unreachable`), and tiered verification.
- **Automate preferences via `dylint`:** Candidate custom rules observed during
    execution are logged in task handoffs and promoted into `dylint` lints with
    auto-fixes wherever safe.
- **Prefer `#[expect(..., reason = "...")]` over bare `#[allow(...)]`:** Use
    Rust 2024 `#[expect]` with an explicit reason so stale lint suppressions
    fail automatically once the underlying issue is removed.
- **No silent fallback or error swallowing:** Never swallow a fallible `Result`
    (such as `EventLogStore::load_snapshot()` or domain `try_new` constructors)
    with `.unwrap_or_default()`, `.unwrap_or(dummy)`, or `.ok().unwrap_or(...)`
    in production code or tests to bypass `clippy::unwrap_used` or mask invalid
    state. Propagate errors with `?` or fail loudly.
- **Typed errors with `thiserror` (no `anyhow`) — planned
    (`T-REFACTOR-THISERROR`):** Model errors as explicit, exhaustive enums using
    `thiserror` across library and application crates; never introduce `anyhow`
    (enforcement via `.cargo/deny.toml` is planned (`T-REFACTOR-THISERROR`)).
- **Use `clap` for CLI binaries:** Parse CLI arguments, subcommands, `--help`,
    and flag validation in `apps/symbiote` with `clap` (`derive`) paired with
    `verin` typed value parsers instead of hand-rolled argument loops.
- **Install CLI binary as `sym` (with `symbiote` alias):** Expose `sym` as the
    primary CLI executable (`default-run = "sym"`, `[[bin]] name = "sym"`,
    `#[command(name = "sym")]`, and all docs/READMEs) while also installing
    `symbiote` (`[[bin]] name = "symbiote"`) as an alias from the same
    `apps/symbiote` package.

## 4. Planning and Task Prioritization

- **Prevention-first work prioritization:** Stabilize and harden existing
    functionality before extending the system with new features, prioritizing
    prevention and faster detection ahead of point-by-point fixes in this exact
    order:
    1. **Active user-facing regressions, security or secret leaks, and
       data-loss or corruption bugs** (broken operator workflows, secret
       exposure, or silent corruption jump straight to the front).
    1. **Feedback-loop tightening** (land cheap compile-time, `xtask verify`,
       and port/process-control seam gates first, then interleave large
       subsystem-sliced DST track upstreaming alongside Tier-3 hardening in the
       same subsystem so each cross-checks the other instead of stalling Tier
       3).
    1. **Representation and proof hardening** (tighter `verin` domain bounds,
       closed lifecycle enums or typestates, and `verin::verus!` invariants
       that make impossible states unrepresentable).
    1. **Remaining confirmed bugs on current functionality** (defects not
       already eliminated by representation hardening).
    1. **Refactoring and cleanup** (behavior-preserving structural
       improvements).
    1. **New features and system extensions.**
- **Task prioritization tie-breaker (`atomic-changes` verb order):** Within any
    priority tier, when dependencies, severity, blocking impact, and risk are
    equal, break ties using the canonical `atomic-changes`
    transformation-priority verb order: `Remove`, `Fix`, `Move`, `Rename`,
    `Refactor`, `Change`, `Add`, `Upgrade`, `Downgrade`.
- **Preferred bug-fix shape (tighter type over runtime check):** Prefer fixing
    a bug by tightening the type, closed enum, typestate, or Verus invariant so
    the buggy state fails to compile rather than layering a runtime guard onto
    a loose representation. When a tighter representation causes an existing
    bug to fail compilation, land the representation change and the fix
    together in one atomic commit.
- **DST-to-invariant graduation loop:** Use the DST as an invariant discovery
    engine, not only as a gate. When a DST oracle holds across thousands of
    seeds and captures a durable system law, promote that invariant upward into
    a Rust type, typestate, or Verus proof. Keep a cheap compile-time or
    construction-time witness in the DST as the graduation exit check, and
    delete the runtime oracle assertion only once mutation testing proves the
    type or proof makes it redundant.
