# Tiered Verification Gates and RTI Feedback Loop

Match verification to the exact lifecycle trigger. Do not over-verify during
rapid edits, and never skip required deeper verification before a `publishable`
commit, PR handoff, or periodic drift audit.

## 1. Trigger-to-Gate Matrix `[L3]`

| Trigger | Run These Gates | Do Not Run Here |
| --- | --- | --- |
| **Inner edit loop** (rapid iteration on one type or function) | Narrowest targeted check: `cargo xtask check`, targeted `cargo nextest run` (or `cargo test --doc` for doctests), or single-function RTI (`--function <REL_FILE_PATH> <MOD_PATH::FN_NAME>`). | `cargo xtask ci`, full `coverage`, `rti-all`, `dst-cov`. |
| **`provisional` / `[WIP]` / convergence `fixup!` checkpoint** (exploratory or intermediate review-loop commit on an unshared task branch) | Fast dev loop only: `cargo xtask fmt-check`, `cargo xtask check`, `cargo xtask lint`, targeted `cargo xtask test`, `cargo xtask docs` (if Markdown changed). | `coverage`, `rti --mutate`, `rti-all`, `dst-cov`. |
| **`publishable` commit / hardening closure** (every retained atomic commit and every `publishable` `T-SWEEP-*`, `T-ARCH-*`, or `T-RATCHET-*` task closure) | 1. Fast dev loop: `cargo xtask fmt-check`, `cargo xtask lint` (including exhaustive enum matching in `symbiote-sim`), `cargo xtask verify` (port parity, composition-root isolation, `@DST` tag linkage, and `check_blackbox_unit_prop_imports` public-API test import enforcement), `cargo xtask docs` (if Markdown changed). 2. Formal checks: `cargo xtask verus` (if domain types or proofs changed) and sparing Lean check (if Lean changed). 3. Diff-scoped isolated RTI: `cargo xtask rti` (or `"$RTI_BIN" --coverage --mutate`) on added/changed public functions (each function reaches 100.00% 4-axis coverage and 0 survivors under its own unit suite alone and its own property suite alone). | Full-workspace `rti-all`, `dst-cov`, `dst-mutants` (unless explicitly requested). |
| **Pre-push / PR / milestone `HEAD` gate** (branch ready to push or integrate into `main`) | Full `HEAD` bar: `cargo xtask ci` (including bounded `symbiote-sim` tracks under `.config/nextest.toml` seed windows), `cargo xtask coverage` (enforcing strict 100.00% 4-axis coverage across both the workspace and standalone `xtask`), `cargo xtask doc-build`, `cargo xtask deny`, `cargo xtask verus`, sparing Lean (where adopted), zero `[WIP]` or `fixup!` commits, valid `Task:` trailers, reconciled `plan.yaml`, and pre-finalization two-tier adversarial cross-model review (`recursive-ratchet.md` §5: standard tier **Sol**/`codex` or **Opus**/`claude` + fresh **Neon** on everyday substantive `publishable` PRs; frontier tier **Astra**/`codex` or **Fable**/`claude` + fresh **Carbon** with identical-tree dual-adversarial `VERDICT: CLEAN` convergence and unshared-branch `PRE_TREE == POST_TREE` normalization on high-criticality surfaces; exempting tracker-only task-registration PRs, cut-and-dry bug-hunter reproducer + task PRs, mechanical typo fixes, and `provisional` spikes). Push verified branches to `dkubb/${verb}/${slug}` and watch hosted Linux CI without blocking downstream fan-out; fast-forward `main` once CI is green. | Heavy fuzzing or full-workspace mutation sweeps inside `cargo xtask ci`. |
| **Periodic / explicit deep audit** (drift check, DST plateau check, release hardening, or requested audit; continuous DST hunts start or restart only on an explicit instruction from Dan per [`dst-hunt-loop.md`](dst-hunt-loop.md)) | `cargo xtask rti-all`, `cargo xtask dst` (isolated `target/dst-sweep` deep multi-seed sweep runner with `--profile`, `--start-seed`, `--seeds`, `--trials`, `--seed-tracks-only`, `--filter`), `cargo xtask dst-canary` (opt-in planted-defect hunter canary across kernel, file store, and app tracks), `cargo xtask dst-cov` (isolated target dir running `sim_scenarios` via `cargo llvm-cov nextest` to measure DST coverage plateaus), `cargo xtask dst-mutants` (diff-scoped `cargo mutants` against `sim_scenarios` in isolated `target/dst-mutants`), `cargo xtask primitive-audit`. | Never run on every edit or wire into ordinary `cargo xtask ci` or `pre-push`. |

