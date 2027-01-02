# Portable `babl-f` SDLC Pack Manifest Schema `[L4]`

This reference defines the minimal portable manifest schema for a `babl-f` SDLC
Pack and maps `skills/symbiote-sdlc/` as the seeded reference pack. A pack
bundles engineering principles, stratified rubrics, deterministic detectors,
exploration amplifiers, and cross-review profiles so an autonomous harness can
load only the context relevant to the active task's Work Stratum.

## 1. Work Strata `[L4]`

Every preference, rubric section, checklist item, and detector declares one
primary Work Stratum:

| Stratum | Focus | Loaded by |
| --- | --- | --- |
| `L4 Governance` | Planning, prioritization, merge topology, authority order, and SDLC ratcheting | Planners, coordinators, and SDLC ratchet tasks |
| `L3 Architecture and Boundaries` | Crate layering, injectable ports, supply-chain pinning, and repo tooling baseline | Architecture tasks, boundary refactors, and CI/tooling tasks |
| `L2 Contracts and Data Models` | Domain types, `verin`/Verus laws, Gherkin `.feature` specs, glossary terms, and independent oracles | Feature, modeling, spec, and bug-fix tasks |
| `L1 Concrete Execution and Triage` | Local code hygiene, test suites, coverage/RTI gates, lint discipline, and tactical fixes | Implementation, test backfill, and triage workers |

Fresh workers load:

1. **Compact hard constraints** (always on; <= 1 screen of non-negotiable
   repository invariants).
1. **Active stratum rubric** (only the sections tagged with their task's
   stratum, plus one adjacent stratum when explicitly required by the task
   contract).
1. **Node-scoped artifacts** (`plan.yaml` task contract, referenced `.feature`
   specs, and target modules).

## 2. Minimal Manifest Schema (`babl-f.pack.yaml`) `[L4]`

