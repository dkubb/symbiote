//! Pure read-only capacity `Scheduler` over `ExecutionView`.
//!
//! This Tier 1c crate defines bounded `Scheduler` domain types, Verus-verified
//! admission bounds and tie-breaking proofs, deterministic `Ranker` policies,
//! and four-state `SessionDisposition` diagnosis without mutating kernel state.

#![forbid(unsafe_code)]

mod domain;

pub use crate::domain::{Capacity, DispositionKind};
