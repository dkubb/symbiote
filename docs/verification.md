# Verification and TCB Manifest

This document records the Trusted Computing Base (TCB) boundaries and Verus
verification strategy for `symbiote`.

## 1. Zero-Escape Policy

Every crate in `crates/`, `apps/`, and `xtask/` enforces:

- `#![forbid(unsafe_code)]` across all targets.
- Zero `#[coverage(off)]` annotations.
- Zero Verus soundness escapes: `admit(`, `assume(`, `assume_`, `uninterp`,
    `fndecl`, `verus_verify`, `exec_spec_unverified`, `inline_air_stmt`, and
    `#[verifier::external_body]` are forbidden and mechanically rejected by
    `cargo xtask verify`.
- Zero Verus auto-chosen trigger notes (`cargo xtask verus` fails if
    `automatically chose triggers` appears in stdout or stderr).

## 2. Verus Proof Surface by Crate

Every Verus-enabled crate declares `[package.metadata.verus] verify = true` and
an optional `verus` feature wired to `verin/verus` and `vstd`. Each crate
records how its Verus proofs bind to executable code using three canonical
linkage tiers: `exec ensures` (postconditions verified directly on the
executable function), `verified helper call` (executable code invokes verified
helpers from `proofs.rs`), and `model + tests/DST` (proof over a formal model
or specialized mirror, bridged to runtime code via tests and DST).

