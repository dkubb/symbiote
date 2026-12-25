# Symbiote Engineering Preferences

This file records Dan's ratified engineering preferences for `symbiote`.
Preferences migrate upward into automated Clippy, `xtask verify`, `ast-grep`,
or Verus gates over time. Every ratified entry carries structured provenance
(`stratum`, `origin_task`, `enforcement_owner` with explicit `active` or
`planned (<TASK-ID>)` status, and `Revisit when:`), enforced mechanically by
`cargo xtask verify`.

Work Strata classify each preference so fresh workers load only their active
stratum rubric plus compact hard constraints:

- `L4 Governance` — planning, prioritization, merge topology, and SDLC
  evolution.
- `L3 Architecture and Boundaries` — crate layering, ports, tooling baseline,
  and supply-chain boundaries.
- `L2 Contracts and Data Models` — domain types, Gherkin specs, formal proofs,
  glossary terms, and oracle contracts.
- `L1 Concrete Execution and Triage` — local code hygiene, test suites, lint
  hygiene, and implementation mechanics.

## 1. Domain Modeling and Verification

- **Verin and Verus first:** Use `verin` (`#[verin::domain]`,
    `#[verin::closed_set]`, `#[verin::model]`, `verin::verus!`) across the
    board so domain bounds and cross-field invariants are verified by Verus and
    cannot drift during design evolution.
    - `stratum`: `L2 Contracts and Data Models`.
    - `origin_task`: `T-PETRI` (initial preferences ratification `20f0b849`).
    - `enforcement_owner`: `xtask verify` (`check_verin_crates_enable_verus`,
      `check_verus_feature_forwarding`) and `cargo xtask verus` (`active`).
    - `Revisit when:` `verin` is retired or a stronger proof-carrying domain
      modeling framework replaces Verus.
- **Tightest integer and `NonZero*` backing for `#[verin::domain]`:** Always
    pick the smallest integer width that covers the declared `min..=max` range
    (for example, `u16` for `0..=65_535` such as `CausalDepth`, `u32` for
    `0..=1_000_000`), and whenever the domain excludes `0` (`1..=` or
    `100..=599`), use the matching `NonZero*` inner type (`NonZeroU16`,
    `NonZeroU32`, `NonZeroU64`, etc.), which `verin` supports natively across
    Verus, `const_new`, and `proptest`, minimizing representable state space and
    eliminating `Option<T>` size overhead.
    - `stratum`: `L2 Contracts and Data Models`.
    - `origin_task`: `T-MODEL-NONZERO-DOMAINS` (ratified in `04711006`,
      `6ba08e88`).
    - `enforcement_owner`: `xtask verify`
      (`xtask/src/verify_checks/domain_backing.rs::check_verin_domain_backing`)
      (`active`).
    - `Revisit when:` `verin` automatically infers minimal integer and
      `NonZero*` backing types from declared bounds or the active AST check
      supersedes manual review.
- **Zero primitive obsession inside the inner system:** Confine raw primitives
    (`String`, bare integers, raw booleans, raw paths/bytes) to outer system
    boundaries (ingress/egress wire DTOs, CLI parsing, and syscall/FFI
    arguments and returns). Once data passes a boundary and is parsed as valid,
    wrap it in a constrained domain type with a smart constructor (and matching
    `#[verifier::type_invariant]`) and carry that typed witness inward without
    unwrapping until egress. Audit via `cargo xtask primitive-audit` (report
    mode by default, with opt-in `--strict` burn-down mode).
    - `stratum`: `L2 Contracts and Data Models`.
    - `origin_task`: `T-AUDIT-VERIN` (ratified in `caf60384`, refined in
      `T-SDLC-RATCHET-W2`).
    - `enforcement_owner`: `cargo xtask primitive-audit` report mode and opt-in
      `--strict` burn-down mode (`active`).
    - `Revisit when:` all inner crates reach zero findings under
      `cargo xtask primitive-audit --strict` or a typed compiler lint replaces
      `ast-grep` scanning.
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
    - `stratum`: `L2 Contracts and Data Models`.
    - `origin_task`: `T-MODEL-STATE-SPACE-MINIMIZE` (ratified in `55324492`,
      `79dda6d2`).
    - `enforcement_owner`: `prose/rubric` and `cargo xtask verus` (`active`).
    - `Revisit when:` Verus or a compiler/AST check mechanically detects
      missing `requires`/`ensures` clauses and omitted type invariants.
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
    - `stratum`: `L2 Contracts and Data Models`.
    - `origin_task`: `T-MODEL-STATE-SPACE-MINIMIZE` (ratified in `0f53a1b8`,
      `c9b301e1`).
    - `enforcement_owner`: `prose/rubric` and `cargo xtask verus` (`active`).
    - `Revisit when:` Verus automatically propagates `Self`'s
      `#[verifier::type_invariant]` across thin wrapper methods onto raw return
      types.
