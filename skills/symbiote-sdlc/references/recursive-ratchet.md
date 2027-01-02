# Recursive SDLC Ratchet and Provenance

Compose portable `sdlc` (`2026-12-v15`, `references/architectures.md` §11 and
`references/recursive-improvement.md` §§ 1–8) for four-signal defect-convergence
tracking, polling-first external signal plugins, three-tier service tooling, CI
staging-artifact telemetry archiving, anti-self-grading, parent Q&A fold-back,
reasoning provenance, `now`-only docs, constraint provenance, Work Strata,
probe-first flag-and-fix promotion, cluster escalation, and two-tier adversarial
review mechanics. This reference binds only Symbiote's local tools, `plan.yaml`
rules, models, and crates.

## 1. Product vs. SDLC separation and parent Q&A `[L4]`

- Product task workers never edit `skills/`, `spec/PREFERENCES.md`, or relax
  gates. Escalate broken gates to the planner or Dan and commit SDLC and policy
  changes separately from product code.
- Fold every parent Q&A gap into `plan.yaml`, `spec/GLOSSARY.md`, `.feature`
  specs, Rust docstrings, or `docs/` before closing the task.

## 2. Mechanical provenance (`cargo xtask commit-msg`) `[L4]`

- `cargo xtask commit-msg [RANGE]` (default `d766ad76..HEAD`, active in
  `cargo xtask ci` with `fetch-depth: 0`) validates every non-merge commit:
  closed `atomic-changes` verb subject, zero `[WIP]` prefixes, and a
  `Task: <TASK-ID>` trailer matching `plan.yaml` or `docs/plan-archive.yaml`.
  `cargo xtask commit-msg --candidate <RANGE>` adds strict pre-push admission
  checks (72-byte line wrap, no trailing period, no `and`/`or` compound
  subjects, valid `- <Verb> <reason>.` action lines, strictly monotonic UTC
  committer timestamps, and canonical merge subjects with `Task:` trailers).
- Reconcile `plan.yaml` (`git_head_revision`, `git_prerequisites`, `evidence`)
  against final atomic commits before `cargo xtask merge-pr`.
- `docs/plan-archive.yaml` is strictly a machine-validated task-ID manifest,
  not narrative prose.

## 3. Plan-funneled multi-angle coordination and archiving `[L4]`

- **Funnel via `plan.yaml` + `dag-chart` locking**: barring emergencies, all
  specialist angles (DST hunters, code workers, reviewers) record new tasks and
  backfills in `plan.yaml` exclusively via `dag-chart` CLI (which serializes
  concurrent writes via `<plan>.lock`). Commit external `plan.yaml` additions
  in dedicated atomic commits without piggybacking onto unrelated commits.
- **One fixed order**: each `dag-chart` edit puts tasks and their `depends_on`
  lists in one order that does not depend on who added what. Use the installed
  `dag-chart`, and never rearrange `plan.yaml` by hand or with a script.
  `cargo xtask verify` (`check_plan_yaml_order`) refuses any other order, and
  `dag-chart --file plan.yaml fmt` repairs the order of a plan it can read. If a
  merge or rebase conflicts in `plan.yaml`, write its three versions to files and
  combine them with `dag-chart merge-plan` (`--base`, `--ours`, `--theirs`,
  `--output`). If it names a task that both sides changed, use `dag-chart` to
  give that task the same final state in `ours` and `theirs`, and run it again.
  If that state needs a task that only one side has, add that dependency with
  `dag-chart` after the merge.
- **Authorized docs/skills worktree exception**: the dedicated skills and SDLC
  context may maintain `skills/` and SDLC docs in its own worktree and
  fast-forward onto `main` when ready. Product and `xtask` work funnels through
  `plan.yaml`.
- **Cross-branch overlap**: at integration or review, check active and recent
  tasks for duplicate helpers or shared-concept drift and make an explicit
  **converge or diverge** decision instead of letting abstractions fork
  silently.
