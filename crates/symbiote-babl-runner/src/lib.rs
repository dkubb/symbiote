//! Tier 3 Wave B/C orchestration runners for `sym watch`, pluggable cross-review
//! packs, `babl-f` claim promotion/ruling workflows, historical detector
//! backtesting, and operational telemetry recording.
//!
//! All external effects enter through injectable ports (`SignalLogStore`,
//! `ClockPort`, `ProcessRunner`, `TempIdPort`, `DrainWaitPort`) so Tier 4
//! `symbiote-sim` can directly simulate these orchestration layers while
//! Tier 5 `apps/symbiote` stays a thin CLI composition root.

#![forbid(unsafe_code)]

pub mod babl_f;
pub mod backtest;
pub mod error;
pub mod review;
pub mod telemetry;
pub mod types;
pub mod watch;

pub use crate::babl_f::{
    BABLF_BACKTEST_PRODUCER_ID, BABLF_CROSS_REVIEW_IMPORT_PRODUCER_ID,
    BABLF_HUMAN_RULING_PRODUCER_ID, BABLF_PROPOSAL_PRODUCER_ID, BABLF_SIGNAL_FORMAT_VERSION,
    BablFAlignmentList, BablFChallengeList, BablFCommand, BablFCompactionList, BablFDecideOptions,
    BablFDecideOutput, BablFOutput, BablFPreferenceCounts, BablFProposeOptions, BablFProposeOutput,
    BablFRecordMode, BablFReportOptions, BablFReportOutput, BablFSubcommand, BablFTradeOffInput,
    decode_babl_f_signal_log_str, execute_babl_f_decide, execute_babl_f_decide_with_store,
    execute_babl_f_propose, execute_babl_f_propose_with_store, execute_babl_f_report,
    execute_babl_f_report_with_store, execute_babl_f_with_ports,
    execute_babl_f_with_ports_and_interrupt, load_babl_f_signal_log_file,
    parse_babl_f_preferences_markdown, parse_event_id_arg, parse_human_verdict_arg,
};
pub use crate::backtest::{
    BACKTEST_RULE_ID_SLUG_MAX_LEN, BACKTEST_RULE_STAGE_PREFIX, BACKTEST_SCRATCH_ROOT_DIR_NAME,
    BACKTEST_SHORT_DIGEST_HEX_LEN, BACKTEST_TARGET_PREFIX, BACKTEST_WORKTREE_PREFIX,
    BURNDOWN_TASK_ID_SLUG_MAX_LEN, BablFBacktestOptions, BablFBacktestOutput, BacktestEvaluation,
    BurndownReport, CandidateRuleFileRequirement, ClassifiedDetectorRun,
    DEFAULT_BACKTEST_PLAN_FILE, DEFAULT_BACKTEST_REPO, DEFAULT_BACKTEST_TIMEOUT_SECS,
    DetectorRunOutcome, DraftBranchCommitAction, DraftBranchName, DraftBranchRefAvailability,
    RatifiedCandidateCheck, ResolvedCandidateContent, RuleFileResolution, RuleFileTargetValidity,
    StagedRuleFile, ast_grep_rule_yaml_has_fix, autofix_tool_fits_detector,
    candidate_rule_file_requirement, candidate_short_digest_hex, classify_detector_outcome,
    classify_detector_run, classify_draft_branch_ref_check, classify_rule_file_target,
    decide_backtest_evaluation, decide_draft_branch_commit, decide_rule_file_resolution,
    default_autofix_tool_for, derive_burndown_task_id, derive_default_rule_id_with_content,
    derive_default_rule_id_with_prefix, execute_babl_f_backtest_with_ports,
    measure_candidate_spec_footprint, measure_candidate_spec_footprint_from_bytes,
    parse_autofix_tool_kind_arg, parse_burndown_mode_arg, parse_candidate_detector_kind_arg,
    prepare_staged_rule_file, prepare_staged_rule_file_with_io, read_candidate_rule_file_bytes,
    resolve_autofix_tool, resolve_candidate_content, resolve_draft_autofix_tool,
    verify_ratified_rule_candidate,
};
pub use crate::error::RunnerError;
pub use crate::review::{
    ActiveStratumContext, BoundedAffectedCrates, BoundedLinkedTags, CappedCount,
    CrossReviewProfile, CrossReviewReviewer, DEFAULT_PREFERENCES_REL_PATH, DetectorTier,
    ExitSemantics, FindingDisposition, GitRefSpec, GitRefSpecShapeError, HardConstraint,
    LoadedRubric, LocalPreference, MAX_AUTHORITY_ORDER_ENTRIES, MAX_PACK_DETECTORS,
    MAX_PACK_HARD_CONSTRAINTS, MAX_PACK_MANIFEST_BYTES, MAX_PACK_REVIEWERS, MAX_PACK_RUBRIC_FILES,
    MAX_PREFERENCES_BYTES, MAX_RUBRIC_FILE_BYTES, PACK_MANIFEST_FILE_NAME, PackDetector, PackId,
    PackManifest, PackManifestPath, PackSchemaVersion, PackValidationError, PackVersion,
    PackVersionShape, PackVersionShapeError, PatchFileParity, PinnedRange, PreferencesPath,
    ReviewIsolation, ReviewMode, ReviewOptions, ReviewSummary, RevisionRange, RevisionRangeError,
    RubricFileRef, SafeGitRefSpec, StratumRubric, append_signals_jsonl, execute_review_with_runner,
    execute_review_with_runner_and_default_preferences, execute_review_with_runner_and_interrupt,
    load_active_stratum_rubrics, parse_pack_manifest, parse_preferences_markdown,
    record_review_signals_to_store, resolve_pack_paths, resolve_pinned_range,
};
pub use crate::telemetry::{
    ActiveBreachDecision, CompletionBreachDecision, CostBudgetMicros, DEFAULT_MAX_COST_MICROS,
    DEFAULT_MAX_DEFERRED_SIGNALS, DEFAULT_MAX_LATENCY_MS, DEFAULT_MAX_TOTAL_TOKENS,
    DEFAULT_MAX_TRACKED_BREACH_JOBS, DeferredSignalLimit, JobTelemetrySample, LatencyBudgetMs,
    LazySignalStoreOpener, OperationalSignalKind, RunPlanTelemetryEmitter,
    SignalLogOpenFailureKind, SignalSinkMode, TelemetryBudget, TokenBudgetLimit,
    TrackedBreachCapacity, build_operational_signal_event, classify_open_failure,
    decide_active_breach, decide_completion_breach, is_provider_parse_rejection,
    operational_signal_stratum, operational_signal_subgraph, operational_signal_subgraph_spec,
    operational_signal_target_layer, persist_soft_limit_crossings_with_store,
    sanitize_signal_summary, write_soft_limit_warnings, write_unsaved_signals_warning,
};
pub use crate::types::{
    ExclusiveFileGuard, LockedAppendOps, LockedAppendOutcome, LockedAppendResult,
    LockedAppendSettlement, LockedTailRepairOps, OutputFormat, PlanPath, PollIntervalMs, SeedCount,
    append_locked_file, append_locked_file_with_io, committed_jsonl_prefix_len,
    committed_jsonl_prefix_utf8, load_and_repair_locked_jsonl, lock_exclusive_file,
    lock_signal_log_file, map_signal_log_lock_error, read_and_repair_locked_jsonl,
    read_and_repair_locked_jsonl_with_io, read_locked_jsonl_prefix, write_locked_bytes,
};
pub use crate::watch::{
    CommonGitDir, DEFAULT_GIT_DISCOVERY_TIMEOUT_SECS, DEFAULT_WATCH_DST_SEEDS,
    DEFAULT_WATCH_MAX_PASSES, DEFAULT_WATCH_PASS_BUDGET_SECS, DEFAULT_WATCH_POLL_MS,
    DEFAULT_WATCH_REF, DEFAULT_WATCH_REPO, DstCovReading, DstCovReadingError, DstFailureOverflow,
    DstFailureScope, DstFailureWitness, DstFinishedWindowReceipt, GitRefName,
    LockedWatchScratchDir, MAX_CONSECUTIVE_HARNESS_FAILURES, MAX_PARSED_DST_FAILURES,
    MAX_SEED_CURSOR, MAX_SIGNAL_SUMMARY_BYTES, MAX_WATCH_CYCLES, MAX_WATCH_PASS_BUDGET_SECS,
    MAX_WATCH_PASS_OUTPUT_BYTES, MAX_WATCH_PASSES, MAX_WATCH_PROBE_CADENCE,
    MAX_WATCH_WINDOW_BUDGET_MS, ParsedDstFailures, RoundRobinSelection, SafeGitRef,
    SafeGitRefError, SeedWindow, SeedWindowError, SignalLogPath, SignalLogRecord,
    WATCH_ARTIFACTS_DIR_NAME, WATCH_DST_FAILURE_TAG, WATCH_PRODUCER_ID,
    WATCH_SCRATCH_LOCK_FILE_NAME, WATCH_SCRATCH_ROOT_DIR_NAME, WATCH_SIGNAL_LOG_DIR_NAME,
    WATCH_SIGNAL_LOG_FILE_NAME, WATCH_TARGET_PREFIX, WATCH_WORKTREE_PREFIX, WatchBuildCacheAction,
    WatchCycleLimit, WatchDstSweepScope, WatchExplorationMode, WatchExplorationSummary,
    WatchLogFormatVersion, WatchMaxCycles, WatchMaxPasses, WatchOptions, WatchPassBudgetSecs,
    WatchPassKind, WatchPassOutcome, WatchPassRecord, WatchProbeCadence, WatchRepoPath,
    WatchReport, WatchScratchDir, WatchSignalLogDecodeError, WatchStopReason, WatchWindowBudgetMs,
    allows_harness_retry, bounded_output_split_budgets, default_scratch_dir_under,
    default_signal_log_path, default_watch_scratch_dir, execute_watch_dyn,
    execute_watch_with_ports, format_bounded_pass_output, has_dst_finished_window_receipt,
    load_signal_log, map_watch_scratch_lock_error, next_harness_failure_streak,
    parse_and_replay_signal_log, parse_dst_cov_reading, parse_dst_failure_line,
    parse_dst_failure_records, parse_dst_failure_witnesses, parse_dst_failures,
    parse_dst_finished_window_receipt_line, parse_surviving_mutant_witness,
    plan_build_cache_action, plan_round_robin_selection, repair_and_load_signal_log,
    resolve_common_git_dir, resolve_default_signal_log_path, resolve_signal_log_path,
    scratch_dir_key, seed_window_for_pass_signal, watch_artifacts_dir,
};
