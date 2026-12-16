# Primitive-Obsession and Surface-Hardening Audit

> **Historical snapshot (2026-12-12):** This document is a dated audit snapshot
> captured before Waves 4-5 (including `symbiote-provider-contract` extraction
> and later primitive hardening). File paths, line numbers, and finding counts
> below reflect that historical baseline. Run `cargo xtask primitive-audit` for
> live workspace findings.

This report audits all 10 library crates (`crates/*`) and `apps/symbiote` for
primitive obsession, boolean blindness, argument-swap hazards, unbounded
collections, credential handling weaknesses, and late runtime tripwires.

The mechanical baseline is enforced by `rules/ast-grep/primitive-obsession.yml`
via `cargo xtask primitive-audit` (and `just primitive-audit`).

## 1. Executive Summary and Mechanical Baseline

Running `cargo xtask primitive-audit` against `crates/` and `apps/` reports
**104** structural findings (**1 error**, **103 warnings**) outside test code
and `#[verin::domain]` / `#[verin::model]` declarations. Manual inspection of
macro-opaque `verin::verus! { ... }` blocks and `serde` ingress paths adds
**11** additional findings (bringing the total catalog to **115** items across
3 priority tiers).

### Findings by `ast-grep` Rule

| Rule ID | Severity | Count | Primary Failure Class |
| --- | --- | ---: | --- |
| `secret-field-unredacted` | error | 1 | Raw `String` credential field leaks via serde or logs |
| `pub-fn-duplicate-int-params` | warning | 2 | Positional argument-swap hazard on raw integers |
| `pub-fn-bool-param` | warning | 4 | Call-site boolean blindness |
| `pub-struct-bare-bool-field` | warning | 10 | State-space explosion and boolean blindness |
| `pub-struct-bare-string-field` | warning | 22 | Unbounded, unvalidated, or injectable strings |
| `pub-struct-bare-int-field` | warning | 25 | Unbounded counts, sentinels, and unitless integers |
| `pub-struct-unbounded-collection-field` | warning | 17 | Uncapped `Vec` allocations and empty-list invalid states |
| `pub-enum-domain-primitive-field` | warning | 15 | Bare primitives inside domain `Command` / `Fact` / DTO enums |
| `pub-fn-bare-string-param` | warning | 7 | Validation deferred past public caller boundary |
| `pub-tuple-struct-bare-primitive` | warning | 1 | Public inner field bypasses encapsulation |

### Findings by Workspace Crate

| Crate | Tier | `ast-grep` Findings | Macro / Proof-Migration Findings | Highest Priority |
| --- | --- | ---: | ---: | --- |
| `symbiote-context` | Tier 0 | 0 | 0 | Clean |
| `symbiote-event-log` | Tier 0 | 0 | 2 | P1 |
| `symbiote-petri` | Tier 0 | 0 | 2 | P0 |
| `symbiote-kernel` | Tier 1 | 12 | 2 | P0 |
| `symbiote-scheduler` | Tier 1 | 2 | 3 | P0 |
| `symbiote-atlas` | Tier 1 | 1 | 1 | P1 |
| `symbiote-runtime` | Tier 2 | 7 | 1 | P0 |
| `symbiote-adapter-cli` | Tier 3 | 19 | 0 | P0 |
| `symbiote-adapter-llm` | Tier 3 | 21 | 0 | P0 |
| `symbiote-sim` | Tier 3 | 24 | 0 | P0 |
| `symbiote` (`apps/symbiote`) | App | 18 | 0 | P0 |

Tier 0 crates produce **0** `ast-grep` findings, confirming strong boundary
discipline at the foundation. Most primitive obsession concentrates in Tier 3
adapters, `symbiote-sim`, `apps/symbiote`, and a small set of high-leverage
Tier 1 and Tier 2 boundaries.

## 2. Guard Ladder and Deterministic-Enforcement Gaps

Per `surface-hardening`, every weakness should move as high up the guard ladder
as practical: from prose and runtime tripwires to static `ast-grep` rules,
constructive `verin` types, Verus invariants, and blocking CI gates.

### Current Mechanical Guards

- **Static AST scan (`cargo xtask primitive-audit`)**: runs 10 `ast-grep`
    rules across `crates/` and `apps/`, verified by 10 rule test suites in
    `rules/ast-grep-tests/primitive-obsession-test.yml`.
