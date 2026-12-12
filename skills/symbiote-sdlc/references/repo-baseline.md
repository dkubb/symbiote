# Repository Baseline (`vs-next` Reference)

Use `/Users/dkubb/workspace/dkubb/vs-next/` (`verin`) as the canonical
structural, tooling, and verification reference for `symbiote-2026-dec`.

## 1. Command router and no-Python rule

- Route all repository commands through a self-hosted `xtask` crate
  (`cargo xtask <cmd>`), with thin `just <cmd>` wrappers for local use.
- Run `cargo xtask <cmd>` directly in CI without `just`.
- Keep `symbiote-2026-dec` free of Python scripts. Write repo automation in
  `xtask` (Rust) or minimal strict POSIX/bash wrappers (`set -euo pipefail`,
  `errtrace`, checked by `shellcheck` and `shfmt`).

## 2. Workspace and lint baseline

Match `vs-next` from the first workspace commit and ratchet upward:

- **Toolchain & formatting**: Rust 2024 edition, exact pinned channel in
  `rust-toolchain.toml` (`profile = "minimal"`, components `rustfmt`,
  `clippy`), `rustfmt.toml` (`edition = "2024"`, `max_width = 100`,
  `use_small_heuristics = "Max"`), and `.mado.toml` (`mado` Markdown linting,
  80-character line limit, 4-space nested list indent).
- **No `unsafe`**: `#![forbid(unsafe_code)]` across every workspace crate,
  consumer fixture, and `xtask`.
- **Workspace Rust lints**: `unsafe_code = "forbid"`, `warnings = "deny"`,
  `missing_docs = "deny"`, `future_incompatible`, `let_underscore_drop`,
  `unused`, `rust_2018_idioms`, `rust_2024_compatibility`, `unexpected_cfgs`.
- **Workspace Clippy lints**: `all = "deny"`, `pedantic = "deny"`,
  `unwrap_used = "deny"`, `expect_used = "deny"`, `panic = "deny"`,
  `todo = "deny"`, `unimplemented = "deny"`, `unreachable = "deny"`, plus
  ratcheted `restriction` lints and custom `dylint` lints (with
  `MachineApplicable` auto-fixes wherever safe).
- **Domain refinement types**: prefer `verin` (from `vs-next`) for
  parse-don't-validate refinement types, closed sets, and cross-field domain
  models.

## 3. Tiered verification cadence

Preserve three distinct tiers (never wire deep checks into `cargo xtask ci`):

- **Fast dev loop (seconds)**: `cargo xtask check`, `fmt-check`, `lint`,
  `test`, `verify` (AST hygiene and TCB manifest), `docs` (`mado`),
  `shell-lint`.
- **PR / milestone gates (bounded, deterministic)**: `cargo xtask ci`,
  `coverage` (100.00% 4-axis coverage — 0 missed regions, functions, lines,
  and branches, 0 `#[coverage(off)]`), `doc-build`, `deny`, plus applicable
  sparing formal checks (Lean, Verus, or Kani where adopted).
- **Opt-in / scheduled deep checks**: `cargo xtask mutants`, `rti` / `rti-all`
  (`rust-test-isolator` per-function 100% 4-axis coverage), `fuzz`, and
  proof-mutation sweeps (`verus-mutants` or Lean mutation where adopted).

## 4. TCB, supply-chain, and CI pinning

- Maintain an explicit `docs/verification.md` manifest for any Trusted
  Computing Base (TCB) bridges or formal escapes, audited mechanically by
  `cargo xtask verify`. Forbid unrecorded soundness escapes (`admit`, `assume`,
  `sorry`, `axiom`, `unsafe`, `partial`, `native_decide`).
- Pin every GitHub Action by full commit SHA with a version comment, verify
  downloaded binaries by SHA-256, and audit CI logs after workflow edits to
  confirm caches hit without unexpected downloads or rebuilds.
