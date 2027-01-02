# Symbiote Engineering Preferences

This file records Dan's **residual prose** engineering preferences for
`symbiote` — rules that still carry human judgment, review rubrics, or
`planned (<TASK-ID>)` gates. Preferences whose enforcement is 100% mechanized
graduate out of this file into their enforcing tool descriptors (`xtask verify`,
`Cargo.toml` workspace lints, `.cargo/clippy.toml` `disallowed-methods`,
`.cargo/deny.toml`, and `rules/ast-grep/primitive-obsession.yml`) to keep fresh
worker context lean.
Run `cargo xtask preferences [--stratum <L4|L3|L2|L1>]` to inspect the complete
prose union (`Deterministic Tools U Residual Prose`) grouped by Work Stratum.
Every residual entry below carries structured provenance (`stratum`,
`origin_task`, `enforcement_owner` with explicit `active` or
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
    permit. Respect the pure-vs-boundary guardrail below: raw OS, filesystem,
    subprocess, or network I/O and external untyped AST inputs (such as
    `syn::Item` or `syn::Attribute`) use fail-closed runtime validation at the
    boundary, while pure domain invariants on validated values retain full
    `verin` and Verus type and proof obligations.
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
      `check_gherkin_no_implementation_leakage`) and `prose/rubric` (write
      `.feature` before code) (`active`).
    - `Revisit when:` behavioral contracts migrate to another executable
      specification format that preserves 100% scenario-to-test binding.
- **Reverse spec-completeness audit:** Apply `sdlc`
    (`references/verification-and-testing.md` §6) during PR review so observable
    boundary distinctions stay captured in `spec/features/*.feature` or
    `spec/GLOSSARY.md` (as applicable) alongside rolling clean-room rebuild
    drills.
    - `stratum`: `L2 Contracts and Data Models`.
    - `origin_task`: `T-SDLC-CLEANROOM-DRILL-WAVE3` (adopted with `sdlc`
      `2026-12-v8`).
    - `enforcement_owner`: `prose/rubric` (`active`).
    - `Revisit when:` semantic spec-completeness or automated clean-room
      rebuild verification can enforce observable boundary coverage
      mechanically.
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
- **Shared constructive and bimodal generators:** Place constructive and
    bimodal `proptest` generators behind each owning crate's `proptest` feature
    surface so crate proptests, RTI, and DST share and continuously strengthen
    the same generators instead of duplicating static test topologies.
    - `stratum`: `L2 Contracts and Data Models`.
    - `origin_task`: `T-DST-GEN-VARIANCE` (ratified in `74305db9`).
    - `enforcement_owner`: `prose/rubric` and `test` (`active`).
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
    - `enforcement_owner`: `cargo xtask coverage --fixed` and
      `cargo xtask coverage --property` (`PROPTEST_RNG_SEED=0`) 100.00% 4-axis
      CI Coverage Gate in `.github/workflows/ci.yml` (`active`), per-suite
      `cargo xtask coverage` modes (`--fixed`, `--property`, `--suite`) paired
      with `xtask verify` (`check_proptest_module_isolation`) (`active`),
      combined-suite `cargo xtask coverage` 100.00% 4-axis gate (`active`),
      per-function `cargo xtask rti` (`active`), and `prose/rubric` (`active`).
    - `Revisit when:` `cargo xtask coverage --fixed` or
      `cargo xtask coverage --property` is extended to non-default feature sets
      (such as `symbiote-atlas/routing`) or replaced by per-function RTI in CI.
