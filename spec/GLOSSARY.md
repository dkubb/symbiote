# Symbiote Glossary

This document defines the canonical cross-boundary domain nouns and verbs for
`symbiote`. Use only approved terms across specs, Gherkin scenarios, Verus
proofs, and Rust docstrings within each entry's declared `Scope` (`core`,
`runtime`, `adapter-cli`, `plan`, or `atlas`). Never introduce silent synonyms
within scope. Crate-local OS and implementation structs (such as
`DrainWaitKind`, `EnvVarName`, `OperationalEnvProfile`,
`OperationalEnvVarName`, `SecretEnvVarName`, `StdinDeliveryState`,
`CgroupAttachmentTiming`, and `SessionEscapeStatus`) are documented in their
owning crates (`crates/symbiote-runtime/src/lib.rs`,
`crates/symbiote-adapter-cli/src/lib.rs`) rather than here.

| Term | Role | Scope | Definition (Strict STE) | Forbidden Synonyms |
| --- | --- | --- | --- | --- |
| `PetriNet` | Noun | `core` | A validated, immutable, constrained Colored Petri Net whose conflicting input arcs carry distinct finite guards. | `graph`, `dag`, `net_def` |
| `WorkflowNet` | Noun | `core` | A validated `PetriNet` with one unwritten `entry` place, one unread `exit` place, and every node on a path to `exit` or a `Terminal`. | `flow`, `pipeline`, `subdag` |
| `Place` | Noun | `core` | A named multiset container that holds colored `Token`s inside one `PetriNet` scope. | `bucket`, `slot`, `channel` |
| `Transition` | Noun | `core` | An executable or composite step that consumes guarded input `Token`s and emits output `Token`s when it fires. | `step`, `stage`, `vertex` |
| `PortKind` | Noun | `core` | A closed classification of an input arc as `Dependency` (supplies `Context` and guard) or `Control` (supplies synchronization and guard only). | `edge_type`, `arc_mode` |
| `Token` | Noun | `core` | An immutable colored mark carrying provenance reference `(EventId, ContextId, OutcomeTag)`, never raw payload bytes. | `message`, `item`, `envelope` |
| `Marking` | Noun | `core` | The current mapping from each `Place` to its ordered list of unconsumed `Token`s in a `ScopeInstance`. | `state_map`, `token_bag` |
| `Terminal` | Noun | `core` | A non-returning endpoint `Place` with one direct predecessor that ends a side-branch without gating `exit`. | `dead_end`, `drop_sink` |
| `Splice` | Verb / Noun | `core` | An immutable rewrite that installs a validated child `WorkflowNet` into a target `Transition`'s outgoing continuation with fresh identifiers. | `patch`, `mutate_graph` |
| `ExpansionState` | Noun | `core` | A closed classification (`Pending`, `Admitted`, or `Rejected`) tracking the at-most-once resolution lifecycle of a proposed `Splice` expansion. | `splice_status` |
| `SpliceAdmissibility` | Noun | `core` | A closed classification (`Admissible` or `Inadmissible`) stating whether a pending `Splice` satisfies structural bounds against the active `WorkflowNet`. | `can_splice_flag` |
| `SpliceRejectionReason` | Noun | `core` | A closed domain classification naming the structural bound violated when `Fact::SpliceRejected` declines an inadmissible pending `Splice`. | `splice_error_text` |
| `CompositeEntryRejectionReason` | Noun | `core` | A closed domain classification naming the entry bound violated when `Fact::CompositeEntryRejected` consumes overflowing composite input `Token`s without opening a child `ScopeInstance`. | `composite_error_text` |
| `EventId` | Noun | `core` | A unique `(ProducerId, LocalSeq)` event identifier with no cross-producer total order. | `log_id`, `record_id` |
| `EventLog` | Noun | `core` | The append-only causal history of `Accepted` facts and permanently consumed rejected `EventId`s up to `max_rejected`, with zero semantic wall clock. | `ledger`, `journal`, `audit_trail` |
| `Proposal` | Noun | `core` | An untrusted input claim submitted for admission with a fresh `EventId` and optional diagnostic metadata. | `request`, `envelope` |
| `Accepted` | Noun | `core` | A sealed fact wrapper minted only by `EventLog::admit` after causal and domain checks pass. | `committed`, `stored` |
| `Refusal` | Noun | `core` | A typed rejection returned when admission fails; fresh refusals permanently consume their `EventId` up to `max_rejected`, and overflow refusals after rejected capacity is exhausted are neither recorded nor persisted. | `denial`, `nack` |
| `Context` | Noun | `core` | An immutable, bounded sequence of context items referenced by a `ContextId`. | `prompt`, `memory`, `bag` |
| `ContextId` | Noun | `core` | An immutable identifier referencing a `Context` value. | `ctx_ref`, `context_key` |
| `EffectiveInput` | Noun | `core` | The content-addressed `(CapabilityId, Context)` pair derived from `Dependency` input tokens, excluding `JobId` and timing. | `job_payload`, `input_blob` |
| `Session` | Noun | `core` | A concurrent execution instance threaded through a shared `WorkflowNet` and `EventLog`, tracking a mutable head `ContextId` and closed `SessionStatus`. | `run`, `conversation` |
| `SessionStatus` | Noun | `core` | A closed three-state lifecycle classification (`Active`, `Completed`, or `Cancelled`) stating whether a `Session` permits new `Job` admissions or has reached an absorbing terminal state. | `session_state_str`, `session_flag` |
| `SessionRecord` | Noun | `core` | A projected per-`Session` state summary pairing `SessionId`, `SessionStatus`, initial `ContextId`, mutable head `ContextId`, optional run salt, start `EventId`, per-`Session` `CoordinatorSteeringState`, and per-`Session` late-notification count. | `session_row`, `session_meta` |
| `Revision` | Noun | `core` | An immutable numbered version of a `Session`'s active `WorkflowNet` created by initialization or `Splice`. | `version`, `epoch` |
| `ScopeInstance` | Noun | `core` | An isolated runtime instantiation of a `WorkflowNet` scope so concurrent invocations of a composite `Transition` do not collide. | `frame`, `call_stack` |
| `ScopeOutputState` | Noun | `core` | A closed classification (`Pending` or `Returned`) recording whether a `ScopeInstance` has returned at least one `exit` output, without retiring remaining work or additional `exit` `Token`s in that scope. | `scope_closed` |
| `ScopeDrainState` | Noun | `core` | A closed classification (`Active` or `Drained`) recording whether a `ScopeInstance` or any descendant scope still holds open `Job`s, ready transitions or exits, pending `Splice`s, or unmatched `Token`s. | `scope_retired` |
| `Job` | Noun | `core` | A materialized execution attempt of an atomic `Transition` progressing through `Created`, `Submitted`, `Running`, and terminal outcomes. | `task_run`, `work_item` |
| `JobLifecycle` | Noun | `core` | A closed data-carrying state enum encoding `Job` phase, active cancel-request `EventId`, `InDoubt` event, and optional `CancelObserved` bounding deadline so illegal phase and cancel combinations cannot exist. | `job_cancel_flag`, `phase_bool_pair` |
| `Command` | Noun | `core` | An untrusted runtime or executor action submitted to the kernel for validation into a `WitnessedTransition`. | `action`, `intent` |
| `WitnessedTransition` | Noun | `core` | A sealed, invariant-checked transition step produced only by kernel validation before firing the lowered `PetriNet`. | `checked_cmd`, `verified_op` |
| `Fact` | Noun | `core` | A minimal domain event recorded in the `EventLog` after a `WitnessedTransition` fires. | `entry`, `record` |
| `RetrySafetyEvidence` | Noun | `core` | A typed retry-authorization attestation recorded in the causal `EventLog` before retrying an `InDoubt` `Job`. | `retry_flag`, `safe_hint` |
| `CoordinatorSteeringState` | Noun | `core` | A closed classification (`Running` or `Paused`) recording whether durable `Session` admission steering permits submitting new `Created` `Job`s. | `pause_flag`, `steering_bool` |
| `SteeringGuidance` | Noun | `core` | A bounded, ASCII-trimmed non-empty UTF-8 operator steering instruction (`1..=4_096` bytes) persisted in the `EventLog` and consumed in FIFO order by the next submitted `Job`. | `raw_guidance_str`, `steering_note` |
| `ConsumedGuidanceCount` | Noun | `core` | A strictly positive bounded count (`1..=64`) recorded on `Job` submission naming how many queued `SteeringGuidance` values that submission consumed. | `guidance_len_raw`, `consumed_count_u8` |
| `PendingSteeringGuidance` | Noun | `core` | A bounded FIFO queue (`<= 64` values) of unconsumed `SteeringGuidance` reconstructed deterministically from `EventLog` replay. | `guidance_vec_raw`, `pending_hints` |
| `DigestAlgorithm` | Noun | `core` | A closed classification (`Fnv1a128` for legacy non-adversarial reads or `Sha256` for cryptographic FIPS 180-4 collision-resistant integrity over untrusted plan text and provider outputs) identifying an `ArtifactDigest` hash algorithm. | `hash_algo_str`, `checksum_kind` |
| `ArtifactDigest` | Noun | `core` | A validated content-addressed artifact identifier in closed canonical form: cryptographic `sha256:<64-hex>`, labeled legacy `fnv1a128:<32-hex>`, or historical bare `<32-hex>` FNV-1a-128, failing closed on unknown prefixes or malformed hex. | `blob_hash`, `raw_checksum` |
| `Scheduler` | Noun | `core` | A pure read-only policy component that computes `SessionDisposition` and ranks `Created` `Job`s by `(rank, causal_depth, job_id)`. | `planner`, `dispatcher` |
| `SessionDisposition` | Noun | `core` | The four-state scheduler output: `Selected`, `Blocked`, `Stuck`, or `Waiting`. | `sched_result`, `status` |
| `WorkStratum` | Noun | `core` | A closed four-level governance and execution stratum classification (`L4`, `L3`, `L2`, `L1`) ordered from governance authority down to local execution. | `stratum_str`, `layer_level_raw` |
| `ClaimStatus` | Noun | `core` | A closed seven-state causal claim lifecycle classification (`Observed`, `Inferred`, `Proposed`, `Accepted`, `Contested`, `Superseded`, `Rejected`) with absorbing terminal states and human-ruling authorization boundaries. | `claim_state_raw`, `lifecycle_str` |
| `PreventionLayer` | Noun | `core` | A closed five-layer prevention and maintenance-cost hierarchy (`TypeShape`, `BoundaryProof`, `DeterministicTool`, `Evaluation`, `Guidance`) ordered from strongest compile-time elimination down to residual prose. | `guard_tier_raw`, `prevention_str` |
| `SignalSource` | Noun | `core` | A closed nine-variant producer classification (`DstSweep`, `DstCov`, `DstMutants`, `SoftLimit`, `RunPlanTelemetry`, `StaticVerify`, `CrossReview`, `CleanRoomRebuildDrill`, `HumanRuling`) separating automated observations from human rulings. | `signal_origin_str`, `emitter_kind_raw` |
| `HumanVerdict` | Noun | `core` | A closed five-state explicit owner ruling classification (`Accepted`, `Modified`, `Rejected`, `Contested`, `Deferred`) mapping totally to authorized `ClaimStatus` outcomes. | `ruling_verdict_str`, `human_decision_raw` |
| `Pattern` | Noun | `atlas` | A named, validated, externalized `WorkflowNet` stored in a `PatternCatalog` for human or model reuse. | `template`, `blueprint` |
| `NativeOperation` | Noun | `atlas` | A closed set of deterministic zero-token mechanical operations executed without an LLM call. | `shell_cmd`, `native_hook` |
| `CapabilityClass` | Noun | `atlas` | A closed set of LLM task capability classes (`Plan`, `Implement`, `Review`, `Fixup`, `Summarize`) used for deterministic model routing. | `role_tier`, `model_slot` |
| `ProviderFamily` | Noun | `atlas` | A closed set of supported LLM or CLI execution provider families (`OpenAi`, `Gemini`, `Anthropic`, `CodexCli`, `AntigravityCli`). | `vendor_tag`, `backend_name` |
| `ModelRoute` | Noun | `atlas` | A validated triple pairing a `ProviderFamily`, a bounded `ModelName`, and a strictly positive `TokenBudget`. | `model_cfg`, `route_row` |
| `RoutingPolicy` | Noun | `atlas` | A total deterministic mapping from every `CapabilityClass` variant to a validated `ModelRoute`. | `model_map`, `routing_table` |
| `WorkflowAction` | Noun | `atlas` | A closed union classifying an atomic `WorkflowNet` `Transition` payload as either a zero-token `NativeTransition` or a routed `LlmTransition`. | `node_action`, `step_kind` |
| `WorkflowCostSummary` | Noun | `atlas` | A verified static accounting summary of `NativeTransition`, `LlmTransition`, total declared atomic `Transition` counts, and static per-transition LLM token budget sum across a `WorkflowNet` (not a dynamic upper bound for cyclic feedback loops). | `cost_report`, `budget_stats` |
| `Runtime` | Noun | `runtime` | The thin steppable `Coordinator` and its injectable effect ports (`EventLogStore`, `ContextStoreSink`, `WorkerPort`, `RuntimeEnv`, `ClockPort`, `DrainWaitPort`, `TempIdPort`, `ArtifactStore`, and `SoftLimitObserver`) consuming `PatternCatalog`. | `engine`, `executor_loop` |
| `DrainWaitPort` | Noun | `runtime` | An injectable deterministic wait seam routing blocked-poll, worker-draining, and orphan-cleanup pauses through virtual time or an explicit `ClockPort` instead of raw wall-clock sleeps. | `raw_drain_sleep`, `poll_sleep_cb` |
| `SoftLimitObserver` | Noun | `runtime` | An injectable telemetry port receiving typed crossings whenever a bounded Tier 0 resource exceeds its `1x` expected worst-case threshold ahead of its `2x` hard ceiling. | `soft_cap_hook`, `limit_warn_cb` |
| `TickMode` | Noun | `runtime` | A closed two-state `Coordinator` stepping mode (`Normal` or `DrainOnly`) controlling whether a tick may submit new `Created` `Job`s. | `drain_flag`, `submit_mode` |
| `WorkerJobOwnership` | Noun | `runtime` | A closed classification (`Unknown` or `Owned`) stating whether a `WorkerPort` holds in-flight execution state or an unacknowledged report for a `Job`. | `worker_owns_flag` |
| `CancelSignal` | Noun | `runtime` | A closed two-state cooperative cancellation signal delivered to `WorkerPort`: `Requested` carries the persisted cancel-requested `EventId`, and `FenceRetired` fences a retired `Job` without requesting cancel acknowledgement. | `bare_cancel`, `untyped_cancel` |
| `StoreFailureClass` | Noun | `runtime` | A closed classification (`Transient` or `Permanent`) partitioning every `StoreErrorKind` into retryable transient failures or non-retryable permanent failures. | `retryable_flag`, `error_severity_str` |
| `StoreErrorKind` | Noun | `runtime` | A closed classification naming the typed persistence failure class carried by `StoreError` without free-form error strings. | `backend_error_str`, `store_err_msg` |
| `ReportRefusalReason` | Noun | `runtime` | A closed typed refusal payload explaining why `Coordinator` refused a `WorkerPort` report without free-form refusal strings. | `refusal_text`, `report_err_str` |
| `FormatVersion` | Noun | `runtime` | A bounded persisted on-disk artifact format discriminator (`0..=2`: `0` for legacy pre-versioning files, `1` for initial versioned files, `2` for current versioned files with producer `prompt_digest` provenance and algorithm-labeled `ArtifactDigest` support) that fails closed on unsupported future values. | `schema_ver`, `format_rev` |
| `ProducerDescriptor` | Noun | `runtime` | A bounded, content-addressed provenance descriptor naming the provider, optional `ModelName`, optional instruction `ArtifactDigest`, optional rendered outbound `prompt_digest` (`ArtifactDigest`), and optional versioned `Pattern` reference persisted in `ArtifactStore`. | `producer_meta`, `model_provenance_blob` |
| `PlanYaml` | Noun | `plan` | A bounded raw UTF-8 `dag-chart` YAML document (`1..=1_048_576` bytes) preserving leading indentation for fail-closed parsing. | `plan_yaml_str`, `raw_plan_text` |
| `TaskId` | Noun | `plan` | A normalized, bounded ASCII identifier (`1..=128` bytes of letters, digits, `-`, `_`, `.`, `/`) uniquely naming a `PlanTask`. | `task_key_str`, `plan_node_id` |
| `TaskStatus` | Noun | `plan` | A closed lifecycle classification (`Pending`, `Active`, `Completed`, or `Error`) of a `PlanTask` in a `dag-chart` plan. | `task_state_str`, `plan_status_raw` |
| `PlanTask` | Noun | `plan` | A validated `dag-chart` task definition with a unique `TaskId`, single-line title, `TaskStatus`, ordered `depends_on` list, and optional description or Git metadata. | `yaml_node`, `plan_item` |
| `TaskGraph` | Noun | `plan` | A validated, acyclic, topologically ordered (Kahn's algorithm with lexicographical `TaskId` min-heap) collection of `PlanTask` definitions parsed fail-closed from a `dag-chart` YAML plan. | `task_dag_raw`, `plan_tree` |
| `PlanFilter` | Noun | `plan` | A closed classification (`All`, `Runnable`, or `PendingOnly`) selecting which `PlanTask` subset compiles into a `WorkflowNet`. | `task_filter_mode` |
| `PlanStepKind` | Noun | `plan` | A closed classification (`PlanFork`, `Task`, `Gate`, `GatePass`, or `PlanJoin`) distinguishing synthetic structural transitions, real `PlanTask` work transitions, product-executed external verification gates, and gate-pass transitions. | `node_kind`, `step_type` |
| `MaxTaskTries` | Noun | `plan` | A bounded retry ceiling (`1..=8`, default `3`) defining the static number of unrolled work-gate attempts compiled for each `PlanTask` in gate-loop mode. | `max_attempts_u8`, `retry_cap_raw` |
| `TaskTryNumber` | Noun | `plan` | A bounded 1-based attempt index (`1..=8`) identifying a statically unrolled work, gate, or gate-pass transition for a `PlanTask`. | `try_idx_raw`, `attempt_num_raw` |
| `TaskAttempt` | Noun | `plan` | A verified `(try_number, max_tries)` pair enforcing `try_number <= max_tries` (map-only JSON deserialization) for every statically unrolled transition in a compiled gate loop. | `attempt_pair_raw`, `try_tuple` |
| `CompileMode` | Noun | `plan` | A closed compilation mode (`Direct` or data-carrying `GateLoop(MaxTaskTries)`) choosing between single-transition task compilation and bounded acyclic work-gates-feedback unrolling. | `compile_kind_flag`, `loop_mode_str` |
| `GateCommandSpec` | Noun | `plan` | A bounded immutable external verification command (`program`, `args`, and optional timeout ceiling) owned by Tier 5 `apps/symbiote` (`plan_runner`) and executed outside provider-writable working directories. | `gate_shell_str`, `raw_gate_cmd` |
| `TaskBindingBody` | Noun | `plan` | A closed role-discriminated payload (`PlanFork`, `Task(BoundTask)`, `Gate(BoundGate)`, `GatePass(BoundGatePass)`, or `PlanJoin(JoinedLeaves)`) carried by a `TaskBinding`. | `binding_payload_raw`, `step_body_enum` |
| `BoundTask` | Noun | `plan` | A `PlanTask` payload bound to a validated task `CapabilityId` (`1001..=2024`) and optional `TaskAttempt`. | `task_cap_pair`, `bound_job_meta` |
| `BoundGate` | Noun | `plan` | A `TaskId` and `TaskAttempt` bound to a validated external gate `CapabilityId` (`2025..=3048`). | `gate_cap_pair`, `gate_binding_raw` |
| `BoundGatePass` | Noun | `plan` | A `TaskId` and `TaskAttempt` bound to a validated synthetic gate-pass `CapabilityId` (`3049..=4072`). | `gate_pass_cap_pair`, `pass_binding_raw` |
| `JoinedLeaves` | Noun | `plan` | A validated ordered list of `2..=64` distinct leaf `TaskId`s joined by a synthetic `PlanJoin` transition. | `leaf_vec_raw`, `join_targets_raw` |
| `TaskBinding` | Noun | `plan` | The deterministic association between a `CapabilityId`, its `TransitionId`, its `PlanStepKind`, and its role-discriminated `TaskBindingBody`. | `cap_entry`, `task_map_row` |
| `CompiledBudget` | Noun | `plan` | A verified `(places, transitions, fork_transitions, join_transitions)` structural count tuple bounded by `PetriNet` capacity invariants. | `budget_tuple_raw`, `net_counts_raw` |
| `CompiledPlan` | Noun | `plan` | A validated `WorkflowNet` compiled from a filtered `TaskGraph` paired with its `PlanFilter` and complete deterministic `CapabilityId`-to-`TaskBinding` catalog. | `compiled_dag`, `plan_bundle` |
| `ChildEnvPolicy` | Noun | `adapter-cli` | A bounded, validated child-process environment passthrough policy separating minimal baseline, non-secret operational profiles and variables, and explicit per-provider opt-in secret variable names. | `env_whitelist`, `child_env_allowlist` |
| `ConfirmedTermination` | Noun | `adapter-cli` | A sealed witness minted only when child process and process-group reaping or worker exit confirms termination. | `stop_flag`, `reaped_bool` |
| `ProcessControlPort` | Noun | `adapter-cli` | An injectable seam under `StdProcessRunner` abstracting child spawning, stream setup, signaling, and process-group inspection. | `os_proc_hook`, `raw_child_ops` |
| `ManagedChildPort` | Noun | `adapter-cli` | An injectable handle to one spawned child process exposing leader polling, reaping, group signaling, and process-group probes. | `child_mock`, `proc_handle_raw` |
| `ContainmentTier` | Noun | `adapter-cli` | A closed classification (`FullContainment` or `ProcessGroupOnly`) stating whether child termination guarantees lifetime-complete full process-tree containment across `setsid()` via pre-exec cgroup membership or only POSIX process-group isolation (including post-spawn cgroup attachment). | `containment_mode`, `sandbox_tier` |
| `AnswerRule` | Noun | `adapter-cli` | A closed policy (`AnyOutcome` or `DoneOrNotDone`) controlling which `outcome` tags a routed CLI provider may return before succeeding a `Job` or issuing a single correction prompt. | `outcome_mode`, `retry_rule_flag` |
