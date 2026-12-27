//! Pure Sans-I/O preference lifecycle, cross-preference alignment, and
//! mutation-gated compaction/retirement domain types for `symbiote-babl`.

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

#[cfg(verus_keep_ghost)]
use vstd::prelude::{Seq, int, use_type_invariant};

use crate::domain::{
    ClaimStatus, PreventionLayer, RationaleText, RuleId, SignalSummary, WorkStratum,
};
use crate::event::{AffectedCrates, CausalParents, LinkedTags, ReproWitness, SignalBody};
use crate::log::SignalLog;
use crate::proofs::{
    check_preference_transition, check_retirement_gate, check_status_applies_rule_transitions,
    verified_preference_transition, verified_retirement_gate,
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

    /// Monotone Verus-verified accumulator for compaction mutation-exit counts.
    ///
    /// Enforces `mutants_killed <= mutants_tested` by construction and proves
    /// that neither `SurvivingMutant` nor `HistoricalBacktest` observations can
    /// reduce `surviving_mutants` or clear a prior survivor back to zero.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
    pub struct MutationEvidenceCounts {
        mutants_tested: u32,
        mutants_killed: u32,
    }

    impl MutationEvidenceCounts {
        #[verifier::type_invariant]
        closed spec fn inv(self) -> bool {
            self.mutants_killed <= self.mutants_tested
        }

        /// Spec accessor for the total tested mutant count.
        pub closed spec fn spec_tested(self) -> u32 {
            self.mutants_tested
        }

        /// Spec accessor for the killed mutant count.
        pub closed spec fn spec_killed(self) -> u32 {
            self.mutants_killed
        }

        /// Spec accessor for surviving mutants (`tested - killed`).
        pub open spec fn spec_surviving(self) -> int {
            (self.spec_tested() as int) - (self.spec_killed() as int)
        }

        /// Spec step recording one tested evidence item (`killed == true` iff killed cleanly).
        pub closed spec fn spec_record_evidence(self, killed: bool) -> Self {
            if self.mutants_tested < u32::MAX {
                Self {
                    mutants_tested: (self.mutants_tested + 1) as u32,
                    mutants_killed: if killed {
                        (self.mutants_killed + 1) as u32
                    } else {
                        self.mutants_killed
                    },
                }
            } else if killed {
                self
            } else if self.mutants_killed == u32::MAX {
                Self {
                    mutants_tested: u32::MAX,
                    mutants_killed: (u32::MAX - 1) as u32,
                }
            } else {
                self
            }
        }

        /// Spec step recording one `HistoricalBacktest` observation.
        pub open spec fn spec_record_backtest(
            self,
            pre_fix_caught: bool,
            post_fix_false_positives: u32,
        ) -> Self {
            self.spec_record_evidence(
                crate::proofs::spec_clean_backtest_catch(
                    pre_fix_caught,
                    post_fix_false_positives,
                ),
            )
        }

        /// Spec step recording one `SurvivingMutant` observation.
        pub open spec fn spec_record_surviving_mutant(self) -> Self {
            self.spec_record_evidence(false)
        }

        /// Verus-verified implementation of [`MutationEvidenceCounts::empty`].
        #[must_use]
        pub(crate) const fn verified_empty() -> (out: Self)
            ensures
                out.spec_tested() == 0u32,
                out.spec_killed() == 0u32,
                out.spec_surviving() == 0,
        {
            Self { mutants_tested: 0, mutants_killed: 0 }
        }

        /// Verus-verified implementation of [`MutationEvidenceCounts::try_new`].
        #[must_use]
        pub(crate) const fn verified_try_new(
            mutants_tested: u32,
            mutants_killed: u32,
        ) -> (out: Option<Self>)
            ensures
                match out {
                    Some(counts) => {
                        mutants_killed <= mutants_tested
                            && counts.spec_tested() == mutants_tested
                            && counts.spec_killed() == mutants_killed
                            && counts.spec_surviving()
                                == (mutants_tested as int) - (mutants_killed as int)
                    }
                    None => mutants_killed > mutants_tested,
                },
        {
            if mutants_killed <= mutants_tested {
                Some(Self { mutants_tested, mutants_killed })
            } else {
                None
            }
        }

        /// Verus-verified implementation of [`MutationEvidenceCounts::mutants_tested`].
        #[must_use]
        pub(crate) const fn verified_mutants_tested(self) -> (res: u32)
            ensures
                res == self.spec_tested(),
        {
            self.mutants_tested
        }

        /// Verus-verified implementation of [`MutationEvidenceCounts::mutants_killed`].
        #[must_use]
        pub(crate) const fn verified_mutants_killed(self) -> (res: u32)
            ensures
                res == self.spec_killed(),
                res <= self.spec_tested(),
        {
            proof {
                use_type_invariant(&self);
            }
            self.mutants_killed
        }

        /// Verus-verified implementation of [`MutationEvidenceCounts::surviving_mutants`].
        #[must_use]
        pub(crate) const fn verified_surviving_mutants(self) -> (res: u32)
            ensures
                res as int == self.spec_surviving(),
                res <= self.spec_tested(),
        {
            proof {
                use_type_invariant(&self);
            }
            self.mutants_tested - self.mutants_killed
        }

        #[must_use]
        const fn verified_record_evidence(self, killed: bool) -> (out: Self)
            ensures
                out == self.spec_record_evidence(killed),
                out.spec_tested() >= self.spec_tested(),
                self.spec_tested() < u32::MAX ==> (
                    out.spec_tested() == self.spec_tested() + 1
                    && out.spec_killed() == self.spec_killed() + (if killed { 1int } else { 0int })
                ),
                out.spec_surviving() >= self.spec_surviving(),
                self.spec_surviving() > 0 ==> out.spec_surviving() > 0,
                !killed ==> out.spec_surviving() > 0,
        {
            proof {
                use_type_invariant(&self);
            }
            if self.mutants_tested < u32::MAX {
                let next_killed = if killed {
                    self.mutants_killed + 1
                } else {
                    self.mutants_killed
                };
                Self { mutants_tested: self.mutants_tested + 1, mutants_killed: next_killed }
            } else if killed {
                self
            } else if self.mutants_killed == u32::MAX {
                Self { mutants_tested: u32::MAX, mutants_killed: u32::MAX - 1 }
            } else {
                self
            }
        }

        /// Verus-verified implementation of [`MutationEvidenceCounts::record_backtest`].
        #[must_use]
        pub(crate) const fn verified_record_backtest(
            self,
            pre_fix_caught: bool,
            post_fix_false_positives: u32,
        ) -> (out: Self)
            ensures
                out == self.spec_record_backtest(pre_fix_caught, post_fix_false_positives),
                out.spec_tested() >= self.spec_tested(),
                self.spec_tested() < u32::MAX ==> (
                    out.spec_tested() == self.spec_tested() + 1
                    && out.spec_killed() == self.spec_killed()
                        + (if crate::proofs::spec_clean_backtest_catch(
                            pre_fix_caught,
                            post_fix_false_positives,
                        ) { 1int } else { 0int })
                ),
                out.spec_surviving() >= self.spec_surviving(),
                self.spec_surviving() > 0 ==> out.spec_surviving() > 0,
                !crate::proofs::spec_clean_backtest_catch(
                    pre_fix_caught,
                    post_fix_false_positives,
                ) ==> out.spec_surviving() > 0,
        {
            let clean = crate::proofs::verified_clean_backtest_catch(
                pre_fix_caught,
                post_fix_false_positives,
            );
            self.verified_record_evidence(clean)
        }

        /// Verus-verified implementation of [`MutationEvidenceCounts::record_surviving_mutant`].
        #[must_use]
        pub(crate) const fn verified_record_surviving_mutant(self) -> (out: Self)
            ensures
                out == self.spec_record_surviving_mutant(),
                out.spec_tested() >= self.spec_tested(),
                self.spec_tested() < u32::MAX ==> (
                    out.spec_tested() == self.spec_tested() + 1
                    && out.spec_killed() == self.spec_killed()
                ),
                out.spec_surviving() >= self.spec_surviving(),
                out.spec_surviving() > 0,
        {
            self.verified_record_evidence(false)
        }
    }

    /// Spec fold of an arbitrary sequence of `HistoricalBacktest` observations over `counts`.
    #[cfg(verus_keep_ghost)]
    pub open spec fn spec_fold_backtests(
        counts: MutationEvidenceCounts,
        backtests: Seq<(bool, u32)>,
    ) -> MutationEvidenceCounts
        decreases backtests.len(),
    {
        if backtests.len() == 0 {
            counts
        } else {
            let last = backtests.last();
            spec_fold_backtests(counts, backtests.drop_last())
                .spec_record_backtest(last.0, last.1)
        }
    }

    /// Proof that recording a `SurvivingMutant` and a `HistoricalBacktest` commutes
    /// whenever counters have room (`tested <= u32::MAX - 2`), so event order cannot
    /// change the accumulated counts or resulting retirement gate verdict.
    #[cfg(verus_keep_ghost)]
    pub proof fn lemma_mutation_evidence_order_invariant(
        counts: MutationEvidenceCounts,
        pre_fix_caught: bool,
        post_fix_false_positives: u32,
    )
        requires
            counts.spec_killed() <= counts.spec_tested(),
            counts.spec_tested() <= u32::MAX - 2,
        ensures
            counts
                .spec_record_surviving_mutant()
                .spec_record_backtest(pre_fix_caught, post_fix_false_positives)
                == counts
                    .spec_record_backtest(pre_fix_caught, post_fix_false_positives)
                    .spec_record_surviving_mutant(),
    {}

    /// Inductive proof that once a surviving mutant is present (`surviving > 0`),
    /// no subsequent sequence of `HistoricalBacktest` observations (clean or unclean,
    /// of any length) can ever reduce `surviving_mutants` to zero or satisfy the
    /// retirement gate.
    #[cfg(verus_keep_ghost)]
    pub proof fn lemma_backtests_never_clear_surviving_mutants(
        replacement: PreventionLayer,
        retired: PreventionLayer,
        counts: MutationEvidenceCounts,
        backtests: Seq<(bool, u32)>,
    )
        requires
            counts.spec_killed() <= counts.spec_tested(),
            counts.spec_surviving() > 0,
        ensures
            spec_fold_backtests(counts, backtests).spec_killed()
                <= spec_fold_backtests(counts, backtests).spec_tested(),
            spec_fold_backtests(counts, backtests).spec_surviving() >= counts.spec_surviving(),
            spec_fold_backtests(counts, backtests).spec_surviving() > 0,
            !crate::proofs::spec_retirement_gate(
                replacement,
                retired,
                spec_fold_backtests(counts, backtests).spec_tested(),
                spec_fold_backtests(counts, backtests).spec_killed(),
            )
            .spec_is_satisfied(),
        decreases backtests.len(),
    {
        if backtests.len() > 0 {
            let prefix = backtests.drop_last();
            lemma_backtests_never_clear_surviving_mutants(replacement, retired, counts, prefix);
        }
    }

    /// Proof that recording a `SurvivingMutant` from any valid `MutationEvidenceCounts`
    /// followed by any sequence of `HistoricalBacktest` observations always leaves
    /// `surviving_mutants > 0` and blocks `spec_retirement_gate`.
    #[cfg(verus_keep_ghost)]
    pub proof fn lemma_surviving_mutant_blocks_retirement_after_backtests(
        replacement: PreventionLayer,
        retired: PreventionLayer,
        counts: MutationEvidenceCounts,
        backtests: Seq<(bool, u32)>,
    )
        requires
            counts.spec_killed() <= counts.spec_tested(),
        ensures
            spec_fold_backtests(counts.spec_record_surviving_mutant(), backtests)
                .spec_surviving()
                > 0,
            !crate::proofs::spec_retirement_gate(
                replacement,
                retired,
                spec_fold_backtests(counts.spec_record_surviving_mutant(), backtests).spec_tested(),
                spec_fold_backtests(counts.spec_record_surviving_mutant(), backtests).spec_killed(),
            )
            .spec_is_satisfied(),
    {
        let after_mutant = counts.spec_record_surviving_mutant();
        lemma_backtests_never_clear_surviving_mutants(replacement, retired, after_mutant, backtests);
    }
}

