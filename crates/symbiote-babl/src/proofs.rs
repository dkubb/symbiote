//! Verus-verified lifecycle, ladder-ordering, and authorization laws for `symbiote-babl`.

use crate::backtest::{
    BacktestVerdict, BurndownGateStatus, BurndownMode, CandidateDetectorKind, DraftBranchSafety,
};
use crate::domain::{ClaimStatus, HumanVerdict, PreventionLayer, SignalSource, WorkStratum};
use crate::engine::{FailureClass, OrthogonalChallengeKind, SignalLane};
#[cfg(verus_keep_ghost)]
use crate::event::RuleTransitionKind;
use crate::event::SignalBodyKind;
use crate::preference::{PreferenceStatus, RetirementGateStatus};

verin::verus! {
    /// Spec predicate for supported `symbiote-babl` wire format discriminators (`1`).
    pub open spec fn spec_format_version_wire(raw: u8) -> bool {
        raw == 1u8
    }

    /// Spec transition relation for direct `ClaimStatus` transitions.
    pub open spec fn spec_claim_transition(current: ClaimStatus, next: ClaimStatus) -> bool {
        matches!(
            (current, next),
            (
                ClaimStatus::Observed,
                ClaimStatus::Inferred
                    | ClaimStatus::Proposed
                    | ClaimStatus::Contested
                    | ClaimStatus::Rejected,
            ) | (
                ClaimStatus::Inferred,
                ClaimStatus::Proposed
                    | ClaimStatus::Contested
                    | ClaimStatus::Superseded
                    | ClaimStatus::Rejected,
            ) | (
                ClaimStatus::Proposed,
                ClaimStatus::Accepted
                    | ClaimStatus::Contested
                    | ClaimStatus::Superseded
                    | ClaimStatus::Rejected,
            ) | (
                ClaimStatus::Contested,
                ClaimStatus::Proposed
                    | ClaimStatus::Accepted
                    | ClaimStatus::Superseded
                    | ClaimStatus::Rejected,
            ) | (ClaimStatus::Accepted, ClaimStatus::Contested | ClaimStatus::Superseded)
        )
    }

    /// Spec predicate authorizing `(source, target)` signal emission pairs.
    pub open spec fn spec_source_allows_status(source: SignalSource, target: ClaimStatus) -> bool {
        if source.spec_is_human() {
            matches!(
                target,
                ClaimStatus::Proposed
                    | ClaimStatus::Accepted
                    | ClaimStatus::Contested
                    | ClaimStatus::Superseded
                    | ClaimStatus::Rejected
            )
        } else {
            !target.spec_requires_human_ruling()
        }
    }

    /// Spec total mapping from `HumanVerdict` to its resulting `ClaimStatus`.
    pub open spec fn spec_human_verdict_status(verdict: HumanVerdict) -> ClaimStatus {
        match verdict {
            HumanVerdict::Accepted | HumanVerdict::Modified => ClaimStatus::Accepted,
            HumanVerdict::Superseded => ClaimStatus::Superseded,
            HumanVerdict::Rejected => ClaimStatus::Rejected,
            HumanVerdict::Contested => ClaimStatus::Contested,
            HumanVerdict::Deferred => ClaimStatus::Proposed,
        }
    }

    /// Verus-verified implementation of [`check_format_version_wire`].
    #[must_use]
    pub(crate) const fn verified_format_version_wire(raw: u8) -> (res: bool)
        ensures
            res == spec_format_version_wire(raw),
            res <==> (raw == 1u8),
    {
        raw == 1u8
    }

    /// Verus-verified implementation of [`check_claim_transition`].
    #[must_use]
    pub(crate) const fn verified_claim_transition(current: ClaimStatus, next: ClaimStatus) -> (res: bool)
        ensures
            res == spec_claim_transition(current, next),
            current.spec_is_terminal() ==> !res,
            (current == ClaimStatus::Observed && next == ClaimStatus::Accepted) ==> !res,
            (current == next) ==> !res,
    {
        matches!(
            (current, next),
            (
                ClaimStatus::Observed,
                ClaimStatus::Inferred
                    | ClaimStatus::Proposed
                    | ClaimStatus::Contested
                    | ClaimStatus::Rejected,
            ) | (
                ClaimStatus::Inferred,
                ClaimStatus::Proposed
                    | ClaimStatus::Contested
                    | ClaimStatus::Superseded
                    | ClaimStatus::Rejected,
            ) | (
                ClaimStatus::Proposed,
                ClaimStatus::Accepted
                    | ClaimStatus::Contested
                    | ClaimStatus::Superseded
                    | ClaimStatus::Rejected,
            ) | (
                ClaimStatus::Contested,
                ClaimStatus::Proposed
                    | ClaimStatus::Accepted
                    | ClaimStatus::Superseded
                    | ClaimStatus::Rejected,
            ) | (ClaimStatus::Accepted, ClaimStatus::Contested | ClaimStatus::Superseded)
        )
    }

    /// Verus-verified implementation of [`check_layer_supersedes`].
    #[must_use]
    pub(crate) const fn verified_layer_supersedes(proposed: PreventionLayer, older: PreventionLayer) -> (res: bool)
        ensures
            res == proposed.spec_can_supersede(older),
    {
        proposed.strength_rank() >= older.strength_rank()
    }

    /// Verus-verified implementation of [`check_source_allows_status`].
    #[must_use]
    pub(crate) const fn verified_source_allows_status(source: SignalSource, target: ClaimStatus) -> (res: bool)
        ensures
            res == spec_source_allows_status(source, target),
            (source.spec_is_automated() && target.spec_requires_human_ruling()) ==> !res,
            (source.spec_is_human() && target.spec_is_raw_observation()) ==> !res,
    {
        if source.is_human() {
            matches!(
                target,
                ClaimStatus::Proposed
                    | ClaimStatus::Accepted
                    | ClaimStatus::Contested
                    | ClaimStatus::Superseded
                    | ClaimStatus::Rejected
            )
        } else {
            !target.requires_human_ruling()
        }
    }

    /// Verus-verified implementation of [`check_human_verdict_status`].
    #[must_use]
    pub(crate) const fn verified_human_verdict_status(verdict: HumanVerdict) -> (res: ClaimStatus)
        ensures
            res == spec_human_verdict_status(verdict),
            (verdict == HumanVerdict::Accepted) ==> (res == ClaimStatus::Accepted),
            (verdict == HumanVerdict::Modified) ==> (res == ClaimStatus::Accepted),
            (verdict == HumanVerdict::Superseded) ==> (res == ClaimStatus::Superseded),
            (verdict == HumanVerdict::Rejected) ==> (res == ClaimStatus::Rejected),
            (verdict == HumanVerdict::Contested) ==> (res == ClaimStatus::Contested),
            (verdict == HumanVerdict::Deferred) ==> (res == ClaimStatus::Proposed),
    {
        match verdict {
            HumanVerdict::Accepted | HumanVerdict::Modified => ClaimStatus::Accepted,
            HumanVerdict::Superseded => ClaimStatus::Superseded,
            HumanVerdict::Rejected => ClaimStatus::Rejected,
            HumanVerdict::Contested => ClaimStatus::Contested,
            HumanVerdict::Deferred => ClaimStatus::Proposed,
        }
    }

    /// Proof that `WorkStratum::spec_is_higher_than` is a strict total order (irreflexive,
    /// asymmetric, transitive, and connected on distinct strata).
    #[cfg(verus_keep_ghost)]
    pub proof fn lemma_work_stratum_strict_total_order(
        a: WorkStratum,
        b: WorkStratum,
        c: WorkStratum,
    )
        ensures
            !a.spec_is_higher_than(a),
            a.spec_is_higher_than(b) ==> !b.spec_is_higher_than(a),
            (a.spec_is_higher_than(b) && b.spec_is_higher_than(c)) ==> a.spec_is_higher_than(c),
            (a != b) ==> (a.spec_is_higher_than(b) || b.spec_is_higher_than(a)),
    {}

    /// Proof that `PreventionLayer::spec_is_stronger_than` is a strict total order and
    /// `spec_can_supersede` is a reflexive, transitive, antisymmetric total preorder.
    #[cfg(verus_keep_ghost)]
    pub proof fn lemma_prevention_layer_strict_total_order(
        a: PreventionLayer,
        b: PreventionLayer,
        c: PreventionLayer,
    )
        ensures
            !a.spec_is_stronger_than(a),
            a.spec_is_stronger_than(b) ==> !b.spec_is_stronger_than(a),
            (a.spec_is_stronger_than(b) && b.spec_is_stronger_than(c)) ==> a.spec_is_stronger_than(c),
            (a != b) ==> (a.spec_is_stronger_than(b) || b.spec_is_stronger_than(a)),
            a.spec_can_supersede(a),
            (a.spec_can_supersede(b) && b.spec_can_supersede(c)) ==> a.spec_can_supersede(c),
            (a.spec_can_supersede(b) && b.spec_can_supersede(a)) ==> (a == b),
    {}

    /// Proof that terminal `ClaimStatus` states are absorbing and raw observations
    /// can never auto-transition to `Accepted` or be minted as `Accepted` by automated sources.
    #[cfg(verus_keep_ghost)]
    pub proof fn lemma_claim_lifecycle_safety(
        current: ClaimStatus,
        next: ClaimStatus,
        source: SignalSource,
    )
        ensures
            current.spec_is_terminal() ==> !spec_claim_transition(current, next),
            !spec_claim_transition(ClaimStatus::Observed, ClaimStatus::Accepted),
            (source.spec_is_automated() && next.spec_requires_human_ruling())
                ==> !spec_source_allows_status(source, next),
    {}

    /// Proof that every `HumanVerdict` produces a `ClaimStatus` permitted for
    /// `SignalSource::HumanRuling`.
    #[cfg(verus_keep_ghost)]
    pub proof fn lemma_human_verdict_always_authorized(verdict: HumanVerdict)
        ensures
            spec_source_allows_status(
                SignalSource::HumanRuling,
                spec_human_verdict_status(verdict),
            ),
    {}

    /// Spec predicate checking whether a `SignalBodyKind`, `ClaimStatus`, and optional
    /// `HumanVerdict` form a valid signal payload state.
    pub open spec fn spec_body_status_compatible(
        kind: SignalBodyKind,
        status: ClaimStatus,
        verdict: Option<HumanVerdict>,
    ) -> bool {
        match kind {
            SignalBodyKind::Observation => {
                verdict is None
                    && matches!(status, ClaimStatus::Observed | ClaimStatus::Inferred)
            }
            SignalBodyKind::Proposal => {
                verdict is None
                    && matches!(status, ClaimStatus::Proposed | ClaimStatus::Superseded)
            }
            SignalBodyKind::PreferenceTension => {
                verdict is None && status == ClaimStatus::Contested
            }
            SignalBodyKind::HumanRuling => match verdict {
                Some(v) => status == spec_human_verdict_status(v),
                None => false,
            },
        }
    }

    /// Spec predicate checking whether a historical backtest achieved a clean catch
    /// (caught pre-fix defect with zero post-fix false positives).
    pub open spec fn spec_clean_backtest_catch(
        pre_fix_caught: bool,
        post_fix_false_positives: u32,
    ) -> bool {
        pre_fix_caught && post_fix_false_positives == 0u32
    }

    /// Verus-verified implementation of [`check_body_status_compatible`].
    #[must_use]
    pub(crate) const fn verified_body_status_compatible(
        kind: SignalBodyKind,
        status: ClaimStatus,
        verdict: Option<HumanVerdict>,
    ) -> (res: bool)
        ensures
            res == spec_body_status_compatible(kind, status, verdict),
    {
        match kind {
            SignalBodyKind::Observation => {
                verdict.is_none()
                    && matches!(status, ClaimStatus::Observed | ClaimStatus::Inferred)
            }
            SignalBodyKind::Proposal => {
                verdict.is_none()
                    && matches!(status, ClaimStatus::Proposed | ClaimStatus::Superseded)
            }
            SignalBodyKind::PreferenceTension => {
                verdict.is_none() && matches!(status, ClaimStatus::Contested)
            }
            SignalBodyKind::HumanRuling => match verdict {
                Some(v) => verified_human_verdict_status(v) as u8 == status as u8,
                None => false,
            },
        }
    }

    /// Verus-verified implementation of [`check_clean_backtest_catch`].
    #[must_use]
    pub(crate) const fn verified_clean_backtest_catch(
        pre_fix_caught: bool,
        post_fix_false_positives: u32,
    ) -> (res: bool)
        ensures
            res == spec_clean_backtest_catch(pre_fix_caught, post_fix_false_positives),
    {
        pre_fix_caught && post_fix_false_positives == 0
    }

    /// Proof that `FormatVersion` wire decoding fails closed on zero and all future values.
    #[cfg(verus_keep_ghost)]
    pub proof fn lemma_format_version_fail_closed(raw: u8)
        ensures
            (raw == 0u8 || raw > 1u8) ==> !spec_format_version_wire(raw),
            spec_format_version_wire(1u8),
    {}

    /// Spec target `PreventionLayer` for each root `FailureClass`.
    pub open spec fn spec_failure_class_target_layer(class: FailureClass) -> PreventionLayer {
        match class {
            FailureClass::InvalidStateRepresentation => PreventionLayer::TypeShape,
            FailureClass::BoundaryInvariantViolation => PreventionLayer::BoundaryProof,
            FailureClass::StaticPolicyViolation => PreventionLayer::DeterministicTool,
            FailureClass::OracleOrCoverageGap => PreventionLayer::Evaluation,
            FailureClass::ProcessGuidanceGap => PreventionLayer::Guidance,
        }
    }

    /// Spec monotonic prevention-ladder routing selecting the stronger of `current` and `recommended`.
    pub open spec fn spec_route_prevention_layer(
        current: PreventionLayer,
        recommended: PreventionLayer,
    ) -> PreventionLayer {
        if recommended.spec_strength_rank() >= current.spec_strength_rank() {
            recommended
        } else {
            current
        }
    }

    /// Spec one-step shift-left promotion along the `PreventionLayer` ladder.
    pub open spec fn spec_promote_one_layer(layer: PreventionLayer) -> PreventionLayer {
        match layer {
            PreventionLayer::Guidance => PreventionLayer::Evaluation,
            PreventionLayer::Evaluation => PreventionLayer::DeterministicTool,
            PreventionLayer::DeterministicTool => PreventionLayer::BoundaryProof,
            PreventionLayer::BoundaryProof | PreventionLayer::TypeShape => {
                PreventionLayer::TypeShape
            }
        }
    }

    /// Spec non-negative prevention-ladder strength gain (`0..=4`) from `current` to `target`.
    pub open spec fn spec_layer_gain(current: PreventionLayer, target: PreventionLayer) -> u8 {
        if target.spec_strength_rank() > current.spec_strength_rank() {
            (target.spec_strength_rank() - current.spec_strength_rank()) as u8
        } else {
            0u8
        }
    }

    /// Spec classifier identifying signals that belong in the dedicated `OrthogonalChallenge` lane.
    pub open spec fn spec_orthogonal_challenge_kind(
        source: SignalSource,
        status: ClaimStatus,
        body_kind: SignalBodyKind,
        has_disconfirming_witness: bool,
    ) -> Option<OrthogonalChallengeKind> {
        if status == ClaimStatus::Contested || body_kind == SignalBodyKind::PreferenceTension {
            Some(OrthogonalChallengeKind::ContestedPreferenceTension)
        } else if source == SignalSource::CrossReview {
            Some(OrthogonalChallengeKind::ForeignPackFinding)
        } else if has_disconfirming_witness
            && matches!(
                source,
                SignalSource::DstSweep | SignalSource::DstCov | SignalSource::DstMutants
            )
        {
            Some(OrthogonalChallengeKind::DisconfirmingCounterexample)
        } else {
            None
        }
    }

    /// Spec lane router separating alignment-ranked proposals from non-suppressed challenges.
    pub open spec fn spec_challenge_lane(
        challenge_kind: Option<OrthogonalChallengeKind>,
        _alignment_score: u32,
    ) -> SignalLane {
        match challenge_kind {
            Some(_) => SignalLane::OrthogonalChallenge,
            None => SignalLane::AlignmentRanked,
        }
    }

    /// Spec fail-closed mutation-exit-check verdict gating compaction and retirement.
    pub open spec fn spec_retirement_gate(
        replacement: PreventionLayer,
        retired: PreventionLayer,
        mutants_tested: u32,
        mutants_killed: u32,
    ) -> RetirementGateStatus {
        if !replacement.spec_is_stronger_than(retired) {
            RetirementGateStatus::ReplacementNotStronger
        } else if mutants_killed > mutants_tested {
            RetirementGateStatus::InvalidMutationCounts
        } else if mutants_tested == 0u32 {
            RetirementGateStatus::PendingMutationEvidence
        } else if mutants_killed < mutants_tested {
            RetirementGateStatus::SurvivingMutantsRemain
        } else {
            RetirementGateStatus::Satisfied
        }
    }

    /// Spec transition relation for `PreferenceStatus` lifecycle states.
    pub open spec fn spec_preference_transition(
        current: PreferenceStatus,
        next: PreferenceStatus,
    ) -> bool {
        matches!(
            (current, next),
            (
                PreferenceStatus::Active,
                PreferenceStatus::Contested
                    | PreferenceStatus::Superseded
                    | PreferenceStatus::Retired,
            ) | (
                PreferenceStatus::Contested,
                PreferenceStatus::Active
                    | PreferenceStatus::Superseded
                    | PreferenceStatus::Retired,
            )
        )
    }

    /// Spec deterministic, overflow-free event-linked alignment score.
    pub open spec fn spec_alignment_score(
        recurrence_count: u16,
        matched_active_preferences: u16,
        layer_gain: u8,
        stratum: WorkStratum,
        has_clean_backtest: bool,
    ) -> u32 {
        let clamped_gain: u32 = if layer_gain <= 4u8 { layer_gain as u32 } else { 4u32 };
        let backtest_bonus: u32 = if has_clean_backtest { 50u32 } else { 0u32 };
        ((recurrence_count as u32) * 10u32
            + (matched_active_preferences as u32) * 25u32
            + clamped_gain * 40u32
            + (stratum.spec_rank() as u32) * 15u32
            + backtest_bonus) as u32
    }

    /// Verus-verified implementation of [`check_failure_class_target_layer`].
    #[must_use]
    pub(crate) const fn verified_failure_class_target_layer(
        class: FailureClass,
    ) -> (res: PreventionLayer)
        ensures
            res == spec_failure_class_target_layer(class),
    {
        match class {
            FailureClass::InvalidStateRepresentation => PreventionLayer::TypeShape,
            FailureClass::BoundaryInvariantViolation => PreventionLayer::BoundaryProof,
            FailureClass::StaticPolicyViolation => PreventionLayer::DeterministicTool,
            FailureClass::OracleOrCoverageGap => PreventionLayer::Evaluation,
            FailureClass::ProcessGuidanceGap => PreventionLayer::Guidance,
        }
    }

    /// Verus-verified implementation of [`check_route_prevention_layer`].
    #[must_use]
    pub(crate) const fn verified_route_prevention_layer(
        current: PreventionLayer,
        recommended: PreventionLayer,
    ) -> (res: PreventionLayer)
        ensures
            res == spec_route_prevention_layer(current, recommended),
            res.spec_can_supersede(current),
            res.spec_can_supersede(recommended),
            res == current || res == recommended,
    {
        if recommended.strength_rank() >= current.strength_rank() {
            recommended
        } else {
            current
        }
    }

    /// Verus-verified implementation of [`check_promote_one_layer`].
    #[must_use]
    pub(crate) const fn verified_promote_one_layer(
        layer: PreventionLayer,
    ) -> (res: PreventionLayer)
        ensures
            res == spec_promote_one_layer(layer),
            res.spec_can_supersede(layer),
            (layer != PreventionLayer::TypeShape) ==> res.spec_is_stronger_than(layer),
            (layer == PreventionLayer::TypeShape) ==> (res == PreventionLayer::TypeShape),
    {
        match layer {
            PreventionLayer::Guidance => PreventionLayer::Evaluation,
            PreventionLayer::Evaluation => PreventionLayer::DeterministicTool,
            PreventionLayer::DeterministicTool => PreventionLayer::BoundaryProof,
            PreventionLayer::BoundaryProof | PreventionLayer::TypeShape => {
                PreventionLayer::TypeShape
            }
        }
    }

    /// Verus-verified implementation of [`check_layer_gain`].
    #[must_use]
    #[expect(
        clippy::implicit_saturating_sub,
        reason = "Verus proves subtraction directly without saturating_sub spec"
    )]
    pub(crate) const fn verified_layer_gain(
        current: PreventionLayer,
        target: PreventionLayer,
    ) -> (res: u8)
        ensures
            res == spec_layer_gain(current, target),
            res <= 4u8,
            (res == 0u8) <==> !target.spec_is_stronger_than(current),
            target.spec_is_stronger_than(current)
                ==> res == target.spec_strength_rank() - current.spec_strength_rank(),
    {
        let cur = current.strength_rank();
        let tgt = target.strength_rank();
        if tgt > cur { tgt - cur } else { 0 }
    }

    /// Verus-verified implementation of [`check_orthogonal_challenge_kind`].
    #[must_use]
    pub(crate) const fn verified_orthogonal_challenge_kind(
        source: SignalSource,
        status: ClaimStatus,
        body_kind: SignalBodyKind,
        has_disconfirming_witness: bool,
    ) -> (res: Option<OrthogonalChallengeKind>)
        ensures
            res == spec_orthogonal_challenge_kind(
                source,
                status,
                body_kind,
                has_disconfirming_witness,
            ),
            (status == ClaimStatus::Contested || body_kind == SignalBodyKind::PreferenceTension)
                ==> res == Some(OrthogonalChallengeKind::ContestedPreferenceTension),
            (source == SignalSource::CrossReview) ==> res is Some,
    {
        if matches!(status, ClaimStatus::Contested)
            || matches!(body_kind, SignalBodyKind::PreferenceTension)
        {
            Some(OrthogonalChallengeKind::ContestedPreferenceTension)
        } else if matches!(source, SignalSource::CrossReview) {
            Some(OrthogonalChallengeKind::ForeignPackFinding)
        } else if has_disconfirming_witness
            && matches!(
                source,
                SignalSource::DstSweep | SignalSource::DstCov | SignalSource::DstMutants
            )
        {
            Some(OrthogonalChallengeKind::DisconfirmingCounterexample)
        } else {
            None
        }
    }

    /// Verus-verified implementation of [`check_challenge_lane`].
    #[must_use]
    pub(crate) const fn verified_challenge_lane(
        challenge_kind: Option<OrthogonalChallengeKind>,
        alignment_score: u32,
    ) -> (res: SignalLane)
        ensures
            res == spec_challenge_lane(challenge_kind, alignment_score),
            challenge_kind is Some <==> res == SignalLane::OrthogonalChallenge,
            challenge_kind is None <==> res == SignalLane::AlignmentRanked,
    {
        let _ = alignment_score;
        match challenge_kind {
            Some(_) => SignalLane::OrthogonalChallenge,
            None => SignalLane::AlignmentRanked,
        }
    }

    /// Verus-verified implementation of [`check_retirement_gate`].
    #[must_use]
    pub(crate) const fn verified_retirement_gate(
        replacement: PreventionLayer,
        retired: PreventionLayer,
        mutants_tested: u32,
        mutants_killed: u32,
    ) -> (res: RetirementGateStatus)
        ensures
            res == spec_retirement_gate(replacement, retired, mutants_tested, mutants_killed),
            (res == RetirementGateStatus::Satisfied)
                <==> (replacement.spec_is_stronger_than(retired)
                    && mutants_tested > 0u32
                    && mutants_killed == mutants_tested),
    {
        if !replacement.is_stronger_than(retired) {
            RetirementGateStatus::ReplacementNotStronger
        } else if mutants_killed > mutants_tested {
            RetirementGateStatus::InvalidMutationCounts
        } else if mutants_tested == 0 {
            RetirementGateStatus::PendingMutationEvidence
        } else if mutants_killed < mutants_tested {
            RetirementGateStatus::SurvivingMutantsRemain
        } else {
            RetirementGateStatus::Satisfied
        }
    }

    /// Verus-verified implementation of [`check_preference_transition`].
    #[must_use]
    pub(crate) const fn verified_preference_transition(
        current: PreferenceStatus,
        next: PreferenceStatus,
    ) -> (res: bool)
        ensures
            res == spec_preference_transition(current, next),
            current.spec_is_terminal() ==> !res,
            (current == next) ==> !res,
    {
        matches!(
            (current, next),
            (
                PreferenceStatus::Active,
                PreferenceStatus::Contested
                    | PreferenceStatus::Superseded
                    | PreferenceStatus::Retired,
            ) | (
                PreferenceStatus::Contested,
                PreferenceStatus::Active
                    | PreferenceStatus::Superseded
                    | PreferenceStatus::Retired,
            )
        )
    }

    /// Verus-verified implementation of [`check_alignment_score`].
    #[must_use]
    pub(crate) const fn verified_alignment_score(
        recurrence_count: u16,
        matched_active_preferences: u16,
        layer_gain: u8,
        stratum: WorkStratum,
        has_clean_backtest: bool,
    ) -> (res: u32)
        ensures
            res == spec_alignment_score(
                recurrence_count,
                matched_active_preferences,
                layer_gain,
                stratum,
                has_clean_backtest,
            ),
            15u32 <= res && res <= 2_293_995u32,
    {
        let clamped_gain: u32 = if layer_gain <= 4 { layer_gain as u32 } else { 4 };
        let backtest_bonus: u32 = if has_clean_backtest { 50 } else { 0 };
        let rec: u32 = (recurrence_count as u32) * 10;
        let prefs: u32 = (matched_active_preferences as u32) * 25;
        let gain_pts: u32 = clamped_gain * 40;
        let stratum_pts: u32 = (stratum.rank() as u32) * 15;
        rec + prefs + gain_pts + stratum_pts + backtest_bonus
    }

    /// Proof that prevention-ladder routing never regresses, is idempotent, and
    /// strictly strengthens whenever a stronger layer is recommended.
    #[cfg(verus_keep_ghost)]
    pub proof fn lemma_route_prevention_layer_monotone(
        current: PreventionLayer,
        recommended: PreventionLayer,
    )
        ensures
            spec_route_prevention_layer(current, recommended).spec_can_supersede(current),
            spec_route_prevention_layer(current, recommended).spec_can_supersede(recommended),
            spec_route_prevention_layer(
                spec_route_prevention_layer(current, recommended),
                recommended,
            ) == spec_route_prevention_layer(current, recommended),
            recommended.spec_is_stronger_than(current)
                ==> spec_route_prevention_layer(current, recommended).spec_is_stronger_than(
                    current,
                ),
    {}

    /// Proof that Orthogonal Challenges (foreign cross-review findings, contested
    /// preference tensions, and disconfirming DST counterexamples) are ALWAYS routed
    /// to `SignalLane::OrthogonalChallenge` independently of alignment score and can
    /// never be suppressed or folded into `SignalLane::AlignmentRanked`.
    #[cfg(verus_keep_ghost)]
    pub proof fn lemma_orthogonal_challenges_never_suppressed(
        source: SignalSource,
        status: ClaimStatus,
        body_kind: SignalBodyKind,
        has_disconfirming_witness: bool,
        score_a: u32,
        score_b: u32,
    )
        ensures
            spec_orthogonal_challenge_kind(
                source,
                status,
                body_kind,
                has_disconfirming_witness,
            ) is Some ==> (
                spec_challenge_lane(
                    spec_orthogonal_challenge_kind(
                        source,
                        status,
                        body_kind,
                        has_disconfirming_witness,
                    ),
                    score_a,
                ) == SignalLane::OrthogonalChallenge
                && spec_challenge_lane(
                    spec_orthogonal_challenge_kind(
                        source,
                        status,
                        body_kind,
                        has_disconfirming_witness,
                    ),
                    score_a,
                ) == spec_challenge_lane(
                    spec_orthogonal_challenge_kind(
                        source,
                        status,
                        body_kind,
                        has_disconfirming_witness,
                    ),
                    score_b,
                )
            ),
            source == SignalSource::CrossReview
                ==> spec_orthogonal_challenge_kind(
                    source,
                    status,
                    body_kind,
                    has_disconfirming_witness,
                ) is Some,
            (status == ClaimStatus::Contested || body_kind == SignalBodyKind::PreferenceTension)
                ==> spec_orthogonal_challenge_kind(
                    source,
                    status,
                    body_kind,
                    has_disconfirming_witness,
                ) == Some(OrthogonalChallengeKind::ContestedPreferenceTension),
            (has_disconfirming_witness
                && matches!(
                    source,
                    SignalSource::DstSweep | SignalSource::DstCov | SignalSource::DstMutants
                ))
                ==> spec_orthogonal_challenge_kind(
                    source,
                    status,
                    body_kind,
                    has_disconfirming_witness,
                ) is Some,
    {}

    /// Proof that the retirement gate fails closed unless the replacement layer is
    /// strictly stronger, at least one mutant was tested, and zero mutants survived.
    #[cfg(verus_keep_ghost)]
    pub proof fn lemma_retirement_gate_sound(
        replacement: PreventionLayer,
        retired: PreventionLayer,
        mutants_tested: u32,
        mutants_killed: u32,
    )
        ensures
            spec_retirement_gate(replacement, retired, mutants_tested, mutants_killed)
                .spec_is_satisfied()
                <==> (replacement.spec_is_stronger_than(retired)
                    && mutants_tested > 0u32
                    && mutants_killed == mutants_tested),
            !replacement.spec_is_stronger_than(retired)
                ==> !spec_retirement_gate(replacement, retired, mutants_tested, mutants_killed)
                    .spec_is_satisfied(),
            mutants_tested == 0u32
                ==> !spec_retirement_gate(replacement, retired, mutants_tested, mutants_killed)
                    .spec_is_satisfied(),
            mutants_killed != mutants_tested
                ==> !spec_retirement_gate(replacement, retired, mutants_tested, mutants_killed)
                    .spec_is_satisfied(),
    {}

    /// Proof that terminal `PreferenceStatus` states (`Superseded`, `Retired`) are
    /// absorbing and no preference state permits a self-transition.
    #[cfg(verus_keep_ghost)]
    pub proof fn lemma_preference_terminal_states_absorbing(
        current: PreferenceStatus,
        next: PreferenceStatus,
    )
        ensures
            current.spec_is_terminal() ==> !spec_preference_transition(current, next),
            !spec_preference_transition(current, current),
    {}

    /// Proof that alignment scoring is strictly monotone in active preference matches
    /// and recurrence counts so superseding a rule strictly lowers future scores.
    #[cfg(verus_keep_ghost)]
    pub proof fn lemma_alignment_score_monotone(
        rec1: u16,
        rec2: u16,
        prefs1: u16,
        prefs2: u16,
        gain: u8,
        stratum: WorkStratum,
        backtest: bool,
    )
        requires
            rec1 <= rec2,
            prefs1 <= prefs2,
        ensures
            spec_alignment_score(rec1, prefs1, gain, stratum, backtest)
                <= spec_alignment_score(rec2, prefs2, gain, stratum, backtest),
            (prefs1 < prefs2)
                ==> spec_alignment_score(rec1, prefs1, gain, stratum, backtest)
                    < spec_alignment_score(rec2, prefs2, gain, stratum, backtest),
            (rec1 < rec2)
                ==> spec_alignment_score(rec1, prefs1, gain, stratum, backtest)
                    < spec_alignment_score(rec2, prefs2, gain, stratum, backtest),
    {}

    /// Spec classifier mapping `(pre_fix_caught, post_fix_false_positives)` to [`BacktestVerdict`].
    pub open spec fn spec_backtest_verdict(
        pre_fix_caught: bool,
        post_fix_false_positives: u32,
    ) -> BacktestVerdict {
        if !pre_fix_caught {
            BacktestVerdict::MissedPreFix
        } else if post_fix_false_positives == 0u32 {
            BacktestVerdict::CleanCatch
        } else {
            BacktestVerdict::PostFixFalsePositive
        }
    }

    /// Spec target [`PreventionLayer`] for each [`CandidateDetectorKind`].
    pub open spec fn spec_candidate_target_layer(kind: CandidateDetectorKind) -> PreventionLayer {
        match kind {
            CandidateDetectorKind::ClippyConfig
            | CandidateDetectorKind::AstGrepRule
            | CandidateDetectorKind::XtaskVerifyCheck => PreventionLayer::DeterministicTool,
            CandidateDetectorKind::GeneratorImprovement => PreventionLayer::Evaluation,
        }
    }

    /// Spec automated [`SignalSource`] for each [`CandidateDetectorKind`].
    pub open spec fn spec_candidate_signal_source(kind: CandidateDetectorKind) -> SignalSource {
        match kind {
            CandidateDetectorKind::ClippyConfig
            | CandidateDetectorKind::AstGrepRule
            | CandidateDetectorKind::XtaskVerifyCheck => SignalSource::StaticVerify,
            CandidateDetectorKind::GeneratorImprovement => SignalSource::DstSweep,
        }
    }

    /// Spec fail-closed sandboxed burn-down authorization gate.
    ///
    /// Execution is permitted iff:
    /// 1. `mode` is not `BurndownMode::Disabled`,
    /// 2. `rule_status` is `Some(ClaimStatus::Accepted)` (ratified in the causal log), and
    /// 3. when `mode == BurndownMode::DraftBranch`, `branch_safety` is `DraftBranchSafety::SafeDraft`.
    pub open spec fn spec_burndown_gate(
        mode: BurndownMode,
        rule_status: Option<ClaimStatus>,
        branch_safety: DraftBranchSafety,
    ) -> BurndownGateStatus {
        match mode {
            BurndownMode::Disabled => BurndownGateStatus::Disabled,
            BurndownMode::QueuePlanTask => {
                if rule_status == Some(ClaimStatus::Accepted) {
                    BurndownGateStatus::Permitted
                } else {
                    BurndownGateStatus::UnratifiedRule
                }
            }
            BurndownMode::DraftBranch => {
                if rule_status != Some(ClaimStatus::Accepted) {
                    BurndownGateStatus::UnratifiedRule
                } else if branch_safety != DraftBranchSafety::SafeDraft {
                    BurndownGateStatus::ProtectedBranchForbidden
                } else {
                    BurndownGateStatus::Permitted
                }
            }
        }
    }

    /// Verus-verified implementation of [`check_backtest_verdict`].
    #[must_use]
    pub(crate) const fn verified_backtest_verdict(
        pre_fix_caught: bool,
        post_fix_false_positives: u32,
    ) -> (res: BacktestVerdict)
        ensures
            res == spec_backtest_verdict(pre_fix_caught, post_fix_false_positives),
            res.spec_is_clean_catch()
                <==> spec_clean_backtest_catch(pre_fix_caught, post_fix_false_positives),
    {
        if !pre_fix_caught {
            BacktestVerdict::MissedPreFix
        } else if post_fix_false_positives == 0 {
            BacktestVerdict::CleanCatch
        } else {
            BacktestVerdict::PostFixFalsePositive
        }
    }

    /// Verus-verified implementation of [`check_candidate_target_layer`].
    #[must_use]
    pub(crate) const fn verified_candidate_target_layer(
        kind: CandidateDetectorKind,
    ) -> (res: PreventionLayer)
        ensures
            res == spec_candidate_target_layer(kind),
    {
        match kind {
            CandidateDetectorKind::ClippyConfig
            | CandidateDetectorKind::AstGrepRule
            | CandidateDetectorKind::XtaskVerifyCheck => PreventionLayer::DeterministicTool,
            CandidateDetectorKind::GeneratorImprovement => PreventionLayer::Evaluation,
        }
    }

    /// Verus-verified implementation of [`check_candidate_signal_source`].
    #[must_use]
    pub(crate) const fn verified_candidate_signal_source(
        kind: CandidateDetectorKind,
    ) -> (res: SignalSource)
        ensures
            res == spec_candidate_signal_source(kind),
            res.spec_is_automated(),
            spec_source_allows_status(res, ClaimStatus::Observed),
    {
        match kind {
            CandidateDetectorKind::ClippyConfig
            | CandidateDetectorKind::AstGrepRule
            | CandidateDetectorKind::XtaskVerifyCheck => SignalSource::StaticVerify,
            CandidateDetectorKind::GeneratorImprovement => SignalSource::DstSweep,
        }
    }

    /// Verus-verified implementation of [`check_burndown_gate`].
    #[must_use]
    pub(crate) const fn verified_burndown_gate(
        mode: BurndownMode,
        rule_status: Option<ClaimStatus>,
        branch_safety: DraftBranchSafety,
    ) -> (res: BurndownGateStatus)
        ensures
            res == spec_burndown_gate(mode, rule_status, branch_safety),
            (mode == BurndownMode::Disabled) ==> (res == BurndownGateStatus::Disabled && !res.spec_permits_execution()),
            (rule_status != Some(ClaimStatus::Accepted)) ==> !res.spec_permits_execution(),
            (mode == BurndownMode::DraftBranch && branch_safety != DraftBranchSafety::SafeDraft)
                ==> !res.spec_permits_execution(),
            res.spec_permits_execution()
                <==> (mode != BurndownMode::Disabled
                    && rule_status == Some(ClaimStatus::Accepted)
                    && (mode == BurndownMode::QueuePlanTask
                        || branch_safety == DraftBranchSafety::SafeDraft)),
    {
        let ratified = matches!(rule_status, Some(ClaimStatus::Accepted));
        match mode {
            BurndownMode::Disabled => BurndownGateStatus::Disabled,
            BurndownMode::QueuePlanTask => {
                if ratified {
                    BurndownGateStatus::Permitted
                } else {
                    BurndownGateStatus::UnratifiedRule
                }
            }
            BurndownMode::DraftBranch => {
                if !ratified {
                    BurndownGateStatus::UnratifiedRule
                } else if !branch_safety.is_safe_draft() {
                    BurndownGateStatus::ProtectedBranchForbidden
                } else {
                    BurndownGateStatus::Permitted
                }
            }
        }
    }

    /// Proof that `BacktestVerdict::CleanCatch` coincides identically with
    /// `spec_clean_backtest_catch`.
    #[cfg(verus_keep_ghost)]
    pub proof fn lemma_backtest_verdict_matches_clean_catch(
        pre_fix_caught: bool,
        post_fix_false_positives: u32,
    )
        ensures
            spec_backtest_verdict(pre_fix_caught, post_fix_false_positives).spec_is_clean_catch()
                <==> spec_clean_backtest_catch(pre_fix_caught, post_fix_false_positives),
    {}

    /// Proof that every `CandidateDetectorKind` maps to an automated `SignalSource`
    /// authorized to emit `ClaimStatus::Observed` `Observation` payloads.
    #[cfg(verus_keep_ghost)]
    pub proof fn lemma_candidate_signal_source_allows_observed(kind: CandidateDetectorKind)
        ensures
            spec_candidate_signal_source(kind).spec_is_automated(),
            spec_source_allows_status(spec_candidate_signal_source(kind), ClaimStatus::Observed),
            spec_body_status_compatible(SignalBodyKind::Observation, ClaimStatus::Observed, None),
    {}

    /// Spec predicate identifying `HumanVerdict` values authorized to apply preference rule transitions.
    pub open spec fn spec_verdict_applies_rule_transitions(verdict: HumanVerdict) -> bool {
        matches!(
            verdict,
            HumanVerdict::Accepted | HumanVerdict::Modified | HumanVerdict::Superseded
        )
    }

    /// Spec predicate identifying `ClaimStatus` values authorized to apply preference rule transitions.
    pub open spec fn spec_status_applies_rule_transitions(status: ClaimStatus) -> bool {
        matches!(status, ClaimStatus::Accepted | ClaimStatus::Superseded)
    }

    /// Spec predicate detecting a self-contradictory ruling whose agreeing verdict both
    /// names a rule as the trade-off winner and transitions that same rule to a terminal state.
    pub open spec fn spec_ruling_contradicts_trade_off_winner(
        verdict: HumanVerdict,
        transition_targets_winner: bool,
    ) -> bool {
        spec_verdict_applies_rule_transitions(verdict) && transition_targets_winner
    }

    /// Spec single-step rule transition matching `preference::apply_rule_transition`.
    pub open spec fn spec_apply_preference_transition(
        current: PreferenceStatus,
        next: PreferenceStatus,
    ) -> PreferenceStatus {
        if spec_preference_transition(current, next) {
            next
        } else {
            current
        }
    }

    /// Spec live `PreferenceStatus` planned by `plan_preference_transitions` for one rule
    /// under a single human ruling (`verdict` gated via `spec_verdict_applies_rule_transitions`;
    /// `trade_off` planned first, `supersedes_rule` inserted via `entry().or_insert_with(...)`).
    #[cfg(verus_keep_ghost)]
    pub open spec fn spec_live_ruling_preference_status(
        verdict: HumanVerdict,
        initial: PreferenceStatus,
        is_trade_off_winner: bool,
        is_trade_off_yielding: bool,
        explicit_transition: Option<RuleTransitionKind>,
    ) -> PreferenceStatus {
        if !spec_verdict_applies_rule_transitions(verdict) {
            initial
        } else if is_trade_off_yielding {
            PreferenceStatus::Superseded
        } else if is_trade_off_winner && initial == PreferenceStatus::Contested {
            PreferenceStatus::Active
        } else {
            match explicit_transition {
                Some(kind) => kind.spec_target_status(),
                None => initial,
            }
        }
    }

    /// Spec replayed `PreferenceStatus` computed by `resolve_preference_states` for one rule
    /// under a single human ruling carrying `status` (`status` gated via
    /// `spec_status_applies_rule_transitions`; `trade_off` applied before `explicit_transition`).
    #[cfg(verus_keep_ghost)]
    pub open spec fn spec_replay_ruling_preference_status(
        status: ClaimStatus,
        initial: PreferenceStatus,
        is_trade_off_winner: bool,
        is_trade_off_yielding: bool,
        explicit_transition: Option<RuleTransitionKind>,
    ) -> PreferenceStatus {
        if !spec_status_applies_rule_transitions(status) {
            initial
        } else {
            let after_trade_off = if is_trade_off_winner {
                spec_apply_preference_transition(initial, PreferenceStatus::Active)
            } else if is_trade_off_yielding {
                spec_apply_preference_transition(initial, PreferenceStatus::Superseded)
            } else {
                initial
            };
            match explicit_transition {
                Some(kind) => spec_apply_preference_transition(
                    after_trade_off,
                    kind.spec_target_status(),
                ),
                None => after_trade_off,
            }
        }
    }

    /// Spec predicate deciding whether replay falls back to legacy rationale marker parsing.
    ///
    /// Explicit `rule_transitions` (`has_explicit_rule_transitions == true`) never parse
    /// free-form rationale text under any `ClaimStatus`.
    pub open spec fn spec_should_parse_legacy_rationale_markers(
        has_explicit_rule_transitions: bool,
        status: ClaimStatus,
    ) -> bool {
        !has_explicit_rule_transitions && spec_status_applies_rule_transitions(status)
    }

    /// Verus-verified implementation of [`check_verdict_applies_rule_transitions`].
    #[must_use]
    pub(crate) const fn verified_verdict_applies_rule_transitions(
        verdict: HumanVerdict,
    ) -> (res: bool)
        ensures
            res == spec_verdict_applies_rule_transitions(verdict),
            res <==> spec_status_applies_rule_transitions(spec_human_verdict_status(verdict)),
    {
        matches!(
            verdict,
            HumanVerdict::Accepted | HumanVerdict::Modified | HumanVerdict::Superseded
        )
    }

    /// Verus-verified implementation of [`check_status_applies_rule_transitions`].
    #[must_use]
    pub(crate) const fn verified_status_applies_rule_transitions(
        status: ClaimStatus,
    ) -> (res: bool)
        ensures
            res == spec_status_applies_rule_transitions(status),
    {
        matches!(status, ClaimStatus::Accepted | ClaimStatus::Superseded)
    }

    /// Verus-verified implementation of [`check_should_parse_legacy_rationale_markers`].
    #[must_use]
    pub(crate) const fn verified_should_parse_legacy_rationale_markers(
        has_explicit_rule_transitions: bool,
        status: ClaimStatus,
    ) -> (res: bool)
        ensures
            res == spec_should_parse_legacy_rationale_markers(
                has_explicit_rule_transitions,
                status,
            ),
            has_explicit_rule_transitions ==> !res,
    {
        !has_explicit_rule_transitions && verified_status_applies_rule_transitions(status)
    }

    /// Verus-verified implementation of [`check_ruling_contradicts_trade_off_winner`].
    #[must_use]
    pub(crate) const fn verified_ruling_contradicts_trade_off_winner(
        verdict: HumanVerdict,
        transition_targets_winner: bool,
    ) -> (res: bool)
        ensures
            res == spec_ruling_contradicts_trade_off_winner(verdict, transition_targets_winner),
            res ==> spec_verdict_applies_rule_transitions(verdict),
            res ==> transition_targets_winner,
            !transition_targets_winner ==> !res,
    {
        verified_verdict_applies_rule_transitions(verdict) && transition_targets_winner
    }

    /// Proof that `spec_ruling_contradicts_trade_off_winner` fires iff an agreeing verdict
    /// targets the trade-off winner, and never fires when no explicit transition targets it.
    #[cfg(verus_keep_ghost)]
    pub proof fn lemma_ruling_contradiction_blocks_agreeing_winner_transition(
        verdict: HumanVerdict,
        transition_targets_winner: bool,
    )
        ensures
            spec_ruling_contradicts_trade_off_winner(verdict, transition_targets_winner)
                <==> (spec_verdict_applies_rule_transitions(verdict) && transition_targets_winner),
            !transition_targets_winner
                ==> !spec_ruling_contradicts_trade_off_winner(verdict, transition_targets_winner),
    {}

    /// Proof that for every human verdict (agreeing or non-agreeing) and every legal,
    /// non-contradictory single-ruling preference update
    /// (`!(is_trade_off_winner && is_trade_off_yielding)` from `TradeOffCaseStudy` and
    /// `!spec_ruling_contradicts_trade_off_winner(verdict, is_trade_off_winner && explicit_transition is Some)`
    /// from the contradiction guard), live planning under `verdict` and log replay under
    /// `spec_human_verdict_status(verdict)` produce the exact same `PreferenceStatus`.
    #[cfg(verus_keep_ghost)]
    pub proof fn lemma_non_contradictory_ruling_live_equals_replay(
        verdict: HumanVerdict,
        initial: PreferenceStatus,
        is_trade_off_winner: bool,
        is_trade_off_yielding: bool,
        explicit_transition: Option<RuleTransitionKind>,
    )
        requires
            !(is_trade_off_winner && is_trade_off_yielding),
            !spec_ruling_contradicts_trade_off_winner(
                verdict,
                is_trade_off_winner && explicit_transition is Some,
            ),
            spec_verdict_applies_rule_transitions(verdict) ==> (
                (is_trade_off_yielding
                    ==> spec_preference_transition(initial, PreferenceStatus::Superseded))
                && match explicit_transition {
                    Some(kind) => spec_preference_transition(initial, kind.spec_target_status()),
                    None => true,
                }
            ),
        ensures
            spec_live_ruling_preference_status(
                verdict,
                initial,
                is_trade_off_winner,
                is_trade_off_yielding,
                explicit_transition,
            ) == spec_replay_ruling_preference_status(
                spec_human_verdict_status(verdict),
                initial,
                is_trade_off_winner,
                is_trade_off_yielding,
                explicit_transition,
            ),
    {}

    /// Proof that a non-agreeing human ruling (`Rejected`, `Deferred`, or `Contested`) leaves
    /// every preference rule in its exact `initial` `PreferenceStatus` across both live
    /// planning and log replay, even when carrying a `TradeOffCaseStudy` (`is_trade_off_winner`
    /// or `is_trade_off_yielding`) or any `explicit_transition`.
    #[cfg(verus_keep_ghost)]
    pub proof fn lemma_non_agreeing_ruling_leaves_preferences_unchanged(
        verdict: HumanVerdict,
        initial: PreferenceStatus,
        is_trade_off_winner: bool,
        is_trade_off_yielding: bool,
        explicit_transition: Option<RuleTransitionKind>,
    )
        requires
            !spec_verdict_applies_rule_transitions(verdict),
        ensures
            !spec_status_applies_rule_transitions(spec_human_verdict_status(verdict)),
            spec_live_ruling_preference_status(
                verdict,
                initial,
                is_trade_off_winner,
                is_trade_off_yielding,
                explicit_transition,
            ) == initial,
            spec_replay_ruling_preference_status(
                spec_human_verdict_status(verdict),
                initial,
                is_trade_off_winner,
                is_trade_off_yielding,
                explicit_transition,
            ) == initial,
    {}

    /// Proof that violating the non-contradiction guard on a `Contested` trade-off winner
    /// under any agreeing verdict strictly diverges between live planning (`Active`) and log
    /// replay (`Superseded` or `Retired`), establishing necessity as well as sufficiency of the
    /// guard.
    #[cfg(verus_keep_ghost)]
    pub proof fn lemma_contested_winner_transition_witnesses_divergence(
        verdict: HumanVerdict,
        kind: RuleTransitionKind,
    )
        requires
            spec_verdict_applies_rule_transitions(verdict),
        ensures
            spec_live_ruling_preference_status(
                verdict,
                PreferenceStatus::Contested,
                true,
                false,
                Some(kind),
            ) == PreferenceStatus::Active,
            spec_replay_ruling_preference_status(
                spec_human_verdict_status(verdict),
                PreferenceStatus::Contested,
                true,
                false,
                Some(kind),
            ) == kind.spec_target_status(),
            spec_live_ruling_preference_status(
                verdict,
                PreferenceStatus::Contested,
                true,
                false,
                Some(kind),
            ) != spec_replay_ruling_preference_status(
                spec_human_verdict_status(verdict),
                PreferenceStatus::Contested,
                true,
                false,
                Some(kind),
            ),
    {}

    /// Proof that verdict-level and claim-status-level rule-transition authorization agree
    /// identically under `spec_human_verdict_status`.
    #[cfg(verus_keep_ghost)]
    pub proof fn lemma_verdict_and_status_rule_transitions_agree(verdict: HumanVerdict)
        ensures
            spec_verdict_applies_rule_transitions(verdict)
                <==> spec_status_applies_rule_transitions(spec_human_verdict_status(verdict)),
    {}

    /// Proof that any ruling carrying explicit `rule_transitions` never parses legacy
    /// markers out of free-form rationale text under any `ClaimStatus`.
    #[cfg(verus_keep_ghost)]
    pub proof fn lemma_explicit_rule_transitions_never_parse_rationale(status: ClaimStatus)
        ensures
            !spec_should_parse_legacy_rationale_markers(true, status),
    {}

    /// Proof that every `RuleTransitionKind` maps exclusively to an absorbing terminal
    /// `PreferenceStatus` and never produces `Active` or `Contested`.
    #[cfg(verus_keep_ghost)]
    pub proof fn lemma_rule_transition_kind_always_terminal(kind: RuleTransitionKind)
        ensures
            kind.spec_target_status().spec_is_terminal(),
            !kind.spec_target_status().spec_is_active(),
    {}

    /// Closed four-state classification of existing proposals for one rule
    /// relative to its latest supporting observation.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub enum BacktestProposalPresence {
        /// No proposal for this rule exists in the causal signal log.
        None,
        /// A non-terminal proposal (`Proposed`, `Accepted`, or `Contested`) is already active.
        Active,
        /// The latest proposal reached a terminal status (`Rejected` or `Superseded`) at or after
        /// the latest supporting observation, so no newer evidence supersedes that decision.
        DecidedForLatestBacktest,
        /// The latest proposal reached a terminal status (`Rejected` or `Superseded`) strictly
        /// before a newer supporting observation was recorded.
        TerminalBeforeNewBacktest,
    }

    impl BacktestProposalPresence {
        /// Spec predicate identifying proposal states that permit emitting or recording a
        /// new proposal without duplicating an active or already-decided claim.
        pub open spec fn spec_allows_new_proposal(self) -> bool {
            matches!(self, Self::None | Self::TerminalBeforeNewBacktest)
        }

        /// Return `true` iff a new proposal may be emitted or recorded for this rule.
        #[must_use]
        pub const fn allows_new_proposal(self) -> (res: bool)
            ensures
                res == self.spec_allows_new_proposal(),
                (self == Self::Active || self == Self::DecidedForLatestBacktest) ==> !res,
        {
            matches!(self, Self::None | Self::TerminalBeforeNewBacktest)
        }
    }

    /// Closed four-state eligibility verdict deciding whether `plan_promotions` emits a
    /// backtest-rule proposal for a `detector_rule`.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub enum BacktestProposalEligibility {
        /// Emit a backtest-rule proposal targeting `detector_rule`.
        Eligible,
        /// Suppress: latest backtest missed the pre-fix defect (`BacktestVerdict::MissedPreFix`).
        SuppressedMissedPreFix,
        /// Suppress: latest backtest had post-fix false positives (`BacktestVerdict::PostFixFalsePositive`).
        SuppressedPostFixFalsePositive,
        /// Suppress: an active proposal or already-decided proposal for the latest backtest exists.
        SuppressedAlreadyRecorded,
    }

    impl BacktestProposalEligibility {
        /// Spec predicate identifying an eligible backtest promotion proposal.
        pub open spec fn spec_is_eligible(self) -> bool {
            matches!(self, Self::Eligible)
        }

        /// Return `true` iff `plan_promotions` should emit a proposal for this backtested rule.
        #[must_use]
        pub const fn is_eligible(self) -> (res: bool)
            ensures
                res == self.spec_is_eligible(),
                res <==> (self == Self::Eligible),
        {
            matches!(self, Self::Eligible)
        }
    }

    /// Spec classification of existing proposal presence for a rule given the latest
    /// proposal's effective [`ClaimStatus`] and whether a newer observation arrived after
    /// that proposal's latest ruling.
    pub open spec fn spec_classify_backtest_proposal_presence(
        latest_proposal_status: Option<ClaimStatus>,
        observation_newer_than_decision: bool,
    ) -> BacktestProposalPresence {
        match latest_proposal_status {
            None => BacktestProposalPresence::None,
            Some(status) => {
                if !status.spec_is_terminal() {
                    BacktestProposalPresence::Active
                } else if observation_newer_than_decision {
                    BacktestProposalPresence::TerminalBeforeNewBacktest
                } else {
                    BacktestProposalPresence::DecidedForLatestBacktest
                }
            }
        }
    }

    /// Spec eligibility decision combining the latest backtest [`BacktestVerdict`] with
    /// [`BacktestProposalPresence`].
    pub open spec fn spec_backtest_proposal_eligibility(
        latest_verdict: BacktestVerdict,
        presence: BacktestProposalPresence,
    ) -> BacktestProposalEligibility {
        match latest_verdict {
            BacktestVerdict::MissedPreFix => BacktestProposalEligibility::SuppressedMissedPreFix,
            BacktestVerdict::PostFixFalsePositive => {
                BacktestProposalEligibility::SuppressedPostFixFalsePositive
            }
            BacktestVerdict::CleanCatch => match presence {
                BacktestProposalPresence::None
                | BacktestProposalPresence::TerminalBeforeNewBacktest => {
                    BacktestProposalEligibility::Eligible
                }
                BacktestProposalPresence::Active
                | BacktestProposalPresence::DecidedForLatestBacktest => {
                    BacktestProposalEligibility::SuppressedAlreadyRecorded
                }
            },
        }
    }

    /// Verus-verified implementation of [`check_backtest_proposal_presence`].
    #[must_use]
    pub(crate) const fn verified_classify_backtest_proposal_presence(
        latest_proposal_status: Option<ClaimStatus>,
        observation_newer_than_decision: bool,
    ) -> (res: BacktestProposalPresence)
        ensures
            res == spec_classify_backtest_proposal_presence(
                latest_proposal_status,
                observation_newer_than_decision,
            ),
            (latest_proposal_status is None) <==> (res == BacktestProposalPresence::None),
            (latest_proposal_status matches Some(s) && !s.spec_is_terminal())
                <==> (res == BacktestProposalPresence::Active),
            (latest_proposal_status matches Some(s)
                && s.spec_is_terminal()
                && observation_newer_than_decision)
                <==> (res == BacktestProposalPresence::TerminalBeforeNewBacktest),
            (latest_proposal_status matches Some(s)
                && s.spec_is_terminal()
                && !observation_newer_than_decision)
                <==> (res == BacktestProposalPresence::DecidedForLatestBacktest),
    {
        match latest_proposal_status {
            None => BacktestProposalPresence::None,
            Some(status) => {
                if !status.is_terminal() {
                    BacktestProposalPresence::Active
                } else if observation_newer_than_decision {
                    BacktestProposalPresence::TerminalBeforeNewBacktest
                } else {
                    BacktestProposalPresence::DecidedForLatestBacktest
                }
            }
        }
    }

    /// Verus-verified implementation of [`check_backtest_proposal_eligibility`].
    #[must_use]
    pub(crate) const fn verified_backtest_proposal_eligibility(
        latest_verdict: BacktestVerdict,
        presence: BacktestProposalPresence,
    ) -> (res: BacktestProposalEligibility)
        ensures
            res == spec_backtest_proposal_eligibility(latest_verdict, presence),
            res.spec_is_eligible()
                <==> (latest_verdict.spec_is_clean_catch() && presence.spec_allows_new_proposal()),
            !latest_verdict.spec_is_clean_catch() ==> !res.spec_is_eligible(),
            !presence.spec_allows_new_proposal() ==> !res.spec_is_eligible(),
    {
        match latest_verdict {
            BacktestVerdict::MissedPreFix => BacktestProposalEligibility::SuppressedMissedPreFix,
            BacktestVerdict::PostFixFalsePositive => {
                BacktestProposalEligibility::SuppressedPostFixFalsePositive
            }
            BacktestVerdict::CleanCatch => {
                if presence.allows_new_proposal() {
                    BacktestProposalEligibility::Eligible
                } else {
                    BacktestProposalEligibility::SuppressedAlreadyRecorded
                }
            }
        }
    }

    /// Proof that non-clean backtest verdicts (`MissedPreFix` and `PostFixFalsePositive`)
    /// are never eligible for backtest promotion proposals under any proposal presence.
    #[cfg(verus_keep_ghost)]
    pub proof fn lemma_non_clean_backtest_never_eligible(
        verdict: BacktestVerdict,
        presence: BacktestProposalPresence,
    )
        requires
            !verdict.spec_is_clean_catch(),
        ensures
            !spec_backtest_proposal_eligibility(verdict, presence).spec_is_eligible(),
    {}

    /// Proof that an active (non-terminal) proposal — including any ratified `Accepted`
    /// rule — is never re-proposed, even when a newer clean backtest is recorded afterward
    /// (for example during burn-down execution).
    #[cfg(verus_keep_ghost)]
    pub proof fn lemma_active_proposal_never_reproposed(
        verdict: BacktestVerdict,
        status: ClaimStatus,
        observation_newer_than_decision: bool,
    )
        requires
            !status.spec_is_terminal(),
        ensures
            spec_classify_backtest_proposal_presence(
                Some(status),
                observation_newer_than_decision,
            ) == BacktestProposalPresence::Active,
            !spec_backtest_proposal_eligibility(
                verdict,
                spec_classify_backtest_proposal_presence(
                    Some(status),
                    observation_newer_than_decision,
                ),
            )
            .spec_is_eligible(),
    {}

    /// Proof characterizing exact soundness of backtest promotion proposal eligibility:
    /// a proposal is eligible iff the latest backtest is `CleanCatch` and either no
    /// proposal exists or the latest proposal reached a terminal status strictly before
    /// a newer backtest observation.
    #[cfg(verus_keep_ghost)]
    pub proof fn lemma_backtest_proposal_eligibility_sound(
        verdict: BacktestVerdict,
        latest_proposal_status: Option<ClaimStatus>,
        observation_newer_than_decision: bool,
    )
        ensures
            spec_backtest_proposal_eligibility(
                verdict,
                spec_classify_backtest_proposal_presence(
                    latest_proposal_status,
                    observation_newer_than_decision,
                ),
            )
            .spec_is_eligible()
                <==> (verdict == BacktestVerdict::CleanCatch
                    && match latest_proposal_status {
                        None => true,
                        Some(status) => status.spec_is_terminal() && observation_newer_than_decision,
                    }),
    {}

    /// Proof that sandboxed burn-down never executes when `Disabled`, never executes
    /// on unratified rules, and never executes `DraftBranch` on protected or invalid
    /// Git branch names.
    #[cfg(verus_keep_ghost)]
    pub proof fn lemma_burndown_gate_sound(
        mode: BurndownMode,
        rule_status: Option<ClaimStatus>,
        branch_safety: DraftBranchSafety,
    )
        ensures
            (mode == BurndownMode::Disabled)
                ==> (spec_burndown_gate(mode, rule_status, branch_safety)
                    == BurndownGateStatus::Disabled
                    && !spec_burndown_gate(mode, rule_status, branch_safety)
                        .spec_permits_execution()),
            (rule_status != Some(ClaimStatus::Accepted))
                ==> !spec_burndown_gate(mode, rule_status, branch_safety)
                    .spec_permits_execution(),
            (mode == BurndownMode::DraftBranch && branch_safety != DraftBranchSafety::SafeDraft)
                ==> !spec_burndown_gate(mode, rule_status, branch_safety)
                    .spec_permits_execution(),
            spec_burndown_gate(mode, rule_status, branch_safety).spec_permits_execution()
                <==> (mode.spec_mutates_workspace_or_plan()
                    && rule_status == Some(ClaimStatus::Accepted)
                    && (mode == BurndownMode::QueuePlanTask
                        || branch_safety.spec_is_safe_draft())),
    {}
}

