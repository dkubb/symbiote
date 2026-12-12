//! Constrained Colored Petri Net and hierarchical `WorkflowNet` foundation.
//!
//! This Tier 0 library models bounded identifiers, conflict-resolved Petri
//! nets, scoped hierarchical workflow nets, non-FIFO receipt markings, and
//! safe immutable splicing without depending on upper harness crates.

#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;

mod id;
mod marking;
mod port;
mod token;

pub use crate::id::{
    GuardTag, PlaceId, PortKind, TransitionId, WorkflowEndpoints, WorkflowEndpointsError,
};
pub use crate::marking::Marking;
pub use crate::port::InputPort;
pub use crate::token::{ColoredToken, GuardedToken};