- **Archiving completed tasks into `docs/plan-archive.yaml`**: `symbiote-plan`
  currently joins all roots in one `PlanFork` (`<= 64`) and all leaves in one
  `PlanJoin` (`<= 64`) (raising the limit from 64 to 128 is
  `planned (T-CHANGE-PLAN-TO-HOLD-MORE-READY-TASKS)`). `cargo xtask verify`
  (`check_plan_yaml_port_budget`) warns at **48** and fails closed above
  **64**. To archive:
    1. Preview which completed tasks can move, without mutating either file.
       `--prune-completed-deps` removes finished prerequisites from the
       `depends_on` lists of open tasks, so only a `git_prerequisites` entry of
       an open task keeps a completed task in the plan. It can add roots, so
       check the root budget too:

       ```bash
       dag-chart --file plan.yaml archive \
         --to docs/plan-archive.yaml --prune-completed-deps --dry-run
       ```
    1. Move them losslessly into `docs/plan-archive.yaml` (keeping roots and
       leaves safely within budget).
    1. Verify with `dag-chart --file plan.yaml validate --repo .`
       (`--baseline-ref origin/main --require-evidence`), `cargo xtask verify`,
       `cargo xtask commit-msg`, and `cargo xtask test`, and commit in a
       dedicated `Move` commit.
- **Worktree startup from prerequisites**: use
  `dag-chart --file plan.yaml git worktree-start` (with `--task`, `--branch`,
  `--path`, and optional `--preview`) to materialize a 1:1 linked task worktree
  at the minimal prerequisite frontier and record task metadata atomically.

## 4. Pre-finalization two-tier adversarial cross-model review `[L4]`

(Compose `sdlc` `references/recursive-improvement.md` §8 for stopping rules,
circuit breakers, and trivial exemptions.)

Symbiote binds the two review tiers around two rules — **Stage 2 always
reviews with the other two model families** relative to the PR author (Neon
writes → GPT + Claude; GPT writes → Neon/Carbon + Claude; Claude writes →
Neon/Carbon + GPT) and prefers **focused single-skill review lenses** executed
via [`workflow-nets.md`](workflow-nets.md) (parallel Stage 2 lenses for code/design,
specs/proofs, and scope/preferences running alongside parallel Stage 2
`"$RTI_BIN" --coverage` and other independent checks across the unverified
range; sequential Stage 3 `git-review` + `atomic-changes` lens — one non-author
reviewer on Standard tier and both non-author families on Frontier tier — only
after code converges, immediately before Stage 4 full per-commit `publishable`
gates on every PR commit whose exact SHA has not passed the full
[`gates.md`](gates.md) §1 `publishable` row — Stage 2 coverage never
qualifies):

- **Standard tier (everyday substantive `publishable` PRs — including ordinary
  CLI, formatting, docs/skills, test helpers, and non-parser `xtask`):**
  parallel read-only focused-lens review on `<base>..<head>` pairing the **other
  two model families** from **Sol** (`sym run-plan --provider codex` with
  `--model gpt-6.2-sol --worker-mode read-only`), **Opus** (unmodified personal
  `claude -p` CLI directly), and fresh **Neon**
  (`sym run-plan --provider agy --model "$MODEL" --worker-mode read-only` or
  fresh internal subagent when non-author). Prefer routing `codex`/`agy`
  through `sym run-plan` rather than sidestepping dogfooding.
- **Frontier tier (identical-tree dual-adversarial `VERDICT: CLEAN`
  convergence, follow-up-only intermediate rounds — using valid closed-verb
  subjects and `Task:` trailers whenever pushed to a Draft PR and reserving
  `fixup!` strictly for unpushed local checkpoints — checked with
  `cargo xtask gate --level provisional` plus `lint`, `verify`, and conditional
  `docs`/`verus` before a single unshared
  `PRE_TREE == REVIEWED_TREE == POST_TREE` Stage 3 normalization pass + Stage 4
  full per-commit RTI, `<= 1,000` LOC soft vertical-slice budget, zero
  duplicated semantic oracles, upfront OS/Git/FS edge-case pre-flight
  checklists, `>= 2` recurrence redesign trigger, and 6-round hard pause):**
  mandatory for
  `symbiote-petri`, `symbiote-event-log`, `symbiote-context`,
  `symbiote-kernel`, `symbiote-plan` (parser/compiler),
  `symbiote-provider-contract`, durability/wire modules in `symbiote-runtime`
  (such as `file_store`), and process, session-recovery, gate-loop, or
  security-boundary modules in `symbiote-adapter-cli` and `apps/symbiote`.
  Pairs the **other two model families** at frontier effort from **Astra**
  (`sym run-plan --provider codex` with
  `--model gpt-6.3-astra --worker-mode read-only`, or direct `codex` fallback
  logged per [`gates.md`](gates.md) §9 only if `--worker-mode read-only`
  blocks temp-dir probe execution), **Fable**
  (unmodified personal `claude -p` CLI directly, analytical Adversary B only),
  and fresh **Carbon** (internal subagent with temp-dir command access when
  non-author, filling empirical Adversary A on GPT-authored Frontier PRs),
  splitting Adversary A (empirical/generative probes in a temp dir on the same
  tree as the final sweep) and Adversary B (analytical/grammar, sibling, and
  focused rubric audit).
