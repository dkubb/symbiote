//! Pure Sans-I/O preference lifecycle, cross-preference alignment, and
//! mutation-gated compaction/retirement domain types for `symbiote-babl`.

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use crate::domain::{
    ClaimStatus, PreventionLayer, RationaleText, RuleId, SignalSummary, WorkStratum,
};
use crate::event::{AffectedCrates, CausalParents, LinkedTags, ReproWitness, SignalBody};
use crate::log::SignalLog;
use crate::proofs::{
    check_preference_transition, check_retirement_gate, verified_preference_transition,
    verified_retirement_gate,
};

/// Closed four-state lifecycle classification of a preference rule in the prose union.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PreferenceStatus {
    /// Active rule governing alignment ranking and engineering nudges.
    #[verin(wire = "active")]
    Active,
    /// Rule currently under active tension with another preference or foreign pack.
    #[verin(wire = "contested")]
    Contested,
    /// Absorbing terminal state for a rule replaced by a newer or stronger rule.
    #[verin(wire = "superseded")]
    Superseded,
    /// Absorbing terminal state for a rule compacted away after verified mutation exit checks.
    #[verin(wire = "retired")]
    Retired,
}

/// Closed five-state mutation-exit-check verdict gating compaction and retirement.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum RetirementGateStatus {
    /// Replacement is strictly stronger and killed every tested mutant (`mutants_tested > 0`).
    #[verin(wire = "satisfied")]
    Satisfied,
    /// No mutation testing evidence has been supplied yet (`mutants_tested == 0`).
    #[verin(wire = "pending_mutation_evidence")]
    PendingMutationEvidence,
    /// One or more mutants survived under the candidate replacement (`mutants_killed < mutants_tested`).
    #[verin(wire = "surviving_mutants_remain")]
    SurvivingMutantsRemain,
    /// Replacement layer is not strictly stronger than the retired layer.
    #[verin(wire = "replacement_not_stronger")]
    ReplacementNotStronger,
    /// Reported killed count exceeded tested mutant count (`mutants_killed > mutants_tested`).
    #[verin(wire = "invalid_mutation_counts")]
    InvalidMutationCounts,
}

/// Closed three-variant classification of a cross-preference alignment finding.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PreferenceAlignmentKind {
    /// An active rule at a strictly stronger prevention layer supersedes a weaker active rule.
    #[verin(wire = "superseded_by_stronger_layer")]
    SupersededByStrongerLayer,
    /// Two active rules govern the same topic at the same prevention layer.
    #[verin(wire = "duplicate_at_same_layer")]
    DuplicateAtSameLayer,
    /// An unresolved `Contested` preference tension links two rules in the causal log.
    #[verin(wire = "active_tension")]
    ActiveTension,
}

verin::verus! {
    impl PreferenceStatus {
        /// Spec predicate identifying absorbing terminal preference states.
        pub open spec fn spec_is_terminal(self) -> bool {
            matches!(self, Self::Superseded | Self::Retired)
        }

        /// Spec predicate identifying active preference rules that govern alignment ranking.
        pub open spec fn spec_is_active(self) -> bool {
            matches!(self, Self::Active)
        }

        /// Return `true` iff this preference state is absorbing (`Superseded` or `Retired`).
        #[must_use]
        pub const fn is_terminal(self) -> (res: bool)
            ensures
                res == self.spec_is_terminal(),
        {
            matches!(self, Self::Superseded | Self::Retired)
        }

        /// Return `true` iff this preference rule currently governs alignment ranking.
        #[must_use]
        pub const fn is_active(self) -> (res: bool)
            ensures
                res == self.spec_is_active(),
        {
            matches!(self, Self::Active)
        }

        /// Return `true` iff transitioning directly from `self` to `next` is permitted.
        #[must_use]
        pub const fn can_transition_to(self, next: Self) -> (res: bool)
            ensures
                res == crate::proofs::spec_preference_transition(self, next),
                self.spec_is_terminal() ==> !res,
                (self == next) ==> !res,
        {
            verified_preference_transition(self, next)
        }
    }

    impl RetirementGateStatus {
        /// Spec predicate identifying a satisfied retirement mutation exit gate.
        pub open spec fn spec_is_satisfied(self) -> bool {
            matches!(self, Self::Satisfied)
        }

        /// Return `true` iff retirement is authorized by verified mutation exit evidence.
        #[must_use]
        pub const fn is_satisfied(self) -> (res: bool)
            ensures
                res == self.spec_is_satisfied(),
        {
            matches!(self, Self::Satisfied)
        }
    }
}

