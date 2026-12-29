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
| **`provisional` / `[WIP]` / convergence `fixup!` checkpoint** (unshared branch) | `cargo xtask fmt-check`, `cargo xtask check`, `cargo xtask lint`, targeted `cargo nextest run`, `cargo xtask docs` (if Markdown changed). | `coverage`, `rti --mutate`, `rti-all`, `dst-cov`. |
| **`publishable` commit / hardening closure** | 1. `cargo xtask fmt-check`, `cargo xtask lint`, `cargo xtask verify`, `cargo xtask docs` (if Markdown changed). 2. `cargo xtask verus` (if types/proofs changed) and sparing Lean (if Lean changed). 3. Diff-scoped `cargo xtask rti --jobs 4` (100.00% 4-axis coverage and 0 survivors per public function under unit alone and property alone). | `rti-all`, `dst-cov`, `dst-mutants` (unless explicitly requested). |
| **Pre-push / PR / milestone `HEAD` gate** | `cargo xtask ci` (includes `fmt-check`, `lint`, `test`, `docs`, `doc-build`, `verify`, `commit-msg`, and `verus`), `cargo xtask coverage --fixed` and `cargo xtask coverage --property` (strict 100.00% 4-axis across workspace and `xtask`), `cargo xtask deny`, sparing Lean (where adopted), zero `[WIP]`/`fixup!` commits, reconciled `plan.yaml`, and pre-finalization two-tier cross-model review ([`recursive-ratchet.md`](recursive-ratchet.md) §4). Push to `dkubb/${verb}/${slug}`, watch Linux CI, and land via `cargo xtask merge-pr <PR> [--base <BRANCH>]`. | Heavy fuzzing or full-workspace mutation inside `cargo xtask ci`. |
| **Periodic / explicit deep audit** (standing hunts require Dan's explicit start per [`dst-hunt-loop.md`](dst-hunt-loop.md)) | `cargo xtask rti-all`, `cargo xtask dst`, `cargo xtask dst-canary`, `cargo xtask dst-cov`, `cargo xtask dst-mutants`, `cargo xtask primitive-audit`. | Never wire into edits, `cargo xtask ci`, or `pre-push`. |

Symbiote gate bindings:

- **Test runners**: `cargo xtask test`, `coverage`, and `dst-cov` use
  `cargo-nextest` (pinned `0.9.152` in CI, with `.config/nextest.toml` setting
  `retries = 0`). Doctests run via `cargo test --workspace --doc`.
- **Actions lockfile**: after editing `.github/workflows/*.yml`, run
  `gh actions-lock` and verify with `gh actions-lock --verify` and
  `cargo xtask verify`.
- **CI staging, telemetry & exact-SHA promotion**: `.github/workflows/ci.yml`
  runs on `pull_request` and `workflow_dispatch` (no duplicate `push` run on
  `main`). Exporting Zstd-compressed nextest JUnit + `xtask` step-timing
  bundles from CI into S3 (`by-commit/` + `by-tree/` alias) with fail-closed
  GitHub artifact pruning and automated slow-test/hotspot detection is
  `planned (T-CI-STRUCTURED-TEST-AND-STEP-TIMING-ARTIFACTS)`,
  `planned (T-ADAPTER-CI-ARTIFACT-INGEST-S3-AND-PRUNE)`, and
  `planned (T-WORKFLOW-CI-HOTSPOT-AND-SLOW-TEST-DETECTOR)`.
  Branch names follow `dkubb/${verb}/${slug}` using the 9 closed
  `atomic-changes` verbs. `cargo xtask merge-pr <PR> [--base <BRANCH>]`
  enforces minimal-DAG topology (`parent_1 == origin/<base>` when `HEAD` is a
  merge commit, zero redundant merges, and blocking speculative merge-queue
  chains `[Q1, F2]` until `Q1 == origin/<base>`, with stacked target-base
  merge rejection and `HEAD` merge preparation
  `planned (T-HARDEN-GIT-GATES-AND-WORKTREE-GC)`), ancestor-gated CI (never
  accept `cancelled` CI as passed on its own, and block merging on any failing
  or still-running ancestor build), and exact-SHA fast-forward push before
  deleting the remote branch. Immediately before the push,
  `cargo xtask merge-pr` reads `refs/heads/<base>` and `refs/pull/<PR>/head` in
  one `git ls-remote` call. It matches both refs by exact full name and refuses
  the push if either ref is missing or differs from the verified SHA. A brief
  time-of-check to time-of-use (TOCTOU) window remains between that check and
  `git push`. Git cannot condition a push to `refs/heads/<base>` on another
  remote ref, so a concurrent PR update can still land the verified SHA. Keep
  at most one target-base merge at `HEAD` (replace it on base movement rather
  than stacking merge-on-merge). Merges pulling other prerequisite or sibling
  branches into the feature branch remain valid DAG joins.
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
rounds (accumulate `fixup!` commits until review converges, then normalize
once). Symbiote's publication verification before pushing:

1. Assert `PRE_TREE == POST_TREE` after rewriting `[WIP]`/`fixup!` commits.
1. Run `cargo xtask rti --jobs 4 --verbose HEAD` per rewritten commit in a
   clean checkout (for example via `git rebase -x`) and pass full `HEAD` gates.
1. Reconcile `plan.yaml` (`git_head_revision`, `git_prerequisites`, `evidence`),
   verify with `dag-chart --file plan.yaml validate --repo .`
   (`--baseline-ref origin/main --require-evidence`), and pass
   `cargo xtask commit-msg` with zero `[WIP]`/`fixup!` subjects.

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
# Uncommitted working diff vs HEAD:
cargo xtask rti --jobs 4

# Committed revision or range (runs against current working checkout):
cargo xtask rti --jobs 4 --verbose HEAD
cargo xtask rti --jobs 4 --json <A>..<B>
cargo xtask rti --jobs 4 --json <A>..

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

- **`cargo xtask rti` exit-code caveat**: `"$RTI_BIN"` distinguishes exit `0`
  (pass), `1` (uncovered or survived), and `2` (invalid, incomplete, or
  superseded — never pass). `cargo xtask rti` prints the child's exact status
  to stderr but collapses child `1` and `2` to exit `1`. Inspect stderr and
  `target/rti/run-<ID>/events.jsonl` (or invoke `"$RTI_BIN"` directly when
  scripting on exact exit `1` vs. `2`).
- **`rti 0.1.0` `--capture-parent` workspace limit**: `--capture-parent`
  currently supports single library-only packages, not multi-package
  workspaces. If an exit-`2` log hits this in Symbiote, report command, exit
  code, tree hash, error output, and `events.jsonl` to the `rti` maintainer
  instead of working around it silently.

## 6. Prevent-at-Strongest-Layer Feedback Loop `[L1]`

For every `publishable` change and bug fix:

1. Apply `spec/PREFERENCES.md` §1's unified five-rung shift-left ladder
   (`Types -> Proofs -> Lints -> Tests -> Prose`). Structural and API-misuse
   classes skip Proofs.
1. Implement the minimal change plus regression tests (`tests/unit` and
   `tests/property`, plus integration or `.feature` tests when boundary
   behavior changed).
1. Run every applicable §1 `publishable` commit gate in order, then commit
   atomically per `atomic-changes`.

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

- **Surviving mutant (`RTI survived`)**: extract line numbers, failing suite,
  and source diff, then tighten types/code or add targeted assertions in the
  surviving suite until `RTI passed` with 0 survivors:

```bash
RUN_DIR=target/rti/run-<ID>
FILE=<REL_FILE_PATH>
jq -r --slurpfile ev "$RUN_DIR/events.jsonl" '
  ($ev | map(select(.kind == "mutant_verdict"
      and (.details.evidence.suites | contains(["survived"]))))
    | map({key: .mutant, value: .details.evidence.suites}) | from_entries) as $s |
  .selected[].candidate | select($s[.id] != null)
  | "\(.start) \(.end) \($s[.id] | join("/")) \(.original) => \(.replacement)"
' "$RUN_DIR/campaign.json" | while read -r s e st rest; do
  line=$(head -c "$s" "$FILE" | wc -l)
  echo "L$((line + 1)) [$st] $rest"
done
```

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

## 9. Gates Inside a Plan Task (`active`) `[L3]`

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