| Crate | Verified Proof Surface | Bound to executable by |
| --- | --- | --- |
| `symbiote-petri` | Bounded IDs (`PlaceId`, `TransitionId`, `ExitOutputFanout`, `WorkflowEndpoints`), `TransitionOutputs` (`#[verifier::type_invariant]` `len <= MAX_OUTPUT_PLACES`), `PortKind`, `InputArc`, `GuardedToken<G: Eq>` single-tag guard disjointness and `ConflictsResolved` token-matching uniqueness, `WorkflowNet` place-occurrence counts, fresh ID allocation, `DensePlaces` / `dense_transition_ids` (`dense.rs`), `SiblingUsage` / `SpliceReservation::for_siblings` (`siblings.rs`), verified splice rewritten output-place cap (`check_rewritten_output_count`), and model laws for `fire` marking preservation, input-disjoint commutation, and `splice` / `splice_isolated` sibling-isolation preservation. | `exec ensures` (`id.rs`, `net.rs`, `dense.rs`, `siblings.rs`, `proofs.rs`); `verified helper call` (`net.rs`, `workflow.rs`, `splice.rs`); `model + tests/DST` (`fire`, commutation, full `splice` / `splice_isolated` model). |
| `symbiote-event-log` | Bounded `EventId` (`producer_id`, `local_seq`), `ProducerId`, `LocalSeq`, `CausalDepth`, `NonZeroU32`-backed `EventCapacity` (`1..=65_536`), Verus-verified strictly producer-sorted `CausalClock` (`get`, `check_causal_clock_monotonic`, `merge_two_clocks`, `merge_causal_clock`), `CausalIndex` / `ResolvedCauses` complete cause-coverage resolution (`causal_index.rs`), `compute_next_depth`, `compute_next_depth_bounded`, `can_record_rejected`, `lemma_depth_bounded_by_index`, inductive causal-cone clock equivalence lemmas, and `SpecEventLog` model laws for accepted/rejected disjointness, permanent rejected-ID consumption, causal closure, same-producer causal monotonicity, and view-independent `causal_depth`. | `exec ensures` (`lib.rs`, `log.rs`, `causal_index.rs`); `model + tests/DST` (`proofs.rs` `SpecEventLog` invariants). |
| `symbiote-context` | Bounded `BoundedStaticStr`, `Context` constructors and queries with combined `#[verifier::type_invariant]` (`items.len <= 256` and `total_bytes <= 2 MiB`), shipped generic `common_prefix_len`, `Context::extend`, `Context::join`, and `Context::try_from_slices` verified directly in `verin::verus!` for longest-common-prefix deduplication, declared port-order preservation, and item/byte bound safety, `EffectiveInput::into_parts`, and checked byte-limit summation (`checked_add_payload_bytes`, `checked_slices_byte_limit_streaming`). | `exec ensures` (`lib.rs`); `model + tests/DST` (`verus_proofs.rs` algebraic join/LCP laws). |
| `symbiote-atlas` | Bounded normalized `PatternId`, overflow-safe `PatternVersion`, canonical `ModelName`, combinator place and transition capacity bounds, and (under the non-default `routing` feature) zero-token `NativeTransition`, `NonZeroU32`-backed `TokenBudget`, total per-capability `RoutingPolicy` dispatch and `ActionExecutionPlan` resolution, `WorkflowCostSummary` accounting, recursive `ActionTreeNode` summarization equivalence, zero-budget pure native workflows, and monotonic budget reduction. | `exec ensures` (`id.rs`, `combinators.rs`, plus `routing`-gated `action.rs`, `routing.rs`); `model + tests/DST` (`WorkflowNet` to `ActionTreeNode` projection under `routing`). |
| `symbiote-kernel` | Bounded kernel domains and closed sets (`domain.rs`, including `DigestAlgorithm`, `ArtifactDigestError`, `ArtifactDigest` grammar, algorithm-dispatch, labeling, and panic-free `first_hex_byte` invariants, `SessionStatus` with `is_active`/`is_terminal`/`lemma_session_status_partition`, `CoordinatorSteeringState` with `allows_admissions`/`is_paused`/`lemma_steering_state_partition`, `SteeringGuidance`, `NonZeroU8`-backed `ConsumedGuidanceCount` (`1..=64`), `PendingSteeringGuidance` with `#[verifier::type_invariant]` `len <= 64`, and data-carrying `JobLifecycle` phase/cancel/deadline state), lifecycle/session/scope/expansion/splice/retry/revision/steering decision helpers (`proofs.rs`, including `SessionAction`, `check_session_transition`, `lemma_session_terminal_is_absorbing`, `check_session_admission_allowed`, `lemma_session_isolation_admission`, `check_context_ownership`, `check_same_session_tokens`, confluent `(CausalDepth, EventId)` session-head join-semilattice `should_advance_session_head` with irreflexivity/asymmetry/transitivity/totality/commutativity/causal-monotonicity proofs, multi-session registry invariant preservation `spec_session_registry_invariant` / `lemma_session_registry_*` / `lemma_sessions_bounded_by_events`, `SteeringAction`, `check_steering_transition`, `check_steering_guidance_queue_allowed`, `lemma_steering_transition_strict_alternation`, `check_cancel_observed_deadline_expired`, `event_ids_match`, `cancel_ack_requires_matching_request`, `expired_cancel_observed_terminates_as_timed_out`, and per-doubt `JobDoubt`/`DoubtStep` with `lemma_evidence_is_newer_than_its_doubt` and `lemma_a_doubt_has_room_or_evidence`), `dedup_contributions_in_port_order` lineage-deduplication join helper, `assign_place_ports_greedy` sound-and-complete Hall port matcher, append-only `ContinuationArena`/`ContinuationSlot` revision-existence witnesses, derived replay-bound lemmas (`jobs <= events`, `scopes <= events`, `contexts <= events + 1`), and model laws for lowering safety, `ObservedNoSuccess`, `RetryAfterEvidence` (`admit_retry` checks the failed job's own event and `retry_is_final` proves a single replacement), and revision-transport preservation of open jobs. The shared `PathText<Role, MAX_BYTES>` in `path_text.rs` proves ASCII trimming, a non-empty UTF-8 byte bound, safe single-line Unicode, and exclusion of U+FFFD. A character error identifies the first disallowed character and proves its byte offset in the trimmed text. The accessor preserves the exact text. Safe single-line Unicode validation in `safe_line.rs` includes `is_safe_unicode_line_bytes` and `is_safe_unicode_line` (proving exact UTF-8 and scalar biconditional equivalence with `spec_bytes_safe_unicode_line` / `spec_chars_safe_unicode_line` accepting printable ASCII and non-ASCII Unicode letters while rejecting C0 `U+0000..=U+001F`, DEL `U+007F`, C1 `U+0080..=U+009F` including `U+0085`, `U+2028`, `U+2029`, and all 12 `Bidi_Control` scalars `U+061C`, `U+200E`, `U+200F`, `U+202A..=U+202E`, `U+2066..=U+2069`, plus `lemma_safe_unicode_scalar_rejects_unsafe_classes`, `lemma_safe_unicode_scalar_accepts_printable_ascii_and_letters`, and `lemma_safe_unicode_line_concat`). | `exec ensures` (`domain.rs`, `proofs.rs`, `safe_line.rs`, `path_text.rs`, `job_rules.rs`); `verified helper call` (`state.rs` calling `proofs.rs` checkers, `JobDoubt`, `dedup_contributions_in_port_order`, `assign_place_ports_greedy`, and `ContinuationArena`); `model + tests/DST` (end-to-end `ExecutionState` multi-session replay, lowering, and splice laws). |
| `symbiote-scheduler` | Bounded scheduler capacity and policy domains (`domain.rs`, including verified `AvailableCapacity::remaining`), `BlockedCounts::from_proven_non_empty`, `SelectedBatch::first`, `available_capacity`, `selected_batch_limit`, `selected_count`, `classify_disposition`, `EligibleQueueCounts`, `SelectedDisposition`, `plan_disposition_action_with_eligible` (with `lemma_eligible_disposition_agrees_when_all_eligible`), `DiagnosisDisposition`/`plan_diagnosis`, `compare_job_order`, and proof that `Waiting` without ready work implies drained scopes alongside strict total-order `(rank, causal_depth, job_id)` tie-breaking stability. | `exec ensures` (`domain.rs`, `plan.rs`, `proofs.rs`); `verified helper call` (`plan.rs` calling `plan_disposition_action_with_eligible`, `plan_diagnosis`, `compare_job_order`, and `selected_count`). |
| `symbiote-runtime` | Bounded `FormatVersion` (`0..=3`, `requires_line_digest`, `decode_optional`, `format_version_partition_and_fail_closed`), `LogDigestStatus` (`is_verified`, `is_legacy_unchecked`, `combine`, `lemma_log_digest_status_monoid`), `check_line_digest_requirement`, chained V3 line-digest model laws (`spec_line_chain_tip`, `spec_line_chain_valid`, `lemma_line_chain_prefix_valid`, `lemma_line_chain_tamper_rejected`, `lemma_line_chain_non_final_deletion_rejected`, `lemma_line_chain_adjacent_swap_rejected`, `lemma_line_chain_duplication_rejected`), `ProviderName` (`producer.rs`, `first_byte`), `format_version_allows_labeled_digest` (`producer.rs`), `JobReportSeq`, closed-set `PersistedArtifactKind`, `UnsupportedFormatVersion`, `ArtifactStatus` (`is_available`, `is_retryable`), `TickKind` (`made_progress`, `is_terminal`), `TickMode`, `DrainWaitKind`, `WorkerJobOwnership`, `WorkerRetentionState`, `LogTailHealth`, `ReportSeqDisposition`, `ReportRefusalKind` and closed `ReportRefusalReason`, closed `StoreFailureClass`, `StoreErrorKind` (`failure_class`, `is_transient`, `is_permanent`, `is_permanent_record_error`, `lemma_store_error_kind_partition`), `StoreCapacityResource`, `InvalidRecordReason`, `StoreUnsupportedOperation`, `StoreCausalRefusalKind`, `CorruptLogReason` (including `LineDigestMissing` and `LineDigestMismatch`), `StorePathError`, `StoreKind`, `StoreIdentityTarget`, `StoreRollbackPhase`, `StoreIoOp`, `StoreIoErrorKind`, `ArtifactAdmissionError` / `AdmittedArtifactUsage` / `check_artifact_store_admission` / `TempPublishPhase` / `ArtifactPublishAccounting` / `settle_artifact_publish_accounting` (`file_store/artifact.rs`), `RejectedReasons` (`rejected_reasons.rs`), `ReportCursors` / `CursorSlot` / `may_have_number` (`report_cursors.rs`), `HeldReport` / `HeldReportFate` / `NumberRecord` (`held_report.rs`), `RefusalLimit` / `RefusalRoom` / `refusal_room` (`refusal_limit.rs`), total `diagnose_tick_outcome`, single-bind `SessionBinding` transitions (`bind_or_verify`, `bind_or_verify_with_state`), `SessionOriginDigest`, `MonotonicInstant` clock domains, and `BoundedResourceKind` (including `UnconfirmedRuns` and `StoredRefusalsOfJob`) / `SoftLimitCrossing` (`1x`/`2x` soft-limit invariant), paired with fail-closed zero-default `WorkerPort`, typed `CancelSignal`, store-issued report acknowledgement tokens, and `OrderedWorkerPort` / `JobReportSequencer` report-order enforcement. | `exec ensures` (`domain.rs`, `clock.rs`, `drain_wait.rs`, `producer.rs`, `soft_limit.rs`, `rejected_reasons.rs`, `report_cursors.rs`, `held_report.rs`, `refusal_limit.rs`, `file_store/artifact.rs`); `verified helper call` (`coordinator.rs`, `event_ledger.rs`, `event_store.rs`, `file_store.rs`, `file_store/artifact.rs`, `file_store/wire.rs`); `model + tests/DST` (`domain.rs` line-chain proofs, `worker.rs`, `coordinator.rs`). |
| `symbiote-babl` | Bounded `NonZeroU8`-backed `FormatVersion` (`1..=1`), `GitSha1` (`40` lowercase hex), `GitSha256` (`64` lowercase hex), `RequirementTagPrefix`/`RequirementTagDigits`, `CrateName`, `RuleId`, `SignalSummary` (`#[verin::domain]` trimmed `1..=512` printable ASCII with `MAX_SIGNAL_SUMMARY_BYTES = 512`, verified `try_from_lossy`, total `from_lossy_with_fallback`, and maximal-prefix `spec_is_maximal_bounded_summary` escape-before-truncation without splitting `\u{...}` sequences), `RationaleText`, `MutantSpec`, `CandidateSpec`, `FootprintLines`, `FootprintBytes`, `FootprintRuntimeMs`, `FootprintDepsCount`, `MaintenanceFootprint` (`total_runtime_ms`), `#[verifier::type_invariant]` `BoundedUniqueList<T, MAX>` (proving both `len <= MAX` and pairwise element distinctness via Verus-verified `try_new`, `empty`, `from_singleton`, `as_slice`, and `contains` for `AffectedCrates`, `LinkedTags`, `CausalParents`), `#[verifier::type_invariant]` `MutationEvidenceCounts` (proving `mutants_killed <= mutants_tested`, monotone survivor preservation across `record_backtest` and `record_surviving_mutant`, order-invariance `lemma_mutation_evidence_order_invariant`, and inductive blocking `lemma_backtests_never_clear_surviving_mutants` / `lemma_surviving_mutant_blocks_retirement_after_backtests`), `#[verifier::type_invariant]` `RuleTransitions` (proving `len <= MAX_RULE_TRANSITIONS` and pairwise-distinct target `RuleId`s across `RuleTransition` entries, with verified `target_for_rule` lookup), Verus-verified closed sets (`WorkStratum`, `ClaimStatus`, `PreventionLayer`, `SignalSource`, `HumanVerdict`, `SignalBodyKind`, `RuleTransitionKind` with `target_status`/`for_retirement_gate`, `FailureClass`, `SignalLane`, `OrthogonalChallengeKind`, `PreferenceStatus`, `RetirementGateStatus`, `PreferenceAlignmentKind`, `CandidateDetectorKind`, `AutofixToolKind`, `BurndownMode`, `BacktestVerdict`, `DraftBranchSafety`, `BurndownGateStatus`), and verified lifecycle, prevention-ladder routing, lane-separation, mutation-exit-gate, preference-lifecycle, rule-transition authorization/replay/non-contradiction, alignment-scoring, backtest-verdict, and burn-down-gate helpers (`check_format_version_wire`, `check_claim_transition`, `check_layer_supersedes`, `check_source_allows_status`, `check_human_verdict_status`, `check_body_status_compatible`, `check_clean_backtest_catch`, `check_failure_class_target_layer`, `check_route_prevention_layer`, `check_promote_one_layer`, `check_layer_gain`, `check_orthogonal_challenge_kind`, `check_challenge_lane`, `check_retirement_gate`, `check_preference_transition`, `check_alignment_score`, `check_backtest_verdict`, `check_candidate_target_layer`, `check_candidate_signal_source`, `check_burndown_gate`, `BacktestProposalPresence` (`allows_new_proposal`), `BacktestProposalEligibility` (`is_eligible`), `check_backtest_proposal_presence`, `check_backtest_proposal_eligibility`, `check_verdict_applies_rule_transitions`, `check_status_applies_rule_transitions`, `check_should_parse_legacy_rationale_markers`, `check_ruling_contradicts_trade_off_winner`) with strict total-order, terminal-absorption, human-ruling, monotonic routing, non-suppression (`lemma_orthogonal_challenges_never_suppressed`), sound retirement-gate, monotone alignment-score, backtest-verdict equivalence (`lemma_backtest_verdict_matches_clean_catch`), authorized backtest source (`lemma_candidate_signal_source_allows_observed`), sound burn-down gate (`lemma_burndown_gate_sound`), backtest proposal eligibility soundness (`lemma_non_clean_backtest_never_eligible`, `lemma_active_proposal_never_reproposed`, `lemma_backtest_proposal_eligibility_sound`), verdict/status rule-transition agreement (`lemma_verdict_and_status_rule_transitions_agree`), explicit-transition rationale non-parsing (`lemma_explicit_rule_transitions_never_parse_rationale`), terminal rule-transition target (`lemma_rule_transition_kind_always_terminal`), non-agreeing trade-off invariance (`lemma_non_agreeing_ruling_leaves_preferences_unchanged`, confirming `Rejected`, `Deferred`, and `Contested` rulings retain any `TradeOffCaseStudy` as a log note without mutating preference states live or when replaying logs), and non-contradiction live-versus-replay parity (`lemma_ruling_contradiction_blocks_agreeing_winner_transition`, `lemma_non_contradictory_ruling_live_equals_replay`, `lemma_contested_winner_transition_witnesses_divergence`) lemmas (`proofs.rs`), invoked by `SignalEvent`, `ProposalPayload`, `ReproWitness`, `SignalLog`, `MutationExitCheck`, `backtest.rs`, `preference.rs`, and `engine.rs`. | `exec ensures` (`backtest.rs`, `domain.rs`, `event.rs`, `preference.rs`, `proofs.rs`); `verified helper call` (`backtest.rs`, `event.rs`, `log.rs`, `preference.rs`, `engine.rs`). |
| `symbiote-plan` | Bounded plan domains and closed sets (`PlanYaml`, `TaskId`, `TaskTitle`, `TaskBranch`, `TaskWorktreePath`, `TaskAssignee` with `#[verifier::type_invariant]` safe single-line UTF-8 bounds and `SafeUnicodeLineError`, `TaskDescription`, `TaskStatus`, `TaskOrigin`, `PlanStepKind` with `GateTrial`/`Gate`/`GatePass` and `lemma_plan_step_kind_partition`, `NonZeroU8`-backed `MaxTaskTries`/`TaskTryNumber` `1..=8`, `TaskAttempt` enforcing `try_number <= max_tries`, and `CompileMode`), `ValidatedOutputPorts` (type invariant retaining `roots <= PETRI_MAX_OUTPUT_PLACES`, `try_from_roots_and_max` verifying summary counts, and `try_from_plan` / `OutputPortOverflow` proving `roots`-before-`dependents` validation and first overflow in supplied slice order), `NetSize` (`try_new`, `task_capabilities`), `GateLoopNetSize` (`try_new` including one place and transition per trial, `attempt_capabilities`), `gate_trial_capability`, `PlanTopology`/`CompiledBudget` models, `compiled_net_budget`, `lemma_compiled_bindings_bounded`, `is_topologically_ordered`, `is_valid_gh_pull_request_bytes` (with `MAX_GH_PULL_REQUEST_BYTES` and `spec_valid_gh_pull_request` biconditional proof in `parser.rs`), closed YAML 1.2 §8.1.1.2 block-scalar EOF chomping (`LineTermination`, `BlockChomp`, `block_scalar_trailing_newlines`, and `lemma_block_scalar_chomp_partition` in `parser.rs`), closed YAML 1.2 §5.7 double-quoted escape classification and hex-nibble decoding (`YamlHexEscapeWidth::hex_digits`, `YamlDoubleQuotedEscape`, `classify_yaml_double_quoted_escape`, `yaml_hex_nibble`, plus `lemma_yaml_eight_bit_hex_always_valid_scalar`, `lemma_yaml_single_escape_safety_partition`, `lemma_yaml_unsafe_escape_rejected_at_any_position`, `lemma_yaml_eight_bit_hex_control_rejection`, and `lemma_yaml_double_quoted_escape_domain` in `parser.rs`), `task_capability_raw`, `gate_capability_raw`, `gate_pass_capability_raw`, `lemma_gate_loop_capability_disjoint`, `lemma_gate_loop_guards_disjoint`, `lemma_gate_loop_strictly_acyclic`, `classify_work_transition_outcome`, `classify_gate_transition_outcome`, `classify_dependency_ports`, and transitive-reduction reachability and dependency-port preservation lemmas. | `exec ensures` (`domain.rs`, `net_size.rs`, `parser.rs`, `proofs.rs`, `PlanTopology`, `CompiledBudget`); `verified helper call` (`domain.rs`, `graph.rs`, `compile.rs`, `parser.rs` calling `net_size.rs`, `proofs.rs`, and the safe-line validators in `symbiote-kernel`); `model + tests/DST` (YAML parsing, `TaskGraph`-to-topological-slice output-port linkage, and full DAG and gate-loop compilation). |
| `symbiote-provider-contract` | Bounded NUL-free `PromptText` (`#[verifier::type_invariant]` `1..=MAX_PROMPT_BYTES` and `spec_bytes_nul_free`, verified `first_nul_byte`, `validate_prompt_bytes`, `try_new`, `try_from_borrowed`, `as_str`, `as_inner`, and `into_inner`, with fail-closed serde decoding, unconditional `JsonSchema`, and non-echoing `PromptTextError`), closed-set `ResponseSchemaProfile` wire domains, exhaustive `ContextError` to `ContextDeltaRejectKind` classification (`classify_context_delta_error`), and single-pass fenced-JSON line scanning (`next_line_span`, `FenceLineKind`, `FenceScanState`, `FenceStep`, `step_fence_line`, `lemma_plain_line_never_closes_open_fence`, and `lemma_closing_fence_requires_bare_eof`) shared across provider adapters. | `exec ensures` (`prompt.rs`, `envelope.rs`), and `verified helper call` (`envelope.rs` `parse_provider_response` calling `classify_context_delta_error`, and `extract_json_payload` calling `next_line_span` and `step_fence_line`). |
| `symbiote-adapter-cli` | Bounded CLI timeout, `BoundedOutput` (`runner/bounded_output.rs`), exact budget rounding (`timeout_secs_for_budget_ms` in `runner/ports.rs`), `AnswerRule` / `AnswerRule::judge` total outcome classification, `StoppedRun` / `RunVerdict` total stopped-run outcome classification (`run_verdict.rs`), `RunStopped` stop-confirmation witness (`runner/run_end.rs`), `output_wait_ends_at` bounded output-wait deadline and bounded post-exit process-group stop confirmation (`PostExitGroupReapRetries`, `PostExitGroupReapState`, `PostExitGroupReapStep`, `verified_as_u8`, `verified_decrement`, `verified_is_confirming`, `verified_is_exhausted`, `verified_on_group_members_remaining`, and `lemma_post_exit_group_reap_state_partition` in `runner/lifecycle.rs`), `RetryPause` / `FailedTries` / `are_too_many` exponential orphan-cleanup backoff and hard-limit bounds (`orphans.rs`), `run_budget_ms` deadline-bounded CLI run budget arithmetic, closed `BuiltInOption` reserved CLI option set (with Verus-verified `BuiltInOption::spec_wire_bytes` and `BuiltInOption::wire_str` compile-time checked against `BuiltInOption::as_str`), `#[verifier::type_invariant]` non-NUL `CommandChar` (`as_char`, `to_ascii_uppercase`, with Rust `const`-asserted `const_new`), `#[verifier::type_invariant]` NUL-free bounded `StaticArgStr` (`bytes.len() <= MAX_COMMAND_ARG_BYTES` of `131_071`, `empty`, `try_new`, `as_str`), `#[verifier::type_invariant]` NUL-free bounded `ShortCommandArg` (`bytes.len() <= MAX_SHORT_COMMAND_ARG_BYTES` of `16_384`, `empty`, `try_push_char_within` proving exact `limit` and cap iff acceptance, `from_u64_verified` proving canonical base-10 ASCII decimal encoding via `spec_is_canonical_u64_decimal`, `from_path_text_verified`, `from_json_quoted_path_text_verified`, `clone_verified`, `as_str`, `into_command_arg`, with plain-Rust wrappers `from_static`, `from_domain`, `from_path_text`, `from_json_quoted_path_text`, and `from_chars_capped`), `#[verifier::type_invariant]` NUL-free bounded `CommandArg` (`bytes.len() <= MAX_COMMAND_ARG_BYTES` of `131_071` so `bytes + NUL <= LINUX_MAX_ARG_STRLEN` of `131_072`, `try_new_verified`, `try_from_prompt_verified`, `try_agy_print_prompt`, `try_concat_slice_verified`, `try_push_char_verified`, `from_static_str`, `from_path_text_verified`, `from_cli_arg`, `from_model_name`, `from_built_in_option`, `concat_short_slice`, `clone_verified`, `as_str`, `into_inner`, `lemma_command_arg_fits_linux_max_arg_strlen`, `lemma_agy_print_prompt_budget_exact`, and `lemma_short_command_arg_concat_fits_linux_max_arg_strlen`, with plain-Rust wrappers/helpers `from_static`, `from_domain`, `from_path_text`, `concat_short`, `try_push_char` wrapping `try_push_char_verified` with `mem::replace` and restore, `chars`, and `pop`), `CliProviderKind::max_prompt_bytes` (`131_063` for `Agy` and `131_072` for `Codex`), `#[verifier::type_invariant]` `ExtraCliArgs` (`len <= 64`, `empty`, `VerifiedExtraCliVec`, `as_slice`), `validate_command_args_verified`, and `#[verifier::type_invariant]` `CommandArgs` storing `Vec<CommandArg>` (`empty`, `try_from_raw_slice_verified`, `from_validated_array` proving exact ordered `spec_arg_bytes` preservation within `MAX_COMMAND_ARGS`, `convert_extra_cli_args`, `from_verified_provider_inputs` discharging `MAX_EXTRA_CLI_ARGS` in Verus and proving exact ordered `spec_provider_inputs_bytes` assembly, `from_verified_provider_parts` proving exact ordered `spec_provider_parts_bytes` assembly, `as_slice`, plus validated `ProgramName`/`CommandArgs` helper probes in `runner/helper.rs`), `ChildEnvPolicy` allowlist/denylist and per-provider secret isolation invariants, `CgroupPath`/`CgroupPolicy` path and cleanup invariants, `CgroupLeafState` five-state lifecycle transitions (`can_attach`, `after_attach_failure`, `after_cleanup_attempt`, `lemma_cleaned_up_requires_confirmed_removal`, and `lemma_attach_failed_refuses_reattach_and_allows_cleanup` in `cgroup.rs`), closed `ProbeHelperError` failure categories (`runner/helper.rs`), Linux `/proc` probe outcome partitions (`ProcStatPgid` and `ProcStatusZombieProbe` with `lemma_proc_stat_pgid_partition` and `lemma_proc_status_zombie_probe_partition` in `runner/process_group.rs`), and process-group/session termination witness transitions. | `exec ensures` (`answer_rule.rs`, `orphans.rs`, `run_limits.rs`, `run_verdict.rs`, `runner.rs`, `runner/bounded_output.rs`, `runner/helper.rs`, `runner/lifecycle.rs`, `runner/ports.rs`, `runner/process_group.rs`, `runner/run_end.rs`, `runner/types.rs`, `env_policy.rs`, `provider.rs`, `cgroup.rs`, `routing.rs`, `worker.rs`), and `verified helper call` (`provider.rs` building `CommandArgs` from `BuiltInOption`, `CommandArg::try_agy_print_prompt`, `CommandArg::try_from_json`, and `from_verified_provider_parts`, `runner/lifecycle.rs` `ManagedProcess::try_wait` calling `PostExitGroupReapState::on_group_members_remaining`, `runner/process_group.rs` `probe_linux_process_group_stopped_in`). |
| `symbiote-adapter-llm` | Constructive `NonZeroU16`-backed `TimeoutSecs` (`1..=600`, `as_u16`, `as_millis`, `timeout_secs_from_u16`) and `HttpStatusCode` (`100..=599`, `as_u16`, `is_success`, `is_timeout`), `BearerToken` and `GeminiApiKey` (`expose_secret` UTF-8 byte-bound and printable-ASCII `0x20..=0x7e` propagation), `SystemInstructions`, `EndpointUrl` (`#[verifier::type_invariant]` `spec_http_scheme_bytes` via `HttpPrefixUrlStr` with disjoint `spec_has_http_scheme_prefix` error classification plus `as_str`, `as_inner`, and `into_inner` `8..=2048` printable ASCII `0x20..=0x7e` HTTP/HTTPS scheme propagation backed by `ValidEndpointUrlStr`), NUL-free `HttpBody` (`#[verifier::type_invariant]` `1..=1_048_576` and `spec_http_bytes_nul_free`, verified `first_http_nul_byte`, `validate_http_body_bytes`, `try_new`, `try_from_borrowed`, `as_str`, `as_inner`, `into_inner`, fail-closed serde decoding, and unconditional `JsonSchema`), `HttpResponseBody` (`0..=4_194_304`), closed-repr `HttpHeaderName` (`as_str` `[A-Za-z0-9_-]` token-byte propagation) and `HttpHeaderPlainValue` (`as_str` printable-ASCII `0x20..=0x7e` propagation), `HttpHeaders` (`#[verifier::type_invariant]` `len <= 64`, `empty`, `try_new`, `for_json_request`, `as_slice`), closed `CurlFixedArg` (`spec_wire_bytes`, `wire_str`, `to_command_arg` proving `out@ == self.spec_wire_bytes()`) and Verus-verified runtime `curl` `CommandArgs` assembly (`build_curl_command_args` proving exact ordered `CommandArgs::spec_arg_bytes(out@) == spec_expected_curl_argv_bytes(max_time_arg@)`, `-q` first via `spec_curl_argv_disables_curlrc_first`, `--globoff` via `spec_curl_argv_disables_globbing`, and `-K -` via `spec_curl_argv_reads_stdin_config` in `transport/curl_codec.rs`), closed `CurlConfigValue` (preserving variant-specific nonempty, bound, token, and printable-ASCII contracts via `spec_value_valid` across `EndpointUrl`, `HeaderName`, `HeaderPlainValue`, `BearerToken`, `GeminiApiKey`, and `HttpBody`) and Verus-verified `curl -K -` config escaping (`escape_nul_free_curl_config_value`, `escape_curl_config_value` proving exact functional equivalence `spec_escape_curl_chars(decode_utf8(spec_bytes()))` and `2x` UTF-8 byte expansion bound via `lemma_escape_curl_chars_utf8_bytes_bound` and `lemma_nul_free_bytes_iff_nul_free_chars` in `transport/curl_codec.rs`), `StoppingCancelAttempts` (`NonZeroU16` `1..=16`, `as_u16`, `decrement`), request/curl stdin capacity lemmas, exact timeout rounding and minimum budget clamping (`shortest_http_budget_ms`, `clamp_cli_timeout_to_http`, `cli_timeout_from_u16`, `curl_process_limit`, `effective_http_timeout`, `http_timeout_ms`, `http_timeout_secs_for_remaining_ms`), total `TransportError` to `FailureKind` mapping (`map_transport_error`), total `SseParseError` to `SseFailureClass` classification (`SseParseError::failure_class` in `sse.rs`), and Gemini SSE `STOP` output-coverage state transition (`ChunkEnd`, `spec_covered`, `covered_after`, `lemma_covered_after_is_the_whole_rule`, and `StreamedOutput` in `output_cover.rs`). | `exec ensures` (`config.rs`, `output_cover.rs`, `sse.rs`, `transport/types.rs`, `transport/curl_codec.rs`, `transport.rs`, `worker.rs`), and `verified helper call` (`transport/curl_codec.rs` `build_curl_command_spec_with_max_time` calling `build_curl_command_args` and `build_curl_stdin_config` routing every field including `EndpointUrl` through `escape_curl_config_value`, `gateway.rs` and `gemini.rs` calling `parse_sse_stream_events` / `SseParseError::failure_class`, and `gemini.rs` calling `StreamedOutput` / `covered_after`). |
| `symbiote-babl-runner` | Constructive `NonZero*`-backed Wave B/C orchestration domains (`PollIntervalMs` `1..=60_000`, `SeedCount` `1..=100_000`, `LatencyBudgetMs` `1..=86_400_000`, `TokenBudgetLimit` `1..=100_000_000`, `CostBudgetMicros` `1..=1_000_000_000`, `DeferredSignalLimit` `1..=4_096`, `TrackedBreachCapacity` `1..=65_536` with `as_u32`/`as_usize` and `DEFAULT_MAX_TRACKED_BREACH_JOBS`, `WatchPassBudgetSecs`, `WatchMaxPasses`, `WatchMaxCycles`, `WatchProbeCadence`, `WatchWindowBudgetMs`, `WatchLogFormatVersion`, `PackSchemaVersion`), bounded paths and identifiers (`PlanPath`, `DraftBranchName`, `WatchRepoPath`, `WatchScratchDir`, `SignalLogPath`, `GitRefName`, `PackId`, `PackVersion`, `PackManifestPath`, `PreferencesPath`, `RubricFileRef`), closed sets (`OutputFormat`, `LockedAppendOutcome` with `LockedAppendSettlement`/`settle_locked_append_cursor`, `committed_jsonl_prefix_len`, `OperationalSignalKind`, `SignalLogOpenFailureKind`, `SignalSinkMode`, `ActiveBreachDecision` with `should_emit`, `CompletionBreachDecision` with `should_emit`, `decide_active_breach`, `decide_completion_breach`, and per-job threshold breach deduplication and capacity-bound proofs `lemma_active_breach_preserves_bound`, `lemma_job_lifecycle_emits_at_most_once`, `lemma_repeated_active_breach_is_idempotent`, and `lemma_default_tracked_breach_capacity_in_bounds`, `BablFSubcommand`, `BablFRecordMode` with `writes_to_log`, `QueuePlanTaskDisposition` (`queue_disposition_is_success_verified` and `classify_queue_plan_task_outcome_verified`), `WatchPassKind`, `WatchPassOutcome`, `WatchStopReason`, `WatchExplorationMode`, `WatchDstSweepScope` with `for_completed_windows`/`uses_seed_tracks_only_flag`, `WatchBuildCacheAction` with `plan_build_cache_action`, `DetectorTier`, `ExitSemantics`, `ReviewMode`, `ReviewIsolation`, `FindingDisposition`, `DiffFileStatus` (`has_source_path`/`source_path_is_affected`/`is_deleted`/`triggers_no_python_constraint` and `lemma_diff_file_status_no_python_partition`), `RatifiedCandidateCheck` with `permits_burndown`/`is_candidate_verified`), `#[verifier::type_invariant]` `SignalPersistenceAccounting` (`active`, `lazy_pending`, `mode`, `deferred_count`, `unsaved_count`, `should_attempt_open`, `record_open_failure`, `record_open_succeeded`, `record_lazy_observation`, `record_active_append`, `record_permanent_unsaved`, and lemmas `lemma_default_deferred_limit_in_bounds`, `lemma_permanent_failure_stops_all_reopens`, `lemma_idle_lazy_flush_never_opens` in `telemetry.rs`), unified-diff hunk state machine (`HunkRemaining` with `is_active`/`step`, `HunkBodyLineKind`, `HunkStepOutcome`, and `lemma_added_line_in_active_hunk_never_hijacks_header`), unquoted `diff --git` split classifier and file-block path resolution state machine (`UnquotedDiffGitSplit`, `spec_is_valid_b_sep`, `find_unquoted_diff_git_split`, `lemma_space_b_folder_prefix_not_valid_sep`, `DiffBlockPathPhase`, `DiffBlockPathEvent`, `DiffBlockCloseAction`, `lemma_authoritative_header_clears_ambiguous_block`, `lemma_unresolved_ambiguous_block_fails_closed`, and `lemma_fallback_survives_dev_null_deletion`), pinned Git commit range (`PinnedRange` with `new`/`base`/`head` and `lemma_pinned_range_preserves_resolved_endpoints`) and bidirectional patch-vs-file-list parity (`PatchFileParity`, `compare_bytes`, `find_sorted_path_set_parity`, and `lemma_bidirectional_parity_rejects_extra_patch_files`), Rust added-line scanner primitives (`is_ascii_ident_byte`, `rust_line_comment_start`, `find_ascii_word_from`, `lemma_leading_line_comment_yields_empty_code`, and `lemma_whole_word_rejects_ident_suffix`), bounded signal metadata capping (`CappedCount` with `compute`/`has_omissions` and `lemma_subset_omitted_le_superset_omitted`), `SeedWindow` / `DstCovReading` / `SafeGitRef` / `RevisionRange` bounds, verified cycle pass planning (`CyclePassPlanInput`, `spec_passes_contain`, `spec_cycle_has_dst_pass`, `spec_cycle_probe_scheduled`, `spec_cycle_passes`, `plan_cycle_passes_verified`, and `lemma_periodic_probes_require_dst_pass` proving exact ordered pass sequences and that periodic coverage and mutation probes never schedule unless a DST pass is also scheduled in the cycle), final-signal seed-window persistence (`seed_window_for_pass_signal_verified` / `seed_window_for_pass_signal` and `lemma_strict_prefix_never_persists_seed_window`), `RoundRobinSelection` / `plan_round_robin_selection_verified` (with `lemma_round_robin_gives_every_failing_track_a_witness` and `lemma_round_robin_omitted_iff_some_track_omitted` proving exact printed-failure accounting, round-robin fairness giving every failing track at least one witness while capacity permits, valid pick indices, and exact omission characterization), `babl-f` producer-ID distinctness and non-zero lemmas (`lemma_babl_f_producer_ids_distinct_and_nonzero`), backtest default timeout and rule/task ID length bound lemmas (`lemma_backtest_default_timeout_in_bounds`, `lemma_default_rule_id_fits_bounds`, `lemma_burndown_task_id_fits_bounds`), closed backtest detector outcome and draft-branch availability/commit classification (`DetectorRunOutcome`, `BacktestEvaluation`, `classify_detector_outcome`, `decide_backtest_evaluation`, `lemma_signaled_detector_never_produces_findings`, `lemma_did_not_run_never_produces_verdict`, `DraftBranchRefAvailability`, `DraftBranchCommitAction`, `classify_draft_branch_ref_check`, `decide_draft_branch_commit`, `lemma_existing_or_failed_ref_check_never_available`, and `lemma_no_changes_never_creates_draft_branch`), closed detector-to-autofix compatibility (`default_autofix_tool_for`, `autofix_tool_fits_detector`, `resolve_autofix_tool`, `lemma_non_autofixable_detectors_never_resolve_autofix`, and `lemma_resolved_autofix_tool_always_fits_detector`), closed candidate YAML rule-file resolution (`CandidateRuleFileRequirement`, `RuleFileTargetValidity`, `RuleFileResolution`, `candidate_rule_file_requirement`, `classify_rule_file_target`, `decide_rule_file_resolution`, `lemma_required_yaml_rule_rejects_missing_or_non_file`, and `lemma_non_ast_grep_never_stages_or_rejects_rule_file`), closed NUL-delimited `git status --porcelain -z` header and state-machine parsing (`PorcelainEntryKind`, `PorcelainParseState`, `PorcelainStepOutcome`, `spec_classify_porcelain_xy`, `spec_step_porcelain_field`, `spec_porcelain_parse_state_is_complete`, `classify_porcelain_xy`, `classify_porcelain_header`, `step_porcelain_field`, `porcelain_parse_state_is_complete`, `lemma_porcelain_header_ascii_boundary`, `lemma_porcelain_leading_space_path_preserved`, `lemma_porcelain_non_ascii_header_rejected`, `lemma_porcelain_rename_or_copy_requires_orig_path`, and `lemma_porcelain_xy_rejects_ignored_unmodified_and_invalid_unmerged` in `backtest.rs`), and closed unratified burn-down remediation classification (`UnratifiedRuleGuidance`, `classify_unratified_rule_guidance`, and `lemma_unratified_rule_guidance_partition`). | `exec ensures` (`babl_f.rs`, `backtest.rs`, `review.rs`, `telemetry.rs`, `types.rs`, `watch.rs`); `verified helper call` (`babl_f.rs`, `backtest.rs` including `parse_porcelain_changed_files` calling `step_porcelain_field`/`porcelain_parse_state_is_complete`, `review.rs`, `telemetry.rs`, `types.rs`, `watch.rs`); `model + tests/DST` (`backtest.rs` outer `parse_porcelain_changed_files` NUL-stream loop bridged by unit, property, and real-git tests). |
| `symbiote-sim` | Bounded `Percent` fault-profile domain (`0..=100`) and `FaultProfile` constructors and predicates (`fault.rs`), plus `NonZeroU32`-backed `ProbePgid` (`1..=2_147_483_647`), closed sets (`ProcessGroupProbeStatus`, `PsDialect`, `PsMemberState`, `PsScanFailure`, `PsRowScanState`), `PsRowObservation`, `classify_ps_stat_first_byte`, dialect-specific `is_valid_ps_stat_modifier_byte` and `classify_ps_stat_bytes`, `classify_linux_nlwp_member`, `PsRowScanState::step`, `PsRowScanState::finish`, and proof lemmas (`lemma_process_group_probe_status_partition`, `lemma_ps_stat_first_byte_partition`, `lemma_ps_stat_modifier_dialect_isolation`, `lemma_ps_stat_bytes_rejects_invalid_modifier`, `lemma_linux_nlwp_multithreaded_zombie_is_live`, `lemma_ps_row_scan_malformed_is_absorbing`, `lemma_ps_row_scan_commutes`, `lemma_ps_row_scan_liveness_contract` in `process_group_probe.rs`). | `exec ensures` (`fault.rs`, `process_group_probe.rs`); `verified helper call` (`process_group_probe.rs` `classify_ps_process_group_probe` and `parse_ps_row` calling `classify_ps_stat_bytes`, `classify_linux_nlwp_member`, `PsRowScanState::step`, and `PsRowScanState::finish`). |
| `symbiote` | Constructive `NonZero*`-backed CLI/format/session domains (`CliOutputFormatVersion` `1..=1` with `as_u8`, `GateSpecFormatVersion` `1..=1` with `as_u8`, `MaxBlockedPolls` `1..=172_800` with `as_usize`, `MaxTicks` `1..=10_000` with `as_usize`), `TaskTimeout` (whole seconds and exact half in milliseconds), `bounded_excerpt_limit`, bounded domains (`StateDirPath`, `GateSpecPath`, `GateCommandLine`, `CliInfoText`, `ReconcileEvidence`, `GoalText`, `EventCount` with `as_usize`, `BlockedPollCount` with `as_u64`, `checked_increment`, and `lemma_checked_increment_within_budget`, `StatusDiagnostic`), closed sets (`AppCommand`, `ProviderChoice`, `CliProviderChoice`, `PlanFilterMode`, `ResumeMode`, `CatalogMode`, `ExecutionMode`, `DemoMode`, `HaltKind`, `BudgetStopResumability`, `CliExitCode` with `spec_code`/`as_u8`/`is_success`, `SyntheticStepPresence`, `StatusDisposition`, `CancelRequestState`, `ContextRecoveryStatus`, `EventLogTailHealth`, `ContextLogTailHealth`, `ProvenanceLogTailHealth`), `#[verifier::type_invariant]` bounded lists (`BoundedList<T, MAX>` including `from_proven_bounded`, `InDoubtJobList`, `ReconciledJobList`, with `ScopeRollupList`/`CompiledStepList`/`JobStatusList`/`SessionRecordList` backed by `BoundedList`), total 1:1 conversions (`CliProviderChoice::to_cli_provider_kind`/`to_provider_choice`, `PlanFilterMode::to_plan_filter`, `SyntheticStepPresence`, `CancelRequestState`, `EventLogTailHealth::from_log_tail_health`, `ContextLogTailHealth::from_log_tail_health`, `ProvenanceLogTailHealth::from_log_tail_health`), fresh-start state-directory classification (`EventLogFreshState`, `ContextLogFreshState`, `PlanBindingsFreshState`, `ArtifactsDirFreshState`, `SymbioteTempFileKind`, `FreshStateDirObservation`, `FreshStartDecision`, `is_unstarted_without_event_log_verified`, `classify_fresh_start_verified`, and proof lemmas `lemma_missing_event_log_with_damage_always_refused`, `lemma_non_empty_artifacts_or_other_entries_never_started`, `lemma_torn_first_line_matches_empty_event_log_admissibility`, and `lemma_replace_bindings_requires_present_zero_event_log_and_valid_bindings` in `plan_runner/fresh_state.rs`), `is_reconcilable_phase`, bounded error accessors (`BoundedListError`, `ScopeRollupListError`), CLI default and `(MAX_SESSION_TICKS + 1) * MAX_BLOCKED_POLLS` product bound lemmas, pairwise-distinct process exit codes (`0..=4`), and budget-stop exit-code mapping (`budget_stop_exit_code`). | `exec ensures` (`cli/task_timeout.rs`, `cli/types.rs`, `format.rs`, `plan_runner/fresh_state.rs`, `plan_runner/gates.rs`, `plan_runner/types.rs`, `reconcile.rs`, `session.rs`, `status.rs`); `verified helper call` (`plan_runner.rs` calling `classify_fresh_start`/`is_unstarted_without_event_log`, `session.rs` `AppError::cli_exit_code`/`ScopeRollupList`, `plan_runner/gates.rs` `bounded_excerpt_limit`, `plan_runner/types.rs` `CompiledStepList`/`InDoubtJobList`, `status.rs` `JobStatusList`). |
| `xtask` | Bounded `CrateTier` (`0..=5`, strict downward tier order `dep < pkg`, total `TierDependencyKind` partition, irreflexivity/asymmetry/transitivity), `AxisCounts` (`covered + notcovered == count`, checked addition, `is_non_vacuous`, `passes_strict`), `CoverageTotals`, `CoverageFloor` (`from_limits`, `axis_limit`, `exceeds`, `passes_floor`, `can_ratchet`), `GitOid` (`7..=40` ASCII hex + zero-padded placeholder equivalence), `FullGitSha`, `TaskId`, `ScenarioTag` (`@PREFIX-NN`), `PackageName`, `CrateEdge`, `CoverageToolchain`, `NonEmptyProvenanceField` (plus `is_placeholder` equivalence), `NonZeroU32`-backed `SourceLineNumber` and `SourceColumnNumber` (`as_u32`, `as_usize`), `AuditRuleId`, `NonZeroU16`-backed `MutantTimeoutSecs` (`5..=600`, `default_timeout`, `as_u16`, `from_u16`, default bound lemma), `NonZeroU16`-backed `GateTimeoutSecs` (`1..=14_400`, `as_u16`, `from_u16`, `as_millis`, `as_duration`) and `GateKind` (`timeout`, `FailFastHelper` 30s timeout, `WATCHER_TIMEOUT_MINUTES`, `WATCHER_COLD_BUILD_RESERVE_SECS`, `WATCHER_TIMEOUT_KILL_GRACE_SECS`, `FAIL_FAST_HELPER_TIMEOUT_SECS`, `FAIL_FAST_HELPER_TIMEOUT_MS`, `LAYER3_AGGREGATE_BUDGET_SECS`, `LAYER3_AGGREGATE_BUDGET_MS`, `lemma_all_gate_timeouts_bounded`, `lemma_fail_fast_helper_timeout_within_watcher_budget`), `NonZeroU8`-backed `CanaryWindowSize` (`1..=16`, `second_window_start`, `second_window_next`, `target_seed` proven strictly outside Window 1 and inside Window 2), `NonZeroU16`-backed `CanaryPassBudgetSecs` (`30..=3_600`, `default_budget`, `as_u16`, `from_u16`), `GitBaseRef`, `MutantsPathFilter`, `DstTrackSelectionMode` (`requires_all_seed_tracks`, `is_seed_tracks_only`), `TaskCommand::accepts_extra_args`, `VerifyCheckKind` and `VerifyCheck::classify` bijection lemmas (`lemma_verify_check_classify_bijection`, `lemma_verify_check_kind_round_trip`), `PrePushRefStatus` / `PrePushDecision` / `decide_pre_push` pre-push dual-ref verification lemmas (`lemma_allow_push_requires_both_refs_matched`, `lemma_unmatched_pr_head_never_allows_push`), `PrSubcommand`, `PrCliFlag`, `PrExecutionMode`, `ConventionalCommitType`, `PrTitleVerb`, `PrTitleSummaryRest`, `BoundedGitHubLogin`, `BoundedPrTitleScope`, `BoundedBranchOwner`, `BoundedBranchSlug`, `BoundedPrSectionText`, `BoundedPrBodyText`, `is_valid_github_login_bytes`, `is_valid_pr_title_scope_bytes`, `is_valid_branch_segment_bytes`, `is_valid_pr_title_summary_parts`, `is_clean_pr_section_bytes`, `BranchVerb`, `PrHygieneViolationKind`, `ReviewThreadPageSummary` / `ReviewThreadRefusal` / `ReviewThreadPaginationStep` / `ReviewThreadPaginationState` (`#[verifier::type_invariant]` `pages_seen <= MAX_REVIEW_THREAD_PAGES`, `unresolved_count <= distinct_seen <= total_count`, exact inductive `Continue` accumulation postconditions in `step`, `lemma_review_thread_has_next_never_completes`, `lemma_review_thread_unresolved_never_completes`, `lemma_review_thread_terminated_never_completes`, `lemma_review_thread_continue_preserves_unresolved_and_progress`), `RuntimeManifestStatus` / 4-way `CurrentDirCheckout` (`CheckoutRoot`, `InsideCompiledCheckout`, `InsideOtherCheckout`, `OutsideAnyCheckout`) / `RepoRootDecision` (including `RefuseOutsideCheckout`) / `decide_repo_root` checkout-root resolution lemmas (`lemma_mismatched_runtime_manifest_always_refuses`, `lemma_inside_other_checkout_always_refuses`, `lemma_unset_runtime_manifest_outside_compiled_checkout_refuses`, `lemma_repo_root_selection_requires_compatible_manifest`), `RepoSlug`, `FailFastHelperCheck`, `WorkflowDispatchSkippedCheck`, `CheckRunOutcomeClass` / `CheckRunRole` / `HeadCheckScope` / `HeadCheckRunDecision` / `AncestorCheckRunDecision` / `decide_head_check_run` / `decide_ancestor_check_run` fail-closed check-run lemmas (`lemma_required_check_never_ignored_without_same_name_pass`, `lemma_fail_fast_helper_never_passes_head_check`, `lemma_pr_head_rejects_unmatched_non_helper_skipped_checks`, `lemma_cooccurring_pr_only_skipped_check_accepted`, `lemma_non_passing_always_rejected_everywhere`, `lemma_pr_head_acceptance_implies_ancestor_acceptance`, `lemma_verification_gate_skipped_always_rejected_everywhere`), `NonZeroU64`-backed `WorkflowRunId`, `WorkflowFileName`, `WorkflowRunStatus` (`is_active`, `lemma_workflow_run_status_active_partition`), `CompareStatus` (`base_is_ancestor`, `lemma_compare_status_ancestry_partition`), `AncestryEvidence` / `DependentRunDecision` / `needs_ancestry_check` / `decide_dependent_run` fail-closed ancestry cancellation lemmas (`lemma_dependent_cancel_requires_active_other_run_with_verified_ancestry`, `lemma_unknown_ancestry_never_cancels`, `lemma_self_run_never_cancelled_as_dependent`, `lemma_behind_or_diverged_never_cancelled`, `lemma_inactive_or_unknown_status_never_cancelled`), `Layer3BudgetStatus` / `classify_layer3_budget` / `clamped_layer3_call_timeout_ms` (`lemma_layer3_budget_exhausted_stops_before_deadline_overflow`, `lemma_clamped_layer3_timeout_never_exceeds_budget`), `SelfRunSiblingProbe` / `SelfRunCancelDecision` / `is_active_sibling_gate_job` / `classify_self_run_siblings` / `decide_self_run_cancel` sibling cancellation lemmas (`lemma_fail_fast_helper_never_counted_as_active_sibling`, `lemma_unknown_non_helper_job_status_fails_safe_active`, `lemma_no_active_siblings_skips_self_cancel`, `lemma_active_siblings_or_probe_error_cancels_self`, `lemma_truncated_jobs_probe_never_skips_self_cancel`), `WorkflowRunsListingCompleteness` / `classify_workflow_runs_listing` (`lemma_truncated_workflow_runs_listing_detected`), `CiFailFastExitDisposition` / `layer2_self_cancel_failed` / `decide_exit_disposition` / `exit_code_for_disposition` (`lemma_skip_no_active_siblings_never_triggers_layer2_fallback`, `lemma_failed_live_self_cancel_triggers_layer2_fallback`), merge line (`LandingChain` starts at the base, and `LandingChain::extend` returns a `GreenMerge` exactly when every earlier merge of the chain lands, both builds passed and the first parent is the last commit of the chain; after `restack` nothing lands), speculative reparenting (`next_deterministic_committer_timestamp`, `ParentTipRelation` / `ParentTipChoice` / `resolve_parent_tip`, `BisectWindow` with `#[verifier::type_invariant]` plus inductive `spec_consistent` / `lemma_bisect_new_consistent` / `lemma_bisect_step_preserves_consistent` / `lemma_bisect_converged_minimal`, `GATE_REJECTED_EXIT_CODE` / `GateExit` / `classify_gate_exit`, `ReplayExit` / `classify_replay_exit`, `AttemptProgress` / `CheckEvidence` / `AttemptInclusion` / `classify_suite_attempt` / `classify_check_evidence` / `summarize_attempt_verdict`, `PushAction` / `CollapseAction` / `decide_push_what_if_action` / `decide_collapse_action`, and `CollapseFailureKind` / `ProbeDisposition` / `decide_probe_disposition`), and closed sets (`TaskCommand`, `TopLevelVerifyCheck`, `RatchetVerifyCheck`, `VerifyCheck`, `GateKind`, `CoverageMode`, `CoverageAxis`, `AuditMode`, `DiagnosticSeverity`, `ForbiddenVerifierDirective`, `GlossaryScope`, `PublicTraitKind`, `DepSection`, `VerusLinkageTier`, `GherkinStepKeyword`, `ProvenanceKey`, `DstMutantsMode`, `DstCanaryTarget`, `DstCanarySelection`, `FailFastHelperCheck`, `WorkflowDispatchSkippedCheck`, `WorkflowRunStatus`, `CompareStatus`). | `exec ensures` (`ci_fail_fast.rs`, `domain.rs`, `main.rs`, `hygiene.rs`, `coverage.rs`, `primitive_audit.rs`, `merge_line.rs`); `verified helper call` (`ci_fail_fast.rs`, `coverage.rs`, `dst.rs`, `dst_canary.rs`, `dst_cov.rs`, `dst_mutants.rs`, `main.rs`, `merge_line.rs`, `merge_pr.rs`, `pr.rs`, `runner.rs`, `try_reparent.rs`, `verify_checks/mod.rs`, `verify_checks/architecture.rs`, `verify_checks/plan_provenance.rs`, `verify_checks/port_parity.rs`). |

## 3. TCB Boundaries

- **`verin` kernel (`https://github.com/dkubb/verin.git`, rev
    `07509e105b04991dce1bd9c4f27a2f6d915c65a5`):** Refinement constructors and
    Verus `#[verifier::type_invariant]` bindings come from `verin`, audited in
    `dkubb/verin` (`docs/verification.md`).
- **Rust standard library and `vstd`:** Standard Verus runtime and `alloc`
    specifications.
- **Self-hosted FIPS 180-4 SHA-256 (`crates/symbiote-kernel/src/sha256.rs`):**
    Pure-Rust, `#![forbid(unsafe_code)]`, zero-dependency SHA-256
    implementation (183 lines) used strictly for non-secret content-addressed
    artifact integrity (`ArtifactDigest`) and validated against NIST FIPS 180-4
    golden vectors plus incremental/chunking property tests.
    - **Build-vs-depend rationale:** `symbiote-kernel` is a Tier 1
        Verus-verified crate whose runtime dependencies are limited to Tier 0
        crates, `verin`, and `thiserror`. Self-hosting FIPS 180-4 avoids
        pulling `sha2`'s transitive dependency tree (`digest`,
        `generic-array`/`hybrid-array`, `typenum`, `cpufeatures`) and optional
        `unsafe` SIMD/assembly backends while keeping 100.00% 4-axis coverage
        and `#![forbid(unsafe_code)]` verifiable directly inside
        `symbiote-kernel`. Because SHA-256 here has zero secret key material,
        zero protocol negotiation, and a fixed NIST specification, the audit
        surface is small and static.
    - `origin_task`: `T-SECURITY-CRYPTO-ARTIFACT-DIGEST` (ownership rationale
        recorded in `T-DOC-CRYPTO-PROVENANCE-AND-GLOSSARY-SCOPE`).
    - `Revisit when:` Symbiote requires keyed or stateful cryptography (HMAC,
        AEAD, or asymmetric signatures), software SHA-256 becomes a profiled
        bottleneck on large artifacts, or an audited `#![forbid(unsafe_code)]`
        crate provides FIPS 180-4 SHA-256 without widening `symbiote-kernel`'s
        TCB or weakening `#![forbid(unsafe_code)]`.
