# DST Hunt Operating Loop

This reference defines the operating loop for running Symbiote's continuous
Deterministic Simulation Testing (DST) hunter (`sym watch`), validating its
detection path with `cargo xtask dst-canary`, triaging findings into
`plan.yaml`, comparing round-over-round coverage readings, and bounding host
CPU, memory, and disk usage.

## 1. Explicit Authority Gate `[L4]`

- **Explicit start and restart authority**: a DST hunt (`sym watch --continuous`
    or any standing `sym watch` hunter session) starts or restarts **only on an
    explicit instruction from Dan**. A coordinator or parent agent may relay
    Dan's explicit instruction inside a task contract, never invent or
    auto-schedule a hunt.
- **No silent or automated starts**: agents, subagents, post-merge hooks,
    scheduled local cron jobs, and CI workflows must never auto-start,
    auto-restart, or leave a continuous DST hunt running without Dan's explicit
    instruction.
- **Distinction from targeted task verification**: single-seed replay commands
    (`cargo xtask dst --profile bounded --start-seed <S> --seeds 1 ...`) during
    active bug triage or fixing, and task-scoped `cargo xtask dst-canary`
    checks, remain opt-in verification commands (never wired into
    `cargo xtask ci` or `pre-push`).
- **Observation-only watcher scope**: `sym watch` operates strictly as a
    read-only observer over immutable detached Git worktrees. It never edits
    tracked repository files, never modifies `main`, never auto-commits code or
    plan edits, and never bypasses `plan.yaml` via `dag-chart`.

## 2. Pre-Flight Planted-Defect Canary `[L2]`

A hunter that reports only passes is indistinguishable from a broken hunter
that executes nothing. Run a full pre-flight planted-defect canary
(`--target all`, without `--dry-run`) before launching a new hunt round, before
trusting a quiet (zero-finding) round, and after changing `sym watch`,
`cargo xtask dst`, or `symbiote-sim` runner or receipt plumbing:

```bash
cargo xtask dst-canary [--target <all|kernel|file-store|app>] \
  [--seeds-per-window <1..=16>] [--pass-budget-secs <30..=3600>] [--dry-run]
```

(`--target <kernel|file-store|app>` and `--dry-run` are for debugging the
canary itself, not substitutes for a full pre-flight pass.)

`cargo xtask dst-canary` exercises three distinct subsystems — kernel
(`kernel_commands`), file store (`durable_worlds`), and application
(`app_crash_and_resume`) — and verifies five invariants for each target:

1. Creates a disposable Git worktree and temporary `canary-dst-*` branch with a
    seed-gated defect reachable only at a chosen seed inside Window 2.
1. Runs `sym watch --continuous` across Window 1 and Window 2, confirming that
    Window 1 passes and Window 2 fails and appends a `DstSeed` `ReproWitness`
    (linked to `@SIM-30`) with a persisted SHA-256 pass output artifact.
1. Runs the logged `replay="..."` command inside the disposable worktree and
    confirms identical `DST-FAILURE` reproduction (matching track, seed, and
    defect marker).
1. Runs `sym babl-f report --json` against the canary signal log and confirms
    the finding appears in both `clusters` and `orthogonal_challenges`.
1. Removes the disposable worktree, scratch directory, and temporary
    `canary-dst-*` branch unconditionally on exit (including on failure).

If `cargo xtask dst-canary` fails, stop and repair the hunter before launching
a hunt round.

## 3. Starting, Observing, and Stopping the Hunter `[L1]`

*Preconditions: requires an explicit instruction from Dan (§ 1), a passing
pre-flight `cargo xtask dst-canary` (§ 2), and no concurrent `sym watch`,
`dst-mutants`, or `rti --mutate` process against the same repository (§ 6).*

### Start the hunter (only after Dan's explicit instruction)

Run `sym watch` in continuous exploration mode against the target local ref
(typically `main`):

```bash
sym watch --continuous \
  --ref main \
  --dst-seeds 25 \
  --pass-budget-secs 300
```

Key flags and active defaults on `sym watch`:

- `--continuous`: explore non-overlapping DST seed windows across consecutive
    idle cycles (omitting `--continuous` runs `single_pass`: evaluates each new
    commit once and sleeps until `--ref` advances).
- `--ref <REF>` (default `main`) and `--repo <DIR>` (default `.`): local Git
    ref and repository watched for commit advances.
- `--dst-seeds <1..=100000>` (default `25`): bounded seed window size passed to
    `cargo xtask dst --profile bounded`.
- `--pass-budget-secs <1..=3600>` (default `300`): per-pass wall-clock timeout
    applied uniformly to every pass (`static_verify`, Window 1 `full_suite`,
    Window 2+ `seed_tracks_only`, `dst_cov_probe`, and `dst_mutants_probe`);
    optionally cap an entire exploration cycle with
    `--max-window-budget-ms <1..=86400000>`.
