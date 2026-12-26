//! Pure Sans-I/O causal signal, claim-lifecycle, and trade-off schema for Symbiote.
//!
//! This Tier 2 crate defines `verin`-bounded, Verus-verified closed sets,
//! bounded domain identifiers, and claim-lifecycle transition laws over
//! `symbiote-event-log` and `symbiote-kernel`.

#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;

mod domain;
mod proofs;

pub use crate::domain::{
    ClaimStatus, CrateName, FormatVersion, GitOid, GitOidError, GitSha1, GitSha256, HumanVerdict,
    LeadingLowercaseAscii, LeadingLowercaseError, MAX_AFFECTED_CRATES, MAX_CAUSAL_PARENTS,
    MAX_LINKED_TAGS, MutantSpec, PreventionLayer, RationaleText, RequirementTag,
    RequirementTagDigits, RequirementTagError, RequirementTagPrefix, RuleId, SignalSource,
    SignalSummary, UnsupportedFormatVersion, WorkStratum,
};
pub use crate::proofs::{
    check_claim_transition, check_format_version_wire, check_human_verdict_status,
    check_layer_supersedes, check_source_allows_status,
};