- **Verus and plain-Rust `cfg`-split trait parity:** Whenever a type is split
    behind `verus_keep_ghost`, keep its public traits and feature-gated impls
    (`serde`, `schemars`, etc.) identical on both branches, verified by the
    compiler across declared feature combinations in `cargo xtask verus`.
    - `stratum`: `L2 Contracts and Data Models`.
    - `origin_task`: `T-BUG-CONTEXT-VERUS-SERDE` (ratified in `6fce561c`).
    - `enforcement_owner`: `cargo xtask verus` and `cargo xtask check`
      (`active`).
    - `Revisit when:` `verus_keep_ghost` splits are removed across the
      workspace or Verus no longer requires duplicate trait impls.
- **Sparing Lean at the edges:** Reserve Lean for subtle cross-cutting edge
    laws that outgrow local Verus proofs.
    - `stratum`: `L3 Architecture and Boundaries`.
    - `origin_task`: `T-PETRI` (initial preferences ratification `20f0b849`).
    - `enforcement_owner`: `prose/rubric` (`active`).
    - `Revisit when:` cross-cutting protocol laws routinely outgrow Verus and
      justify a mandatory Lean verification gate.
- **Gherkin first:** Write behavioral `.feature` scenarios before
    implementation code, cross-check and iterate until code and spec agree at
    each medium's level of specificity, and bind 100% of `@TAG` scenarios to
    executable tests.
    - `stratum`: `L2 Contracts and Data Models`.
    - `origin_task`: `T-BACKFILL-GHERKIN-PARITY` (ratified in `421a89bb`,
      hardened in `T-VERIFY-GATE-AND-DOC-HONESTY` and
      `T-REFACTOR-GHERKIN-CONTRACT-DECOUPLING`).
    - `enforcement_owner`: `xtask verify` (`check_gherkin_scenario_tag_parity`,
      `check_gherkin_no_implementation_leakage`) (`active`).
    - `Revisit when:` behavioral contracts migrate to another executable
      specification format that preserves 100% scenario-to-test binding.
- **Oracle honesty:** Replay-confluence oracles and fingerprints must compare
    raw `ExecutionView` outputs directly without local `.sort()` or ad-hoc
    normalization that masks arrival-order divergence, and must cover every
    arrival-order-invariant `ExecutionView` accessor.
    - `stratum`: `L2 Contracts and Data Models`.
    - `origin_task`: `T-SDLC-RATCHET-W2` (ratified in `53e41ae9`).
    - `enforcement_owner`: `xtask verify` (`check_no_oracle_fingerprint_sort`)
      and `crates/symbiote-sim` independent oracles (`active`).
    - `Revisit when:` `ExecutionView` outputs are canonically ordered by type
      invariant and proven arrival-order invariant directly in Verus.
- **Exhaustive enum matching in `symbiote-sim`:** Enforce
    `#![deny(clippy::wildcard_enum_match_arm)]` in `crates/symbiote-sim`
    generators, oracles, scenario runners, and fault injectors so adding any
    variant to a product `#[verin::closed_set]` or product enum fails simulator
    compilation until both generator coverage and oracle expectations are
    updated. Permit explicit Rust 2024
    `#[expect(clippy::wildcard_enum_match_arm, reason = "...")]` strictly for
    genuinely non-exhaustive external enums (such as `std::io::ErrorKind`).
    - `stratum`: `L1 Concrete Execution and Triage`.
    - `origin_task`: `T-VERIFY-SIM-EXHAUSTIVE-MATCH` (ratified in `0e6ece44`).
    - `enforcement_owner`: `clippy` (`clippy::wildcard_enum_match_arm` in
      `crates/symbiote-sim`) (`active`).
    - `Revisit when:` `crates/symbiote-sim` replaces hand-written dispatch
      matches with generated exhaustive tables.
- **Mechanical `@DST` contract tags:** Tag observable contract scenarios
    governed by DST oracles (exit codes, refusal semantics, status or
    disposition classification, caps and limits, and recovery outcomes) with
    `@DST` alongside their scenario `@TAG` ID in `spec/features/*.feature`.
    Any change to a `@DST`-tagged scenario requires updating and verifying the
    bound `crates/symbiote-sim` oracle in the same task, enforced mechanically
    by `cargo xtask verify`.
    - `stratum`: `L2 Contracts and Data Models`.
    - `origin_task`: `T-VERIFY-DST-FEATURE-TAGS` (ratified in `0e6ece44`).
    - `enforcement_owner`: `xtask verify` (`check_gherkin_scenario_tag_parity`
      `@DST` linkage) (`active`).
    - `Revisit when:` DST oracles are generated directly from Gherkin
      `.feature` scenarios rather than bound via explicit `@DST` tags.
