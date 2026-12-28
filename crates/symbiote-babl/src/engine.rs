//! Pure Sans-I/O deterministic clustering, prevention-ladder promotion,
//! alignment ranking, dedicated Orthogonal Challenges extraction, and
//! human ruling application for `symbiote-babl`.

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::cmp::Reverse;

use symbiote_event_log::{Accepted, EventId, Refusal};
use thiserror::Error;

use crate::backtest::BacktestVerdict;
use crate::domain::{
    ClaimStatus, CrateName, FormatVersion, GitOid, HumanVerdict, MAX_AFFECTED_CRATES,
    MAX_CAUSAL_PARENTS, MAX_LINKED_TAGS, PreventionLayer, RationaleText, RequirementTag, RuleId,
    SignalSource, SignalSummary, WorkStratum,
};
use crate::event::{
    AffectedCrates, CausalParents, HumanRulingPayload, LinkedTags, ProposalPayload, ReproWitness,
    RuleTransition, RuleTransitionKind, RuleTransitions, SignalBody, SignalEvent, SignalEventError,
    SignalEventParams, TradeOffCaseStudy,
};
use crate::log::{SignalAdmissionError, SignalLog};
use crate::preference::{
    CompactionProposal, MutationExitCheck, PreferenceAlignmentFinding, PreferenceRule,
    PreferenceStatus, RetirementGateStatus, bounded_rule_id, bounded_summary,
    check_cross_preference_alignment, resolve_preference_states,
};
use crate::proofs::{
    check_alignment_score, check_backtest_proposal_eligibility, check_backtest_proposal_presence,
    check_backtest_verdict, check_challenge_lane, check_claim_transition,
    check_failure_class_target_layer, check_human_verdict_status, check_layer_gain,
    check_orthogonal_challenge_kind, check_preference_transition, check_promote_one_layer,
    check_route_prevention_layer, check_ruling_contradicts_trade_off_winner,
    check_verdict_applies_rule_transitions,
};

/// Closed five-variant root weakness classification routing clusters along the
/// [`PreventionLayer`] ladder.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum FailureClass {
    /// Loose type or wire shape permitting invalid states at runtime.
    #[verin(wire = "invalid_state_representation")]
    InvalidStateRepresentation,
    /// Cross-field, capacity, or boundary invariant broken at a module seam.
    #[verin(wire = "boundary_invariant_violation")]
    BoundaryInvariantViolation,
    /// Static lint, pinning, hygiene, or structural policy violation.
    #[verin(wire = "static_policy_violation")]
    StaticPolicyViolation,
    /// Simulation, coverage plateau, surviving mutant, or operational telemetry gap.
    #[verin(wire = "oracle_or_coverage_gap")]
    OracleOrCoverageGap,
    /// Residual governance, checklist, or documentation guidance gap.
    #[verin(wire = "process_guidance_gap")]
    ProcessGuidanceGap,
}

/// Closed two-lane classification separating alignment-ranked proposals from
/// non-suppressed dissenting challenge evidence.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SignalLane {
    /// Standard promotion proposals ranked by inspectable event-linked alignment evidence.
    #[verin(wire = "alignment_ranked")]
    AlignmentRanked,
    /// Dedicated non-suppressed lane for foreign findings, contested tensions, and counterexamples.
    #[verin(wire = "orthogonal_challenge")]
    OrthogonalChallenge,
}

/// Closed three-variant classification explaining why a signal enters the
/// dedicated [`SignalLane::OrthogonalChallenge`] lane.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum OrthogonalChallengeKind {
    /// Finding emitted by a foreign `babl-f` cross-review pack.
    #[verin(wire = "foreign_pack_finding")]
    ForeignPackFinding,
    /// `ClaimStatus::Contested` signal or competing-preference tension.
    #[verin(wire = "contested_preference_tension")]
    ContestedPreferenceTension,
    /// Disconfirming simulation seed or surviving-mutant counterexample.
    #[verin(wire = "disconfirming_counterexample")]
    DisconfirmingCounterexample,
}

/// Deterministic bounded summary grouping recurring `Observed` weaknesses by
/// [`FailureClass`] and twin locations with explicit causal parent `EventId`s.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(deny_unknown_fields))]
pub struct WeaknessCluster {
    /// Deterministic identifier naming this weakness cluster.
    pub cluster_id: RuleId,
    /// Root [`FailureClass`] shared by observations in this cluster.
    pub failure_class: FailureClass,
    /// Dominant [`SignalSource`] that produced observations in this cluster.
    pub primary_source: SignalSource,
    /// Highest governing [`WorkStratum`] across clustered observations.
    pub stratum: WorkStratum,
    /// Weakest current detection [`PreventionLayer`] observed for this cluster.
    pub current_layer: PreventionLayer,
    /// Recommended stronger [`PreventionLayer`] along the prevention ladder.
    pub recommended_layer: PreventionLayer,
    /// Number of recurring observations grouped into this cluster (`>= 1`).
    pub recurrence_count: u16,
    /// Bounded union of twin affected workspace crates across observations.
    pub affected_crates: AffectedCrates,
    /// Bounded union of linked Gherkin requirement tags across observations.
    pub linked_tags: LinkedTags,
    /// Explicit causal parent `EventId`s linking this cluster to raw logged observations.
    pub causal_parents: CausalParents,
    /// Representative bounded summary from the earliest observation in this cluster.
    pub sample_summary: SignalSummary,
    /// Optional representative reproducible witness from clustered observations.
    #[cfg_attr(feature = "serde", serde(default, skip_serializing_if = "Option::is_none"))]
    pub representative_witness: Option<ReproWitness>,
}

/// Inspectable event-linked alignment evidence justifying a proposal's rank.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(deny_unknown_fields))]
pub struct AlignmentEvidence {
    /// Active preference [`RuleId`]s matched by this cluster's stratum, crates, tags, or topic.
    pub matched_preference_rules: Vec<RuleId>,
    /// Number of recurring observations backing this proposal.
    pub recurrence_count: u16,
    /// Current detection [`PreventionLayer`].
    pub current_layer: PreventionLayer,
    /// Recommended stronger target [`PreventionLayer`].
    pub target_layer: PreventionLayer,
    /// Strength gain along the prevention ladder (`0..=4`).
    pub layer_gain: u8,
    /// Highest governing [`WorkStratum`].
    pub stratum: WorkStratum,
    /// Whether a clean historical backtest witness accompanies this cluster.
    pub has_clean_backtest: bool,
    /// Explicit causal parent `EventId`s linking this evidence to admitted observations.
    pub causal_parents: CausalParents,
    /// Deterministic alignment score derived via [`check_alignment_score`].
    pub score: u32,
}