/// Classify a historical backtest evaluation into its [`BacktestVerdict`].
#[must_use]
pub const fn check_backtest_verdict(
    pre_fix_caught: bool,
    post_fix_false_positives: u32,
) -> BacktestVerdict {
    verified_backtest_verdict(pre_fix_caught, post_fix_false_positives)
}

/// Map a [`CandidateDetectorKind`] to its target [`PreventionLayer`].
#[must_use]
pub const fn check_candidate_target_layer(kind: CandidateDetectorKind) -> PreventionLayer {
    verified_candidate_target_layer(kind)
}

/// Map a [`CandidateDetectorKind`] to its automated [`SignalSource`].
#[must_use]
pub const fn check_candidate_signal_source(kind: CandidateDetectorKind) -> SignalSource {
    verified_candidate_signal_source(kind)
}

/// Evaluate the Verus-verified sandboxed burn-down authorization gate.
#[must_use]
pub const fn check_burndown_gate(
    mode: BurndownMode,
    rule_status: Option<ClaimStatus>,
    branch_safety: DraftBranchSafety,
) -> BurndownGateStatus {
    verified_burndown_gate(mode, rule_status, branch_safety)
}

/// Classify whether an existing proposal for a rule blocks emitting or recording a new
/// proposal relative to the latest supporting observation.
#[must_use]
pub const fn check_backtest_proposal_presence(
    latest_proposal_status: Option<ClaimStatus>,
    observation_newer_than_decision: bool,
) -> BacktestProposalPresence {
    verified_classify_backtest_proposal_presence(
        latest_proposal_status,
        observation_newer_than_decision,
    )
}