- **Shift-left bug-prevention ladder:** When you fix a bug, remediate any
    Stage 2 review finding, design a new boundary, or graduate a recurring
    preference, first apply `surface-hardening`
    (`references/failure-to-rule.md` and `references/proof-migration.md`) and
    `state-space-minimization`, then move guarantees as far left as practical
    along one unified five-rung shift-left ladder
    (`Types/Verin -> Proofs/Verus -> Lints -> Tests -> Prose`, adopted from
    portable `sdlc` `2026-12-v6`):
    1. **Types (`Types/Verin`):** Make impossible states unrepresentable via
       tighter `#[verin::domain]`, `#[verin::closed_set]`, `#[verin::model]`,
       sealed visibility, Rust sum types, and proof-carrying typestate tokens.
       Prefer fixing a bug or Stage 2 finding by tightening the type, closed
       enum, or typestate so the buggy state fails to compile rather than
       layering a defensive runtime `if`-guard onto a loose representation.
       When a tighter representation causes an existing bug to fail
       compilation, land the representation change and the fix together in one
       atomic commit.
    1. **Proofs (`Proofs/Verus`):** Encode universal semantic invariants over
       values, arithmetic, pure helpers, parsers, join algebras, cross-field
       contracts, and state transitions in `verin::verus!` `requires`,
       `ensures`, `#[verifier::type_invariant]`, and lemmas (plus sparing Lean
       at cross-cutting edges). Prefer encoding buggy state invariants in
       Verus so invalid transitions fail verification rather than relying only
       on runtime guards.
    1. **Lints:** Block clean structural, architectural, and API-misuse
       patterns statically across all current and future code using Clippy
       (`disallowed-methods`, workspace lints) and native `syn`
       `xtask verify` ratchets. Structural and API-misuse classes skip Proofs
       and land directly on Types or Lints. Keep lints focused on clean
       syntactic signatures rather than brittle AST re-implementations of
       semantic logic. Use lints to complement runtime tests rather than
       replace them, and retire lints once promoted leftward to Types or
       Proofs.
    1. **Tests:** Verify remaining semantic runtime behavior with fixed
       unit/integration tests, property tests, isolated `cargo xtask rti`
       mutation testing, `cargo xtask gate --level publishable --base HEAD^1`
       `cargo mutants --in-diff` fallback (`docs/verification.md`), and DST,
       and graduate discovered invariants leftward. Stage 2 LLM review focuses
       on design and class elimination while Stage 2 RTI stays coverage-only,
       leaving mechanical test-mutant grinding to Stage 4 per-commit
       `cargo xtask rti --jobs 4 --verbose HEAD` (and the publishable
       `cargo xtask gate --level publishable --base HEAD^1`
       `cargo mutants --in-diff` fallback) once code and proof surfaces
       stabilize.
    1. **Prose:** Record residual preferences, rubrics, skills, and review
       guidance (`spec/PREFERENCES.md`, `skills/*`) that cannot yet be
       mechanized. Prose cannot be mechanized completely at the limit, yet it
       stays on the ladder because it nudges humans and agents in the right
       direction while marking rules that have not yet graduated leftward.
       Adopt every newly ratified good practice immediately at this manual rung
       as if its supporting automation already exists, feeding real dogfood
       friction back into planned tool specifications before coding (§4).

    Apply four operational guardrails across this five-rung ladder:

    - **Pure-vs-boundary guardrail:** Propose `Types/Verin` or `Proofs/Verus`
      only for pure domain invariants, state transitions, parsers, join
      algebras, and cross-field contracts — never demand Verus proofs over raw
      OS, filesystem, subprocess, or network I/O or external untyped AST types
      (such as `syn::Item` or `syn::Attribute`), where `Lints` or `Tests`
      remain the right leftmost prevention rung (with fail-closed runtime
      guards placed in the structural fix, while pure invariants on validated
      return values keep full `verin`/Verus obligations).
    - **Provenance triage (`diff-introduced` vs. `inherited`):** Stage 2
      reviewers tag every finding with provenance (`diff-introduced` or
      `inherited`) and never propose a defensive runtime `if`-patch when a
      `verin` type, Rust sum type or typestate token, or `verin::verus!` proof
      can eliminate the class without regressions. Fixers triage `inherited`
      findings strictly under §4 (Bug vs. Missing Feature): promote cleanly
      in-PR, defer with a tracked `plan.yaml` task ID (`T-BUG-*` strictly when
      an existing contract is violated, or an authorized hardening,
      refactoring, or docs task ID otherwise), or route unproposed feature
      ideas to Dan in `Outputs` §5 without blocking `VERDICT: CLEAN`. Carry
      each deferred `inherited` finding's disposition (tracked `plan.yaml` task
      ID or `Outputs` §5 reference, plus out-of-scope rationale) into
      subsequent sweeps, suppressing it only while the current diff leaves it
      out of scope.
    - **Burden of proof on rightward rungs (Ladder Decision):** Every bug fix
      and Stage 2 remediation handoff records a one-line **Ladder Decision**
      per finding class stating whether the fix shifted left (or stayed at its
      original rung), the chosen rung, why `Types/Proofs` cannot eliminate the
      class without regressions (or citing the pure-vs-boundary or
      structural-lint exemption) whenever choosing a rightward rung, and why
      any retained runtime guard remains necessary regardless of chosen rung.
    - **Second-Patch Leftward Jump:** If a Stage 2 review round reports a
      second defect in the same state machine, parser, or guard patched in an
      earlier round, adding another local `if`-branch is forbidden. Compare
      against the prior Ladder Decision and move strictly leftward to a
      stronger applicable rung permitted by the pure-vs-boundary guardrail (for
      pure surfaces: closed sum type, `#[verin::model]`, typestate token, or
      `verin::verus!` proof, and for boundary surfaces: extract pure decisions
      into a typed core to reach `Types/Verin` or `Proofs/Verus`, or promote to
      `Lints` when statically checkable). Escalate to the operator if no
      strictly stronger applicable rung exists (such as a same-rung `Tests`
      repair) or if shifting left risks regressions.
    - `stratum`: `L2 Contracts and Data Models`.
    - `origin_task`: `T-SDLC-FIVE-RUNG-SHIFT-LEFT-LADDER` (refining
      `T-SDLC-BUG-SHIFT-LEFT-LADDER`, folding
      `T-BUG-BUDGET-STATUS-AND-FLOOD`, and expanded to every Stage 2 review
      finding in `T-SDLC-SURFACE-HARDEN-REVIEW-FEEDBACK`).
    - `enforcement_owner`: `prose/rubric` (`skills/symbiote-sdlc/SKILL.md`,
      `skills/symbiote-sdlc/references/workflow-nets.md`,
      `skills/symbiote-sdlc/references/recursive-ratchet.md`, and
      `skills/symbiote-sdlc/references/gates.md`) (`active`).
    - `Revisit when:` domain types, Verus proofs, and deterministic lints
      exhaustively prevent in-repo bug classes and remaining defects occur
      strictly at external I/O boundaries.