/// Ranked prevention-ladder promotion proposal emitted in [`SignalLane::AlignmentRanked`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(deny_unknown_fields))]
pub struct PromotionProposal {
    /// Deterministic cluster identifier backing this proposal.
    pub cluster_id: RuleId,
    /// Root [`FailureClass`] addressed by this proposal.
    pub failure_class: FailureClass,
    /// Dominant automated [`SignalSource`] from the backing observations.
    pub source: SignalSource,
    /// Explicit lane tag (always [`SignalLane::AlignmentRanked`]).
    pub lane: SignalLane,
    /// Validated `symbiote-babl` [`ProposalPayload`] ready for causal admission.
    pub proposal: ProposalPayload,
    /// Governing [`WorkStratum`].
    pub stratum: WorkStratum,
    /// Bounded union of twin affected crates.
    pub affected_crates: AffectedCrates,
    /// Bounded union of linked requirement tags.
    pub linked_tags: LinkedTags,
    /// Inspectable event-linked alignment score breakdown.
    pub evidence: AlignmentEvidence,
    /// Optional paired mutation-gated compaction/retirement proposal when a weaker rule is superseded.
    #[cfg_attr(feature = "serde", serde(default, skip_serializing_if = "Option::is_none"))]
    pub paired_compaction: Option<CompactionProposal>,
}

impl PromotionProposal {
    /// Materialize this promotion proposal into a validated `ClaimStatus::Proposed` [`SignalEvent`].
    ///
    /// # Errors
    ///
    /// Returns [`SignalEventError`] if cross-field signal validation fails.
    pub fn to_signal_event(&self, commit_oid: GitOid) -> Result<SignalEvent, SignalEventError> {
        SignalEvent::try_new(SignalEventParams {
            format_version: FormatVersion::V1,
            source: self.source,
            stratum: self.stratum,
            status: ClaimStatus::Proposed,
            commit_oid,
            affected_crates: self.affected_crates.clone(),
            linked_tags: self.linked_tags.clone(),
            causal_parents: self.evidence.causal_parents.clone(),
            body: SignalBody::Proposal(self.proposal.clone()),
        })
    }
}

/// Non-suppressed dissenting signal emitted strictly in [`SignalLane::OrthogonalChallenge`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(deny_unknown_fields))]
pub struct OrthogonalChallenge {
    /// Admitted causal [`EventId`] of the dissenting signal.
    pub event_id: EventId,
    /// Explicit lane tag (always [`SignalLane::OrthogonalChallenge`]).
    pub lane: SignalLane,
    /// Reason this signal entered the orthogonal challenge lane.
    pub kind: OrthogonalChallengeKind,
    /// Original [`SignalSource`] of the dissenting signal.
    pub source: SignalSource,
    /// Governing [`WorkStratum`].
    pub stratum: WorkStratum,
    /// Effective [`ClaimStatus`] after applying subsequent human rulings in the log.
    pub effective_status: ClaimStatus,
    /// Affected workspace crates carried by the signal.
    pub affected_crates: AffectedCrates,
    /// Linked Gherkin requirement tags carried by the signal.
    pub linked_tags: LinkedTags,
    /// Bounded single-line summary of the orthogonal challenge.
    pub summary: SignalSummary,
    /// Optional competing-preference tension payload.
    #[cfg_attr(feature = "serde", serde(default, skip_serializing_if = "Option::is_none"))]
    pub tension: Option<crate::event::PreferenceTension>,
    /// Optional disconfirming simulation or mutation witness.
    #[cfg_attr(feature = "serde", serde(default, skip_serializing_if = "Option::is_none"))]
    pub witness: Option<ReproWitness>,
}

/// Deterministic analysis report returned by [`analyze_signal_log`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(deny_unknown_fields))]
pub struct PromotionReport {
    /// Total admitted events scanned from the [`SignalLog`].
    pub total_events: usize,
    /// Deterministic weakness clusters grouped by [`FailureClass`] and twin locations.
    pub clusters: Vec<WeaknessCluster>,
    /// Preference rules after replaying tensions and human rulings from the log.
    pub preferences: Vec<PreferenceRule>,
    /// Cross-preference alignment findings over the resolved preference union.
    pub alignment_findings: Vec<PreferenceAlignmentFinding>,
    /// Mutation-gated compaction and retirement proposals over superseded rules.
    pub compaction_proposals: Vec<CompactionProposal>,
    /// Dedicated non-suppressed Orthogonal Challenges lane.
    pub orthogonal_challenges: Vec<OrthogonalChallenge>,
}

/// Complete promotion and compaction plan returned by [`plan_promotions`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(deny_unknown_fields))]
pub struct PromotionPlan {
    /// Alignment-ranked promotion proposals in [`SignalLane::AlignmentRanked`].
    pub proposals: Vec<PromotionProposal>,
    /// Dedicated non-suppressed Orthogonal Challenges in [`SignalLane::OrthogonalChallenge`].
    pub orthogonal_challenges: Vec<OrthogonalChallenge>,
    /// Standalone cross-preference compaction and retirement proposals.
    pub compaction_proposals: Vec<CompactionProposal>,
    /// Cross-preference alignment findings over the resolved preference union.
    pub alignment_findings: Vec<PreferenceAlignmentFinding>,
    /// Resolved preference rules reflecting active, contested, superseded, and retired states.
    pub preferences: Vec<PreferenceRule>,
}

/// Input parameters for applying a human ruling into a causal [`SignalLog`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RulingRequest {
    /// Fresh causal [`EventId`] allocated for the emitted `HumanRuling` signal.
    pub event_id: EventId,
    /// Existing parent [`EventId`] in the [`SignalLog`] being ruled on.
    pub target_event: EventId,
    /// Explicit [`HumanVerdict`] selected by the repository owner.
    pub verdict: HumanVerdict,
    /// Exact Git commit OID linked to this human ruling.
    pub commit_oid: GitOid,
    /// Bounded human rationale explaining the ruling.
    pub rationale: RationaleText,
    /// Optional [`TradeOffCaseStudy`] recorded alongside the ruling; transitions preference rules
    /// only when `verdict` is `Accepted`, `Modified`, or `Superseded`, and otherwise stays in the
    /// log as a note.
    pub trade_off: Option<TradeOffCaseStudy>,
    /// Optional older [`RuleId`] transitioned to `Superseded` or `Retired` by an `Accepted`, `Modified`, or `Superseded` ruling.
    pub supersedes_rule: Option<RuleId>,
    /// Optional [`MutationExitCheck`] gating retirement acceptance fail-closed.
    pub retirement_gate: Option<MutationExitCheck>,
}