- **Shared constructive and bimodal generators:** Place constructive and
    bimodal `proptest` generators behind each owning crate's `proptest` feature
    surface so crate proptests, RTI, and DST share and continuously strengthen
    the same generators instead of duplicating static test topologies.
    - `stratum`: `L2 Contracts and Data Models`.
    - `origin_task`: `T-DST-GEN-VARIANCE` (ratified in `74305db9`).
    - `enforcement_owner`: `prose/rubric` and `test/proof` (`active`).
    - `Revisit when:` a workspace-wide generator registry or custom lint
      mechanically rejects duplicated domain generators outside owning crates.
- **Deterministic coverage independence (both suites at 100%):** Both test
    suites must reach 100.00% across all four axes (regions, functions, lines,
    and branches) independently, agreeing with
    `skills/symbiote-sdlc/references/gates.md` Section 4 and RTI's stricter
    per-function check (`cargo xtask rti`, which grades every public function
    independently against its own unit tests and its own property tests):
    1. **Fixed tests (unit + integration)** must reach 100.00% on all four axes
       with all property tests excluded.
    1. **Property tests** must reach 100.00% on all four axes with all fixed
       tests excluded, measured deterministically with `PROPTEST_RNG_SEED=0`
       and each test's committed iteration count (`with_cases(N)`). If a
       property test needs more iterations to cover its target code, raise its
       committed count or improve its generator. Every property must check real
       behavior rather than only executing lines.
    1. **No cross-suite incidental coverage:** Neither suite may rely on
       incidental coverage from the other; the combined coverage number is not
       evidence for either suite.
    1. **Seed 0 is strictly for coverage measurement:** Keep random seeds in
       normal test runs (`cargo xtask test`, `cargo xtask ci`) so property
       tests continue discovering new bugs.
    - `stratum`: `L1 Concrete Execution and Triage`.
    - `origin_task`: `T-TEST-DETERMINISTIC-COVERAGE-HARDENING` (corrected in
      `T-DOC-PER-SUITE-COVERAGE-PREFERENCES`).
    - `enforcement_owner`: `cargo xtask coverage --fixed` 100.00% 4-axis CI
      Coverage Gate in `.github/workflows/ci.yml` (`active`), per-suite
      `cargo xtask coverage` modes (`--fixed`, `--property`, `--suite`) paired
      with `xtask verify` (`check_proptest_module_isolation`) (`active`),
      combined-suite `cargo xtask coverage` 100.00% 4-axis gate (`active`),
      per-function `cargo xtask rti` (`active`), `prose/rubric` (`active`),
      and property-suite seed-0 floor and 100.00% burndown
      (`planned (T-TEST-PROPERTY-COVERAGE-100-BURNDOWN)`).
    - `Revisit when:` `cargo xtask coverage` enforces both the fixed-test suite
      and the seed-0 property-test suite independently at 100.00% across all
      four axes in CI.
- **Common DDD terms:** Prefer standard, well-known names from Petri net theory
    and event-sourced systems over bespoke terminology. Enforce one canonical
    term per concept in `spec/GLOSSARY.md` (scoped by architectural layer so
    mechanical checks avoid false positives on external adapter boundaries).
    - `stratum`: `L2 Contracts and Data Models`.
    - `origin_task`: `T-VERIFY-RATCHET` (ratified in `20f0b849`, layer-scoped
      in `T-DOC-ARCHITECTURE-AND-GLOSSARY-SYNC`).
    - `enforcement_owner`: `xtask verify` (`check_glossary_forbidden_synonyms`)
      (`active`).
    - `Revisit when:` a sentence-level STE and glossary linter replaces
      token-level synonym checking or domain boundaries are restructured.

## 2. Architecture and Modularity

- **Framework of deep libraries:** Design the harness as independently useful
    deep library modules assembled into `apps/symbiote`, which owns CLI
    parsing, operator output formatting, reconciliation and plan-runner
    orchestration policy, and concrete composition-root wiring while keeping
    reusable domain, scheduling, runtime, and adapter mechanics in library
    crates.
    - `stratum`: `L3 Architecture and Boundaries`.
    - `origin_task`: `T-APP` (initial preferences ratification `20f0b849`;
      `apps/symbiote` policy scope clarified in
      `T-REFACTOR-XTASK-PARSERS-AND-GATES`).
    - `enforcement_owner`: `xtask verify` (`check_architecture_doc_parity`,
      `check_crate_tier_dependencies`) and `prose/rubric` (`active`).
    - `Revisit when:` Symbiote stops targeting independently reusable library
      crates or intentionally consolidates its crate DAG.
