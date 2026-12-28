---
name: symbiote-sdlc
description: >-
  Standard operating procedure for developing Symbiote alongside a recursive
  self-improving SDLC aligned with daas. Coordinates dag-chart task execution,
  lockstep Glossary/Gherkin/Verin-Verus/Rust specification (with sparing Lean
  at cross-cutting edges), cross-surface ambiguity resolution, reasoning
  provenance, and ratcheted SDLC improvement. Trigger when planning or
  implementing any Symbiote component, task, spec, or SDLC update.
compatibility: Unified agent skills CLI
metadata:
  author: dkubb
  version: "2026-12-v11"
triggers:
  - "symbiote sdlc"
  - "symbiote sop"
  - "harness sop"
  - "lockstep sdlc"
  - "develop harness task"
  - "recursive sdlc"
---

# Symbiote SDLC (`symbiote-sdlc`)

Standard operating procedure for building the Symbiote harness while evolving
its SDLC recursively from real execution evidence. Composes existing focused
skills rather than duplicating them.

## Authority Order `[L4]`

Resolve conflicts using this rank order, and escalate contradictions to Dan
instead of choosing silently:

1. Dan's newest explicit intent, ratified policy decisions, and recorded
   preferences (`spec/PREFERENCES.md`).
1. Living behavioral specs (`spec/GLOSSARY.md` and Gherkin `.feature` specs).
1. Formal boundary laws (`verin` + Verus proofs, plus sparing Lean models at
   cross-cutting edges where adopted).
1. Rust implementation, types, tests, and recorded execution evidence.

## When to Activate

- Planning Symbiote architecture, components, interfaces, or `dag-chart` tasks.
- Executing a bounded Symbiote task as a fresh subagent in a task worktree.
- Writing or updating specs, glossary entries, Verus or sparing Lean laws, or
  Rust code for a Symbiote component.
- Reviewing task output, integrating branches, or proposing an SDLC ratchet
  from observed task friction.

## When Not to Use

- Ad-hoc one-off experiments explicitly outside the Symbiote repository.
- Pure skill authoring unrelated to Symbiote's development workflow (use
  `skill-writing`).
- Standalone Git history surgery unrelated to a Symbiote task (use
  `atomic-changes` or `git-review`).

## Inputs

- Assigned `dag-chart` plan path, task ID, dedicated Git worktree, and branch.
- Task contract: what, why, explicit dependencies, invariants, and declared
  maturity (`provisional` experiment vs. `publishable` change).
- Relevant repo artifacts: `spec/GLOSSARY.md`, `spec/PREFERENCES.md`, affected
  `.feature` specs, applicable Verus or Lean proof modules, target Rust
  modules, and project gate commands.

## Outputs `[L4]`

Report task handoffs in this exact order:

1. **Identity & Maturity**: task ID, branch, exact commit OIDs, and declared
   maturity (`provisional` or `publishable`).
1. **Contract & Spec Delta**: glossary additions/updates, Gherkin scenarios
   added/changed (with `@TAG` test bindings), Verus or sparing Lean laws
   added/checked (or explicit `N/A` reason), and Rust public surfaces changed.
1. **Verification Evidence**: exact commands run, pass/fail status, scope, and
   any unavailable or deferred checks.
1. **Ambiguities & Parent Q&A**: every clarifying question asked, its answer,
   and where the missing invariant or decision was folded into durable docs.
1. **SDLC Friction, Preferences & Lint Candidates**: observed process/tooling
   friction, newly exposed engineering preferences, and candidate Clippy or
   `xtask verify` rules recorded durably (or explicit `none observed`, never
   self-applied to policy mid-task).

## Utilities

Compose these existing skills for their owned methods:

- `dag-chart` — task DAG management, `claim`, 1:1 task worktree binding,
  re-observation loop, question tasks, and Git reconciliation.
- `daas` — governing engineering principles, trade-off discipline, and audit
  approval rules.