/// Evaluate whether `plan_promotions` should emit a backtest-rule promotion proposal
/// given the latest backtest [`BacktestVerdict`] and [`BacktestProposalPresence`].
#[must_use]
pub const fn check_backtest_proposal_eligibility(
    latest_verdict: BacktestVerdict,
    presence: BacktestProposalPresence,
) -> BacktestProposalEligibility {
    verified_backtest_proposal_eligibility(latest_verdict, presence)
}

/// Map a root [`FailureClass`] to its target [`PreventionLayer`].
#[must_use]
pub const fn check_failure_class_target_layer(class: FailureClass) -> PreventionLayer {
    verified_failure_class_target_layer(class)
}

/// Route a weakness monotonically along the [`PreventionLayer`] ladder without regressing.
#[must_use]
pub const fn check_route_prevention_layer(
    current: PreventionLayer,
    recommended: PreventionLayer,
) -> PreventionLayer {
    verified_route_prevention_layer(current, recommended)
}

/// Promote a [`PreventionLayer`] one rung stronger, saturating at [`PreventionLayer::TypeShape`].
#[must_use]
pub const fn check_promote_one_layer(layer: PreventionLayer) -> PreventionLayer {
    verified_promote_one_layer(layer)
}

/// Compute the non-negative strength gain (`0..=4`) from `current` to `target`.
#[must_use]
pub const fn check_layer_gain(current: PreventionLayer, target: PreventionLayer) -> u8 {
    verified_layer_gain(current, target)
}

