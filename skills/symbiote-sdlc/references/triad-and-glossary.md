# Lockstep Triad and Glossary Rules

This reference defines how **Glossary + Gherkin (STE)**, **`verin` + Verus
(with sparing Lean at cross-cutting edges)**, and **Rust** work together
without bogging down design exploration.

## 1. Why three surfaces `[L2]`

Each surface exposes failure classes the other two miss:

- **Gherkin in Simplified Technical English (STE)** — human-readable behavioral
  contract and concrete scenarios (`Given / When / Then`). Catches intent drift,
  vague terminology, and missing observable rejections.
- **`verin` + Verus (+ sparing Lean at edges)** — universal invariants and
  impossibility laws across all inputs and transition sequences. Use `verin`
  refinement types and inline Verus proofs as the primary formal surface, and
  reserve sparing Lean for subtle cross-cutting edge laws that outgrow local
  Verus proofs.
- **Rust (types + docstrings + tests)** — executable reality, parsing,
  ownership, operational errors, and I/O boundaries. Catches unrealizable
  abstractions and omitted real-world error cases.

## 2. Tiering by maturity and boundary (avoiding the triple-maintenance tax) `[L2]`

Apply rigor proportionate to criticality and maturity (`daas`):

| Surface | `provisional` (spike / exploration) | `publishable` (retained component) |
| --- | --- | --- |
| `spec/GLOSSARY.md` | Use existing terms. Flag new candidate terms. | Define every new domain term. Use zero silent synonyms within scope. |
| Gherkin `.feature` | Optional for throwaway spikes. Write first once a public boundary forms. | Written first at every component/public behavioral boundary, iterated with code, and bound 100% by `@TAG` to executable tests. |
| `verin` + Verus (+ sparing Lean) | Use `verin` domain types early. Note candidate formal laws. | Inline `verin` + Verus proofs for core state machines, admission laws, and bounds. Add sparing Lean only for cross-cutting edge laws that outgrow Verus. |
| Rust + STE docstrings | Strong types encouraged early. Run fast local checks. | Full `data-modelling` types, STE docstrings on public items, tests, 100% 4-axis coverage, and diff-scoped RTI bar. |

### Discovery Mode lane (`provisional` -> Extract -> Clean-Room Regenerate)

When requirements, API ergonomics, or subsystem boundaries are still unclear,
use **Discovery Mode** instead of paying the full `publishable` lockstep cost
on speculative code or letting spike shortcuts harden into `main`:

1. **Explore (`provisional` spike):** Work in a dedicated disposable worktree
   and branch (`maturity: provisional`). Skip full Gherkin coverage, exhaustive
   Verus proofs, 100% coverage, and RTI while prototyping interfaces, measuring
   behavior, and exposing hidden edge cases. Never merge a `provisional` spike
   branch directly into `main` as `publishable` code.
1. **Extract (contracts, invariants, and tests):** Once the design settles,
   distill only the proven behavioral discoveries into durable artifacts:
    - Approved domain terms and scope entries for `spec/GLOSSARY.md`.
    - Observable boundary `Given / When / Then` scenarios in
      `spec/features/*.feature` (zero Rust symbol leakage).
    - Core domain bounds, state-space invariants, and candidate `verin`/Verus
      laws.
    - Independent contract and edge-case test vectors discovered during the
      spike.
1. **Clean-Room Regenerate (`publishable`):** Start a fresh `publishable` task
   branch from the target base branch and implement cleanly from the extracted
   glossary, Gherkin specs, formal laws, and tests. Discard or archive the
   exploratory spike branch without carrying forward ad-hoc scaffolding,
   weakened types, or skipped-gate debt.

Exit criteria before closing Discovery Mode: every extracted contract term,
scenario, invariant, and open decision is captured in `plan.yaml` or durable
specs, and no `provisional` spike commits enter `publishable` history.

Rules:

- Never write per-private-helper Gherkin files. Keep Gherkin at component and
  public behavioral boundaries. Use STE Rust docstrings for type- and
  function-level contracts.
- **Keep Gherkin steps contract-level (zero symbol leakage):** express
  `Given / When / Then` steps strictly in terms of observable boundary inputs,
  transitions, and outputs using approved glossary nouns. Never write Rust
  `Type::path` symbols, internal snake_case helper names, or test-double names
  (`Fake*`, `InMemory*`, `Scripted*`, `Deterministic*`) in `.feature` step
  lines; place Rust code bindings in the executable test doc comment next to
  its `@TAG`.
