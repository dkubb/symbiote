//! Deterministic Simulation Testing world for Symbiote.
//!
//! This Tier 4 crate provides a pure, zero-unsafe `SplitMix64` random generator,
//! bounded fault-injection profiles, a seeded `WorkerPort` simulator, a
//! step-level and replay-confluence invariant oracle, and multi-seed chaos
//! scenarios over the production `Coordinator`.

#![forbid(unsafe_code)]
#![deny(clippy::wildcard_enum_match_arm)]

#[cfg(test)]
extern crate self as symbiote_sim;

/// Construct a single-item `Context<String>` from a compile-time-verified
/// `&'static str` literal without introducing runtime failure branches.
macro_rules! sim_context {
    ($lit:literal) => {{
        const BOUNDED: symbiote_context::BoundedStaticStr = {
            assert!($lit.len() <= symbiote_context::MAX_CONTEXT_TOTAL_BYTES);
            match symbiote_context::BoundedStaticStr::try_new($lit) {
                Some(value) => value,
                None => symbiote_context::BoundedStaticStr::empty(),
            }
        };
        symbiote_context::Context::from_static_str(BOUNDED)
    }};
}

#[cfg(feature = "adapters")]
mod adapter_chaos;
mod babl_telemetry;
mod boundary_chaos;
#[cfg(feature = "adapters")]
mod concurrent_adapter_chaos;
mod deep_hierarchy;
#[cfg(feature = "adapters")]
mod env_policy_chaos;
mod fault;
#[cfg(feature = "file-store")]
mod file_store_chaos;
mod generator;
mod guarded_branching;
#[cfg(test)]
#[cfg(feature = "adapters")]
#[path = "../tests/unit/guidance.rs"]
mod guidance;
mod multi_session_chaos;
mod nested_terminal_chaos;
mod oracle;
mod plan_atlas_tracks;
mod plan_chaos;
mod plan_gate_loop_chaos;
mod ports;
#[cfg(all(feature = "file-store", unix))]
mod power_loss;
#[cfg(feature = "adapters")]
mod process_control_chaos;
mod process_group_probe;
mod rng;
mod runtime_edge_tracks;
mod scenario;
mod scheduler_stress;
mod seed_window;
mod store;
mod sweep;
mod tier0_models;
mod worker;

#[cfg(feature = "adapters")]
pub use crate::adapter_chaos::{
    ADAPTER_SPLICE_PATTERN, AdapterChaosReport, ArtifactChaosReport, CAP_ADAPTER_PLAN,
    CAP_ADAPTER_SHIP, CAP_ADAPTER_SIDE_1, CAP_ADAPTER_SIDE_2, CAP_ADAPTER_SIDE_3,
    CAP_ADAPTER_SPLICE, CAP_ADAPTER_VERIFY, EXPECTED_ADAPTER_CONTEXT, build_adapter_chaos_catalog,
    build_adapter_chaos_workflow, run_artifact_store_chaos, run_cli_adapter_chaos,
    run_llm_adapter_chaos,
};

#[cfg(feature = "adapters")]
pub use crate::concurrent_adapter_chaos::{
    CAP_CONC_FORK, CAP_CONC_JOIN, CAP_CONC_SIDE_1, CAP_CONC_SIDE_2, CAP_CONC_SIDE_3,
    CAP_CONC_WORK_A, CAP_CONC_WORK_B, CAP_CONC_WORK_C, ConcurrentAdapterChaosReport,
    EXPECTED_CONCURRENT_CONTEXT, build_concurrent_adapter_workflow,
    run_concurrent_cli_adapter_chaos, run_concurrent_llm_adapter_chaos,
};