- `--signal-log <FILE>`: append-only JSONL causal signal log path. Defaults to
    `<git-common-dir>/symbiote/babl-f-signals.jsonl` (resolved via
    `git rev-parse --git-common-dir` so seed cursors and findings persist
    outside temporary scratch directories across restarts).
- `--scratch-dir <DIR>`: optional root holding detached worktrees
    (`symbiote-watch-wt-*`) and isolated Cargo target directories
    (`symbiote-watch-target-*`).
- `--poll-ms <1..=60000>` (default `2000`): sleep interval between idle ref
    polls.
- `--max-passes <1..=4>` (default `2`: `static_verify` then `dst_sweep`; `3`
    adds `dst_cov_probe`; `4` adds `dst_mutants_probe`), plus optional periodic
    cadences `--cov-probe-every <1..=10000>` and
    `--mutants-probe-every <1..=10000>`. With default `--max-passes 2`, pass
    `--cov-probe-every <N>` (or `--max-passes 3`) to log `coverage_reading`
    entries automatically, or run `cargo xtask dst-cov` manually between rounds
    per § 5.
- `--once` or `--max-cycles <1..=100000>` (mutually exclusive): run a bounded
    number of cycles and exit cleanly (omitting both runs until `SIGINT` or
    `SIGTERM`); `--json` emits structured JSON summaries.

Worktree reuse and Window 2+ fast sweeps:

- `CommitBuildCache` pins at most one detached worktree and isolated Cargo
    target directory per commit OID and reuses both across consecutive windows
    on that same commit.
- Window 1 on a commit runs the full `symbiote-sim` and `app_dst` suite
    (`full_suite`). Window 2 and all later windows on the same commit pass
    `--seed-tracks-only` to `cargo xtask dst` (`seed_tracks_only`), still
    requiring a complete receipt from every track in `SEED_WINDOW_TRACKS`.

### Observe progress, signals, and artifacts

1. **Summarize findings read-only:** run `sym babl-f report`
    (`[--repo <DIR>] [--signal-log <FILE>] [--preferences <PATH>] [--json]`) to
    inspect deterministic weakness `clusters`, preference alignment, and
    `orthogonal_challenges`. `sym babl-f report` is read-only and safe to run
    while a single `sym watch` instance is active.
1. **Inspect `babl-f-signals.jsonl` (V2 schema):** every newly emitted JSONL
    record uses top-level `format_version: 2` (retaining `format_version: 1`
    strictly for legacy read compatibility) and contains:
    - `event_id`: causal `EventId` (producer `7` for `sym watch`).
    - `event`: validated `symbiote-babl` `SignalEvent` (`format_version: 1`,
        `ClaimStatus::Observed`), carrying `ReproWitness::DstSeed` (`seed`,
        `scenario` `@SIM-30`, and optional `artifact_digest`) on DST failures.
    - `seed_window` (optional JSON object with fields `start_seed`,
        `seed_count`, and `next_seed`): advances the commit's exploration
        cursor only on completed sweeps.
    - `coverage_reading` (optional JSON object with fields `covered_lines` and
        `total_lines`): recorded when `dst_cov_probe` runs.
1. **Inspect persisted SHA-256 pass artifacts:** every failed pass
    (`oracle_failed` or `harness_failed`) persists bounded combined output
    (at most `256 KiB`, preserving 1/4 head and 3/4 tail so trailing
    `DST-FAILURE` lines survive verbose logs) under
    `<signal_log_dir>/artifacts/` with content-addressed `sha256_<64-hex>`
    filenames.
1. **Monitor per-track throughput and receipt honesty:** on passing runs,
    `cargo xtask dst` prints `dst: throughput (slowest first):` so slow tracks
    cannot silently starve fast ones. On failing runs, `cargo xtask dst` still
    audits track receipts to separate completed oracle failures from build
    errors or incomplete sweeps.

### Stop cleanly and verify zero leftovers

Stop a hunt in one of three ways:

- Send a cooperative interrupt (`SIGINT` or `SIGTERM`) to exit cleanly with
    `stop_reason: "interrupted"` and tear down the active scratch worktree.
- Bound the run up front with `--max-cycles <N>` (`max_cycles_reached`) or
    `--once` (`completed_once`).
- Advancing `--ref` mid-cycle automatically preempts the active pass
    (`preempted`), removes the prior commit's worktree and target directory,
    and pins the new commit.

After stopping any hunt or canary run, verify zero lingering scratch state:

1. Confirm zero `symbiote-watch-wt-*` or `symbiote-watch-target-*` directories
    remain under the scratch directory.