- **No additional local TCB escapes** are recorded at this time.

## 4. Test Execution

### Check a change or branch

`cargo xtask gate` checks the working tree against the merge base of `HEAD`
and `origin/main`. Use `--base <REV>` to compare with another ancestor of
`HEAD`; other revisions are refused. The diff includes committed, staged,
unstaged and new non-ignored files.
All levels reject added Rust uses of `unsafe`, `allow`, `ignore`,
`coverage(off)` and `should_panic`, then check formatting. Use
`--allow-should-panic` only for a commit that reproduces a bug.

- `--level provisional` checks tests for an unshared checkpoint. It uses
    `rti --fast` and reports a nextest fallback for uncommitted changes or
    changes RTI cannot assign to tests. This gives no coverage or mutation result.
- `--level publishable` (default) adds verify and checks Markdown when it
    changes. For Rust it runs Clippy and nextest on changed packages, including
    standalone `xtask`, Verus for changes to proofs or proof-bearing types,
    then diff-scoped RTI with coverage and mutation. If RTI reports
    `incomplete` with exit code 2 or passes with a skipped Rust file or
    `Cargo.toml`, the gate checks changed source files for full coverage in
    the fixed and property suites separately. The fallback tests each changed
    workspace package with the features enabled by the whole workspace.
    Standalone `xtask` uses its default features. Files with only declarations,
    derives or expression macros need no data. Function bodies, closures, item
    macro calls, `verin` attributes and parse errors require data. Proof-only
    files use `#![cfg(verus_keep_ghost)]` to skip this requirement. The gate
    names files missing required data, such as files that build only for
    another platform or with a feature outside the selected build. It does not
    notice such code in a file that has other data. It then runs
    `cargo mutants --in-diff` on the changed packages. RTI failures
    (exit 1) and superseded runs still fail the gate.