- **Strict layer isolation:** Keep Tier 0 libraries (`symbiote-petri`,
    `symbiote-event-log`, `symbiote-context`) mutually independent and free of
    harness vocabulary.
    - `stratum`: `L3 Architecture and Boundaries`.
    - `origin_task`: `T-PETRI` (ratified in `20f0b849`, enforced in `f132ec9d`
      and `T-DOC-ARCHITECTURE-AND-GLOSSARY-SYNC`).
    - `enforcement_owner`: `xtask verify` (`check_tier0_isolation`,
      `check_crate_tier_dependencies`) (`active`).
    - `Revisit when:` Tier 0 crates merge or the layered architecture in
      `docs/architecture.md` is formally revised.
- **Injectable I/O and DST seams:** Keep Tiers 0 and 1 pure and Sans-I/O so
    Deterministic Simulation Testing runs the exact production kernel and
    scheduler under seeded faults.
    - `stratum`: `L3 Architecture and Boundaries`.
    - `origin_task`: `T-RUNTIME` (ratified in `20f0b849`, enforced in
      `T-VERIFY-PORT-PARITY`).
    - `enforcement_owner`: `xtask verify` (`check_port_parity`,
      `check_composition_root_isolation`) and `test/proof` (`active`).
    - `Revisit when:` deterministic simulation runs inside a deterministic OS
      hypervisor that removes the need for injectable port traits.
- **Composition-root isolation for concrete ports:** Maintain a canonical closed
    manifest of all 19 injectable port traits (`CgroupV2Fs`,
    `ManagedChildPort`, `ProcessControlPort`, `ProcessRunner`,
    `ProcessSpawner`, `SpawnedProcess`, `HttpTransport`,
    `HttpTransportSpawner`, `SpawnedHttpRequest`, `ArtifactStore`,
    `ClockPort`, `ContextStoreSink`, `DrainWaitPort`, `EventLogStore`,
    `RuntimeEnv`, `SoftLimitObserver`, `TempIdPort`, `WorkerPort`, `Ranker`,
    and any future ports) with simulator implementations in
    `crates/symbiote-sim`. Confine direct construction of concrete real-world
    implementations (`SystemClock`, `OsTempIdPort`, OS process runners and
    spawners, HTTP transports, and file-backed stores) to an explicit allowlist
    of composition roots. Non-root library and application code must accept
    injected port traits, enforced mechanically by `cargo xtask verify`.
    Intra-crate internal ports (`OsCgroupV2Fs` confined to `pub(crate)` with a
    private unit field and private constructor in
    `crates/symbiote-adapter-cli/src/cgroup.rs`, plus the five spawned-handle
    concrete ports with private fields and zero public constructors) are
    enforced directly by `rustc`; cross-crate concrete ports constructed by
    `apps/symbiote` and `crates/symbiote-sim` cannot be isolated solely via
    module visibility or sealed tokens because Rust lacks cross-crate friend
    visibility and Cargo unifies feature flags across workspace members, so
    `syn`-based scanning in `xtask/src/verify_checks/composition_root/`
    remains required.
    - `stratum`: `L3 Architecture and Boundaries`.
    - `origin_task`: `T-VERIFY-PORT-PARITY` (ratified in `0e6ece44`; visibility
      and sealed-token trial settled in
      `T-REFACTOR-XTASK-VISIBILITY-AND-COMPACTION`; `TempIdPort` and
      `OsTempIdPort` added in `T-SEAM-ADAPTER-CLOCK-AND-TEMP-ID-PORT`;
      `DrainWaitPort` added and `SessionPersistence` / app composition-root
      injection completed in `T-SEAM-APP-CLOCK-TEMP-ID-AND-DRAIN-WAIT`).
    - `enforcement_owner`: `type` (intra-crate visibility on `OsCgroupV2Fs` and
      private handle constructors) and `xtask verify` (`check_port_parity`,
      `check_composition_root_isolation`) (`active`).
    - `Revisit when:` Rust adds cross-crate visibility scoping (friend crates)
      or composition roots absorb all concrete real-world port implementations.