/// Classify whether a signal enters the dedicated [`SignalLane::OrthogonalChallenge`] lane.
#[must_use]
pub const fn check_orthogonal_challenge_kind(
    source: SignalSource,
    status: ClaimStatus,
    body_kind: SignalBodyKind,
    has_disconfirming_witness: bool,
) -> Option<OrthogonalChallengeKind> {
    verified_orthogonal_challenge_kind(source, status, body_kind, has_disconfirming_witness)
}

/// Route a signal into [`SignalLane::OrthogonalChallenge`] whenever `challenge_kind` is `Some`,
/// independently of `alignment_score`.
#[must_use]
pub const fn check_challenge_lane(
    challenge_kind: Option<OrthogonalChallengeKind>,
    alignment_score: u32,
) -> SignalLane {
    verified_challenge_lane(challenge_kind, alignment_score)
}

/// Evaluate the fail-closed [`RetirementGateStatus`] of a compaction mutation exit check.
#[must_use]
pub const fn check_retirement_gate(
    replacement: PreventionLayer,
    retired: PreventionLayer,
    mutants_tested: u32,
    mutants_killed: u32,
) -> RetirementGateStatus {
    verified_retirement_gate(replacement, retired, mutants_tested, mutants_killed)
}

/// Verify whether transitioning a preference rule from `current` to `next` is permitted.
#[must_use]
pub const fn check_preference_transition(
    current: PreferenceStatus,
    next: PreferenceStatus,
) -> bool {
    verified_preference_transition(current, next)
}