The fallback refuses changes with more than 100 mutations. Split such changes.
The tests of a mutation may take three times as long as those of the unchanged
code, and at least 180 seconds. A failed test or a build failure closes a
mutation. A timeout needs evidence that a test already failed.
If a surviving mutation preserves behavior, rewrite the code to remove the
mutation opportunity.

Run `cargo xtask gate --level pre-push` before a push, PR or milestone. It
requires a clean working tree and rejects `[WIP]`, `fixup!`, `squash!` and
`amend!` subjects in `BASE..HEAD`. It checks that `Cargo.lock` and
`xtask/Cargo.lock` match their manifests without updating either file. It
then runs `ci` (which must report a `verus floor:` line), fixed and property
coverage separately, and deny. Afterwards it checks again that the working
tree is clean and that `HEAD` has not moved. Do not edit, stage or commit
while it runs.

The gate leaves per-commit RTI, plan reconciliation, Lean where applicable
and two-tier cross-model review open. CI still checks for merge conflicts
with the latest base, verifies `.github/workflows/actions.lock` online and
runs the checks on Linux.

On failure, the last two lines identify the failed check and point to the
full log or this guide. When one command failed, the first of these lines
usually shows how to rerun it.

A worker editing `xtask` can change its own gate. Build `xtask` from the
trusted base and run that binary directly with `gate --base <REV>` from the
changed checkout's root with `CARGO_MANIFEST_DIR` unset (even after the
temporary build worktree is removed) or matching the compiled manifest
directory. A directory counts as a checkout root when it contains a `.git`
entry or an `xtask/Cargo.toml` file, and a nested checkout root takes
precedence over the enclosing compiled checkout. Running from a subdirectory of
the compiled checkout selects that checkout's root when `CARGO_MANIFEST_DIR` is
unset or matches. Running outside any checkout refuses fail-closed when
`CARGO_MANIFEST_DIR` is unset and selects the compiled checkout root when
`CARGO_MANIFEST_DIR` matches. Running with an unavailable or uncanonicalizable
current directory refuses fail-closed. Running from a subdirectory of another
or nested checkout refuses fail-closed for both unset and matching
`CARGO_MANIFEST_DIR`, and running anywhere with a mismatched
`CARGO_MANIFEST_DIR` refuses fail-closed. Have a person review the change.