- **Ratchet path (`--strict`)**: default mode exits `0` while printing rule
    and crate totals so `T-HARDEN-PRIMITIVES` can burn down findings
    incrementally; once P0 and P1 targets are hardened (and intentional P2
    external DTOs are allowlisted or isolated), CI can enforce `--strict`.

### Deterministic-Enforcement Gaps

1. **Macro-opaque `verin::verus!` blocks**: Tree-sitter parses bodies inside
    `verin::verus! { ... }` as opaque `token_tree` nodes. Functions declared
    inside `verin::verus!` (`check_phase_transition`, `classify_disposition`,
    `selected_count`, `compare_tie_break`, `guarded_branch_place_count`) are
    invisible to `ast-grep`. Graduating these checks into a `syn` macro-body
    check in `xtask verify` closes this gap.
1. **Un-capped `serde::Deserialize` on private helper DTOs**: structs such as
    `RawPetriNet`, `RawTransition`, `RawWorkflowNet`, and `EventLogIdSnapshot`
    derive plain `serde::Deserialize` on unbounded `Vec` / `BTreeSet` fields
    before domain `try_new` checks run. A `syn` check in `xtask verify` or
    `ast-grep` rule flagging `#[derive(Deserialize)]` on structs with raw `Vec`
    / `BTreeMap` / `BTreeSet` fields (outside `verin` macros) closes this DoS
    vector.

## 3. Priority Classification

### P0 High-Leverage Findings

These findings represent security risks, silent argument-swap bugs, invalid
states reachable through public constructors or `serde`, or proofs checked and
discarded across boundaries.

