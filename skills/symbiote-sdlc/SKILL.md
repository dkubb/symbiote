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
  version: "2026-12-v22"
triggers:
  - "symbiote sdlc"
  - "symbiote sop"
  - "harness sop"
  - "lockstep sdlc"
  - "develop harness task"
  - "recursive sdlc"
---

# Symbiote SDLC (`symbiote-sdlc`)

Thin Symbiote-local overlay composing portable `sdlc` (`2026-12-v15`) and
`daas`. Portable rules live in `sdlc`. This SOP binds only Symbiote's crates,
`dag-chart` and `plan.yaml` workflow, `verin`/Verus laws, and `cargo xtask`
gates.

## Authority Order `[All]`

Compose `sdlc` `SKILL.md` §1 with Symbiote's concrete surfaces (escalate
contradictions to Dan instead of choosing silently):

1. Dan's newest explicit intent, ratified policy, and `spec/PREFERENCES.md`.
1. Living behavioral specs (`spec/GLOSSARY.md`, `spec/features/*.feature`).
1. Formal boundary laws (`verin` + Verus proofs, plus sparing Lean at edges).
1. Rust implementation, types, tests, and recorded execution evidence.

## When to Activate / Not to Use

- **Activate**: planning or executing any Symbiote `dag-chart` task, spec,
  Verus/Lean law, Rust component, review, integration, or SDLC ratchet.
- **Skip**: ad-hoc work outside Symbiote, generic skill authoring
  (`skill-writing`), or standalone Git surgery unrelated to a Symbiote task
  (`atomic-changes` / `git-review`).

## Inputs and Outputs `[All]`

- **Inputs**: `plan.yaml` task ID, 1:1 worktree and branch, task contract with
  declared maturity (`provisional` or `publishable`), and active-stratum docs.
- **Outputs** (report every task handoff in this exact order):
    1. **Identity & Maturity**: task ID, branch, commit OIDs, and maturity.
    1. **Contract & Spec Delta**: glossary, `.feature` (`@TAG`), Verus/Lean
       (or `N/A` reason), and Rust public surface changes.
    1. **Verification Evidence**: exact commands run, status, scope, and any
       unavailable or deferred checks.
    1. **Ambiguities & Parent Q&A**: questions asked, answers, and where each
       decision was folded into durable docs.
    1. **SDLC Friction, Defect Telemetry, Preferences & Lint Candidates**:
       observed friction, structured defect catches from this session
       (`severity: S0|S1|S2|S3`, `caught_at`, `fixed_at` or `open (<T-BUG-ID>)`,
       `shift_left_candidate` — or `none caught`), one-line **Ladder Decision**
       records per bug fix and Stage 2 review finding class, candidate
       preferences, and Clippy or `xtask verify` ideas (or `none observed`,
       never self-applied mid-task).

## Utilities and Local References

Compose focused skills for their owned methods: `sdlc` (`2026-12-v15`), `daas`,
`dag-chart`, `code-review`, `data-modelling`, `state-space-minimization`,
`state-space-minimization-formal`, `asd-ste100`
(<https://github.com/danyuchn/asd-ste100-skill>, Strict for specs, docstrings,
errors, and SOP, and STE-flavored for READMEs and PRs, with zero Python
scripts in this repo), `atomic-changes`, `git-review`, `gh-review`,
`surface-hardening`, `read-back`, `codex-coordination` (direct fallback only
when `sym run-plan` cannot run the job), `claude-coordination`, `regex-review`,
and `trailblazer`.

Load only the local references required for your Work Stratum:

- [`references/repo-baseline.md`](references/repo-baseline.md) — `vs-next`
  (`verin`) baseline, `cargo xtask` router, no-Python, `#![forbid(unsafe_code)]`,
  Clippy/`mado`/TCB manifest, and version-tag + `actions.lock` CI pinning.