/// Typed mutation-exit-check evidence required before retiring a superseded guardrail or rule.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(deny_unknown_fields))]
pub struct MutationExitCheck {
    /// Stronger [`PreventionLayer`] replacing the retired check or prose rule.
    pub replacement_layer: PreventionLayer,
    /// Weaker [`PreventionLayer`] being retired or compacted away.
    pub retired_layer: PreventionLayer,
    /// Total mutants executed to verify the replacement guardrail.
    pub mutants_tested: u32,
    /// Mutants killed by the replacement guardrail alone.
    pub mutants_killed: u32,
    /// Optional reproducible mutation or backtest witness backing this check.
    #[cfg_attr(feature = "serde", serde(default, skip_serializing_if = "Option::is_none"))]
    pub witness: Option<ReproWitness>,
}

impl MutationExitCheck {
    /// Evaluate the Verus-verified [`RetirementGateStatus`] of this exit check.
    #[must_use]
    pub const fn gate_status(&self) -> RetirementGateStatus {
        check_retirement_gate(
            self.replacement_layer,
            self.retired_layer,
            self.mutants_tested,
            self.mutants_killed,
        )
    }

    /// Return `true` iff this mutation exit check satisfies retirement authorization.
    #[must_use]
    pub const fn is_satisfied(&self) -> bool {
        verified_retirement_gate(
            self.replacement_layer,
            self.retired_layer,
            self.mutants_tested,
            self.mutants_killed,
        )
        .is_satisfied()
    }
}

/// Pure domain representation of one preference or tool rule from the full prose union.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(deny_unknown_fields))]
pub struct PreferenceRule {
    /// Canonical rule identifier across `spec/PREFERENCES.md` and deterministic tools.
    pub rule_id: RuleId,
    /// Bounded single-line title of the rule.
    pub title: SignalSummary,
    /// Governing [`WorkStratum`] for this rule.
    pub stratum: WorkStratum,
    /// Enforcement [`PreventionLayer`] currently backing this rule.
    pub layer: PreventionLayer,
    /// Current lifecycle [`PreferenceStatus`] of this rule.
    pub status: PreferenceStatus,
    /// Normalized topic key grouping rules that govern the same invariant family.
    pub topic: RuleId,
    /// Workspace crates explicitly bound to this rule (empty means workspace-wide).
    pub affected_crates: AffectedCrates,
    /// Gherkin requirement tags explicitly bound to this rule.
    pub linked_tags: LinkedTags,
    /// Optional older [`RuleId`] explicitly declared as superseded by this rule.
    #[cfg_attr(feature = "serde", serde(default, skip_serializing_if = "Option::is_none"))]
    pub supersedes_rule: Option<RuleId>,
}

/// Inspectable alignment finding emitted by cross-preference union checks.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(deny_unknown_fields))]
pub struct PreferenceAlignmentFinding {
    /// Classification of the cross-preference alignment finding.
    pub kind: PreferenceAlignmentKind,
    /// Stronger, winning, or primary [`RuleId`].
    pub primary_rule: RuleId,
    /// Weaker, duplicate, or competing [`RuleId`].
    pub secondary_rule: RuleId,
    /// Governing [`WorkStratum`] for this finding.
    pub stratum: WorkStratum,
    /// Bounded single-line summary explaining the alignment issue.
    pub summary: SignalSummary,
}

/// Paired compaction or retirement proposal gated by [`MutationExitCheck`].
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(deny_unknown_fields))]
pub struct CompactionProposal {
    /// Deterministic proposal identifier for this compaction candidate.
    pub proposal_id: RuleId,
    /// Stronger [`RuleId`] superseding the older check or prose rule.
    pub superseding_rule: RuleId,
    /// Older [`RuleId`] nominated for compaction or retirement.
    pub retiring_rule: RuleId,
    /// Stronger [`PreventionLayer`] providing the replacement guarantee.
    pub replacement_layer: PreventionLayer,
    /// Weaker [`PreventionLayer`] being retired.
    pub retired_layer: PreventionLayer,
    /// Governing [`WorkStratum`].
    pub stratum: WorkStratum,
    /// Verified fail-closed [`RetirementGateStatus`] computed from `mutation_exit_check`.
    pub gate_status: RetirementGateStatus,
    /// Mutation-exit-check evidence required before retirement can be accepted.
    pub mutation_exit_check: MutationExitCheck,
    /// Causal parent `EventId`s linking this compaction proposal to logged evidence.
    pub causal_parents: CausalParents,
    /// Bounded single-line summary of the compaction proposal.
    pub summary: SignalSummary,
    /// Bounded rationale explaining why retirement is proposed and what gate remains.
    pub rationale: RationaleText,
}

