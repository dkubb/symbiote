//! Typed `SignalEvent` payloads, repro witnesses, preference tensions, and trade-off case studies.

use alloc::vec::Vec;
use core::fmt;

use symbiote_event_log::{CausalRecord, EventId};
use symbiote_kernel::ArtifactDigest;
use thiserror::Error;
#[cfg(verus_keep_ghost)]
use vstd::laws_eq::obeys_concrete_eq;
#[cfg(verus_keep_ghost)]
use vstd::prelude::{Seq, View, int, use_type_invariant};

use crate::domain::{
    ClaimStatus, CrateName, FormatVersion, GitOid, HumanVerdict, MAX_AFFECTED_CRATES,
    MAX_CAUSAL_PARENTS, MAX_LINKED_TAGS, MAX_RULE_TRANSITIONS, MutantSpec, PreventionLayer,
    RationaleText, RequirementTag, RuleId, SignalSource, SignalSummary, UnsupportedFormatVersion,
    WorkStratum,
};
use crate::preference::{PreferenceStatus, RetirementGateStatus};
use crate::proofs::{
    check_body_status_compatible, check_clean_backtest_catch, check_layer_supersedes,
    check_source_allows_status, check_verdict_applies_rule_transitions,
};

/// Closed four-variant discriminator classifying a [`SignalBody`].
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SignalBodyKind {
    /// Machine observation or inferred failure cluster.
    #[verin(wire = "observation")]
    Observation,
    /// Guardrail or compaction proposal along the prevention ladder.
    #[verin(wire = "proposal")]
    Proposal,
    /// Active tension between two distinct competing rules.
    #[verin(wire = "preference_tension")]
    PreferenceTension,
    /// Explicit human ruling referencing a causal parent signal.
    #[verin(wire = "human_ruling")]
    HumanRuling,
}