- **No direct OS clock or sleep calls in library crates:** Production code under
    `crates/*/src/**` outside `crates/symbiote-runtime/src/clock.rs` must never
    call or reference `std::time::Instant::now`, `std::time::SystemTime::now`,
    or `std::thread::sleep` directly; inject `ClockPort` instead so adapters
    and simulation harnesses remain deterministic without `#[cfg(test)]`
    clock workarounds.
    - `stratum`: `L3 Architecture and Boundaries`.
    - `origin_task`: `T-SEAM-ADAPTER-CLOCK-AND-TEMP-ID-PORT`.
    - `enforcement_owner`: `xtask verify` (`check_no_direct_os_clock_or_sleep`)
      (`active`).
    - `Revisit when:` a workspace-wide Clippy disallowed-methods rule replaces
      the `syn` AST check across `crates/`.

## 3. Code Quality and Tooling

- **Zero `unsafe`:** Enforce `#![forbid(unsafe_code)]` everywhere.
    - `stratum`: `L3 Architecture and Boundaries`.
    - `origin_task`: `T-PETRI` (ratified in `20f0b849`, enforced in `f132ec9d`).
    - `enforcement_owner`: `type` (`#![forbid(unsafe_code)]`) and `xtask verify`
      (`check_rust_hygiene`, `check_tcb_manifest`) (`active`).
    - `Revisit when:` a verified FFI or SIMD path proves impossible in safe Rust
      and receives explicit ratification plus TCB manifest coverage.
- **Zero Python:** Implement all repo checks and helpers in Rust (`xtask`) or
    strict POSIX/bash wrappers.
    - `stratum`: `L3 Architecture and Boundaries`.
    - `origin_task`: `T-PETRI` (ratified in `20f0b849`, enforced in `f132ec9d`).
    - `enforcement_owner`: `xtask verify` (`check_no_python`) (`active`).
    - `Revisit when:` an indispensable verification tool exists only in Python
      with no viable Rust or POSIX/bash substitute.
- **Mirror `vs-next` repo baseline:** Use `cargo xtask` router, `mado`
    Markdown linting, strict Clippy (`all`, `pedantic`, no `unwrap`/`expect`/
    `panic`/`todo`/`unimplemented`/`unreachable`), and tiered verification.
    - `stratum`: `L3 Architecture and Boundaries`.
    - `origin_task`: `T-PETRI` (ratified in `20f0b849`, enforced in `f132ec9d`).
    - `enforcement_owner`: `clippy`, `cargo xtask docs`, and `cargo xtask ci`
      (`active`).
    - `Revisit when:` Symbiote intentionally diverges from `vs-next` repo
      conventions and ratifies a standalone baseline.
- **Automate preferences via `xtask verify`, Clippy, and `ast-grep` (`dylint`
    retired):** Candidate custom rules observed during execution are logged in
    task handoffs and promoted into built-in Clippy lints, `cargo xtask verify`
    (`syn` AST, manifest, and documentation ratchets), or
    `cargo xtask primitive-audit` (`ast-grep` structural rules). `dylint` was
    formally retired in `T-REFACTOR-XTASK-VISIBILITY-AND-COMPACTION` because
    custom `rustc_private` dynamic-library lints add nightly ABI pinning and
    cross-platform build overhead that `xtask verify`, Clippy, and `ast-grep`
    already enforce deterministically on the pinned stable MSRV.
    - `stratum`: `L4 Governance`.
    - `origin_task`: `T-Q-ATLAS-ROUTING-ADAPTER-SEAM-AND-PRODUCER-PROVENANCE`
      (ratified in `20f0b849`; `dylint` formally retired in
      `T-REFACTOR-XTASK-VISIBILITY-AND-COMPACTION`).
    - `enforcement_owner`: `clippy`, `xtask verify`, `xtask primitive-audit`,
      and `prose/rubric` (`active`).
    - `Revisit when:` a workspace-wide rule genuinely requires `rustc` type- or
      HIR-resolution information that `syn`, `ast-grep`, and built-in Clippy
      lints cannot express cleanly.
- **Prefer `#[expect(..., reason = "...")]` over bare `#[allow(...)]`:** Use
    Rust 2024 `#[expect]` with an explicit reason so stale lint suppressions
    fail automatically once the underlying issue is removed.
    - `stratum`: `L1 Concrete Execution and Triage`.
    - `origin_task`: `T-SDLC-RATCHET-W2` (ratified in `421a89bb`).
    - `enforcement_owner`: `clippy` (`clippy::allow_attributes_without_reason`)
      and `prose/rubric` (`active`).
    - `Revisit when:` `clippy::allow_attributes` is enabled as `deny` across all
      workspace crates and `xtask` with zero exemptions.