Rules:

- **Test runner split**: `cargo xtask test`, `cargo xtask coverage`, and
  `cargo xtask dst-cov` execute non-doc test suites via `cargo-nextest` (pinned
  to `0.9.152` in CI and configured by `.config/nextest.toml` with
  `retries = 0`). Doctests continue running via `cargo test --workspace --doc`
  because `cargo-nextest` does not execute doctests.
- **GitHub Actions lockfile verification**: whenever `.github/workflows/*.yml`
  or `.yaml` changes, regenerate `.github/workflows/actions.lock` via
  `gh actions-lock` and verify both `gh actions-lock --verify` and
  `cargo xtask verify` pass (explicit version tags backed by `actions.lock`,
  zero floating `@main`/`@master`/`@latest` refs, and zero `-latest`/`:latest`
  runner or image tags).

- **Gate honesty (active vs. planned)**: a command is only a gate when it exits
  non-zero on threshold violation by default (for example, `cargo xtask coverage`
  must parse `--json --summary-only` and fail non-zero on any missed region,
  function, line, or branch by default, requiring an explicit opt-in flag for
  any temporary ratified relaxation). Never document unimplemented commands,
  lints, or checks in present tense in `AGENTS.md`, `spec/`, `docs/`, or
  `skills/` — mark them explicitly as `planned (<TASK-ID>)` until mechanically
  enforced.
- **Completion evidence and clause-complete closure**: before marking any
  `publishable` task `completed` in `plan.yaml`, audit every clause in its
  contract. Every clause must be delivered (with verified reachable
  `git_head_revision` OIDs, host platform, and exact executed results for `ci`,
  4-axis `coverage`, `verus`, and diff-scoped `rti` with 0 survivors, or an
  explicit ratified exception) or explicitly split into a named follow-up task.
- **Pipelined Linux CI staging branches (PR-backed)**: Linux CI
  (`.github/workflows/ci.yml`, triggered on `pull_request` and
  `workflow_dispatch` with no duplicate `push` run on `main`) is the
  authoritative cross-platform verification gate covering Linux-only
  process-containment paths (`target_os = "linux"`), but remote CI latency must
  not stall parallel fan-out. Push ready batches to named staging branches
  (`dkubb/${verb}/${slug}`) and open a GitHub pull request against `main` (or
  a stacked base branch) following `.github/CONTRIBUTING.md` so `pull_request`
  CI runs automatically and tracks the branch, commits, and checks in GitHub.
  Continue running downstream parallel worktrees ahead while CI executes. Once
  the PR's CI checks turn green, run
  `cargo xtask merge-pr <PR> [--base <BRANCH>] [--dry-run]` to fail-closed
  verify PR state, mergeability, required branch-rule checks, exact head SHA,
  and strict fast-forward ancestry (including `dag-chart` merge commits joining
  parallel streams) and push `<head_sha>:refs/heads/<base>` **before** deleting
  the remote staging branch so GitHub automatically marks the PR as `Merged`
  and links `#N` on base-branch commits without rewriting SHAs or triggering
  duplicate CI runs. If CI fails on an unmerged PR branch, reproduce the
  failure, find the owning commit that caused it, fix it there, rebase the later
  commits and dependent unmerged branches, push with `--force-with-lease`, and
  repeat until green before fast-forwarding the base branch (never add fix-up
  commits on top of a failing commit).
