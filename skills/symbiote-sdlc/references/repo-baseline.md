# Repository Baseline (`vs-next` Reference)

Use `/Users/dkubb/workspace/dkubb/vs-next/` (`verin`) as the canonical
structural, tooling, and verification reference for `symbiote-2026-dec`.

## 1. Command router and no-Python rule `[L3]`

- Route all repository commands through a self-hosted `xtask` crate
  (`cargo xtask <cmd>`), with thin `just <cmd>` wrappers for local use.
- Run `cargo xtask <cmd>` directly in CI without `just`.
- Keep `symbiote-2026-dec` free of Python scripts. Write repo automation in
  `xtask` (Rust) or minimal strict POSIX/bash wrappers (`set -euo pipefail`,
  `errtrace`, checked by `shellcheck` and `shfmt`).

## 2. Workspace and lint baseline `[L3]`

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
  ratcheted `restriction` lints, `cargo xtask verify` checks, and `ast-grep`
  rules.
- **Domain refinement types**: prefer `verin` (from `vs-next`) for
  parse-don't-validate refinement types, closed sets, and cross-field domain
  models.
- **Repo-local skills**: store repo skills under `skills/symbiote-<name>/` with
  matching `name: symbiote-<name>` frontmatter, and index each one in
  `skills/README.md`.

## 3. Tiered verification cadence `[L3]`

Follow the exact trigger-to-gate matrix in [`gates.md`](gates.md) so edits stay
fast while `publishable` commits, PR handoffs, and periodic deep audits never
skip required verification. Never wire heavy fuzzing or full-workspace mutation
sweeps into `cargo xtask ci`.

## 4. TCB, supply-chain, and CI pinning `[L3]`

- Maintain an explicit `docs/verification.md` manifest for any Trusted
  Computing Base (TCB) bridges or formal escapes, audited mechanically by
  `cargo xtask verify`. Forbid unrecorded soundness escapes (`admit`, `assume`,
  `sorry`, `axiom`, `unsafe`, `partial`, `native_decide`).
- Reference external GitHub Actions by explicit version tags backed by
  `.github/workflows/actions.lock` (maintained via `gh actions-lock` and
  verified by `gh actions-lock --verify` and `cargo xtask verify`), forbid
  `-latest`/`:latest` runner or image tags and floating branch refs, verify
  downloaded binaries by SHA-256, and audit CI logs after workflow edits to
  confirm caches hit without unexpected downloads or rebuilds.
