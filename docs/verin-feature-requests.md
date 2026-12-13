# Upstream `verin` Feature Requests from `symbiote`

This document tracks concrete ergonomic and verification requests raised while
building the `symbiote` workspace against `verin`.

Current workspace pin: `https://github.com/dkubb/verin.git` rev
`125026ed390ff25d6d20344377719a699ed61cb8`. All seven original requests below
were raised against earlier `verin` revisions and are now addressed upstream as
of rev `125026ed390ff25d6d20344377719a699ed61cb8`. They remain recorded here as
historical context for adopting those capabilities across `symbiote`.

## 1. Support `struct`, `enum`, and `const` inside `verin::verus!`

**Status:** Resolved upstream in rev `125026ed390ff25d6d20344377719a699ed61cb8`.
`verin::verus!` now accepts `struct`, `enum`, `const`, and `ghost struct` items
directly, stripping ghost-only items and attributes under plain `cargo` and
attaching targeted `#[allow(missing_docs)]` for Verus-synthesized enum helpers
under `cargo-verus`.

**Historical friction:** Earlier revisions accepted `fn` and `impl` items only,
requiring dual `#[cfg]` blocks for Verus-visible data declarations:

- `crates/symbiote-context/src/lib.rs`: duplicated
    `pub const MAX_CONTEXT_ITEMS: usize = 256` and `pub struct Context<Item>`.
- `crates/symbiote-kernel/src/proofs.rs`: duplicated `pub enum LifecycleAction`
    and `pub struct TransitionOutcome` inside an `#[allow(missing_docs)]`
    wrapper because Verus-synthesized enum helpers tripped `-D missing_docs`.
- `crates/symbiote-event-log/src/proofs.rs`: ghost model structs required a
    separate `vstd::prelude::verus!` block.

## 2. Strip Verus Loop Clauses inside `verin::verus!`

**Status:** Resolved upstream in rev `125026ed390ff25d6d20344377719a699ed61cb8`.
Under plain `cargo`, `verin::verus!` now strips `invariant`,
`invariant_except_break`, `invariant_ensures`, `ensures`, and `decreases` loop
clauses on `while`, `loop`, and `for` expressions.

**Historical friction:** Earlier revisions stripped function-level clauses and
`proof { ... }` blocks but not loop clauses, forcing
`crates/symbiote-petri/src/proofs.rs` (`find_conflict_between`,
`count_place_occurrences`, `allocate_fresh_u16_ids`) and
`crates/symbiote-event-log/src/log.rs` (`max_depth_from`) to rewrite iterative
loops as recursion to avoid `#[cfg]` duplication.

## 3. Allow `#[verin::model]` Composed of Existing `verin` Types

**Status:** Resolved upstream in rev `125026ed390ff25d6d20344377719a699ed61cb8`.
`#[verin::model]` now supports composite structs whose fields are already
`verin`-validated types, composing their `#[verifier::type_invariant]`,
`serde`, `schemars`, and `proptest::Arbitrary` implementations automatically.

**Historical friction:** Earlier revisions rejected `#[verin::model]` structs
without inline `#[verin(...)]` constraints or struct-level `#[verin::check]`,
preventing `EventId` in `crates/symbiote-event-log/src/lib.rs` from composing
`ProducerId` and `LocalSeq` directly.

## 4. Generic Bounded Collection Domains and Capped Serde Re-Exports

**Status:** Resolved upstream in rev `125026ed390ff25d6d20344377719a699ed61cb8`.
`#[verin::domain]` now supports generic type parameters on bounded collection
domains, and `verin` publicly re-exports `deserialize_capped_vec`,
`deserialize_capped_map`, `deserialize_capped_string`, and `verin::serde_caps`.

**Historical friction:** Earlier revisions prevented generic wrappers such as
`Context<Item>(Vec<Item>)` (`crates/symbiote-context/src/lib.rs`) from using
`#[verin::domain(len(0..=256))]` directly or reusing `verin`'s internal
capped-collection streaming deserializers.

## 5. Multi-Crate Workspace Feature Unification and 100% Coverage

**Status:** Resolved upstream in rev `125026ed390ff25d6d20344377719a699ed61cb8`.
`#[verin::domain]`, `#[verin::closed_set]`, and `#[verin::model]` now support
per-type `no_serde`, `serde_cfg(...)`, `no_schemars`, and `schemars_cfg(...)`
controls so generated impls remain scoped to crates that opt in.

**Historical friction:** When `symbiote-atlas` enabled `verin`'s `serde` and
`schemars` features, Cargo feature unification emitted untested `Serialize`,
`Deserialize`, and `JsonSchema` impls across sibling crates under workspace-wide
`cargo llvm-cov`.

## 6. Minor Ergonomics

**Status:** Resolved upstream in rev `125026ed390ff25d6d20344377719a699ed61cb8`.

- **Named `const` bounds in `#[verin::domain]`:** Integer and length bounds now
    accept named `const` paths (such as `1..=MAX_PLACES`) in addition to
    literals.
- **Targeted diagnostic for `each_char(printable_line)`:** Nesting
    `printable_line` inside `each_char(...)` now emits a targeted compile error
    pointing callers to top-level `printable_line`.

## 7. Niche-Optimized `NonZero*` Backing for Positive Integer Domains

**Status:** Resolved upstream in rev `125026ed390ff25d6d20344377719a699ed61cb8`.
`#[verin::domain]` now accepts explicit `core::num::NonZero*` (`NonZeroU*`,
`NonZeroI*`, and `NonZero<T>`) inner carriers across `const_new`, `try_new`,
`serde`, `schemars`, `proptest::Arbitrary`, and Verus proofs while preserving
niche layout compaction for `Option<T>`.

**Historical friction:** Earlier revisions only supported raw integer carriers,
forcing `RetryWitnessId` in `crates/symbiote-kernel/src/domain.rs` to hand-write
a `NonZeroU64` newtype and leaving positive integer domains with 16-byte
`Option<T>` layouts instead of 8 bytes.
