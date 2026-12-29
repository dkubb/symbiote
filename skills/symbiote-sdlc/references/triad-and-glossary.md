# Lockstep Triad and Glossary Rules

Compose portable `sdlc` (`SKILL.md` §3, `references/architectures.md` §§ 4, 5,
8, `references/verification-and-testing.md` §§ 2–6, 8) for general three-
surface lockstep, Discovery Mode, zero symbol leakage, explicit compatibility
versioning, Verus constraint completeness, proof-preserving unwrappers, shared
generators, and STE modes. This reference binds only Symbiote's concrete
surfaces.

## 1. Maturity and Discovery Mode bindings `[L2]`

| Surface | `provisional` (spike / Discovery Mode) | `publishable` (retained component) |
| --- | --- | --- |
| `spec/GLOSSARY.md` | Use existing terms and flag candidate terms. | Define every new domain term with zero silent synonyms within `Scope`. |
| `spec/features/*.feature` | Optional during spike, then extract before regenerating. | Written first at every behavioral boundary with 100% `@TAG` executable test binding. |
| `verin` + Verus (+ sparing Lean) | Use `verin` types early and note candidate laws. | Inline `verin`/Verus proofs for core state machines, admission laws, and bounds, using sparing Lean only for cross-cutting edge laws. |
| Rust + STE docstrings | Strong types early with fast local checks. | `data-modelling` types, STE docstrings, 100.00% 4-axis coverage (`--fixed` and `--property`), and diff-scoped `cargo xtask rti`. |

- **Discovery Mode exit criteria**: record every extracted glossary term,
  `.feature` scenario, invariant, and open decision in `plan.yaml` or durable
  specs, then clean-room regenerate on a fresh `publishable` branch. Never
  merge `provisional` spike commits onto `main`.

## 2. Symbiote contract, versioning, and `verin`/Verus bindings `[L2]`

- **Explicit compatibility versioning**: persisted session files
  (`event_log.jsonl`, `contexts.jsonl`, `plan_bindings.json`, and future
  session files) and machine-readable CLI outputs (`sym status --json`,
  `run-plan` NDJSON, and other JSON subcommands) carry `format_version` plus
  golden fixtures under `tests/`. Per-request JSON Schema-negotiated provider
  wire DTOs (`ProviderResponseDto`) are exempt.
- **Primitive confinement**: confine raw primitives to outer ingress/egress
  DTOs, CLI parsing, and syscall or FFI edges, and carry `verin` domain types
  inward. Audit via opt-in `cargo xtask primitive-audit` (`--strict` for
  burn-down).
- **`verin` + Verus rules**: prefer constructive `NonZero*` inner types on
  positive `#[verin::domain]` types. Declare `#[verifier::type_invariant]`
  whenever a smart constructor narrows inner fields. Use `#[verin::domain]`'s
  generated `as_inner`, `into_inner`, and `as_str` methods (or call
  `proof { use_type_invariant(self); }` with full `ensures` on custom raw
  unwrappers). Enforce zero escapes and zero auto-chosen triggers, and record
  exact executable linkage tiers (`exec ensures`, `verified helper call`, or
  `model + tests/DST`) in `docs/verification.md`.
- **Shared generators**: expose constructive and bimodal `proptest` generators
  behind each owning crate's `proptest` Cargo feature so crate proptests, RTI,
  and `symbiote-sim` share one generator family.

## 3. Project Glossary (`spec/GLOSSARY.md`) `[L2]`

Each `spec/GLOSSARY.md` entry defines **term**, **role**, **architectural
`Scope`**, **Strict STE definition**, and **forbidden synonyms**, matching
`xtask/src/verify_checks/glossary.rs` exactly:

| `Scope` | Covered crates and specs |
| --- | --- |
| `core` | `symbiote-petri`, `symbiote-event-log`, `symbiote-context`, `symbiote-kernel`, `symbiote-scheduler`, and their `.feature` specs |
| `atlas` | `symbiote-atlas` |
| `babl` | `symbiote-babl`, `symbiote-babl-runner`, `symbiote-runtime`, `symbiote-sim`, `apps/symbiote` |
| `plan` | `symbiote-plan`, `apps/symbiote` |
| `runtime` | `symbiote-runtime`, `symbiote-provider-contract`, `symbiote-adapter-cli`, `symbiote-adapter-llm`, `symbiote-babl-runner`, `symbiote-sim`, `apps/symbiote` |
| `adapter-cli` | `symbiote-adapter-cli` (additive with `runtime`) |

## 4. Simplified Technical English (`asd-ste100`) `[L2]`

Use `asd-ste100` (<https://github.com/danyuchn/asd-ste100-skill>), not the
older local `simplified-english` skill, following portable `sdlc`
(`references/verification-and-testing.md` §6) Strict vs. STE-flavored modes.
Never commit upstream Python STE scripts into `symbiote-2026-dec`
([`repo-baseline.md`](repo-baseline.md)). Implement any deterministic STE or
glossary checker in `xtask` (Rust).

## 5. Cross-surface disagreement protocol `[L2]`

- `cargo xtask verify` enforces 100% bidirectional `@TAG` parity between
  `spec/features/*.feature` and executable tests (`#[test]` or `proptest!`) and
  rejects implementation or test-double symbols in `.feature` steps. Pair this
  with the reverse spec-completeness audit and rolling clean-room rebuild
  drills (`sdlc` `references/verification-and-testing.md` §6) over
  `spec/features/*.feature` and `spec/GLOSSARY.md`.
- When Gherkin, Verus/Lean, and Rust disagree, do not silently bend one to
  match another: identify the conflicting scenario or transition, file a
  `dag-chart` question task (or escalate to Dan) with a recommended resolution,
  and update all affected surfaces together once decided.
