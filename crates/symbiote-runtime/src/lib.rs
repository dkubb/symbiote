//! Steppable `Runtime` `Coordinator` and injectable effect traits for Symbiote.
//!
//! This Tier 2 crate defines Verus-verified runtime domain types, five
//! injectable Sans-I/O effect traits (`EventLogStore`, `ArtifactStore`,
//! `PatternCatalog`, `WorkerPort`, and `RuntimeEnv`), a deterministic
//! steppable `Coordinator` with zero Tokio, network, or filesystem I/O, and
//! optional `serde`-gated durable on-disk persistence stores.

#![forbid(unsafe_code)]

mod artifact_store;
mod coordinator;
mod domain;
mod env;
mod event_store;
#[cfg(feature = "serde")]
mod file_store;
mod worker;

pub use symbiote_atlas::PatternCatalog;
pub use symbiote_scheduler::BlockedCounts;

pub use crate::artifact_store::{
    ArtifactLookup, ArtifactStore, ArtifactStoreError, DEFAULT_MAX_ARTIFACT_BYTES,
    InMemoryArtifactStore,
};
pub use crate::coordinator::{
    COORDINATOR_PRODUCER, Coordinator, RuntimeError, TickOutcome, WORKER_PRODUCER,
};
pub use crate::domain::{
    ArtifactDigest, ArtifactDigestError, ArtifactStatus, TickKind, fnv1a_128_hex,
};
pub use crate::env::{DeterministicEnv, EnvError, RuntimeEnv};
pub use crate::event_store::{EventLogSnapshot, EventLogStore, InMemoryEventLogStore, StoreError};
#[cfg(feature = "serde")]
pub use crate::file_store::{EVENT_LOG_FILE_NAME, FileEventLogStore, MAX_EVENT_LOG_LINE_BYTES};
pub use crate::worker::{DispatchedJob, ExpansionProposal, WorkerError, WorkerPort, WorkerReport};