- **No silent fallback or error swallowing:** Never swallow a fallible `Result`
    (such as `EventLogStore::load_snapshot()` or domain `try_new` constructors)
    with `.unwrap_or_default()`, `.unwrap_or(dummy)`, `.unwrap_or_else(...)`,
    or `.ok().unwrap_or*(...)` in production code or tests to bypass
    `clippy::unwrap_used` or mask invalid state; propagate errors with `?` or
    fail loudly. By contrast, defaulting an `Option` when absence is a valid
    domain state (such as optional configuration fields, optional CLI flags, or
    expected map/cache misses) is permitted provided the `Option` did not arise
    from discarding a `Result` error via `.ok()`.
    - `stratum`: `L1 Concrete Execution and Triage`.
    - `origin_task`: `T-SDLC-RATCHET-W2` (ratified in `421a89bb`, generalized in
      `c3b3eec4`, `Result` vs `Option` scope clarified in
      `T-REFACTOR-XTASK-PARSERS-AND-GATES`).
    - `enforcement_owner`: `xtask verify`
      (`check_no_load_snapshot_unwrap_or_default`) and `prose/rubric`
      (`active`).
    - `Revisit when:` a built-in Clippy or `ast-grep` rule mechanically bans
      fallible `Result` fallback swallowing across the entire workspace.
- **Typed errors with `thiserror` (no `anyhow`):** Model errors as explicit,
    exhaustive enums using `thiserror` across library and application crates
    (keeping types declared inside `verin::verus!` or `#[verin::closed_set]` on
    external `core::error::Error` impls so Verus proofs stay escape-free); never
    introduce `anyhow`, enforced mechanically via `.cargo/deny.toml`.
    - `stratum`: `L2 Contracts and Data Models`.
    - `origin_task`: `T-REFACTOR-THISERROR` (ratified in `07a941f3`).
    - `enforcement_owner`: `.cargo/deny.toml` (`cargo xtask deny` ban on
      `anyhow`) and `prose/rubric` (`active`).
    - `Revisit when:` Rust stabilizes standard error-derive macros in `core`
      that work natively inside `verin::verus!` or workspace error conventions
      change.
- **Use `clap` for user-facing CLI binaries:** Parse CLI arguments,
    subcommands, `--help`, and flag validation in `apps/symbiote` with `clap`
    (`derive`) paired with `verin` typed value parsers instead of hand-rolled
    argument loops. Internal `xtask` automation keeps its lightweight
    `#[verin::closed_set]` `TaskCommand` dispatcher (avoiding `clap` build
    overhead in `xtask`).
    - `stratum`: `L3 Architecture and Boundaries`.
    - `origin_task`: `T-APP` (ratified in `07a941f3`; `apps/symbiote` vs `xtask`
      scope clarified in `T-REFACTOR-XTASK-PARSERS-AND-GATES`).
    - `enforcement_owner`: `type` (`apps/symbiote` `clap` parser) and
      `prose/rubric` (`active`).
    - `Revisit when:` `apps/symbiote` outgrows `clap` derive ergonomics or
      `xtask` CLI flags grow complex enough to justify `clap`.
- **Parsing and pattern-matching hierarchy (`regex-lite` and `serde_json` in
    `xtask`):** Choose the narrowest proper parsing tool so `xtask` checks and
    library code do not regress into bespoke string-scanning loops:
    1. **Structured formats:** Always use a real parser (`syn` for Rust AST,
       `toml` for `Cargo.toml`, `yaml-rust2` for YAML and frontmatter in
       `xtask`, `serde_json` for JSON across workspace crates and `xtask`, and
       `clap` for user-facing CLI arguments in `apps/symbiote`). Never parse
       nested or structured syntax with regular expressions or ad-hoc substring
       loops. Documented `#![no_std]` exception:
       `crates/symbiote-plan/src/parser.rs` retains a bounded, deterministic
       YAML subset parser because `yaml-rust2` requires `std` and
       `symbiote-plan` (Tier 2 pure plan compiler) stays `#![no_std]` + `alloc`.
    1. **Regular token, line, or pattern extraction in `xtask`:** Default to
       `regex-lite` compiled once via `std::sync::LazyLock<Regex>` instead of
       hand-rolled `chars()`, `find()`, or `split()` scanning loops. Follow
       `regex-review` rules: use explicit ASCII classes (`[0-9]`,
       `[A-Za-z0-9_]`) instead of ambiguous Unicode shorthands, anchor
       full-match validators (`^...$`), bound quantifiers (`{min,max}`)
       wherever a domain or token has a known maximum (documenting intent
       comments on intentionally unanchored extractors or open-ended prose line
       scans), and unit-test edge cases.
    1. **Runtime crates (`crates/*`, `apps/symbiote`):** Keep free of `regex`
       and `regex-lite` dependencies to preserve lean binaries and transparent
       Verus proofs. Use hand-rolled byte or char loops only for trivial single
       predicates (`starts_with`, `strip_prefix`, `bytes().all`) or
       Verus-verified runtime parsers.
    - `stratum`: `L1 Concrete Execution and Triage`.
    - `origin_task`: `T-REFACTOR-XTASK-REGEX-LITE` (ratified by Dan for `xtask`
      scanner maintainability; `serde_json` in `xtask`, `#![no_std]` YAML
      exception, and quantifier-bound scope clarified in
      `T-REFACTOR-XTASK-PARSERS-AND-GATES`).
    - `enforcement_owner`: `prose/rubric` (`skills/symbiote-sdlc` pre-context
      and trailing review) and `xtask` `regex-lite`/`serde_json`/`syn` adoption
      (`active`).
    - `Revisit when:` a `#![no_std]` YAML parser replaces
      `crates/symbiote-plan/src/parser.rs` or an `ast-grep` rule mechanically
      flags multi-branch hand-rolled string scanners in `xtask`.