- **2-commit characterization-to-fix history and hybrid check:** Structure the
    final normalized history of every bug fix as two atomic commits with a
    mechanical pre-fix failure witness and explicit genealogy (landing any
    `.feature` or glossary updates with or ahead of the pair as atomic commits,
    following `skills/symbiote-sdlc/references/workflow-nets.md` §3):
    1. **Commit 1 (Characterization):** Add passing characterization test(s) in
       their final locations pinning exact pre-fix behavior `A` so Commit 1
       passes all gates on pre-fix code.
    1. **Commit 2 (Fix):** Apply the fix along the leftmost practical
       prevention rung and flip Commit 1's assertions from `A` to `B` in the
       same diff (an explicit exception to `atomic-changes` minimum-churn
       rules, limited strictly to those assertions).
    1. **Mechanical hybrid check (`old_code + new_test => FAIL`):** Overlay
       Commit 2's flipped test file(s) onto Commit 1's pre-fix production code
       in an ephemeral Copy-on-Write worktree and prove the flipped tests fail
       on the expected `A` versus `B` mismatch (`cargo nextest` exit `100`, or
       a verified compile-time or Verus diagnostic witness when Commit 2
       narrows a `Types/Verin` or `Proofs/Verus` boundary).
    1. **Genealogy over ancient merge rails:** Record introducing commit SHA(s)
       in the fix commit message and `plan.yaml` completion evidence rather
       than constructing merge commits back to an old introducing revision.
    - `stratum`: `L2 Contracts and Data Models`.
    - `origin_task`: `T-SDLC-CHARACTERIZATION-AND-EXTERNALIZED-PR-FLOW`.
    - `enforcement_owner`: `prose/rubric` (`skills/symbiote-sdlc/SKILL.md`,
      `skills/symbiote-sdlc/references/workflow-nets.md`,
      `skills/symbiote-sdlc/references/gates.md`, and
      `skills/symbiote-sdlc/references/dst-hunt-loop.md`) (`active`).
    - `Revisit when:` an automated `cargo xtask` gate runs the ephemeral
      Copy-on-Write `old_code + new_test => FAIL` hybrid check and validates
      introducing-commit SHA genealogy for bug-fix PRs mechanically.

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

## 3. Code Quality and Tooling

- **Mirror `vs-next` repo baseline:** Use `cargo xtask` router, `mado`
    Markdown linting, strict Clippy (`all`, `pedantic`, no `unwrap`/`expect`/
    `panic`/`todo`/`unimplemented`/`unreachable`), and tiered verification.
    - `stratum`: `L3 Architecture and Boundaries`.
    - `origin_task`: `T-PETRI` (ratified in `20f0b849`, enforced in `f132ec9d`).
    - `enforcement_owner`: `clippy`, `cargo xtask docs`, and `cargo xtask ci`
      (`active`).
    - `Revisit when:` Symbiote intentionally diverges from `vs-next` repo
      conventions and ratifies a standalone baseline.
- **Automate preferences via native Rust enforcement (`dylint` retired;
    `ast-grep` exploratory only):** Candidate custom rules observed during
    execution are logged in task handoffs and promoted into permanent native
    enforcement: Rust types/visibility/`verin`-Verus first, then built-in
    Clippy lints (including `clippy.toml` `disallowed-methods` /
    `disallowed-types` for type-resolved bans), then `cargo xtask verify`
    (`syn` AST, manifest, and documentation ratchets). Treat `ast-grep`
    strictly as a quick one-off exploratory probe to verify a matching pattern
    exists in the codebase before investing effort in writing permanent native
    Rust (`syn`) code — not as a permanent enforcement endpoint. `dylint`
    remains retired (ratified in
    `T-REFACTOR-XTASK-VISIBILITY-AND-COMPACTION` and reaffirmed in
    `T-Q-REOPEN-DYLINT-FOR-TYPED-AUTOLINTS`) because custom `rustc_private`
    dynamic-library lints add nightly ABI pinning and cross-platform build
    overhead that stable Clippy and `xtask verify` avoid.
    - `stratum`: `L4 Governance`.
    - `origin_task`: `T-Q-ATLAS-ROUTING-ADAPTER-SEAM-AND-PRODUCER-PROVENANCE`
      (ratified in `20f0b849`; `dylint` formally retired in
      `T-REFACTOR-XTASK-VISIBILITY-AND-COMPACTION`; retirement reaffirmed and
      `ast-grep` scoped to exploratory probes in
      `T-Q-REOPEN-DYLINT-FOR-TYPED-AUTOLINTS`).
    - `enforcement_owner`: `clippy`, `xtask verify`, and `prose/rubric`
      (`active`); `ast-grep` (`xtask primitive-audit`, exploratory probe only).
    - `Revisit when:` recurring workspace-wide regressions genuinely require
      custom `rustc` HIR/type-checker passes or `MachineApplicable` autofixes
      that Rust types, built-in Clippy (`clippy.toml`), and `xtask verify`
      cannot enforce cleanly.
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
    - `Revisit when:` a built-in Clippy lint or `xtask verify` check
      mechanically bans fallible `Result` fallback swallowing across the entire
      workspace.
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
      `crates/symbiote-plan/src/parser.rs` or an `xtask verify` check
      mechanically flags multi-branch hand-rolled string scanners in `xtask`.