### Workspace checks

- **Exported Verus postconditions:** `cargo xtask verify` and
    `cargo xtask verify --check check_ensures_clauses` compare
    `xtask/ensures-snapshot.txt` with the `ensures`, `default_ensures`, and
    `returns` clauses, including `ensures` in atomic specifications, in
    every Rust source file under the `src/`
    directories of `symbiote-petri`, `symbiote-event-log`, `symbiote-context`,
    `symbiote-kernel`, and `symbiote-scheduler`. The snapshot covers any
    `pub` or `pub(...)` function or inherent method, including exec, proof,
    spec, const, and async functions, and all trait and trait-impl methods.
    It includes declarations in `verus!` and `verus_!` blocks and modules
    at any depth. The snapshot skips private free functions and inherent
    methods, `requires` clauses, and clauses on constants and statics. It
    does not detect changes to the rest of a signature, the bodies of spec
    functions used by a clause, or the values of constants used by a clause.
    It reads the source without evaluating `cfg`, so it cannot tell when
    `cfg` hides an item from Verus. It skips clauses written with
    `verus_spec` attributes, in other macros, or in `macro_rules` bodies, and
    items inside function bodies or the blocks of constants and statics, such
    as `const _: () = { ... }`. An entry names a type without its path and
    generic arguments. If two such types share a method name and only one
    method has a clause, the snapshot does not show when the clause moves to
    the other method. If both have a clause, the check refuses them.
    The proof minimums are the second line of defence when Verus no longer
    sees an item.
    `cargo xtask verus` runs the same check before starting Verus. For an
    intentional change, run `cargo xtask verify --write-ensures` and review
    the diff. Regeneration writes only the snapshot. A weaker or removed
    clause removes a guarantee.