- **Install CLI binary as `sym` (with `symbiote` alias):** Expose `sym` as the
    primary CLI executable (`default-run = "sym"`, `[[bin]] name = "sym"`,
    `#[command(name = "sym")]`, and all docs/READMEs) while also installing
    `symbiote` (`[[bin]] name = "symbiote"`) as an alias from the same
    `apps/symbiote` package.
    - `stratum`: `L3 Architecture and Boundaries`.
    - `origin_task`: `T-APP` (ratified in `39161d02`, alias added in
      `6ba08e88`).
    - `enforcement_owner`: `test/proof` (`apps/symbiote` manifest and `@APP`
      CLI tests) (`active`).
    - `Revisit when:` the `symbiote` alias is retired after deprecation or
      package distribution renames the primary executable.
- **GitHub Actions lockfile pinning (`actions.lock`) and zero `latest` tags:**
    Reference external GitHub Actions in `.github/workflows/*.yml` and `.yaml`
    by explicit version tags (never floating branches or tags such as `@main`,
    `@master`, or `@latest`) backed by `.github/workflows/actions.lock`
    (generated with `gh actions-lock` so direct and transitive actions, owner
    IDs, and repo IDs resolve to immutable `sha1-<40-char-hex>` commit SHAs),
    and forbid `-latest`/`:latest` runner or container image tags.
    - `stratum`: `L3 Architecture and Boundaries`.
    - `origin_task`: `T-CHANGE-GH-ACTIONS-LOCKFILE` (superseded inline SHA +
      comment pinning from `T-VERIFY-SYN-ESCAPES-AND-BRANCH-COV`).
    - `enforcement_owner`: `xtask verify` (`check_github_workflows_pinned`) and
      CI `github/gh-actions-lock@verify/v0.5.1` (`gh actions-lock --verify`)
      (`active`).
    - `Revisit when:` GitHub repository rulesets enforce `actions.lock`
      verification and explicit runner versions natively without `xtask`.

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
    - `stratum`: `L4 Governance`.
    - `origin_task`: `T-AUDIT-COMPLETED-PLAN-CLAUSE-PARITY` (ratified in
      `52d90ba9`, `ba457165`, `b5c86507`).
    - `enforcement_owner`: `prose/rubric` (`skills/symbiote-sdlc/SKILL.md`
      pre-context planning) (`active`).
    - `Revisit when:` Symbiote reaches steady-state production where new
      capability delivery outweighs foundational verification hardening.
- **Task prioritization tie-breaker (`atomic-changes` verb order):** Within any
    priority tier, when dependencies, severity, blocking impact, and risk are
    equal, break ties using the canonical `atomic-changes`
    transformation-priority verb order: `Remove`, `Fix`, `Move`, `Rename`,
    `Refactor`, `Change`, `Add`, `Upgrade`, `Downgrade`.
    - `stratum`: `L4 Governance`.
    - `origin_task`: `T-AUDIT-COMPLETED-PLAN-CLAUSE-PARITY` (ratified in
      `52d90ba9`).
    - `enforcement_owner`: `prose/rubric` (`skills/symbiote-sdlc/SKILL.md`
      pre-context planning) (`active`).
    - `Revisit when:` `dag-chart` adds an automated priority ranker or
      `atomic-changes` revises its canonical verb order.
