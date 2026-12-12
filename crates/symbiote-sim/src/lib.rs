//! Deterministic Simulation Testing world for Symbiote.
//!
//! This Tier 3 crate provides a pure, zero-unsafe `SplitMix64` random generator,
//! bounded fault-injection profiles, a seeded `WorkerPort` simulator, a
//! step-level and replay-confluence invariant oracle, and multi-seed chaos
//! scenarios over the production `Coordinator`.

#![forbid(unsafe_code)]

mod fault;
mod rng;

pub use crate::fault::{FaultProfile, Percent, PercentError};
pub use crate::rng::{SimRng, SimSeed};
