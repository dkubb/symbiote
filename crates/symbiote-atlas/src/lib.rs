//! Externalized `WorkflowNet` `Pattern` catalog, pure combinators, and JSON Schema export.
//!
//! This Tier 1 library builds on `symbiote-petri` to provide validated
//! `Pattern` identifiers, JSON serialization and schema export, pure
//! `WorkflowNet` combinators, and versioned `PatternCatalog` storage.

#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;

#[cfg(feature = "routing")]
mod action;
mod catalog;
mod combinators;
#[cfg(test)]
#[cfg(feature = "serde")]
#[cfg(feature = "routing")]
#[path = "../tests/unit/compact_codec_support.rs"]
mod compact_codec;
mod id;
mod pattern;
#[cfg(feature = "routing")]
mod routing;
#[cfg(feature = "routing")]
mod sdlc;

#[cfg(feature = "routing")]
pub use crate::action::{
    CapabilityClass, LlmTransition, MAX_TOKEN_BUDGET, NativeOperation, NativeTransition,
    ProviderFamily, StepLabel, TokenBudget, WorkflowAction,
};
pub use crate::catalog::{CatalogError, InMemoryPatternCatalog, PatternCatalog};
pub use crate::combinators::{
    CombinatorError, JoinerMode, MAX_FAN_OUT_BRANCHES, composite_step, fan_out_join,
    fan_out_join_place_count, guarded_branch, guarded_branch_place_count, sequence,
    sequence_place_count, with_terminal_branch,
};
pub use crate::id::{ModelName, PatternId, PatternVersion};
#[cfg(feature = "serde")]
pub use crate::pattern::PatternSerializeError;
#[cfg(feature = "schemars")]
pub use crate::pattern::pattern_json_schema;
pub use crate::pattern::{MAX_PATTERN_JSON_BYTES, Pattern, PatternJson};
#[cfg(feature = "routing")]
pub use crate::routing::{
    ActionExecutionPlan, CostSummaryError, MAX_WORKFLOW_TOKEN_BUDGET, ModelRoute, RoutingPolicy,
    WorkflowCostSummary, WorkflowCostSummaryError,
};
#[cfg(feature = "routing")]
pub use crate::sdlc::{
    GUARD_PIPELINE_APPROVED, GUARD_PIPELINE_REVISE, GUARD_REVIEW_CLEAN, GUARD_REVIEW_FINDINGS,
    builtin_sdlc_patterns, register_builtin_sdlc_patterns, sdlc_full_pipeline_pattern,
    sdlc_implement_and_gate_pattern, sdlc_integrate_pattern, sdlc_review_and_fixup_pattern,
};