- **Externalized Draft-PR, CI-first, and inline `gh-review` publication
  (active):** Follow [`workflow-nets.md`](workflow-nets.md) §§ 2–3,
  [`.github/pull_request_template.md`](../../../.github/pull_request_template.md),
  and [`.github/CONTRIBUTING.md`](../../../.github/CONTRIBUTING.md) to open a
  Draft PR early for parallel Linux CI, publish deduplicated Stage 2 findings
  inline via `gh-review`, manually cancel superseded CI runs on local blockers
  via `gh run cancel` (automated cancellation
  `planned (T-XTASK-CI-CANCEL-LOCAL-FAILURE)`), resolve every addressed thread
  after follow-up fixes, normalize locally in Stage 3 while preserving PR
  conversation history, and publish via a post-Stage-4 pinned lease push before
  `gh pr ready` and `cargo xtask merge-pr` (moving to `cargo xtask pr merge`
  `planned (T-XTASK-PR-NAMESPACE-CREATE-EDIT-MERGE)`).
- **Dogfooding `codex` and `agy` via `sym run-plan` (active):** Follow the
  full setup, reusable workflow nets ([`workflow-nets.md`](workflow-nets.md)),
  external plan YAML (with absolute `git_worktree_path`), `--dry-run`,
  dedicated empty `--state-dir`, no `--liveness-timeout-secs` on `agy`,
  field-proven rules, fallback/repro protocol, and post-run telemetry note in
  [`gates.md`](gates.md) §9 (standardized 10-line review templates, token
  metrics, and unconditional default routing through `sym` are
  `planned (T-WORKFLOW-REVIEWS-THROUGH-SYM)`).
