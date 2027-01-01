# `symbiote` Repository Rules

## Commits & Pull Requests

- Published commits must follow
    [atomic-changes](https://github.com/dkubb/skills/blob/main/skills/atomic-changes/SKILL.md),
    [git-review](https://github.com/dkubb/skills/blob/main/skills/git-review/SKILL.md),
    per-commit diff-scoped RTI, and `Task:` trailers. During active development
    on unshared task branches, workers may either commit verified atomic slices
    directly or use `[WIP]` checkpoint commits and rewrite them into canonical
    atomic commits before publishing (see
    [skills/symbiote-sdlc/references/gates.md](skills/symbiote-sdlc/references/gates.md)
    and cross-check `plan.yaml` after any rewrite).
- Follow [skills/symbiote-sdlc/SKILL.md](skills/symbiote-sdlc/SKILL.md) for all
    task planning, lockstep specification (`spec/GLOSSARY.md`,
    `spec/PREFERENCES.md`, `spec/features/*.feature`, Verus/sparing Lean, and
    Rust), handoffs, and SDLC ratcheting.
- Keep product commits and SDLC/SOP commits strictly separate.
- Enforce a strict **Bug vs. Missing Feature** boundary (`spec/PREFERENCES.md`
    §4): a bug (`T-BUG-*`) is strictly an **existing** feature that fails to
    work as intended against an established spec, invariant, contract, or
    ratified intent — never an unproposed capability or a difference from
    conventional imperative tool-call harnesses. Symbiote intentionally targets
    the minimum declarative Petri-net primitive set (simpler by design than
    conventional harnesses so required processes are baked into the net, not
    left to the model). Make end-to-end workflows work with the current
    featureset first, never add features speculatively (wait until a concrete
    use case blocks intended work), and align any genuinely new Tier 6 `Add`
    feature with Dan's explicit intent before filing or implementing it.
- For reviews and small code tasks invoking `codex` or `agy`, dogfood them
    through `sym run-plan` (each in its own worktree, using a `sym` binary
    copied outside every worktree; for personal Claude reviews call unmodified
    `claude -p` directly without proxying consumer OAuth tokens; pair the other
    two model families in Stage 2 review and use a non-author reviewer in
    Stage 3 history review) rather
    than calling `codex` or `agy` directly. Call `codex` or `agy` directly only
    when `sym` cannot do the job; log every fallback in `Outputs` §5 (exact
    `sym` command, exit code, and why — or the blocking tracked task ID when a
    verified live defect makes an attempt unnecessary). If the blocker is an
    untracked **bug in an existing `sym` feature**, file a repro and `T-BUG-*`
    task in `plan.yaml` (in its own PR); if it is an unproposed missing
    capability, exhaust the current featureset first and escalate a Tier 6
    feature proposal to Dan instead of filing it as a bug (see
    [skills/symbiote-sdlc/references/gates.md](skills/symbiote-sdlc/references/gates.md)
    §9,
    [skills/symbiote-sdlc/references/workflow-nets.md](skills/symbiote-sdlc/references/workflow-nets.md),
    and
    [skills/symbiote-sdlc/references/recursive-ratchet.md](skills/symbiote-sdlc/references/recursive-ratchet.md)
    §4; standardized 10-line templates and unconditional default routing
    `planned (T-WORKFLOW-REVIEWS-THROUGH-SYM)`).
- When creating, reviewing, or updating pull requests, follow
    [`.github/CONTRIBUTING.md`](.github/CONTRIBUTING.md).

## Tiered Verification Commands

All commands run via `cargo xtask <cmd>` (with thin `just <cmd>` wrappers
locally; CI runs `cargo xtask` directly without `just`):

- **One change** — Use `cargo xtask gate` or add `--level provisional`.
- **Fast dev loop:** `cargo xtask check`, `cargo xtask fmt-check`,
    `cargo xtask lint`, `cargo xtask test`, `cargo xtask docs`,
    `cargo xtask verify`, `cargo xtask preferences`.
- **PR / milestone gates:** `cargo xtask ci`, `cargo xtask verus`,
    `cargo xtask coverage`, `cargo xtask doc-build`, `cargo xtask commit-msg`,
    `cargo xtask deny`, `cargo xtask rti`, `cargo xtask merge-pr`,
    `cargo xtask try-reparent`.
- **Speculative reparenting (`cargo xtask try-reparent`):** run locally first
    (using isolated `--refmap=` upfront fetch and optional
    `--bisect-parent-prefix`, which binary-searches locale-independent replay
    plus `cargo xtask check` over the grandparent fork point and unmerged
    parent commits assuming monotonic pass/fail results in one reused detached
    worktree inside an exclusively created temp dir and shared
    `CARGO_TARGET_DIR`, aborting immediately on replay, `--abort`, or gate
    infrastructure and signal errors and running `cargo xtask test` only on
    the selected target), push a deterministic candidate with `--push-what-if`
    (after binding `--remote`'s verified URL to an ephemeral Git alias
    matching `gh`'s repository and pinning `--hostname github.com` and
    `--repo github.com/<owner>/<repo>`, lease-guarded onto a
    collision-resistant remote ref), and run `--collapse` (optionally with
    `--task` and `--dep`, overriding `dag-chart` via `DAG_CHART_BIN`) once
    paginated required-check rules and a verified latest `workflow_dispatch`
    attempt pass (unrelated suites never pass without a dispatch, and hosted
    CI is refreshed again after Stage 3 RTI before promotion). The candidate
    SHA is stable for the same source commits, target base tip, and flags
    (re-push `--push-what-if` if the base tip advances, and repeat
    `--bisect-parent-prefix` when targeting a parent prefix). Pending probes
    remain on the remote ref for retry. `--collapse` refuses `--task`/`--dep`
    on `parent-prefix` targets, rejects symbolic refs and branches checked out,
    rebasing (`--update-refs`), or bisecting (including ambiguous
    `BISECT_START` names) in any active non-bare worktree, requires a clean
    working tree before editing `plan.yaml`, preserves passing probes on local
    guard, branch-move, signal, or infrastructure failures (`xtask` itself
    returns `0` on pass, `3` on confirmed rejection with validated-span
    compiler or RTI evidence, and `1` on all other `xtask`, CLI, or raw `rti`
    exit-`2` errors, while outer `cargo` may exit `101` before `xtask` runs
    and signal termination yields no exit code), validates a single normalized
    `plan.yaml` edge before invoking `dag-chart` and parses normalized
    before/after `plan.yaml` to confirm `<task_id>.depends_on` dropped
    `<dep_id>` on exit `0` (distinguishing verified edge retention from
    unverified state), and rechecks ownership before reverse-CAS rollback if
    the post-promotion `plan.yaml` update fails (reporting an unconfirmed
    branch tip if rollback fails).
- **Opt-in / scheduled deep checks:** `cargo xtask rti-all`,
    `cargo xtask dst`, `cargo xtask dst-canary`, `cargo xtask dst-cov`,
    `cargo xtask dst-mutants`, `cargo xtask primitive-audit`. Never wire heavy
    fuzzing or mutation sweeps into `cargo xtask ci`.

## Non-Negotiable Repository Invariants

- **No unsafe code:** Keep `#![forbid(unsafe_code)]` across every workspace
    crate and `xtask`.
- **No Python:** Keep `symbiote-2026-dec` free of Python scripts; use the
    self-hosted `xtask` crate (using `verin`) or minimal strict POSIX/bash
    wrappers.
- **Verin & Verus across the board:** Model bounded domain types, closed sets,
    and cross-field invariants with `verin` (`#[verin::domain]`,
    `#[verin::closed_set]`, `#[verin::model]`, `verin::verus!`). Prove core
    invariants with `cargo xtask verus` with zero `admit`/`assume`/`assume_`/
    `uninterp`/`fndecl`/`verus_verify`/`exec_spec_unverified`/`inline_air_stmt`
    escapes and zero auto-chosen trigger notes.
- **Layer & vocabulary isolation:** Keep Tier 0 libraries (`symbiote-petri`,
    `symbiote-event-log`, `symbiote-context`) mutually independent and free of
    harness vocabulary, audited mechanically by `cargo xtask verify`.
- **Coverage:** Target 100.00% 4-axis coverage (0 missed regions, functions,
    lines, and branches) with zero `#[coverage(off)]` annotations anywhere.
- **CI pinning:** Reference external GitHub Actions by explicit version tags
    backed by `.github/workflows/actions.lock` (maintained via `gh actions-lock`
    and verified by `gh actions-lock --verify` and `cargo xtask verify`), and
    never use `-latest`/`:latest` runner or tool tags or floating branch refs.
