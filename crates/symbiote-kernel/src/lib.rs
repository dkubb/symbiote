//! Lowered Petri execution authority and replayable state kernel for Symbiote.
//!
//! This Tier 1b crate defines bounded domain identifiers, closed lifecycle sets,
//! sealed retry safety evidence, Verus-verified transition laws, witnessed
//! command admission, and replay-derived execution views.

#![forbid(unsafe_code)]

mod domain;

pub use crate::domain::{
    CapabilityId, FailureKind, INITIAL_REVISION_ID, JobId, JobPhase, KernelToken, ROOT_SCOPE_ID,
    RetrySafetyEvidence, RetrySafetyKind, RevisionId, ScopeInstanceId, SessionId,
};
