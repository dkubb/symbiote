//! Deterministic Simulation Testing world for Symbiote.
//!
//! This Tier 3 crate provides a pure, zero-unsafe `SplitMix64` random generator,
//! bounded fault-injection profiles, a seeded `WorkerPort` simulator, a
//! step-level and replay-confluence invariant oracle, and multi-seed chaos
//! scenarios over the production `Coordinator`.

#![forbid(unsafe_code)]

mod fault;
mod oracle;
mod rng;
mod scenario;
mod worker;

pub use crate::fault::{FaultProfile, Percent, PercentError};
pub use crate::oracle::{
    ConfluenceReport, InvariantOracle, OracleError, StateFingerprint, check_disjoint_event_ids,
    check_fingerprint_match, check_step_invariants, verify_replay_confluence,
};
pub use crate::rng::{SimRng, SimSeed};
pub use crate::scenario::{
    CAP_AUDIT, CAP_CODE, CAP_DRAFT, CAP_INLINE_CHECK, CAP_INTEGRATE, CAP_PLAN, CAP_REMEDIATE,
    CAP_SHIP, CAP_TELEMETRY, CAP_TESTS, CAP_VERIFY, DemoScenario, EXPECTED_DEMO_CONTEXT,
    REMEDIATION_PATTERN_NAME, SimError, SimReport, run_hierarchical_splice_demo, run_seed_sweep,
};
pub use crate::worker::{CancelRaceMode, CapabilityBehavior, SimWorker};
