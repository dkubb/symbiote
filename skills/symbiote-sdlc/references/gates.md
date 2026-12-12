# Tiered Verification Gates and RTI Feedback Loop

Match verification to the exact lifecycle trigger. Do not over-verify during
rapid edits, and never skip required deeper verification before a `publishable`
commit, PR handoff, or periodic drift audit.

## 1. Trigger-to-Gate Matrix

| Trigger | Run These Gates | Do Not Run Here |
| --- | --- | --- |
| **Inner edit loop** (rapid iteration on one type or function) | Narrowest targeted check: `cargo xtask check`, targeted `cargo test`, or single-function RTI (`--function <REL_FILE_PATH> <MOD_PATH::FN_NAME>`). | `cargo xtask ci`, full `coverage`, `rti-all`, `mutants`, `dst`, `fuzz`. |
| **`provisional` checkpoint** (exploratory spike commit on a task branch) | Fast dev loop only: `cargo xtask fmt-check`, `cargo xtask check`, `cargo xtask lint`, targeted `cargo xtask test`, `cargo xtask docs` (if Markdown changed). | `coverage`, `rti --mutate`, `rti-all`, `mutants`, `dst`, `fuzz`. |
| **`publishable` commit** (every retained atomic commit) | 1. Fast dev loop: `cargo xtask fmt-check`, `cargo xtask lint`, `cargo xtask verify`, `cargo xtask docs` (if Markdown changed). 2. Formal checks: `cargo xtask verus` (if domain types or proofs changed) and sparing Lean check (if Lean changed). 3. Workspace 4-axis coverage: `cargo xtask coverage` (100.00%, 0 missed). 4. Diff-scoped RTI: `cargo xtask rti` (or `"$RTI_BIN" --coverage --mutate`) on changed production functions (0 survivors). | Full-workspace `rti-all`, full-workspace `mutants`, `dst`, `fuzz` (unless explicitly requested). |
| **PR / milestone handoff** (task ready to integrate into `main`) | `cargo xtask ci`, `cargo xtask coverage`, `cargo xtask doc-build`, `cargo xtask deny`, plus applicable `cargo xtask verus` and sparing Lean checks. | Heavy fuzzing or full-workspace mutation sweeps inside `cargo xtask ci`. |
| **Periodic / pre-push / explicit deep audit** (drift check, release hardening, or requested audit) | `cargo xtask rti-all`, `cargo xtask mutants`, `cargo xtask dst`, `cargo xtask fuzz` (and `verus-mutants` or Lean mutation where adopted). | Never run on every edit or wire into ordinary `cargo xtask ci`. |

Rules:

- Never silently weaken a gate, skip a required tier check, or add
  `#[coverage(off)]` to force a green run.
- If a required tool is unavailable in the environment, stop and report the
  exact missing tool and skipped scope rather than claiming the gate passed.

## 2. Environment Configuration (OSS-Safe)

Resolve local binaries via `PATH` or environment variables. Never hardcode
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
  mutants. Run all `--mutate` checks sequentially inside a checkout.

## 3. Required Rust Test Structure (Zero Incidental Coverage)

RTI grades every public production function **independently** against its own
unit tests and its own property tests. Both suites must reach 100.00% coverage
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
  needs isolated RTI unit and property tests, define it as `pub fn` inside a
  private submodule (`mod helpers;`) and re-export it with
  `pub(crate) use helpers::...;` in `lib.rs`.
- Private helpers must reach 100.00% coverage from at least one same-module
  public client's isolated run (no directly named test module for private
  helpers).

## 4. RTI Commands

Diff-scoped pre-commit gate (every function changed relative to `HEAD`):

```bash
cargo xtask rti
# or directly:
"$RTI_BIN" --coverage --mutate
```

Target one added or changed function sequentially during iteration:

```bash
"$RTI_BIN" --coverage --mutate \
  --function <REL_FILE_PATH> <MOD_PATH::FN_NAME>
```

Pass the **module-qualified** name (for example `net::PetriNet::try_new`, not a
bare function name).

Periodic or pre-push full-workspace drift audit:

```bash
cargo xtask rti-all
```

Coverage-only audit across every function in the workspace:

```bash
"$RTI_BIN" --coverage --all-functions
```

## 5. Prevent-at-Strongest-Layer Feedback Loop

For every `publishable` change and bug fix:

1. **Prevent at the strongest layer first**: ask what should kill the bug or
   mutant in priority order:
    1. **Construction** (make invalid states unrepresentable with `verin`).
    1. **Types and formal proofs** (compile-time, Verus, or sparing Lean
       invariant).
    1. **Isolated unit and property tests**.
1. **Implement the minimal change** plus regression tests (`mod tests` and
   `mod proptests`, plus integration or `.feature` tests when boundary behavior
   changed).
1. **Run the `publishable` commit gates** from Section 1 in order: fast dev
   loop, applicable formal checks, `cargo xtask coverage`, then diff-scoped RTI
   (`unit=true`, `property=true`, `combined=true`, 0 surviving mutants).
1. **Commit atomically** per `atomic-changes` only after every required gate is
   green.

## 6. Diagnosing RTI Failures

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