- **Review focus & triage**: run Stage 2 lenses focused on `code-review`,
  `daas`, `data-modelling`, `state-space-minimization`, `surface-hardening`
  (`references/failure-to-rule.md` and `references/proof-migration.md`),
  `.feature`/Verus contracts, `spec/GLOSSARY.md`, `spec/PREFERENCES.md`, and
  `sdlc` `references/verification-and-testing.md` §6 (reverse
  spec-completeness), reserving `git-review` and `atomic-changes` for the
  dedicated Stage 3 [`workflow-nets.md`](workflow-nets.md) §3 history pass
  once code stops changing. Keep Stage 2 LLM review focused on design,
  contracts, and class elimination while Stage 2 RTI stays coverage-only —
  once code and proof surfaces stabilize, leave mechanical test-mutant
  grinding to Stage 4 per-commit `cargo xtask rti --jobs 4 --verbose HEAD`
  (and the `cargo xtask gate --level publishable --base HEAD^1`
  `cargo mutants --in-diff` fallback per `docs/verification.md`) rather than
  multi-round LLM hand-tracing.
  Stage 2 lenses (`LENS-CODE-DESIGN` and `LENS-SPECS-PROOFS`) audit diffs
  offensively for raw primitives (including changed function signatures),
  illegal `bool`/`Option` pairs, raw `usize`/`String` closed sets, correlated
  field sets, cross-field runtime `if` checks, nontrivial loops, and pure
  helpers, state machines, or join algebras that can promote left into
  `#[verin::domain]`, `#[verin::closed_set]`, `#[verin::model]`,
  proof-carrying typestate tokens, or `verin::verus!`, reporting findings in
  the provenance-tagged schema
  `(file, line, provenance, consequence, leftmost prevention rung, structural fix)`
  (where `provenance` is `diff-introduced` or `inherited` and the rung follows
  `Types/Verin -> Proofs/Verus -> Lints -> Tests -> Prose`) and never
  proposing a defensive runtime `if`-patch when a `verin` type, Rust sum
  type/typestate token, or `verin::verus!` proof eliminates the class without
  regressions. Enforce the **mandatory pure-vs-boundary guardrail**
  (`spec/PREFERENCES.md` §1): propose `Types/Verin` or `Proofs/Verus` only for
  pure domain invariants, state transitions, parsers, join algebras, and
  cross-field contracts — never demand Verus proofs over raw
  OS/filesystem/subprocess/network I/O or external untyped AST types (such as
  `syn::Item` or `syn::Attribute`), where `Lints` or `Tests` remain the right
  leftmost prevention rung (with fail-closed runtime guards in the structural
  fix, while pure invariants on validated return values retain full
  `verin`/Verus obligations).
  Apply the **Universal Finding-to-Ladder Gate** not only to initial bug fixes
  but to **every Stage 2 review finding** before patching: run
  `surface-hardening` (`references/failure-to-rule.md` +
  `references/proof-migration.md`) and `state-space-minimization` along
  `spec/PREFERENCES.md` §1
  (`Types/Verin -> Proofs/Verus -> Lints -> Tests -> Prose`), update all twin
  stores, readers, and callers together, triage `inherited` findings separately
  under `spec/PREFERENCES.md` §4 (promote cleanly in-PR, defer with a tracked
  `plan.yaml` task ID using `T-BUG-*` strictly for contract violations or an
  authorized hardening/refactoring/docs task otherwise, or route unproposed
  features to Dan in `Outputs` §5, carrying each deferred disposition (tracked
  `plan.yaml` task ID or `Outputs` §5 reference, plus out-of-scope rationale)
  into subsequent sweeps), enforce **burden of proof on rightward rungs** with
  a one-line **Ladder Decision** per finding class
  (recording whether it shifted left and why any retained runtime guard remains
  necessary regardless of chosen rung):

  ```text
  Finding -> Shifted left? (yes: <from> -> <to> | no: stayed at <rung>) -> Chosen rung (Types/Verin | Proofs/Verus | Lints | Tests | Prose) -> Rightward rationale (if not Types/Proofs: why Types/Proofs cannot eliminate this class without regressions, or boundary/structural exemption) -> Retained runtime guards (none | why each remaining guard is still necessary).
  ```

  Enforce the canonical **Second-Patch Leftward Jump rule**
  (`spec/PREFERENCES.md` §1): if a Stage 2 review round reports a second defect
  in the same state machine, parser, or guard patched in an earlier round,
  adding another local `if`-branch is forbidden — compare against the prior
  Ladder Decision and move strictly leftward to a stronger applicable rung
  permitted by the pure-vs-boundary guardrail (closed sum type,
  `#[verin::model]`, typestate token, or `verin::verus!` proof for pure
  surfaces, or extracting pure decisions into a typed core or promoting to
  `Lints` at boundary surfaces), or escalate to the operator if no strictly
  stronger applicable rung exists or shifting left risks regressions. For
  `xtask`,
  audit the parsing hierarchy (`syn`/`serde_json` → `regex-lite` `LazyLock`
  with `regex-review` → hand scanning). Audit `T-BUG-*` additions against
  `spec/PREFERENCES.md` §4 (confirm each cites an existing feature failing its
  intended contract rather than an unproposed capability or imperative-harness
  stereotype, and records `Severity: S0|S1|S2|S3`, `caught_at`, and
  `shift_left_candidate`). File out-of-scope **bugs** in existing features in
  `plan.yaml`, log every pre-merge defect catch (`severity`, `caught_at`,
  `fixed_at` or `open (<T-BUG-ID>)`, `shift_left_candidate`) in `Outputs` §5,
  and surface unproposed feature ideas to Dan in `Outputs` §5 instead of filing
  them as `T-BUG-*`.
  When findings land only in trailing commits and an earlier atomic prefix has
  zero findings, is independently shippable, and stays unchanged when split,
  peel that clean prefix off into its own PR without re-reviewing it
  ([`workflow-nets.md`](workflow-nets.md) §2). Fix unshared findings and
  re-verify with the reporting lens/reviewer before Stage 3–4 publication and
  `cargo xtask merge-pr`.

## 5. Preferences union, lint automation, and `dylint`/`ast-grep` policy `[L4]`

- **Structured provenance & union**: every residual entry in
  `spec/PREFERENCES.md`, `xtask` check, Clippy or deny descriptor, and
  shrinking allowlist carries `stratum`, `origin_task`, `enforcement_owner`
  (`type`, `proof`, `clippy`, `xtask verify`, `test`, or `prose/rubric`, tagged
  `active` or `planned (<TASK-ID>)`), and `Revisit when:` (failing closed if a
  `revisit_when` task ID is already `completed`). Inspect the full union via
  `cargo xtask preferences [--stratum <L4|L3|L2|L1>]`. Graduate 100%-mechanized
  rules out of `spec/PREFERENCES.md` into tool descriptors.