- **Unit, integration, and `xtask` suites:** `cargo xtask test` runs all
    non-doc test binaries through `cargo nextest run` using
    `.config/nextest.toml` for the workspace and `xtask/.config/nextest.toml`
    for standalone `xtask` (`retries = 0`).
- **Doctests:** `cargo-nextest` does not execute doctests, so
    `cargo xtask test` continues running `cargo test --workspace --doc`.
- **One workspace test pass:** `cargo xtask test` runs the workspace tests and
    doctests once, with the default and unified optional features together, plus
    the schema tests with only `schemars`. An `xtask` test rejects the usual ways
    of making code or a test depend on a unified feature being off (`not(...)`,
    `cfg!(...)`, and conditional `ignore`). `cargo xtask lint` type-checks the
    default-feature build, and `cargo xtask coverage` runs its tests except
    doctests.
- **No repeated type-checks in `ci`:** `cargo xtask ci` relies on `lint` to
    type-check the default, unified, and `xtask` builds, and adds only the
    isolated single-feature checks from `cargo xtask check`.
- **Toolchain and Verus MSRV:** `rust-toolchain.toml` and CI pin stable Rust
    `1.101.0` for formatting, linting, builds, and tests. Package
    `rust-version` stays at `1.100.1` because Verus embeds `rustc 1.100.1` and
    `cargo-verus` fails when a manifest requires a newer `rust-version`. The CI
    `ci` job installs `1.100.1` alongside `1.101.0` so `cargo-verus` can run
    with its embedded compiler ABI.
