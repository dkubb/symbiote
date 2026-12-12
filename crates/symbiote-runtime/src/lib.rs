//! Steppable `Runtime` `Coordinator` and injectable effect traits for Symbiote.
//!
//! This Tier 2 crate defines Verus-verified runtime domain types, five
//! injectable Sans-I/O effect traits (`EventLogStore`, `ArtifactStore`,
//! `PatternCatalog`, `WorkerPort`, and `RuntimeEnv`), and a deterministic
//! steppable `Coordinator` with zero Tokio, network, or filesystem I/O.

#![forbid(unsafe_code)]

mod domain;
mod event_store;

pub use crate::domain::{
    ArtifactDigest, ArtifactDigestError, ArtifactStatus, TickKind, fnv1a_128_hex,
};
pub use crate::event_store::{EventLogSnapshot, EventLogStore, InMemoryEventLogStore, StoreError};
