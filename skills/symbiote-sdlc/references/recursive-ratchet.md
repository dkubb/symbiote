# Recursive SDLC Ratchet and Provenance

This reference governs how task execution feeds back into better tools, specs,
and SDLC rules without self-grading, gate erosion, or process bloat.

## 1. Product vs. SDLC separation (anti-self-grading) `[L4]`

- A task subagent executing a product task has authority over its assigned code,
  tests, and component specs — **not** over repository policy, SOP rules, or
  required verification gates.
- Keep product changes and SDLC/SOP/tooling changes in separate atomic commits.
- A worker must never silently relax a lint, skip a test, edit this SOP, or
  narrow a task's acceptance criteria to make a task appear green.
- If a gate or SOP rule is genuinely broken or blocks valid work, stop, record
  the exact reproduction and evidence, and escalate to the planner/Dan.

## 2. Parent Q&A as a durable-context sensor `[L4]`

Fresh subagents start with only the task contract and durable repository
artifacts. They may ask the planner clarifying questions when blocked, with two
mandatory consequences:

1. **Unblock**: the planner answers concisely with the governing rule or
   decision.
1. **Fold back**: before the task closes, the missing invariant, glossary term,
   or design rationale must be written into the appropriate durable artifact
   (task contract, `spec/GLOSSARY.md`, `.feature` spec, Rust docstring, or
   architecture doc) so the next fresh worker does not hit the same gap.

## 3. Reasoning provenance ("git blame for reasoning") `[L4]`

Keep three things independently inspectable and never conflate them:

1. **Intended behavior**: the current `spec/GLOSSARY.md`, Gherkin specs, and
   adopted Verus or sparing Lean laws.
1. **Implemented behavior**: current Rust code, types, tests, and gate receipts.
1. **Recorded provenance**: why a change was made when it was made.

Rules for provenance and mechanical commit validation:

- **Mechanical `cargo xtask commit-msg` gate (active in `cargo xtask ci`)**:
  `cargo xtask commit-msg [RANGE]` (defaulting to `d766ad76..HEAD` and wired
  into `cargo xtask ci` with `fetch-depth: 0`) validates every non-merge commit
  in the checked range, including SDLC and SOP commits:
    1. Reject any `[WIP]` subject prefix or subject that does not start with a
       closed `atomic-changes` verb (`<Verb> <summary>`).
    1. Require a `Task: <TASK-ID>` trailer whose ID exists in `plan.yaml`,
       while cleanly accepting optional `Generated-by:` trailers (and other
       standard Git trailers).
- **Publish-time history and `plan.yaml` cross-check**: before pushing or
  integrating into `main`, run `cargo xtask commit-msg` and `cargo xtask verify`
  to reject any remaining `[WIP]` commits, cross-check every commit's `Task:`
  trailer, and reconcile `plan.yaml` entries (`git_head_revision`,
  `git_prerequisites`, and `evidence`) against the rewritten atomic commits.
- Every published atomic commit message states **what** changed and **why** it
  changed.
- **Distinguish recorded reasoning from retrospective inference.** When
  investigating older code whose rationale was not recorded, label any
  reconstructed explanation explicitly as `inferred` alongside the evidence used
  (commits, tests, code), never as original intent.
- Follow portable `sdlc` §7 and `spec/PREFERENCES.md` for current-state
  documentation: active specs and docs describe `now`, Git history holds
  evolution (no checked-in ADR directories or historical snapshots on
  `main`), and `docs/plan-archive.yaml` stays strictly a machine-validated
  `commit-msg`/`plan_provenance` task-ID manifest.

## 4. Cross-branch visibility and plan-funneled coordination `[L4]`

Before the harness automates a message board, the `dag-chart` plan and task
handoffs serve as the shared visibility surface across all parallel efforts.

### Active task interfaces and overlap

- Each active task publishes its owned interfaces, new glossary terms, and key
  assumptions in its task metadata and handoff.
- At integration or review, the planner checks active and recent tasks for
  duplicate helpers, conflicting assumptions, or shared-concept drift.
- When overlap appears, make an explicit **converge or diverge** decision and
  record the reason rather than letting near-duplicate abstractions silently
  fork.

### Plan-funneled multi-angle coordination

Multiple independent contexts may examine and improve Symbiote in parallel from
different angles (for example, skills and docs, continuous DST hunters, product
code workers, and trailing code reviewers):