- **One Verus pass per crate:** `cargo xtask verus` verifies each Verus-enabled
    package once under its largest declared feature combination (`verus` plus
    any declared `serde`, `schemars`, and `routing` features), running one pass
    per verified package across all 16 verified packages instead of repeating
    every feature subset while checking an equal or strictly larger set of
    proof obligations per crate (`serde`, `schemars`, and `routing` are
    strictly additive under `verus`, and isolated single-feature checks still
    run in `cargo xtask ci`).
- **Coverage suites:** `cargo xtask coverage` runs
    `cargo llvm-cov nextest --workspace --all-targets --branch --no-report`
    under the pinned nightly toolchain (`nightly-2027-01-01`) with default
    workspace features and gates all four axes (regions, functions, lines,
    branches); `.github/workflows/ci.yml` runs
    `cargo xtask coverage --suite both` to enforce both
    `--fixed` (excluding external `binary(=property)`
    targets and legacy `proptests::` modules) and
    `--property` (running only external
    `binary(=property)` targets and legacy `proptests::` modules with
    `PROPTEST_RNG_SEED=0` and committed iteration counts) independently at
    100.00% on all four axes across the workspace and standalone `xtask`,
    reusing compiled instrumented artifacts between suites via
    `cargo llvm-cov clean --profraw-only`.
    Workspace coverage includes the `symbiote-atlas` routing modules because
    `symbiote-sim` enables the feature. `cargo xtask check`, `cargo xtask lint`,
    `cargo xtask test`, and `cargo xtask verus` also exercise `symbiote-atlas`
    with `routing` enabled. `cargo xtask dst-cov`
    runs `symbiote-sim` `sim_scenarios` via `cargo llvm-cov nextest`.
- **Opt-in DST mutation audit:** `cargo xtask dst-mutants` runs
    `cargo mutants --in-diff` (supporting `--base <REV>`, repeatable
    `--file <PATH>`, bounded `--timeout <SECS>` in `5..=600`, and `--list`)
    strictly against `symbiote-sim` `--test sim_scenarios` via `nextest` in
    the isolated `target/dst-mutants` directory (`CARGO_TARGET_DIR` and
    `--output` isolated, `--copy-target false`, `--cap-lints true`) without
    mutating the main Cargo build cache. It remains strictly opt-in and is
    excluded from `cargo xtask ci`.
- **Bounded in-tree DST tracks and opt-in deep sweeps:** Core simulation
    tracks (including sync-probe power-loss disk modeling, virtual-time
    `OrphanPool` port-lifecycle draining, ordered-report worker replacement,
    bounded real-process stop confirmation, and negative-control oracle suites)
    run in `crates/symbiote-sim` (Tier 4). In-process application execution,
    virtual-clock deadline recovery, and app power-loss DST tracks live in
    `apps/symbiote/tests/integration/app_dst.rs` (`required-features = ["sim"]`)
    so `symbiote-sim` never depends upward on Tier 5 `apps/symbiote`. Default
    seed windows stay fast and bounded under `.config/nextest.toml`, while
    deeper multi-seed sweeps remain opt-in (`#[ignore]` / `cargo xtask dst`).
- **Codex worker logs.** Use `--filter 'test(worker_log)'` to run the fixed
    tests and the seed window (`@SIM-56`). The simulation generates the
    expected answer before sending chunks to the runner and checks both the
    retained bytes and the decoded answer. Every 256 seeds include one
    oversized command, one oversized answer and one log over the combined
    limit. Fixed tests cover all three even in a short window.
- **Seed windows:** `cargo xtask dst --start-seed <S> --seeds <N> --trials <T>`
    runs each `seed_window` track in `symbiote-sim` (`sim_scenarios`) and
    `symbiote` (`app_dst`) over seeds `S..S+N`. Adding `--seed-tracks-only`
    (mutually exclusive with `--filter`) runs only the `seed_window` tracks
    across `symbiote-sim` (`sim_scenarios`) and `symbiote` (`app_dst`) while
    still requiring a receipt from every required track, which `sym watch` uses
    after the first completed window on a commit. Each track that finishes the
    requested window writes a receipt recording the window, elapsed duration in
    milliseconds, and whether it passed or failed. On pass, the command fails
    if any required track is missing or recorded failure, and reports per-track
    throughput slowest first so slow tracks do not starve fast ones unnoticed.
    On failure, the command still audits the receipts and reports whether every
    track finished the requested window or whether the sweep was incomplete. A
    failed track prints a `DST-FAILURE` line for each of its first eight failed
    seeds, with the command that replays the seed and whether the seed fails
    again when it runs alone. When `sym watch` logs multiple failures from one
    completed sweep, it attaches `seed_window` strictly to the final failure
    signal (keeping any coverage reading on the first signal), so a mid-sweep
    kill, power loss, or failed append leaves the commit seed cursor unchanged
    in memory and on disk and causes the next run to re-execute the window
    (earlier already-flushed failure witnesses may be logged again as harmless
    duplicates, and no failure is lost).
- **Opt-in planted-defect DST hunter canary:** `cargo xtask dst-canary`
    (supporting `--target <all|kernel|file-store|app>`,
    `--seeds-per-window <1..=16>`, `--pass-budget-secs <30..=3600>`, and
    `--dry-run`) verifies the full continuous DST hunter loop end to end across
    kernel (`kernel_commands`), file store (`durable_worlds`), and application
    (`app_crash_and_resume`) tracks. For each target, it creates a disposable
    Git worktree and temporary branch with a defect reachable only at the
    chosen Window 2 seed, runs `sym watch --continuous`, asserts Window 1
    passes and Window 2 logs a `DstSeed` `ReproWitness` with a persisted
    SHA-256 artifact, executes the logged replay command inside the disposable
    worktree to verify identical `DST-FAILURE` reproduction, asserts
    `sym babl-f report --json` surfaces the finding in both `clusters` and
    `orthogonal_challenges`, and removes the disposable worktree, scratch
    directory, and temporary branch unconditionally on exit. It remains
    strictly opt-in and is excluded from `cargo xtask ci`.