```yaml
schema_version: 1
pack_id: symbiote-sdlc
version: "2026-12-v22"
authority_order:
  - explicit_owner_intent_and_preferences
  - living_behavioral_specs
  - formal_boundary_laws
  - executable_implementation_and_evidence

hard_constraints:
  - id: no-unsafe
    rule: "Forbid unsafe code across all workspace crates and xtask."
    detector: rust-hygiene
  - id: no-python
    rule: "Keep the repository free of Python scripts."
    detector: no-python
  - id: no-self-grading
    rule: "Keep product commits and SDLC/SOP commits strictly separate."
    detector: manual-review
  - id: strict-bug-vs-feature
    rule: "File only broken existing features as T-BUG-*; exhaust the current featureset, never add speculative features without a concrete blocking use case, and align new features with owner intent."
    detector: manual-review

principles:
  source_skills:
    - daas
    - sdlc
    - data-modelling
    - state-space-minimization
    - atomic-changes
    - gh-review
    - surface-hardening
  preferences_file: spec/PREFERENCES.md
  preferences_union_command: cargo xtask preferences
  required_preference_fields:
    - stratum
    - origin_task
    - enforcement_owner
    - revisit_when

stratified_rubrics:
  L4:
    label: "L4 Governance"
    files:
      - skills/symbiote-sdlc/SKILL.md#1-plan-and-decompose-planner-session-l4
      - skills/symbiote-sdlc/SKILL.md#5-hand-off-integrate-and-ratchet-l4
      - skills/symbiote-sdlc/references/recursive-ratchet.md
      - skills/symbiote-sdlc/references/workflow-nets.md
      - skills/symbiote-sdlc/references/gates.md#9-gates-inside-a-plan-task-and-dogfooding-sym-run-plan-active-l1l3
      - skills/symbiote-sdlc/references/babl-f-pack-schema.md
      - skills/symbiote-sdlc/references/dst-hunt-loop.md#1-explicit-authority-gate-l4
  L3:
    label: "L3 Architecture and Boundaries"
    files:
      - skills/symbiote-sdlc/references/repo-baseline.md
      - skills/symbiote-sdlc/references/gates.md#1-trigger-to-gate-matrix-l3
      - skills/symbiote-sdlc/references/gates.md#3-environment-configuration-oss-safe-l3
      - skills/symbiote-sdlc/references/gates.md#9-gates-inside-a-plan-task-and-dogfooding-sym-run-plan-active-l1l3
      - skills/symbiote-sdlc/references/workflow-nets.md#1-stage-1-gated-fix-and-review-small-gated-code-task-l1l3
      - skills/symbiote-sdlc/references/recursive-ratchet.md#4-pre-finalization-two-tier-adversarial-cross-model-review-l4
      - skills/symbiote-sdlc/references/dst-hunt-loop.md#1-explicit-authority-gate-l4
      - skills/symbiote-sdlc/references/dst-hunt-loop.md#6-cpu-memory-and-disk-limits-l3
  L2:
    label: "L2 Contracts and Data Models"
    files:
      - skills/symbiote-sdlc/SKILL.md#3-develop-in-lockstep-glossary--gherkin--veruslean--rust-l2
      - skills/symbiote-sdlc/references/triad-and-glossary.md
      - skills/symbiote-sdlc/references/gates.md#8-dst-lag-prevention-gates-and-evidence-l2
      - skills/symbiote-sdlc/references/gates.md#9-gates-inside-a-plan-task-and-dogfooding-sym-run-plan-active-l1l3
      - skills/symbiote-sdlc/references/workflow-nets.md#2-stage-2-review-focused-lenses-parallel-single-skill-review-l1l2l4
      - skills/symbiote-sdlc/references/recursive-ratchet.md#4-pre-finalization-two-tier-adversarial-cross-model-review-l4
      - skills/symbiote-sdlc/references/dst-hunt-loop.md#1-explicit-authority-gate-l4
      - skills/symbiote-sdlc/references/dst-hunt-loop.md#2-pre-flight-planted-defect-canary-l2
      - skills/symbiote-sdlc/references/dst-hunt-loop.md#4-finding-triage-and-resolution-pipeline-l2
      - skills/symbiote-sdlc/references/dst-hunt-loop.md#5-coverage-readings-to-compare-each-round-l2
  L1:
    label: "L1 Concrete Execution and Triage"
    files:
      - skills/symbiote-sdlc/SKILL.md#2-claim-and-orient-fresh-subagent-l1
      - skills/symbiote-sdlc/SKILL.md#4-verify-and-shape-history-l1
      - skills/symbiote-sdlc/references/gates.md#1-trigger-to-gate-matrix-l3
      - skills/symbiote-sdlc/references/gates.md#2-development-and-commit-strategies-l1
      - skills/symbiote-sdlc/references/gates.md#3-environment-configuration-oss-safe-l3
      - skills/symbiote-sdlc/references/gates.md#4-required-rust-test-structure-zero-incidental-coverage-l1
      - skills/symbiote-sdlc/references/gates.md#5-rti-commands-l1
      - skills/symbiote-sdlc/references/gates.md#6-prevent-at-strongest-layer-feedback-loop-l1
      - skills/symbiote-sdlc/references/gates.md#7-diagnosing-rti-failures-l1
      - skills/symbiote-sdlc/references/gates.md#9-gates-inside-a-plan-task-and-dogfooding-sym-run-plan-active-l1l3
      - skills/symbiote-sdlc/references/workflow-nets.md
      - skills/symbiote-sdlc/references/recursive-ratchet.md#4-pre-finalization-two-tier-adversarial-cross-model-review-l4
      - skills/symbiote-sdlc/references/dst-hunt-loop.md#1-explicit-authority-gate-l4
      - skills/symbiote-sdlc/references/dst-hunt-loop.md#3-starting-observing-and-stopping-the-hunter-l1
      - skills/symbiote-sdlc/references/dst-hunt-loop.md#6-cpu-memory-and-disk-limits-l3

detectors:
  - id: fmt-and-lint
    stratum: L1
    tier: fast
    command: cargo xtask fmt-check && cargo xtask lint
    autofix_command: cargo fmt && cargo clippy --fix
    exit_semantics: fail-closed
  - id: docs-lint
    stratum: L2
    tier: fast
    command: cargo xtask docs
    exit_semantics: fail-closed
  - id: structural-verify
    stratum: L3
    tier: fast
    command: cargo xtask verify
    exit_semantics: fail-closed
  - id: commit-provenance
    stratum: L4
    tier: pr
    command: cargo xtask commit-msg
    exit_semantics: fail-closed
  - id: formal-verus
    stratum: L2
    tier: pr
    command: cargo xtask verus
    exit_semantics: fail-closed
  - id: fixed-coverage
    stratum: L1
    tier: pr
    command: cargo xtask coverage --fixed
    exit_semantics: fail-closed
  - id: property-coverage
    stratum: L1
    tier: pr
    command: cargo xtask coverage --property
    exit_semantics: fail-closed
  - id: doc-build
    stratum: L2
    tier: pr
    command: cargo xtask doc-build
    exit_semantics: fail-closed
  - id: preferences-union
    stratum: L4
    tier: fast
    command: cargo xtask preferences
    exit_semantics: fail-closed
  - id: supply-chain
    stratum: L3
    tier: pr
    command: cargo xtask deny
    exit_semantics: fail-closed
  - id: dst-canary
    stratum: L2
    tier: deep-opt-in
    command: cargo xtask dst-canary
    exit_semantics: fail-closed
  - id: diff-rti
    stratum: L1
    tier: publishable-commit
    command: "cargo xtask rti --jobs 4 --verbose HEAD (or HEAD^1..HEAD on merge commits)"
    exit_semantics: fail-closed
  - id: primitive-audit
    stratum: L2
    tier: deep-opt-in
    command: cargo xtask primitive-audit
    exit_semantics: advisory-or-strict

exploration_amplifiers:
  - id: discovery-mode
    stratum: L2
    stages:
      - explore_provisional
      - extract_contracts_and_tests
      - clean_room_regenerate
    reference: skills/symbiote-sdlc/references/triad-and-glossary.md
  - id: deterministic-simulation
    stratum: L2
    command: cargo xtask dst
    canary_command: cargo xtask dst-canary
    coverage_command: cargo xtask dst-cov
    mutation_command: cargo xtask dst-mutants
    reference: skills/symbiote-sdlc/references/dst-hunt-loop.md
  - id: historical-backtest
    stratum: L4
    protocol: "git worktree add --detach <tmp> <fix-commit>~1"
    reference: skills/symbiote-sdlc/references/recursive-ratchet.md

cross_review:
  mode: read-only
  isolation: revision-pinned-range
  disallowed_actions:
    - edit-files
    - mutate-plan-directly
    - run-in-place-mutation-testing
  reviewers:
    - id: standard-tier-cross-model
      target_strata: [L1, L2, L3, L4]
      focus:
        - shift-left-gate-and-twins
        - offensive-verin-verus-shift-left
        - contract-and-glossary-parity
        - bug-vs-feature-scope-and-now-only
        - externalized-draft-pr-inline-threads
      triage_route: "plan.yaml (confirmed bugs and authorized work) / Outputs section 5 (unproposed feature ideas to Dan)"
    - id: pre-publish-history-lens
      target_strata: [L1, L2, L3, L4]
      focus:
        - atomic-changes-hunk-atomicity
        - characterization-to-fix-hybrid-check
        - git-review-timestamps-and-trailers
        - pre-tree-equals-reviewed-tree-equals-post-tree
      triage_route: plan.yaml
    - id: frontier-tier-dual-adversarial
      target_strata: [L1, L2, L3]
      focus:
        - generative-empirical-counterexamples
        - analytical-grammar-and-sibling-audit
        - offensive-verin-verus-shift-left
        - identical-tree-clean-convergence
        - externalized-draft-pr-inline-threads
      triage_route: "plan.yaml (confirmed bugs and authorized work) / Outputs section 5 (unproposed feature ideas to Dan)"
    - id: sop-read-back-reviewer
      target_strata: [L4]
      focus:
        - authority-clarity
        - stratum-loading-fidelity
        - invented-rule-detection
      triage_route: plan.yaml
```