- [`references/gates.md`](references/gates.md) — `cargo xtask` trigger matrix,
  `rust-test-isolator` (`rti`) commands, test layout migration, DST-lag gates,
  and `sym run-plan` gate-loop and `codex`/`agy` dogfooding runbook (§9).
- [`references/triad-and-glossary.md`](references/triad-and-glossary.md) —
  Symbiote glossary scopes, `verin`/Verus and `.feature` bindings, and
  cross-surface disagreement escalation.
- [`references/recursive-ratchet.md`](references/recursive-ratchet.md) —
  `plan.yaml` locking and archiving, Symbiote two-tier cross-model review
  bindings, `cargo xtask preferences` union, `dylint`-retired / `ast-grep`
  probe-only policy, and artifact-class verifiers.
- [`references/babl-f-pack-schema.md`](references/babl-f-pack-schema.md) —
  portable `babl-f` SDLC Pack manifest mapping `skills/symbiote-sdlc/`.
- [`references/workflow-nets.md`](references/workflow-nets.md) — ready-to-run
  external `sym run-plan` Petri-net workflow nets (`gated-fix-and-review`,
  `review-focused-lenses`, `pre-publish-history-check`).
- [`references/dst-hunt-loop.md`](references/dst-hunt-loop.md) — continuous
  `sym watch` / `cargo xtask dst-canary` runbook, triage, and resource caps.

## Stratum Loading Index `[All]`

