use super::{
    check_claim_transition, check_format_version_wire, check_human_verdict_status,
    check_layer_supersedes, check_source_allows_status,
};
use crate::domain::{ClaimStatus, HumanVerdict, PreventionLayer, SignalSource};

#[test]
fn check_format_version_wire_accepts_only_one() {
    assert!(!check_format_version_wire(0));
    assert!(check_format_version_wire(1));
    assert!(!check_format_version_wire(2));
    assert!(!check_format_version_wire(u8::MAX));
}

#[test]
fn check_claim_transition_matches_exact_transition_table() {
    let all = [
        ClaimStatus::Observed,
        ClaimStatus::Inferred,
        ClaimStatus::Proposed,
        ClaimStatus::Accepted,
        ClaimStatus::Contested,
        ClaimStatus::Superseded,
        ClaimStatus::Rejected,
    ];
    for &cur in &all {
        for &next in &all {
            let expected = matches!(
                (cur, next),
                (
                    ClaimStatus::Observed,
                    ClaimStatus::Inferred
                        | ClaimStatus::Proposed
                        | ClaimStatus::Contested
                        | ClaimStatus::Rejected
                ) | (
                    ClaimStatus::Inferred,
                    ClaimStatus::Proposed
                        | ClaimStatus::Contested
                        | ClaimStatus::Superseded
                        | ClaimStatus::Rejected
                ) | (
                    ClaimStatus::Proposed,
                    ClaimStatus::Accepted
                        | ClaimStatus::Contested
                        | ClaimStatus::Superseded
                        | ClaimStatus::Rejected
                ) | (
                    ClaimStatus::Contested,
                    ClaimStatus::Proposed
                        | ClaimStatus::Accepted
                        | ClaimStatus::Superseded
                        | ClaimStatus::Rejected
                ) | (ClaimStatus::Accepted, ClaimStatus::Contested | ClaimStatus::Superseded)
            );
            assert_eq!(check_claim_transition(cur, next), expected);
            if cur.is_terminal() {
                assert!(!check_claim_transition(cur, next));
            }
            if cur == next {
                assert!(!check_claim_transition(cur, next));
            }
        }
    }
    assert!(!check_claim_transition(ClaimStatus::Observed, ClaimStatus::Accepted));
}

#[test]
fn check_layer_supersedes_source_allows_and_verdict_mapping_hold_exhaustively() {
    let layers = [
        PreventionLayer::TypeShape,
        PreventionLayer::BoundaryProof,
        PreventionLayer::DeterministicTool,
        PreventionLayer::Evaluation,
        PreventionLayer::Guidance,
    ];
    for &a in &layers {
        for &b in &layers {
            assert_eq!(check_layer_supersedes(a, b), a.strength_rank() >= b.strength_rank());
        }
    }

    let sources = [
        SignalSource::DstSweep,
        SignalSource::DstCov,
        SignalSource::DstMutants,
        SignalSource::SoftLimit,
        SignalSource::RunPlanTelemetry,
        SignalSource::StaticVerify,
        SignalSource::CrossReview,
        SignalSource::CleanRoomRebuildDrill,
        SignalSource::HumanRuling,
    ];
    let statuses = [
        ClaimStatus::Observed,
        ClaimStatus::Inferred,
        ClaimStatus::Proposed,
        ClaimStatus::Accepted,
        ClaimStatus::Contested,
        ClaimStatus::Superseded,
        ClaimStatus::Rejected,
    ];
    for &src in &sources {
        for &st in &statuses {
            let expected = if src.is_human() {
                matches!(
                    st,
                    ClaimStatus::Proposed
                        | ClaimStatus::Accepted
                        | ClaimStatus::Contested
                        | ClaimStatus::Superseded
                        | ClaimStatus::Rejected
                )
            } else {
                !st.requires_human_ruling()
            };
            assert_eq!(check_source_allows_status(src, st), expected);
        }
    }

    for &verdict in HumanVerdict::members() {
        let mapped = check_human_verdict_status(verdict);
        assert!(check_source_allows_status(SignalSource::HumanRuling, mapped));
    }
}
