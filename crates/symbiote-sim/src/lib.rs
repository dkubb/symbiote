//! Deterministic Simulation Testing world for Symbiote.
//!
//! This Tier 3 crate provides a pure, zero-unsafe `SplitMix64` random generator,
//! bounded fault-injection profiles, a seeded `WorkerPort` simulator, a
//! step-level and replay-confluence invariant oracle, and multi-seed chaos
//! scenarios over the production `Coordinator`.

#![forbid(unsafe_code)]

#[cfg(feature = "adapters")]
mod adapter_chaos;
mod deep_hierarchy;
mod fault;
mod guarded_branching;
mod oracle;
mod rng;
mod scenario;
mod scheduler_stress;
mod store;
mod sweep;
mod worker;

#[cfg(feature = "adapters")]
pub use crate::adapter_chaos::{
    ADAPTER_SPLICE_PATTERN, AdapterChaosReport, ArtifactChaosReport, CAP_ADAPTER_PLAN,
    CAP_ADAPTER_SHIP, CAP_ADAPTER_SIDE_1, CAP_ADAPTER_SIDE_2, CAP_ADAPTER_SIDE_3,
    CAP_ADAPTER_SPLICE, CAP_ADAPTER_VERIFY, EXPECTED_ADAPTER_CONTEXT, build_adapter_chaos_catalog,
    build_adapter_chaos_workflow, run_artifact_store_chaos, run_cli_adapter_chaos,
    run_llm_adapter_chaos,
};

pub use crate::deep_hierarchy::{
    CAP_DEEP_AUDIT, CAP_DEEP_BRANCH_A, CAP_DEEP_BRANCH_B, CAP_DEEP_COLLECT_A, CAP_DEEP_COLLECT_B,
    CAP_DEEP_JOIN, CAP_DEEP_SPLIT, CAP_L1_FINISH, CAP_L1_START, CAP_L2_JOIN, CAP_L2_LEFT,
    CAP_L2_RIGHT, CAP_L2_SPLICE_CHECK, CAP_L2_START, DEEP_CHILD_SPLICE_PATTERN,
    DeepHierarchyScenario, EXPECTED_DEEP_HIERARCHY_CONTEXT, TAG_DEEP_BRANCH_A, TAG_DEEP_BRANCH_B,
    run_deep_hierarchy_scenario,
};
pub use crate::fault::{FaultProfile, Percent, PercentError};
pub use crate::guarded_branching::{
    BranchSelection, CAP_GUARD_DEP_WORK, CAP_GUARD_ENTRY, CAP_GUARD_MERGE, CAP_GUARD_PATH_ALPHA,
    CAP_GUARD_PATH_BETA, CAP_GUARD_PATH_GAMMA, CAP_GUARD_ROUTER, CAP_GUARD_SINK,
    EXPECTED_GUARDED_CONTEXT, GuardedBranchReport, GuardedBranchingScenario, GuardedOutcome,
    TAG_CONTROL_ALLOW, TAG_CONTROL_DENY, TAG_PATH_ALPHA, TAG_PATH_BETA, TAG_PATH_GAMMA,
    TAG_PATH_UNMATCHED, run_guarded_branching_scenario,
};
pub use crate::oracle::{
    ConfluenceReport, InvariantOracle, OracleError, StateFingerprint, check_disjoint_event_ids,
    check_fingerprint_match, check_step_invariants, check_store_parity, verify_replay_confluence,
};
pub use crate::rng::{SimRng, SimSeed};
pub use crate::scenario::{
    CAP_AUDIT, CAP_CODE, CAP_DRAFT, CAP_INLINE_CHECK, CAP_INTEGRATE, CAP_PLAN, CAP_REMEDIATE,
    CAP_SHIP, CAP_TELEMETRY, CAP_TESTS, CAP_VERIFY, DemoScenario, EXPECTED_DEMO_CONTEXT,
    REMEDIATION_PATTERN_NAME, SimError, SimReport, run_concurrent_splice_overflow_chaos,
    run_hierarchical_splice_demo, run_seed_sweep,
};
pub use crate::scheduler_stress::{
    CAP_SCHED_B1, CAP_SCHED_B2, CAP_SCHED_B3, CAP_SCHED_B4, CAP_SCHED_JOIN, CAP_SCHED_START,
    DifferentialPolicyReport, EXPECTED_SCHEDULER_CONTEXT, PolicyRunReport, RankerKind,
    STRESS_CAPACITIES, SchedulerStressScenario, run_scheduler_stress_scenario,
};
pub use crate::store::FaultyEventLogStore;
pub use crate::sweep::{ContinuousSweepMetrics, run_continuous_sweep};
pub use crate::worker::{CancelRaceMode, CapabilityBehavior, SimWorker};
