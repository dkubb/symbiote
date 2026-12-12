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
mod worker;

pub use crate::fault::{FaultProfile, Percent, PercentError};
pub use crate::oracle::{
    ConfluenceReport, InvariantOracle, OracleError, StateFingerprint, check_disjoint_event_ids,
    check_fingerprint_match, check_step_invariants, verify_replay_confluence,
};
pub use crate::rng::{SimRng, SimSeed};
pub use crate::worker::{CancelRaceMode, CapabilityBehavior, SimWorker};
