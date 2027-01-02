# Tiered Verification Gates and RTI Feedback Loop

Compose portable `sdlc` (`references/verification-and-testing.md` §§ 1, 3–8)
for Gate Honesty, commit strategies (`Direct Atomic`, `[WIP]`-to-Atomic,
`trailblazer`, Discovery Mode), Minimal-DAG merge topology, ancestor-gated
pipelined CI, generic `rti` discipline, and DST-lag principles. This reference
binds only Symbiote's exact commands, tooling, and layouts.

## 1. Trigger-to-Gate Matrix `[L3]`

| Trigger | Run These Gates | Do Not Run Here |
| --- | --- | --- |
| **Inner edit loop** | `cargo xtask check`, targeted `cargo nextest run -p <PKG> ...` (or `cargo test --doc`), or single-function `cargo xtask rti --jobs 4 --function <FILE> <MOD::FN>`. | `cargo xtask ci`, full `coverage`, `rti-all`, `dst-cov`. |
| **`provisional` / `[WIP]` / convergence `fixup!` checkpoint** (unshared branch, Stage 1 and Stage 2 `fixup!` checkpoints) | `cargo xtask fmt-check`, `cargo xtask check`, `cargo xtask lint`, `cargo xtask verify`, targeted `cargo nextest run`, `cargo xtask docs` (if Markdown changed), `cargo xtask verus` (if types/proofs changed), plus `cargo xtask gate --level provisional` (use raw `cargo xtask rti --jobs 4 --fast --verbose` only on uncommitted edits whose verbose output confirms selection with zero skipped Rust packages). | `coverage` (for the quick `fixup!` check itself; Stage 2 runs parallel coverage in the row below), `rti --mutate`, `rti-all`, `dst-cov`. |
| **Stage 2 parallel review + independent checks** (unshared branch) | Open a Draft PR early per [`workflow-nets.md`](workflow-nets.md) §2 (passing `cargo xtask commit-msg --candidate "${BASE_REF}..HEAD"`, inline `gh-review` threads per [`.github/CONTRIBUTING.md`](../../../.github/CONTRIBUTING.md), manual `gh run cancel` on local blockers) so Linux CI runs in parallel with Stage 2 review. Start every applicable independent check (`"$RTI_BIN" --coverage --jobs 4 --verbose "${LAST_VERIFIED}..${REVIEWED_HEAD}"` without `--mutate` in the warm active worktree, with `LAST_VERIFIED` starting at `BASE_REF` and staying within `BASE_REF <= LAST_VERIFIED <= REVIEWED_HEAD`, plus real-binary E2E cases and DST seed sweeps) in parallel with Stage 2 focused LLM review lenses as soon as `REVIEWED_HEAD` is pinned (local load is no reason to hold them back). Keep Stage 2 LLM review focused on design, contracts, and offensive shift-left class elimination while Stage 2 RTI stays strictly coverage-only — defer mechanical test-mutant grinding to the Stage 4 `publishable` atomic-commit row below (`cargo xtask rti --jobs 4 --verbose HEAD` and `cargo xtask gate --level publishable --base HEAD^1` `cargo mutants --in-diff` fallback per `docs/verification.md`) once code and proof surfaces stabilize. Require a clean checkout at `HEAD == REVIEWED_HEAD` for every coverage attempt and fallback (confirming RTI's reported `working_tree == REVIEWED_TREE` and holding edits until the run finishes. On `superseded`, restore the pin or regenerate review inputs before retrying). Advance `LAST_VERIFIED` only across a contiguous prefix cleared by RTI exit `0` with matching `working_tree` (never via aggregate fallback). Preserve exit `1`, invalid-request exit `2`, and failed instrumented tests (`incomplete` from a test failure) as real failures. Use aggregate `cargo xtask coverage --fixed` and `cargo xtask coverage --property` (labeled as aggregate coverage) only for confirmed infrastructure evidence gaps (such as watcher-registration timeouts) or skipped standalone `xtask`. Fix in-scope review findings first through the universal finding-to-ladder gate, record a follow-up commit, repin and re-run coverage + affected lenses (when every finding is deferred without tree changes, keep the pinned tree and re-run only the reporting lenses with updated dispositions per [`workflow-nets.md`](workflow-nets.md) §2), then close any remaining coverage gaps. | `rti --mutate`, `rti-all`, `dst-cov`, `dst-mutants` (unless explicitly requested). |
| **`publishable` atomic commit / hardening closure (Stage 4 — after `atomic-changes` + `git-review` pass)** | 1. `cargo xtask fmt-check`, `cargo xtask lint`, `cargo xtask verify`, `cargo xtask docs` (if Markdown changed). 2. `cargo xtask verus` (if types/proofs changed) and sparing Lean (if Lean changed). 3. Per-commit direct `cargo xtask rti --jobs 4 --verbose HEAD` (or `HEAD^1..HEAD` on merge commits; 100.00% 4-axis coverage and 0 survivors per RTI-selected public function under unit alone and property alone; skipped standalone Rust packages such as `xtask` can return `NoFunctions`, and `cargo xtask gate --base HEAD^1` uses a changed-file fallback on incomplete RTI — record fallback or skipped-package evidence separately). | `rti-all`, `dst-cov`, `dst-mutants` (unless explicitly requested). |
| **Pre-push / PR / milestone `HEAD` gate** | Provisional work stops at Stage 1 and trivial PRs follow [`recursive-ratchet.md`](recursive-ratchet.md) §4's exemption. Non-trivial `publishable` PRs follow the four-stage sequence in [`workflow-nets.md`](workflow-nets.md): (1) converged Stage 1 tree passing `cargo xtask gate --level provisional`, `lint`, `verify`, conditional `docs`/`verus`, (2) Draft PR opened early via `cargo xtask pr create --draft` for parallel Linux CI alongside focused cross-model review ([`recursive-ratchet.md`](recursive-ratchet.md) §4), direct `"$RTI_BIN" --coverage`, and inline `gh-review` thread resolution, (3) local `PRE_TREE == REVIEWED_TREE == POST_TREE` atomic normalization (including bug-fix 2-commit characterization-to-fix + hybrid check + genealogy per `spec/PREFERENCES.md` §1) and `LENS-HISTORY`, and (4) per-commit `publishable` atomic-commit checks + full Stage 3 tip gates (`cargo xtask ci`, `cargo xtask coverage --fixed`, `cargo xtask coverage --property`, `cargo xtask deny`, sparing Lean where adopted), mechanical `plan.yaml` reconciliation, final-`HEAD` verification (`cargo xtask verify`, `cargo xtask commit-msg --candidate "${BASE_REF}..HEAD"`, `dag-chart validate`, final `ci`/`plan_08`), pinned lease push, `cargo xtask pr edit` if needed, zero unresolved review threads, `gh pr ready`, Linux CI, and `cargo xtask pr merge <PR> [--base <BRANCH>]`. Follow [`workflow-nets.md`](workflow-nets.md#stage-4-loop-back-rules) on any Stage 4 or post-ready failure. | Heavy fuzzing or full-workspace mutation inside `cargo xtask ci`. |
| **Periodic / explicit deep audit** (standing hunts require Dan's explicit start per [`dst-hunt-loop.md`](dst-hunt-loop.md)) | `cargo xtask rti-all`, `cargo xtask dst`, `cargo xtask dst-canary`, `cargo xtask dst-cov`, `cargo xtask dst-mutants`, `cargo xtask primitive-audit`. | Never wire into edits, `cargo xtask ci`, or `pre-push`. |

Symbiote gate bindings:

- **Test runners**: `cargo xtask test`, `coverage`, and `dst-cov` use
  `cargo-nextest` (pinned `0.9.155` in CI, with `.config/nextest.toml` setting
  `retries = 0`). Doctests run via `cargo test --workspace --doc`.
- **Actions lockfile**: after editing `.github/workflows/*.yml`, run
  `gh actions-lock` and verify with `gh actions-lock --verify` and
  `cargo xtask verify`.
- **CI staging, telemetry & exact-SHA promotion**: `.github/workflows/ci.yml`
  runs on `pull_request` and `workflow_dispatch` (no duplicate `push` run on
  `main`). Keep zero-build and sub-10s weakness-ledger witnesses (lints,
  forbidden matches, `cargo xtask verify` checks) in `Fast Preflight Gate` and
  local foundation checks, and run compiled recent-failure witnesses early or
  in parallel wired to `Fail-Fast Cancel` (`spec/PREFERENCES.md` §4), retiring
  each witness only once automated types, proofs, lints, or permanent checks
  prevent the whole class. Each CI gate job (`ci`, `coverage`, `deny`) exports
  a Zstd-compressed
  telemetry bundle (`ci-telemetry-<job>`) containing `ci-step-timings.json`,
  nextest JUnit XML reports, and coverage summaries when
  `SYMBIOTE_CI_TELEMETRY_DIR` is set. Ingesting those bundles into S3
  (`by-commit/` + `by-tree/` alias) with fail-closed GitHub artifact pruning
  and automated slow-test/hotspot detection remains
  `planned (T-ADAPTER-CI-ARTIFACT-INGEST-S3-AND-PRUNE)` and
  `planned (T-WORKFLOW-CI-HOTSPOT-AND-SLOW-TEST-DETECTOR)`.
  Branch names follow `<owner>/${verb}/${slug}` using the 9 closed
  `atomic-changes` verbs. `cargo xtask commit-msg --candidate <RANGE>`
  enforces strict candidate-range admission (72-byte wrap, closed 9-verb
  subjects without `and`/`or` or trailing periods, valid `- <Verb> <reason>.`
  action lines, strictly monotonic UTC timestamps, and canonical merge subjects
  with `Task:` trailers). `cargo xtask wt-gc` inspects (and with `--apply`
  safely cleans) merged worktrees and reclaimable `target/` footprints behind
  live-process, reflog, bare-repo, and index cleanliness guards;
  `cargo xtask wt-add` creates isolated Copy-on-Write worktrees. Cancel
  superseded CI runs immediately upon local blockers via
  `gh run cancel <RUN-ID>` (automated local-blocker cancellation
  `planned (T-XTASK-CI-CANCEL-LOCAL-FAILURE)`).
  `cargo xtask pr create` and `cargo xtask pr edit` render and validate pull
  request metadata from `.github/pull_request_template.md`, enforce
  conventional titles, repository branch naming, full
  `cargo xtask commit-msg --candidate` range admission on the fetched remote
  base and head commits for both Draft and Ready PRs, and hygiene checks,
  default `--assignee @me` on creation, bind `--repo github.com/<owner>/<repo>`,
  and support `--dry-run`.
  `cargo xtask pr merge <PR> [--base <BRANCH>]` enforces minimal-DAG topology
  (`parent_1 == origin/<base>` with exact 2 parents when `HEAD` is a merge
  commit, zero redundant merges, no direct/indirect target-base foxtrots, no
  stacked or buried target-base merges below `HEAD`, no shallow clones, and
  blocking speculative merge-queue chains `[Q1, F2]` until `Q1 == origin/<base>`
  while permitting interior multi-parent prerequisite/sibling DAG joins),
  non-destructive `cargo xtask pr merge --prepare` integration candidate
  creation (`<TARGET> <FEATURE> <BRANCH> --task <ID>`, validating `plan.yaml`
  and optional `docs/plan-archive.yaml` from the candidate Git tree with
  monotonic UTC timestamps), paginated ancestor-gated CI (requiring complete distinct
  check-run IDs against `total_count`, rejecting failing or non-empty-pending
  combined commit status, and blocking merging on any failed, cancelled, or
  still-running ancestor build, also if a later commit passed the same check),
  a feature head that passed every required check by itself (push it alone,
  wait until it passes, and only then push the merge commit), zero unresolved
  GitHub review threads (paginated GraphQL check before push), exact-SHA
  fast-forward push, and fork-safe post-merge branch/worktree cleanup reporting
  before deleting the remote branch. Immediately before the push,
  `cargo xtask pr merge` confirms that the remote's fetch and push URLs match
  (blocking `pushurl` and `pushInsteadOf` diversion), refreshes `gh pr view`
  (binding repository URL, identity, readiness, and non-shrinking passing
  `CheckRun` names), reads `refs/heads/<base>` and `refs/pull/<PR>/head` in one
  `git ls-remote` call, and pushes the exact verified `<SHA>^{commit}` via an
  ephemeral 128-bit verified remote alias (`git push --atomic` with
  `--force-with-lease` bound to both `refs/heads/<base>` and the
  same-repository PR head ref, with credential-redacted error output), followed
  by a scoped `--no-tags` fetch of only `refs/heads/<base>`. For
  cross-repository fork PRs, Git cannot lease the fork ref on the base remote,
  so only `refs/heads/<base>` is leased at push time and a brief TOCTOU window
  remains on `refs/pull/<PR>/head`. Keep at most one target-base merge at
  `HEAD` (replace it on base movement rather than stacking merge-on-merge).
  Merges pulling other prerequisite or sibling branches into the feature branch
  remain valid DAG joins.
- **Clause-complete closure**: before marking any `publishable` task
  `completed` in `plan.yaml`, verify every contract clause is delivered (with
  reachable `git_head_revision` OIDs, host platform, and executed `ci`,
  `coverage`, `verus`, and `rti` evidence) or split into a named follow-up task.
- Never add `#[coverage(off)]` to force a green run, and report any unavailable
  tool honestly instead of claiming pass.

## 2. Development and Commit Strategies `[L1]`

Compose `sdlc` (`references/verification-and-testing.md` §8 and
`references/recursive-improvement.md` §8) for **Direct Atomic**,
**`[WIP]`-to-Atomic**, **`trailblazer`**, and **Discovery Mode**. Target
`<= 1,000` LOC of production changes per PR as a soft vertical-slice budget,
and never mix commit-stack splitting or reordering into intermediate review
rounds (accumulate follow-up commits — using valid closed-verb subjects and
`Task:` trailers whenever pushed to a Draft PR and reserving `fixup!` strictly
for unpushed local checkpoints — checked with
`cargo xtask gate --level provisional`, plus `lint`, `verify`, and conditional
`docs`/`verus`, until Stage 2 code review converges, then normalize once in
Stage 3). Symbiote's Stage 3–4 publication sequence before pushing:

1. Carve the final reviewed tree into canonical `atomic-changes` commits while
   keeping Draft-PR conversation history intact, assert
   `PRE_TREE == REVIEWED_TREE == POST_TREE`, and pass Stage 3 `LENS-HISTORY`
   ([`workflow-nets.md`](workflow-nets.md) §3), applying the 2-commit
   characterization-to-fix + ephemeral CoW `old_code + new_test => FAIL` hybrid
   check + genealogy rule (`spec/PREFERENCES.md` §1) on bug fixes.
1. Only **after** `atomic-changes` and `git-review` pass, run §1's `publishable`
   atomic-commit checks (`fmt-check`, `lint`, `verify`, conditional
   `docs`/`verus`, and per-commit direct
   `cargo xtask rti --jobs 4 --verbose HEAD` for RTI-selected functions,
   recording separate evidence for skipped Rust packages such as `xtask` or any
   `cargo xtask gate --base HEAD^1` fallback) on every PR commit whose exact
   SHA has not already passed the full §1 `publishable` atomic-commit row
   checked out at that SHA (Stage 2 coverage-only, `--fast`, provisional, and
   range-tip results never qualify to skip Stage 4; pass `HEAD^1..HEAD` on
   merge commits instead of bare `HEAD`) in a clean checkout (for example via
   `git rebase -x`), plus full `HEAD` gates on the Stage 3 tip
   (`cargo xtask ci`, `cargo xtask coverage --fixed`,
   `cargo xtask coverage --property`, `cargo xtask deny`) to generate executed
   evidence for that verified revision. On any Stage 4 or post-ready Linux CI
   failure, follow the canonical Stage 4 loop-back rules in
   [`workflow-nets.md`](workflow-nets.md#stage-4-loop-back-rules).
1. Commit the mechanical `plan.yaml` reconciliation (`status: completed`,
   `git_head_revision` pointing to the verified Stage 3 tip,
   `git_prerequisites`, and executed `evidence`), verify final `HEAD`
   (`cargo xtask verify`,
   `cargo xtask commit-msg --candidate "${BASE_REF}..HEAD"`,
   `dag-chart --file plan.yaml validate --repo . --baseline-ref HEAD --require-evidence`,
   and final-`HEAD` `cargo xtask ci` / `plan_08`), and publish via
   [`workflow-nets.md`](workflow-nets.md) §3 Stage 4 step 3 (pinned lease push,
   Stage 3 mapping comment, zero unresolved threads, `cargo xtask pr edit` if
   needed, `gh pr ready`, Linux CI, and `cargo xtask pr merge`). After landing
   on the PR target branch,
   re-validate with `--baseline-ref origin/<target>` (and
   `--baseline-ref origin/main` once a stacked branch reaches `main`).

## 3. Environment Configuration (OSS-Safe) `[L3]`

Never hardcode machine-specific paths in repository files or scripts:

```bash
export RTI_BIN="${RTI_BIN:-rti}"
export RTI_MUTANTS="${RTI_MUTANTS:-cargo-verus-mutants}"
```

Prefer `cargo xtask rti` / `cargo xtask rti-all` (which forward flags to
`"$RTI_BIN" --coverage --mutate` and export
`PROPTEST_DISABLE_FAILURE_PERSISTENCE=1`, `RTI_COVERAGE_TOOLCHAIN`, and
`RTI_MUTANTS`). Never run two `rti --mutate` commands concurrently or edit
files while `rti` is running in the same checkout.

Optional local multi-worktree acceleration (`sccache`): set
`rustc-wrapper = "sccache"` in user-global `~/.cargo/config.toml` and
`export SCCACHE_CACHE_SIZE="40G"` in `~/.zshenv` (never hardcode `sccache` in
repository `.cargo/config.toml`, and skip `sccache` on GitHub Actions where
`Swatinem/rust-cache` caches `target/`). Verify cache hits with
`sccache --show-stats` (`sccache 0.23.0` is verified compatible with
`cargo xtask lint`, `cargo xtask verus`, and nightly `cargo llvm-cov`). Local
untracked env overrides belong in git-ignored `.env` / `.env.local`.

## 4. Required Rust Test Structure (Zero Incidental Coverage) `[L1]`

Keep extracted crate tests under `./tests/unit/`, `./tests/integration/`, and
`./tests/property/` (never ad-hoc `*_test.rs` siblings):

- **External black-box `[[test]]` binaries (target layout — 10 of 15 workspace
  crates migrated):** `symbiote-petri`, `symbiote-event-log`,
  `symbiote-context`, `symbiote-atlas`, `symbiote-kernel`,
  `symbiote-scheduler`, `symbiote-babl`, `symbiote-plan`,
  `symbiote-provider-contract`, and `symbiote-babl-runner` already use
  standalone `tests/unit/main.rs` + `tests/property/main.rs` binaries with zero
  `#[cfg(test)]` blocks in `src/`.
- **Transitional `#[path]` crates (remaining 5 workspace packages plus
  standalone `xtask` under `T-REFACTOR-EXTERNAL-BLACKBOX-RTI-TESTS`):**
  `symbiote-runtime`, `symbiote-adapter-cli`, `symbiote-adapter-llm`,
  `symbiote-sim`, `apps/symbiote`, and `xtask` mount `mod tests` before
  `mod proptests` via `#[path]`, importing strictly through
  `use <crate_name>::...;` (`#[cfg(test)] extern crate self as <crate_name>;`).
  Legacy white-box files are capped by `BLACKBOX_UNIT_PROP_IMPORT_ALLOWLIST` in
  `xtask/src/verify_checks/blackbox_imports.rs` (checked by
  `cargo xtask verify`).
- Mirror public owners cleanly (`<mod>::tests::<type>::<method>` /
  `proptests`, shared helpers inside `mod test_support`, private helpers
  verified strictly through public callers) per `sdlc`
  (`references/verification-and-testing.md` §5).

## 5. RTI Commands `[L1]`

Use `--jobs 4` as Symbiote's default concurrency:

```bash
# Fast test-only pass during Stage 1-2 iteration (skips coverage and mutation;
# prefer `cargo xtask gate --level provisional` when Rust packages such as
# xtask may be skipped by raw RTI):
cargo xtask rti --jobs 4 --fast --verbose                # uncommitted edits
cargo xtask rti --jobs 4 --fast --verbose HEAD           # latest commit
cargo xtask rti --jobs 4 --fast --verbose "${BASE_REF}.." # checkpoint range

# Stage 2 parallel coverage-only pass alongside LLM review (without --mutate).
# Invoke $RTI_BIN directly because `cargo xtask rti` always adds --mutate
# unless --fast is passed. Require a clean checkout at HEAD == REVIEWED_HEAD,
# initialize LAST_VERIFIED to BASE_REF (staying within
# BASE_REF <= LAST_VERIFIED <= REVIEWED_HEAD per workflow-nets.md §2), and
# verify RTI reports working_tree == REVIEWED_TREE:
PROPTEST_DISABLE_FAILURE_PERSISTENCE=1 \
  RTI_COVERAGE_TOOLCHAIN="${RTI_COVERAGE_TOOLCHAIN:-nightly-2027-01-01}" \
  "${RTI_BIN:-rti}" --coverage --jobs 4 --verbose \
  "${LAST_VERIFIED}..${REVIEWED_HEAD}"

# Uncommitted working diff vs HEAD (full coverage + mutation, inner loop):
cargo xtask rti --jobs 4

# Committed revision (Stage 4 per-commit full coverage + mutation on every PR
# commit whose exact SHA has not passed the full §1 publishable row checked out
# at that SHA; use `HEAD^1..HEAD` on merge commits instead of bare `HEAD`):
cargo xtask rti --jobs 4 --verbose HEAD
cargo xtask rti --jobs 4 --verbose HEAD^1..HEAD

# Aggregate endpoint-diff range checks (do not replace Stage 4 per-commit RTI):
cargo xtask rti --jobs 4 --json "${BASE_REF}..HEAD"
cargo xtask rti --jobs 4 --json "${BASE_REF}.."

# Single function (<REL_FILE_PATH> <MOD_PATH::FN_NAME>):
cargo xtask rti --jobs 4 --function <REL_FILE_PATH> <MOD_PATH::FN_NAME>

# Periodic workspace audit:
cargo xtask rti-all --jobs 4
# Direct coverage-only audit (export RTI_COVERAGE_TOOLCHAIN and
# PROPTEST_DISABLE_FAILURE_PERSISTENCE=1 when invoking $RTI_BIN directly):
PROPTEST_DISABLE_FAILURE_PERSISTENCE=1 \
  "$RTI_BIN" --coverage --all-functions --jobs 4 --fail-fast
```

Symbiote-specific `rti` notes:

- **Stage 2 parallel coverage, skipped-package & Stage 4 skip discipline**:
  compute `LAST_VERIFIED` via [`workflow-nets.md`](workflow-nets.md) §2's
  two-bound ancestry check and start `"$RTI_BIN" --coverage` on
  `"${LAST_VERIFIED}..${REVIEWED_HEAD}"` together with Stage 2 reviews (plus
  any applicable independent E2E or DST seed checks) as soon as `REVIEWED_HEAD`
  exists — local load is no reason to wait. Advance `LAST_VERIFIED` only across
  a **contiguous prefix cleared by RTI exit `0` with matching `working_tree`**
  (record range passes against the reviewed tip and never skip an unverified
  ancestor or advance `LAST_VERIFIED` via aggregate fallback). Run it on a
  **clean checkout at `HEAD == REVIEWED_HEAD`** in the **warm active worktree**
  so Cargo reuses `target/`, verify RTI's reported
  `working_tree == REVIEWED_TREE`, and hold file edits until the run (or any
  fallback run) exits (editing mid-run triggers `superseded` exit `2`; on
  `superseded`, restore the pin or regenerate review inputs before retrying;
  only use a separate pinned checkout when you explicitly want concurrent edits
  and accept the cold-build cost). Follow the clean-pin fix order: **fix review
  findings first**, record a follow-up commit (using a valid closed-verb
  subject and `Task:` trailer when pushing to a Draft PR, reserving `fixup!`
  for unpushed local checkpoints), repin `REVIEWED_HEAD` / `REVIEWED_TREE`,
  re-run affected lenses + fresh coverage, and then close any remaining
  coverage gaps in a subsequent follow-up commit (never reuse an old result
  after edits). Preserve RTI exit `1`, invalid-request exit `2`, and failed
  instrumented tests (`incomplete` from a test failure) as real blocking
  failures — inspect the diagnostic before any fallback. Use aggregate
  `cargo xtask coverage --fixed` and `cargo xtask coverage --property` (labeled
  explicitly as aggregate coverage, run on the same clean pinned checkout) only
  for confirmed infrastructure evidence gaps (such as watcher-registration
  timeouts) or skipped standalone `xtask`. **Stage 4 skip rule**: a commit SHA
  qualifies to skip Stage 4 per-commit gates *only* if the full §1
  `publishable` atomic-commit row passed with that exact SHA checked out —
  Stage 2 coverage-only, `--fast`, provisional, and range-tip results never
  qualify.
- **`cargo xtask check` and `cargo xtask rti` exit-code mapping**: `"$RTI_BIN"`
  distinguishes exit `0` (pass), `1` (uncovered or survived), and `2` (invalid,
  incomplete, or superseded — never pass). `cargo xtask check` and
  `cargo xtask rti` print the child's exact status to stderr and map confirmed
  rejections (validated-span compiler errors or raw `rti` exit `1`) to exit `3`,
  while mapping all other `xtask`, CLI, or raw `rti` exit `2` errors to exit
  `1` (outer `cargo` may exit `101` before `xtask` runs, and signal termination
  yields no exit code). Inspect stderr and `target/rti/run-<ID>/events.jsonl`
  (or invoke `"$RTI_BIN"` directly when scripting on exact raw `rti` exit codes).
- **`rti 0.1.0` `--capture-parent` workspace limit**: `--capture-parent`
  currently supports single library-only packages, not multi-package
  workspaces. If an exit-`2` log hits this in Symbiote, report command, exit
  code, tree hash, error output, and `events.jsonl` to the `rti` maintainer
  instead of working around it silently.

## 6. Prevent-at-Strongest-Layer Feedback Loop `[L1]`

For every `publishable` change, bug fix, and Stage 2 review finding:

1. Apply `surface-hardening` (`references/failure-to-rule.md` and
   `references/proof-migration.md`) and `state-space-minimization` along
   `spec/PREFERENCES.md` §1's unified five-rung shift-left ladder
   (`Types/Verin -> Proofs/Verus -> Lints -> Tests -> Prose`), respecting the
   pure-vs-boundary guardrail (structural and API-misuse classes skip Proofs,
   and raw OS/filesystem/subprocess/network I/O or external untyped AST types
   such as `syn::Item` or `syn::Attribute` stay on `Lints` or `Tests` with
   fail-closed runtime guards in the structural fix while validated return
   values keep pure `verin`/Verus obligations). Record a one-line **Ladder
   Decision** per finding class (including whether it shifted left and why any
   retained runtime guard remains necessary) and obey `spec/PREFERENCES.md`
   §1's **Second-Patch Leftward Jump rule** (when a Stage 2 review round
   reports a second defect in the same state machine, parser, or guard patched
   in an earlier round, stacking another local `if`-branch is forbidden —
   compare against the prior Ladder Decision and move strictly leftward to a
   stronger applicable rung permitted by the pure-vs-boundary guardrail,
   extracting pure decisions into a typed core or promoting to `Lints` at
   boundaries where possible, or escalate to the operator if no strictly
   stronger applicable rung exists or shifting left risks regressions).
1. Implement the leftmost practical structural change that eliminates the bug
   class without regressions elsewhere, plus verification matching the chosen
   rung (regression tests in `tests/unit` and `tests/property`, plus
   integration or `.feature` tests when boundary behavior changed, for runtime
   behavior changes).
1. Follow the §1–§2 four-stage convergence sequence: iterate with fast gates
   in Stage 1 and at `fixup!` checkpoints, run parallel coverage-only
   `"$RTI_BIN" --coverage` alongside Stage 2 cross-model review (keeping LLM
   review focused on design and class elimination), shape canonical commits in
   Stage 3 (`atomic-changes` + `git-review`), and leave mechanical test-mutant
   grinding to Stage 4 per-commit `cargo xtask rti --jobs 4 --verbose HEAD`
   (and `cargo xtask gate --level publishable --base HEAD^1`
   `cargo mutants --in-diff` fallback per `docs/verification.md`) and `HEAD`
   gates before publishing.

## 7. Diagnosing RTI Failures `[L1]`

Every RTI run logs `Events: target/rti/run-<ID>/events.jsonl`.

- **Coverage failure (`unit=false` or `property=false`)**: inspect missed
  lines for that suite:

```bash
cargo llvm-cov --package <PKG> --all-features --lib --show-missing-lines \
  -- <mod>::proptests::<fn_name>
```

  (For external `[[test]]` crates, pass `--test property` or `--test unit`
  instead of `--lib`.)

- **Surviving mutant (`RTI survived`)**: inspect `mutant_verdict` events with
  `survived` suites in `target/rti/run-<ID>/events.jsonl`, match their mutant
  IDs to the byte offsets and replacement diffs in
  `target/rti/run-<ID>/campaign.json`, and tighten types, code, or targeted
  assertions in the surviving suite until `RTI passed` with 0 survivors.

## 8. DST-Lag Prevention Gates and Evidence `[L2]`

Compose `sdlc` (`references/verification-and-testing.md` §7) with Symbiote's
concrete commit-time gates:

1. **Exhaustive enum matches (`cargo xtask lint`)**: `crates/symbiote-sim`
   enforces `#![deny(clippy::wildcard_enum_match_arm)]`.
1. **Port parity & composition roots (`cargo xtask verify`)**: every `pub trait`
   lives in `PUBLIC_TRAIT_MANIFEST`, every `Port` has a `symbiote-sim` impl,
   and real-world port construction is restricted to explicit composition roots.
1. **`@DST` linkage (`cargo xtask verify`)**: every `@DST` scenario's `@TAG` in
   `spec/features/*.feature` must be referenced in `crates/symbiote-sim`.
1. **Bounded in-tree tracks (`cargo xtask test` / `ci`)**: seed windows fit
   `.config/nextest.toml` `slow-timeout`, catching compile/oracle lag at commit
   time. Record matching simulator updates (or `N/A` rationale) in handoffs
   whenever touching `@DST` scenarios, ports, or matched enums.
1. **Opt-in deep DST (`dst-hunt-loop.md`)**: run `cargo xtask dst`,
   `dst-canary`, `dst-cov`, and `dst-mutants` periodically or on explicit
   request. Starting or restarting a standing continuous hunt always requires
   Dan's explicit instruction per [`dst-hunt-loop.md`](dst-hunt-loop.md) §1.

## 9. Gates Inside a Plan Task and Dogfooding `sym run-plan` (`active`) `[L1/L3]`

When `sym run-plan` configures external gates via `--gate-cmd <CMD>` or
`--gate-spec <FILE>` (bounded `--max-task-tries <1..=8>`, default `3`),
`symbiote-plan` compiles each `PlanTask` in `CompileMode::GateLoop(MaxTaskTries)`
as an acyclic unrolled Petri-net chain (`@PLAN-12`, `@RT-39`, `@APP-42`).
Without gates, `CompileMode::Direct` emits one transition:

1. **Work**: provider reports `done` (outcome `1`) or `not_done` (outcome `2`).
1. **Gates**: `done` routes to product-executed `PlanStepKind::Gate`
   (`PlanGateWorkerPort`) with no provider involvement.
1. **Feedback**: on failure/timeout at try `k < max_tries`, bounded structured
   failure output appends to try `k + 1`'s `Context`.
1. **Exit**: passing all gates advances through `PlanStepKind::GatePass` to
   unblock dependents.

Active invariants: statically bounded `1..=8` tries (final failure halts
`Stuck`), immediate stop on `not_done` without running gates, fail-closed
validation of `--gate-spec`, gate executables, and gate path arguments outside
every provider-writable workdir with `ArtifactDigest` tamper check on
`--resume`, and first-class Petri-net `EventLog` durability (`sym status`,
`sym reconcile` treating interrupted gates as `InDoubt`, `--resume`).

### Dogfooding `codex` and `agy` via `sym run-plan` (active)

Run `agy` and `codex` through `sym run-plan` instead of calling them directly
for **reviews and small code tasks**, each in its own worktree (see
[`workflow-nets.md`](workflow-nets.md) for reusable Petri-net YAML templates).
For personal Claude reviews, call the unmodified `claude -p` CLI directly
(never proxy consumer OAuth tokens through external harnesses). Every real
`sym` run should either do the work or expose what `sym` still lacks. Call
`agy` or `codex` directly only when `sym` cannot do the job, and record why as
a finding.

- **Setup**:
    - Build `sym` from newest `main` (`cargo build -p symbiote --bin sym`),
      copy the binary to a folder outside every worktree, and run that copy.
    - Configure per-try and `--gate-cmd` limits with `--task-timeout <DURATION>`
      (whole-second ISO 8601 `PT1S`–`PT1H`, default `PT1H`; warns once per
      worker try at half the limit; omit on `--resume` to preserve the saved
      limit).
    - Model lookup: run `agy models` for the newest Neon (`medium` or `high`,
      by difficulty); use `gpt-6.3-astra` (or `gpt-6.2-sol` for Standard-tier
      reviews) with `--provider codex`.
- **Minimal external plan file** (stored in its own directory outside the
  worktree, with an **absolute** `git_worktree_path` because relative paths
  resolve from the plan file's directory):

```yaml
tasks:
  - id: T-FIX-SOMETHING
    title: Short title
    description: "The intent, the limits, and what must not change."
    status: pending
    git_worktree_path: /absolute/path/to/worktree
  - id: T-REVIEW-SOMETHING
    title: Try to break the change
    description: "What to attack. Correct only real mistakes."
    status: pending
    depends_on: [T-FIX-SOMETHING]
    git_worktree_path: /absolute/path/to/worktree
```

- **Dry-run, then run** (keep `gates.json` and `gate.sh` in a separate
  directory outside **both** the plan directory and the worktree, because `sym`
  protects the plan's parent directory as well; pass the same live flags to
  `--dry-run` without `--state-dir`, use a fresh empty `--state-dir` directory
  containing no unrelated files, and redirect stdout/stderr to unique absolute
  paths outside both the worktree and `--state-dir`; set `MODEL` from
  `agy models` or `gpt-6.3-astra` / `gpt-6.2-sol`):

```bash
# Gated code task (or writable fix + corrective-review chain):
sym run-plan /path/outside-plan/plan.yaml --dry-run \
  --provider agy --model "$MODEL" --worker-mode workspace-write \
  --capacity 1 --catalog none \
  --gate-spec /path/outside-gates/gates.json --max-task-tries 3
sym run-plan /path/outside-plan/plan.yaml --provider agy --model "$MODEL" \
  --worker-mode workspace-write --capacity 1 --catalog none \
  --gate-spec /path/outside-gates/gates.json --max-task-tries 3 \
  --state-dir /path/outside-state --json \
  > /path/outside-plan/stage1-out.json \
  2> /path/outside-plan/stage1-events.jsonl

# Separate read-only review (omit both --gate-spec and --max-task-tries):
sym run-plan /path/outside-review/plan.yaml --dry-run \
  --provider codex --model "$MODEL" --worker-mode read-only \
  --capacity 1 --catalog none
sym run-plan /path/outside-review/plan.yaml --provider codex --model "$MODEL" \
  --worker-mode read-only --capacity 1 --catalog none \
  --state-dir /path/outside-review-state --json \
  > /path/outside-review/review-out.json \
  2> /path/outside-review/review-events.jsonl
```

  `gates.json`:
  `{"format_version":1,"gates":[{"program":"/path/outside-gates/gate.sh","timeout_secs":1800}]}`.
  Because `--worker-mode` and `--gate-spec` apply to the entire `sym run-plan`
  invocation, run a strictly read-only review in its own invocation omitting
  both `--gate-spec` and `--max-task-tries` (the runner rejects
  `--max-task-tries` without a gate). Use `--provider codex` for GPT. Omit
  `--liveness-timeout-secs` for `--provider agy` (silent under
  `--output-format json` until exit; keep it optional for streaming `codex`
  runs only).

- **Field-proven rules**:
    1. Put mechanically checkable rules (format, lint, tests, forbidden
       changes) in the gate; keep only intent in `description`. For code tasks,
       never accept `"done"` from a worker without a gate.
    1. Keep the gate script and `gates.json` outside both the worktree and the
       temp plan directory (`sym` refuses gates in any protected directory).
    1. Set `PATH` and `HOME` in the gate script, and run tests with
       `cargo nextest run` (not `cargo test`) so process-isolated tests do not
       collide.
    1. Run the gate once before starting the worker; confirm it fails for the
       right reason and for no other.
    1. Print the failure reason first and keep output short (`sym` truncates
       long gate output).
    1. For `--provider agy`, instruct the worker *"use file tools only and run
       no commands"* (a denied command currently exits as an empty answer under
       `T-BUG-DENIED-ACTION-LOOKS-LIKE-NO-ANSWER`).
    1. For a review, place the pinned diff outside the checkout for
       `--provider codex`, or in a temporary file inside the checkout for
       `--provider agy` (deleted immediately after `agy` exits), and ask for at
       most five findings in `context_delta`.
    1. Tell the worker not to commit and not to change `plan.yaml`. The parent
       checks the result, commits atomically, and takes it through normal gates
       and merge rules.
    1. Never wrap `sym` in `timeout` or kill it hard (`kill -9`); the paid
       worker keeps running.
- **When `sym` itself blocks the job**:
    1. Attempt `sym run-plan` first unless a verified live `sym` defect blocks
       that exact run (for example `T-BUG-DENIED-ACTION-LOOKS-LIKE-NO-ANSWER`
       only when an `agy` task genuinely requires shell commands beyond Rule 6).
       Check `plan.yaml` for an existing task covering the failure.
    1. Log **every** direct fallback in `Outputs` §5 — exact `sym` command,
       exit code, and why (or the blocking tracked defect ID when a verified
       live defect made an attempt unnecessary).
    1. Classify the blocker strictly per `spec/PREFERENCES.md` §4 (Bug vs.
       Missing Feature): for an **existing feature that is broken (bug)**, add
       a repro and `T-BUG-*` entry in a PR of its own if untracked; for a
       **missing capability** (whether approved-unimplemented like
       `T-ADD-REASONING-EFFORT-OPTION` or unproposed), push hard to make the
       end-to-end flow work with the **current featureset** first (existing
       flags, external gate scripts, or Petri-net task composition), never file
       a missing capability as `T-BUG-*` or implement unproposed `sym` scope
       without Dan's explicit intent, and escalate genuine new-feature needs to
       Dan in `Outputs` §5.
    1. When fixing an authorized `sym` blocker, make the smallest fix in a
       worktree, prove it with the real `sym` binary (not only a simulated
       test), rebuild `sym` from it, and let that `sym` finish the rest.
- **Post-run telemetry note (`Outputs` §5)**: after each run, record provider,
  model, elapsed time, tries, what the gate caught, what required manual work,
  and what `sym` should have done instead. Add complexity one step at a time
  (one gated task → review after it → later commit, PR, and CI). Standardized
  10-line review templates, token metrics, and unconditional default routing
  through `sym` are `planned (T-WORKFLOW-REVIEWS-THROUGH-SYM)`.