/// Validated outcome produced by [`apply_human_ruling`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RulingOutcome {
    /// Admitted causal [`EventId`] of the recorded human ruling.
    pub accepted_event_id: EventId,
    /// Causal parent [`EventId`] that was ruled on.
    pub target_event: EventId,
    /// Effective [`ClaimStatus`] of `target_event` immediately before this ruling.
    pub prior_status: ClaimStatus,
    /// Resulting [`ClaimStatus`] produced by this ruling.
    pub resulting_status: ClaimStatus,
    /// Applied [`HumanVerdict`].
    pub verdict: HumanVerdict,
    /// Preference rules whose [`PreferenceStatus`] transitioned during this ruling.
    pub transitioned_rules: Vec<(RuleId, PreferenceStatus)>,
    /// Verified [`RetirementGateStatus`] when a [`MutationExitCheck`] accompanied the ruling.
    pub retirement_gate_status: Option<RetirementGateStatus>,
    /// Admitted `HumanRuling` [`SignalEvent`].
    pub event: SignalEvent,
}

/// Fail-closed error returned by [`apply_human_ruling`].
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum RulingError {
    /// The referenced `target_event` does not exist in the [`SignalLog`].
    #[error("unknown target event `{target}` in signal log")]
    UnknownTargetEvent {
        /// Missing parent [`EventId`].
        target: EventId,
    },
    /// The requested [`HumanVerdict`] violates [`ClaimStatus`] transition laws.
    #[error("illegal claim transition on `{target}`: `{from}` -> `{to}`")]
    InvalidClaimTransition {
        /// Target parent [`EventId`].
        target: EventId,
        /// Effective status before the ruling.
        from: ClaimStatus,
        /// Disallowed target status.
        to: ClaimStatus,
    },
    /// Retirement acceptance was blocked because the [`MutationExitCheck`] was not satisfied.
    #[error("retirement gate unsatisfied: `{status}`")]
    RetirementGateUnsatisfied {
        /// Failing [`RetirementGateStatus`].
        status: RetirementGateStatus,
    },
    /// The ruling contradicted itself by superseding or retiring its own trade-off winner.
    #[error(
        "human ruling cannot both pick `{rule_id}` as trade-off winner and transition it to `{target}`"
    )]
    ContradictoryRuleTransition {
        /// Preference rule named as both trade-off winner and superseded/retired target.
        rule_id: RuleId,
        /// Contradictory absorbing transition kind (`Superseded` or `Retired`).
        target: RuleTransitionKind,
    },
    /// A superseded or retired rule could not legally transition from its current [`PreferenceStatus`].
    #[error("illegal preference transition on `{rule_id}`: `{from}` -> `{to}`")]
    InvalidPreferenceTransition {
        /// Preference rule identifier.
        rule_id: RuleId,
        /// Current preference status.
        from: PreferenceStatus,
        /// Disallowed target preference status.
        to: PreferenceStatus,
    },
    /// Causal admission into [`SignalLog`] refused the ruling.
    #[error("signal log refused human ruling: {refusal:?}")]
    AdmissionRefused {
        /// Underlying causal admission refusal.
        refusal: Refusal<SignalAdmissionError>,
    },
}

/// Compute the effective [`ClaimStatus`] of `target_id` after applying all
/// admitted `HumanRuling` signals targeting it in `log`.
#[must_use]
pub fn effective_claim_status(log: &SignalLog, target_id: EventId) -> Option<ClaimStatus> {
    log.effective_status(target_id)
}

const REPR_KEYWORDS: &[&str] = &["unsafe", "unrepresentable", "parse rejection", "invalid state"];
const BOUNDARY_KEYWORDS: &[&str] = &["soft limit", "soft-limit", "boundary", "proof", "invariant"];
const STATIC_KEYWORDS: &[&str] = &["clippy", "lint", "unpinned", "python"];

fn contains_any_keyword(haystack: &str, keywords: &[&str]) -> bool {
    keywords.iter().any(|kw| haystack.contains(kw))
}

/// Deterministically classify an observation [`SignalEvent`] into its root [`FailureClass`].
#[must_use]
pub fn classify_observation_failure_class(event: &SignalEvent) -> FailureClass {
    let (summary_lower, hint) = match event.body() {
        SignalBody::Observation(obs) => {
            (obs.summary.as_str().to_ascii_lowercase(), obs.target_layer)
        }
        SignalBody::Proposal(prop) => {
            (prop.summary().as_str().to_ascii_lowercase(), Some(prop.target_layer()))
        }
        SignalBody::PreferenceTension(_) | SignalBody::HumanRuling(_) => {
            return FailureClass::ProcessGuidanceGap;
        }
    };

    if contains_any_keyword(&summary_lower, REPR_KEYWORDS) {
        return FailureClass::InvalidStateRepresentation;
    }
    if event.source() == SignalSource::SoftLimit
        || contains_any_keyword(&summary_lower, BOUNDARY_KEYWORDS)
    {
        return FailureClass::BoundaryInvariantViolation;
    }
    if event.source() == SignalSource::StaticVerify
        || contains_any_keyword(&summary_lower, STATIC_KEYWORDS)
    {
        return FailureClass::StaticPolicyViolation;
    }
    if matches!(
        event.source(),
        SignalSource::DstSweep
            | SignalSource::DstCov
            | SignalSource::DstMutants
            | SignalSource::RunPlanTelemetry
    ) {
        return FailureClass::OracleOrCoverageGap;
    }
    match hint {
        Some(PreventionLayer::TypeShape) => FailureClass::InvalidStateRepresentation,
        Some(PreventionLayer::BoundaryProof) => FailureClass::BoundaryInvariantViolation,
        Some(PreventionLayer::DeterministicTool) => FailureClass::StaticPolicyViolation,
        Some(PreventionLayer::Evaluation) => FailureClass::OracleOrCoverageGap,
        Some(PreventionLayer::Guidance) | None => FailureClass::ProcessGuidanceGap,
    }
}