- **Version persisted and CLI output contracts explicitly:** every persisted
  on-disk session file (`event_log.jsonl`, `contexts.jsonl`,
  `plan_bindings.json`, and future session files) and machine-readable CLI
  output (`sym status --json`, `run-plan` NDJSON, and other JSON subcommand
  outputs) must carry an explicit
  `format_version` discriminator plus checked-in golden compatibility fixtures
  under `tests/`. Never infer legacy formats solely from omitted
  `#[serde(default)]` fields. Per-request JSON Schema-negotiated provider wire
  DTOs (such as `ProviderResponseDto`) are explicitly exempt because their
  schema is negotiated per request.
- Never mirror every Rust function in Lean. Keep day-to-day invariants in
  `verin` and Verus proofs close to the code, and add sparing Lean only when a
  cross-cutting law genuinely outgrows local Verus proofs.
- Confine raw primitives to outer system boundaries (ingress/egress wire DTOs,
  CLI parsing, and syscall or FFI arguments and returns). Parse valid inputs
  immediately at the boundary into constrained `verin` or smart-constructor
  domain types and carry those typed witnesses throughout the inner system
  without unwrapping back to raw primitives until egress. Audit via
  `cargo xtask primitive-audit` (report-only by default, with `--strict` as an
  opt-in burn-down mode).
- Enforce **Verus constraint completeness** via `state-space-minimization` and
  `state-space-minimization-formal` (pre-context during authoring and
  post-context during trailing audits):
    1. Prefer constructive encodings (`S(A) = C(A)`, `I_repr(A) = ∅`) when
       feasible, including `NonZero*` inner types (`NonZeroU16`, `NonZeroU64`,
       etc.) on any integer `#[verin::domain]` that excludes `0`. Whenever a
       predicative smart constructor `b` constrains inner values beyond the raw
       field types (`R(b) ⊆ C(A) ⊊ S(A)`), always declare a matching
       `#[verifier::type_invariant]` so Verus carries `C(A)` into every
       consumer without repeating `requires`.
    1. Always specify `requires` when a function's accepted input domain `D(f)`
       is stricter than its Rust parameter type (`D(f) ⊊ C(Param)`), and always
       specify `ensures` when its promised output range `R(f)`
       (`G(f) = K(f) \ R(f) ≠ ∅`) or its input-to-output relation (including
       pure queries and boolean predicates such as `is_success` or
       `is_timeout`) is stricter than an unconstrained return value. Omit
       redundant clauses when the contract equals the type (or its
       `#[verifier::type_invariant]`). If the same `requires` repeats across
       callers or `G(f)` stays wide, tighten the parameter or return type with
       `verin`.
    1. For accessors and unwrappers (`as_u16()`, `get()`, `as_inner()`,
       `into_inner()`, `as_str()`, `to_string()`, etc.): Verus verifies `exec`
       functions modularly and never inherits callee `ensures` through thin
       wrappers. When returning a constrained type that has its own
       `#[verifier::type_invariant]`, Verus carries that invariant
       automatically, so omit redundant `ensures` restating it. When projecting
       to a primitive or wider return type (`u64`, `&str`, `String`, etc.),
       Verus erases `Self`'s `#[verifier::type_invariant]` (`Erases`). Prefer
       calling `#[verin::domain]`'s generated `as_inner`, `into_inner`, and
       `as_str` methods directly (which already emit full `ensures`), or on any
       custom wrapper call `proof { use_type_invariant(self); }` (or delegate
       to a verified accessor) and declare `ensures` clauses matching the full
       constraints known from the type's provenance (exact view/value relation
       and every carried invariant, never a weakened subset).
- Place constructive and bimodal generators behind each owning crate's
  `proptest` feature surface so unit proptests, RTI, and DST share and
  strengthen one canonical generator family rather than drifting across static
  topologies.

## 3. Project Glossary (`spec/GLOSSARY.md`) `[L2]`

- Maintain one canonical glossary in `spec/GLOSSARY.md`.
- Each entry needs: **term**, **role**, **architectural `Scope`** (`core`,
  `runtime`, `adapter-cli`, `plan`, `atlas`, `babl`), **concise STE
  definition**, and **forbidden synonyms** (if any).
