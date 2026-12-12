# Upstream `verin` Feature Requests from `symbiote`

This document records concrete ergonomic and verification friction encountered
while building the 11-crate `symbiote` workspace (434 Verus proofs, 0 errors,
0 escapes, 0 auto-chosen triggers) with `verin` (pinned at `vs-next` `81be491`).

## 1. Support `struct`, `enum`, and `const` inside `verin::verus!`

**Observed friction:** `verin::verus!` currently accepts `fn` and `impl` items
only. Whenever a crate defines a Verus-visible `struct`, `enum`, or `pub const`
referenced in specs, it must duplicate the full declaration under dual `#[cfg]`
blocks:

- `crates/symbiote-context/src/lib.rs` (lines 20-69): duplicated
    `pub const MAX_CONTEXT_ITEMS: usize = 256` and `pub struct Context<Item>`.
- `crates/symbiote-kernel/src/proofs.rs` (lines 8-83): duplicated
    `pub enum LifecycleAction` and `pub struct TransitionOutcome` inside an
    `#[allow(missing_docs)] mod verus_types { vstd::prelude::verus! { ... } }`
    wrapper because `vstd::prelude::verus!` synthesizes undocumented enum
    helpers (`is_*`, `arrow_*`) that trip workspace `-D missing_docs`.
- `crates/symbiote-event-log/src/proofs.rs`: ghost model structs required a
    separate `vstd::prelude::verus!` block.

**Requested enhancement:** Allow `struct`, `enum`, `const`, and `ghost struct`
items directly inside `verin::verus! { ... }`:

- Under plain `cargo`, emit the plain Rust item (stripping ghost-only items,
    ghost fields, and Verus attributes).
- Under `cargo-verus`, forward cleanly into `vstd::prelude::verus!` and attach
    targeted `#[allow(missing_docs)]` on Verus-synthesized enum helpers so
    crates with `#![deny(missing_docs)]` stay warning-free.

## 2. Strip Verus Loop Clauses inside `verin::verus!`

**Observed friction:** Under plain `cargo`, `verin::verus!` strips
function-level `requires`, `ensures`, `decreases`, and `proof { ... }` blocks,
but does not strip loop clauses (`invariant`, `invariant_except_break`,
`ensures`, `decreases`) on `while`, `loop`, or `for`.

To keep a single dual-mode `exec fn` body without `#[cfg]` duplication,
`crates/symbiote-petri/src/proofs.rs` (`find_conflict_between`,
`count_place_occurrences`, `allocate_fresh_u16_ids`) and
`crates/symbiote-event-log/src/log.rs` (`max_depth_from`) had to rewrite simple
loops as divide-and-conquer or structural recursion.

**Requested enhancement:** Strip Verus loop clauses (`invariant`,
`invariant_except_break`, `ensures`, `decreases`) from `while`, `loop`, and
`for` expressions inside `verin::verus! { ... }` under plain `cargo`, enabling
idiomatic iterative verified functions with zero code duplication.

## 3. Allow `#[verin::model]` Composed of Existing `verin` Types

**Observed friction:** `#[verin::model]` currently rejects structs that declare
no inline `#[verin(...)]` field constraints and no struct-level
`#[verin::check(...)]`, even when every field is already a refined
`#[verin::domain]` or `#[verin::closed_set]` type.

In `crates/symbiote-event-log/src/lib.rs`, `EventId` wanted fields
`producer: ProducerId` and `seq: LocalSeq`, but had to inline raw primitives
(`#[verin(1..=65535)] producer: u16` and `#[verin(1..=9223372036854775807)]`
`seq: u64`) instead of composing the domain newtypes directly.

**Requested enhancement:** Allow `#[verin::model]` on composite structs whose
fields are already `verin`-validated types, automatically composing their
`#[verifier::type_invariant]`, DoS-capped `serde`, `schemars`, and 0%-rejection
`proptest::Arbitrary` implementations without requiring primitive duplication
or tautological checks.

## 4. Generic Bounded Collection Domains and Capped Serde Re-Exports

**Observed friction:** Generic bounded wrappers such as
`Context<Item>(Vec<Item>)` (`crates/symbiote-context/src/lib.rs`) cannot
currently use `#[verin::domain(len(0..=256))]` directly. Hand-writing the
wrapper required manual `#[verifier::type_invariant]`, manual `View`, and a
manual streaming `serde::Deserialize` visitor because `verin`'s internal
capped-vec deserializer was not re-exported at top level.

**Requested enhancement:**

1. Support generic `Vec<T>` / `BTreeMap<K, V>` newtypes in `#[verin::domain]`
    (carrying `self.0@.len() <= MAX` into Verus).
1. Re-export `verin`'s DoS-capped streaming deserialization helpers publicly for
    custom generic domain types.

## 5. Multi-Crate Workspace Feature Unification and 100% Coverage

**Observed friction:** When one workspace crate (`symbiote-atlas`) enables
`verin = { features = ["serde", "schemars"] }`, Cargo unifies those features
across all sibling crates (`symbiote-context`, `symbiote-petri`,
`symbiote-event-log`, `symbiote-kernel`, `symbiote-scheduler`,
`symbiote-runtime`) whose own `default = []`. Consequently,
`#[verin::closed_set]` emits generated `Serialize`, `Deserialize`, and
`JsonSchema` impls inside crates whose default test suites do not invoke them,
creating missed generated functions in workspace-wide `cargo llvm-cov`.

**Requested enhancement:** Provide an opt-in or per-type control (or per-crate
feature-gating pattern) so macro-generated `serde` and `schemars` impls are
emitted only on types or crates that explicitly opt in, keeping 100.00% 4-axis
workspace coverage clean under Cargo feature unification.

## 6. Minor Ergonomics

- **Named `const` bounds in `#[verin::domain]`:** Allow referencing a `const`
    path (for example `#[verin::domain(1..=MAX_PLACES)]`) instead of repeating
    integer literals across domain types and `verin::verus!` specs.
- **Targeted diagnostic for `each_char(printable_line)`:** Emit a hint pointing
    callers to top-level `printable_line` when `printable_line` is mistakenly
    nested inside `each_char(...)`.