const fn source_detection_layer(source: SignalSource) -> PreventionLayer {
    match source {
        SignalSource::StaticVerify => PreventionLayer::DeterministicTool,
        SignalSource::DstSweep
        | SignalSource::DstCov
        | SignalSource::DstMutants
        | SignalSource::SoftLimit
        | SignalSource::RunPlanTelemetry => PreventionLayer::Evaluation,
        SignalSource::CrossReview
        | SignalSource::CleanRoomRebuildDrill
        | SignalSource::HumanRuling => PreventionLayer::Guidance,
    }
}

const fn has_disconfirming_witness(body: &SignalBody) -> bool {
    match body {
        SignalBody::Observation(obs) => matches!(
            obs.witness,
            Some(ReproWitness::DstSeed { .. } | ReproWitness::SurvivingMutant { .. })
        ),
        SignalBody::Proposal(_) | SignalBody::PreferenceTension(_) | SignalBody::HumanRuling(_) => {
            false
        }
    }
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct ClusterKey {
    failure_class: FailureClass,
    anchor: String,
}

fn cluster_key_for(event: &SignalEvent, failure_class: FailureClass) -> ClusterKey {
    let anchor = if let Some(first_tag) = event.linked_tags().as_slice().iter().min() {
        format!("tag:{first_tag}")
    } else if let Some(first_crate) = event.affected_crates().as_slice().iter().min() {
        format!("crate:{}", first_crate.as_str())
    } else {
        String::from("workspace")
    };
    ClusterKey { failure_class, anchor }
}

struct ClusterAccumulator {
    failure_class: FailureClass,
    anchor: String,
    primary_source: SignalSource,
    stratum: WorkStratum,
    current_layer: PreventionLayer,
    strongest_hint: Option<PreventionLayer>,
    recurrence_count: u16,
    crates: BTreeSet<CrateName>,
    tags: BTreeSet<RequirementTag>,
    parents: BTreeSet<EventId>,
    sample_summary: SignalSummary,
    witness: Option<ReproWitness>,
}

fn build_clusters(log: &SignalLog) -> Vec<WeaknessCluster> {
    let mut map: BTreeMap<ClusterKey, ClusterAccumulator> = BTreeMap::new();

    for accepted in log.accepted() {
        let event = accepted.payload();
        let SignalBody::Observation(obs) = event.body() else {
            continue;
        };
        let effective = effective_claim_status(log, accepted.id()).unwrap_or(event.status());
        if effective.is_terminal() {
            continue;
        }
        let failure_class = classify_observation_failure_class(event);
        let key = cluster_key_for(event, failure_class);
        let det_layer = source_detection_layer(event.source());

        let acc = map.entry(key).or_insert_with(|| ClusterAccumulator {
            failure_class,
            anchor: cluster_key_for(event, failure_class).anchor,
            primary_source: event.source(),
            stratum: event.stratum(),
            current_layer: det_layer,
            strongest_hint: obs.target_layer,
            recurrence_count: 0,
            crates: BTreeSet::new(),
            tags: BTreeSet::new(),
            parents: BTreeSet::new(),
            sample_summary: obs.summary.clone(),
            witness: obs.witness.clone(),
        });

        acc.recurrence_count = acc.recurrence_count.saturating_add(1);
        if event.stratum().rank() > acc.stratum.rank() {
            acc.stratum = event.stratum();
        }
        if det_layer.strength_rank() < acc.current_layer.strength_rank() {
            acc.current_layer = det_layer;
        }
        if let Some(hint) = obs.target_layer {
            acc.strongest_hint = Some(
                acc.strongest_hint.map_or(hint, |prev| check_route_prevention_layer(prev, hint)),
            );
        }
        if acc.witness.is_none() && obs.witness.is_some() {
            acc.witness.clone_from(&obs.witness);
        }
        for krate in event.affected_crates().as_slice() {
            let _ = acc.crates.insert(krate.clone());
        }
        for tag in event.linked_tags().as_slice() {
            let _ = acc.tags.insert(tag.clone());
        }
        let _ = acc.parents.insert(accepted.id());
    }

    let mut clusters: Vec<WeaknessCluster> = map
        .into_values()
        .filter_map(|acc| {
            let class_target = check_failure_class_target_layer(acc.failure_class);
            let mut recommended = check_route_prevention_layer(acc.current_layer, class_target);
            if let Some(hint) = acc.strongest_hint {
                recommended = check_route_prevention_layer(recommended, hint);
            }
            if acc.recurrence_count >= 2 && recommended == acc.current_layer {
                recommended = check_promote_one_layer(recommended);
            }

            let crate_vec: Vec<CrateName> =
                acc.crates.into_iter().take(MAX_AFFECTED_CRATES).collect();
            let tag_vec: Vec<RequirementTag> = acc.tags.into_iter().take(MAX_LINKED_TAGS).collect();
            let parent_vec: Vec<EventId> =
                acc.parents.into_iter().take(MAX_CAUSAL_PARENTS).collect();
            let affected_crates = AffectedCrates::try_new(crate_vec).unwrap_or_default();
            let linked_tags = LinkedTags::try_new(tag_vec).unwrap_or_default();
            let causal_parents = CausalParents::try_new(parent_vec).unwrap_or_default();
            let cluster_id =
                bounded_rule_id(&format!("cluster:{}:{}", acc.failure_class.as_str(), acc.anchor));

            cluster_id.map(|cluster_id| WeaknessCluster {
                cluster_id,
                failure_class: acc.failure_class,
                primary_source: acc.primary_source,
                stratum: acc.stratum,
                current_layer: acc.current_layer,
                recommended_layer: recommended,
                recurrence_count: acc.recurrence_count,
                affected_crates,
                linked_tags,
                causal_parents,
                sample_summary: acc.sample_summary,
                representative_witness: acc.witness,
            })
        })
        .collect();

    clusters.sort_by_key(|c| {
        (
            Reverse(c.recurrence_count),
            Reverse(c.recommended_layer.strength_rank()),
            Reverse(c.stratum.rank()),
            c.cluster_id.clone(),
        )
    });
    clusters
}

fn challenge_summary(accepted: &Accepted<SignalEvent>) -> Option<SignalSummary> {
    match accepted.payload().body() {
        SignalBody::Observation(obs) => Some(obs.summary.clone()),
        SignalBody::Proposal(prop) => Some(prop.summary().clone()),
        SignalBody::PreferenceTension(tension) => bounded_summary(&format!(
            "Contested preference tension `{}` vs `{}` at {}",
            tension.first_rule().as_str(),
            tension.second_rule().as_str(),
            tension.stratum().as_str(),
        )),
        SignalBody::HumanRuling(ruling) => bounded_summary(&format!(
            "Contested human ruling on `{}`: {}",
            ruling.target_event,
            ruling.rationale.as_str(),
        )),
    }
}

fn extract_orthogonal_challenges(log: &SignalLog) -> Vec<OrthogonalChallenge> {
    let mut challenges = Vec::new();
    for accepted in log.accepted() {
        let event = accepted.payload();
        let effective = effective_claim_status(log, accepted.id()).unwrap_or(event.status());
        let disconfirming = has_disconfirming_witness(event.body());
        let Some(kind) = check_orthogonal_challenge_kind(
            event.source(),
            effective,
            event.body().kind(),
            disconfirming,
        ) else {
            continue;
        };
        let lane = check_challenge_lane(Some(kind), 0);
        let tension = match event.body() {
            SignalBody::PreferenceTension(t) => Some(t.clone()),
            SignalBody::Observation(_) | SignalBody::Proposal(_) | SignalBody::HumanRuling(_) => {
                None
            }
        };
        let witness = match event.body() {
            SignalBody::Observation(obs) => obs.witness.clone(),
            SignalBody::Proposal(prop) => prop.witness().cloned(),
            SignalBody::PreferenceTension(_) | SignalBody::HumanRuling(_) => None,
        };
        challenges.extend(challenge_summary(accepted).map(|summary| OrthogonalChallenge {
            event_id: accepted.id(),
            lane,
            kind,
            source: event.source(),
            stratum: event.stratum(),
            effective_status: effective,
            affected_crates: event.affected_crates().clone(),
            linked_tags: event.linked_tags().clone(),
            summary,
            tension,
            witness,
        }));
    }

    challenges.sort_by_key(|c| {
        (c.effective_status.is_terminal(), c.kind, Reverse(c.stratum.rank()), c.event_id)
    });
    challenges
}

/// Analyze `log` and `preferences` deterministically, producing weakness clusters,
/// resolved preference states, cross-preference alignment findings, compaction
/// proposals, and the separate non-suppressed Orthogonal Challenges lane.
#[must_use]
pub fn analyze_signal_log(log: &SignalLog, preferences: &[PreferenceRule]) -> PromotionReport {
    let resolved_preferences = resolve_preference_states(preferences, log);
    let clusters = build_clusters(log);
    let (alignment_findings, compaction_proposals) =
        check_cross_preference_alignment(&resolved_preferences, log);
    let orthogonal_challenges = extract_orthogonal_challenges(log);

    PromotionReport {
        total_events: log.len(),
        clusters,
        preferences: resolved_preferences,
        alignment_findings,
        compaction_proposals,
        orthogonal_challenges,
    }
}

fn matching_active_preferences_for(
    failure_class: FailureClass,
    stratum: WorkStratum,
    affected_crates: &AffectedCrates,
    linked_tags: &LinkedTags,
    preferences: &[PreferenceRule],
) -> Vec<RuleId> {
    let mut matched = BTreeSet::new();
    for rule in preferences {
        if !rule.status.is_active() {
            continue;
        }
        let crate_match = !rule.affected_crates.is_empty()
            && rule.affected_crates.as_slice().iter().any(|c| affected_crates.contains(c));
        let tag_match = !rule.linked_tags.is_empty()
            && rule.linked_tags.as_slice().iter().any(|t| linked_tags.contains(t));
        let topic_match = rule.topic.as_str() == failure_class.as_str();
        let stratum_match = rule.stratum == stratum && rule.affected_crates.is_empty();
        if crate_match || tag_match || topic_match || stratum_match {
            let _ = matched.insert(rule.rule_id.clone());
        }
    }
    matched.into_iter().collect()
}

fn matching_active_preferences(
    cluster: &WeaknessCluster,
    preferences: &[PreferenceRule],
) -> Vec<RuleId> {
    matching_active_preferences_for(
        cluster.failure_class,
        cluster.stratum,
        &cluster.affected_crates,
        &cluster.linked_tags,
        preferences,
    )
}

fn find_paired_compaction(
    cluster: &WeaknessCluster,
    preferences: &[PreferenceRule],
    compactions: &[CompactionProposal],
) -> Option<CompactionProposal> {
    for compaction in compactions {
        if compaction.replacement_layer == cluster.recommended_layer
            && compaction.retired_layer == cluster.current_layer
        {
            return Some(compaction.clone());
        }
    }
    // Synthesize a paired compaction proposal whenever an active preference rule
    // governs this cluster's failure class at a strictly weaker prevention layer.
    for rule in preferences {
        if rule.status.is_active()
            && rule.topic.as_str() == cluster.failure_class.as_str()
            && cluster.recommended_layer.is_stronger_than(rule.layer)
        {
            let check = MutationExitCheck {
                replacement_layer: cluster.recommended_layer,
                retired_layer: rule.layer,
                mutants_tested: 0,
                mutants_killed: 0,
                witness: cluster.representative_witness.clone(),
            };
            let gate_status = check.gate_status();
            let proposal_id = bounded_rule_id(&format!(
                "compact:{}:retires:{}",
                cluster.cluster_id.as_str(),
                rule.rule_id.as_str()
            ));
            let summary = bounded_summary(&format!(
                "Retire `{}` ({}) once `{}` ({}) passes mutation exit checks",
                rule.rule_id.as_str(),
                rule.layer.as_str(),
                cluster.cluster_id.as_str(),
                cluster.recommended_layer.as_str(),
            ));
            let rationale = RationaleText::try_new(format!(
                "Cluster `{}` promotes `{}` from `{}` to `{}`; retiring `{}` requires verified mutation exit evidence (`{}`).",
                cluster.cluster_id.as_str(),
                cluster.failure_class.as_str(),
                rule.layer.as_str(),
                cluster.recommended_layer.as_str(),
                rule.rule_id.as_str(),
                gate_status.as_str(),
            ))
            .ok();
            return proposal_id.zip(summary).zip(rationale).map(
                |((proposal_id, summary), rationale)| CompactionProposal {
                    proposal_id,
                    superseding_rule: cluster.cluster_id.clone(),
                    retiring_rule: rule.rule_id.clone(),
                    replacement_layer: cluster.recommended_layer,
                    retired_layer: rule.layer,
                    stratum: cluster.stratum,
                    gate_status,
                    mutation_exit_check: check,
                    causal_parents: cluster.causal_parents.clone(),
                    summary,
                    rationale,
                },
            );
        }
    }
    None
}

fn build_promotion_proposal(
    cluster: &WeaknessCluster,
    report: &PromotionReport,
) -> Option<PromotionProposal> {
    let matched = matching_active_preferences(cluster, &report.preferences);
    let matched_count = u16::try_from(matched.len()).unwrap_or(u16::MAX);
    let layer_gain = check_layer_gain(cluster.current_layer, cluster.recommended_layer);
    let has_clean_backtest =
        cluster.representative_witness.as_ref().is_some_and(ReproWitness::is_clean_backtest_catch);
    let score = check_alignment_score(
        cluster.recurrence_count,
        matched_count,
        layer_gain,
        cluster.stratum,
        has_clean_backtest,
    );
    let rule_id = bounded_rule_id(&format!("promote:{}", cluster.cluster_id.as_str()));
    let summary = bounded_summary(&format!(
        "Promote `{}` ({}x) from `{}` to `{}`: {}",
        cluster.failure_class.as_str(),
        cluster.recurrence_count,
        cluster.current_layer.as_str(),
        cluster.recommended_layer.as_str(),
        cluster.sample_summary.as_str(),
    ));
    let rationale = RationaleText::try_new(format!(
        "Cluster `{}` recurred {} time(s) at `{}` with {} active preference match(es) (score={score}); promote to `{}`.",
        cluster.cluster_id.as_str(),
        cluster.recurrence_count,
        cluster.current_layer.as_str(),
        matched_count,
        cluster.recommended_layer.as_str(),
    ))
    .ok();
    let supersedes_layer = if cluster.recommended_layer.is_stronger_than(cluster.current_layer) {
        Some(cluster.current_layer)
    } else {
        None
    };
    let payload =
        rule_id.zip(summary).zip(rationale).and_then(|((rule_id, summary), rationale)| {
            ProposalPayload::try_new(
                rule_id,
                cluster.recommended_layer,
                supersedes_layer,
                summary,
                rationale,
                cluster.representative_witness.clone(),
            )
            .ok()
        });
    payload.map(|payload| {
        let paired_compaction =
            find_paired_compaction(cluster, &report.preferences, &report.compaction_proposals);
        let evidence = AlignmentEvidence {
            matched_preference_rules: matched,
            recurrence_count: cluster.recurrence_count,
            current_layer: cluster.current_layer,
            target_layer: cluster.recommended_layer,
            layer_gain,
            stratum: cluster.stratum,
            has_clean_backtest,
            causal_parents: cluster.causal_parents.clone(),
            score,
        };
        PromotionProposal {
            cluster_id: cluster.cluster_id.clone(),
            failure_class: cluster.failure_class,
            source: cluster.primary_source,
            lane: check_challenge_lane(None, score),
            proposal: payload,
            stratum: cluster.stratum,
            affected_crates: cluster.affected_crates.clone(),
            linked_tags: cluster.linked_tags.clone(),
            evidence,
            paired_compaction,
        }
    })
}

struct BacktestCandidateAccumulator {
    latest_idx: usize,
    latest_verdict: BacktestVerdict,
    latest_fix_commit: GitOid,
    latest_witness: ReproWitness,
    latest_summary: SignalSummary,
    latest_source: SignalSource,
    latest_target_layer: Option<PreventionLayer>,
    latest_failure_class: FailureClass,
    stratum: WorkStratum,
    clean_count: u16,
    crates: BTreeSet<CrateName>,
    tags: BTreeSet<RequirementTag>,
    parents: Vec<EventId>,
}

fn extract_summary_token<'a>(summary: &'a str, key: &str) -> Option<&'a str> {
    summary.split_ascii_whitespace().find_map(|word| {
        word.strip_prefix(key)
            .map(|val| val.trim_end_matches(['.', ',', ';', ')']))
            .filter(|val| !val.is_empty())
    })
}