| ID | File & Symbol | Current Primitive | Invalid State / Failure Class | Target `verin` Primitive & Verus Invariant |
| --- | --- | --- | --- | --- |
| P0-01 | `crates/symbiote-adapter-llm/src/config.rs:118` `OpenResponsesConfig.bearer_token` | `Option<String>` | Secret leaks via derived `serde::Serialize`, copies into `Debug` structs, empty/CRLF token accepted until `curl` stdin assembly (`transport.rs:290`). | Sealed `BearerToken` (`#[verin::domain(normalize(trim_ascii), bytes(1..=4096), printable_line)]`) with custom redacted `Debug`, no `Display`, explicit `expose_secret()`, and `#[serde(skip_serializing)]`. |
| P0-02 | `crates/symbiote-adapter-llm/src/transport.rs:26,28,30` `HttpRequest` (`url`, `headers`, `body`) | `String`, `Vec<(String, String)>` | `EndpointUrl::responses_url` discards validated URL proof into bare `String`; headers allow CRLF injection and raw secrets, requiring late runtime tripwires (`transport.rs:275,290`). | Return `EndpointUrl` from `responses_url()`; model `HttpHeaderName` + `HttpHeaderValue` (`Plain` / `Redacted(BearerToken)`, `printable_line`) in `#[verin::domain(len(0..=64))] HttpHeaders`. Delete downstream CRLF tripwires. |
| P0-03 | `crates/symbiote-adapter-llm/src/transport.rs:62` `HttpResponse.status_code` | `u16` | Docstring promises `100..=599` and `parse_curl_stdout` (`transport.rs:322`) checks it, then discards the proof into bare `u16` (allowing `0` or `999`). | `#[verin::domain(100..=599)] pub struct HttpStatusCode(u16)` with Verus-verified `is_success()` and `is_timeout()`. |
| P0-04 | `crates/symbiote-kernel/src/domain.rs:117,118,136,143` `RetrySafetyEvidence` (`proof_id` / `policy_id`) | `u64` | Accepts `0` and values `> i64::MAX`; plain `serde::Deserialize` bypasses domain bounds on retry witness IDs. | `#[verin::domain(1..=9223372036854775807)] pub struct RetryProofId(u64)` (or distinct `SemanticProofId` / `RetryPolicyId`) carrying Verus `1 <= self@ <= i64::MAX`. |
| P0-05 | `crates/symbiote-kernel/src/protocol.rs:133,297` & `crates/symbiote-runtime/src/worker.rs:133` `LateNotification* { detail }` | `String` | Unbounded, empty, or control-character `detail` strings admitted into append-only `EventLog` (`Fact::LateNotificationRecorded`). | `#[verin::domain(normalize(trim_ascii), bytes(1..=512), printable_line)] pub struct LateNotificationDetail(String)` with DoS-capped `serde` and Verus `1 <= self@.len() <= 512`. |
| P0-06 | `crates/symbiote-runtime/src/event_store.rs:75` & `coordinator.rs:84` `persist_rejected(reason)` / `TickOutcome::ReportRefused.reason` | `&str`, `String` | Empty or multi-megabyte refusal strings persisted into durable `EventLogStore`. | `#[verin::domain(normalize(trim_ascii), bytes(1..=512), printable_line)] pub struct RefusalReason(String)` with DoS-capped `serde`. |
| P0-07 | `crates/symbiote-kernel/src/proofs.rs:37,39,184,185` `TransitionOutcome` & `check_phase_transition` | `bool`, `i8`, `(bool, bool)` | `admission_delta: i8` permits 253 invalid values outside `{-1, 0, 1}`; `emits_data_tokens: bool` is boolean blindness; two adjacent `bool` params (`cancel_requested`, `has_retry_evidence`) invite silent swaps. | `#[verin::closed_set]` `AdmissionDelta { Release, Unchanged, Acquire }`, `TokenEmission { None, EmitOutput }`, `CancelSignal { Inactive, Requested }`, `RetryAuthorization { Absent, Accepted }`; prove exact delta in Verus. |
| P0-08 | `crates/symbiote-scheduler/src/proofs.rs:65-69,130-136` `selected_count` & `classify_disposition` | `(usize, usize)`, `(bool, usize, usize, bool, bool)` | Positional swap hazards across 2 adjacent `usize` and 3 `bool` parameters in core `Scheduler` decision logic (macro-opaque to `ast-grep`). | `#[verin::domain(0..=65536)]` `AdmissionCount`, `CreatedJobCount`, `AvailableCapacity`, plus `#[verin::closed_set]` `CreatedQueueState`, `UnmatchedTokenState`, `ReadyWorkState` composed in `#[verin::model] DispositionInput`. |
| P0-09 | `crates/symbiote-petri/src/net.rs:469,516` & `workflow.rs:370` `RawTransition`, `RawPetriNet`, `RawWorkflowNet` | `Vec<...>` under `#[derive(Deserialize)]` | Untrusted JSON materializes unbounded `Vec`s in memory before `try_new` rejects `> MAX_PLACES` / `MAX_TRANSITIONS` / `MAX_INPUT_PORTS` / `MAX_OUTPUT_PLACES` (DoS vector). | Bounded `verin` collection domains (`len(1..=256)`, `len(0..=256)`, `len(1..=64)`, `len(0..=64)`) so streaming `serde` rejects the `MAX + 1`-th element before allocation. |
| P0-10 | `crates/symbiote-adapter-cli/src/provider.rs:43,46,49,52` & `runner.rs:16,18,20,22` `CliProviderConfig` & `CommandSpec` | `String`, `Option<String>`, `Vec<String>` | Accepts empty `program: ""`, whitespace-only `model`, NUL/newline injection in `program` or `working_dir`, and unbounded `extra_args`. | `ProgramName` (`bytes(1..=256), printable_line`), shared `ModelName` (`bytes(1..=128)`), `WorkingDir` (`bytes(1..=4096), printable_line`), `ExtraCliArgs` (`len(0..=64)`). |
| P0-11 | `crates/symbiote-adapter-cli/src/envelope.rs:52` & `crates/symbiote-runtime/src/worker.rs:117` `ParsedProviderOutput.context_delta` & `WorkerReport::Succeeded.context_delta` | `Vec<String>` / `Vec<Item>` | `parse_provider_response` validates `<= MAX_CONTEXT_ITEMS` (`envelope.rs:155`) then discards the proof into bare `Vec<String>`; `WorkerReport` defers bound checks to `Coordinator`. | Replace with `Context<String>` / `Context<Item>` (`self@.len() <= MAX_CONTEXT_ITEMS` in Verus) so the bound proof travels from ACL parsing through `WorkerPort` into `Coordinator`. |
| P0-12 | `crates/symbiote-sim/src/scenario.rs:535` & `fault.rs:108` `run_seed_sweep` & `FaultProfile::try_from_raw` | `(u64, u64)`, `(u8, u8, u8, u8, u8)` | Severe positional argument-swap hazards on 2 `u64`s and 5 `u8`s (`pub-fn-duplicate-int-params`). | Change `run_seed_sweep(start: SimSeed, count: SweepCount, ...)` (`#[verin::domain(1..=100_000)]`); replace 5-`u8` `try_from_raw` with named `Percent` builder methods. |
| P0-13 | `crates/symbiote-sim/src/worker.rs:24,26,29,56` `CapabilityBehavior` & `with_expansion` | `Option<ExpansionProposal>` + `expand_once: bool`, `isolated_branch: bool` | Invalid state representable (`expansion: None` with `expand_once: true`); boolean blindness on `with_expansion(exp, true)`. | Replace pair with `enum ExpansionPolicy { None, Once(ExpansionProposal), Always(ExpansionProposal) }` and replace `isolated_branch` with `#[verin::closed_set] BranchIsolation { MainPath, IsolatedTerminal }`. |
| P0-14 | `apps/symbiote/src/cli.rs:70-121` & `format.rs:63,86,133` `DemoOptions`, `DstOptions`, `RunOptions`, formatters | `u64`, `bool`, `Option<String>` | `RunOptions` permits `provider != OpenResponses` with `base_url: Some(...)` (checked late at `cli.rs:405`); defers `ModelName` / `EndpointUrl` parsing; boolean blindness on `chaos`, `json`, and `json_output: bool`. | Parse into `ProviderTarget` enum (`Cli { kind, model: Option<ModelName> } \| OpenResponses { base_url: Option<EndpointUrl>, model: Option<ModelName> }`), `#[verin::closed_set] OutputFormat { Text, Json }`, `FaultMode { Clean, Chaos }`, and `SimSeed`. |