- **Install CLI binary as `sym` (with `symbiote` alias):** Expose `sym` as the
    primary CLI executable (`default-run = "sym"`, `[[bin]] name = "sym"`,
    `#[command(name = "sym")]`, and all docs/READMEs) while also installing
    `symbiote` (`[[bin]] name = "symbiote"`) as an alias from the same
    `apps/symbiote` package.
    - `stratum`: `L3 Architecture and Boundaries`.
    - `origin_task`: `T-APP` (ratified in `39161d02`, alias added in
      `6ba08e88`).
    - `enforcement_owner`: `test` (`apps/symbiote` manifest and `@APP` CLI
      tests) (`active`).
    - `Revisit when:` the `symbiote` alias is retired after deprecation or
      package distribution renames the primary executable.
- **Black-box unit and property tests (public-API-only imports):** Write unit
    and property tests under `crates/*/tests/{unit,property}/` and
    `apps/*/tests/{unit,property}/` strictly against each crate's public API
    (`use <crate_name>::...;`, using
    `#[cfg(test)] extern crate self as <crate_name>;` in `src/lib.rs` while
    `#[path]` test mounts remain active on legacy packages). Exercise and
    mutation-kill `pub(crate)` helpers through public APIs rather than
    importing private internals via escaping `super::`, `crate::`, or
    `<crate_name>::<private_item>`. Ten workspace crates (`symbiote-petri`,
    `symbiote-event-log`, `symbiote-context`, `symbiote-atlas`,
    `symbiote-kernel`, `symbiote-scheduler`, `symbiote-babl`, `symbiote-plan`,
    `symbiote-provider-contract`, and `symbiote-babl-runner`) already run
    standalone external `[[test]]` binaries with zero allowlist entries.
    Remaining legacy white-box test files in `symbiote-runtime`,
    `symbiote-adapter-cli`, `symbiote-adapter-llm`, `symbiote-sim`, and
    `apps/symbiote` live in the finite shrinking allowlist
    `BLACKBOX_UNIT_PROP_IMPORT_ALLOWLIST` until
    `planned (T-REFACTOR-EXTERNAL-BLACKBOX-RTI-TESTS)` completes migration off
    `#[path]` mounts.
    - `stratum`: `L1 Concrete Execution and Triage`.
    - `origin_task`: `T-VERIFY-BLACKBOX-UNIT-PROP-IMPORTS`.
    - `enforcement_owner`: `xtask verify` (`check_blackbox_unit_prop_imports`)
      (`active`), `prose/rubric` (`active`), and external `[[test]]`
      migration (`planned (T-REFACTOR-EXTERNAL-BLACKBOX-RTI-TESTS)`).
    - `Revisit when:` `T-REFACTOR-EXTERNAL-BLACKBOX-RTI-TESTS` migrates the
      remaining five workspace packages (`symbiote-runtime`,
      `symbiote-adapter-cli`, `symbiote-adapter-llm`, `symbiote-sim`, and
      `apps/symbiote`) off `#[path]` mounts to standalone external `[[test]]`
      binaries and retires `BLACKBOX_UNIT_PROP_IMPORT_ALLOWLIST`.

## 4. Planning and Task Prioritization