/// Extract structured rule transition markers (`[supersedes=<id>]` or `[retires=<id>]`)
/// from a human ruling rationale string.
pub(crate) fn extract_ruling_rule_markers(rationale: &str) -> Vec<(RuleId, PreferenceStatus)> {
    let mut out = Vec::new();
    for (prefix, target_status) in
        [("[supersedes=", PreferenceStatus::Superseded), ("[retires=", PreferenceStatus::Retired)]
    {
        let mut cursor = rationale;
        while let Some(pos) = cursor.find(prefix) {
            let after = &cursor[pos + prefix.len()..];
            let Some(end) = after.find(']') else {
                break;
            };
            if let Ok(rule_id) = RuleId::try_new(String::from(&after[..end])) {
                out.push((rule_id, target_status));
            }
            cursor = &after[end + 1..];
        }
    }
    out
}

fn apply_rule_transition(rule: &mut PreferenceRule, next: PreferenceStatus) {
    if check_preference_transition(rule.status, next) {
        rule.status = next;
    }
}

/// Replay `log` over `rules` in causal admission order so contested tensions and
/// explicit human rulings immediately update every rule's [`PreferenceStatus`].
#[must_use]
pub fn resolve_preference_states(rules: &[PreferenceRule], log: &SignalLog) -> Vec<PreferenceRule> {
    let mut resolved = rules.to_vec();
    let mut index: BTreeMap<RuleId, usize> = BTreeMap::new();
    for (idx, rule) in resolved.iter().enumerate() {
        let _ = index.insert(rule.rule_id.clone(), idx);
    }

    for accepted in log.accepted() {
        match accepted.payload().body() {
            SignalBody::PreferenceTension(tension) => {
                if let Some(&i) = index.get(tension.first_rule()) {
                    apply_rule_transition(&mut resolved[i], PreferenceStatus::Contested);
                }
                if let Some(&j) = index.get(tension.second_rule()) {
                    apply_rule_transition(&mut resolved[j], PreferenceStatus::Contested);
                }
            }
            SignalBody::HumanRuling(ruling) => {
                if let Some(study) = &ruling.trade_off {
                    if let Some(&win_idx) = index.get(study.winning_rule()) {
                        apply_rule_transition(&mut resolved[win_idx], PreferenceStatus::Active);
                    }
                    if let Some(&yield_idx) = index.get(study.yielding_rule()) {
                        apply_rule_transition(
                            &mut resolved[yield_idx],
                            PreferenceStatus::Superseded,
                        );
                    }
                }
                if accepted.payload().status() == ClaimStatus::Accepted {
                    for (rule_id, target_status) in
                        extract_ruling_rule_markers(ruling.rationale.as_str())
                    {
                        if let Some(&idx) = index.get(&rule_id) {
                            apply_rule_transition(&mut resolved[idx], target_status);
                        }
                    }
                }
            }
            SignalBody::Observation(_) | SignalBody::Proposal(_) => {}
        }
    }

    resolved
}

pub(crate) fn bounded_rule_id(raw: &str, fallback: &str) -> Option<RuleId> {
    let mut cleaned = String::new();
    for ch in raw.chars() {
        if cleaned.len() >= 128 {
            break;
        }
        if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.' | ':' | '/') {
            cleaned.push(ch);
        } else {
            cleaned.push('-');
        }
    }
    let candidate = if cleaned.is_empty() { String::from(fallback) } else { cleaned };
    RuleId::try_new(candidate).ok()
}

pub(crate) fn bounded_summary(raw: &str) -> Option<SignalSummary> {
    let mut cleaned = String::new();
    for ch in raw.chars() {
        let normalized = if ch.is_control() { ' ' } else { ch };
        if cleaned.len() + normalized.len_utf8() > 512 {
            break;
        }
        cleaned.push(normalized);
    }
    let trimmed = cleaned.trim();
    let candidate = if trimmed.is_empty() { "babl signal" } else { trimmed };
    SignalSummary::try_new(String::from(candidate)).ok()
}