- **Minimal-DAG merge topology (`dag-chart` alignment)**: across arbitrary base
  branches (`main -> child -> grandchild`), preserve minimal non-redundant DAG
  history without rewriting **already-published history** (commits on `main` or
  another shared base branch, not commits on an unmerged PR branch):
    - When `base_oid = origin/<base>` is already an ancestor of `feature_head`
      (base did not move), fast-forward directly to `feature_head` with no
      merge commit; fail closed on redundant merge commits where one parent is
      already an ancestor of another.
    - When `base_ref` and `feature_head` diverged (or when joining two or more
      prerequisite branches), require `HEAD` to be a genuine non-redundant
      local merge commit with exact parent order `[base_oid, feature_head]`
      (`parent_1 == base_oid`, `parent_2 == feature_head`, neither parent an
      ancestor of the other; never GitHub UI merge commits and never reversed
      foxtrot merges). If `origin/<base>` moves while CI runs, reset the
      integration branch to the new `base_oid` and re-merge the original
      `feature_head` rather than stacking merge-on-merge.
    - Permit rebasing an unmerged PR branch to fold a CI fix into the commit
      that caused it (reproduce, find the owning commit, fix it there, rebase
      the later commits and dependent unmerged branches, push with
      `--force-with-lease`, and repeat until green — never add fix-up commits
      on top of a failing one), to reduce overall diff size, or to rewrite
      unshared `[WIP]` checkpoints into atomic commits.
- **Ancestor-gated pipelined CI**: run gates on branch `HEAD` on push, and on
  failure bisect and fold the fix into the owning commit on the unmerged PR
  branch. Never push new commits onto a branch while a parent build is failing;
  pushing new commits while a parent build is still running is permitted
  (`.github/workflows/ci.yml` cancels the superseded PR run via
  `cancel-in-progress`). Never treat `cancelled` as passed on its own (and
  never accept `cancelled` on `origin/<base>`); accept a cancelled run on an
  intermediate ancestor commit strictly inside `base..HEAD` only when a later
  commit containing it (`HEAD`) passed all required checks (including that
  check). Any real failure or still-running ancestor build always blocks
  merging, even if descendants finish running.
  `cargo xtask merge-pr <PR> [--base <BRANCH>]` enforces all four checks
  fail-closed for any target base branch: (1) zero redundant merge commits in
  `base..HEAD`, (2) `parent_1 == origin/<base>` whenever `HEAD` is a merge
  commit, (3) green CI on `HEAD` and passing (or strictly superseded-cancelled)
  builds across ancestor and prerequisite commits in the merge range with zero
  real failures or still-running builds, and (4) exact-SHA fast-forward push
  only while `origin/<base>` remains unchanged.
- **Canonical branch naming (`dkubb/${verb}/${slug}`)**: name every task,
  worktree, and CI staging branch `dkubb/${verb}/${slug}`, where `${verb}` is
  drawn from the closed nine-verb set (`remove`, `fix`, `move`, `rename`,
  `refactor`, `change`, `add`, `upgrade`, `downgrade`) and describes the main
  point of the branch matching `${slug}`.
- Never silently weaken a gate, skip a required tier check, or add
  `#[coverage(off)]` to force a green run.
- If a required tool is unavailable in the environment, stop and report the
  exact missing tool and skipped scope rather than claiming the gate passed.

## 2. Development and Commit Strategies `[L1]`

Published history on `main` (the true branch) must always meet the
`publishable` bar (zero `[WIP]` or `fixup!` commits, per-commit diff-scoped
RTI, full `HEAD` gates, and reconciled `plan.yaml`). In-progress work on
unshared task branches may use any of three strategies:

1. **Strategy A — Direct Atomic Loop**: work step by step and create an
   `atomic-changes` commit whenever verified progress is made and diff-scoped
   RTI passes for the added or changed functions. Run the full `HEAD` gate
   prior to push or integration.