- **Strict bug vs. missing feature scope:** Enforce a strict boundary between
    bugs and missing features so bug hunting, reviews, and dogfooding never
    expand scope silently:
    1. **Bug vs. Missing Feature:** A **bug** (`T-BUG-*` / `Fix`, Tier 1 or
       Tier 4) is an **existing** feature that fails to work as intended
       (against a living `.feature` spec, formal invariant, documented
       contract, or ratified intent). If a capability was never proposed or
       promised, its absence is **not** a bug — never file it as `T-BUG-*` or
       let it jump ahead of real defects and hardening.
    1. **Declarative Petri-net identity and deliberate minimalism
       (anti-stereotype rule):** Symbiote is **not** a conventional imperative
       tool-call / next-LLM-call loop harness. It intentionally targets the
       **minimum** primitive set needed to execute declarative **Petri-net**
       workflows cleanly — staying simpler by design than conventional
       harnesses so we can do more with a simpler architecture (plan further
       ahead, bake mandatory verification gates, retries, and process steps
       into the net rather than leaving them to model discretion, and verify
       them rigorously). Never classify a difference from imperative-harness
       stereotypes as a Symbiote bug; real defects inside existing worker
       adapters or runners (`agy`/`codex` adapters) remain bugs only when they
       violate an existing Symbiote contract.
    1. **Current-featureset-first and concrete-use-case gate (no speculative
       features):** When an end-to-end process hits a gap, work hard to make it
       succeed cleanly with the **current featureset** first (existing flags,
       workflow composition, or fixing a real defect in an existing feature).
       Never add a feature speculatively — wait until a concrete use case
       blocks intended work, then classify it honestly as a Tier 6 `Add`
       proposal aligned with Dan's explicit intent before adding or
       implementing it.
    - `stratum`: `L4 Governance`.
    - `origin_task`: `T-SDLC-STRICT-BUG-VS-FEATURE-SCOPE`.
    - `enforcement_owner`: `prose/rubric` (`skills/symbiote-sdlc/SKILL.md`,
      `skills/symbiote-sdlc/references/dst-hunt-loop.md` §4,
      `skills/symbiote-sdlc/references/gates.md` §9, and
      `skills/symbiote-sdlc/references/recursive-ratchet.md` §4) (`active`).
    - `Revisit when:` automated plan-triage checks validate that every
      `T-BUG-*` entry links to an existing `@TAG` scenario, invariant, or
      ratified contract and reject unproposed feature scope automatically.
- **Four-signal defect-convergence tracking:** Compose portable `sdlc`
    (`2026-12-v14`, `references/recursive-improvement.md` §1) with Symbiote's
    local bindings so quality converges honestly instead of hiding failures:
    1. **Frequency trending down (feature throttling):** Track newly discovered
       confirmed bugs. Whenever bug discovery accelerates, de-emphasize Tier 6
       new features and focus on debugging and stabilizing existing features
       without expanding scope until discovery stabilizes and falls.
    1. **Severity (`S0`–`S3`) trending down:** Record
       `Severity: S0|S1|S2|S3` (using the portable `sdlc` `2026-12-v14` scale)
       in every new `T-BUG-*` description in `plan.yaml`.
    1. **Catch stage and fix stage trending left:** Track stages along
       `post_merge` → `ci` → `pr_review` → `pre_push` → `pre_commit` →
       `compile_or_proof` (`compile_or_proof` applies to `caught_at` only;
       leftmost `fixed_at` is `pre_commit`). Record **every** confirmed defect
       caught during a session (including pre-merge catches that never enter
       `plan.yaml`) in `Outputs` §5 with `severity`, `caught_at`, `fixed_at`
       (or `open (<T-BUG-ID>)` when deferred), and `shift_left_candidate`. When
       filing a `T-BUG-*` entry in `plan.yaml`, record `Severity`, `caught_at`,
       and `shift_left_candidate`; record `fixed_at` in its completion evidence
       at closure. Use these fields during every session to bias toward fewer,
       lower-severity, earlier-caught bugs while keeping telemetry structured
       for future database ingestion.
    1. **Verified check strength trending up:** Keep unit, property, and DST
       coverage non-decreasing (100.00% 4-axis `--fixed` and seed-0
       `--property` floors) and verify check strength with planted-defect
       canaries and negative controls (`cargo xtask dst-canary` plus `xtask`
       negative-control coverage and lint rejection tests).
    - `stratum`: `L4 Governance`.
    - `origin_task`: `T-SDLC-DEFECT-CONVERGENCE-SIGNALS`.
    - `enforcement_owner`: `prose/rubric` (`skills/symbiote-sdlc/SKILL.md`,
      `skills/symbiote-sdlc/references/recursive-ratchet.md`,
      `skills/symbiote-sdlc/references/dst-hunt-loop.md` §4) and
      `cargo xtask dst-canary` plus `xtask` negative-control coverage and lint
      tests (`active`).
    - `Revisit when:` Symbiote persists structured defect-convergence telemetry
      in a database and mechanically enforces `Severity: S0|S1|S2|S3` and
      shift-left trend checks in `cargo xtask verify`.