- Scope every glossary entry to its architectural layer matching
  `xtask/src/verify_checks/glossary.rs` (`core` covers `symbiote-petri`,
  `symbiote-event-log`, `symbiote-context`, `symbiote-kernel`,
  `symbiote-scheduler`, and their `.feature` specs; `atlas` covers
  `symbiote-atlas`; `babl` covers `symbiote-babl`, `symbiote-babl-runner`, `symbiote-runtime`,
  `symbiote-sim`, and `apps/symbiote`; `plan` covers `symbiote-plan` and
  `apps/symbiote`; `runtime` covers `symbiote-runtime`,
  `symbiote-provider-contract`, `symbiote-adapter-cli`,
  `symbiote-adapter-llm`, `symbiote-babl-runner`, `symbiote-sim`, and
  `apps/symbiote`; `adapter-cli`
  additionally covers `symbiote-adapter-cli`) so `cargo xtask verify` enforces
  forbidden synonyms cleanly per crate path without broad global exemptions or
  false positives on external protocol names.
- Reuse the exact same domain noun/verb across Gherkin scenarios, Verus/Lean
  declarations, and Rust types/docstrings within its declared scope.
- Introducing a new concept or renaming an existing one is an explicit glossary
  change, never casual prose variation.

## 4. Simplified Technical English (`asd-ste100`) `[L2]`

Use the standard `asd-ste100` skill
(<https://github.com/danyuchn/asd-ste100-skill>) rather than the older local
`simplified-english` skill:

- **Strict mode**: use for `spec/GLOSSARY.md` definitions, Gherkin `.feature`
  steps, Rust public type/function docstrings, error messages, task contracts,
  and SOP rules. Apply one-word-one-meaning, active voice, short single-idea
  sentences, and no phrasal verbs, nominalizations, semicolons, or marketing
  adjectives.
- **STE-flavored mode**: use for READMEs, PR descriptions, changelogs, and
  explanatory prose. Keep structural rules and treat lexical lockdown as
  advisory.
- **Preserve precision and modality**: never drop a safety condition, scope
  qualifier, or hedge (`may`, `could`) just to shorten a sentence. If a rewrite
  would upgrade uncertainty into a stronger claim, keep the precise phrasing and
  flag it.
- **Deterministic checking (no Python in repo)**: `asd-ste100`'s upstream
  `scripts/ste-lint.py` is useful as an external advisory reference or spec for
  structural + per-file synonym-rotation checks, but do not commit Python
  scripts into `symbiote-2026-dec` (per
  [`repo-baseline.md`](repo-baseline.md)). When deterministic STE and
  `spec/GLOSSARY.md` checking earns its cost, implement it in Rust inside
  `xtask` with `--baseline` ratchet support.

## 5. Gherkin-first lockstep order and commit semantics `[L2]`

Write Gherkin `.feature` scenarios **first**, before writing implementation
code — never as a trailing wrap-up commit at the end of a branch:

1. Draft or extend the `.feature` scenarios first using approved glossary terms
   and `@TAG` identifiers.
1. Write the Rust implementation, `verin`/Verus proofs (and sparing Lean where
   applicable), and executable tests.
1. Cross-check code against the spec and iterate until both agree at the level
   of specificity appropriate to each medium.
1. Commit them atomically (keeping spec deltas in lockstep with code and test
   deltas) and run diff-scoped RTI on the commit.

Every atomic commit is a semantic delta across its owned surfaces:

- **Refactor**: leaves Gherkin behavioral scenarios and formal laws unchanged.
  Changes only Rust structure under an unchanged test oracle.
- **Fix**: reconciles Rust (or formal proofs) with the intended Gherkin/spec
  behavior, adding a failing scenario/reproducer first.
- **Feature**: extends Glossary (if needed), Gherkin scenarios, `verin`/Verus
  proofs (plus sparing Lean if at a cross-cutting edge seam), and Rust
  implementation + tests together or in a valid prerequisite sequence.

## 6. Cross-checking and disagreement protocol `[L2]`

Having three surfaces only pays off if disagreements stay visible:

- Enforce 100% `@TAG` trace parity between `spec/features/*.feature` and
  executable tests (`#[test]` or `proptest!`, never bare comments), checked
  deterministically in `cargo xtask verify`.
- Record each Verus/Lean proof claim's exact executable linkage tier in
  `docs/verification.md` (`exec ensures`, `verified helper call`, or
  `model + tests/DST`) so abstract model proofs are never mistaken for direct
  proofs of unverified executable functions.
- Periodically spawn a fresh worker to derive behavior purely from the Rust
  implementation and compare it against the Gherkin spec and formal proofs.
- When any two surfaces disagree:
    1. Do **not** assume Verus/Lean, Gherkin, or Rust automatically wins.
    1. Identify the exact conflicting scenario, input, or transition.
    1. Record the ambiguity as a `dag-chart` question task (or escalate to the
       planner/Dan) with a concrete example and recommended resolution.
    1. Update all affected surfaces once decided.
