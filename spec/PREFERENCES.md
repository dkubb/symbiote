# Symbiote Engineering Preferences

This file records Dan's ratified engineering preferences for `symbiote`.
Preferences migrate upward into automated Clippy, `dylint`, `xtask verify`, or
Verus gates over time.

## 1. Domain Modeling and Verification

- **Verin and Verus first:** Use `verin` (`#[verin::domain]`,
    `#[verin::closed_set]`, `#[verin::model]`, `verin::verus!`) across the
    board so domain bounds and cross-field invariants are verified by Verus and
    cannot drift during design evolution.
- **Sparing Lean at the edges:** Reserve Lean for subtle cross-cutting edge
    laws that outgrow local Verus proofs.
- **Common DDD terms:** Prefer standard, well-known names from Petri net theory
    and event-sourced systems over bespoke terminology. Enforce one canonical
    term per concept in `spec/GLOSSARY.md`.

## 2. Architecture and Modularity

- **Framework of deep libraries:** Design the harness as independently useful
    deep modules assembled into a thin application binary.
- **Strict layer isolation:** Keep Tier 0 libraries (`symbiote-petri`,
    `symbiote-event-log`, `symbiote-context`) mutually independent and free of
    harness vocabulary.
- **Injectable I/O and DST seams:** Keep Tiers 0 and 1 pure and Sans-I/O so
    Deterministic Simulation Testing runs the exact production kernel and
    scheduler under seeded faults.

## 3. Code Quality and Tooling

- **Zero `unsafe`:** Enforce `#![forbid(unsafe_code)]` everywhere.
- **Zero Python:** Implement all repo checks and helpers in Rust (`xtask`) or
    strict POSIX/bash wrappers.
- **Mirror `vs-next` repo baseline:** Use `cargo xtask` router, `mado`
    Markdown linting, strict Clippy (`all`, `pedantic`, no `unwrap`/`expect`/
    `panic`/`todo`/`unimplemented`/`unreachable`), and tiered verification.
- **Automate preferences via `dylint`:** Candidate custom rules observed during
    execution are logged in task handoffs and promoted into `dylint` lints with
    auto-fixes wherever safe.