- **CI pinning, fail-fast, and timing telemetry:** GitHub Actions installs
    pinned `cargo-nextest@0.9.155` and runs with `NEXTEST_PROFILE=ci`
    (`fail-fast = true` and `[profile.ci.junit]` in `.config/nextest.toml` and
    `xtask/.config/nextest.toml`). When `SYMBIOTE_CI_TELEMETRY_DIR` is set,
    `cargo xtask ci`, `coverage`, and `deny` export a versioned
    `ci-step-timings.json` (`format_version: 1`) alongside archived nextest
    JUnit XML and coverage JSON summaries, packaged atomically into a
    Zstd-compressed `.tar.zst` bundle uploaded with `if: always()`,
    `compression-level: 0`, and short staging retention (`retention-days: 7`).
    All five build and gate
    jobs (`merge-conflict`, `preflight`, `ci`, `deny`, `coverage`) run strictly
    read-only (`permissions: { contents: read }`). Dedicated post-failure
    watcher jobs (`fail-fast-ci`, `fail-fast-deny`, `fail-fast-coverage`) run
    only after a gate job has finalized with `failure`, check out trusted
    `main` with no Cargo or GitHub Actions cache restoration, bound `xtask`
    compilation with `timeout -k 10 180` and fallback cancellation with
    `timeout -k 10 30`, and invoke `cargo xtask ci-fail-fast` with a 30-second
    per-command timeout (`GateKind::FailFastHelper`). Layer 3 runs first under
    a 120-second aggregate wall-clock deadline (`LAYER3_AGGREGATE_BUDGET_MS` =
    `120_000` ms) with millisecond clamping (`clamped_layer3_call_timeout_ms`
    and sub-millisecond upward rounding) so every Layer 3 GitHub API call is
    bounded to the minimum of 30 seconds and the remaining Layer 3 budget
    without overrunning the deadline. Layer 3 sweeps all six active workflow run
    statuses in forward lifecycle order (`requested`, `pending`, `waiting`,
    `action_required`, `queued`, `in_progress`) plus a `[queued, in_progress]`
    reconciliation pass before issuing compare or cancel calls, flags any
    `total_count` truncation explicitly, and cancels active dependent runs
    whose head commit has the failed SHA as an ancestor (failing closed on
    unknown ancestry or API errors so unrelated PRs are preserved). Layer 2
    runs last so cancelling the current workflow run never terminates Layer 3
    early, paginating sibling jobs with `total_count` verification, excluding
    `FailFastHelperCheck` watchers from active gate counts, and cancelling the
    current workflow run when any non-helper gate job remains active or the
    jobs probe is truncated or unavailable. When live Layer 2 self-cancellation
    did not fail (including dry-run and clean `SkipNoActiveSiblings` runs) and
    partial Layer 3 or Layer 2 `/jobs`-probe errors were recorded,
    `ci-fail-fast` exits with status `2` so the watcher script does not
    override `SkipNoActiveSiblings` with a fallback `gh run cancel`. Both
    `pr merge` and `try-reparent` ignore `FailFastHelperCheck` checks without
    counting them as passing verification gates. Before pushing, `pr merge`
    also verifies zero unresolved GitHub review threads via paginated GraphQL
    queries driven by the Verus-verified `ReviewThreadPaginationState` reducer
    (failing closed on API errors, cursor loops, count mismatches, contradictory
    continuation, page cap, or any unresolved thread) and requires its sealed
    `ZeroUnresolvedReviewThreads` witness inside `verify_remote_refs_before_push`.
    Because Git's push protocol cannot atomically lease GitHub review-thread
    state, a brief post-GraphQL-read TOCTOU window remains locally and is closed
    server-side by the repository's branch ruleset conversation-resolution check.
    Similarly, `pr create` and `pr edit` discover the repository via
    `gh repo view --json nameWithOwner,url`, require its canonical URL host to
    be `https://github.com/<owner>/<repo>` matching the verified local remote,
    pin every subsequent `gh pr` read and write to
    `--repo github.com/<owner>/<repo>`, and audit full `commit-msg --candidate`
    against strictly UTF-8-decoded `<head>:plan.yaml` (and optional
    `<head>:docs/plan-archive.yaml`) on the fetched remote base and head
    commits before calling GitHub. Because GitHub's `gh pr create` and
    `gh pr edit` APIs accept no `expected_head_oid` precondition, a concurrent
    push after local admission bypasses local candidate admission until the
    next `pr edit` or manual `commit-msg --candidate` check. Linux CI still
    enforces `preflight` hygiene (`[WIP]` and `fixup!` rejection), archive-mode
    `commit-msg`, and all required checks on the exact pushed SHA, and
    `pr merge` verifies exact-SHA CI, ancestry, topology, and review-thread
    resolution before pushing to `main`.
    If the head of a pull request
    is a merge commit, `pr merge` requires that its feature head passed each
    check that the branch rules require, or at least one verification gate if
    they require none. It refuses a commit below the head with a failed,
    cancelled or unfinished run, and allows one without any run. A skipped
    `Merge Conflict Gate` is allowed there, since `workflow_dispatch` always
    skips it. On the head itself, `pr merge` accepts it only when a co-occurring
    `COMPLETED/SUCCESS` `CheckRun` of the same name is present (never satisfied
    by a legacy `StatusContext`), while `try-reparent` paginates branch-rules,
    workflow-runs, and check-runs (requiring nonzero unique IDs and complete
    `total_count` coverage), orders verified `workflow_dispatch` runs by
    `(run_number, run_attempt)`, ignores `Merge Conflict Gate` `SKIPPED` only
    inside the verified latest dispatch suite, ignores checks from superseded
    dispatch suites, and via Verus-proved `classify_check_evidence` and
    `summarize_attempt_verdict` requires the latest `workflow_dispatch` attempt
    to complete with `success` plus complete passing required checks (or at
    least one passing verification gate when branch rules declare zero required
    checks) before reporting `Passed` (unrelated suites never pass without a
    dispatch, and `--collapse` refreshes hosted CI again after Stage 3 RTI
    before promotion). All CI jobs that check a pull request check
    out its head commit, not the merge that GitHub makes of it and its base. Every
    job has a time limit.

## 5. Clean-Room Specification Rebuild Recipe

Run this bounded drill periodically on mid-tier (`Tier 2`–`Tier 4`) and
outer-tier (`Tier 5`) crates when specs or downstream boundaries evolve. Never
apply rebuild drills to churn Verus-verified Tier 0/1 slow foundations.

1. **Export an isolated history-free archive:** Use `git archive <REV>` into a
    throwaway `/tmp` directory (no `.git` metadata), then delete the target
    crate's `src/`, `tests/unit/`, and `tests/property/` directories while
    keeping `Cargo.toml`, `spec/`, `docs/`, and `tests/integration/`.
1. **Run Phase A with a fresh clean-room worker:** Restrict the worker strictly
    to the `/tmp` directory and an isolated `CARGO_TARGET_DIR`. Allow reading
    only `spec/features/*.feature`, `spec/GLOSSARY.md`, `docs/`, target
    `Cargo.toml`, `tests/integration/`, and upstream dependency public APIs.
    Rebuild `src/` until all black-box integration tests pass across default
    and `--no-default-features`, logging every undocumented constant, type,
    error variant, ordering rule, or wire contract.
1. **Run Phase B downstream consumer parity:** Compile and run downstream
    workspace crates against the Phase A build to expose public APIs, feature
    gates, and behavioral invariants missing from both the feature specs and
    the black-box integration suite.
1. **Audit white-box coupling and close gaps in lockstep:** Compare against
    private imports in `tests/unit/`, delete the throwaway `/tmp` directory
    immediately, record every unresolved spec, glossary, or test-boundary gap
    in `plan.yaml` via `dag-chart` (and emit typed signal events via the
    telemetry log when applicable), and close the spec, glossary, and black-box
    integration test gaps while preserving direct public-function RTI
    unit/property/mutation tests.

## 6. Content-Addressed Artifact Integrity Threat Model

`ArtifactDigest` separates non-adversarial legacy integrity checks from
cryptographic collision-resistant integrity checks across `symbiote-kernel` and
`symbiote-runtime`:

- **Legacy non-adversarial integrity (`DigestAlgorithm::Fnv1a128`):**
    - Accepts legacy unlabeled `<32-lowercase-hex>` digests and explicitly
        labeled `fnv1a128:<32-lowercase-hex>` digests.
    - Detects accidental disk corruption, truncation, and random bit-flips in
        trusted local storage and preserves full read compatibility for
        historical `FormatVersion` `0`, `1`, and `2` fixtures.
    - **Not collision-resistant:** FNV-1a-128 is non-cryptographic and MUST NOT
        be relied on to prevent chosen-prefix or second-preimage collisions when
        an adversary controls artifact input bytes (such as untrusted plan text
        or external provider outputs).
- **Cryptographic collision-resistant integrity (`DigestAlgorithm::Sha256`):**
    - Emits explicitly labeled `sha256:<64-lowercase-hex>` digests computed by
        a pure-Rust, `#![forbid(unsafe_code)]`, zero-dependency FIPS 180-4
        SHA-256 implementation in `crates/symbiote-kernel/src/sha256.rs`
        validated against NIST FIPS 180-4 golden vectors (see Section 3 for the
        build-vs-depend ownership rationale and `Revisit when:` trigger versus
        external crates such as `sha2`).
    - Provides 256-bit collision resistance and second-preimage resistance for
        content-addressed prompt artifacts, standing instructions, and
        `ProducerDescriptor` payloads incorporating untrusted plan text or
        external provider outputs.
    - `ArtifactDigest::verify_bytes` dispatches explicitly on the closed
        `DigestAlgorithm` enum and compares SHA-256 hex digests in constant
        time.
- **Fail-closed algorithm and `FormatVersion` discrimination:**
    - `ArtifactDigest::try_new` is Verus-verified to accept only the closed
        grammar (`<32-hex>`, `fnv1a128:<32-hex>`, or `sha256:<64-hex>`). Unknown
        algorithm prefixes (such as `md5:`, `sha1:`, `blake2:`, `blake3:`, or
        uppercase prefixes), bare 64-hex strings without `sha256:`, wrong
        lengths, and non-lowercase-hex bytes fail closed with
        `ArtifactDigestError`.
    - `ProducerDescriptor` enforces Verus-verified
        `format_version_allows_labeled_digest`: legacy `FormatVersion` `0` and
        `1` payloads accept only unlabeled legacy FNV-1a-128 digests,
        `FormatVersion::V2` (`2`) and `FormatVersion::CURRENT` (`3`) accept
        both legacy unlabeled FNV-1a-128 and algorithm-labeled
        `fnv1a128:`/`sha256:` digests, and any `format_version > 3` fails
        closed with `UnsupportedFormatVersion`.
    - `event_log.jsonl` and `contexts.jsonl` enforce Verus-verified
        `FormatVersion::requires_line_digest` and
        `check_line_digest_requirement`: `FormatVersion::CURRENT` (`3`) records
        emit and verify a trailing hash-chained cryptographic SHA-256
        `line_digest` (`,"line_digest":"sha256:<64-hex>"}`) computed over
        `<prev_chain_tip_hex>\n<raw_prefix_bytes>` (starting from the 64-zero
        genesis tip) before JSON payload deserialization. Chaining catches
        single-bit tampering, dropped non-final lines, swapped/reordered lines,
        and duplicated lines while keeping clean crash prefixes and torn
        trailing lines valid. Legacy `FormatVersion` `0..=2` records remain
        readable without `line_digest`, advance the rolling chain tip over
        their raw line bytes, and propagate `LogDigestStatus::LegacyUnchecked`
        to `sym status`.
- **Portable on-disk storage bijection:**
    - `FileArtifactStore` maps validated wire digests to cross-platform
        filenames via `ArtifactDigest::storage_file_name` (`<32-hex>`,
        `fnv1a128_<32-hex>`, `sha256_<64-hex>`), avoiding `:` filename hazards
        and `-` delimiter collisions in temporary artifact files.
- **Explicit non-goals:**
    - Content-addressed digests provide payload integrity and (under `Sha256`)
        collision resistance only. They do not provide confidentiality
        (artifacts are stored plaintext on disk) or cryptographic sender
        authentication (no asymmetric signatures or keyed MACs).
