# Symbiote

Symbiote is a Rust-based agentic workflow harness assembled as a framework of
deep, decoupled libraries. Models and humans build, compose, and dynamically
splice externalized hierarchical workflow nets on demand to accomplish a goal.

## Architecture

Symbiote separates pure sans-I/O workflow semantics from external effects
across six strictly layered tiers (`dep.tier < pkg.tier`, verified mechanically
by `cargo xtask verify`). See [docs/architecture.md](docs/architecture.md) for
the full dependency DAG and injectable port inventory.

| Tier | Crate / Package | Role |
| --- | --- | --- |
| 0 | `crates/symbiote-petri` | Generic constrained Colored Petri Net, hierarchical `WorkflowNet`, and safe `splice`. |
| 0 | `crates/symbiote-event-log` | Timestamp-free causal `EventLog`, sealed `Accepted` facts, and permanent rejected-ID consumption. |
| 0 | `crates/symbiote-context` | Immutable bounded `Context`, longest-common-prefix `join`, and content-addressed `EffectiveInput`. |
| 1 | `crates/symbiote-atlas` | Externalized `WorkflowNet` `Pattern` catalog, combinators, JSON Schema export, and optional `routing`. |
| 1 | `crates/symbiote-kernel` | Witnessed state-transition kernel, replay-derived `ExecutionState`, scoped composites, and retry safety. |
| 1 | `crates/symbiote-scheduler` | Pure read-only capacity planner, deterministic `(rank, causal_depth, job_id)` ordering, and `SessionDisposition`. |
| 2 | `crates/symbiote-babl` | Pure `#![no_std]` causal signal, claim-lifecycle, backtest, preference, and trade-off schema. |
| 2 | `crates/symbiote-plan` | Pure `dag-chart` `plan.yaml` parser, acyclic `TaskGraph` validator, and `WorkflowNet` compiler. |
| 2 | `crates/symbiote-runtime` | Steppable `Coordinator`, durable persistence stores, `ProducerDescriptor` provenance, and injectable effect ports. |
| 2 | `crates/symbiote-provider-contract` | Shared provider wire DTOs, strict JSON Schema rendering, prompt bounds, and fail-closed ACL validation. |
| 3 | `crates/symbiote-adapter-cli` | Local CLI provider adapter (`agy`, `codex`) behind injectable process and cgroup v2 containment seams. |
| 3 | `crates/symbiote-adapter-llm` | `OpenResponses` `/responses` HTTP provider adapter behind injectable HTTP transport seams. |
| 3 | `crates/symbiote-babl-runner` | Wave B/C orchestration workflows (`watch`, `review`, `babl-f`, `backtest`, telemetry) behind injectable ports. |
| 4 | `crates/symbiote-sim` | Seeded Deterministic Simulation Testing (DST) world implementing every injectable `Port` trait in [docs/architecture.md](docs/architecture.md#4-injectable-port-and-domain-trait-inventory). |
| 5 | `apps/symbiote` (`sym`, `symbiote`) | Application composition root, CLI parser, durable `Session` runner, status inspection, and reconciliation. |

## CLI Usage

The composition root in `apps/symbiote` builds the `sym` (and `symbiote`) CLI
binaries:

```bash
# Run the hierarchical WorkflowNet dynamic Splice simulation demo
cargo run -p symbiote --bin sym -- demo --seed 1 --chaos --json

# Run a multi-seed chaos Deterministic Simulation Testing sweep
cargo run -p symbiote --bin sym -- dst --start-seed 1 --seeds 25 --json

# Emit the structured provider response JSON Schema
cargo run -p symbiote --bin sym -- schema

# Run a live provider Session (agy, codex, or openresponses)
cargo run -p symbiote --bin sym -- run \
  --provider codex \
  --goal "Verify workspace invariants" \
  --worker-mode read-only \
  --max-ticks 128

# Validate and compile a dag-chart plan.yaml without executing workers
cargo run -p symbiote --bin sym -- run-plan plan.yaml \
  --provider codex \
  --worker-mode read-only \
  --capacity 2 \
  --filter runnable \
  --catalog starter \
  --task-timeout PT45M \
  --dry-run

# Compile and execute a dag-chart plan.yaml with concurrent CLI workers
cargo run -p symbiote --bin sym -- run-plan plan.yaml \
  --provider codex \
  --worker-mode read-only \
  --capacity 2 \
  --filter runnable \
  --catalog starter \
  --task-timeout PT45M \
  --state-dir .symbiote-state

# Inspect durable Session disposition read-only
cargo run -p symbiote --bin sym -- status .symbiote-state --json

# Reconcile stranded InDoubt Jobs with operator retry evidence
cargo run -p symbiote --bin sym -- reconcile \
  --state-dir .symbiote-state \
  --all \
  --evidence "Verified external worker process exited cleanly"

# Watch a local Git ref and run budgeted verification passes in detached worktrees
cargo run -p symbiote --bin sym -- watch \
  --ref main \
  --once \
  --json

# Run a read-only babl-f cross-review against a pinned Git revision range
cargo run -p symbiote --bin sym -- review \
  --pack path/to/babl-f.pack.yaml \
  --rev main~1..main \
  --stratum L2 \
  --json

# Inspect causal signal clusters and preference alignment from an existing signal log
cargo run -p symbiote --bin sym -- babl-f report \
  --preferences spec/PREFERENCES.md \
  --json

# Rank promotion and compaction proposals (pass --record to append to the signal log)
cargo run -p symbiote --bin sym -- babl-f propose \
  --preferences spec/PREFERENCES.md \
  --json

# Record an explicit human ruling on a causal signal event
cargo run -p symbiote --bin sym -- babl-f decide \
  --target 1:1 \
  --verdict accept \
  --rationale "Adopt tighter boundary type" \
  --json

# Backtest a candidate detector against a 40-hex fix commit OID and its parent
FIX_COMMIT_OID="$(git rev-parse HEAD)"
cargo run -p symbiote --bin sym -- babl-f backtest \
  --fix "$FIX_COMMIT_OID" \
  --candidate "clippy::allow_attributes" \
  --json
```

See
[skills/symbiote-sdlc/references/babl-f-pack-schema.md](skills/symbiote-sdlc/references/babl-f-pack-schema.md)
for the `babl-f` review pack manifest schema used by `sym review --pack`.

### Check that a gate detects a flaw

Use `sym run-plan plan.yaml --gate-spec /checks/gates.json` to run commands
in each task's worktree. Keep the file, executables and path arguments
outside all writable worktrees. The version 1 JSON file can contain up to
256 KiB. For example, this gate checks that a regression test fails before
the fix and passes afterwards.

```json
{
  "format_version": 1,
  "gates": [
    { "program": "cargo", "args": ["test", "detects_timeout"], "timeout_secs": 60, "fails_before_work": true },
    { "program": "cargo", "args": ["test"] }
  ],
  "task_gates": {
    "T-DOCS": [{ "program": "cargo", "args": ["doc"] }]
  }
}
```

A `task_gates` entry replaces the default `gates` list for that task.
Each task needs 1 to 16 commands. Symbiote runs `program` directly with
`args` (default `[]`). Each invocation has its own `timeout_secs` limit
(1 to 3600 whole seconds, default 300).

Set the boolean `fails_before_work` only on checks that should detect the
flaw. It defaults to `false`. Commands from `--gate-cmd` never run before
work. After prerequisites finish, each marked command runs in file order
as a separate `gate_trial` step. A nonzero exit adds bounded stdout and
stderr to the first worker prompt. A pass, timeout, signal or launch error
stops the task before work. A trial consumes no try. On `--resume`, use the
same file. Symbiote reuses each recorded result and its output.

After each done claim, all commands run in order until one fails.
A failure feeds the next try, up to `--max-task-tries` (1 to 8, default 3).

### Stopping a plan

SIGINT and SIGTERM stop new submissions. Symbiote waits for workers and
gates to stop, saves complete answers and exits with status 130. A signal
does not request cancellation or spend a try. A worker failure that `sym`
observed before the signal still counts, as does a timeout. A failure
discovered only while stopping the worker leaves the Job in doubt. A complete
HTTP response counts, also one that reports an error.
A finished gate command counts if it failed or was the last command. If a
signal ended it, the Job stays in doubt.
An interrupted gate never starts another command.

While a stop is pending, Symbiote waits up to 31 times for 50 ms each,
regardless of `--poll-ms`. Stop attempts and progress take additional time.
Symbiote checks for results and retry evidence after the last wait.

The last `interrupted` NDJSON line lists the signalled Jobs in
`cancelled_job_ids`. Its `resumability` field tells you how to continue.

- `resumable` means you can use `--resume` with the same `--state-dir`.
    A stopped read-only worker can supply evidence for an automatic retry.
- `transient` means the run had no state directory. Check that any program
    named in a warning has stopped before starting the work again.
- `reconcile_required` means you must run `sym reconcile` before `--resume`.
    If the message warns that a program may still be running, check that
    each named program has stopped **before** you reconcile. Otherwise two
    workers could write to the same worktree.

If a crash interrupted `sym reconcile`, finish it with `sym reconcile`.
Neither `sym status` nor `--resume` treats its partial decision as permission
to repeat the work.

### Plan task time limits

Each try has a hard limit of `PT1H` by default. At `PT30M`, `sym` reports
`task_soft_limit` once with the task ID, try number and hard limit. Work
continues until it finishes or reaches the hard limit. Each `--gate-cmd`
gets the same hard limit and no soft warning. The process runner always
allows one hour. The shorter of that ceiling and the limit on the job or
gate command wins. An optional `--liveness-timeout-secs` can stop a silent
worker earlier.

The first blocked poll is immediate. The defaults allow 72,000 waits of
50 ms, enough for one hour. A shorter wait to report the soft limit does
not spend a full poll. If you change `--poll-ms` or `--max-blocked-polls`,
the polling budget can expire before the task limit.

Set `--task-timeout` to an ISO 8601 duration from `PT1S` through `PT1H`.
Use whole hours, minutes and seconds in that order. For example, `PT45M`
sets the hard limit to `PT45M` and the soft limit to `PT22M30S`. A dry run
shows both as `task_timeout` and `task_soft_limit`. The soft limit is always
half the hard limit, including for odd seconds.

A saved Session records the hard limit in whole seconds as
`task_timeout_secs` in `plan_bindings.json`. Omit `--task-timeout` on
`--resume` to reuse it. A different value is refused. Sessions without
the field use `PT1H`.

## Verification

Repository automation lives in the self-hosted `xtask` crate (`xtask/`) and is
organized into tiered verification commands:

- **Fast dev loop:**
    - `cargo xtask fmt-check` — verify Rust formatting across workspace and `xtask`.
    - `cargo xtask check` — type-check default, unified, and isolated feature builds.
    - `cargo xtask lint` — run Clippy with warnings denied across all targets.
    - `cargo xtask test` — run `cargo-nextest` suites and workspace doctests.
    - `cargo xtask docs` — lint Markdown documents with `mado`.
    - `cargo xtask verify` — enforce `#![forbid(unsafe_code)]`, no-Python,
        Tier 0 isolation, Verus zero-escape hygiene, port parity, Gherkin tag
        parity, plan/archive provenance, documentation path checks, and the
        Verus ensures snapshot. Use `--check <NAME>` to run one check or
        `--write-ensures` to regenerate the snapshot for diff review.
    - `cargo xtask preferences` — print the prose union of deterministic tool
        rules and residual preferences (optionally filtered by `--stratum`).
- **PR and milestone gates:**
    - `cargo xtask ci` — run `fmt-check`, `commit-msg`, `docs`, `verify`,
        `lint`, the isolated feature builds from `check`, `test`, `doc-build`,
        and `verus`.
    - `cargo xtask verus` — run Verus formal verification across every
        Verus-enabled package listed in
        [docs/verification.md](docs/verification.md) with per-package
        verified-obligation minimum floors. It checks the ensures snapshot
        before starting Verus.
    - `cargo xtask coverage --suite both` (or `--fixed` and `--property`
        separately) — run 4-axis LLVM-cov coverage (regions, functions, lines,
        branches) at strict 100.00% independently for fixed and property test
        suites.
    - `cargo xtask commit-msg [<RANGE> | --candidate <RANGE>]` — validate
        atomic commit subjects and `Task:` trailers over a Git revision range
        (add `--candidate <RANGE>` for stricter `git-review` admission checks).
    - `cargo xtask deny` — verify supply-chain licenses, advisories, and bans.
    - `cargo xtask rti` — run diff-scoped isolated coverage and mutation checks.
    - `cargo xtask merge-pr` — fail-closed verify PR CI, ancestry, and topology
        before fast-forwarding the base branch.
    - `cargo xtask merge-pr --show-line` — report the merge line, build states,
        and proposed next steps, which `merge-pr` can still refuse.
    - `cargo xtask try-reparent` — speculatively test reparenting a stacked
        branch onto a grandparent base.
    - `cargo xtask wt-gc` — report linked worktrees, duplicate `target/`
        footprint, and live-process/cleanliness guards (read-only by default;
        opt-in `--apply`).
    - `cargo xtask wt-add` — create a tracked Git worktree and CoW-seed local
        `.env`, `.env.local`, `.tools/`, and `target/` artifacts.
- **Opt-in deep checks:** `cargo xtask dst`, `cargo xtask dst-canary`,
    `cargo xtask dst-cov`, `cargo xtask dst-mutants`, `cargo xtask rti-all`,
    and `cargo xtask primitive-audit`.

## Key Documentation

- [docs/architecture.md](docs/architecture.md) — design principles, crate
    dependency DAG, and injectable port inventory.
- [docs/verification.md](docs/verification.md) — Verus proof surface, TCB
    boundaries, zero-escape policy, and repeatable clean-room rebuild recipe.
- [spec/GLOSSARY.md](spec/GLOSSARY.md) — canonical domain vocabulary and
    forbidden synonyms.
- [spec/PREFERENCES.md](spec/PREFERENCES.md) — ratified engineering preferences
    with structured constraint provenance.
- `spec/features/` — observable Gherkin behavioral contracts bound to
    executable tests.
- [docs/plan-archive.yaml](docs/plan-archive.yaml) — tracked archive for
    completed historical tasks compacted out of `plan.yaml`.
- [AGENTS.md](AGENTS.md) — repository invariants, commit rules, and tiered
    verification workflow.