- **Funnel work through `plan.yaml` by default**: barring genuine emergencies,
  every specialist angle records new bugs, backfills, ratchets, and follow-up
  tasks in `plan.yaml` instead of landing unannounced product or ratchet
  changes directly on `main`. This keeps the main Symbiote coordinator aware of
  all pending work rather than letting changes appear out of thin air.
- **Explicit docs/skills worktree exception**: the dedicated skills and SDLC
  documentation context is authorized to maintain `skills/` and SDLC docs in
  its own Git worktree and fast-forward merge into `main` when ready. Keep that
  work scoped to skills and SDLC docs, and keep product or `xtask` work
  funneled through `plan.yaml` (until Symbiote itself routes docs and skills
  plan tasks to that context).

### Concurrent `plan.yaml` writes and dedicated plan commits

- **Tolerate concurrent writes via `dag-chart` locking**: all workers must
  tolerate external additions to `plan.yaml` from other angles. Perform every
  `plan.yaml` mutation through the `dag-chart` CLI, which serializes concurrent
  writes using its sidecar lock (`<canonical-plan>.lock`) and atomic
  replacement. Never hand-edit `plan.yaml` while other workers are active, and
  re-observe live `plan.yaml` state before acting.
- **Dedicated atomic commits for external plan additions**: the worker managing
  commits on `main` must notice `plan.yaml` additions written by other workers
  and record them in dedicated atomic commits (for example,
  `Add T-... to plan.yaml`). Never piggyback an unrelated `plan.yaml` addition
  into a commit created for another purpose.

### Archiving completed leaves into `docs/plan-archive.yaml`

The plan compiler (`crates/symbiote-plan/src/net_size.rs`) connects all first
tasks (roots with empty `depends_on`) through one synthetic `PlanFork` (at most
64 outputs, `MAX_OUTPUT_PLACES`) and joins all end tasks (leaves with no
dependents in `plan.yaml`) in one synthetic `PlanJoin` (at most 64 inputs,
`MAX_INPUT_PORTS`). Exceeding either 64-port bound breaks
`sym run-plan --filter all --dry-run` and live-plan tests across every branch.

- **Soft warning and hard gate**: `cargo xtask verify`
  (`xtask/src/verify_checks/plan_ports.rs::check_plan_yaml_port_budget`) counts
  first tasks (roots) and end tasks (leaves) in `plan.yaml`, prints a warning
  when either reaches the **48-task soft limit** naming the count and archive
  remedy, and fails closed above the **64-port hard limit**.
- **Archive procedure**:
    1. Select `status: completed` tasks in `plan.yaml` that have no pending or
       active transitive dependent remaining in `plan.yaml` (and are not
       referenced by any remaining task's `depends_on` or `git_prerequisites`,
       nor pinned by live-plan integration tests such as `T-RUN-PLAN-CLI`).
    1. Move those task entries losslessly from `plan.yaml` into
       `docs/plan-archive.yaml`, preserving every `evidence`, `evidence_waived`,
       `decision`, `depends_on`, and `git_*` field intact. Leave at most 32
       first tasks and at most 32 end tasks in `plan.yaml` so headroom stays
       well below the 48-task warning threshold.
    1. Verify global ID uniqueness, `HEAD`-ancestor OID provenance, and
       `Task:` trailer resolution across the union of `plan.yaml` and
       `docs/plan-archive.yaml` by running `dag-chart --file plan.yaml validate`,
       `cargo xtask verify`, `cargo xtask commit-msg`, and `cargo xtask test`.
    1. Commit the archive move in its own dedicated atomic `Move` commit
       (separate from code or SDLC doc edits).

## 5. Pre-finalization two-tier adversarial cross-model review `[L4]`

Compose portable `sdlc` (`references/recursive-improvement.md` §8) for the
general adversarial review, convergence, and normalization rules. Symbiote
enforces Dan's ratified **two-tier pre-finalization adversarial cross-model
review** before finalizing or merging any non-trivial `publishable` PR:

