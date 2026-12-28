//! Pure Sans-I/O causal signal, claim-lifecycle, and trade-off schema for Symbiote.
//!
//! This Tier 2 crate defines `verin`-bounded, Verus-verified closed sets,
//! bounded domain identifiers, typed `SignalEvent` payloads, repro witnesses,
//! trade-off case studies, and causal `SignalLog` admission over
//! `symbiote-event-log` and `symbiote-kernel`.

#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;

mod backtest;
mod domain;
mod engine;
mod event;
mod log;
mod preference;
mod proofs;

pub use crate::backtest::{
    AutofixToolKind, BacktestEventParams, BacktestVerdict, BurndownGateStatus, BurndownMode,
    CandidateDetectorKind, CandidateSpec, DraftBranchSafety, FootprintBytes, FootprintDepsCount,
    FootprintLines, FootprintRuntimeMs, MAX_FOOTPRINT_BYTES, MAX_FOOTPRINT_DEPS,
    MAX_FOOTPRINT_LINES, MAX_FOOTPRINT_RUNTIME_MS, MaintenanceFootprint,
    build_backtest_signal_event, classify_draft_branch_name, effective_rule_status,
    evaluate_burndown_gate, format_backtest_summary_text, latest_rule_proposal,
};
pub use crate::domain::{
    ClaimStatus, CrateName, FormatVersion, GitOid, GitOidError, GitSha1, GitSha256, HumanVerdict,
    LeadingLowercaseAscii, LeadingLowercaseError, MAX_AFFECTED_CRATES, MAX_CAUSAL_PARENTS,
    MAX_LINKED_TAGS, MAX_RULE_TRANSITIONS, MAX_SIGNAL_SUMMARY_BYTES, MutantSpec, PreventionLayer,
    RationaleText, RequirementTag, RequirementTagDigits, RequirementTagError, RequirementTagPrefix,
    RuleId, SignalSource, SignalSummary, UnsupportedFormatVersion, WorkStratum,
};
pub use crate::engine::{
    AlignmentEvidence, FailureClass, OrthogonalChallenge, OrthogonalChallengeKind, PromotionPlan,
    PromotionProposal, PromotionReport, RulingError, RulingOutcome, RulingRequest, SignalLane,
    WeaknessCluster, analyze_signal_log, apply_human_ruling, classify_observation_failure_class,
    effective_claim_status, plan_promotions,
};
pub use crate::event::{
    AffectedCrates, BoundedListError, BoundedUniqueList, CausalParents, HumanRulingPayload,
    LinkedTags, ObservationPayload, PreferenceTension, PreferenceTensionError, ProposalPayload,
    ProposalPayloadError, ReproWitness, RuleTransition, RuleTransitionKind, RuleTransitions,
    SignalBody, SignalBodyKind, SignalEvent, SignalEventError, SignalEventParams,
    TradeOffCaseStudy, TradeOffCaseStudyError,
};
pub use crate::log::{SignalAdmissionError, SignalLog};
pub use crate::preference::{
    CompactionProposal, MutationEvidenceCounts, MutationExitCheck, PreferenceAlignmentFinding,
    PreferenceAlignmentKind, PreferenceRule, PreferenceStatus, RetirementGateStatus,
    check_cross_preference_alignment, resolve_preference_states,
};
pub use crate::proofs::{
    BacktestProposalEligibility, BacktestProposalPresence, check_alignment_score,
    check_backtest_proposal_eligibility, check_backtest_proposal_presence, check_backtest_verdict,
    check_body_status_compatible, check_burndown_gate, check_candidate_signal_source,
    check_candidate_target_layer, check_challenge_lane, check_claim_transition,
    check_clean_backtest_catch, check_failure_class_target_layer, check_format_version_wire,
    check_human_verdict_status, check_layer_gain, check_layer_supersedes,
    check_orthogonal_challenge_kind, check_preference_transition, check_promote_one_layer,
    check_retirement_gate, check_route_prevention_layer, check_ruling_contradicts_trade_off_winner,
    check_should_parse_legacy_rationale_markers, check_source_allows_status,
    check_status_applies_rule_transitions, check_verdict_applies_rule_transitions,
};