1. Run `git worktree list` to verify no detached watch or `canary-dst-*`
    worktrees remain (run `git worktree prune` if a run was killed forcefully).
1. Run `git branch --list 'canary-dst-*'` to confirm zero temporary canary
    branches remain.

## 4. Finding Triage and Resolution Pipeline `[L2]`

Process every DST failure in this exact five-step order, keeping triage and
`plan.yaml` registration strictly separate from task-worktree code fixes:

1. **Deduplicate by normalized failure signature:** group raw `DST-FAILURE`
    lines (up to `64` parsed per sweep) using `normalize_failure_signature`
    (which elides only numeric domain identifiers such as `*Id(...)`, `job N`,
    `event N`, and `scope N` while keeping non-identifier numbers and error
    variants verbatim) alongside `sym babl-f report` weakness clusters
    (`clusters` and `orthogonal_challenges`). Track one root failure class per
    normalized signature instead of creating duplicate tasks for repeated seeds.
1. **Replay verbatim on current `main` (or current watched `--ref`):** copy and
    execute the exact `replay="..."` command from the logged `DST-FAILURE` line
    against current `main` (or the current tip of `--ref` when hunting a
    non-`main` integration branch). For example, a single-seed witness logs:

    ```bash
    cargo xtask dst --profile bounded --start-seed <S> --seeds 1 \
      --trials <T> --filter 'test(=seed_window::<track>)'
    ```

    (A whole-window witness logs `--start-seed <S> --seeds <N>` instead of
    `--seeds 1`; run whichever `replay="..."` string was logged verbatim.)
    Confirm `repeats=true` so standalone execution rules out transient
    host-load artifacts. If the defect no longer reproduces on current `main`,
    record the stale disposition (for example via `sym babl-f decide`) and do
    not open a stale fix task.
1. **Verify Bug vs. Missing Feature (`spec/PREFERENCES.md` §4):** before filing
    any `T-BUG-*` task, confirm that an **existing** Symbiote feature is
    failing its intended contract (citing the violated `.feature` `@TAG`,
    formal invariant, docstring/CLI contract, or ratified Dan intent). Never
    file an unproposed capability or a difference from conventional imperative
    tool-call harnesses as a bug — Symbiote intentionally encodes workflows
    declaratively in a Petri net so required processes are baked into the net
    rather than left to the model. If an end-to-end flow hits a gap that no
    existing feature promises, exhaust the current featureset first and surface
    any genuinely new capability to Dan as a Tier 6 proposal instead of filing
    `T-BUG-*`.
1. **Register the confirmed bug in `plan.yaml` via `dag-chart`:**
    - Add a tracked `Fix` task (`T-BUG-*`) to `plan.yaml` exclusively via
        `dag-chart` CLI commands (never hand-editing `plan.yaml` directly).
    - Commit external `plan.yaml` additions in a dedicated atomic commit
        ([`recursive-ratchet.md`](recursive-ratchet.md) § 3). Never piggyback
        `plan.yaml` edits onto code commits and never commit an expected-fail
        repro test directly onto `main`.
    - Record `Severity: S0|S1|S2|S3`, `caught_at`, `shift_left_candidate`, the
        violated existing feature/contract, track name, failing seed, trial
        count, exact replay command, and normalized failure class in the task
        contract, and log the catch (`severity`, `caught_at`,
        `fixed_at: open (<T-BUG-ID>)`, `shift_left_candidate`) in the discovery
        session's `Outputs` §5. Never leak local scratch/worktree paths or
        ephemeral hunter commit SHAs into `plan.yaml` or commit messages.
1. **Claim the task in its dedicated `dag-chart` worktree and fix it with
    `symbiote-sdlc` bug-to-class rules:** follow `surface-hardening`,
    [`../SKILL.md`](../SKILL.md) Process § 3, [`gates.md`](gates.md) § 6, and
    [`recursive-ratchet.md`](recursive-ratchet.md) § 6:
    - Follow the 2-commit characterization-to-fix history and hybrid-check rule
        in `spec/PREFERENCES.md` §1 (Commit 1 adds passing characterization
        test(s) in their final locations pinning exact pre-fix behavior `A` and
        passing gates on pre-fix code, keeping any `#[should_panic]` probe
        strictly uncommitted and local).
    - Answer the **universal finding-to-ladder gate and twins check**
        (`spec/PREFERENCES.md` § 1:
        `Types/Verin -> Proofs/Verus -> Lints -> Tests -> Prose`), record the
        one-line **Ladder Decision** per finding class, land the strongest
        practical structural fix alongside compiler-enforced callers and
        same-module twins in Commit 2 while flipping Commit 1's assertions from
        `A` to `B` in the same diff, prove `old_code + new_test => FAIL` in an
        ephemeral Copy-on-Write worktree, and record introducing commit SHAs
        (genealogy) in the fix commit and `plan.yaml` evidence.
    - Keep Gherkin `.feature` specs (100% `@TAG` bindings), `verin`/Verus
        proofs (zero escapes, zero auto-chosen triggers), and Rust in lockstep,
        verifying 100.00% 4-axis coverage (`cargo xtask coverage --fixed` and
        `--property`) and diff-scoped `cargo xtask rti` (0 survivors).
    - Queue an async `T-SWEEP-*` task via `dag-chart` (`<5 min` fast-disprove
        `ast-grep` probe at `<fix-commit>~1`), record `fixed_at` in the
        `T-BUG-*` completion `evidence`, and escalate `>= 2` clusters to
        `T-ARCH-*` or `T-RATCHET-*` with `<fix-commit>~1` backtests.