- **Everyday substantive `publishable` PRs (standard tier)**: run a
  pre-finalization parallel read-only review on `<base>..<head>` pairing an
  everyday-tier external reviewer from a different model family than the PR
  author (**Sol** via `codex` CLI or **Opus** via `claude` CLI) alongside a
  fresh **Neon** internal subagent, applying `code-review`, `git-review`,
  `atomic-changes`, `daas`, `sdlc`, `spec/PREFERENCES.md`, and
  `spec/GLOSSARY.md`. Fix every confirmed finding (recording explicit rationale
  for any rejected finding) and re-verify the fix with the reporting reviewer
  before normalizing history or merging via `cargo xtask merge-pr`. Optional
  trailing background reviews remain useful during fast foreground
  `trailblazer` iteration, but never replace the pre-finalization pass.
- **High-criticality `publishable` surfaces (frontier tier — identical-tree
  dual-adversarial `CLEAN` convergence)**: escalate both reviewers to frontier
  tier for **any parser, proc-macro, TCB/kernel seam, concurrency or state
  machine, persistence or wire format, or security/trust boundary
  workspace-wide** — specifically binding `symbiote-petri`,
  `symbiote-event-log`, `symbiote-context`, `symbiote-kernel`, `symbiote-plan`
  (parser and compiler), `symbiote-provider-contract`, persistence,
  wire-format, and durability modules in `symbiote-runtime` (such as
  `file_store`), and process, session-recovery, gate-loop, or
  security-boundary modules in `symbiote-adapter-cli` and `apps/symbiote`.
  Non-high-criticality surfaces outside those triggers (such as ordinary CLI
  flag parsing, help text, output formatting, docs and skills, ordinary test
  helpers, and non-parser `xtask` checks) stay on the standard everyday tier:
    1. **Adversary A (generative/empirical oracle)**: fresh frontier external
       reviewer from a different model family than the PR author (**Astra** via
       `codex` CLI or **Fable** via `claude` CLI) running scratch differential
       probes, fuzz harnesses, or asymptotic scaling benchmarks in an isolated
       temporary directory (never modifying the reviewed checkout), reporting
       only verified concrete reproducers alongside rubric findings.
    1. **Adversary B (analytical/grammar, sibling, and rubric auditor)**: fresh
       **Carbon** internal subagent auditing line-by-line against specs and
       grammars, state-space invariants, termination monotonicity, sibling
       files, and the full rubric pack (`code-review`, `git-review`,
       `atomic-changes`, `daas`, `sdlc`, `spec/PREFERENCES.md`,
       `spec/GLOSSARY.md`).
    1. **Stopping rule, circuit breaker, and normalization**: enforce `sdlc`
       §8 identical-tree `VERDICT: CLEAN` from both adversaries (run
       consecutively or in parallel on the exact same unchanged tree; any code
       edit resets both verdicts), the `>= 2` same-class recurrence redesign
       trigger (`T-ARCH-*` / `T-RATCHET-*`), and the 6-round hard operator
       pause. Intermediate convergence rounds may accumulate `fixup!` commits;
       after both adversaries return `VERDICT: CLEAN`, normalize unshared
       `fixup!` commits into atomic commits, assert `PRE_TREE == POST_TREE`
       (converged pre-rewrite `HEAD` vs. post-rewrite `HEAD`), verify
       `git-review` / `atomic-changes` hygiene on the final commit sequence,
       and reconcile `plan.yaml` OIDs prior to `cargo xtask merge-pr`.
- **Explicit trivial exemptions**: tracker-only task-registration PRs,
  cut-and-dry bug-hunter reproducer + task PRs (where a deterministic failing
  reproducer already proves the claim), purely mechanical typo fixes, and
  `provisional` spikes rely on mechanical gates rather than pre-finalization
  adversarial review.
- **Read-only, revision-pinned isolation**: give every reviewer an exact commit
  range (`<base>..<head>`) and keep it strictly read-only on the reviewed
  checkout and branch. Any scratch reproducer or probe runs in an isolated
  temporary directory; never let a reviewer edit files or run `rti --mutate`
  inside an active worker checkout.