- **Weakness ledger (fault-witness burn-down queue) and parallel fast-canary:**
    Compose portable `sdlc` (`2026-12-v15`,
    `references/recursive-improvement.md` §1) so every discovered bug or CI
    failure immediately enters an executable **weakness ledger** that is burned
    down continuously:
    1. **Immediate executable witness:** Capture the smallest fast witness ASAP
       in any of the five shapes: characterization witness (until backfilled
       into unit/property/integration coverage), should-fail-but-passes /
       expected-failure contract (such as
       `core_helper_ensures_manifest_lists_every_exported_helper`),
       should-pass-but-fails regression witness, lint or forbidden-match check,
       or deterministic timing/interleaving witness capturing a currently
       possible bad schedule until types and Verus proofs make it impossible.
    1. **Temporal locality and parallel fast-fail execution:** What failed
       before is most likely to fail again. Run zero-build or sub-10s
       witnesses (lints, forbidden matches, `cargo xtask verify` checks) in
       `Fast Preflight Gate` and local foundation checks before heavy jobs
       start, and execute compiled fault-witness tests early or in parallel
       alongside longer CI/coverage jobs wired to `Fail-Fast Cancel` so
       recurring failures abort slow builds in seconds without losing fan-out
       on green runs.
    1. **Strict automated-prevention retirement rule:** Never delete an active
       weakness-ledger witness merely because a one-off patch turned it green.
       Retire a ledger entry only when an automated mechanism prevents the
       entire failure class (`verin` types + `verin::verus!` proofs making the
       state or timing unrepresentable, or a permanent Clippy, `xtask verify`,
       or full-suite invariant).
    - `stratum`: `L4 Governance`.
    - `origin_task`: `T-SDLC-WEAKNESS-LEDGER-FAST-CANARY`.
    - `enforcement_owner`: `prose/rubric` (`skills/symbiote-sdlc/SKILL.md`,
      `skills/symbiote-sdlc/references/gates.md`,
      `skills/symbiote-sdlc/references/recursive-ratchet.md`) and
      `.github/workflows/ci.yml` (`Fast Preflight Gate`, `Fail-Fast Cancel`)
      (`active`).
    - `Revisit when:` `.github/workflows/ci.yml` adds a dedicated parallel
      Fast-Canary workflow job and `cargo xtask verify` enforces a
      machine-indexed weakness-ledger registry directly.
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
    1. **Zero redundant merges, single target-base merge at `HEAD`, and
       speculative merge queue:** When integrating `feature_head` into target
       `base_ref` at `base_oid = origin/<base>`, if `base_oid` is already an
       ancestor of `feature_head` (`base_ref` did not move), fast-forward
       `base_ref` directly to `feature_head` with no merge commit, and fail
       closed if `HEAD` or any commit in the range is a redundant merge whose
       parents are already ancestor-comparable. If `base_ref` and
       `feature_head` diverged, keep at most **one** target-integration merge
       commit at `HEAD` with exact parent order `[base_oid, feature_head]`
       (`parent_1 == base_oid`, `parent_2 == feature_head`, neither an
       ancestor of the other, never GitHub UI merge commits and never reversed
       target-base foxtrot merges). If `origin/<base>` moves while CI runs,
       reset the integration branch to the new `base_oid` and re-merge the
       original `feature_head` rather than accumulating a merge-on-merge
       staircase at `HEAD`. Merges pulling **other branches** (prerequisite or
       sibling branches) into the feature branch remain valid DAG joins and do
       not count as repeated target-base merges. When `PR1` already has
       `Q1 = [origin/<base>, F1]` queued for CI, `PR2` may queue a single
       speculative `HEAD` merge `Q2 = [Q1, F2]` so both build in parallel,
       blocking fast-forward merge of `PR2` until `origin/<base> == Q1` (then
       landing with zero rebuild on the happy path, or dropping `Q2` and
       re-merging `F2` onto the surviving base if `PR1` is evicted).
    1. **Permitted rebasing on unmerged PR branches:** Permit rebasing an
       unmerged PR branch (1) locally in Stage 3 (with Stage 4 publication as
       the sole authority for pushing rewritten history via a single pinned
       `--force-with-lease` push once Stage 4 passes) to fold a CI fix directly
       into the commit that caused it (reproduce, find the owning commit, fix
       it there, rebase the later commits and dependent unmerged branches,
       re-verify, and repeat until green — never add fix-up commits on top of a
       failing commit from Stage 3 onward, while Stage 2 Draft convergence
       stays append-only until Stage 3), (2) to reduce overall diff size, or
       (3) to rewrite unshared local `[WIP]` checkpoints or Stage 2 Draft-PR
       follow-up commits into clean atomic commits in Stage 3.
    1. **Green feature head and ancestor-gated CI:** Run gates on branch `HEAD`
       on push. The feature head shows that the feature works by itself, and
       the merge commit shows that it works with the new base. Both must pass
       every required check before a merge, and they are the same commit if the
       base did not move. Push the merge commit only after the feature head
       passed. During Stage 2 on a Draft PR (below), append-only follow-up
       commits and `gh run cancel` are permitted to preserve inline review
       thread anchors because Stage 3 rewrites those intermediate commits
       locally (verifying that no retained commit in the entire normalized
       `base..HEAD` keeps a failed, cancelled, or still-running CI run, waiting
       for any running check on a retained commit to pass or rewriting it out)
       and the single pinned
       `--force-with-lease="refs/heads/<branch>:<PINNED_DRAFT_SHA>"` push after
       Stage 4 verification removes cancelled or failed Stage 2 SHAs from
       `base..HEAD` before `gh pr ready`. From Stage 3 onward, push no new
       commits onto a failing or running build: wait for it, or replace its
       commit by a rebase, since `.github/workflows/ci.yml` cancels the older
       run of a pull request via `cancel-in-progress`. A failed, cancelled, or
       still-running build on `origin/<base>` or on any retained commit in
       `base..HEAD` blocks merging, also if a later commit passed the same
       check. Repeat the run once no other run of the pull request is active,
       since a rerun cancels it, or leave a commit that is not on
       `origin/<base>` yet out by a rebase. A commit in the middle that was
       never pushed as `HEAD` has no run and needs none.
    - `stratum`: `L4 Governance`.
    - `origin_task`: `T-SDLC-PARALLEL-MERGE-AND-FAULT-ASSERTION` (expanded in
      `T-SDLC-DAG-MERGE-TOPOLOGY-AND-ANCESTOR-CI` and reconciled with Stage 2
      Draft-PR convergence in
      `T-SDLC-CHARACTERIZATION-AND-EXTERNALIZED-PR-FLOW`).
    - `enforcement_owner`: `cargo xtask pr merge` (fail-closed topology,
      parent-order, ancestor-build, unresolved-review-thread, and
      unchanged-base verification) and
      `prose/rubric` (`skills/symbiote-sdlc/SKILL.md`,
      `skills/symbiote-sdlc/references/gates.md`) (`active`).
    - `Revisit when:` `dag-chart` integration tooling enforces minimal-DAG
      merge ancestry and ancestor-gated CI across all branches natively.