impl MutationEvidenceCounts {
    /// Construct empty mutation evidence counts (`0` tested, `0` killed).
    #[must_use]
    pub const fn empty() -> Self {
        Self::verified_empty()
    }

    /// Construct validated mutation evidence counts, failing closed when
    /// `mutants_killed > mutants_tested`.
    #[must_use]
    pub const fn try_new(mutants_tested: u32, mutants_killed: u32) -> Option<Self> {
        Self::verified_try_new(mutants_tested, mutants_killed)
    }

    /// Return the total number of tested mutants or backtest observations.
    #[must_use]
    pub const fn mutants_tested(self) -> u32 {
        self.verified_mutants_tested()
    }

    /// Return the number of killed mutants or clean backtest catches.
    #[must_use]
    pub const fn mutants_killed(self) -> u32 {
        self.verified_mutants_killed()
    }

    /// Return the number of surviving mutants (`mutants_tested - mutants_killed`).
    #[must_use]
    pub const fn surviving_mutants(self) -> u32 {
        self.verified_surviving_mutants()
    }

    /// Accumulate one `HistoricalBacktest` witness observation monotonically.
    #[must_use]
    pub const fn record_backtest(
        self,
        pre_fix_caught: bool,
        post_fix_false_positives: u32,
    ) -> Self {
        self.verified_record_backtest(pre_fix_caught, post_fix_false_positives)
    }