fn format_backtest_proposal_summary(
    detector_rule: &RuleId,
    target_layer: PreventionLayer,
    fix_commit: &GitOid,
    kind: Option<&str>,
    candidate_digest: Option<&str>,
) -> String {
    let short_oid = &fix_commit.as_str()[..12];
    let mut text = format!("Promote backtested rule {}", detector_rule.as_str());
    if let Some(kind_val) = kind {
        text.push_str(" kind=");
        text.push_str(kind_val);
    }
    if let Some(digest_val) = candidate_digest {
        text.push_str(" candidate_digest=");
        text.push_str(digest_val);
    }
    text.push_str(" at ");
    text.push_str(target_layer.as_str());
    text.push_str(" (fix=");
    text.push_str(short_oid);
    text.push(')');
    text
}

fn build_backtest_promotion_proposal(
    detector_rule: &RuleId,
    acc: BacktestCandidateAccumulator,
    report: &PromotionReport,
) -> Option<PromotionProposal> {
    let current_layer = source_detection_layer(acc.latest_source);
    let target_hint = acc
        .latest_target_layer
        .unwrap_or_else(|| check_failure_class_target_layer(acc.latest_failure_class));
    let target_layer = check_route_prevention_layer(current_layer, target_hint);
    let supersedes_layer = target_layer.is_stronger_than(current_layer).then_some(current_layer);
    let layer_gain = check_layer_gain(current_layer, target_layer);

    let crate_vec: Vec<CrateName> = acc.crates.into_iter().take(MAX_AFFECTED_CRATES).collect();
    let tag_vec: Vec<RequirementTag> = acc.tags.into_iter().take(MAX_LINKED_TAGS).collect();
    let parent_start = acc.parents.len().saturating_sub(MAX_CAUSAL_PARENTS);
    let parent_vec: Vec<EventId> = acc.parents[parent_start..].to_vec();
    let affected_crates = AffectedCrates::try_new(crate_vec).unwrap_or_default();
    let linked_tags = LinkedTags::try_new(tag_vec).unwrap_or_default();
    let causal_parents = CausalParents::try_new(parent_vec).unwrap_or_default();

    let matched = matching_active_preferences_for(
        acc.latest_failure_class,
        acc.stratum,
        &affected_crates,
        &linked_tags,
        &report.preferences,
    );
    let matched_count = u16::try_from(matched.len()).unwrap_or(u16::MAX);
    let score =
        check_alignment_score(acc.clean_count, matched_count, layer_gain, acc.stratum, true);

    let kind = extract_summary_token(acc.latest_summary.as_str(), "kind=");
    let candidate_digest = extract_summary_token(acc.latest_summary.as_str(), "candidate_digest=");
    let summary_raw = format_backtest_proposal_summary(
        detector_rule,
        target_layer,
        &acc.latest_fix_commit,
        kind,
        candidate_digest,
    );
    let summary = bounded_summary(&summary_raw);
    let rationale = RationaleText::try_new(format!(
        "Backtested rule `{}` achieved a clean catch on fix commit `{}` ({} clean backtest(s), {} active preference match(es), score={score}); decide to ratify for `{}`.",
        detector_rule.as_str(),
        acc.latest_fix_commit.as_str(),
        acc.clean_count,
        matched_count,
        target_layer.as_str(),
    ))
    .ok();

    let payload = summary.zip(rationale).and_then(|(summary, rationale)| {
        ProposalPayload::try_new(
            detector_rule.clone(),
            target_layer,
            supersedes_layer,
            summary,
            rationale,
            Some(acc.latest_witness),
        )
        .ok()
    });
    payload.map(|payload| {
        let evidence = AlignmentEvidence {
            matched_preference_rules: matched,
            recurrence_count: acc.clean_count,
            current_layer,
            target_layer,
            layer_gain,
            stratum: acc.stratum,
            has_clean_backtest: true,
            causal_parents,
            score,
        };
        PromotionProposal {
            cluster_id: detector_rule.clone(),
            failure_class: acc.latest_failure_class,
            source: acc.latest_source,
            lane: check_challenge_lane(None, score),
            proposal: payload,
            stratum: acc.stratum,
            affected_crates,
            linked_tags,
            evidence,
            paired_compaction: None,
        }
    })
}