pub(crate) fn bounded_rationale(raw: &str) -> Option<RationaleText> {
    let mut out = String::new();
    for ch in raw.chars() {
        if out.len() + ch.len_utf8() > 4096 {
            break;
        }
        out.push(ch);
    }
    let trimmed = out.trim();
    let candidate = if trimmed.is_empty() { "babl rationale" } else { trimmed };
    RationaleText::try_new(String::from(candidate)).ok()
}

fn build_compaction_proposal(
    stronger: &PreferenceRule,
    weaker: &PreferenceRule,
    log: &SignalLog,
) -> Option<CompactionProposal> {
    let mut witness: Option<ReproWitness> = None;
    let mut parent_ids: BTreeSet<symbiote_event_log::EventId> = BTreeSet::new();
    let mut mutants_tested = 0u32;
    let mut mutants_killed = 0u32;

    for accepted in log.accepted() {
        match accepted.payload().body() {
            SignalBody::Proposal(prop) => {
                if prop.rule_id() == &stronger.rule_id
                    && let Some(ReproWitness::HistoricalBacktest {
                        pre_fix_caught,
                        post_fix_false_positives,
                        ..
                    }) = prop.witness()
                {
                    let _ = parent_ids.insert(accepted.id());
                    witness = prop.witness().cloned();
                    mutants_tested = 1;
                    mutants_killed = u32::from(*pre_fix_caught && *post_fix_false_positives == 0);
                }
            }
            SignalBody::Observation(obs) => {
                let crate_matches = weaker.affected_crates.is_empty()
                    || accepted
                        .payload()
                        .affected_crates()
                        .as_slice()
                        .iter()
                        .any(|c| weaker.affected_crates.contains(c));
                if matches!(obs.witness, Some(ReproWitness::SurvivingMutant { .. }))
                    && crate_matches
                {
                    let _ = parent_ids.insert(accepted.id());
                    witness.clone_from(&obs.witness);
                    mutants_tested = mutants_tested.saturating_add(1);
                }
            }
            SignalBody::PreferenceTension(_) | SignalBody::HumanRuling(_) => {}
        }
    }

    let mutation_exit_check = MutationExitCheck {
        replacement_layer: stronger.layer,
        retired_layer: weaker.layer,
        mutants_tested,
        mutants_killed,
        witness,
    };
    let gate_status = mutation_exit_check.gate_status();
    let parent_vec: Vec<_> =
        parent_ids.into_iter().take(crate::domain::MAX_CAUSAL_PARENTS).collect();
    let causal_parents = CausalParents::try_new(parent_vec).unwrap_or_default();
    let proposal_id = bounded_rule_id(
        &format!("compact:{}:retires:{}", stronger.rule_id.as_str(), weaker.rule_id.as_str()),
        "compact:rule",
    );
    let summary = bounded_summary(&format!(
        "Retire `{}` ({}) superseded by `{}` ({})",
        weaker.rule_id.as_str(),
        weaker.layer.as_str(),
        stronger.rule_id.as_str(),
        stronger.layer.as_str(),
    ));
    let rationale = bounded_rationale(&format!(
        "Rule `{}` at `{}` strictly supersedes `{}` at `{}` on topic `{}`; retirement gate is `{}` (mutants_killed={}/{}).",
        stronger.rule_id.as_str(),
        stronger.layer.as_str(),
        weaker.rule_id.as_str(),
        weaker.layer.as_str(),
        stronger.topic.as_str(),
        gate_status.as_str(),
        mutants_killed,
        mutants_tested,
    ));

    let stratum = if stronger.stratum.rank() >= weaker.stratum.rank() {
        stronger.stratum
    } else {
        weaker.stratum
    };

    proposal_id.zip(summary).zip(rationale).map(|((proposal_id, summary), rationale)| {
        CompactionProposal {
            proposal_id,
            superseding_rule: stronger.rule_id.clone(),
            retiring_rule: weaker.rule_id.clone(),
            replacement_layer: stronger.layer,
            retired_layer: weaker.layer,
            stratum,
            gate_status,
            mutation_exit_check,
            causal_parents,
            summary,
            rationale,
        }
    })
}