1. **Strategy B — `[WIP]` Checkpoint to Atomic Reconstruction**:
    1. Commit incremental `[WIP] ...` progress checkpoints on the unshared task
       branch until a useful unit is ready.
    1. Run the full `HEAD` gates and fix any failures that arise.
    1. Have a subagent (or normalization pass) rewrite the `[WIP]` commits into
       canonical `atomic-changes` commits with zero `[WIP]` subjects remaining.
    1. Verify the rewrite before publishing: confirm the final `HEAD` tree is
       byte-for-byte identical to the pre-rewrite `HEAD`, run diff-scoped RTI
       (`cargo xtask rti --jobs 4 --verbose HEAD`) at each rewritten commit in
       a clean checkout (for example via `git rebase -x`, ensuring
       `working_tree` matches that commit's Git tree), and pass full `HEAD`
       gates prior to push. If a deeper gate fails on `HEAD`, reproduce the
       bug, fold the fix into the commit that introduced it, continue the
       rebase, and re-run full `HEAD` gates. Cross-check and reconcile
       `plan.yaml` (`git_head_revision`, `git_prerequisites`, task IDs, and
       `evidence`) against the new atomic commits.
1. **Strategy C — `trailblazer` Pipelined Lanes** (compose the `trailblazer`
   skill for full lane mechanics):
    1. **Trailblazer lane (fast foreground)**: outlines feature shapes,
       Gherkin-first specs, `verin` types, and happy-path plus design-defining
       boundary tests at inner-loop speed. Never blocked by slow coverage,
       mutation, or drift sweeps (while still respecting safety, repo rules,
       and lane worktree isolation).
    1. **Trailing review and verification lane**: runs optional background
       read-only reviewers and mid-tier gates behind the trailblazer, returning
       findings and OID-targeted fixes; pre-finalization two-tier adversarial
       cross-model review (`recursive-ratchet.md` §5) still gates final
       normalization and merge.
    1. **Fixup and backfill lane**: fills slow-gate gaps in its own worktree
       (100.00% 4-axis coverage, `mod proptests`, diff-scoped RTI mutation
       survivors, `@TAG` parity, and cross-cutting corrections) as OID-targeted
       `fixup!` commits.
    1. **Fold and atomic reconstruction lane**: folds audited fixups or
       rewrites `[WIP]` commits into canonical `atomic-changes` history with a
       byte-identical final tree, passing per-commit diff-scoped RTI and full
       `HEAD` gates.
    1. **Integration coordinator**: advances `main` promptly and only to
       folded, per-commit-proven atomic commits (zero `[WIP]` or `fixup!`
       commits), then reconciles `plan.yaml` so the trailblazer rebases onto
       freshly proven history.

## 3. Environment Configuration (OSS-Safe) `[L3]`

Compose portable `sdlc` (`references/verification-and-testing.md` §§ 3, 5, 8)
and the public [rust-test-isolator](https://github.com/dkubb/rust-test-isolator)
guide ([`SKILL.md`](https://github.com/dkubb/rust-test-isolator/blob/main/SKILL.md))
for the general `rti` isolated coverage and mutation workflow, exit
`0`/`1`/`2` semantics, and black-box standalone test-suite target. This file
binds only Symbiote's exact commands, environment variables, and transitional
layout rules.

Resolve local binaries via `PATH` or environment variables. Never hardcode
machine-specific paths in repository files or scripts:

```bash
export RTI_BIN="${RTI_BIN:-rti}"
export RTI_MUTANTS="${RTI_MUTANTS:-cargo-verus-mutants}"
```

- `RTI_BIN` points to a `verin`-compatible `rti` binary.
- `RTI_MUTANTS` points `rti --mutate` at `cargo-verus-mutants` (or another
  configured mutation engine). Prefer `cargo xtask rti` / `cargo xtask rti-all`
  (which forward extra flags directly to `"$RTI_BIN" --coverage --mutate` and
  automatically set `PROPTEST_DISABLE_FAILURE_PERSISTENCE=1`, Symbiote's pinned
  `RTI_COVERAGE_TOOLCHAIN`, and `RTI_MUTANTS`); when invoking `"$RTI_BIN"`
  directly (for example coverage-only `--all-functions` or `--capture-parent`),
  export `RTI_BIN`, `RTI_MUTANTS`, `RTI_COVERAGE_TOOLCHAIN`, and
  `PROPTEST_DISABLE_FAILURE_PERSISTENCE=1` as needed.
- **Never run two `rti --mutate` commands concurrently in the same checkout**,
  and finish all file edits before invoking `rti` (wait for it to exit before
  editing again) because in-place source mutation and workspace file watching
  collide with concurrent edits.

## 4. Required Rust Test Structure (Zero Incidental Coverage) `[L1]`

Portable `sdlc` (`references/verification-and-testing.md` §§ 3, 5) owns the
general zero-incidental-coverage rule and black-box standalone `[[test]]`
suite target (`tests/unit` and `tests/property`). In Symbiote's current
transitional layout, each `src/<mod>.rs` mounts out-of-line suites via
`#[cfg(test)] #[path = "../tests/unit/..."] mod tests;` **before**
`#[cfg(test)] #[path = "../tests/property/..."] mod proptests;` (so `--lib`
compiles both suites under `<mod>::tests::*` and `<mod>::proptests::*`), and
every public production function must reach 100.00% 4-axis coverage and 0
mutation survivors independently under its own unit suite alone and its own
property suite alone:

- In every Rust source file, place `mod tests` **before** `mod proptests`.
- Mirror the function's path under both modules:
    - Free function `foo` maps to `mod tests { mod foo { ... } }` and
      `mod proptests { mod foo { ... } }`.
    - Inherent method `Type::bar` maps to
      `mod tests { mod type_snake { mod bar { ... } } }` (same under
      `mod proptests`).
    - Trait method `<Type as Trait>::baz` maps to
      `mod tests { mod type_snake { mod trait_snake { mod baz { ... } } } }`,
      omitting the repeated segment when trait and method share a name (for
      example, `foo::default`, `foo::from::u8`); non-nominal owners use
      `array`, `slice`, `unit`, and `tuple_N`.
- **Shared test helpers (`mod test_support`):** Place shared fixtures and test
  helpers inside `mod test_support` — never as free `#[cfg(test)] fn` items at
  module scope (which `rti` rejects as unowned executables).
- **Visibility rule:** Private helpers and `pub(crate)` helpers must reach
  100.00% coverage and 0 mutation survivors through their crate's public API
  callers (no directly named test module for private helpers, and RTI rejects
  directly named test modules for `pub(crate) fn` in `lib.rs`). In legacy
  allowlisted white-box modules only, a crate-internal helper can be defined as
  `pub fn` inside a private submodule (`mod helpers;`) and re-exported with
  `pub(crate) use helpers::...;` in `lib.rs`.
- **Out-of-line test layout policy (phased wave migration, RTI-verified):**
  keep extracted crate tests under `./tests/unit/`, `./tests/integration/`, and
  `./tests/property/` (never ad-hoc `*_test.rs` siblings), and migrate crates
  off transitional `#[path]` mounts onto standalone external `[[test]]`
  binaries (`tests/unit/main.rs` + `tests/property/main.rs`) in waves under
  `T-REFACTOR-EXTERNAL-BLACKBOX-RTI-TESTS` (unblocked after `rti 0.1.0`
  `2a631a86` fixed `CARGO_ENCODED_RUSTFLAGS=--cap-lints allow` in `harness.rs`
  and passed live `--coverage --mutate` on `symbiote-babl` external `[[test]]`
  binaries).
- **Transitional `#[path]` bridge (`cargo xtask verify`
  `check_blackbox_unit_prop_imports`, `active`):** while
  `T-REFACTOR-EXTERNAL-BLACKBOX-RTI-TESTS` migration waves are in progress, all
  unit and property tests remaining under `#[path]` mounts in
  `crates/*/tests/{unit,property}/` and `apps/*/tests/{unit,property}/` must
  import strictly through the owning crate's public API
  (`use <crate_name>::...;`, enabled inside `--lib` via
  `#[cfg(test)] extern crate self as <crate_name>;`) with zero escaping
  `super::`, `crate::`, or crate-private root imports. Existing legacy
  white-box test files are tracked in the finite shrinking allowlist
  `BLACKBOX_UNIT_PROP_IMPORT_ALLOWLIST` in
  `xtask/src/verify_checks/blackbox_imports.rs` (zero entries for
  `crates/symbiote-babl`), which fails closed whenever an allowlisted file is
  cleaned or removed.

## 5. RTI Commands `[L1]`

Follow portable `sdlc` (`references/verification-and-testing.md` §§ 5, 8) and
public [rust-test-isolator `SKILL.md`](https://github.com/dkubb/rust-test-isolator/blob/main/SKILL.md)
for general RTI discipline (zero-mutant accounting, inspecting survivor source
diffs, separating pre-existing coverage backfills into prior commits, and
lifecycle tiering). Pass `--jobs 4` as the practical concurrency default across
RTI commands:

Working-diff pre-commit gate (every function changed in the working tree
relative to `HEAD`):

```bash
cargo xtask rti --jobs 4
# or directly:
"$RTI_BIN" --jobs 4 --coverage --mutate
```

Commit-scoped or range checks (single committed revision with skipped-file
diagnostics, or machine-readable JSON over a closed `A..B` or open-ended `A..`
working-tree range — use these rather than bare `cargo xtask rti` once changes
are already committed):

```bash
cargo xtask rti --jobs 4 --verbose HEAD
# or directly:
"$RTI_BIN" --jobs 4 --coverage --mutate --verbose HEAD
"$RTI_BIN" --jobs 4 --coverage --mutate --json <A>..<B>
"$RTI_BIN" --jobs 4 --coverage --mutate --json <A>..
```

Note that commit or range selectors choose **which functions** to check from
the requested revision(s) while executing against the **current working
checkout**; to certify an intermediate commit, check out that exact commit in a
clean checkout (matching `working_tree` to the commit's Git tree) before
running `rti`.

Target one added or changed function sequentially during iteration:

```bash
cargo xtask rti --jobs 4 --function <REL_FILE_PATH> <MOD_PATH::FN_NAME>
# or directly:
"$RTI_BIN" --jobs 4 --coverage --mutate \
  --function <REL_FILE_PATH> <MOD_PATH::FN_NAME>
```

Pass the workspace-root-relative `<REL_FILE_PATH>` (for example
`crates/symbiote-petri/src/net.rs`) and **module-qualified** name (for example
`net::PetriNet::try_new`, not a bare function name). `rti` normalizes
whitespace inside generic type arguments when matching `--function` targets
(for example `Foo<A, B>` and `Foo<A,B>`).

Periodic or pre-push full-workspace drift audits:

```bash
cargo xtask rti-all --jobs 4
# Coverage-only workspace audit (parallel + fail-fast):
"$RTI_BIN" --coverage --all-functions --jobs 4 --fail-fast
```

Parent-commit compiler evidence (`--capture-parent` / `RTI_PARENT_EVIDENCE`):
only needed when an exit-`2` event log explicitly requests parent compiler
evidence (for example, when adding a new struct or enum to a macro-using file).
On supported single-library packages, capture `parent_receipt` in the clean
parent state of the **same checkout and shell environment**, restore the
changed source, then retry inline while preserving the exact original RTI
invocation and selector (do not leave `RTI_PARENT_EVIDENCE` exported across
unrelated runs):

```bash
# In the clean parent state of a supported single-library checkout
# (keeping the same shell environment):
parent_receipt=$("$RTI_BIN" --capture-parent)

# Restore the changed source, then retry with the exact original invocation:
RTI_PARENT_EVIDENCE="$parent_receipt" "$RTI_BIN" --jobs 4 --coverage --mutate <ORIGINAL_ARGS>
```

Note that `rti 0.1.0` (`2a631a86`) `--capture-parent` requires a single
library-only package in the same physical checkout and compiler environment,
and does not yet support multi-package workspaces (such as Symbiote's
workspace) or cross-worktree receipts; if an exit-`2` event log hits that
workspace limit in Symbiote, report it to the `rti` maintainer per the
friction-reporting rule below rather than working around it.

Operational semantics:

- **Exit codes (`0` / `1` / `2`) and pipefail preservation:** When invoking
  `"$RTI_BIN"` directly, always preserve the real exit code (`set -o pipefail`;
  never pipe `"$RTI_BIN"` through `head`, `tail`, or `tee` without
  `set -o pipefail`): exit `0` = passed (including explicit zero-mutant
  records); exit `1` = uncovered function or surviving mutant (inspect survivor
  `file:line:column` and `original => replacement` diff in § 7); exit `2` =
  invalid, incomplete, or interrupted run (**never treat exit `2` as pass** —
  inspect `target/rti/run-<ID>/events.jsonl`, resolve the harness or
  environment failure, and re-run). When running via `cargo xtask rti` /
  `rti-all`, note that the wrapper reports the child's exact status
  (`exited with ...`) on stderr while collapsing all non-zero child exits (`1`
  or `2`) into wrapper exit `1` — inspect the wrapper diagnostic and
  `events.jsonl` (or invoke `"$RTI_BIN"` directly when scripting on exact
  numeric exit `1` vs. `2`).
- **Report RTI friction or bugs (never silently work around):** If `rti` itself
  hits unexpected friction or a runner bug, never work around it silently —
  record the exact command, exit code, commit/tree hash, error output, and
  `events.jsonl` path for the maintainer.
- **Deterministic property seed during coverage:** `rti` pins
  `PROPTEST_RNG_SEED=0` by default during `--coverage` so each function's
  isolated `property=true` coverage check is reproducible; workspace-wide
  deterministic coverage (`cargo xtask coverage --fixed`, which excludes
  property tests) still proves that deterministic unit and integration tests
  alone reach 100.00% 4-axis coverage.

## 6. Prevent-at-Strongest-Layer Feedback Loop `[L1]`

For every `publishable` change and bug fix:

1. **Prevent at the leftmost practical rung first**: follow the unified
   five-rung shift-left ladder in `spec/PREFERENCES.md` Section 1
   (`Types -> Proofs -> Lints -> Tests -> Prose`) to decide what kills the bug
   or mutant:
    1. **Types** (make invalid states unrepresentable with `verin`, sealed
       visibility, and typestates).
    1. **Proofs** (Verus `requires`/`ensures`/`type_invariant` or sparing Lean
       invariant).
    1. **Lints** (Clippy or native `syn` `xtask verify` check for clean
       structural or API-misuse patterns. Structural and API-misuse classes
       skip Proofs).
    1. **Tests** (isolated unit, integration, and property tests,
       `cargo xtask rti` mutation testing, and DST).
    1. **Prose** (residual rule in `spec/PREFERENCES.md` or focused skill only
       when mechanization is not yet practical).
1. **Implement the minimal change** plus regression tests (`mod tests` and
   `mod proptests`, plus integration or `.feature` tests when boundary behavior
   changed).
1. **Run the `publishable` commit gates** from Section 1 in order: fast dev
   loop, applicable formal checks, `cargo xtask coverage`, then diff-scoped RTI
   (`unit=true`, `property=true`, `combined=true`, 0 surviving mutants).
1. **Commit atomically** per `atomic-changes` only after every required gate is
   green.

## 7. Diagnosing RTI Failures `[L1]`

Every RTI run prints its artifact directory at the end
(`Events: target/rti/run-<ID>/events.jsonl`).

### Coverage Failure (`unit=false` or `property=false`)

Check which suite missed lines or branches in `events.jsonl`, then inspect the
missed lines for that single suite:

```bash
cargo llvm-cov --package <PKG> --all-features --lib --show-missing-lines \
  -- <mod>::proptests::<fn_name>
```

Swap `proptests` for `tests` if `unit=false`. Add the missing branch or case to
that suite and re-run `"$RTI_BIN" --coverage --mutate`.

### Surviving Mutant (`RTI survived`)

List every surviving mutant with its file line number, suite verdict
(`unit`/`property`), and source diff from `campaign.json` and `events.jsonl`:

```bash
RUN_DIR=target/rti/run-<ID>
FILE=<REL_FILE_PATH>

jq -r --slurpfile ev "$RUN_DIR/events.jsonl" '
  ($ev
    | map(select(.kind == "mutant_verdict"
        and (.details.evidence.suites | contains(["survived"]))))
    | map({key: .mutant, value: .details.evidence.suites})
    | from_entries) as $surv |
  .selected[].candidate
  | select($surv[.id] != null)
  | "\(.start) \(.end) \($surv[.id] | join("/")) \(.original) => \(.replacement)"
' "$RUN_DIR/campaign.json" | while read -r s e st rest; do
  line=$(head -c "$s" "$FILE" | wc -l)
  echo "L$((line + 1)) [$st] $rest"
done
```

For each surviving mutant:

- Decide whether the mutant exposes a redundant or weak construct (tighten the
  type or code so the mutant cannot compile or cannot exist) or an assertion
  gap (add a targeted assertion in whichever suite survived: `unit`,
  `property`, or both).
- Re-run `"$RTI_BIN" --coverage --mutate` until `RTI passed` with 0 survivors.

## 8. DST-Lag Prevention Gates and Evidence `[L2]`

Catch simulator compile lag, seam bypasses, generator lag, and oracle lag with
fast commit-time gates instead of running full DST sweeps on every commit:

1. **Exhaustive enum matches (`cargo xtask lint`)**: `crates/symbiote-sim`
   enforces `#![deny(clippy::wildcard_enum_match_arm)]` so adding any variant
   to a product `#[verin::closed_set]` or product enum fails simulator
   compilation until generator and oracle arms are added.
1. **Port parity and composition-root isolation (`cargo xtask verify`)**:
   every `pub trait` in runtime, scheduler, and adapter crates must be
   classified in the closed port manifest, every declared `Port` must have an
   implementation in `crates/symbiote-sim`, and direct construction of concrete
   real-world port implementations (`SystemClock`, OS process runners, HTTP
   transports, and file-backed stores) is restricted to explicit composition
   roots.
1. **`@DST` Gherkin contract linkage (`cargo xtask verify`)**: observable
   contract scenarios checked by DST oracles carry `@DST` alongside their
   `@TAG` ID in `spec/features/*.feature`, and `cargo xtask verify` confirms
   each `@DST` scenario's `@TAG` ID is referenced in `crates/symbiote-sim`.
1. **Independent oracles (no circular production reuse)**: simulation and
   conformance oracles must never validate a component by calling that
   component's own production decision function (for example, sharing a
   production ranking comparator). Oracles must compare materialized public
   views and persisted side-channel state (metadata, cursors) directly against
   independent reference expectations, backed by negative-control unit tests
   proving injected defects fail the oracle.
1. **Bounded in-tree DST tracks (`cargo xtask test` / `cargo xtask ci`)**:
   mature DST tracks live in `crates/symbiote-sim` on `main` with bounded seed
   windows calibrated to `.config/nextest.toml` (`slow-timeout`) so ordinary
   test runs catch compile lag and oracle lag at commit time.
1. **Required task handoff evidence**: whenever a task modifies a `@DST`-tagged
   scenario, adds or changes a port trait, or adds a variant to a product enum
   matched by `crates/symbiote-sim`, record the matching `symbiote-sim`
   generator, oracle, or port update (or an explicit `N/A` rationale) in the
   handoff's Contract & Spec Delta and Verification Evidence.
1. **Opt-in deep audits and DST hunt operating loop (never in
   `cargo xtask ci`)**: run `cargo xtask dst`, `cargo xtask dst-canary`,
   `cargo xtask dst-cov`, and `cargo xtask dst-mutants` periodically or when
   auditing oracle strength on critical modules. Follow
   [`dst-hunt-loop.md`](dst-hunt-loop.md) for explicit owner start authority,
   pre-flight canary validation, `sym watch` operation, finding triage,
   round-over-round coverage comparison, and CPU/disk limits.

## 9. Gates Inside a Plan Task (`active`) `[L3]`

When external verification gates are configured on `sym run-plan` via
`--gate-cmd <CMD>` or an external `--gate-spec <FILE>` manifest (with bounded
`--max-task-tries <1..=8>`, defaulting to `3`), `symbiote-plan` compiles each
`PlanTask` in `CompileMode::GateLoop(MaxTaskTries)` as an acyclic, statically
unrolled Petri-net chain of work, product-executed gates, and gate-pass
transitions (`@PLAN-12`, `@RT-39`, `@APP-42`; without external gates,
`CompileMode::Direct` preserves single-transition task execution):

1. **Work**: a provider run receives the task, constraints, and acceptance
   criteria and reports `done` (outcome `1`) or `not_done` (outcome `2`).
1. **Gates**: `done` is only a claim; it routes the token to a product-executed
   `PlanStepKind::Gate` transition (`PlanGateWorkerPort`) that runs immutable
   external gate commands directly without provider involvement.
1. **Feedback**: if any gate fails or times out on try `k < max_tries`, bounded
   structured failure output (command, exit status, stderr/stdout excerpts) is
   appended to the `Context` of try `k + 1`.
1. **Review** (optional, later): an adversarial review step after gates pass,
   whose findings also route to the next try.
1. **Exit**: only passing all external gates advances through synthetic
   `PlanStepKind::GatePass` to the task exit `Place` so dependent tasks become
   enabled.

Active design rules:

- **Fixed bounded retries**: tries `1..=MaxTaskTries` (`1..=8`) are unrolled
  statically into an acyclic net so the loop cannot run forever; failing the
  final try halts cleanly (`Stuck`) without unblocking dependents while
  preserving state.
- **Immediate stop on `not_done`**: a `not_done` report halts cleanly without
  running external gates, burning further tries, or unblocking dependents.
- **Immutable gate authority**: `--gate-spec` files, gate executables, and
  path arguments are validated fail-closed outside every provider-writable
  working directory, and persisted gate-loop policy (including manifest
  `ArtifactDigest`) is tamper-checked on `--resume`.
- **Net-native durability**: every work attempt, external gate execution, and
  gate-pass transition is a first-class Petri-net transition in the `EventLog`,
  so `sym status`, `sym reconcile` (treating interrupted external gates as
  `InDoubt`), `--resume`, and context-verified causal replay cover every
  attempt and gate result.