- **Tooling policy (`dylint` retired, `ast-grep` probe-only)**:
    - Prefer Rust visibility, sealed types, `verin` bounds, and built-in Clippy
      (`.cargo/clippy.toml` `disallowed-methods`, `#[expect(..., reason = ...)]`)
      over custom AST scanners.
    - Keep `dylint` retired. Use `ast-grep` strictly as a disposable discovery
      probe (plus opt-in `cargo xtask primitive-audit`) to test `<fix-commit>~1`
      before encoding permanent checks natively in `cargo xtask verify`.
    - Run `cargo xtask lint` and `verify` check-only in CI. Run
      `cargo clippy --fix` first in dev or fixup lanes for safe auto-fixes.

## 6. Symbiote artifact verifiers and recursive ratchet `[L4]`

- **Mechanical artifact checks in `cargo xtask verify`**:
    1. `skills/symbiote-*` directory and frontmatter naming, `skills/README.md`
       indexing, and valid relative Markdown links across `skills/`, `docs/`,
       and `spec/`.
    1. `spec/GLOSSARY.md` unique terms and `Scope` enforcement, plus 100%
       `.feature` `@TAG` executable test parity with zero symbol leakage.
    1. `cargo xtask <cmd>` doc parity against real `TaskCommand` variants
       (unless labeled `planned (<TASK-ID>)`).
    1. `docs/architecture.md` and `docs/verification.md` parity against
       `Cargo.toml`, `PUBLIC_TRAIT_MANIFEST`, and Verus floors.
    1. `plan.yaml` and `docs/plan-archive.yaml` `completed` task OID ancestry,
       non-empty `evidence:` / `evidence_waived:`, one fixed order of `plan.yaml`
       (§3, `check_plan_yaml_order`), and 48/64 port budget
       (mirroring `dag-chart --file plan.yaml validate --repo .` with
       `--baseline-ref origin/main --require-evidence`; blank-line enforcement
       between adjacent sibling inline `mod` blocks is
       `planned (T-VERIFY-SIBLING-MOD-BLANK-LINE)`).
- **Closed-loop external-signal & CI telemetry flywheel**: external signal
  plugins (`ExternalEventSource`, GitHub/Buildkite/telemetry adapters, native
  Petri-net waits, three-tier service tooling, and S3 CI telemetry archiving
  with fail-closed GitHub artifact pruning) are
  `planned (T-ARCH-EXTERNAL-EVENT-CONTRACT)` through
  `planned (T-WORKFLOW-CI-HOTSPOT-AND-SLOW-TEST-DETECTOR)`.
- **Manual-first ("as-if" tool) adoption and prose discipline:** Practice
  newly identified, ratified good practices immediately at the `Prose` rung
  ahead of planned automation (`spec/PREFERENCES.md` §4), feeding dogfood
  friction back into planned tool specs via `Outputs` §5 before coding. Keep
  Markdown docs to crisp contracts and short command illustrations — encode
  defensive workflow automation in tested Rust `xtask`, never multi-line shell
  scripts or control-flow loops in prose.
- **Ratchet bindings**: track all four defect-convergence signals and burn down
  the **weakness ledger** per `spec/PREFERENCES.md` §4 (`Outputs` §5,
  `plan.yaml`, `cargo xtask dst-canary`, `xtask` negative-control tests, and
  fast executable fault witnesses retired only once automated types, proofs,
  lints, or permanent checks eliminate the whole class). Register async
  `T-SWEEP-*` tasks on
  confirmed production bugs, `T-ARCH-*`/`T-RATCHET-*` tasks on `>= 2` clusters
  or post-milestone sweeps, validate candidate detectors in detached
  `<fix-commit>~1` worktrees, graduate proven DST oracles into `verin`/Verus
  with compile/construction exit witnesses, and promote rules leftward along
  `spec/PREFERENCES.md` §1
  (`Types/Verin -> Proofs/Verus -> Lints -> Tests -> Prose` — reserving
  `skills/symbiote-sdlc/` strictly for cross-skill composition and
  Symbiote-local bindings). Obtain Dan's ratification, bump `metadata.version`
  in `SKILL.md`, run `read-back`, and prune rules whose cost exceeds their
  value.