fn push_supersession_pair(
    stronger: &PreferenceRule,
    weaker: &PreferenceRule,
    log: &SignalLog,
    findings: &mut Vec<PreferenceAlignmentFinding>,
    compactions: &mut Vec<CompactionProposal>,
) {
    findings.extend(
        bounded_summary(&format!(
            "`{}` ({}) supersedes weaker active rule `{}` ({}) on topic `{}`",
            stronger.rule_id.as_str(),
            stronger.layer.as_str(),
            weaker.rule_id.as_str(),
            weaker.layer.as_str(),
            stronger.topic.as_str(),
        ))
        .map(|summary| PreferenceAlignmentFinding {
            kind: PreferenceAlignmentKind::SupersededByStrongerLayer,
            primary_rule: stronger.rule_id.clone(),
            secondary_rule: weaker.rule_id.clone(),
            stratum: stronger.stratum,
            summary,
        }),
    );
    compactions.extend(build_compaction_proposal(stronger, weaker, log));
}

/// Evaluate cross-preference alignment across `resolved_rules` and `log`, returning
/// deterministic alignment findings and paired mutation-gated [`CompactionProposal`]s.
#[must_use]
pub fn check_cross_preference_alignment(
    resolved_rules: &[PreferenceRule],
    log: &SignalLog,
) -> (Vec<PreferenceAlignmentFinding>, Vec<CompactionProposal>) {
    let mut findings = Vec::new();
    let mut compactions = Vec::new();

    let active: Vec<&PreferenceRule> =
        resolved_rules.iter().filter(|rule| rule.status.is_active()).collect();

    for (i, left) in active.iter().enumerate() {
        for right in active.iter().skip(i + 1) {
            let explicit_left_supersedes = left.supersedes_rule.as_ref() == Some(&right.rule_id);
            let explicit_right_supersedes = right.supersedes_rule.as_ref() == Some(&left.rule_id);
            let same_topic = left.topic == right.topic;
            if !same_topic && !explicit_left_supersedes && !explicit_right_supersedes {
                continue;
            }
            if left.layer.is_stronger_than(right.layer) {
                push_supersession_pair(left, right, log, &mut findings, &mut compactions);
            } else if right.layer.is_stronger_than(left.layer) {
                push_supersession_pair(right, left, log, &mut findings, &mut compactions);
            } else {
                let (primary, secondary) =
                    if left.rule_id <= right.rule_id { (*left, *right) } else { (*right, *left) };
                findings.extend(
                    bounded_summary(&format!(
                        "Active rules `{}` and `{}` overlap at `{}` on topic `{}`",
                        primary.rule_id.as_str(),
                        secondary.rule_id.as_str(),
                        primary.layer.as_str(),
                        primary.topic.as_str(),
                    ))
                    .map(|summary| PreferenceAlignmentFinding {
                        kind: PreferenceAlignmentKind::DuplicateAtSameLayer,
                        primary_rule: primary.rule_id.clone(),
                        secondary_rule: secondary.rule_id.clone(),
                        stratum: primary.stratum,
                        summary,
                    }),
                );
            }
        }
    }

    for (tension_id, tension) in log.contested_tensions() {
        let resolved_by_ruling = log.accepted().iter().any(|acc| {
            matches!(
                acc.payload().body(),
                SignalBody::HumanRuling(r)
                    if r.target_event == tension_id && r.verdict.is_decisive()
            )
        });
        if !resolved_by_ruling {
            findings.extend(
                bounded_summary(&format!(
                    "Unresolved contested tension between `{}` and `{}` at {}",
                    tension.first_rule().as_str(),
                    tension.second_rule().as_str(),
                    tension.stratum().as_str(),
                ))
                .map(|summary| PreferenceAlignmentFinding {
                    kind: PreferenceAlignmentKind::ActiveTension,
                    primary_rule: tension.first_rule().clone(),
                    secondary_rule: tension.second_rule().clone(),
                    stratum: tension.stratum(),
                    summary,
                }),
            );
        }
    }

    findings.sort_by_key(|f| (f.kind, f.primary_rule.clone(), f.secondary_rule.clone()));
    compactions.sort_by_key(|c| c.proposal_id.clone());
    (findings, compactions)
}

#[cfg(test)]
#[path = "../tests/unit/preference.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/preference.rs"]
mod proptests;