## 5. Coverage Readings to Compare Each Round `[L2]`

Capture and compare two distinct coverage readings between hunt rounds:

1. **DST-only production coverage (`cargo xtask dst-cov`):** measures regions,
    functions, and lines covered across production crates (`crates/symbiote-*`,
    excluding `symbiote-sim`) strictly by `symbiote-sim --test sim_scenarios`
    in isolated `target/dst-cov`. When `--cov-probe-every <N>` (or
    `--max-passes 3`) is enabled on `sym watch`, compare `coverage_reading`
    (`covered_lines` / `total_lines`) across consecutive probes; an
    `uncovered plateau detected` signal (`uncovered_lines > 0` and
    `covered_lines <= previous.covered_lines`) means the current seed tracks
    are no longer reaching new production code and DST-uncovered lines and
    branches should drive new tracks, generators, or fault profiles.
1. **Independent 4-axis workspace and `xtask` coverage suites:** run
    `cargo xtask coverage --fixed` (excluding external `binary(=property)`
    targets and transitional `proptests::`) and
    `cargo xtask coverage --property` (running only external
    `binary(=property)` targets and transitional `proptests::` with
    `PROPTEST_RNG_SEED=0`). Both run in strict 100.00% 4-axis zero-miss mode
    by default across the workspace and standalone `xtask`.

**Coverage honesty rule:** 100.00% 4-axis unit and property coverage does
**not** prove the absence of bugs. Multi-step interleavings, crash and
power-loss boundaries, and cross-crate protocol sequences can still fail under
DST even at 100.00% line and branch coverage. Use `cargo xtask dst-cov` each
round to expose production paths that DST does not yet exercise.

## 6. CPU, Memory, and Disk Limits `[L3]`

Keep every hunt bounded so exploration never starves interactive work or fills
local storage:

- **Single-slot commit build cache (`CommitBuildCache`):** at most one active
    detached scratch worktree (`symbiote-watch-wt-*`) and one isolated Cargo
    target directory (`symbiote-watch-target-*`) exist on disk per watcher at
    any time. Advancing to a newer commit removes the prior worktree and target
    directory before pinning the replacement, and startup removes any stale
    `symbiote-watch-*` directories.
- **Bounded harness-failure retries (`MAX_CONSECUTIVE_HARNESS_FAILURES = 3`):**
    after `3` consecutive `harness_failed` outcomes on a commit, `sym watch`
    stops retrying that commit until `--ref` advances so a broken build or host
    error cannot spin CPU indefinitely.
- **Isolated tool target directories:** `cargo xtask dst` isolates into
    `target/dst-sweep`, `cargo xtask dst-cov` into `target/dst-cov`,
    `cargo xtask dst-mutants` into `target/dst-mutants`, and
    `cargo xtask dst-canary` into `target/dst-canary`, protecting the main
    workspace Cargo build cache and keeping disk footprint bounded and prunable.
- **Bounded wall-clock, seed, and artifact caps:** enforce
    `--pass-budget-secs <1..=3600>` (default `300`), optional
    `--max-window-budget-ms <1..=86400000>`, `--dst-seeds <1..=100000>`
    (default `25`, persisted cursor capped at `1_000_000_000`), persisted pass
    output artifacts capped at `256 KiB` (`MAX_WATCH_PASS_OUTPUT_BYTES`), and
    at most `64` parsed `DST-FAILURE` diagnostics per sweep
    (`MAX_PARSED_DST_FAILURES`).
- **Strictly opt-in tiering and non-concurrency:** keep `sym watch`,
    `cargo xtask dst`, `cargo xtask dst-cov`, `cargo xtask dst-mutants`, and
    `cargo xtask dst-canary` strictly opt-in — never wire them into
    `cargo xtask ci`, the fast dev loop, or `pre-push`. Never run multiple
    `sym watch` instances against the same repository or signal log
    simultaneously (read-only `sym babl-f report` is safe during an active
    watch), and never run `dst-mutants` or `rti --mutate` concurrently in the
    same checkout.
