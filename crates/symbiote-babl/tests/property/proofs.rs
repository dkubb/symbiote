use proptest::prelude::*;

use super::{
    check_claim_transition, check_format_version_wire, check_human_verdict_status,
    check_layer_supersedes, check_source_allows_status,
};
use crate::domain::{ClaimStatus, HumanVerdict, PreventionLayer, SignalSource};

proptest! {
    #[test]
    fn format_version_wire_check_matches_exact_v1_predicate(raw in any::<u8>()) {
        prop_assert_eq!(check_format_version_wire(raw), raw == 1);
    }

    #[test]
    fn claim_transition_law_preserves_terminal_absorption_and_anti_reflexivity(
        cur in prop::sample::select(ClaimStatus::members()),
        next in prop::sample::select(ClaimStatus::members()),
    ) {
        let allowed = check_claim_transition(cur, next);
        if cur.is_terminal() {
            prop_assert!(!allowed);
        }
        if cur == next {
            prop_assert!(!allowed);
        }
        if cur == ClaimStatus::Observed && next == ClaimStatus::Accepted {
            prop_assert!(!allowed);
        }
        prop_assert_eq!(allowed, cur.can_transition_to(next));
    }

    #[test]
    fn prevention_layer_supersession_is_total_reflexive_and_antisymmetric(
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
    }

    #[test]
    fn source_authorization_and_human_verdict_mapping_agree(
        src in prop::sample::select(SignalSource::members()),
        st in prop::sample::select(ClaimStatus::members()),
        verdict in prop::sample::select(HumanVerdict::members()),
    ) {
        if src.is_automated() && st.requires_human_ruling() {
            prop_assert!(!check_source_allows_status(src, st));
        }
        if src.is_human() && st.is_raw_observation() {
            prop_assert!(!check_source_allows_status(src, st));
        }
        let mapped = check_human_verdict_status(verdict);
        prop_assert!(check_source_allows_status(SignalSource::HumanRuling, mapped));
    }
}
