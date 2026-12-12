# Lockstep Triad and Glossary Rules

This reference defines how **Glossary**, **Gherkin (STE)**, **sparing Lean**,
and **Rust** work together without bogging down design exploration.

## 1. Why three surfaces

Each surface exposes failure classes the other two miss:

- **Gherkin in Simplified Technical English (STE)** — human-readable behavioral
  contract and concrete scenarios (`Given / When / Then`). Catches intent drift,
  vague terminology, and missing observable rejections.
- **Sparing Lean** — universal invariants and impossibility laws across all
  inputs and transition sequences. Catches combinatorial gaps and hidden
  contradictions that finite examples miss.
- **Rust (types + docstrings + tests)** — executable reality, parsing,
  ownership, operational errors, and I/O boundaries. Catches unrealizable
  abstractions and omitted real-world error cases.

## 2. Tiering by maturity and boundary (avoiding the triple-maintenance tax)

Apply rigor proportionate to criticality and maturity (`daas`):

| Surface | `provisional` (spike / exploration) | `publishable` (retained component) |
| --- | --- | --- |
| `spec/GLOSSARY.md` | Use existing terms. Flag new candidate terms. | Define every new domain term. Use zero silent synonyms. |
| Gherkin `.feature` | Optional for throwaway spikes. Required once a public boundary forms. | Required at every component/public behavioral boundary, bound to executable tests. |
| Sparing Lean | Skip during early shape discovery. Note candidate laws. | Required only for core state machines, admission laws, and composition seams once semantics stabilize. |
| Rust + STE docstrings | Strong types encouraged early. Run fast local checks. | Full `data-modelling` types, STE docstrings on public items, tests, coverage, and mutation bar. |

Rules:

- Never write per-private-helper Gherkin files. Keep Gherkin at component and
  public behavioral boundaries. Use STE Rust docstrings for type- and
  function-level contracts.
- Never mirror every Rust function in Lean. Prove only the smallest set of
  load-bearing laws whose violation would break system guarantees, and grow
  proofs incrementally from real ambiguity or failure.

## 3. Project Glossary (`spec/GLOSSARY.md`)

- Maintain one canonical glossary in `spec/GLOSSARY.md`.
- Each entry needs: **term**, **part of speech / role**, **concise STE
  definition**, and **forbidden synonyms** (if any).
- Reuse the exact same domain noun/verb across Gherkin scenarios, Lean
  declarations, and Rust types/docstrings.
- Introducing a new concept or renaming an existing one is an explicit glossary
  change, never casual prose variation.

## 4. Simplified Technical English (`asd-ste100`)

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

## 5. Lockstep commit semantics

Every atomic commit is a semantic delta across its owned surfaces:

- **Refactor**: leaves Gherkin behavioral scenarios and Lean laws unchanged.
  Changes only Rust structure under an unchanged test oracle.
- **Fix**: reconciles Rust (or Lean) with the intended Gherkin/spec behavior,
  adding a failing scenario/reproducer first.
- **Feature**: extends Glossary (if needed), Gherkin scenarios, sparing Lean
  laws (if at a core invariant seam), and Rust implementation + tests together
  or in a valid prerequisite sequence.

## 6. Cross-checking and disagreement protocol

Having three surfaces only pays off if disagreements stay visible:

- Maintain a lightweight trace link at boundaries (scenario/invariant IDs
  referenced from Rust tests and applicable Lean theorems).
- Periodically spawn a fresh worker to derive behavior purely from the Rust
  implementation and compare it against the Gherkin spec and Lean model.
- When any two surfaces disagree:
    1. Do **not** assume Lean, Gherkin, or Rust automatically wins.
    1. Identify the exact conflicting scenario, input, or transition.
    1. Record the ambiguity as a `dag-chart` question task (or escalate to the
       planner/Dan) with a concrete example and recommended resolution.
    1. Update all affected surfaces once decided.