fn build_backtest_proposals(log: &SignalLog, report: &PromotionReport) -> Vec<PromotionProposal> {
    let mut latest_proposal_by_rule: BTreeMap<RuleId, EventId> = BTreeMap::new();
    let mut decision_idx_by_event: BTreeMap<EventId, usize> = BTreeMap::new();
    let mut backtests: BTreeMap<RuleId, BacktestCandidateAccumulator> = BTreeMap::new();

    for (idx, accepted) in log.accepted().iter().enumerate() {
        let event = accepted.payload();
        match event.body() {
            SignalBody::Proposal(prop) => {
                let _ = latest_proposal_by_rule.insert(prop.rule_id().clone(), accepted.id());
                let _ = decision_idx_by_event.insert(accepted.id(), idx);
            }
            SignalBody::HumanRuling(ruling) => {
                if let Some(slot) = decision_idx_by_event.get_mut(&ruling.target_event) {
                    *slot = idx;
                }
            }
            SignalBody::Observation(obs) => {
                let Some(
                    witness @ ReproWitness::HistoricalBacktest {
                        fix_commit,
                        pre_fix_caught,
                        post_fix_false_positives,
                        detector_rule,
                    },
                ) = &obs.witness
                else {
                    continue;
                };
                let effective =
                    effective_claim_status(log, accepted.id()).unwrap_or(event.status());
                if effective.is_terminal() {
                    continue;
                }
                let verdict = check_backtest_verdict(*pre_fix_caught, *post_fix_false_positives);
                let failure_class = classify_observation_failure_class(event);
                let entry = backtests.entry(detector_rule.clone()).or_insert_with(|| {
                    BacktestCandidateAccumulator {
                        latest_idx: idx,
                        latest_verdict: verdict,
                        latest_fix_commit: fix_commit.clone(),
                        latest_witness: witness.clone(),
                        latest_summary: obs.summary.clone(),
                        latest_source: event.source(),
                        latest_target_layer: obs.target_layer,
                        latest_failure_class: failure_class,
                        stratum: event.stratum(),
                        clean_count: 0,
                        crates: BTreeSet::new(),
                        tags: BTreeSet::new(),
                        parents: Vec::new(),
                    }
                });
                entry.latest_idx = idx;
                entry.latest_verdict = verdict;
                entry.latest_fix_commit = fix_commit.clone();
                entry.latest_witness = witness.clone();
                entry.latest_summary = obs.summary.clone();
                entry.latest_source = event.source();
                entry.latest_target_layer = obs.target_layer;
                entry.latest_failure_class = failure_class;
                if verdict.is_clean_catch() {
                    entry.clean_count = entry.clean_count.saturating_add(1);
                }
                if event.stratum().rank() > entry.stratum.rank() {
                    entry.stratum = event.stratum();
                }
                for krate in event.affected_crates().as_slice() {
                    let _ = entry.crates.insert(krate.clone());
                }
                for tag in event.linked_tags().as_slice() {
                    let _ = entry.tags.insert(tag.clone());
                }
                entry.parents.push(accepted.id());
            }
            SignalBody::PreferenceTension(_) => {}
        }
    }

    backtests
        .into_iter()
        .filter_map(|(detector_rule, acc)| {
            let (latest_prop_status, backtest_newer) =
                match latest_proposal_by_rule.get(&detector_rule) {
                    Some(&prop_id) => (
                        effective_claim_status(log, prop_id),
                        decision_idx_by_event
                            .get(&prop_id)
                            .is_some_and(|&dec_idx| acc.latest_idx > dec_idx),
                    ),
                    None => (None, false),
                };
            let presence = check_backtest_proposal_presence(latest_prop_status, backtest_newer);
            if !check_backtest_proposal_eligibility(acc.latest_verdict, presence).is_eligible() {
                return None;
            }
            build_backtest_promotion_proposal(&detector_rule, acc, report)
        })
        .collect()
}

