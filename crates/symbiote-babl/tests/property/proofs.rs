use proptest::prelude::*;

use super::{
    check_body_status_compatible, check_claim_transition, check_clean_backtest_catch,
    check_format_version_wire, check_human_verdict_status, check_layer_supersedes,
    check_source_allows_status,
};
use crate::domain::{ClaimStatus, HumanVerdict, PreventionLayer, SignalSource};
use crate::event::SignalBodyKind;

mod check_format_version_wire {
    use super::*;

    proptest! {
        #[test]
        fn matches_exact_v1_predicate(raw in any::<u8>()) {
            prop_assert_eq!(check_format_version_wire(raw), raw == 1);
        }
    }
}

mod check_claim_transition {
    use super::*;

    proptest! {
        #[test]
        fn preserves_terminal_absorption_and_anti_reflexivity(
            cur in prop::sample::select(ClaimStatus::members()),
            next in prop::sample::select(ClaimStatus::members()),
        ) {
            let allowed = check_claim_transition(cur, next);
            if cur.is_terminal() || cur == next {
                prop_assert!(!allowed);
            }
            if cur == ClaimStatus::Observed && next == ClaimStatus::Accepted {
                prop_assert!(!allowed);
            }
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
            prop_assert_eq!(allowed, expected);
        }
    }
}

mod check_layer_supersedes {
    use super::*;

    proptest! {
        #[test]
        fn is_total_reflexive_and_antisymmetric(
            a in prop::sample::select(PreventionLayer::members()),
            b in prop::sample::select(PreventionLayer::members()),
            c in prop::sample::select(PreventionLayer::members()),
        ) {
            prop_assert!(check_layer_supersedes(a, a));
            if check_layer_supersedes(a, b) && check_layer_supersedes(b, a) {
                prop_assert_eq!(a, b);
            }
            if check_layer_supersedes(a, b) && check_layer_supersedes(b, c) {
                prop_assert!(check_layer_supersedes(a, c));
            }
            prop_assert_eq!(check_layer_supersedes(a, b), a.strength_rank() >= b.strength_rank());
        }
    }
}

mod check_source_allows_status {
    use super::*;

    proptest! {
        #[test]
        fn enforces_source_and_status_authorization_matrix(
            src in prop::sample::select(SignalSource::members()),
            st in prop::sample::select(ClaimStatus::members()),
        ) {
            if src.is_automated() && st.requires_human_ruling() {
                prop_assert!(!check_source_allows_status(src, st));
            }
            if src.is_human() && st.is_raw_observation() {
                prop_assert!(!check_source_allows_status(src, st));
            }
            let expected = if src.is_human() {
                !matches!(st, ClaimStatus::Observed | ClaimStatus::Inferred)
            } else {
                !st.requires_human_ruling()
            };
            prop_assert_eq!(check_source_allows_status(src, st), expected);
        }
    }
}

mod check_human_verdict_status {
    use super::*;

    proptest! {
        #[test]
        fn maps_every_verdict_to_authorized_claim_status(
            verdict in prop::sample::select(HumanVerdict::members()),
        ) {
            let mapped = check_human_verdict_status(verdict);
            prop_assert!(check_source_allows_status(SignalSource::HumanRuling, mapped));
            let expected = match verdict {
                HumanVerdict::Accepted | HumanVerdict::Modified => ClaimStatus::Accepted,
                HumanVerdict::Rejected => ClaimStatus::Rejected,
                HumanVerdict::Contested => ClaimStatus::Contested,
                HumanVerdict::Deferred => ClaimStatus::Proposed,
            };
            prop_assert_eq!(mapped, expected);
        }
    }
}

mod check_body_status_compatible {
    use super::*;

    proptest! {
        #[test]
        fn matches_exact_compatibility_spec(
            kind in prop::sample::select(SignalBodyKind::members()),
            st in prop::sample::select(ClaimStatus::members()),
            verdict in prop::option::of(prop::sample::select(HumanVerdict::members())),
        ) {
            let expected = match kind {
                SignalBodyKind::Observation => {
                    verdict.is_none() && matches!(st, ClaimStatus::Observed | ClaimStatus::Inferred)
                }
                SignalBodyKind::Proposal => {
                    verdict.is_none() && matches!(st, ClaimStatus::Proposed | ClaimStatus::Superseded)
                }
                SignalBodyKind::PreferenceTension => verdict.is_none() && st == ClaimStatus::Contested,
                SignalBodyKind::HumanRuling => {
                    verdict.is_some_and(|v| check_human_verdict_status(v) == st)
                }
            };
            prop_assert_eq!(check_body_status_compatible(kind, st, verdict), expected);
        }
    }
}

mod check_clean_backtest_catch {
    use super::*;

    proptest! {
        #[test]
        fn holds_iff_pre_fix_caught_and_zero_false_positives(
            pre_fix_caught in any::<bool>(),
            post_fix_fps in 0u32..4,
        ) {
            prop_assert_eq!(
                check_clean_backtest_catch(pre_fix_caught, post_fix_fps),
                pre_fix_caught && post_fix_fps == 0
            );
        }
    }
}