- **Externalized Draft-PR, CI-first, and inline `gh-review` flow:** Run Stage 2
    cross-model convergence in the open on a Draft pull request so Linux CI and
    cross-model review execute in parallel while keeping review decisions
    auditable. Follow
    [`skills/symbiote-sdlc/references/workflow-nets.md`](../skills/symbiote-sdlc/references/workflow-nets.md)
    §§ 2–3 for the full lifecycle (including `COMMENT` fallback on
    self-authored PRs, local-only Stage 2 re-entry, thread closure rules,
    Stage 3 normalization, and post-Stage-4 pinned lease pushes),
    [`.github/pull_request_template.md`](../.github/pull_request_template.md)
    for PR structure, and
    [`.github/CONTRIBUTING.md`](../.github/CONTRIBUTING.md) for narrative style,
    commit messages, inline prefixes, and `Round N` summaries. Push only
    commits passing `cargo xtask commit-msg --candidate <base>..HEAD` (no
    Draft-PR exemption in CI), cancel superseded CI runs manually via
    `gh run cancel` on local blockers (automated cancellation
    `planned (T-XTASK-CI-CANCEL-LOCAL-FAILURE)`), resolve all required review
    threads before marking Ready (`required_review_thread_resolution: true`),
    and land via `cargo xtask pr merge` (opening and updating PRs via
    `cargo xtask pr create` and `cargo xtask pr edit`).
    - `stratum`: `L4 Governance`.
    - `origin_task`: `T-SDLC-CHARACTERIZATION-AND-EXTERNALIZED-PR-FLOW`.
    - `enforcement_owner`: `cargo xtask pr <create|edit|merge>` (template
      rendering, conventional titles, branch naming, candidate commit
      admission, hygiene checks, and zero-unresolved-thread merge guard),
      `prose/rubric` (`skills/symbiote-sdlc/SKILL.md`,
      `skills/symbiote-sdlc/references/workflow-nets.md`,
      `skills/symbiote-sdlc/references/recursive-ratchet.md`, and
      `skills/symbiote-sdlc/references/gates.md`), and GitHub ruleset
      `required_review_thread_resolution: true` (`active`), with local CI
      cancellation `planned (T-XTASK-CI-CANCEL-LOCAL-FAILURE)`.
    - `Revisit when:` `T-XTASK-CI-CANCEL-LOCAL-FAILURE` and dedicated agent
      GitHub accounts mechanically enforce local-blocker CI cancellation and
      distinct reviewer identities.
- **Adopt proven practices immediately ("as-if" tool rule):** Practice every
    newly identified, ratified good practice immediately at the `Prose`
    (manual) rung as if its supporting automation already exists rather than
    waiting for tools to be built (for example, manual `gh run cancel` ahead of
    `planned (T-XTASK-CI-CANCEL-LOCAL-FAILURE)`). Product workers record
    concrete dogfood friction in `Outputs` §5 (keeping product PRs strictly
    separate from SDLC and spec edits), and the planner or a dedicated
    `plan.yaml` commit folds that friction into each planned tool's
    specification before coding.
    - `stratum`: `L4 Governance`.
    - `origin_task`: `T-SDLC-CHARACTERIZATION-AND-EXTERNALIZED-PR-FLOW`.
    - `enforcement_owner`: `prose/rubric` (`skills/symbiote-sdlc/SKILL.md` and
      `skills/symbiote-sdlc/references/recursive-ratchet.md`) (`active`).
    - `Revisit when:` every SDLC workflow transition is encoded directly as an
      executable `sym` Petri-net workflow and no manual bootstrap rung remains.