- `sdlc` — portable architectures, verification ladder, consolidated
  `rust-test-isolator` (`rti`) coverage/mutation workflow, bug-to-class
  fan-out, probe-first flag-and-fix promotion, cluster escalation,
  current-state documentation, and pre-finalization two-tier adversarial
  cross-model review rules (this SOP supplies only Symbiote-local bindings).
- `code-review` — BCP 14 diff-review protocol and per-language review rules,
  paired with `daas`, `sdlc`, `atomic-changes`, and `git-review` during
  pre-finalization cross-model review.
- `data-modelling` — domain allowlists, state-space reduction, type-driven
  invariants, execution coverage, and mutation evidence.
- `state-space-minimization` and `state-space-minimization-formal` — shrinking
  representable/reachable invalid sets (`S(A)`, `C(A)`, `R(b)`, `I_repr`,
  `I_reach`) and function domains/codomains (`D(f)`, `K(f)`, `R(f)`, `G(f)`)
  for data models, smart constructors, and function signatures.
- `asd-ste100` (<https://github.com/danyuchn/asd-ste100-skill>) — Simplified
  Technical English (ASD-STE100) authoring rules. Use **Strict** mode for
  specs, docstrings, error messages, and inter-agent instructions. Use
  **STE-flavored** mode for READMEs and PR prose. Do not use the older local
  `simplified-english` skill until it is refreshed. Keep `symbiote-2026-dec`
  free of Python scripts (implement any in-repo STE/glossary checker in
  `xtask`).
- `atomic-changes` and `git-review` — single-purpose atomic commits with clear
  *what* and *why* messages and valid intermediate states.
- `surface-hardening` — turning bugs and process escapes into durable guards.
- `read-back` — verifying that a spec, task contract, or SOP revision actually
  communicates its intent to a fresh lower-power agent.
- `codex-coordination` and `claude-coordination` — delegating read-only
  pre-finalization cross-model reviews (standard-tier **Sol**/`codex` or
  **Opus**/`claude`; frontier-tier **Astra**/`codex` or **Fable**/`claude`),
  optional trailing background reviews, and bounded tasks via the `codex` and
  `claude` CLIs.
- `regex-review` — validating `xtask` regular expression patterns for explicit
  ASCII character classes, anchoring, and bounded quantifiers.
- `trailblazer` — running Symbiote development as pipelined parallel worktree
  lanes (fast foreground trailblazer lane plus trailing review, verification,
  fixup/backfill, fold, and integration lanes).

Load these local references when needed:

- [`references/repo-baseline.md`](references/repo-baseline.md) — `vs-next`
  (`verin`) reference conventions: `cargo xtask` router, no-Python rule,
  `#![forbid(unsafe_code)]`, Clippy baseline, `mado` Markdown lint, TCB
  manifest, and CI SHA pinning.
- [`references/gates.md`](references/gates.md) — exact trigger-to-gate matrix,
  Direct Atomic, `[WIP]`-to-atomic, and `trailblazer` lane strategies, Gate
  Honesty rules, `rust-test-isolator` (`rti`) commands and transitional test
  layout, and failure diagnosis.
- [`references/triad-and-glossary.md`](references/triad-and-glossary.md) —
  lockstep rules for Glossary, Gherkin-first STE specs, `verin` + Verus (with
  sparing Lean at edges), Rust docstrings, tiering by maturity, and
  cross-surface disagreement handling.
- [`references/recursive-ratchet.md`](references/recursive-ratchet.md) —
  product-vs-policy separation, parent Q&A folding, provenance hygiene,
  plan-funneled multi-angle coordination, concurrent `plan.yaml` locking,
  pre-finalization two-tier adversarial cross-model review, recorded
  preferences, Clippy/`xtask verify`/`ast-grep` ratcheting, and the SDLC loop.
- [`references/babl-f-pack-schema.md`](references/babl-f-pack-schema.md) —
  portable `babl-f` SDLC Pack manifest schema, L4–L1 Work Strata definitions,
  and the seeded reference pack mapping for `skills/symbiote-sdlc/`.
- [`references/dst-hunt-loop.md`](references/dst-hunt-loop.md) —
  continuous DST hunt operating loop: explicit owner start gate, planted-defect
  canary pre-flight (`cargo xtask dst-canary`), starting/observing/stopping
  `sym watch`, finding deduplication and replay triage, round-over-round
  coverage readings, and CPU/memory/disk limits.

## Stratum Loading Index `[L4]`

Fresh workers load their active Work Stratum rubric (plus one adjacent stratum
when explicitly referenced by a cross-boundary task contract) and compact hard
constraints (`#![forbid(unsafe_code)]`, zero Python, zero Verus escapes,
product-vs-SDLC commit separation, `Task:` trailers, current-state-only docs on
`main`, shift-left prevention via `surface-hardening` along the unified
five-rung ladder `Types -> Proofs -> Lints -> Tests -> Prose`, sequential
`rti --mutate` per checkout, never treat `rti` exit `2` as pass, and
pre-finalization two-tier adversarial cross-model review on non-trivial
`publishable` PRs per
[`references/recursive-ratchet.md`](references/recursive-ratchet.md) §5)
instead of reading all references wholesale:

| Work Stratum | Load These Rubrics |
| --- | --- |
| `L4 Governance` | Process §§ 1, 5; `recursive-ratchet.md`; `babl-f-pack-schema.md`; `dst-hunt-loop.md` § 1; `L4` rules in `spec/PREFERENCES.md` |
| `L3 Architecture and Boundaries` | `repo-baseline.md`; `gates.md` §§ 1, 3, 9; `dst-hunt-loop.md` §§ 1, 6; `L3` rules in `spec/PREFERENCES.md` |
| `L2 Contracts and Data Models` | Process § 3; `triad-and-glossary.md`; `gates.md` § 8; `dst-hunt-loop.md` §§ 1, 2, 4, 5; `L2` rules in `spec/PREFERENCES.md` |
| `L1 Concrete Execution and Triage` | Process §§ 2, 4; `gates.md` §§ 1–7; `dst-hunt-loop.md` §§ 1, 3, 6; `L1` rules in `spec/PREFERENCES.md` |

## Process

### 1. Plan and decompose (Planner session) `[L4]`

- Model the problem first with `data-modelling` and `state-space-minimization`
  (escalating to `state-space-minimization-formal` when invariants resist prose
  analysis): states, transitions, invariants, trust boundaries, and
  collaborators.
- Break work into the smallest coherent, independently verifiable tasks in the
  `dag-chart` YAML plan. Encode only hard dependencies.
- Prioritize ready tasks using the prevention-first hierarchy in
  `spec/PREFERENCES.md`: (1) active user-facing regressions, security or secret
  leaks, and data-loss or corruption bugs, (2) feedback-loop tightening (cheap
  gates and seams first, then subsystem-sliced DST tracks interleaved with
  Tier-3 hardening in the same area), (3) representation and proof hardening
  (tighter `verin` bounds, closed enums/typestates, and Verus invariants),
  (4) remaining confirmed bugs on current functionality, (5) refactoring and
  cleanup, and (6) new features. Within any tier, when dependencies, severity,
  blocking impact, and risk are equal, break ties using the canonical
  `atomic-changes` verb priority order: `Remove`, `Fix`, `Move`, `Rename`,
  `Refactor`, `Change`, `Add`, `Upgrade`, `Downgrade`.
- Give each task a self-contained contract: *what*, *why*, exact inputs,
  boundary invariants, acceptance criteria, and maturity (`provisional` or
  `publishable`).
- Publish active interfaces and assumptions in the plan so parallel or
  sequential tasks expose overlap early.
- Funnel multi-angle work through `plan.yaml`: independent specialists (DST
  hunters, code workers, trailing reviewers, and docs/skills contexts) route
  new findings, ratchets, and backfills through `dag-chart` CLI commands so the
  main coordinator retains visibility and nothing appears on `main` out of thin
  air (barring emergencies, plus the authorized docs/skills worktree exception
  in [`references/recursive-ratchet.md`](references/recursive-ratchet.md)).
  Tolerate concurrent `plan.yaml` writes via `dag-chart` locking, and commit
  external `plan.yaml` additions in dedicated atomic commits without
  piggybacking them onto unrelated commits.
- Dispatch one bounded task per fresh subagent with no hidden parent chat
  history.

### 2. Claim and orient (Fresh subagent) `[L1]`

- Follow `dag-chart` startup: inspect the task, claim ownership, and bind to
  its 1:1 worktree and branch.
- **Minimal-DAG merge topology and ancestor-gated pipelined CI**: across
  arbitrary base branches (`main -> child -> grandchild`), fast-forward
  directly with no merge commit when `origin/<base>` did not move, and fail
  closed on redundant merges whose parents are ancestor-comparable. When base
  and feature branches diverge or a task depends on two or more prerequisites,
  create a genuine non-redundant local merge commit with exact parent order
  `[base_oid, feature_head]` (`parent_1 == origin/<base>`, never a GitHub UI
  merge or reversed foxtrot merge); if `origin/<base>` moves during CI, reset
  to the new `base_oid` and re-merge rather than stacking merge-on-merge.
  Never rewrite **already-published history** (commits on `main` or another
  shared base branch, not commits on an unmerged PR branch). Rebasing an
  unmerged PR branch is explicitly permitted to fold a CI fix into the commit
  that caused it (reproduce, find the owning commit, fix it there, rebase the
  later commits and dependent unmerged branches, push with `--force-with-lease`,
  and repeat until green — never add fix-up commits on top of a failing commit),
  to reduce overall diff size, or to rewrite unshared `[WIP]` checkpoints into
  atomic commits. Run gates on branch `HEAD` on push, forbid pushing new
  commits while a parent build is failing, permit pushing while a parent build
  is still running (`.github/workflows/ci.yml` cancels the superseded run via
  `cancel-in-progress`), never treat `cancelled` as passed on its own (accepting
  a cancelled ancestor strictly inside `base..HEAD` only when a later commit
  containing it passed all required checks), and always block merging on any
  real failure or still-running ancestor build.
- Read only node-scoped context: this SOP, `spec/GLOSSARY.md`,
  `spec/PREFERENCES.md`, referenced `.feature` specs, relevant Verus/Lean and
  Rust files, and exact project gates.
- Preflight dependencies: if a prerequisite is missing or a hard dependency is
  unnecessary, stop and surface it before coding.

### 3. Develop in lockstep (Glossary + Gherkin + Verus/Lean + Rust) `[L2]`

Load [`references/triad-and-glossary.md`](references/triad-and-glossary.md)
and apply the triad according to task maturity and boundary criticality:

- **Glossary first (layer-scoped)**: use only approved terms from
  `spec/GLOSSARY.md` within each entry's declared architectural `Scope`
  (`core`, `runtime`, `adapter-cli`, `plan`, `atlas`, `babl`) matching
  `xtask/src/verify_checks/glossary.rs`. Propose and define any new domain term
  explicitly. Never introduce silent synonyms within scope.
- **Gherkin first at behavioral boundaries (zero symbol leakage)**: write
  `Given / When / Then` scenarios first using approved glossary terms, `@TAG`
  IDs, and `asd-ste100` Strict prose. State observable boundary inputs,
  transitions, and outputs only — never put Rust `Type::path` symbols, internal
  helper names, or test-double names (`Fake*`, `InMemory*`, `Scripted*`) in
  `.feature` steps (keep code bindings in the executable test doc comment next
  to `@TAG`). Never defer `.feature` specs to a trailing wrap-up commit.
  Cross-check and iterate with code until both match at the specificity proper
  to each medium.
- **Explicit compatibility versioning at persisted and CLI output boundaries**:
  give every persisted on-disk session file (`event_log.jsonl`,
  `contexts.jsonl`, `plan_bindings.json`, and future session files) and
  machine-readable CLI output (`sym status --json`, `run-plan` NDJSON, and
  other JSON subcommand outputs) an explicit
  `format_version` discriminator plus checked-in golden compatibility fixtures;
  never infer legacy versions solely from omitted `#[serde(default)]` fields.
  Per-request JSON Schema-negotiated provider wire DTOs (such as
  `ProviderResponseDto`) are explicitly exempt because their schema is
  negotiated per request.
- **`verin` + Verus first (+ sparing Lean at edges, honest linkage)**: encode
  domain bounds and core state-machine invariants with `verin` and inline Verus
  proofs, and record each proof's exact executable linkage tier in
  `docs/verification.md` (`exec ensures`, `verified helper call`, or
  `model + tests/DST`). Reserve sparing Lean for subtle cross-cutting edge laws
  that outgrow local Verus proofs. Skip formal proofs for trivial glue or
  disposable spikes (record the explicit reason).
- **Independent oracles**: simulation and conformance oracles must never
  evaluate a component by calling its own production decision function; compare
  materialized public views and persisted side-channel state (metadata,
  cursors) directly against independent expectations and back each oracle with
  negative-control tests.
- **Rust implementation + STE docstrings**: encode invariants in types per
  `data-modelling`, document public types and functions in clear STE using
  glossary words, and bind every `@TAG` Gherkin scenario to executable tests.
- **Working-set hygiene and periodic compaction**: keep modules within
  comfortable single-session comprehension. Prefer compiler visibility,
  sealed types, or `verin` bounds over custom AST scanners in `xtask` whenever
  the compiler can enforce the rule directly. Keep extracted crate tests under
  `./tests/unit/`, `./tests/integration/`, and `./tests/property/` across the
  workspace (never ad-hoc `*_test.rs` siblings), following the
  `T-REFACTOR-EXTERNAL-BLACKBOX-RTI-TESTS` migration in
  [`references/gates.md`](references/gates.md) §4.
- **Bug-fix shift-left gate and async sibling fan-out
  (`sdlc` `references/recursive-improvement.md` §2)**:
  when you find a bug, first apply `surface-hardening` and *"shift left"* —
  moving guarantees leftward as far as practical up the unified five-rung
  ladder in `spec/PREFERENCES.md` Section 1:
    1. **Types**: make impossible states unrepresentable via tighter
       `#[verin::domain]`, `#[verin::closed_set]`, `#[verin::model]`, sealed
       visibility, and typestates.
    1. **Proofs**: encode universal semantic invariants in Verus `requires`,
       `ensures`, `#[verifier::type_invariant]`, and lemmas.
    1. **Lints**: block clean structural, architectural, and API-misuse
       patterns statically workspace-wide with Clippy and native `syn`
       `xtask verify` ratchets. Structural and API-misuse classes skip Proofs.
       Keep lints syntactic, complement behavioral tests, and retire lints once
       promoted to Types or Proofs.
    1. **Tests**: verify remaining semantic runtime behavior with fixed
       unit/integration tests, property tests, isolated `cargo xtask rti`
       mutation testing, and DST, and graduate discovered invariants leftward.
    1. **Prose**: capture residual preferences, rubrics, and review guidance
       (`spec/PREFERENCES.md`, `skills/*`) when mechanization is not yet
       practical. Prose cannot be mechanized completely at the limit, yet it
       nudges humans and agents until a leftward rung owns the rule.

  Before implementing any bug fix, answer two explicit questions: *"Which
  leftmost practical rung makes this bug unrepresentable (Types), proves its
  invariant (Proofs), blocks it statically (Lints), or verifies the remaining
  runtime behavior with regression tests (Tests), capturing residual judgment
  in Prose only when mechanization is not yet practical?"* and *"What twin
  stores, readers, or callers share the same invariant?"* Land the strongest
  practical fix alongside compiler-enforced callers and obvious same-module
  twins in the atomic instance commit.
  Immediately register a decoupled async `T-SWEEP-*` task in `plan.yaml` via
  `dag-chart` for every confirmed production bug (with a `<5 min`
  fast-disprove exit via a disposable `ast-grep` probe backtested at
  `<fix-commit>~1`).
- **Convention-preserving refactor gate**: whenever a refactoring establishes a
  reusable tooling, library, or structural distinction (such as `regex-lite`
  over hand-rolled scanners, structured parsers over text matching, or
  workspace test layout), capture that rule in `spec/PREFERENCES.md` (with
  `origin_task`, `enforcement_owner`, and `Revisit when:` provenance) or a
  mechanical gate before closing the task so fresh subagents inherit it in
  pre-context and do not regress to the replaced pattern.
- **Verify every artifact class (active-vs-planned honesty)**: whenever adding
  or modifying any artifact (code, spec, glossary, skill, doc, or config), ask
  *"How do we verify this deterministically?"* Encode mechanical invariants
  (such as skill `symbiote-*` naming, frontmatter schema, `skills/README.md`
  parity, documented `cargo xtask` command parity, crate/port manifest
  projections, and dead link checks) in `cargo xtask`. Never document planned
  commands, lints, or gates in present tense — mark unimplemented rules
  explicitly as `planned (<TASK-ID>)` until mechanically active. When an
  invariant cannot be checked deterministically, document it explicitly in a
  skill, checklist, or `spec/PREFERENCES.md` with its `Revisit when:` condition
  and state whether it is enforced in pre-work context, post-work review, or
  both.
- **Current-state documentation (`sdlc` §7):** checked-in prose and spec files
  on `main` (such as `README.md`, `AGENTS.md`, `docs/architecture.md`,
  `docs/verification.md`, `spec/GLOSSARY.md`, `spec/PREFERENCES.md`,
  `spec/features/*.feature`, `skills/*`) describe **only current `main`**
  (short `planned (<TASK-ID>)` rule provenance tags stay valid). Track planned
  work exclusively in `plan.yaml`, never add ADR directories (`docs/adr/*`) or
  dated snapshots on `main` (Git holds history), and delete legacy resolved
  audits or upstream-request logs (plus any `doc_refs` historical-snapshot
  allowlist) once superseded. `docs/plan-archive.yaml` is strictly a
  machine-validated `commit-msg`/`plan_provenance` task-ID manifest, not
  narrative prose.
- **Capture verified issues immediately in `plan.yaml`**: as soon as any bug,
  weakness, coverage/RTI gap, or spec mismatch is found and verified (by a
  worker, gate, audit, or trailing reviewer), add it to `plan.yaml` with its
  evidence and prerequisites instead of tracking it in chat context. Before
  marking any task `completed`, audit every clause in its contract: every
  clause must be delivered with verified reachable `git_head_revision` OIDs and
  `evidence:`, or explicitly split into a named follow-up task.
- **Treat disagreement as signal**: if Gherkin, Verus/Lean, and Rust disagree,
  do not silently bend one to match another. Capture the exact ambiguity and
  escalate it as a question task or planner query.

### 4. Verify and shape history `[L1]`

- Load [`references/gates.md`](references/gates.md) and run the exact gate tier
  for your current trigger: stay fast during inner-loop edits and `[WIP]`
  checkpoints, enforce diff-scoped RTI on every `publishable` commit, and run
  full `HEAD` gates (including enforcing 100.00% 4-axis coverage) plus
  pre-finalization two-tier adversarial cross-model review
  ([`references/recursive-ratchet.md`](references/recursive-ratchet.md) §5) on
  non-trivial `publishable` PRs prior to push or integration.
- Choose the commit strategy in [`references/gates.md`](references/gates.md)
  that fits the task: Direct Atomic commits as RTI passes, `[WIP]` checkpoints
  rewritten into atomic commits before publishing, or `trailblazer` pipelined
  lanes where a fast foreground trailblazer advances feature shapes while
  trailing subagents fill verification, coverage, RTI, and fold gaps behind it
  before advancing `main` (always preserving `HEAD`, passing per-commit
  diff-scoped RTI, and reconciling `plan.yaml`).
- Never weaken gates, skip required checks, or redefine acceptance criteria to
  force a pass.
- Keep product commits and SDLC/SOP commits strictly separate.

### 5. Hand off, integrate, and ratchet `[L4]`

Load [`references/recursive-ratchet.md`](references/recursive-ratchet.md):

- Return the structured handoff in the exact order defined under `## Outputs`.
- If the subagent asked the planner any clarifying question, fold the missing
  invariant or decision into durable repo docs before closing the task.
- Planner verifies gates first, then reviews intent alignment and cross-branch
  interface overlap (explicit converge-or-diverge decision). Before finalizing
  or merging any non-trivial `publishable` PR, run the ratified **two-tier
  pre-finalization adversarial cross-model review** (`sdlc` §8, bound in
  [`references/recursive-ratchet.md`](references/recursive-ratchet.md) §5):
  standard tier (**Sol** via `codex` CLI or **Opus** via `claude` CLI + fresh
  **Neon** internal subagent) on everyday substantive PRs, escalating to
  frontier tier (**Astra** via `codex` or **Fable** via `claude` + fresh
  **Carbon** internal subagent with identical-tree dual-adversarial
  `VERDICT: CLEAN` convergence) on high-criticality surfaces (exempting
  tracker-only task-registration PRs, cut-and-dry bug-hunter reproducer + task
  PRs, purely mechanical typo fixes, and `provisional` spikes). Optional
  trailing background reviews remain useful during fast foreground iteration
  but never replace the pre-finalization pass. Fix confirmed findings and
  re-verify with the reporting reviewer before normalizing or merging, and
  spawn `T-ARCH-*` / `T-RATCHET-*` escalation tasks immediately when any bug
  class hits the `>= 2` cluster circuit breaker.
- Schedule an explicit **SDLC Ratchet** task in `plan.yaml` after every
  milestone or vertical-slice wave so recorded friction and preferences
  actually graduate into `spec/GLOSSARY.md`, `spec/PREFERENCES.md`,
  `cargo xtask verify`, Clippy, or `ast-grep` rules. Run a periodic full-union
  audit via `cargo xtask preferences` to graduate 100%-mechanized rules out of
  `spec/PREFERENCES.md` into tool prose descriptors, surface tensions between
  rules, and record resolved trade-offs as concrete value case studies. After
  bug fixes, test candidate earlier-detection techniques (DST, unit/property
  tests, or gates) in a temporary worktree at `<fix-commit>~1` and add proven
  techniques to `plan.yaml` immediately. Obtain Dan's explicit adoption for
  policy changes, land each promotion in its own atomic commit, and bump this
  skill's `metadata.version` whenever governing meaning changes.

## Validation Checklist `[L4/L2/L1]`

- Task ran in its dedicated `dag-chart` 1:1 worktree with verified claim and
  explicit maturity level (`provisional` or `publishable`).
- All public specs, Gherkin scenarios, and Rust docstrings use approved
  `spec/GLOSSARY.md` terms within their declared `Scope` with no silent
  synonyms and follow `asd-ste100` **Strict** mode without weakening precision
  or modality.
- Gherkin steps describe observable boundary behavior without Rust `Type::path`
  symbols, internal helper names, or test-double names, and every `@TAG` binds
  to an executable test (never a bare comment).
- Persisted on-disk session files and machine-readable CLI outputs carry an
  explicit `format_version` discriminator plus checked-in golden compatibility
  fixtures (per-request JSON Schema-negotiated provider wire DTOs such as
  `ProviderResponseDto` are explicitly exempt).
- Simulation and conformance oracles verify materialized public views and
  persisted side-channel state independently without calling production
  decision functions, and `docs/verification.md` states each proof's exact
  executable linkage tier.
- Docs, preferences, and gates state active vs. `planned (<TASK-ID>)` status
  honestly, and every preference, `xtask verify` check, and allowlist entry
  records its motivating task, enforcement owner, and `Revisit when:` condition.
- Active prose and spec docs on `main` describe only current state (`sdlc`
  §7); planned work lives only in `plan.yaml`, no ADR directories or dated
  historical snapshots (or allowlists shielding them) were added or left
  behind after resolution, and `docs/plan-archive.yaml` remains a
  machine-validated task-ID manifest only.
- Every clause of a completed task's `plan.yaml` contract is delivered (with
  reachable `git_head_revision` OIDs and `evidence:`) or explicitly split into
  a named follow-up task.