- **Review focus**: center the review on the diff against `code-review`,
  `git-review`, `atomic-changes`, `daas`, `sdlc`, `data-modelling`,
  Gherkin/Verus contracts, `spec/GLOSSARY.md`, and `spec/PREFERENCES.md`,
  widening to surrounding invariants when a seam could be affected. For every bug
  fix, explicitly audit the bug-fix shift-left gate and twins check
  (`surface-hardening`, then `Types -> Proofs -> Lints -> Tests -> Prose` per
  `spec/PREFERENCES.md` Section 1): *"Which leftmost practical rung makes this
  bug unrepresentable (Types), proves its invariant (Proofs), blocks it
  statically (Lints), or verifies the remaining runtime behavior with
  regression tests (Tests) while reserving Prose for residual judgment, and
  did you update all twin stores, readers, or callers together?"* For `xtask`
  changes, also audit the parsing
  hierarchy in `spec/PREFERENCES.md` (structured parser over regex,
  `regex-lite` via `LazyLock<Regex>` over hand-rolled scanning loops, and
  `regex-review` rules for explicit ASCII classes, anchoring, and bounds).
  For any refactoring that establishes a reusable convention, check that the
  distinction is captured in `spec/PREFERENCES.md` (with provenance) or a
  mechanical gate so subsequent commits do not regress.
- **Advisory output, immediate plan capture, and pre-publication barrier**:
  reviewers return prioritized, evidence-backed findings, counterexamples, and
  questions rather than silently changing code or taking control of `plan.yaml`.
  As soon as any out-of-scope bug, weakness, or gap is found and verified (by a
  reviewer, worker, gate, or audit), immediately add it as a tracked task in
  `plan.yaml` with exact reproduction evidence and prerequisites so volatile
  chat context never has to remember it. Triage every finding before pushing,
  normalizing, or merging:
    1. **Unshared branch defect**: reproduce and fix confirmed findings on the
       unshared branch (folding fixes into the owning commit during atomic
       normalization), re-run diff-scoped RTI and `HEAD` gates, and re-verify
       with the reporting reviewer (or full identical-tree `CLEAN` convergence
       on frontier-tier surfaces).
    1. **Defect already on `main`**: keep the tracked `Fix` task in `plan.yaml`
       and repair it in its own atomic commit.
    1. **Recurring pattern or taste distinction**: record it in `plan.yaml` as
       a candidate preference, `xtask verify` check, or Clippy lint for the
       next `T-RATCHET-*` task (using `ast-grep` only as a one-off probe).

## 6. Recording engineering preferences (`spec/PREFERENCES.md`) `[L4]`

Make engineering judgments explicit and teachable instead of leaving them buried
in chat history:

- When a design or review choice reveals a recurring preference, capture a
  candidate entry in the handoff with:
    1. **Name and rule** — clear statement in `asd-ste100` Strict mode.
    1. **Origin** — motivating `Task:` ID or incident.
    1. **Distinction and expected outcome** — what bad pattern it prevents or
       what good property it preserves.
    1. **Revisit when** — concrete evidence or changed condition that would
       justify revising or retiring the preference.
    1. **Enforcement owner & status** — aligned with the five-rung ladder
       (`type`, `proof`, `clippy`, `xtask verify`, `test`, or `prose/rubric`),
       tagged explicitly as active or `planned (<TASK-ID>)` (`ast-grep` is
       probe-only, not a permanent CI owner).
- Carry the same **constraint provenance** (`stratum`, `origin_task`,
  `enforcement_owner`, and `Revisit when:`) on every residual entry in
  `spec/PREFERENCES.md`, every mechanical check in `xtask`, every workspace
  lint, `.cargo/clippy.toml` `disallowed-methods` descriptor, and
  `.cargo/deny.toml` descriptor, and every shrinking allowlist entry (failing
  closed whenever a `revisit_when` task ID is already `status: completed` in
  `plan.yaml`) so rules never fossilize after their founding assumption changes.
- **Per-iteration preference capture and shift-left graduation**: capture newly
  exposed engineering preferences on every iteration in task handoffs, evaluate
  each preference along the same unified five-rung shift-left ladder in
  `spec/PREFERENCES.md` Section 1 (`Types -> Proofs -> Lints -> Tests -> Prose`,
  using `ast-grep` only as a one-off probe before writing `xtask verify` code),
  and once a preference is 100% mechanically enforced with readable prose
  metadata inside its enforcing tool, graduate it out of `spec/PREFERENCES.md`
  to shrink worker pre-context while keeping the full union readable via
  `cargo xtask preferences`.
- **Periodic full-union alignment and contradiction audits**: run
  `cargo xtask preferences` (optionally scoped with
  `--stratum <L4|L3|L2|L1>`) during `T-RATCHET-*` milestones to inspect the
  complete prose union (`Deterministic Tools U Residual Prose`) without reading
  Rust implementation code. Surface tensions or contradictions between rules,
  escalate policy trade-offs to Dan, and record resolved trade-offs as concrete
  value case studies (stating the competing rules, the chosen resolution, and
  the `Revisit when:` trigger).