### P1 Medium Findings

These findings weaken invariants, permit empty or inconsistent variants, or
defer bounds validation past constructors without immediate security impact.

| ID | File & Symbol | Current Primitive | Invalid State / Failure Class | Target `verin` Primitive & Verus Invariant |
| --- | --- | --- | --- | --- |
| P1-01 | `crates/symbiote-scheduler/src/plan.rs:16,20,22,26` & `crates/symbiote-runtime/src/coordinator.rs:87,91,93,96` `SessionDisposition` & `TickOutcome` | `Vec<...>`, `usize` | Allows empty `Selected(vec![])`, `Stuck(vec![])`, `Completed(vec![])`, and impossible `Blocked { admitted_count: 0, queued_count: 0 }`. | `#[verin::domain(len(1..=1024))] SelectedBatch`, `UnmatchedTokenBatch`, `ExitTokenBatch`; `#[verin::model] BlockedCounts` with cross-field check `admitted > 0 \|\| queued > 0` (`spec` + `exec`). |
| P1-02 | `crates/symbiote-kernel/src/protocol.rs:40,51,62,535,547,563,565,567,587,589` `Command`, `ReadyTransition`, `UnmatchedDataToken`, `ScopeRollup`, `JobRecord` | `Vec<usize>`, `usize`, `bool`, `Vec<(PortKind, KernelToken)>` | Unbounded `selected_indices` and `input_tokens` on serde `Command` / `Fact`; boolean blindness on `exited` and `cancel_requested`; raw `usize` indices and counts. | `#[verin::domain(len(1..=64))] SelectedIndices` & `InputTokenList`; `#[verin::domain(0..=65535)] TokenIndex`; `#[verin::closed_set] ScopeLifecycle { Active, Exited }` and `CancelSignal`. |
| P1-03 | `crates/symbiote-runtime/src/event_store.rs:13,15` `EventLogSnapshot` & `crates/symbiote-event-log/src/log.rs:64` `EventLogIdSnapshot` | `pub Vec<Accepted<Fact>>`, `pub Vec<EventId>`, uncapped `Deserialize` | Snapshot can list the same `EventId` as both accepted and rejected (rejected late in `Coordinator::recover`); uncapped deserialization allows OOM. | Seal behind `#[verin::model]` with bounded collections and cross-field disjointness check (`accepted ∩ rejected == ∅`). |
| P1-04 | `crates/symbiote-event-log/src/log.rs:179`, `crates/symbiote-kernel/src/state.rs:211`, `crates/symbiote-runtime/src/artifact_store.rs:102` `with_max_events` & `with_max_bytes` | `usize` | Accepts `0` (permanently rejecting all events/artifacts) or unbounded sizes. | `#[verin::domain(1..=65536)] EventLogCapacity` and `#[verin::domain(1..=67108864)] MaxArtifactBytes`. |
| P1-05 | `crates/symbiote-adapter-cli/src/runner.rs:29` `ProcessOutput.exit_code` | `i32` | Uses magic sentinel `-1` (`runner.rs:121`) for signal termination, conflating OS signals with exit codes. | `enum ProcessExit { Exited(ExitCode), Signaled }` with `#[verin::domain(0..=255)] ExitCode(u8)` (or platform-bounded `i32`). |
| P1-06 | `crates/symbiote-adapter-cli/src/provider.rs:122` & `crates/symbiote-adapter-llm/src/gateway.rs:209` `build_command_spec(prompt)` & `build_responses_request(input)` | `&str`, `String` | Accepts empty or oversized prompt strings before invoking external CLIs or HTTP endpoints. | `#[verin::domain(bytes(1..=131072))] pub struct PromptText(String)` (with `borrowed = PromptTextRef`). |
| P1-07 | `crates/symbiote-adapter-llm/src/config.rs:124` & `transport.rs:188` `OpenResponsesConfig.instructions` & `CurlHttpTransport::with_program` | `Option<String>`, `impl Into<String>` | Allows empty/whitespace `instructions` or empty `curl` program path. | `#[verin::domain(normalize(trim_ascii), bytes(1..=32768))] SystemInstructions(String)` and shared `ProgramName`. |
| P1-08 | `crates/symbiote-atlas/src/combinators.rs:91` `guarded_branch_place_count(branch_count, has_joiner)` | `bool` | Boolean blindness at call sites (`guarded_branch_place_count(3, true)`), macro-opaque to `ast-grep`. | `#[verin::closed_set] pub enum JoinerMode { DirectExit, MergedJoiner }` with Verus proof over both variants. |
| P1-09 | `crates/symbiote-scheduler/src/proofs.rs:228` `compare_tie_break` | `(u64, u64, u64)` | Anonymous homogeneous triple invites swapping `rank_key`, `causal_depth`, and `job_id`. | Named `TieBreakKey { rank_key: u64, causal_depth: CausalDepth, job_id: JobId }` with Verus total-order proof. |
| P1-10 | `crates/symbiote-sim/src/rng.rs:7,92`, `oracle.rs:64,131,220`, `scenario.rs:169,177,524` `SimSeed`, `SimRng::chance_percent`, `StateFingerprint`, `DemoScenario` | `pub u64`, `u8`, `bool`, `usize` | `SimSeed(pub u64)` exposes raw inner field; `chance_percent(u8)` duplicates `Percent` clamping (`rng.rs:96`); `with_max_ticks(0)` and `with_confluence_trials(0)` permit degenerate configs; `is_root_exited: bool` is boolean blindness. | Seal `SimSeed(u64)`; take `Percent` in `chance_percent`; add `ConfluenceTrials` (`1..=1024`) and `SimTickBudget` (`1..=100_000`); replace `is_root_exited` with `#[verin::closed_set] RootExitStatus { Active, Exited }`. |
| P1-11 | `apps/symbiote/src/session.rs:189` `build_cli_provider_config(provider, model)` | `Option<&str>` | Accepts empty or whitespace-only model names when called programmatically. | Accept `Option<ModelName>` (or `Option<&ModelName>`). |
| P1-12 | `crates/symbiote-petri/src/fire.rs:152,171,209,223` & `marking.rs:47` `is_enabled`, `fire`, `remove_at` | `usize`, `&[usize]` | Unbounded `usize` token indices without nominal distinction from counts. | Share `#[verin::domain(0..=65535)] TokenIndex` (or `#[verin::domain(len(1..=64))] SelectedTokenIndices`) across Tier 0 and Tier 1. |

