use alloc::borrow::Cow;
use alloc::string::String;
use proptest::prelude::*;
use schemars::JsonSchema;

use super::{PetriNet, Transition, TransitionBody};
use crate::id::GuardTag;

fn pick_transition_body_id(action: u8, guard: u8) -> Cow<'static, str> {
    match (action % 3, guard % 3) {
        (0, 0) => <TransitionBody<String, GuardTag> as JsonSchema>::schema_id(),
        (0, 1) => <TransitionBody<String, u16> as JsonSchema>::schema_id(),
        (0, _) => <TransitionBody<String, bool> as JsonSchema>::schema_id(),
        (1, 0) => <TransitionBody<u16, GuardTag> as JsonSchema>::schema_id(),
        (1, 1) => <TransitionBody<u16, u16> as JsonSchema>::schema_id(),
        (1, _) => <TransitionBody<u16, bool> as JsonSchema>::schema_id(),
        (_, 0) => <TransitionBody<bool, GuardTag> as JsonSchema>::schema_id(),
        (_, 1) => <TransitionBody<bool, u16> as JsonSchema>::schema_id(),
        (_, _) => <TransitionBody<bool, bool> as JsonSchema>::schema_id(),
    }
}

fn pick_transition_id(action: u8, guard: u8) -> Cow<'static, str> {
    match (action % 3, guard % 3) {
        (0, 0) => <Transition<String, GuardTag> as JsonSchema>::schema_id(),
        (0, 1) => <Transition<String, u16> as JsonSchema>::schema_id(),
        (0, _) => <Transition<String, bool> as JsonSchema>::schema_id(),
        (1, 0) => <Transition<u16, GuardTag> as JsonSchema>::schema_id(),
        (1, 1) => <Transition<u16, u16> as JsonSchema>::schema_id(),
        (1, _) => <Transition<u16, bool> as JsonSchema>::schema_id(),
        (_, 0) => <Transition<bool, GuardTag> as JsonSchema>::schema_id(),
        (_, 1) => <Transition<bool, u16> as JsonSchema>::schema_id(),
        (_, _) => <Transition<bool, bool> as JsonSchema>::schema_id(),
    }
}

fn pick_petri_net_id(action: u8, guard: u8) -> Cow<'static, str> {
    match (action % 3, guard % 3) {
        (0, 0) => <PetriNet<String, GuardTag> as JsonSchema>::schema_id(),
        (0, 1) => <PetriNet<String, u16> as JsonSchema>::schema_id(),
        (0, _) => <PetriNet<String, bool> as JsonSchema>::schema_id(),
        (1, 0) => <PetriNet<u16, GuardTag> as JsonSchema>::schema_id(),
        (1, 1) => <PetriNet<u16, u16> as JsonSchema>::schema_id(),
        (1, _) => <PetriNet<u16, bool> as JsonSchema>::schema_id(),
        (_, 0) => <PetriNet<bool, GuardTag> as JsonSchema>::schema_id(),
        (_, 1) => <PetriNet<bool, u16> as JsonSchema>::schema_id(),
        (_, _) => <PetriNet<bool, bool> as JsonSchema>::schema_id(),
    }
}

mod transition_body {
    mod json_schema {
        mod schema_id {
            use super::super::super::*;

            proptest! {
                #[test]
                fn injective_across_parameter_pairs(
                    a1 in 0u8..3,
                    g1 in 0u8..3,
                    a2 in 0u8..3,
                    g2 in 0u8..3,
                ) {
                    let id1 = pick_transition_body_id(a1, g1);
                    let id2 = pick_transition_body_id(a2, g2);
                    prop_assert_eq!(id1 == id2, (a1, g1) == (a2, g2));
                    prop_assert!(id1.starts_with("symbiote_petri::net::TransitionBody<"));
                    prop_assert!(id1.contains(", "));
                    prop_assert!(id1.ends_with('>'));
                }
            }
        }
    }
}

mod transition {
    mod json_schema {
        mod schema_id {
            use super::super::super::*;

            proptest! {
                #[test]
                fn injective_across_parameter_pairs(
                    a1 in 0u8..3,
                    g1 in 0u8..3,
                    a2 in 0u8..3,
                    g2 in 0u8..3,
                ) {
                    let id1 = pick_transition_id(a1, g1);
                    let id2 = pick_transition_id(a2, g2);
                    prop_assert_eq!(id1 == id2, (a1, g1) == (a2, g2));
                    prop_assert!(id1.starts_with("symbiote_petri::net::Transition<"));
                    prop_assert!(id1.contains(", "));
                    prop_assert!(id1.ends_with('>'));
                }
            }
        }
    }
}

mod petri_net {
    mod json_schema {
        mod schema_id {
            use super::super::super::*;

            proptest! {
                #[test]
                fn injective_across_parameter_pairs(
                    a1 in 0u8..3,
                    g1 in 0u8..3,
                    a2 in 0u8..3,
                    g2 in 0u8..3,
                ) {
                    let id1 = pick_petri_net_id(a1, g1);
                    let id2 = pick_petri_net_id(a2, g2);
                    prop_assert_eq!(id1 == id2, (a1, g1) == (a2, g2));
                    prop_assert!(id1.starts_with("symbiote_petri::net::PetriNet<"));
                    prop_assert!(id1.contains(", "));
                    prop_assert!(id1.ends_with('>'));
                }
            }
        }
    }
}