Fresh workers load **Authority Order**, **Outputs**, these compact hard
constraints (`#![forbid(unsafe_code)]`, zero Python, zero Verus escapes,
product-vs-SDLC commit separation, `Task:` trailers, `now`-only docs on `main`,
strict Bug vs. Missing Feature scope (`spec/PREFERENCES.md` §4: a bug is
strictly an existing feature failing an intended contract — never an unproposed
capability or imperative-harness stereotype; Symbiote targets the minimum
declarative Petri-net primitive set, simpler by design than model-driven
imperative loops; exhaust the current featureset first, never add features
speculatively, and align new features with Dan's intent), universal five-rung
shift-left ladder `Types/Verin -> Proofs/Verus -> Lints -> Tests -> Prose`
(covering bug fixes and every Stage 2 review finding, with Ladder Decisions and
Second-Patch Leftward Jump) per `spec/PREFERENCES.md` §1, four-stage
convergence (`cargo xtask gate --level provisional` +
`lint`/`verify`/conditional `docs`/`verus` during Stage 1 → early Draft PR for
parallel Linux CI plus focused single-skill cross-model review **in parallel**
with coverage-only `"$RTI_BIN" --coverage` and inline `gh-review` threads per
[`references/workflow-nets.md`](references/workflow-nets.md) §2 and
[`.github/CONTRIBUTING.md`](../../.github/CONTRIBUTING.md) → `atomic-changes` +
`git-review` (with 2-commit
characterization-to-fix + hybrid check + genealogy on bug fixes per
`spec/PREFERENCES.md` §1 and coherent section/topic grain on Markdown docs) →
full per-commit `publishable` gates including direct
`cargo xtask rti --jobs 4 --verbose HEAD` (or `HEAD^1..HEAD` on merges) per
[`references/gates.md`](references/gates.md) §1 and
[`references/workflow-nets.md`](references/workflow-nets.md) §3), immediate
manual-first ("as-if" tool) adoption of newly ratified practices and banning
defensive shell scripts in Markdown docs (`spec/PREFERENCES.md` §4), sequential
`rti --mutate` per checkout, never treat `rti` exit `2` as pass,
pre-finalization two-tier cross-model review per
[`references/recursive-ratchet.md`](references/recursive-ratchet.md) §4, and
dogfooding `codex`/`agy` reviews and small code tasks through `sym run-plan`
instead of calling `codex`/`agy` directly (personal unmodified `claude -p`
directly for Claude reviews) — attempting `sym run-plan` first unless a
verified live `sym` defect blocks the capability, falling back directly only
when `sym` cannot do the job, and logging every fallback (command, exit code,
and why — or the blocking known defect ID) in `Outputs` §5 plus filing a repro
and `T-BUG-*` task only for an untracked bug in an existing `sym` feature
(escalating missing capabilities to Dan) per
[`references/gates.md`](references/gates.md) §9), plus their active Work
Stratum (and one adjacent stratum if crossing a boundary):

| Work Stratum | Load These Rubrics |
| --- | --- |
| `L4 Governance` | Process §§ 1, 5; `recursive-ratchet.md`; `workflow-nets.md`; `gates.md` § 9; `babl-f-pack-schema.md`; `dst-hunt-loop.md` § 1; `L4` rules in `spec/PREFERENCES.md` |
| `L3 Architecture and Boundaries` | `repo-baseline.md`; `gates.md` §§ 1, 3, 9; `workflow-nets.md` § 1; `recursive-ratchet.md` § 4; `dst-hunt-loop.md` §§ 1, 6; `L3` rules in `spec/PREFERENCES.md` |
| `L2 Contracts and Data Models` | Process § 3; `triad-and-glossary.md`; `gates.md` §§ 8, 9; `workflow-nets.md` § 2; `recursive-ratchet.md` § 4; `dst-hunt-loop.md` §§ 1, 2, 4, 5; `L2` rules in `spec/PREFERENCES.md` |
| `L1 Concrete Execution and Triage` | Process §§ 2, 4; `gates.md` §§ 1–7, 9; `workflow-nets.md`; `recursive-ratchet.md` § 4; `dst-hunt-loop.md` §§ 1, 3, 6; `L1` rules in `spec/PREFERENCES.md` |

## Process

### 1. Plan and decompose (Planner session) `[L4]`

- Model boundaries with `data-modelling` and `state-space-minimization`, then
  encode smallest verifiable tasks in `plan.yaml` via `dag-chart` with explicit
  maturity (`provisional` or `publishable`) and hard dependencies only.
- Prioritize ready work using `sdlc` (`references/recursive-improvement.md` §1)
  and `spec/PREFERENCES.md` §4 (enforce the strict Bug vs. Missing Feature
  boundary, Symbiote's declarative Petri-net identity, current-featureset-first
  discipline, Dan-intent gate for new Tier 6 features, and four-signal
  defect-convergence tracking; prioritize Tier 1 regressions/security/data-loss
  → Tier 2 feedback-loop tightening → Tier 3 representation/proof hardening →
  Tier 4 remaining bugs → Tier 5 refactoring → Tier 6 features, with
  `atomic-changes` verb tie-breaker).
- Funnel confirmed bugs in existing features and authorized work into
  `plan.yaml` via `dag-chart` locking
  ([`references/recursive-ratchet.md`](references/recursive-ratchet.md) §3) and
  commit external plan additions in dedicated atomic commits (route unproposed
  feature ideas to Dan in `Outputs` §5 instead of filing them in `plan.yaml`).
  Dispatch one bounded task per fresh subagent with no hidden chat history.

### 2. Claim and orient (Fresh subagent) `[L1]`

- Claim the task via `dag-chart` and bind strictly to its 1:1 worktree and
  branch (`dkubb/${verb}/${slug}`, using `dag-chart git worktree-start` when
  starting from a prerequisite frontier).
- Follow Minimal-DAG merge topology and ancestor-gated pipelined CI (`sdlc`
  `references/verification-and-testing.md` §8), enforced by
  `cargo xtask pr merge <PR> [--base <BRANCH>]`
  ([`references/gates.md`](references/gates.md) §1).
- Read only active-stratum context, referenced `.feature` specs, target files,
  and exact gates. Surface missing or unnecessary prerequisites before coding.

### 3. Develop in lockstep (Glossary + Gherkin + Verus/Lean + Rust) `[L2]`

Compose `sdlc` (`SKILL.md` §§ 2–4, `references/verification-and-testing.md`
§§ 1–7, `references/recursive-improvement.md` §§ 2, 7) and
[`references/triad-and-glossary.md`](references/triad-and-glossary.md):

- **Glossary & Gherkin first**: use `spec/GLOSSARY.md` terms within each
  crate's `Scope`, write `.feature` scenarios first with `@TAG` executable test
  bindings and zero symbol leakage, apply `sdlc`
  `references/verification-and-testing.md` §6 (reverse spec-completeness) to
  `spec/features/*.feature` and `spec/GLOSSARY.md`, and version persisted files
  and CLI JSON or NDJSON outputs (`format_version` plus golden fixtures, with
  per-request schema DTOs exempt).
- **`verin` + Verus (+ sparing Lean)**: encode bounds and state machines with
  `verin`/Verus, record exact linkage tiers in `docs/verification.md`, and keep
  DST/conformance oracles non-circular with negative controls.
- **Test layout**: place extracted tests under `./tests/unit/`,
  `./tests/integration/`, and `./tests/property/` following
  `T-REFACTOR-EXTERNAL-BLACKBOX-RTI-TESTS`
  ([`references/gates.md`](references/gates.md) §4).
- **Bug-fix 2-commit characterization-to-fix history & hybrid check**
  (`spec/PREFERENCES.md` §1,
  [`references/workflow-nets.md`](references/workflow-nets.md) §3): land every
  bug fix as Commit 1 (passing characterization test(s) pinning pre-fix
  behavior `A`) followed by Commit 2 (leftmost-rung fix flipping Commit 1's
  assertions from `A` to `B`), verify `old_code + new_test => FAIL` in an
  ephemeral Copy-on-Write worktree, and record introducing-commit SHA genealogy
  instead of ancient merge rails.
- **Universal finding-to-ladder gate & async sibling fan-out** (`sdlc`
  `references/recursive-improvement.md` §2): apply `surface-hardening`
  (`references/failure-to-rule.md` and `references/proof-migration.md`) and
  `state-space-minimization` along `spec/PREFERENCES.md` §1
  (`Types/Verin -> Proofs/Verus -> Lints -> Tests -> Prose`) not only to
  initial bug fixes, but to **every Stage 2 review finding** before patching.
  Before patching, prefer changing to a design that eliminates the bug class
  up-front (`#[verin::domain]`, `#[verin::closed_set]`, `#[verin::model]`,
  Rust sum type or typestate token, or `verin::verus!` proof) whenever doing
  so causes zero regressions elsewhere instead of layering defensive runtime
  `if`-branches, respecting the pure-vs-boundary guardrail (pure domain
  invariants, state transitions, parsers, join algebras, and cross-field
  contracts vs. raw OS/filesystem/subprocess/network I/O and external untyped
  AST types such as `syn::Item` or `syn::Attribute`). Enforce **burden of
  proof on rightward rungs** by recording a one-line **Ladder Decision** per
  finding class in every bug fix and Stage 2 remediation handoff (explicitly
  recording whether the finding shifted left and why any retained runtime guard
  remains necessary regardless of chosen rung):

  ```text
  Finding -> Shifted left? (yes: <from> -> <to> | no: stayed at <rung>) -> Chosen rung (Types/Verin | Proofs/Verus | Lints | Tests | Prose) -> Rightward rationale (if not Types/Proofs: why Types/Proofs cannot eliminate this class without regressions, or boundary/structural exemption) -> Retained runtime guards (none | why each remaining guard is still necessary).
  ```

  Enforce the **Second-Patch Leftward Jump rule** (`spec/PREFERENCES.md` §1):
  if a Stage 2 review round reports a second defect in the same state machine,
  parser, or guard patched in an earlier round, adding another local
  `if`-branch is forbidden — compare against the prior Ladder Decision and move
  strictly leftward to a stronger applicable rung permitted by the
  pure-vs-boundary guardrail (closed sum type, `#[verin::model]`, typestate
  token, or `verin::verus!` proof for pure surfaces, or extracting pure
  decisions into a typed core or promoting to `Lints` at I/O or AST
  boundaries), or escalate to the operator if no strictly stronger applicable
  rung exists or shifting left risks regressions. Check twin stores, readers,
  and callers sharing the same invariant, land the fix with compiler-enforced
  callers and same-module twins atomically, and for confirmed production bugs
  register an async `T-SWEEP-*` task in `plan.yaml` via `dag-chart` (`<5 min`
  fast-disprove `ast-grep` probe at `<fix-commit>~1`).
- **Conventions, `now`-only docs, and immediate capture**: report new refactor
  conventions in `Outputs` §5 for a separate SDLC commit (or enforce them via a
  mechanical gate; never edit `spec/PREFERENCES.md` inside a product PR). Keep
  checked-in docs describing only current `main` (`plan.yaml` holds planned
  work, Git holds history, and `docs/plan-archive.yaml` is a machine manifest
  only). File confirmed post-merge or deferred bugs in existing features
  immediately in `plan.yaml` (record pre-merge catches fixed in the current
  task in `Outputs` §5), route unproposed feature ideas to Dan in `Outputs` §5,
  and escalate cross-surface disagreements instead of bending one surface
  silently.

### 4. Verify and shape history `[L1]`

- Run the exact `cargo xtask` gate tier in
  [`references/gates.md`](references/gates.md) §1 and pick Direct Atomic,
  `[WIP]`-to-Atomic, `trailblazer`, or Discovery Mode (`sdlc`
  `references/verification-and-testing.md` §8).
- Follow the four-stage convergence sequence for non-trivial `publishable` PRs
  (provisional work stops at Stage 1, and trivial `publishable` PRs follow
  [`references/recursive-ratchet.md`](references/recursive-ratchet.md) §4's
  trivial exemption) per [`references/gates.md`](references/gates.md) §2 and
  [`references/workflow-nets.md`](references/workflow-nets.md): iterate with
  `cargo xtask gate --level provisional` during Stage 1, open a Draft PR early
  via `cargo xtask pr create --draft` per [`.github/pull_request_template.md`](../../.github/pull_request_template.md),
  `.github/CONTRIBUTING.md`, and
  [`references/workflow-nets.md`](references/workflow-nets.md) §2 so Linux CI
  runs alongside Stage 2 cross-model review, `"$RTI_BIN" --coverage`, and
  inline `gh-review` thread convergence, normalize locally in Stage 3
  (`PRE_TREE == REVIEWED_TREE == POST_TREE`, preserving PR conversation history
  and 2-commit characterization-to-fix verification on bug fixes), and complete
  Stage 4 per-commit `publishable` gates, `plan.yaml` reconciliation, pinned
  lease push, `cargo xtask pr edit` if needed, `gh pr ready`, and
  `cargo xtask pr merge`.
- Never weaken gates or mix product commits with SDLC/SOP commits.

### 5. Hand off, integrate, and ratchet `[L4]`

Compose `sdlc` (`references/recursive-improvement.md` §§ 4–8) and
[`references/recursive-ratchet.md`](references/recursive-ratchet.md):

- Return the 5-part `Outputs` handoff and fold any parent Q&A back into durable
  docs before closing.
- Maintain the **weakness ledger** (`spec/PREFERENCES.md` §4): capture a fast
  executable witness ASAP for every bug or CI failure, run recent-failure
  witnesses early in foundation/preflight checks (or in parallel with
  `Fail-Fast Cancel`), and burn the ledger down continuously by retiring a
  witness only once automated types, Verus proofs, lints, or permanent checks
  eliminate the entire failure class.
- Run pre-finalization two-tier cross-model review (`recursive-ratchet.md` §4)
  on non-trivial `publishable` PRs, trip `T-ARCH-*`/`T-RATCHET-*` at `>= 2`
  recurrences, and verify every contract clause before marking `completed`.
- Apply the **manual-first ("as-if" tool) adoption rule** and keep Markdown
  docs free of defensive shell scripts (`spec/PREFERENCES.md` §4,
  [`references/recursive-ratchet.md`](references/recursive-ratchet.md) §6):
  practice newly ratified practices immediately at the `Prose` rung, log
  dogfood friction in `Outputs` §5 for planned tool specs, and implement
  defensive workflow automation in tested Rust `xtask` rather than Markdown
  shell blocks.
- Schedule `T-RATCHET-*` milestones to audit `cargo xtask preferences`,
  backtest `<fix-commit>~1` detectors, promote recurring rules leftward into
  types/proofs/Clippy/`xtask verify` (never permanent `ast-grep` CI rules),
  obtain Dan's ratification, bump `metadata.version`, run `read-back`, and
  prune rules whose cost exceeds their value.

## Validation Checklist `[All]`

- Ran in a claimed 1:1 `dag-chart` worktree with declared maturity and
  reconciled `plan.yaml` evidence (every contract clause delivered or split).
- Glossary terms (`Scope`), `.feature` scenarios (written first, zero symbol
  leakage, 100% `@TAG` bound, `sdlc` §6 reverse spec-completeness applied),
  `format_version` + goldens, `docs/verification.md` linkage tiers, and
  non-circular oracles all agree.
- Active vs. `planned (<TASK-ID>)` status is honest. Checked-in docs describe
  only current `main` (zero ADRs or stale historical snapshots). Every new
  preference, check, or allowlist carries provenance (`stratum`, `origin_task`,
  `enforcement_owner`, `Revisit when:`).
- Confirmed bug fixes and Stage 2 review findings followed the universal
  finding-to-ladder gate
  (`Types/Verin -> Proofs/Verus -> Lints -> Tests -> Prose`), applied
  `surface-hardening` (`references/failure-to-rule.md` and
  `references/proof-migration.md`) and `state-space-minimization`, recorded a
  one-line **Ladder Decision** per finding class, obeyed the Second-Patch
  Leftward Jump rule and pure-vs-boundary guardrail, triaged inherited flaws
  separately under `spec/PREFERENCES.md` §4 (`promote cleanly`, tracked
  `plan.yaml` task ID, or `Outputs` §5 for unproposed features), updated twins,
  queued `T-SWEEP-*` for confirmed production bugs (or closed via
  `<fix-commit>~1` probe), and escalated `>= 2` clusters to `T-ARCH-*` or
  `T-RATCHET-*`. Every defect caught
  in the session (pre-merge or post-merge) recorded `severity` (`S0`–`S3`),
  `caught_at`, `fixed_at` (or `open (<T-BUG-ID>)`), and `shift_left_candidate`
  in `Outputs` §5 (with `Severity`, `caught_at`, and `shift_left_candidate` on
  new `T-BUG-*` entries and `fixed_at` at closure). Every bug or CI failure
  entered the weakness ledger as a fast executable witness retired only once an
  automated mechanism prevents the entire class. Unit and property coverage
  did not regress; DST coverage and canaries did not regress when run
  (otherwise reported `not run`, except where
  [`references/dst-hunt-loop.md`](references/dst-hunt-loop.md) §§ 2, 5 require
  a canary or hunt `dst-cov` reading).
- Non-trivial `publishable` PRs followed the externalized Draft-PR, CI-first,
  and inline `gh-review` thread workflow
  ([`references/workflow-nets.md`](references/workflow-nets.md) §§ 2–3,
  `.github/pull_request_template.md`, `.github/CONTRIBUTING.md`), passed
  pre-finalization two-tier cross-model review (`recursive-ratchet.md` §4),
  zero `[WIP]` or `fixup!` commits, `cargo xtask commit-msg`, zero unresolved
  review threads, and `PRE_TREE == POST_TREE` normalization (preserving
  2-commit characterization-to-fix history, hybrid check, and genealogy on bug
  fixes, plus coherent section/topic grain and zero defensive shell scripts on
  Markdown doc PRs)
  before marking Ready for Review and running `cargo xtask pr merge`.
- Product commits and SDLC/SOP commits stayed separate. No worker self-approved
  a policy or gate relaxation.