### P2 Low / Intentional Boundary Findings

These `ast-grep` hits sit at intentional external wire DTOs, raw text parsers,
or read-only observability report structs. Keep them documented and do not
over-abstract them into ceremony.

| File & Symbol | Current Primitive | Rationale for P2 Classification |
| --- | --- | --- |
| `crates/symbiote-adapter-cli/src/envelope.rs:18-44` `ProviderResponseDto`, `ExpansionDto` | `u16`, `Vec<String>`, `String`, `Option<u16>` | Intentional 1:1 external wire DTO (ACL pattern). Consider adding a serde length cap on `context_delta` to prevent OOM before `parse_provider_response`. |
| `crates/symbiote-adapter-llm/src/gateway.rs:20-162` `ResponsesRequestDto`, `TextFormatDto`, `ResponsesResponseDto`, `OutputItemDto`, `ContentPartDto`, `ApiErrorDto` | `String`, `Option<String>`, `bool`, `Vec<...>` | Intentional 1:1 external `OpenResponses` HTTP wire DTOs. All untrusted fields are immediately validated fail-closed by `extract_output_text` and `parse_provider_response`. |
| `crates/symbiote-atlas/src/pattern.rs:85`, `crates/symbiote-adapter-cli/src/envelope.rs:147`, `provider.rs:177` `from_json`, `parse_provider_response`, `extract_cli_assistant_text` | `&str` | Intentional ingress boundary parsers whose sole job is converting raw UTF-8 wire text into validated domain types. |
| `crates/symbiote-adapter-cli/src/runner.rs:31,33` & `crates/symbiote-adapter-llm/src/transport.rs:64` `ProcessOutput.{stdout,stderr}`, `HttpResponse.body` | `String` | Raw captured OS/HTTP boundary payloads awaiting downstream ACL parsing. |
| `crates/symbiote-sim/src/scenario.rs:104-127`, `oracle.rs:60-103`, `apps/symbiote/src/session.rs:56-71` `SimReport`, `ConfluenceReport`, `StateFingerprint`, `SessionSummary` | `usize`, `Vec<...>` | Read-only telemetry and CLI summary structs emitted after execution. Optionally swap `final_context` / `final_context_items` to `Context<String>` for proof continuity. |
| `crates/symbiote-event-log/src/lib.rs:39-46` `EventId` (`producer: u16`, `seq: u64`) | `u16`, `u64` inside `#[verin::model]` | Already validated and Verus-verified via inline `#[verin(...)]` bounds; composing `ProducerId` / `LocalSeq` directly awaits upstream `verin` feature request #3 (`docs/verin-feature-requests.md`). |