- Dan explicitly ratifies candidate preferences before they enter
  `spec/PREFERENCES.md` as active policy. Usually observe a judgment recur
  before generalizing a single incident into a standing rule.
- Treat personal preference as the final tiebreaker only after stating
  alternatives, criteria, and evidence.

## 7. Automating lints: Clippy, `xtask verify`, and `ast-grep` probes `[L4]`

Compose portable `sdlc` (`references/recursive-improvement.md` §5) for the
probe-first flag-and-fix promotion ladder. Symbiote binds it as follows (with
`dylint` kept retired):

- **Ratchet Clippy upward to the max**: enable strict workspace lint groups
  (including `pedantic`, `nursery`, and earned `restriction` lints) and turn
  them up incrementally as code complies.
- **Use `#[expect(..., reason = "...")]` over bare `#[allow(...)]`**: prefer
  Rust 2024 `#[expect(..., reason = "...")]` with a concrete reason so stale
  lint suppressions fail automatically once fixed. For substantial inherited
  debt, keep an explicit finite allow-list while failing all new violations,
  and remove allow-list entries as soon as they stop firing.
- **No silent fallback or error swallowing**: never swallow a fallible `Result`
  (such as `EventLogStore::load_snapshot()` or domain `try_new` constructors)
  with `.unwrap_or_default()`, `.unwrap_or(dummy)`, or `.ok().unwrap_or(...)`
  in production code or tests to evade `clippy::unwrap_used` or mask invalid
  state. Propagate errors with `?` or fail loudly, and graduate recurring
  patterns into built-in Clippy (`clippy.toml` `disallowed-methods`) or
  `cargo xtask verify` checks.
- **Prefer compiler-enforced boundaries over custom AST scanners**: before
  writing a new `syn` or text scanner in `xtask`, check whether Rust module
  visibility, a sealed constructor token, a `verin` type, or a built-in Clippy
  lint (`clippy.toml` `disallowed-methods` / `disallowed-types`) can reject the
  violation at compile time with less maintenance mass.
- **Probe with `ast-grep`, enforce natively in `xtask verify`**: treat
  `ast-grep` strictly as a fast one-off discovery probe (plus existing opt-in
  `cargo xtask primitive-audit`) to test `<fix-commit>~1` and confirm real
  matches exist before investing effort in writing permanent native Rust
  (`syn`) code. Once a pattern is confirmed and cannot be expressed cleanly via
  Rust types or built-in Clippy lints, encode the permanent check natively in
  `cargo xtask verify` rather than maintaining a permanent `ast-grep` CI lint
  registry.
- **Check-only blocking CI and opt-in auto-fix**: keep `cargo xtask lint` and
  `cargo xtask verify` check-only (blocking) in CI without mutating trees.
  Whenever a Clippy lint (or safe native rewrite) has a deterministic,
  semantics-preserving repair proven against `<fix-commit>~1` or a fixture
  (compile + lint + regression test pass), run `cargo clippy --fix` first in
  dev or fixup lanes before escalating to LLM edits and verify the diff through
  normal gates. When a safe auto-fix is not possible, fail the lint or check
  with a clear diagnostic explaining the violated rule and expected fix.
- **Staged adoption (for every new Clippy lint or `xtask verify` check)**:
    1. Run the candidate rule in **advisory** mode across the whole codebase to
       calibrate false positives and true boundaries.
    1. Backtest it against the historical defective or unwanted code state where
       feasible to prove it catches the target pattern.
    1. Fix existing violations (or record an explicit finite allow-list).
    1. Enable the rule as **blocking** across the whole codebase in its own
       atomic commit, separate from product feature work.
- **Keep verification tiered and pinned**: pin explicit Rust and tool versions
  (never `latest`), keep the everyday dev check loop fast, and wire heavier
  checks cleanly into bounded verification gates.

## 8. Verify every artifact class `[L4]`

Apply the same verification mindset to non-code artifacts as to Rust code.
Whenever you add or change an artifact class (skills, specs, glossary,
preferences, docs, or configs), ask: **"How do we verify this
deterministically?"**