- **Minimal-DAG merge topology and ancestor-gated pipelined CI (`dag-chart`
    topology):** Preserve the minimal task DAG across arbitrary base branches
    (`main -> child -> grandchild`). Define **already-published history** as
    commits on `main` or another shared base branch — never commits on an
    unmerged PR branch — and never rewrite already-published history:
    1. **Zero redundant merge nodes and zero foxtrot merges:** When integrating
       `feature_head` into target `base_ref` at `base_oid = origin/<base>`, if
       `base_oid` is already an ancestor of `feature_head` (`base_ref` did not
       move), fast-forward `base_ref` directly to `feature_head` with no merge
       commit, and fail closed if `HEAD` or any commit in the range is a
       redundant merge whose parents are already ancestor-comparable. If
       `base_ref` and `feature_head` diverged (or when joining two or more
       prerequisite branches), require `HEAD` to be a genuine non-redundant
       local merge commit with exact parent order `[base_oid, feature_head]`
       (`parent_1 == base_oid`, `parent_2 == feature_head`, neither an
       ancestor of the other; never GitHub UI merge commits and never reversed
       foxtrot merges). If `origin/<base>` moves while CI runs, reset the
       integration branch to the new `base_oid` and re-merge the original
       `feature_head` rather than stacking merge-on-merge.
    1. **Permitted rebasing on unmerged PR branches:** Permit rebasing an
       unmerged PR branch (1) to fold a CI fix directly into the commit that
       caused it (reproduce, find the owning commit, fix it there, rebase the
       later commits and dependent unmerged branches, push with
       `--force-with-lease`, and repeat until green — never add fix-up commits
       on top of a failing commit), (2) to reduce overall diff size, or (3) to
       rewrite unshared `[WIP]` checkpoints into atomic commits.
    1. **Ancestor-gated pipelined CI:** Run gates on branch `HEAD` on push.
       Forbid pushing new commits onto a branch whose parent build is failing;
       permit pushing new commits while a parent build is still running
       (`.github/workflows/ci.yml` cancels the superseded in-progress PR run
       via `cancel-in-progress`). Never treat `cancelled` as passed on its own
       (and never accept `cancelled` on `origin/<base>`); accept a cancelled
       run on an intermediate ancestor commit strictly inside `base..HEAD` only
       when a later commit containing it (`HEAD`) passed all required checks
       (including that check). Any real failure or still-running ancestor build
       always blocks merging.
    - `stratum`: `L4 Governance`.
    - `origin_task`: `T-SDLC-PARALLEL-MERGE-AND-FAULT-ASSERTION` (expanded in
      `T-SDLC-DAG-MERGE-TOPOLOGY-AND-ANCESTOR-CI`).
    - `enforcement_owner`: `cargo xtask merge-pr` (fail-closed topology,
      parent-order, ancestor-build, and unchanged-base verification) and
      `prose/rubric` (`skills/symbiote-sdlc/SKILL.md`,
      `skills/symbiote-sdlc/references/gates.md`) (`active`).
    - `Revisit when:` `dag-chart` integration tooling enforces minimal-DAG
      merge ancestry and ancestor-gated CI across all branches natively.
- **Preferred bug-fix shape (tighter type over runtime check):** Prefer fixing
    a bug by tightening the type, closed enum, typestate, or Verus invariant so
    the buggy state fails to compile rather than layering a runtime guard onto
    a loose representation. When a tighter representation causes an existing
    bug to fail compilation, land the representation change and the fix
    together in one atomic commit.
    - `stratum`: `L2 Contracts and Data Models`.
    - `origin_task`: `T-BUG-BUDGET-STATUS-AND-FLOOD` (ratified in `ba457165`,
      `b5c86507`).
    - `enforcement_owner`: `prose/rubric` (`skills/symbiote-sdlc/SKILL.md`
      pre-context and post-context review) (`active`).
    - `Revisit when:` core domain transitions are exhaustively encoded in types
      and remaining defects are strictly external I/O failures.
- **DST-to-invariant graduation loop:** Use the DST as an invariant discovery
    engine, not only as a gate. When a DST oracle holds across thousands of
    seeds and captures a durable system law, promote that invariant upward into
    a Rust type, typestate, or Verus proof. Keep a cheap compile-time or
    construction-time witness in the DST as the graduation exit check, and
    delete the runtime oracle assertion only once mutation testing proves the
    type or proof makes it redundant.
    - `stratum`: `L4 Governance`.
    - `origin_task`: `T-DST-GEN-AND-ORACLE-HARDENING` (ratified in `b5c86507`).
    - `enforcement_owner`: `prose/rubric`, `test/proof` (`crates/symbiote-sim`
      DST and Verus), and `cargo xtask dst-mutants` (`active`).
    - `Revisit when:` DST oracles are synthesized automatically from formal
      specs rather than discovered empirically.