## 4. Concrete Remediation Plan for `T-HARDEN-PRIMITIVES`

Execute remediation bottom-up by tier so each atomic commit keeps
`cargo xtask ci` and `cargo xtask verus` green while burning down
`cargo xtask primitive-audit` findings:

1. **Wave 1 — Credential and HTTP Transport Hardening (`symbiote-adapter-llm`)**:
    - Resolve **P0-01**, **P0-02**, **P0-03**, and **P1-07**: introduce sealed
        redacted `BearerToken`, `HttpStatusCode`, `HttpHeaderName`,
        `HttpHeaderValue`, `HttpHeaders`, and `SystemInstructions`; return
        `EndpointUrl` from `responses_url()`; delete redundant CRLF tripwires
        in `CurlHttpTransport`.
    - Target delta: eliminates the **1 error** (`secret-field-unredacted`) and
        8 warnings.
1. **Wave 2 — Core Kernel, Petri, and Scheduler Invariants (`symbiote-petri`,
    `symbiote-event-log`, `symbiote-kernel`, `symbiote-scheduler`,
    `symbiote-atlas`)**:
    - Resolve **P0-04**, **P0-05**, **P0-07**, **P0-08**, **P0-09**, plus
        **P1-01**, **P1-02**, **P1-04**, **P1-08**, **P1-09**, **P1-12**:
        add `RetryProofId`, `LateNotificationDetail`, `AdmissionDelta`,
        `TokenEmission`, `CancelSignal`, `RetryAuthorization`,
        `DispositionInput`, `BlockedCounts`, bounded serde collections on
        `PetriNet` / `WorkflowNet` / `Command`, and `JoinerMode`.
    - Verify all updated Verus proofs with zero escapes and zero auto-chosen
        triggers (`cargo xtask verus`).
1. **Wave 3 — Runtime and CLI Adapter Boundaries (`symbiote-runtime`,
    `symbiote-adapter-cli`)**:
    - Resolve **P0-06**, **P0-10**, **P0-11**, plus **P1-03**, **P1-05**,
        **P1-06**: introduce `RefusalReason`, `ProgramName`, `WorkingDir`,
        `ExtraCliArgs`, `ProcessExit`, and `PromptText`; migrate
        `context_delta` to `Context<Item>` / `Context<String>`; seal
        `EventLogSnapshot` disjointness.