- Gherkin (written first with 100% `@TAG` test binding), Verus/sparing Lean
  (where applicable), and Rust agree on observable behavior, or any
  disagreement was surfaced explicitly as a decision.
- Published commits contain zero `[WIP]` subjects, pass `atomic-changes` and
  `Task:` trailer validation, and match reconciled `plan.yaml` entries.
- Every claim matches executed verification evidence and exact commit OIDs.
- Every verified bug, weakness, or spec mismatch discovered during work or
  review was added to `plan.yaml` via `dag-chart` rather than left in volatile
  chat context, and external `plan.yaml` additions were committed in dedicated
  atomic commits rather than piggybacked onto unrelated commits.
- Parent Q&A gaps were folded back into durable specs or task docs.
- Every new or changed artifact class (code, specs, skills, docs, configs)
  asked *"How do we verify this deterministically?"* and placed each invariant
  into either a mechanical check or a documented pre-/post-context review rule.
- Every confirmed production bug fix applied `surface-hardening` and shifted
  prevention as far left as practical on the unified five-rung ladder
  (`Types -> Proofs -> Lints -> Tests -> Prose`, `spec/PREFERENCES.md`
  Section 1).
- Every confirmed production bug fix updated compiler-enforced callers and
  obvious same-module twins synchronously, and queued an async `T-SWEEP-*`
  task (or closed it with fast-disprove probe evidence) with isolated
  `cargo xtask rti` (100.00% 4-axis coverage per suite and 0 survivors) at
  `publishable` closure.