## 3. Seeded Reference Pack (`skills/symbiote-sdlc/`) `[L4]`

`skills/symbiote-sdlc/` serves as the concrete seeded reference pack for this
schema:

- **Principles and preferences:** composed from `daas`, `sdlc`,
  `data-modelling`, `state-space-minimization`, `atomic-changes`, `gh-review`,
  and `surface-hardening`, with repository-specific preferences recorded and
  stratified in `spec/PREFERENCES.md`.
- **Stratified rubrics:** every section in [`../SKILL.md`](../SKILL.md),
  [`gates.md`](gates.md), [`triad-and-glossary.md`](triad-and-glossary.md),
  [`recursive-ratchet.md`](recursive-ratchet.md),
  [`workflow-nets.md`](workflow-nets.md),
  [`dst-hunt-loop.md`](dst-hunt-loop.md), and
  [`repo-baseline.md`](repo-baseline.md) carries an explicit `[All]`, `[L4]`,
  `[L3]`, `[L2]`, or `[L1]` tag matched by the Stratum Loading Index in
  [`../SKILL.md`](../SKILL.md) (note: `load_active_stratum_rubrics` currently
  loads the owning file for each listed fragment).
- **Detector and autofix adapters:** mapped to `cargo xtask` subcommands and
  Clippy/rustfmt autofixes with explicit tiering (`fast`, `publishable-commit`,
  `pr`, `deep-opt-in`) and honest active-vs-planned status.
- **Exploration amplifiers:** Discovery Mode in
  [`triad-and-glossary.md`](triad-and-glossary.md), seeded DST tracks in
  `crates/symbiote-sim`, and historical worktree backtests in
  [`recursive-ratchet.md`](recursive-ratchet.md).
- **Read-only cross-review manifest:** pre-finalization two-tier cross-model
  review and `read-back` SOP validation in
  [`recursive-ratchet.md`](recursive-ratchet.md).