1. **Wave 4 — Simulation World and App Composition Root (`symbiote-sim`,
    `apps/symbiote`)**:
    - Resolve **P0-12**, **P0-13**, **P0-14**, plus **P1-10**, **P1-11**:
        eliminate `(u64, u64)` and 5-`u8` swap hazards, replace `expand_once` /
        `isolated_branch` with `ExpansionPolicy` / `BranchIsolation`, seal
        `SimSeed`, adopt `Percent` in `SimRng::chance_percent`, and replace
        CLI `bool` / `Option<String>` fields with `ProviderTarget`,
        `OutputFormat`, and `FaultMode`.
1. **Wave 5 — Ratchet CI Gate**:
    - Add explicit `ast-grep` exclusions for intentional P2 1:1 `*Dto` wire
        types and boundary parsers, verify
        `cargo xtask primitive-audit --strict` exits `0`, and wire
        `primitive-audit --strict` into `cargo xtask verify`.

## 5. Post-Hardening Status (`T-HARDEN-PRIMITIVES`)

On branch `dkubb/change/harden-primitives`, all 5 conflict-free target crates
(`symbiote-adapter-llm`, `symbiote-adapter-cli`, `apps/symbiote`,
`symbiote-scheduler`, and `symbiote-atlas`) were hardened while leaving
`symbiote-kernel`, `symbiote-runtime`, and `symbiote-sim` untouched for
parallel branches.

Running `cargo xtask primitive-audit` after remediation reports **66**
structural findings (**0 errors**, **66 warnings**) — down from **104**
(**1 error**, **103 warnings**), eliminating the workspace's sole
error-severity finding (`secret-field-unredacted`) and all **4** macro-opaque
proof findings in `symbiote-atlas` and `symbiote-scheduler`.

### Before / After by Target Crate

| Crate | Before (`ast-grep` + Macro) | After (`ast-grep` + Macro) | Remaining Findings Notes |
| --- | --- | --- | --- |
| `symbiote-adapter-llm` | 21 (1 error, 20 warn) | 13 (0 errors, 13 warn) | Strictly P2 1:1 `OpenResponses` wire DTOs (`gateway.rs`: 12) and raw `HttpResponse.body` (1). |
| `symbiote-adapter-cli` | 19 (0 errors, 19 warn) | 8 (0 errors, 8 warn) | Strictly P2 wire DTOs (4), raw ingress parsers (2), and raw `ProcessOutput.{stdout,stderr}` (2). |
| `symbiote` (`apps/symbiote`) | 18 (0 errors, 18 warn) | 0 (0 errors, 0 warn) | All boolean blindness, bare options, counts, and collections eliminated. |
| `symbiote-atlas` | 1 + 1 macro | 0 + 0 macro | Remediated `JoinerMode` (`P1-08`) and `PatternJson` (`Pattern::from_json`). |
| `symbiote-scheduler` | 2 + 3 macro | 2 + 0 macro | All 3 macro-opaque proof functions (`P0-08`, `P1-09`) hardened with Verus proofs; remaining 2 are `SessionDisposition::Blocked` fields coupled to untouched `symbiote-runtime`. |
| `symbiote-kernel` | 12 + 2 macro | 12 + 2 macro | Untouched (owned by parallel branch). |
| `symbiote-runtime` | 7 + 1 macro | 7 + 1 macro | Untouched (owned by parallel branch). |
| `symbiote-sim` | 24 + 0 macro | 24 + 0 macro | Untouched (owned by parallel branch). |
| **Total (`ast-grep`)** | **104 (1 error, 103 warn)** | **66 (0 errors, 66 warn)** | **-38 findings (-1 error, -37 warnings); -4 macro-opaque findings.** |

### Before / After by `ast-grep` Rule

| Rule ID | Severity | Before | After | Delta |
| --- | --- | ---: | ---: | ---: |
| `secret-field-unredacted` | error | 1 | 0 | -1 |
| `pub-fn-duplicate-int-params` | warning | 2 | 2 | 0 |
| `pub-fn-bool-param` | warning | 4 | 1 | -3 |
| `pub-struct-bare-bool-field` | warning | 10 | 6 | -4 |
| `pub-struct-bare-string-field` | warning | 22 | 10 | -12 |
| `pub-struct-bare-int-field` | warning | 25 | 17 | -8 |
| `pub-struct-unbounded-collection-field` | warning | 17 | 11 | -6 |
| `pub-enum-domain-primitive-field` | warning | 15 | 15 | 0 |
| `pub-fn-bare-string-param` | warning | 7 | 3 | -4 |
| `pub-tuple-struct-bare-primitive` | warning | 1 | 1 | 0 |
