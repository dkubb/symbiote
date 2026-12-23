//! Constrained Colored Petri Net and hierarchical `WorkflowNet` foundation.
//!
//! This Tier 0 library models bounded identifiers, conflict-resolved Petri
//! nets, scoped hierarchical workflow nets, non-FIFO receipt markings, and
//! safe immutable splicing without depending on upper harness crates.

#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;

mod dense;
mod fire;
mod id;
mod marking;
mod net;
mod port;
mod proofs;
mod siblings;
mod splice;
mod token;
mod workflow;

pub use crate::dense::{DensePlaces, dense_transition_ids};
pub use crate::fire::{FireError, FireOutcome};
pub use crate::id::{
    ExitOutputFanout, GuardTag, PlaceId, PortKind, TransitionId, WorkflowEndpoints,
    WorkflowEndpointsError,
};
pub use crate::marking::Marking;
pub use crate::net::{
    EXPECTED_MAX_OUTPUT_PLACES, MAX_COMPOSITE_DEPTH, MAX_INPUT_PORTS, MAX_OUTPUT_PLACES,
    MAX_PLACES, MAX_TRANSITIONS, PetriNet, PetriNetError, Transition, TransitionBody,
    TransitionError, TransitionOutputs,
};
pub use crate::port::InputPort;
pub use crate::splice::{
    IsolatedSplice, PlaceMap, SpliceError, SpliceReservation, SplicedWorkflowNet, TransitionMap,
};
pub use crate::token::{ColoredToken, GuardedToken};
pub use crate::workflow::{WorkflowNet, WorkflowNetError};