#[cfg(feature = "adapters")]
pub use crate::babl_telemetry::{BablRunnerSimReport, run_babl_runner_orchestration_scenario};
pub use crate::babl_telemetry::{
    BablSignalStoreFaultReport, BablTelemetrySimReport, SimSignalLogFaultConfig, SimSignalLogStore,
    run_babl_signal_store_fault_scenario, run_babl_telemetry_observation_scenario,
};
pub use crate::boundary_chaos::{
    BoundaryCompositeOverflowScenario, BoundaryContextJoinScenario,
    BoundaryLoopAndRetryChaosScenario, BoundarySpliceRaceScenario, CAP_BND_CTX_ATOM_JOIN,
    CAP_BND_CTX_COMP_MAIN, CAP_BND_CTX_COMP_OVERFLOW_SIDE, CAP_BND_CTX_FILL_A, CAP_BND_CTX_FILL_B,
    CAP_BND_CTX_FILL_C, CAP_BND_CTX_FILL_D, CAP_BND_CTX_SPLIT, CAP_BND_LOOP_AGAIN,
    CAP_BND_LOOP_CANCEL_VICTIM, CAP_BND_LOOP_CHAIN, CAP_BND_LOOP_CHILD_MAIN,
    CAP_BND_LOOP_CHILD_SIDE, CAP_BND_LOOP_CHILD_SPLICE, CAP_BND_LOOP_DONE, CAP_BND_LOOP_INIT,
    CAP_BND_OVF_L1_FORK, CAP_BND_OVF_L1_SPLICE_CHECK, CAP_BND_OVF_L1_SPLICER,
    CAP_BND_OVF_REJECTED_CHILD, CAP_BND_OVF_ROOT_FINISH, CAP_BND_OVF_ROOT_SPLICE,
    CAP_BND_SPLICE_BIG_STEP, CAP_BND_SPLICE_PAD, CAP_BND_SPLICE_RACE_A, CAP_BND_SPLICE_RACE_B,
    CAP_BND_SPLICE_SMALL_C, CAP_BND_SPLICE_SMALL_STEP, CAP_BND_SPLICE_START, CAP_BND_SPLICE_WAIT_1,
    CAP_BND_SPLICE_WAIT_2, CompositeOverflowReport, ContextJoinBoundaryReport,
    EXPECTED_COMPOSITE_OVERFLOW_CONTEXT, LoopRetryChaosReport, SpliceCeilingKind, SpliceRaceReport,
    TAG_BND_LOOP_AGAIN, TAG_BND_LOOP_DONE, run_boundary_composite_overflow_scenario,
    run_boundary_context_join_scenario, run_boundary_loop_retry_scenario,
    run_boundary_splice_race_scenario,
};
pub use crate::deep_hierarchy::{
    CAP_DEEP_AUDIT, CAP_DEEP_BRANCH_A, CAP_DEEP_BRANCH_B, CAP_DEEP_COLLECT_A, CAP_DEEP_COLLECT_B,
    CAP_DEEP_JOIN, CAP_DEEP_SPLIT, CAP_L1_FINISH, CAP_L1_START, CAP_L2_JOIN, CAP_L2_LEFT,
    CAP_L2_RIGHT, CAP_L2_SPLICE_CHECK, CAP_L2_START, DEEP_CHILD_SPLICE_PATTERN,
    DeepHierarchyScenario, EXPECTED_DEEP_HIERARCHY_CONTEXT, TAG_DEEP_BRANCH_A, TAG_DEEP_BRANCH_B,
    run_deep_hierarchy_scenario,
};
#[cfg(feature = "adapters")]
pub use crate::env_policy_chaos::{
    EnvPolicyChaosReport, RealChildEnvReport, run_env_policy_chaos, verify_child_env_with_runner,
};
pub use crate::fault::{FaultProfile, Percent, PercentError};
#[cfg(any(test, feature = "proptest"))]
pub use crate::fault::{arb_fault_profile_bimodal, arb_percent_bimodal};
#[cfg(feature = "file-store")]
pub use crate::file_store_chaos::{
    DurableArtifactHostileFsReport, FileStoreChaosReport,
    run_durable_artifact_and_hostile_fs_track, run_file_store_chaos,
};
#[cfg(all(feature = "file-store", unix))]
pub use crate::file_store_chaos::{PowerLossChaosReport, run_power_loss_chaos_track};
pub use crate::generator::{
    GEN_CAPACITIES, GEN_DIRECT_EXIT_PATTERN, GEN_TERMINAL_SPLICE_PATTERN, GeneratedChaosReport,
    GeneratedWorld, compose_serial, generate_world, generate_world_with_seeds,
    run_generated_workflow_chaos, run_generated_workflow_chaos_with_seeds,
};
#[cfg(any(test, feature = "proptest"))]
pub use crate::generator::{arb_capacity, arb_generated_world, arb_ranker_kind, arb_workflow_net};
pub use crate::guarded_branching::{
    BranchSelection, CAP_GUARD_DEP_WORK, CAP_GUARD_ENTRY, CAP_GUARD_MERGE, CAP_GUARD_PATH_ALPHA,
    CAP_GUARD_PATH_BETA, CAP_GUARD_PATH_GAMMA, CAP_GUARD_ROUTER, CAP_GUARD_SINK,
    EXPECTED_GUARDED_CONTEXT, GuardedBranchReport, GuardedBranchingScenario, GuardedOutcome,
    TAG_CONTROL_ALLOW, TAG_CONTROL_DENY, TAG_PATH_ALPHA, TAG_PATH_BETA, TAG_PATH_GAMMA,
    TAG_PATH_UNMATCHED, run_guarded_branching_scenario,
};
pub use crate::multi_session_chaos::{
    CAP_MS_BRANCH_A, CAP_MS_BRANCH_B, CAP_MS_JOIN, CAP_MS_START, EXPECTED_SESSION_ONE_CONTEXT,
    EXPECTED_SESSION_TWO_CONTEXT, MULTI_SESSION_ONE, MULTI_SESSION_THREE, MULTI_SESSION_TWO,
    MultiSessionChaosReport, MultiSessionChaosScenario, run_multi_session_chaos_scenario,
};
pub use crate::nested_terminal_chaos::{
    CAP_NT_BAD_BRANCH_A, CAP_NT_BAD_BRANCH_B, CAP_NT_L1_FINISH, CAP_NT_L1_ISOLATED_SIDE,
    CAP_NT_L1_START, CAP_NT_L2_BAD_SPLICE, CAP_NT_L2_FORK, CAP_NT_L2_SIDE_SPLICE_CHECK,
    CAP_NT_L2_SIDE_STEP, CAP_NT_L2_SIDE_TERM, CAP_NT_L2_SPLICED_CHILD_TERM,
    CAP_NT_L2_TERM_SPLICE_CHECK, CAP_NT_ROOT_FINISH, CAP_NT_ROOT_SIDE, CAP_NT_ROOT_START,
    CAP_NT_TERM_COMP_SIDE, CAP_NT_TERM_COMP_SPLICE, CAP_NT_TERM_COMP_START, CAP_NT_TERM_INNER_FORK,
    CAP_NT_TERM_INNER_SIDE, CAP_NT_TERM_INNER_SPLICE, EXPECTED_NESTED_TERMINAL_CONTEXT,
    NestedTerminalChaosScenario, NestedTerminalReport, PATTERN_NT_L2_SIDE_SPLICE,
    run_nested_terminal_chaos_scenario,
};
#[cfg(all(feature = "adapters", unix))]
pub use crate::oracle::probe_process_group_alive;
pub use crate::oracle::{
    ConfluenceReport, EnospcProbeOutcome, FaultFiredCounts, FaultFiredFloor, InvariantOracle,
    OracleError, ProcessGroupProbeStatus, SimulatedCrash, StateFingerprint, check_cancel_lineage,
    check_disjoint_event_ids, check_exact_redacted_format, check_fingerprint_match,
    check_last_submission_ranked_prefix, check_min_faults_fired, check_no_partial_secret_echo,
    check_no_secret_echo, check_no_stranded_jobs, check_ranked_prefix,
    check_scoped_paths_not_created, check_session_context_invariants, check_splice_isolation,
    check_step_invariants, check_step_invariants_with_contexts, check_store_parity,
    check_worker_clean_on_completion, check_worker_ownership_on_completion,
    check_working_dir_contract, classify_process_group_probe_exit, collect_absent_relative_paths,
    is_enospc_store_error, panic_payload_text, run_until_simulated_crash, simulate_crash,
    verify_enospc_probe_outcome, verify_producer_provenance, verify_replay_confluence,
    verify_replay_confluence_with_contexts,
};
pub use crate::plan_atlas_tracks::{
    AtlasRoutingReport, PlanDagOracleReport, PlanGrammarReport,
    run_atlas_combinator_and_routing_track, run_plan_dag_context_oracle_track,
    run_plan_grammar_and_hostile_yaml_track,
};
pub use crate::plan_chaos::{
    PlanChaosReport, generate_random_task_graph, render_task_graph_yaml, run_plan_to_petri_chaos,
};
pub use crate::plan_gate_loop_chaos::{
    GateLoopObservedTrace, PlanGateLoopChaosReport, PlanGateLoopMode, PlanGateLoopOutcome,
    TaskGateScript, run_plan_gate_loop_chaos, run_plan_gate_loop_sweep, verify_gate_loop_oracle,
};
pub use crate::ports::{
    SimArtifactStore, SimClock, SimContextStoreSink, SimDrainWaitPort, SimEnv, SimRanker,
    SimSoftLimitObserver, SimTempIdPort,
};
#[cfg(feature = "adapters")]
pub use crate::ports::{
    SimCgroupV2Fs, SimChildScript, SimHttpTransport, SimManagedChild, SimOutputPlan,
    SimProcessControlPort, SimProcessRunner, SimSetsidBehavior, SimStdinPlan,
};
#[cfg(all(feature = "file-store", unix))]
pub use crate::power_loss::{
    DirOrder, PowerCrash, PowerDisk, PowerNode, PowerRecorder, is_sync_explained_error,
};
#[cfg(feature = "adapters")]
pub use crate::process_control_chaos::{
    CAP_PCTRL_FORK, CAP_PCTRL_JOIN, CAP_PCTRL_MAIN_A, CAP_PCTRL_MAIN_B, CAP_PCTRL_SIDE_INIT,
    CAP_PCTRL_SIDE_KILL, CAP_PCTRL_SIDE_PROBE, CAP_PCTRL_SIDE_TIMEOUT, ClockDeadlineContractReport,
    EXPECTED_PROCESS_CONTROL_CONTEXT, PortLifecycleChaosReport, ProcessControlChaosReport,
    SetsidContainmentReport, build_process_control_workflow,
    run_clock_deadline_and_stop_contract_track, run_port_lifecycle_and_orphan_drain_track,
    run_process_control_chaos, run_setsid_containment_chaos,
};
#[cfg(all(feature = "adapters", unix))]
pub use crate::process_group_probe::classify_probe_helper_error;
pub use crate::process_group_probe::{
    HOST_PS_DIALECT, MAX_PROBE_PGID, ProbePgid, ProbePgidError, PsDialect, PsMemberState,
    PsRowObservation, PsRowScanState, PsScanFailure, classify_linux_nlwp_member,
    classify_ps_process_group_probe, classify_ps_stat_bytes, classify_ps_stat_first_byte,
    is_valid_ps_stat_modifier_byte,
};
pub use crate::rng::{
    SeedDimension, SimRng, SimSeed, SimulationSeedTriple, normalize_failure_signature,
};
pub use crate::runtime_edge_tracks::{
    CoordinatorMisuseReport, OrderedReportsCancelTokenReport,
    run_coordinator_misuse_and_runtime_faults_track, run_ordered_reports_and_cancel_token_track,
};
#[cfg(feature = "adapters")]
pub use crate::runtime_edge_tracks::{ProviderJsonEdgeReport, run_provider_json_edge_track};
pub use crate::scenario::{
    CAP_AUDIT, CAP_CODE, CAP_DRAFT, CAP_INLINE_CHECK, CAP_INTEGRATE, CAP_PLAN, CAP_REMEDIATE,
    CAP_SHIP, CAP_TELEMETRY, CAP_TESTS, CAP_VERIFY, DemoScenario, EXPECTED_DEMO_CONTEXT,
    REMEDIATION_PATTERN_NAME, SimError, SimReport, run_concurrent_splice_overflow_chaos,
    run_hierarchical_splice_demo, run_hierarchical_splice_demo_with_seeds, run_seed_sweep,
};
pub use crate::scheduler_stress::{
    CAP_SCHED_B1, CAP_SCHED_B2, CAP_SCHED_B3, CAP_SCHED_B4, CAP_SCHED_JOIN, CAP_SCHED_START,
    DifferentialPolicyReport, EXPECTED_SCHEDULER_CONTEXT, PolicyRunReport, RankerKind,
    STRESS_CAPACITIES, SchedulerStressScenario, run_scheduler_stress_scenario,
};
pub use crate::seed_window::{
    DST_CONFLUENCE_TRIALS_ENV, DST_RECEIPT_DIR_ENV, DST_SEED_COUNT_ENV, DST_START_SEED_ENV,
    MAX_DST_CONFLUENCE_TRIALS, MAX_DST_SEED_COUNT, MAX_REPORTED_DST_FAILURES, RequestedSeedWindow,
    SeedWindowFailures, SeedWindowReceiptStatus, run_seed_window_track_with_env,
};
pub use crate::store::FaultyEventLogStore;
pub use crate::sweep::{
    ContinuousSweepMetrics, run_continuous_sweep, run_continuous_sweep_with_seeds,
};
pub use crate::tier0_models::{
    ContextModelReport, EventLogModelReport, KernelTargetedReport, PetriModelReport,
    SchedulerModelReport, run_kernel_targeted_fuzz, run_tier0_context_model,
    run_tier0_event_log_model, run_tier0_petri_model, run_tier0_scheduler_model,
    verify_graduated_tier0_cap_parity_witnesses,
};
pub use crate::worker::{CancelRaceMode, CapabilityBehavior, SimWorker};