- Recurring bug clusters (`>= 2` siblings, review-round recurrences, or lint
  exclusions) triggered `T-ARCH-*` / `T-RATCHET-*` escalation, and every
  non-trivial `publishable` PR passed pre-finalization two-tier adversarial
  cross-model review
  ([`references/recursive-ratchet.md`](references/recursive-ratchet.md) §5) —
  standard tier (**Sol**/`codex` or **Opus**/`claude` + fresh **Neon** internal
  subagent) on everyday substantive PRs, escalating to frontier tier
  (**Astra**/`codex` or **Fable**/`claude` + fresh **Carbon** internal
  subagent) with identical-tree dual-adversarial `VERDICT: CLEAN` convergence
  and unshared-branch `PRE_TREE == POST_TREE` normalization (converged
  pre-rewrite `HEAD` vs. post-rewrite `HEAD`) on high-criticality surfaces
  (exempting tracker-only task-registration PRs, cut-and-dry bug-hunter
  reproducer + task PRs, purely mechanical typo fixes, and `provisional`
  spikes) — before `cargo xtask merge-pr`.
- Every refactoring that introduced a reusable tooling, library, or structural
  distinction captured it in `spec/PREFERENCES.md` (with provenance) or a
  mechanical gate so fresh subagents do not regress to the replaced pattern.
- Product changes and SDLC/SOP changes stayed separate. No worker self-approved
  a policy or gate relaxation.
