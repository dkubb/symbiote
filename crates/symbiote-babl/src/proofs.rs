//! Verus-verified lifecycle, ladder-ordering, and authorization laws for `symbiote-babl`.

#[cfg(verus_keep_ghost)]
use crate::domain::WorkStratum;
use crate::domain::{ClaimStatus, HumanVerdict, PreventionLayer, SignalSource};
use crate::event::SignalBodyKind;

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
            (verdict == HumanVerdict::Rejected) ==> (res == ClaimStatus::Rejected),
            (verdict == HumanVerdict::Contested) ==> (res == ClaimStatus::Contested),
            (verdict == HumanVerdict::Deferred) ==> (res == ClaimStatus::Proposed),
    {
        match verdict {
            HumanVerdict::Accepted | HumanVerdict::Modified => ClaimStatus::Accepted,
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

/// Verify whether a historical backtest caught the pre-fix defect with zero post-fix
/// false positives.
#[must_use]
pub const fn check_clean_backtest_catch(
    pre_fix_caught: bool,
    post_fix_false_positives: u32,
) -> bool {
    verified_clean_backtest_catch(pre_fix_caught, post_fix_false_positives)
}

#[cfg(test)]
#[path = "../tests/unit/proofs.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/proofs.rs"]
mod proptests;