/// Compute the deterministic event-linked alignment score for a promotion proposal.
#[must_use]
pub const fn check_alignment_score(
    recurrence_count: u16,
    matched_active_preferences: u16,
    layer_gain: u8,
    stratum: WorkStratum,
    has_clean_backtest: bool,
) -> u32 {
    verified_alignment_score(
        recurrence_count,
        matched_active_preferences,
        layer_gain,
        stratum,
        has_clean_backtest,
    )
}

/// Verify whether a raw numeric `format_version` wire discriminator is supported (`1`).
#[must_use]
pub const fn check_format_version_wire(raw: u8) -> bool {
    verified_format_version_wire(raw)
}

/// Verify whether transitioning a claim directly from `current` to `next` is permitted.
///
/// Terminal states (`Superseded`, `Rejected`) are absorbing; raw `Observed` signals
/// may never auto-transition to `Accepted`; and self-transitions are forbidden.
#[must_use]
pub const fn check_claim_transition(current: ClaimStatus, next: ClaimStatus) -> bool {
    verified_claim_transition(current, next)
}

/// Verify whether a guardrail at `proposed` may supersede an older guardrail at `older`
/// without regressing downward along the prevention ladder.
#[must_use]
pub const fn check_layer_supersedes(proposed: PreventionLayer, older: PreventionLayer) -> bool {
    verified_layer_supersedes(proposed, older)
}