- **Zero unowned invariants (deterministic or documented)**:
    1. **Deterministic check**: encode every mechanical structural rule in
       `cargo xtask verify` (or a focused fast `cargo xtask` subcommand).
    1. **Documented pre- or post-context check**: if an invariant cannot be
       checked deterministically yet, document it explicitly in the owning
       skill, checklist, rubric, or `spec/PREFERENCES.md` and state where it is
       enforced: **pre-context** (loaded into the fresh worker's task contract
       or skill checklist before execution), **post-context** (audited during
       `read-back`, diff review, or planner intent review before integration),
       or both.
    1. Keep documented non-deterministic checks visible as future promotion
       candidates whenever a reliable mechanical signal becomes practical.
- **Concrete example (`skills/`)**:
    1. Every skill directory under `skills/` starts with `symbiote-` and
       contains `SKILL.md`.
    1. Every `SKILL.md` has valid YAML frontmatter whose `name` matches its
       directory name, with non-empty `description` and `metadata.version`.
    1. Every skill in `skills/` is indexed in `skills/README.md`, and
       `skills/README.md` lists no missing skills.
    1. Every relative Markdown link across `skills/` (and `docs/` / `spec/`)
       resolves to an existing target.
- **Concrete example (`spec/` and `docs/`)**:
    1. `spec/GLOSSARY.md` has unique canonical terms with an explicit `Scope`
       column and zero duplicate entries.
    1. Trace IDs referenced in `.feature` files bind to executable tests
       (`#[test]` or `proptest!`, never bare comments) with zero dangling
       references.
    1. Every `cargo xtask <cmd>` cited in `AGENTS.md`, `docs/`, `spec/`, and
       `skills/` parses as a real `TaskCommand` unless explicitly labeled
       `planned (<TASK-ID>)`.
    1. Crate lists, port inventories, and Verus-verified crate tables in
       `docs/architecture.md` and `docs/verification.md` stay synchronized
       with `Cargo.toml` and `PUBLIC_TRAIT_MANIFEST` (verified mechanically or
       generated rather than hand-maintained as parallel copies).
    1. Every `completed` task in `plan.yaml` and `docs/plan-archive.yaml` has a
       `git_head_revision` OID that is an ancestor of `HEAD` and a non-empty
       string `evidence:` (or explicit `evidence_waived:` reason, accepted by
       both `symbiote-plan` and `xtask`) with every contract clause either
       delivered or split to a named follow-up task.
    1. `plan.yaml` stays within the 64-port `PlanFork` / `PlanJoin` limit
       (warning at 48 first tasks or end tasks via
       `check_plan_yaml_port_budget`), with historical completed leaves
       compacted into `docs/plan-archive.yaml`.
- **Current-state documentation (`sdlc` §7):** enforce `now`-only prose across
  checked-in docs on `main` (such as `README.md`, `AGENTS.md`,
  `docs/architecture.md`, `docs/verification.md`, `spec/GLOSSARY.md`,
  `spec/PREFERENCES.md`, `spec/features/*.feature`, `skills/*`; short
  `planned (<TASK-ID>)` rule tags stay valid) through PR review and deletion of
  historical-snapshot allowlists rather than regex linters over prose dates or
  tense. Track planned work only in `plan.yaml`, keep `main` free of new ADR
  directories or dated snapshots (Git holds history), and keep
  `docs/plan-archive.yaml` strictly as a machine-validated task-ID manifest.
- **Verifier honesty**: every `cargo xtask verify` status message and check
  name must state the exact scope it actually inspects. Never print
  `AST hygiene` for a substring scan or `TCB manifest` for a file-existence
  check.
- **Keep checks fast and proportionate**: run structural artifact verifiers in
  the fast dev loop (`cargo xtask verify`) so drift fails immediately in
  milliseconds.

## 9. The recursive SDLC improvement ratchet `[L4]`

Treat every friction point, repeated correction, or escaped defect as empirical
input to the SDLC itself:

1. **Capture during work (durable, non-blocking)**: workers log friction,
   exposed preferences, and candidate Clippy/`xtask verify` rules in section 5
   of their handoff (or explicitly record `none observed`) without stopping
   bounded product work (unless a verification failure triggers stop-the-line).
   Persist non-empty candidates into `plan.yaml` follow-up notes or tasks so
   they survive ephemeral worker chat.