- **Keep Markdown docs free of defensive shell scripts:** Restrict Markdown
    documentation (`skills/`, `spec/`, `docs/`) to crisp policy contracts and
    short command illustrations without multi-line defensive bash or zsh
    scripts, control-flow loops, or shell portability workarounds. Encode
    defensive workflow checks and automation in tested Rust under `xtask`
    (`cargo xtask pr <create|edit|merge>` active, local CI cancellation
    `planned (T-XTASK-CI-CANCEL-LOCAL-FAILURE)`).
    - `stratum`: `L4 Governance`.
    - `origin_task`: `T-SDLC-CHARACTERIZATION-AND-EXTERNALIZED-PR-FLOW`.
    - `enforcement_owner`: `prose/rubric`
      (`skills/symbiote-sdlc/references/workflow-nets.md` and
      `skills/symbiote-sdlc/references/recursive-ratchet.md`) (`active`).
    - `Revisit when:` `cargo xtask docs` or `cargo xtask verify` mechanically
      flags multi-line control-flow shell blocks in checked-in Markdown docs.
- **Coherent section or topic grain for Markdown doc commits:** Organize
    Markdown and documentation PRs at coherent section or topic grain
    (typically 3–8 atomic commits grouped by distinct rule, contract, or topic)
    rather than over-splitting into single-sentence micro-commits.
    - `stratum`: `L4 Governance`.
    - `origin_task`: `T-SDLC-CHARACTERIZATION-AND-EXTERNALIZED-PR-FLOW`.
    - `enforcement_owner`: `prose/rubric`
      (`skills/symbiote-sdlc/references/workflow-nets.md` §3 `LENS-HISTORY`)
      (`active`).
    - `Revisit when:` an automated history linter validates documentation commit
      coherence alongside `cargo xtask commit-msg`.
- **DST-to-invariant graduation loop:** Use the DST as an invariant discovery
    engine, not only as a gate. When a DST oracle holds across thousands of
    seeds and captures a durable system law, promote that invariant upward into
    a Rust type, typestate, or Verus proof. Keep a cheap compile-time or
    construction-time witness in the DST as the graduation exit check, and
    delete the runtime oracle assertion only once mutation testing proves the
    type or proof makes it redundant.
    - `stratum`: `L4 Governance`.
    - `origin_task`: `T-DST-GEN-AND-ORACLE-HARDENING` (ratified in `b5c86507`).
    - `enforcement_owner`: `prose/rubric`, `test`, `proof`
      (`crates/symbiote-sim` DST and Verus), and `cargo xtask dst-mutants`
      (`active`).
    - `Revisit when:` DST oracles are synthesized automatically from formal
      specs rather than discovered empirically.
- **Current-state documentation (`now`-only docs; Git holds history):**
    Compose portable `sdlc` §7 (*Current-state documentation*). Every checked-in
    prose or specification document on `main` (such as `README.md`, `AGENTS.md`,
    `docs/architecture.md`, `docs/verification.md`, `spec/GLOSSARY.md`,
    `spec/PREFERENCES.md`, `spec/features/*.feature`, `skills/*`) must describe
    only current `main` (short planned-task provenance tags pointing to
    `plan.yaml` stay valid, without duplicating future-phase roadmaps in prose).
    Track planned work exclusively in `plan.yaml`. Never add ADR directories
    (`docs/adr/*`) or dated historical snapshots on `main` — Git history and
    `plan.yaml` decision records preserve evolution — and delete legacy resolved
    audits or upstream-request logs (along with any `doc_refs`
    historical-snapshot allowlist) once superseded by live code or mechanical
    checks. Keep `docs/plan-archive.yaml` strictly as a machine-validated
    `commit-msg`/`plan_provenance` task-ID manifest, not narrative prose.
    Enforce `now`-only prose through PR review and allowlist deletion rather
    than brittle regex linters on prose dates or verb tense.
    - `stratum`: `L4 Governance`.
    - `origin_task`: `T-SDLC-CURRENT-STATE-DOCS`.
    - `enforcement_owner`: `prose/rubric` (`skills/symbiote-sdlc/SKILL.md`,
      `skills/symbiote-sdlc/references/recursive-ratchet.md`) and `xtask verify`
      (`check_doc_repo_path_references` for live repo-path links) (`active`).
    - `Revisit when:` Symbiote ships versioned external releases requiring
      `CHANGELOG.md` or Dan ratifies an isolated archive directory outside
      active working context.
