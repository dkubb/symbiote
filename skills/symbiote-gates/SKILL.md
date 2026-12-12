---
name: symbiote-gates
description: >-
  Run tiered Symbiote verification gates including Rust Test Isolator (RTI)
  isolated 4-axis coverage and mutation feedback loops, Verus formal checks,
  and pre-commit/pre-push audit commands.
compatibility: Unified agent skills CLI
metadata:
  author: dkubb
  version: "2026-12-v1"
triggers:
  - "symbiote gates"
  - "rti"
  - "isolated coverage"
  - "mutation feedback loop"
  - "verus gates"
---

# Symbiote Gates (`symbiote-gates`)

Run fast, deterministic verification gates and the Rust Test Isolator (RTI)
isolated coverage and mutation feedback loop before every commit.

## 1. Environment Configuration (OSS-Safe)

Resolve local binaries via `PATH` or environment variables — never hardcode
machine-specific paths in repository files or scripts:

```bash
export RTI_BIN="${RTI_BIN:-rti}"
export RTI_MUTANTS="${RTI_MUTANTS:-cargo-verus-mutants}"
```

- `RTI_BIN` points to a `verin`-compatible `rti` binary.
- `RTI_MUTANTS` points `rti --mutate` at `cargo-verus-mutants` (or another
    configured mutation engine).
- **Never run two `rti --mutate` commands concurrently in the same checkout.**
    Mutation testing edits source files in place and restores them between
    mutants; run all `--mutate` checks sequentially inside a checkout.

## 2. Required Test Structure (Zero Incidental Coverage)

RTI grades every public production function **independently** against its own
unit tests and its own property tests — both must achieve 100.00% coverage
(regions, functions, lines, branches) and 0 mutation survivors on their own.

- In every Rust source file, place `mod tests` **before** `mod proptests`.
- Mirror the function's path under both modules:
    - Free function `foo` maps to `mod tests { mod foo { ... } }` and
        `mod proptests { mod foo { ... } }`.
    - Inherent method `Type::bar` maps to
        `mod tests { mod type_snake { mod bar { ... } } }` (same under
        `mod proptests`).
    - Trait method `<Type as Trait>::baz` maps to
        `mod tests { mod type_snake { mod trait_snake { mod baz { ... } } } }`.
- **Visibility rule:** RTI treats `pub(crate) fn` inside `lib.rs` as private
    and rejects directly named test modules for it. If a crate-internal helper
    needs its own isolated RTI unit and property tests, define it as `pub fn`
    inside a private submodule (`mod helpers;`) and re-export it with
    `pub(crate) use helpers::...;` in `lib.rs`.
- Private helpers must reach 100.00% coverage from at least one same-module
    public client's isolated run (no directly named test module for private
    helpers).

## 3. Commands

### A. Pre-Commit Diff-Scoped Gate (Before Every Commit)

Check every function changed relative to `HEAD`:

```bash
"$RTI_BIN" --coverage --mutate
```

Target specific added or changed functions sequentially while iterating on one
function at a time:

```bash
"$RTI_BIN" --coverage --mutate \
  --function <REL_FILE_PATH> <MOD_PATH::FN_NAME>
```

Pass the **module-qualified** name (for example `net::PetriNet::try_new`, not a
bare function name).

### B. Periodic or Pre-Push Full-Workspace Drift Audit

```bash
cargo xtask rti-all
```

For coverage-only auditing across every function in the workspace:

```bash
"$RTI_BIN" --coverage --all-functions
```

## 4. Feedback Loop (Every Change and Bug Fix)

1. **Prevent at the strongest layer first:** Ask what should kill a bug or
    mutant in priority order:
    1. **Construction** (make invalid states unrepresentable with `verin`).
    1. **Types and Verus proofs** (compile-time or SMT-verified invariant).
    1. **Isolated unit and property tests**.
1. **Implement the minimal change** plus regression tests (`mod tests` and
    `mod proptests`, plus integration tests when boundary behavior changed).
1. **Run fast gates:** `cargo xtask fmt-check`, `cargo xtask lint`,
    `cargo xtask verify`, and `cargo xtask verus` (when proofs or domain types
    change).
1. **Run 4-axis workspace coverage:** `cargo xtask coverage` (target 100.00%
    across regions, functions, lines, and branches with 0 missed).
1. **Run pre-commit RTI:** `"$RTI_BIN" --coverage --mutate` on every added or
    changed production function (must report `unit=true`, `property=true`,
    `combined=true`, and 0 surviving mutants).
1. **Commit atomically** per `atomic-changes` only after every gate is green.

## 5. Diagnosing RTI Failures

Every RTI run writes an artifact directory printed at the end
(`Events: target/rti/run-<ID>/events.jsonl`).

### If Coverage Fails (`unit=false` or `property=false`)

Check which suite missed lines or branches in `events.jsonl`, then inspect the
missed lines for that single suite:

```bash
cargo llvm-cov --package <PKG> --all-features --lib --show-missing-lines \
  -- <mod>::proptests::<fn_name>
```

Swap `proptests` for `tests` if `unit=false`. Add the missing branch or case to
that suite and re-run `"$RTI_BIN" --coverage --mutate`.

### If a Mutant Survives (`RTI survived`)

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

- Decide whether the mutation exposes a redundant or weak construct (tighten
    the type or code so the mutant cannot compile or cannot exist) or an
    assertion gap (add a targeted assertion in whichever suite survived —
    `unit`, `property`, or both).
- Re-run `"$RTI_BIN" --coverage --mutate` until `RTI passed` with 0 survivors.