1. **Fan out async sibling sweeps and escalate clusters (`sdlc` §§ 2, 6)**:
   after landing any confirmed production bug fix, register a decoupled
   `T-SWEEP-*` task in `plan.yaml` via `dag-chart` for an isolated `dag-chart`
   or `trailblazer` worker to run a disposable `ast-grep` probe backtested at
   `<fix-commit>~1` (closing cleanly with query witness if zero siblings match
   within `<5 min`). When any bug class trips the `>= 2` circuit breaker
   (confirmed siblings, review-round recurrences in the same class or helper,
   or ad-hoc lint exclusions), register a `T-ARCH-*` or `T-RATCHET-*`
   escalation task in `plan.yaml` to tighten `verin` types or Verus proofs,
   retire superseded Tier 1/2 checks via `Revisit when:`, and pass isolated
   per-public-function `cargo xtask rti` (100.00% 4-axis coverage per suite
   and 0 survivors) before task closure.
1. **Run a post-milestone SDLC Ratchet task**: schedule an explicit
   `T-RATCHET-*` task in `plan.yaml` at the end of every vertical-slice
   milestone to aggregate friction across tasks and promote recurring patterns.
   Do not generalize a one-off annoyance into a permanent rule unless the
   consequence is severe.
1. **Validate with a historical worktree backtest**: after any bug is found and
   fixed (per `surface-hardening` and `daas`), ask what earlier detection
   technique (DST generator/fault/oracle, unit or property test strategy, Verus
   law, `xtask verify`, `ast-grep`, or Clippy) could have caught that class of
   failure before it escaped, then test the hypothesis empirically:
    1. Create a temporary detached Git worktree at the commit immediately prior
       to the fix (`git worktree add --detach <tmp-wt> <fix-commit>~1`), before
       the new regression test and fix existed.
    1. Apply only the candidate earlier-detection technique inside `<tmp-wt>`
       and run it against the historical defective state.
    1. Record the exact failure output (or negative result) and remove the
       temporary worktree (`git worktree remove <tmp-wt>`).
    1. If the backtest exposes the bug cleanly (without contrived hindsight),
       immediately add a tracked task to `plan.yaml` citing `<fix-commit>~1`
       and the observed witness so the technique is folded into the repo and
       SDLC. If it fails to expose the defect, discard or refine the hypothesis
       instead of adding ceremonial checks.
1. **Graduate proven DST oracles into types and proofs**: treat the DST as an
   invariant discovery engine, not only as a gate. When a DST oracle holds
   across thousands of seeds and expresses a real system invariant (such as
   cancel lineage or report ordering), promote that law into a tighter `verin`
   type, closed lifecycle enum or typestate, or Verus invariant. Retain a cheap
   compile-time or construction-time witness in the DST as a graduation exit
   check, and delete the runtime oracle check only once mutation testing proves
   the type or proof makes it redundant. When tightening a type causes an
   existing bug to fail compilation, land the tighter type and the fix together
   in one atomic commit rather than adding an ad-hoc runtime check.
1. **Promote SDLC rules leftward to the narrowest durable owner** along the
   unified five-rung shift-left ladder in `spec/PREFERENCES.md` Section 1
   (`Types -> Proofs -> Lints -> Tests -> Prose`):
    1. **Types**: compiler/type constraint, sealed visibility, or `verin`
       domain/model/closed-set invariant.
    1. **Proofs**: inline Verus `requires`/`ensures`/`type_invariant` or
       sparing Lean proof.
    1. **Lints**: built-in Clippy lint or native `syn` `xtask verify` check
       (moves clean structural checking out of prompt text).
    1. **Tests**: isolated unit/property test, `cargo xtask rti` mutation
       ratchet, or DST oracle.
    1. **Prose**: focused method skill (`data-modelling`, `atomic-changes`,
       etc.) or `spec/PREFERENCES.md` when judgment remains and cannot yet be
       mechanized. Reserve this SOP (`SKILL.md` / `references/`) strictly for
       cross-skill composition and Symbiote-local bindings.
1. **Ratify and version**: Dan explicitly approves new policy rules before they
   become blocking. When governing meaning, ranking, or assurance changes, bump
   `metadata.version` in `SKILL.md` and run `read-back` on the updated SOP to
   confirm a fresh agent interprets it faithfully.
1. **Prune and compact what stops paying rent**: pair `T-RATCHET-*` milestones
   with deliberate compaction — remove or simplify SOP rules, lints, duplicate
   domain types, unwired speculative modules, obsolete `verus_keep_ghost`
   splits, and oversized single-file monoliths whose working-set and
   maintenance cost exceeds the value they deliver.