/// Synthesize alignment-ranked [`PromotionProposal`]s, paired compaction proposals,
/// and the separate non-suppressed [`OrthogonalChallenge`] lane from `log` and `preferences`.
#[must_use]
pub fn plan_promotions(log: &SignalLog, preferences: &[PreferenceRule]) -> PromotionPlan {
    let report = analyze_signal_log(log, preferences);
    let backtest_proposals = build_backtest_proposals(log, &report);
    let backtest_rule_ids: BTreeSet<RuleId> =
        backtest_proposals.iter().map(|p| p.proposal.rule_id().clone()).collect();

    let mut proposals: Vec<PromotionProposal> = report
        .clusters
        .iter()
        .filter_map(|cluster| build_promotion_proposal(cluster, &report))
        .filter(|proposal| !backtest_rule_ids.contains(proposal.proposal.rule_id()))
        .collect();
    proposals.extend(backtest_proposals);

    proposals.sort_by_key(|p| {
        (
            Reverse(p.evidence.score),
            Reverse(p.proposal.target_layer().strength_rank()),
            p.cluster_id.clone(),
            p.proposal.rule_id().clone(),
        )
    });

    PromotionPlan {
        proposals,
        orthogonal_challenges: report.orthogonal_challenges,
        compaction_proposals: report.compaction_proposals,
        alignment_findings: report.alignment_findings,
        preferences: report.preferences,
    }
}