/// Verify whether `source` is authorized to emit a signal carrying `target`.
///
/// Automated producers may emit observations, inferences, proposals, and contested
/// tensions, but can never unilaterally mint `Accepted`, `Superseded`, or `Rejected`.
/// `HumanRuling` may emit rulings (`Accepted`, `Contested`, `Superseded`, `Rejected`,
/// or `Proposed` for deferred/modified proposals) but never raw `Observed`/`Inferred`.
#[must_use]
pub const fn check_source_allows_status(source: SignalSource, target: ClaimStatus) -> bool {
    verified_source_allows_status(source, target)
}

/// Map a [`HumanVerdict`] totally to its resulting [`ClaimStatus`].
#[must_use]
pub const fn check_human_verdict_status(verdict: HumanVerdict) -> ClaimStatus {
    verified_human_verdict_status(verdict)
}

/// Verify whether a `SignalBodyKind`, `ClaimStatus`, and optional `HumanVerdict`
/// form a compatible signal state.
#[must_use]
pub const fn check_body_status_compatible(
    kind: SignalBodyKind,
    status: ClaimStatus,
    verdict: Option<HumanVerdict>,
) -> bool {
    verified_body_status_compatible(kind, status, verdict)
}

/// Verify whether `verdict` is authorized to apply preference rule transitions.
#[must_use]
pub const fn check_verdict_applies_rule_transitions(verdict: HumanVerdict) -> bool {
    verified_verdict_applies_rule_transitions(verdict)
}

/// Verify whether a human ruling carrying `status` is authorized to apply preference rule transitions.
#[must_use]
pub const fn check_status_applies_rule_transitions(status: ClaimStatus) -> bool {
    verified_status_applies_rule_transitions(status)
}

/// Verify whether replay should fall back to legacy rationale marker extraction.
#[must_use]
pub const fn check_should_parse_legacy_rationale_markers(
    has_explicit_rule_transitions: bool,
    status: ClaimStatus,
) -> bool {
    verified_should_parse_legacy_rationale_markers(has_explicit_rule_transitions, status)
}

/// Verify whether a human ruling contradicts itself by applying a rule transition to its own
/// trade-off winner.
#[must_use]
pub const fn check_ruling_contradicts_trade_off_winner(
    verdict: HumanVerdict,
    transition_targets_winner: bool,
) -> bool {
    verified_ruling_contradicts_trade_off_winner(verdict, transition_targets_winner)
}

/// Verify whether a historical backtest caught the pre-fix defect with zero post-fix
/// false positives.
#[must_use]
pub const fn check_clean_backtest_catch(
    pre_fix_caught: bool,
    post_fix_false_positives: u32,
) -> bool {
    verified_clean_backtest_catch(pre_fix_caught, post_fix_false_positives)
}
