use super::{
    check_body_status_compatible, check_claim_transition, check_clean_backtest_catch,
    check_format_version_wire, check_human_verdict_status, check_layer_supersedes,
    check_source_allows_status,
};
use crate::domain::{ClaimStatus, HumanVerdict, PreventionLayer, SignalSource};
use crate::event::SignalBodyKind;

mod check_format_version_wire {
    use super::*;

    #[test]
    fn accepts_only_one() {
        assert!(!check_format_version_wire(0));
        assert!(check_format_version_wire(1));
        assert!(!check_format_version_wire(2));
        assert!(!check_format_version_wire(u8::MAX));
    }
}

mod check_claim_transition {
    use super::*;

    #[test]
    fn matches_exact_transition_table() {
        for &cur in ClaimStatus::members() {
            for &next in ClaimStatus::members() {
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
}

mod check_layer_supersedes {
    use super::*;

    #[test]
    fn matches_prevention_ladder_rank_order() {
        for &a in PreventionLayer::members() {
            for &b in PreventionLayer::members() {
                assert_eq!(check_layer_supersedes(a, b), a.strength_rank() >= b.strength_rank());
            }
        }
    }
}

mod check_source_allows_status {
    use super::*;

    #[test]
    fn enforces_automated_and_human_ruling_boundaries() {
        for &src in SignalSource::members() {
            for &st in ClaimStatus::members() {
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
    }
}

mod check_human_verdict_status {
    use super::*;

    #[test]
    fn maps_every_verdict_to_expected_authorized_status() {
        assert_eq!(check_human_verdict_status(HumanVerdict::Accepted), ClaimStatus::Accepted);
        assert_eq!(check_human_verdict_status(HumanVerdict::Modified), ClaimStatus::Accepted);
        assert_eq!(check_human_verdict_status(HumanVerdict::Rejected), ClaimStatus::Rejected);
        assert_eq!(check_human_verdict_status(HumanVerdict::Contested), ClaimStatus::Contested);
        assert_eq!(check_human_verdict_status(HumanVerdict::Deferred), ClaimStatus::Proposed);
    }
}

mod check_body_status_compatible {
    use super::*;

    #[test]
    fn matches_exhaustive_body_status_verdict_matrix() {
        for &kind in SignalBodyKind::members() {
            for &st in ClaimStatus::members() {
                let expected_none = match kind {
                    SignalBodyKind::Observation => {
                        matches!(st, ClaimStatus::Observed | ClaimStatus::Inferred)
                    }
                    SignalBodyKind::Proposal => {
                        matches!(st, ClaimStatus::Proposed | ClaimStatus::Superseded)
                    }
                    SignalBodyKind::PreferenceTension => st == ClaimStatus::Contested,
                    SignalBodyKind::HumanRuling => false,
                };
                assert_eq!(check_body_status_compatible(kind, st, None), expected_none);
                for &v in HumanVerdict::members() {
                    let expected_some =
                        kind == SignalBodyKind::HumanRuling && check_human_verdict_status(v) == st;
                    assert_eq!(check_body_status_compatible(kind, st, Some(v)), expected_some);
                }
            }
        }
    }
}

mod check_clean_backtest_catch {
    use super::*;

    #[test]
    fn holds_iff_pre_fix_caught_and_zero_false_positives() {
        assert!(check_clean_backtest_catch(true, 0));
        assert!(!check_clean_backtest_catch(true, 1));
        assert!(!check_clean_backtest_catch(false, 0));
        assert!(!check_clean_backtest_catch(false, 2));
    }
}