type PlannedPreferenceTransitions = (Vec<(usize, RuleId, PreferenceStatus)>, RuleTransitions);

fn plan_preference_transitions(
    preferences: &[PreferenceRule],
    request: &RulingRequest,
    retirement_gate_status: Option<RetirementGateStatus>,
) -> Result<PlannedPreferenceTransitions, RulingError> {
    if !check_verdict_applies_rule_transitions(request.verdict) {
        return Ok((Vec::new(), RuleTransitions::empty()));
    }

    let target_kind = RuleTransitionKind::for_retirement_gate(retirement_gate_status);
    if let Some(sup_rule) = request.supersedes_rule.as_ref() {
        let targets_winner =
            request.trade_off.as_ref().is_some_and(|study| study.winning_rule() == sup_rule);
        if check_ruling_contradicts_trade_off_winner(request.verdict, targets_winner) {
            return Err(RulingError::ContradictoryRuleTransition {
                rule_id: sup_rule.clone(),
                target: target_kind,
            });
        }
    }

    let mut planned: BTreeMap<usize, (RuleId, PreferenceStatus)> = BTreeMap::new();
    if let Some(study) = &request.trade_off {
        for (idx, rule) in preferences.iter().enumerate() {
            if &rule.rule_id == study.yielding_rule() {
                if !check_preference_transition(rule.status, PreferenceStatus::Superseded) {
                    return Err(RulingError::InvalidPreferenceTransition {
                        rule_id: rule.rule_id.clone(),
                        from: rule.status,
                        to: PreferenceStatus::Superseded,
                    });
                }
                drop(planned.insert(idx, (rule.rule_id.clone(), PreferenceStatus::Superseded)));
            } else if &rule.rule_id == study.winning_rule()
                && rule.status == PreferenceStatus::Contested
            {
                drop(planned.insert(idx, (rule.rule_id.clone(), PreferenceStatus::Active)));
            }
        }
    }

    let mut rule_transitions = RuleTransitions::empty();
    if let Some(sup_rule) = request.supersedes_rule.as_ref() {
        let next_pref_status = target_kind.target_status();
        for (idx, rule) in preferences.iter().enumerate() {
            if &rule.rule_id == sup_rule {
                if !check_preference_transition(rule.status, next_pref_status) {
                    return Err(RulingError::InvalidPreferenceTransition {
                        rule_id: rule.rule_id.clone(),
                        from: rule.status,
                        to: next_pref_status,
                    });
                }
                let _ =
                    planned.entry(idx).or_insert_with(|| (rule.rule_id.clone(), next_pref_status));
            }
        }
        rule_transitions = RuleTransitions::from_singleton(RuleTransition {
            rule_id: sup_rule.clone(),
            target: target_kind,
        });
    }

    let transitions = planned.into_iter().map(|(idx, (id, status))| (idx, id, status)).collect();
    Ok((transitions, rule_transitions))
}

/// Apply an explicit human ruling into `log`, validating causal parent linkage,
/// [`ClaimStatus`] transitions, optional [`MutationExitCheck`] retirement gates,
/// and [`PreferenceStatus`] transitions atomically (fail-closed before mutation).
///
/// # Errors
///
/// Returns [`RulingError`] without mutating `log` or `preferences` when any
/// parent lookup, lifecycle transition, retirement gate, or admission check fails.
pub fn apply_human_ruling(
    log: &mut SignalLog,
    preferences: &mut [PreferenceRule],
    request: RulingRequest,
) -> Result<RulingOutcome, RulingError> {
    let (target_stratum, target_crates, target_tags, prior_status) = log
        .get(request.target_event)
        .zip(log.effective_status(request.target_event))
        .map(|(target, prior)| {
            (
                target.payload().stratum(),
                target.payload().affected_crates().clone(),
                target.payload().linked_tags().clone(),
                prior,
            )
        })
        .ok_or(RulingError::UnknownTargetEvent { target: request.target_event })?;
    let resulting_status = check_human_verdict_status(request.verdict);
    if !check_claim_transition(prior_status, resulting_status) {
        return Err(RulingError::InvalidClaimTransition {
            target: request.target_event,
            from: prior_status,
            to: resulting_status,
        });
    }

    let retirement_gate_status =
        request.retirement_gate.as_ref().map(MutationExitCheck::gate_status);
    if let Some(gate_status) = retirement_gate_status.filter(|status| {
        check_verdict_applies_rule_transitions(request.verdict) && !status.is_satisfied()
    }) {
        return Err(RulingError::RetirementGateUnsatisfied { status: gate_status });
    }

    let (planned_rule_transitions, rule_transitions) =
        plan_preference_transitions(preferences, &request, retirement_gate_status)?;

    let event = SignalEvent::from_human_ruling(
        target_stratum,
        request.commit_oid,
        target_crates,
        target_tags,
        HumanRulingPayload {
            target_event: request.target_event,
            verdict: request.verdict,
            rationale: request.rationale,
            trade_off: request.trade_off,
            rule_transitions: Some(rule_transitions),
        },
    );
    let accepted = log
        .admit(request.event_id, event.clone())
        .map_err(|refusal| RulingError::AdmissionRefused { refusal })?;

    let mut transitioned_rules = Vec::with_capacity(planned_rule_transitions.len());
    for (idx, rule_id, next_status) in planned_rule_transitions {
        preferences[idx].status = next_status;
        transitioned_rules.push((rule_id, next_status));
    }

    Ok(RulingOutcome {
        accepted_event_id: accepted.id(),
        target_event: request.target_event,
        prior_status,
        resulting_status,
        verdict: request.verdict,
        transitioned_rules,
        retirement_gate_status,
        event,
    })
}