    /// Accumulate one `SurvivingMutant` witness observation monotonically.
    #[must_use]
    pub const fn record_surviving_mutant(self) -> Self {
        self.verified_record_surviving_mutant()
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
/// agreeing human rulings (`ClaimStatus::Accepted` or `ClaimStatus::Superseded`)
/// immediately update every rule's [`PreferenceStatus`].
///
/// Non-agreeing human rulings (`ClaimStatus::Rejected`, `ClaimStatus::Proposed` from
/// `Deferred`, or `ClaimStatus::Contested`) retain any attached [`crate::TradeOffCaseStudy`]
/// in the log as a note without changing preference states, including when replaying
/// existing logs that contain such rulings.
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
                if !check_status_applies_rule_transitions(accepted.payload().status()) {
                    continue;
                }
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
                if let Some(explicit) = &ruling.rule_transitions {
                    for transition in explicit.as_slice() {
                        if let Some(&idx) = index.get(&transition.rule_id) {
                            apply_rule_transition(
                                &mut resolved[idx],
                                transition.target.target_status(),
                            );
                        }
                    }
                } else {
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

pub(crate) fn bounded_rule_id(raw: &str) -> Option<RuleId> {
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
    RuleId::try_new(cleaned).ok()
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
    SignalSummary::try_new(String::from(cleaned.trim())).ok()
}

fn build_compaction_proposal(
    stronger: &PreferenceRule,
    weaker: &PreferenceRule,
    log: &SignalLog,
) -> Option<CompactionProposal> {
    let mut witness: Option<ReproWitness> = None;
    let mut parent_ids: BTreeSet<symbiote_event_log::EventId> = BTreeSet::new();
    let mut counts = MutationEvidenceCounts::empty();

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
                    counts = counts.record_backtest(*pre_fix_caught, *post_fix_false_positives);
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
                    counts = counts.record_surviving_mutant();
                }
            }
            SignalBody::PreferenceTension(_) | SignalBody::HumanRuling(_) => {}
        }
    }

    let mutants_tested = counts.mutants_tested();
    let mutants_killed = counts.mutants_killed();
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
    let proposal_id = bounded_rule_id(&format!(
        "compact:{}:retires:{}",
        stronger.rule_id.as_str(),
        weaker.rule_id.as_str()
    ));
    let summary = bounded_summary(&format!(
        "Retire `{}` ({}) superseded by `{}` ({})",
        weaker.rule_id.as_str(),
        weaker.layer.as_str(),
        stronger.rule_id.as_str(),
        stronger.layer.as_str(),
    ));
    let rationale = RationaleText::try_new(format!(
        "Rule `{}` at `{}` strictly supersedes `{}` at `{}` on topic `{}`; retirement gate is `{}` (mutants_killed={}/{}).",
        stronger.rule_id.as_str(),
        stronger.layer.as_str(),
        weaker.rule_id.as_str(),
        weaker.layer.as_str(),
        stronger.topic.as_str(),
        gate_status.as_str(),
        mutants_killed,
        mutants_tested,
    ))
    .ok();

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
        let unresolved = matches!(
            log.effective_status(tension_id),
            Some(ClaimStatus::Contested | ClaimStatus::Proposed)
        );
        if unresolved {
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