verin::verus! {
    /// Fail-closed validation error returned when constructing a [`BoundedUniqueList`].
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum BoundedListError {
        /// Element count exceeded the static capacity bound `MAX`.
        TooManyElements {
            /// Element count supplied.
            found: usize,
            /// Maximum permitted element count.
            max: usize,
        },
        /// Input contained a duplicate element.
        DuplicateElement {
            /// First duplicate element index encountered.
            index: usize,
        },
    }

    /// Verus-verified bounded, duplicate-free ordered list capped at `MAX` elements.
    #[derive(Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
    pub struct BoundedUniqueList<T, const MAX: usize> {
        elements: Vec<T>,
    }

    #[cfg(verus_keep_ghost)]
    impl<T, const MAX: usize> View for BoundedUniqueList<T, MAX> {
        type V = Seq<T>;

        closed spec fn view(&self) -> Seq<T> {
            self.elements@
        }
    }

    impl<T, const MAX: usize> BoundedUniqueList<T, MAX> {
        #[verifier::type_invariant]
        closed spec fn inv(self) -> bool {
            self.elements@.len() <= MAX
                && (forall|i: int, j: int|
                    0 <= i < j < self.elements@.len()
                        ==> (#[trigger] self.elements@[i]) != (#[trigger] self.elements@[j]))
        }

        /// Construct an empty bounded list.
        #[must_use]
        pub fn empty() -> (out: Self)
            ensures
                out@.len() == 0,
        {
            Self { elements: Vec::new() }
        }

        /// Construct a single-element bounded list when `MAX >= 1`.
        #[must_use]
        #[expect(
            clippy::vec_init_then_push,
            reason = "Verus proves Vec::with_capacity + push directly without vec! macro"
        )]
        pub(crate) fn from_singleton(element: T) -> (out: Self)
            requires
                MAX >= 1,
            ensures
                out@.len() == 1,
                out@[0] == element,
        {
            let mut elements = Vec::with_capacity(1);
            elements.push(element);
            Self { elements }
        }

        /// Borrow the underlying validated slice.
        #[must_use]
        pub fn as_slice(&self) -> (out: &[T])
            ensures
                out@ == self@,
                out@.len() <= MAX,
                forall|i: int, j: int|
                    0 <= i < j < out@.len()
                        ==> (#[trigger] out@[i]) != (#[trigger] out@[j]),
        {
            #[cfg(verus_keep_ghost)]
            proof {
                use_type_invariant(self);
            }
            self.elements.as_slice()
        }

        /// Return the number of elements in this bounded list (`<= MAX`).
        #[must_use]
        pub fn len(&self) -> (out: usize)
            ensures
                out == self@.len(),
                out <= MAX,
        {
            #[cfg(verus_keep_ghost)]
            proof {
                use_type_invariant(self);
            }
            self.elements.len()
        }

        /// Return `true` iff this bounded list has zero elements.
        #[must_use]
        pub fn is_empty(&self) -> (out: bool)
            ensures
                out <==> (self@.len() == 0),
        {
            self.len() == 0
        }
    }

    impl<T: Eq, const MAX: usize> BoundedUniqueList<T, MAX> {
        /// Validate element count (`<= MAX`) and uniqueness, constructing a [`BoundedUniqueList`].
        ///
        /// # Errors
        ///
        /// Returns [`BoundedListError::TooManyElements`] if `elements.len() > MAX` or
        /// [`BoundedListError::DuplicateElement`] if any element repeats.
        pub fn try_new(elements: Vec<T>) -> (out: Result<Self, BoundedListError>)
            requires
                obeys_concrete_eq::<T>(),
            ensures
                match out {
                    Ok(list) => list@ == elements@
                        && list@.len() <= MAX
                        && (forall|i: int, j: int|
                            0 <= i < j < list@.len()
                                ==> (#[trigger] list@[i]) != (#[trigger] list@[j])),
                    Err(BoundedListError::TooManyElements { found, max }) => {
                        elements@.len() > MAX && found == elements@.len() && max == MAX
                    }
                    Err(BoundedListError::DuplicateElement { index }) => {
                        elements@.len() <= MAX
                            && index < elements@.len()
                            && (exists|prev: int|
                                0 <= prev < index as int
                                    && (#[trigger] elements@[prev]) == elements@[index as int])
                    }
                },
        {
            let len = elements.len();
            if len > MAX {
                return Err(BoundedListError::TooManyElements { found: len, max: MAX });
            }
            let mut i: usize = 0;
            while i < len
                invariant
                    i <= len,
                    len == elements@.len(),
                    len <= MAX,
                    obeys_concrete_eq::<T>(),
                    forall|a: int, b: int|
                        0 <= a < b < i as int
                            ==> (#[trigger] elements@[a]) != (#[trigger] elements@[b]),
                decreases len - i,
            {
                let mut j: usize = 0;
                while j < i
                    invariant
                        j <= i,
                        i < len,
                        len == elements@.len(),
                        len <= MAX,
                        obeys_concrete_eq::<T>(),
                        forall|a: int, b: int|
                            0 <= a < b < i as int
                                ==> (#[trigger] elements@[a]) != (#[trigger] elements@[b]),
                        forall|prev: int|
                            0 <= prev < j as int
                                ==> (#[trigger] elements@[prev]) != elements@[i as int],
                    decreases i - j,
                {
                    #[cfg(verus_keep_ghost)]
                    proof {
                        reveal(obeys_concrete_eq);
                    }
                    if elements[j] == elements[i] {
                        return Err(BoundedListError::DuplicateElement { index: i });
                    }
                    j += 1;
                }
                i += 1;
            }
            Ok(Self { elements })
        }

        /// Return `true` iff `needle` is present in this list.
        #[must_use]
        pub fn contains(&self, needle: &T) -> (out: bool)
            ensures
                obeys_concrete_eq::<T>() ==> (
                    out <==> (exists|i: int| 0 <= i < self@.len() && (#[trigger] self@[i]) == *needle)
                ),
        {
            let len = self.elements.len();
            let mut i: usize = 0;
            while i < len
                invariant
                    i <= len,
                    len == self@.len(),
                    obeys_concrete_eq::<T>() ==> (
                        forall|k: int| 0 <= k < i as int ==> (#[trigger] self@[k]) != *needle
                    ),
                decreases len - i,
            {
                #[cfg(verus_keep_ghost)]
                proof {
                    if obeys_concrete_eq::<T>() {
                        reveal(obeys_concrete_eq);
                    }
                }
                if self.elements[i] == *needle {
                    return true;
                }
                i += 1;
            }
            false
        }
    }
}

impl fmt::Display for BoundedListError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooManyElements { found, max } => {
                write!(f, "bounded list length {found} exceeds maximum {max}")
            }
            Self::DuplicateElement { index } => {
                write!(f, "bounded list contains duplicate element at index {index}")
            }
        }
    }
}

impl core::error::Error for BoundedListError {}

impl<T: Clone, const MAX: usize> Clone for BoundedUniqueList<T, MAX> {
    fn clone(&self) -> Self {
        Self { elements: self.elements.clone() }
    }
}

impl<T, const MAX: usize> Default for BoundedUniqueList<T, MAX> {
    fn default() -> Self {
        Self::empty()
    }
}

#[cfg(feature = "serde")]
impl<T: serde::Serialize, const MAX: usize> serde::Serialize for BoundedUniqueList<T, MAX> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.elements.serialize(serializer)
    }
}

#[cfg(feature = "serde")]
impl<'de, T: serde::Deserialize<'de> + Eq, const MAX: usize> serde::Deserialize<'de>
    for BoundedUniqueList<T, MAX>
{
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = Vec::<T>::deserialize(deserializer)?;
        Self::try_new(raw).map_err(serde::de::Error::custom)
    }
}

/// Bounded duplicate-free set of affected workspace [`CrateName`]s (`<= 64`).
pub type AffectedCrates = BoundedUniqueList<CrateName, MAX_AFFECTED_CRATES>;

/// Bounded duplicate-free set of linked Gherkin [`RequirementTag`]s (`<= 64`).
pub type LinkedTags = BoundedUniqueList<RequirementTag, MAX_LINKED_TAGS>;

/// Bounded duplicate-free list of causal parent [`EventId`]s (`<= 64`).
pub type CausalParents = BoundedUniqueList<EventId, MAX_CAUSAL_PARENTS>;

/// Closed union of reproducible defect or verification witnesses attached to a signal.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(tag = "witness_kind", rename_all = "snake_case"))]
#[cfg_attr(feature = "serde", serde(deny_unknown_fields))]
pub enum ReproWitness {
    /// Deterministic Simulation Testing seed witness.
    DstSeed {
        /// Deterministic simulation seed reproducing the observation.
        seed: u64,
        /// Linked Gherkin requirement tag exercised by the seed.
        scenario: RequirementTag,
        /// Optional content-addressed trace or log digest.
        #[cfg_attr(feature = "serde", serde(default, skip_serializing_if = "Option::is_none"))]
        artifact_digest: Option<ArtifactDigest>,
    },
    /// Surviving mutation-testing witness.
    SurvivingMutant {
        /// Mutant location and operator descriptor.
        mutant: MutantSpec,
        /// Owning workspace crate where the mutant survived.
        target_crate: CrateName,
        /// Optional content-addressed mutation output digest.
        #[cfg_attr(feature = "serde", serde(default, skip_serializing_if = "Option::is_none"))]
        artifact_digest: Option<ArtifactDigest>,
    },
    /// Historical `<fix-commit>~1` backtest evaluation witness for a candidate detector.
    HistoricalBacktest {
        /// Fix commit OID whose parent (`<fix-commit>~1`) was backtested.
        fix_commit: GitOid,
        /// Whether the candidate detector caught the defect prior to the fix.
        pre_fix_caught: bool,
        /// Number of false positives emitted after the fix commit.
        post_fix_false_positives: u32,
        /// Candidate detector or rule identifier evaluated.
        detector_rule: RuleId,
    },
    /// Generic content-addressed artifact witness (telemetry bundle, drill report, or log).
    ArtifactEvidence {
        /// Cryptographic content-addressed digest of the external evidence artifact.
        digest: ArtifactDigest,
    },
}

impl ReproWitness {
    /// Return `true` iff this witness is a [`Self::HistoricalBacktest`] that caught the
    /// pre-fix defect with zero post-fix false positives.
    #[must_use]
    pub const fn is_clean_backtest_catch(&self) -> bool {
        match self {
            Self::HistoricalBacktest { pre_fix_caught, post_fix_false_positives, .. } => {
                check_clean_backtest_catch(*pre_fix_caught, *post_fix_false_positives)
            }
            Self::DstSeed { .. } | Self::SurvivingMutant { .. } | Self::ArtifactEvidence { .. } => {
                false
            }
        }
    }
}

/// Validation error returned when constructing a [`PreferenceTension`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum PreferenceTensionError {
    /// A tension must compare two distinct rules.
    #[error("preference tension must link two distinct rules")]
    IdenticalRules,
}

/// Validated tension between two distinct competing preferences or packs.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(try_from = "PreferenceTensionWireDto"))]
pub struct PreferenceTension {
    first_rule: RuleId,
    second_rule: RuleId,
    stratum: WorkStratum,
    context: RationaleText,
}

#[cfg(feature = "serde")]
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct PreferenceTensionWireDto {
    first_rule: RuleId,
    second_rule: RuleId,
    stratum: WorkStratum,
    context: RationaleText,
}

#[cfg(feature = "serde")]
impl TryFrom<PreferenceTensionWireDto> for PreferenceTension {
    type Error = PreferenceTensionError;

    fn try_from(dto: PreferenceTensionWireDto) -> Result<Self, Self::Error> {
        Self::try_new(dto.first_rule, dto.second_rule, dto.stratum, dto.context)
    }
}

impl PreferenceTension {
    /// Construct a validated [`PreferenceTension`] requiring two distinct rules.
    ///
    /// # Errors
    ///
    /// Returns [`PreferenceTensionError::IdenticalRules`] if `first_rule == second_rule`.
    pub fn try_new(
        first_rule: RuleId,
        second_rule: RuleId,
        stratum: WorkStratum,
        context: RationaleText,
    ) -> Result<Self, PreferenceTensionError> {
        if first_rule == second_rule {
            return Err(PreferenceTensionError::IdenticalRules);
        }
        Ok(Self { first_rule, second_rule, stratum, context })
    }

    /// Borrow the first competing [`RuleId`].
    #[must_use]
    pub const fn first_rule(&self) -> &RuleId {
        &self.first_rule
    }

    /// Borrow the second competing [`RuleId`].
    #[must_use]
    pub const fn second_rule(&self) -> &RuleId {
        &self.second_rule
    }

    /// Return the [`WorkStratum`] where the tension applies.
    #[must_use]
    pub const fn stratum(&self) -> WorkStratum {
        self.stratum
    }

    /// Borrow the bounded context explaining the tension.
    #[must_use]
    pub const fn context(&self) -> &RationaleText {
        &self.context
    }
}

/// Validation error returned when constructing a [`TradeOffCaseStudy`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum TradeOffCaseStudyError {
    /// Winning and yielding rules in a trade-off case study must be distinct.
    #[error("trade-off case study winning_rule and yielding_rule must be distinct")]
    IdenticalRules,
}

/// Validated trade-off case study capturing which value won, why, its stratum, and context.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(try_from = "TradeOffCaseStudyWireDto"))]
pub struct TradeOffCaseStudy {
    winning_rule: RuleId,
    yielding_rule: RuleId,
    stratum: WorkStratum,
    why: RationaleText,
    context: RationaleText,
}

#[cfg(feature = "serde")]
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct TradeOffCaseStudyWireDto {
    winning_rule: RuleId,
    yielding_rule: RuleId,
    stratum: WorkStratum,
    why: RationaleText,
    context: RationaleText,
}

#[cfg(feature = "serde")]
impl TryFrom<TradeOffCaseStudyWireDto> for TradeOffCaseStudy {
    type Error = TradeOffCaseStudyError;

    fn try_from(dto: TradeOffCaseStudyWireDto) -> Result<Self, Self::Error> {
        Self::try_new(dto.winning_rule, dto.yielding_rule, dto.stratum, dto.why, dto.context)
    }
}

impl TradeOffCaseStudy {
    /// Construct a validated [`TradeOffCaseStudy`] enforcing `winning_rule != yielding_rule`.
    ///
    /// # Errors
    ///
    /// Returns [`TradeOffCaseStudyError::IdenticalRules`] if `winning_rule == yielding_rule`.
    pub fn try_new(
        winning_rule: RuleId,
        yielding_rule: RuleId,
        stratum: WorkStratum,
        why: RationaleText,
        context: RationaleText,
    ) -> Result<Self, TradeOffCaseStudyError> {
        if winning_rule == yielding_rule {
            return Err(TradeOffCaseStudyError::IdenticalRules);
        }
        Ok(Self { winning_rule, yielding_rule, stratum, why, context })
    }

    /// Borrow the prevailing [`RuleId`].
    #[must_use]
    pub const fn winning_rule(&self) -> &RuleId {
        &self.winning_rule
    }

    /// Borrow the yielding [`RuleId`].
    #[must_use]
    pub const fn yielding_rule(&self) -> &RuleId {
        &self.yielding_rule
    }

    /// Return the [`WorkStratum`] governed by this trade-off.
    #[must_use]
    pub const fn stratum(&self) -> WorkStratum {
        self.stratum
    }

    /// Borrow the rationale explaining why `winning_rule` prevailed.
    #[must_use]
    pub const fn why(&self) -> &RationaleText {
        &self.why
    }

    /// Borrow the bounded situational context of this trade-off.
    #[must_use]
    pub const fn context(&self) -> &RationaleText {
        &self.context
    }
}

/// Typed machine-observation or inferred-cluster payload.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(deny_unknown_fields))]
pub struct ObservationPayload {
    /// Bounded single-line summary of the observation.
    pub summary: SignalSummary,
    /// Optional suggested [`PreventionLayer`] for future promotion.
    #[cfg_attr(feature = "serde", serde(default, skip_serializing_if = "Option::is_none"))]
    pub target_layer: Option<PreventionLayer>,
    /// Optional reproducible defect or artifact witness.
    #[cfg_attr(feature = "serde", serde(default, skip_serializing_if = "Option::is_none"))]
    pub witness: Option<ReproWitness>,
}

/// Validation error returned when constructing a [`ProposalPayload`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum ProposalPayloadError {
    /// A proposal cannot claim to supersede a strictly stronger [`PreventionLayer`].
    #[error("proposal target_layer `{target}` cannot supersede stronger layer `{older}`")]
    RegressesPreventionLayer {
        /// Proposed target layer.
        target: PreventionLayer,
        /// Older layer being superseded.
        older: PreventionLayer,
    },
}

/// Typed guardrail or compaction proposal payload enforcing non-regressing ladder supersession.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(try_from = "ProposalPayloadWireDto"))]
pub struct ProposalPayload {
    rule_id: RuleId,
    target_layer: PreventionLayer,
    #[cfg_attr(feature = "serde", serde(default, skip_serializing_if = "Option::is_none"))]
    supersedes_layer: Option<PreventionLayer>,
    summary: SignalSummary,
    rationale: RationaleText,
    #[cfg_attr(feature = "serde", serde(default, skip_serializing_if = "Option::is_none"))]
    witness: Option<ReproWitness>,
}

#[cfg(feature = "serde")]
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ProposalPayloadWireDto {
    rule_id: RuleId,
    target_layer: PreventionLayer,
    #[serde(default)]
    supersedes_layer: Option<PreventionLayer>,
    summary: SignalSummary,
    rationale: RationaleText,
    #[serde(default)]
    witness: Option<ReproWitness>,
}

#[cfg(feature = "serde")]
impl TryFrom<ProposalPayloadWireDto> for ProposalPayload {
    type Error = ProposalPayloadError;

    fn try_from(dto: ProposalPayloadWireDto) -> Result<Self, Self::Error> {
        Self::try_new(
            dto.rule_id,
            dto.target_layer,
            dto.supersedes_layer,
            dto.summary,
            dto.rationale,
            dto.witness,
        )
    }
}

impl ProposalPayload {
    /// Construct a validated [`ProposalPayload`] ensuring any superseded layer is not stronger
    /// than `target_layer`.
    ///
    /// # Errors
    ///
    /// Returns [`ProposalPayloadError::RegressesPreventionLayer`] if `supersedes_layer` is
    /// strictly stronger than `target_layer`.
    pub fn try_new(
        rule_id: RuleId,
        target_layer: PreventionLayer,
        supersedes_layer: Option<PreventionLayer>,
        summary: SignalSummary,
        rationale: RationaleText,
        witness: Option<ReproWitness>,
    ) -> Result<Self, ProposalPayloadError> {
        if let Some(older) = supersedes_layer
            && !check_layer_supersedes(target_layer, older)
        {
            return Err(ProposalPayloadError::RegressesPreventionLayer {
                target: target_layer,
                older,
            });
        }
        Ok(Self { rule_id, target_layer, supersedes_layer, summary, rationale, witness })
    }

    /// Borrow the proposed [`RuleId`].
    #[must_use]
    pub const fn rule_id(&self) -> &RuleId {
        &self.rule_id
    }

    /// Return the proposed [`PreventionLayer`].
    #[must_use]
    pub const fn target_layer(&self) -> PreventionLayer {
        self.target_layer
    }

    /// Return the older [`PreventionLayer`] superseded by this proposal, if any.
    #[must_use]
    pub const fn supersedes_layer(&self) -> Option<PreventionLayer> {
        self.supersedes_layer
    }

    /// Borrow the single-line summary of this proposal.
    #[must_use]
    pub const fn summary(&self) -> &SignalSummary {
        &self.summary
    }

    /// Borrow the bounded rationale for this proposal.
    #[must_use]
    pub const fn rationale(&self) -> &RationaleText {
        &self.rationale
    }

    /// Borrow the optional witness supporting this proposal.
    #[must_use]
    pub const fn witness(&self) -> Option<&ReproWitness> {
        self.witness.as_ref()
    }
}

/// Closed two-variant absorbing preference transition recorded explicitly on a
/// [`HumanRulingPayload`].
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum RuleTransitionKind {
    /// Transition the target preference rule to [`PreferenceStatus::Superseded`].
    #[verin(wire = "superseded")]
    Superseded,
    /// Transition the target preference rule to [`PreferenceStatus::Retired`].
    #[verin(wire = "retired")]
    Retired,
}

verin::verus! {
    impl RuleTransitionKind {
        /// Spec mapping from `RuleTransitionKind` to its absorbing terminal `PreferenceStatus`.
        pub open spec fn spec_target_status(self) -> PreferenceStatus {
            match self {
                Self::Superseded => PreferenceStatus::Superseded,
                Self::Retired => PreferenceStatus::Retired,
            }
        }

        /// Spec selection of `RuleTransitionKind` from an optional `RetirementGateStatus`.
        pub open spec fn spec_for_retirement_gate(
            gate: Option<RetirementGateStatus>,
        ) -> Self {
            match gate {
                Some(status) if status.spec_is_satisfied() => Self::Retired,
                _ => Self::Superseded,
            }
        }

        /// Return the absorbing terminal [`PreferenceStatus`] targeted by this rule transition.
        #[must_use]
        pub const fn target_status(self) -> (res: PreferenceStatus)
            ensures
                res == self.spec_target_status(),
                res.spec_is_terminal(),
                !res.spec_is_active(),
        {
            match self {
                Self::Superseded => PreferenceStatus::Superseded,
                Self::Retired => PreferenceStatus::Retired,
            }
        }

        /// Select [`Self::Retired`] iff `gate` is `Some(RetirementGateStatus::Satisfied)`,
        /// otherwise [`Self::Superseded`].
        #[must_use]
        pub const fn for_retirement_gate(gate: Option<RetirementGateStatus>) -> (res: Self)
            ensures
                res == Self::spec_for_retirement_gate(gate),
                (res == Self::Retired) <==> (gate == Some(RetirementGateStatus::Satisfied)),
                (res == Self::Superseded) <==> (gate != Some(RetirementGateStatus::Satisfied)),
        {
            match gate {
                Some(status) if status.is_satisfied() => Self::Retired,
                _ => Self::Superseded,
            }
        }
    }

    /// Typed preference-rule transition recorded explicitly on a [`HumanRulingPayload`].
    #[derive(Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
    pub struct RuleTransition {
        /// Target preference [`RuleId`] transitioned by the human ruling.
        pub rule_id: RuleId,
        /// Absorbing terminal [`RuleTransitionKind`] applied to `rule_id`.
        pub target: RuleTransitionKind,
    }

    /// Verus-verified bounded list of [`RuleTransition`] entries capped at
    /// [`MAX_RULE_TRANSITIONS`] with pairwise-distinct target [`RuleId`]s.
    #[derive(Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
    pub struct RuleTransitions {
        elements: Vec<RuleTransition>,
    }

    #[cfg(verus_keep_ghost)]
    impl View for RuleTransitions {
        type V = Seq<RuleTransition>;

        closed spec fn view(&self) -> Seq<RuleTransition> {
            self.elements@
        }
    }

    impl RuleTransitions {
        #[verifier::type_invariant]
        closed spec fn inv(self) -> bool {
            self.elements@.len() <= MAX_RULE_TRANSITIONS
                && (forall|i: int, j: int|
                    0 <= i < j < self.elements@.len()
                        ==> (#[trigger] self.elements@[i]).rule_id
                            != (#[trigger] self.elements@[j]).rule_id)
        }

        /// Construct an empty [`RuleTransitions`] list.
        #[must_use]
        pub fn empty() -> (out: Self)
            ensures
                out@.len() == 0,
        {
            Self { elements: Vec::new() }
        }

        /// Construct a single-element [`RuleTransitions`] list.
        #[must_use]
        #[expect(
            clippy::vec_init_then_push,
            reason = "Verus proves Vec::with_capacity + push directly without vec! macro"
        )]
        pub(crate) fn from_singleton(transition: RuleTransition) -> (out: Self)
            ensures
                out@.len() == 1,
                out@[0] == transition,
        {
            let mut elements = Vec::with_capacity(1);
            elements.push(transition);
            Self { elements }
        }

        /// Validate transition count (`<= MAX_RULE_TRANSITIONS`) and distinct target
        /// [`RuleId`]s, constructing a [`RuleTransitions`] list.
        ///
        /// # Errors
        ///
        /// Returns [`BoundedListError::TooManyElements`] if `elements.len() > MAX_RULE_TRANSITIONS`
        /// or [`BoundedListError::DuplicateElement`] if any target [`RuleId`] repeats.
        pub fn try_new(elements: Vec<RuleTransition>) -> (out: Result<Self, BoundedListError>)
            requires
                obeys_concrete_eq::<RuleId>(),
            ensures
                match out {
                    Ok(list) => list@ == elements@
                        && list@.len() <= MAX_RULE_TRANSITIONS
                        && (forall|i: int, j: int|
                            0 <= i < j < list@.len()
                                ==> (#[trigger] list@[i]).rule_id
                                    != (#[trigger] list@[j]).rule_id),
                    Err(BoundedListError::TooManyElements { found, max }) => {
                        elements@.len() > MAX_RULE_TRANSITIONS
                            && found == elements@.len()
                            && max == MAX_RULE_TRANSITIONS
                    }
                    Err(BoundedListError::DuplicateElement { index }) => {
                        elements@.len() <= MAX_RULE_TRANSITIONS
                            && index < elements@.len()
                            && (exists|prev: int|
                                0 <= prev < index as int
                                    && (#[trigger] elements@[prev]).rule_id
                                        == elements@[index as int].rule_id)
                    }
                },
        {
            let len = elements.len();
            if len > MAX_RULE_TRANSITIONS {
                return Err(BoundedListError::TooManyElements {
                    found: len,
                    max: MAX_RULE_TRANSITIONS,
                });
            }
            let mut i: usize = 0;
            while i < len
                invariant
                    i <= len,
                    len == elements@.len(),
                    len <= MAX_RULE_TRANSITIONS,
                    obeys_concrete_eq::<RuleId>(),
                    forall|a: int, b: int|
                        0 <= a < b < i as int
                            ==> (#[trigger] elements@[a]).rule_id
                                != (#[trigger] elements@[b]).rule_id,
                decreases len - i,
            {
                let mut j: usize = 0;
                while j < i
                    invariant
                        j <= i,
                        i < len,
                        len == elements@.len(),
                        len <= MAX_RULE_TRANSITIONS,
                        obeys_concrete_eq::<RuleId>(),
                        forall|a: int, b: int|
                            0 <= a < b < i as int
                                ==> (#[trigger] elements@[a]).rule_id
                                    != (#[trigger] elements@[b]).rule_id,
                        forall|prev: int|
                            0 <= prev < j as int
                                ==> (#[trigger] elements@[prev]).rule_id
                                    != elements@[i as int].rule_id,
                    decreases i - j,
                {
                    #[cfg(verus_keep_ghost)]
                    proof {
                        reveal(obeys_concrete_eq);
                    }
                    if elements[j].rule_id == elements[i].rule_id {
                        return Err(BoundedListError::DuplicateElement { index: i });
                    }
                    j += 1;
                }
                i += 1;
            }
            Ok(Self { elements })
        }

        /// Borrow the underlying validated transition slice.
        #[must_use]
        pub fn as_slice(&self) -> (out: &[RuleTransition])
            ensures
                out@ == self@,
                out@.len() <= MAX_RULE_TRANSITIONS,
                forall|i: int, j: int|
                    0 <= i < j < out@.len()
                        ==> (#[trigger] out@[i]).rule_id != (#[trigger] out@[j]).rule_id,
        {
            #[cfg(verus_keep_ghost)]
            proof {
                use_type_invariant(self);
            }
            self.elements.as_slice()
        }

        /// Return the number of transitions in this list (`<= MAX_RULE_TRANSITIONS`).
        #[must_use]
        pub fn len(&self) -> (out: usize)
            ensures
                out == self@.len(),
                out <= MAX_RULE_TRANSITIONS,
        {
            #[cfg(verus_keep_ghost)]
            proof {
                use_type_invariant(self);
            }
            self.elements.len()
        }

        /// Return `true` iff this list contains zero rule transitions.
        #[must_use]
        pub fn is_empty(&self) -> (out: bool)
            ensures
                out <==> (self@.len() == 0),
        {
            self.len() == 0
        }

        /// Verus-verified implementation of [`RuleTransitions::target_for_rule`].
        #[must_use]
        pub(crate) fn verified_target_for_rule(
            &self,
            rule_id: &RuleId,
        ) -> (out: Option<RuleTransitionKind>)
            ensures
                obeys_concrete_eq::<RuleId>() ==> match out {
                    Some(target) => (exists|i: int|
                        0 <= i < self@.len()
                            && (#[trigger] self@[i]).rule_id == *rule_id
                            && self@[i].target == target)
                        && (forall|j: int|
                            0 <= j < self@.len()
                                && (#[trigger] self@[j]).rule_id == *rule_id
                                ==> self@[j].target == target),
                    None => forall|i: int|
                        0 <= i < self@.len()
                            ==> (#[trigger] self@[i]).rule_id != *rule_id,
                },
        {
            #[cfg(verus_keep_ghost)]
            proof {
                use_type_invariant(self);
            }
            let len = self.elements.len();
            let mut i: usize = 0;
            while i < len
                invariant
                    i <= len,
                    len == self@.len(),
                    forall|a: int, b: int|
                        0 <= a < b < self@.len()
                            ==> (#[trigger] self@[a]).rule_id != (#[trigger] self@[b]).rule_id,
                    obeys_concrete_eq::<RuleId>() ==> (
                        forall|k: int|
                            0 <= k < i as int ==> (#[trigger] self@[k]).rule_id != *rule_id
                    ),
                decreases len - i,
            {
                #[cfg(verus_keep_ghost)]
                proof {
                    if obeys_concrete_eq::<RuleId>() {
                        reveal(obeys_concrete_eq);
                    }
                }
                if self.elements[i].rule_id == *rule_id {
                    return Some(self.elements[i].target);
                }
                i += 1;
            }
            None
        }
    }
}

impl Clone for RuleTransition {
    fn clone(&self) -> Self {
        Self { rule_id: self.rule_id.clone(), target: self.target }
    }
}

#[cfg(feature = "serde")]
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct RuleTransitionWireDto {
    rule_id: RuleId,
    target: RuleTransitionKind,
}

#[cfg(feature = "serde")]
impl serde::Serialize for RuleTransition {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        RuleTransitionWireDto { rule_id: self.rule_id.clone(), target: self.target }
            .serialize(serializer)
    }
}

#[cfg(feature = "serde")]
impl<'de> serde::Deserialize<'de> for RuleTransition {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let dto = RuleTransitionWireDto::deserialize(deserializer)?;
        Ok(Self { rule_id: dto.rule_id, target: dto.target })
    }
}

impl RuleTransitions {
    /// Return the unique [`RuleTransitionKind`] targeting `rule_id`, if present.
    #[must_use]
    pub fn target_for_rule(&self, rule_id: &RuleId) -> Option<RuleTransitionKind> {
        self.verified_target_for_rule(rule_id)
    }
}

impl Clone for RuleTransitions {
    fn clone(&self) -> Self {
        Self { elements: self.elements.clone() }
    }
}

impl Default for RuleTransitions {
    fn default() -> Self {
        Self::empty()
    }
}

#[cfg(feature = "serde")]
impl serde::Serialize for RuleTransitions {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.elements.serialize(serializer)
    }
}

#[cfg(feature = "serde")]
impl<'de> serde::Deserialize<'de> for RuleTransitions {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = Vec::<RuleTransition>::deserialize(deserializer)?;
        Self::try_new(raw).map_err(serde::de::Error::custom)
    }
}

/// Typed explicit human ruling payload targeting a causal parent signal.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(deny_unknown_fields))]
pub struct HumanRulingPayload {
    /// Causal parent `EventId` being ruled on.
    pub target_event: EventId,
    /// Explicit human decision verdict.
    pub verdict: HumanVerdict,
    /// Bounded human rationale explaining the ruling.
    pub rationale: RationaleText,
    /// Optional [`TradeOffCaseStudy`] recorded alongside the ruling; transitions preference rules
    /// only when `verdict` is `Accepted`, `Modified`, or `Superseded`, and otherwise stays in the
    /// log as a note.
    #[cfg_attr(feature = "serde", serde(default, skip_serializing_if = "Option::is_none"))]
    pub trade_off: Option<TradeOffCaseStudy>,
    /// Optional structured preference-rule transitions recorded explicitly by this ruling.
    ///
    /// Newly emitted rulings always populate `Some(...)` (including an empty list when
    /// no preference rule transitioned) so replay never parses markers out of `rationale`.
    /// Legacy V1 records lacking this field decode as `None` and fall back to historical
    /// rationale marker extraction on replay.
    #[cfg_attr(feature = "serde", serde(default, skip_serializing_if = "Option::is_none"))]
    pub rule_transitions: Option<RuleTransitions>,
}

/// Closed discriminated payload carried by one [`SignalEvent`].
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(tag = "kind", rename_all = "snake_case"))]
#[cfg_attr(feature = "serde", serde(deny_unknown_fields))]
pub enum SignalBody {
    /// Machine observation or inferred failure cluster.
    Observation(ObservationPayload),
    /// Guardrail or compaction proposal along the prevention ladder.
    Proposal(ProposalPayload),
    /// Active tension between two distinct competing rules.
    PreferenceTension(PreferenceTension),
    /// Explicit human ruling referencing a causal parent signal.
    HumanRuling(HumanRulingPayload),
}

impl SignalBody {
    /// Return the closed [`SignalBodyKind`] tag of this payload.
    #[must_use]
    pub const fn kind(&self) -> SignalBodyKind {
        match self {
            Self::Observation(_) => SignalBodyKind::Observation,
            Self::Proposal(_) => SignalBodyKind::Proposal,
            Self::PreferenceTension(_) => SignalBodyKind::PreferenceTension,
            Self::HumanRuling(_) => SignalBodyKind::HumanRuling,
        }
    }

    /// Return the [`HumanVerdict`] when this body is [`Self::HumanRuling`], or `None`.
    #[must_use]
    pub const fn human_verdict(&self) -> Option<HumanVerdict> {
        match self {
            Self::HumanRuling(ruling) => Some(ruling.verdict),
            Self::Observation(_) | Self::Proposal(_) | Self::PreferenceTension(_) => None,
        }
    }
}

/// Construction parameters for validating a [`SignalEvent`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignalEventParams {
    /// Explicit wire format discriminator (`FormatVersion::V1`).
    pub format_version: FormatVersion,
    /// Producer that emitted this signal.
    pub source: SignalSource,
    /// Work Stratum governed by this signal.
    pub stratum: WorkStratum,
    /// Claim lifecycle state carried by this signal.
    pub status: ClaimStatus,
    /// Exact Git commit OID observed or evaluated.
    pub commit_oid: GitOid,
    /// Bounded duplicate-free set of affected workspace crates.
    pub affected_crates: AffectedCrates,
    /// Bounded duplicate-free set of linked Gherkin requirement tags.
    pub linked_tags: LinkedTags,
    /// Bounded duplicate-free list of causal parent `EventId`s.
    pub causal_parents: CausalParents,
    /// Role-discriminated payload body.
    pub body: SignalBody,
}

/// Fail-closed validation error returned when constructing or decoding a [`SignalEvent`].
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum SignalEventError {
    /// Wire `format_version` was unsupported.
    #[error(transparent)]
    UnsupportedFormatVersion(#[from] UnsupportedFormatVersion),
    /// Producer [`SignalSource`] is not authorized to emit [`ClaimStatus`].
    #[error("signal source `{signal_source}` is not authorized to emit claim status `{status}`")]
    UnauthorizedSourceStatus {
        /// Producer declared on the signal.
        signal_source: SignalSource,
        /// Disallowed claim lifecycle state.
        status: ClaimStatus,
    },
    /// Payload [`SignalBodyKind`] is incompatible with [`ClaimStatus`] or [`HumanVerdict`].
    #[error("signal body `{body}` is incompatible with claim status `{status}`")]
    IncompatibleBodyStatus {
        /// Payload kind declared on the signal.
        body: SignalBodyKind,
        /// Incompatible claim lifecycle state.
        status: ClaimStatus,
    },
    /// A `HumanRuling` payload requires `SignalSource::HumanRuling`.
    #[error("human_ruling body requires signal source `human_ruling`, got `{found}`")]
    HumanRulingRequiresHumanSource {
        /// Non-human source declared alongside a `HumanRuling` body.
        found: SignalSource,
    },
    /// A `HumanRuling` payload's `target_event` must appear in `causal_parents`.
    #[error("human_ruling target_event `{target_event}` must appear in causal_parents")]
    MissingRulingParent {
        /// Referenced target `EventId` absent from `causal_parents`.
        target_event: EventId,
    },
    /// A `HumanRuling` with a non-agreeing [`HumanVerdict`] cannot carry non-empty `rule_transitions`.
    #[error("human_ruling verdict `{verdict}` cannot carry explicit rule_transitions")]
    UnauthorizedRuleTransitions {
        /// Non-agreeing human verdict declared alongside non-empty `rule_transitions`.
        verdict: HumanVerdict,
    },
    /// A `HumanRuling` cannot both pick a rule as the trade-off winner and transition it to a
    /// terminal status in `rule_transitions`.
    #[error(
        "human_ruling cannot both pick `{rule_id}` as trade-off winner and transition it to `{target}`"
    )]
    ContradictoryRuleTransition {
        /// Rule named as both trade-off winner and explicit transition target.
        rule_id: RuleId,
        /// Contradictory absorbing target declared in `rule_transitions`.
        target: RuleTransitionKind,
    },
    /// A `PreferenceTension` body's stratum must match the enclosing signal's stratum.
    #[error(
        "preference_tension stratum `{body_stratum}` does not match signal stratum `{signal_stratum}`"
    )]
    TensionStratumMismatch {
        /// Stratum declared on the enclosing signal.
        signal_stratum: WorkStratum,
        /// Stratum declared on the embedded `PreferenceTension`.
        body_stratum: WorkStratum,
    },
}

/// Validated, format-discriminated causal signal payload admitted into [`crate::SignalLog`].
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(try_from = "SignalEventWireDto"))]
pub struct SignalEvent {
    format_version: FormatVersion,
    source: SignalSource,
    stratum: WorkStratum,
    status: ClaimStatus,
    commit_oid: GitOid,
    affected_crates: AffectedCrates,
    linked_tags: LinkedTags,
    causal_parents: CausalParents,
    body: SignalBody,
}

#[cfg(feature = "serde")]
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct SignalEventWireDto {
    format_version: u8,
    source: SignalSource,
    stratum: WorkStratum,
    status: ClaimStatus,
    commit_oid: GitOid,
    affected_crates: AffectedCrates,
    linked_tags: LinkedTags,
    causal_parents: CausalParents,
    body: SignalBody,
}

#[cfg(feature = "serde")]
impl TryFrom<SignalEventWireDto> for SignalEvent {
    type Error = SignalEventError;

    fn try_from(dto: SignalEventWireDto) -> Result<Self, Self::Error> {
        let format_version = FormatVersion::decode_wire(dto.format_version)?;
        Self::try_new(SignalEventParams {
            format_version,
            source: dto.source,
            stratum: dto.stratum,
            status: dto.status,
            commit_oid: dto.commit_oid,
            affected_crates: dto.affected_crates,
            linked_tags: dto.linked_tags,
            causal_parents: dto.causal_parents,
            body: dto.body,
        })
    }
}

impl SignalEvent {
    /// Validate cross-field authorization, body/lifecycle compatibility, and causal parent
    /// linkage to construct a [`SignalEvent`].
    ///
    /// # Errors
    ///
    /// Returns [`SignalEventError`] if any cross-field invariant fails.
    pub fn try_new(params: SignalEventParams) -> Result<Self, SignalEventError> {
        if !check_source_allows_status(params.source, params.status) {
            return Err(SignalEventError::UnauthorizedSourceStatus {
                signal_source: params.source,
                status: params.status,
            });
        }
        if !check_body_status_compatible(
            params.body.kind(),
            params.status,
            params.body.human_verdict(),
        ) {
            return Err(SignalEventError::IncompatibleBodyStatus {
                body: params.body.kind(),
                status: params.status,
            });
        }
        match &params.body {
            SignalBody::HumanRuling(ruling) => {
                if !params.source.is_human() {
                    return Err(SignalEventError::HumanRulingRequiresHumanSource {
                        found: params.source,
                    });
                }
                if !params.causal_parents.contains(&ruling.target_event) {
                    return Err(SignalEventError::MissingRulingParent {
                        target_event: ruling.target_event,
                    });
                }
                let has_explicit_transitions = ruling
                    .rule_transitions
                    .as_ref()
                    .is_some_and(|transitions| !transitions.is_empty());
                if has_explicit_transitions
                    && !check_verdict_applies_rule_transitions(ruling.verdict)
                {
                    return Err(SignalEventError::UnauthorizedRuleTransitions {
                        verdict: ruling.verdict,
                    });
                }
                if let Some((rule_id, target)) =
                    ruling.trade_off.as_ref().zip(ruling.rule_transitions.as_ref()).and_then(
                        |(study, transitions)| {
                            transitions
                                .target_for_rule(study.winning_rule())
                                .map(|target| (study.winning_rule().clone(), target))
                        },
                    )
                {
                    return Err(SignalEventError::ContradictoryRuleTransition { rule_id, target });
                }
            }
            SignalBody::PreferenceTension(tension) => {
                if tension.stratum() != params.stratum {
                    return Err(SignalEventError::TensionStratumMismatch {
                        signal_stratum: params.stratum,
                        body_stratum: tension.stratum(),
                    });
                }
            }
            SignalBody::Observation(_) | SignalBody::Proposal(_) => {}
        }
        Ok(Self {
            format_version: params.format_version,
            source: params.source,
            stratum: params.stratum,
            status: params.status,
            commit_oid: params.commit_oid,
            affected_crates: params.affected_crates,
            linked_tags: params.linked_tags,
            causal_parents: params.causal_parents,
            body: params.body,
        })
    }

    /// Construct a valid `ClaimStatus::Observed` [`SignalEvent`] directly from an
    /// automated [`SignalSource`] proven to authorize `Observed` and an [`ObservationPayload`].
    #[must_use]
    pub(crate) fn from_verified_observation(
        source: SignalSource,
        stratum: WorkStratum,
        commit_oid: GitOid,
        affected_crates: AffectedCrates,
        linked_tags: LinkedTags,
        causal_parents: CausalParents,
        observation: ObservationPayload,
    ) -> Self {
        Self {
            format_version: FormatVersion::V1,
            source,
            stratum,
            status: ClaimStatus::Observed,
            commit_oid,
            affected_crates,
            linked_tags,
            causal_parents,
            body: SignalBody::Observation(observation),
        }
    }

    /// Construct a valid `SignalSource::HumanRuling` [`SignalEvent`] directly from
    /// a [`HumanRulingPayload`], deriving its authorized [`ClaimStatus`] via
    /// [`crate::proofs::check_human_verdict_status`] and linking `target_event`
    /// as its causal parent by construction.
    #[must_use]
    pub(crate) fn from_human_ruling(
        stratum: WorkStratum,
        commit_oid: GitOid,
        affected_crates: AffectedCrates,
        linked_tags: LinkedTags,
        ruling: HumanRulingPayload,
    ) -> Self {
        let status = crate::proofs::check_human_verdict_status(ruling.verdict);
        let causal_parents = CausalParents::from_singleton(ruling.target_event);
        Self {
            format_version: FormatVersion::V1,
            source: SignalSource::HumanRuling,
            stratum,
            status,
            commit_oid,
            affected_crates,
            linked_tags,
            causal_parents,
            body: SignalBody::HumanRuling(ruling),
        }
    }

    /// Return the explicit [`FormatVersion`] of this signal.
    #[must_use]
    pub const fn format_version(&self) -> FormatVersion {
        self.format_version
    }

    /// Return the producer [`SignalSource`].
    #[must_use]
    pub const fn source(&self) -> SignalSource {
        self.source
    }

    /// Return the governed [`WorkStratum`].
    #[must_use]
    pub const fn stratum(&self) -> WorkStratum {
        self.stratum
    }

    /// Return the [`ClaimStatus`] carried by this signal.
    #[must_use]
    pub const fn status(&self) -> ClaimStatus {
        self.status
    }

    /// Borrow the exact [`GitOid`] linked to this signal.
    #[must_use]
    pub const fn commit_oid(&self) -> &GitOid {
        &self.commit_oid
    }

    /// Borrow the bounded list of affected workspace crates.
    #[must_use]
    pub const fn affected_crates(&self) -> &AffectedCrates {
        &self.affected_crates
    }

    /// Borrow the bounded list of linked Gherkin requirement tags.
    #[must_use]
    pub const fn linked_tags(&self) -> &LinkedTags {
        &self.linked_tags
    }

    /// Borrow the bounded list of causal parent `EventId`s.
    #[must_use]
    pub const fn causal_parents(&self) -> &CausalParents {
        &self.causal_parents
    }

    /// Borrow the discriminated [`SignalBody`].
    #[must_use]
    pub const fn body(&self) -> &SignalBody {
        &self.body
    }
}

impl CausalRecord for SignalEvent {
    fn causes(&self) -> &[EventId] {
        self.causal_parents.as_slice()
    }
}

#[cfg(test)]
#[path = "../tests/unit/event.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/event.rs"]
mod proptests;
