use alloc::borrow::Cow;
use alloc::string::String;
use proptest::prelude::*;
use schemars::JsonSchema;

use super::{PetriNet, Transition, TransitionBody};
use crate::id::GuardTag;

struct CommaAction;
impl JsonSchema for CommaAction {
    fn schema_name() -> Cow<'static, str> {
        Cow::Borrowed("CommaAction")
    }
    fn schema_id() -> Cow<'static, str> {
        Cow::Borrowed("A, B")
    }
    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        String::json_schema(generator)
    }
}

struct CommaGuard;
impl JsonSchema for CommaGuard {
    fn schema_name() -> Cow<'static, str> {
        Cow::Borrowed("CommaGuard")
    }
    fn schema_id() -> Cow<'static, str> {
        Cow::Borrowed("B, C")
    }
    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        u16::json_schema(generator)
    }
}

fn pick_transition_body_id(action: u8, guard: u8) -> Cow<'static, str> {
    match (action % 4, guard % 4) {
        (0, 0) => <TransitionBody<String, GuardTag> as JsonSchema>::schema_id(),
        (0, 1) => <TransitionBody<String, u16> as JsonSchema>::schema_id(),
        (0, 2) => <TransitionBody<String, bool> as JsonSchema>::schema_id(),
        (0, _) => <TransitionBody<String, CommaGuard> as JsonSchema>::schema_id(),
        (1, 0) => <TransitionBody<u16, GuardTag> as JsonSchema>::schema_id(),
        (1, 1) => <TransitionBody<u16, u16> as JsonSchema>::schema_id(),
        (1, 2) => <TransitionBody<u16, bool> as JsonSchema>::schema_id(),
        (1, _) => <TransitionBody<u16, CommaGuard> as JsonSchema>::schema_id(),
        (2, 0) => <TransitionBody<bool, GuardTag> as JsonSchema>::schema_id(),
        (2, 1) => <TransitionBody<bool, u16> as JsonSchema>::schema_id(),
        (2, 2) => <TransitionBody<bool, bool> as JsonSchema>::schema_id(),
        (2, _) => <TransitionBody<bool, CommaGuard> as JsonSchema>::schema_id(),
        (_, 0) => <TransitionBody<CommaAction, GuardTag> as JsonSchema>::schema_id(),
        (_, 1) => <TransitionBody<CommaAction, u16> as JsonSchema>::schema_id(),
        (_, 2) => <TransitionBody<CommaAction, bool> as JsonSchema>::schema_id(),
        (_, _) => <TransitionBody<CommaAction, CommaGuard> as JsonSchema>::schema_id(),
    }
}

fn pick_transition_id(action: u8, guard: u8) -> Cow<'static, str> {
    match (action % 4, guard % 4) {
        (0, 0) => <Transition<String, GuardTag> as JsonSchema>::schema_id(),
        (0, 1) => <Transition<String, u16> as JsonSchema>::schema_id(),
        (0, 2) => <Transition<String, bool> as JsonSchema>::schema_id(),
        (0, _) => <Transition<String, CommaGuard> as JsonSchema>::schema_id(),
        (1, 0) => <Transition<u16, GuardTag> as JsonSchema>::schema_id(),
        (1, 1) => <Transition<u16, u16> as JsonSchema>::schema_id(),
        (1, 2) => <Transition<u16, bool> as JsonSchema>::schema_id(),
        (1, _) => <Transition<u16, CommaGuard> as JsonSchema>::schema_id(),
        (2, 0) => <Transition<bool, GuardTag> as JsonSchema>::schema_id(),
        (2, 1) => <Transition<bool, u16> as JsonSchema>::schema_id(),
        (2, 2) => <Transition<bool, bool> as JsonSchema>::schema_id(),
        (2, _) => <Transition<bool, CommaGuard> as JsonSchema>::schema_id(),
        (_, 0) => <Transition<CommaAction, GuardTag> as JsonSchema>::schema_id(),
        (_, 1) => <Transition<CommaAction, u16> as JsonSchema>::schema_id(),
        (_, 2) => <Transition<CommaAction, bool> as JsonSchema>::schema_id(),
        (_, _) => <Transition<CommaAction, CommaGuard> as JsonSchema>::schema_id(),
    }
}

fn pick_petri_net_id(action: u8, guard: u8) -> Cow<'static, str> {
    match (action % 4, guard % 4) {
        (0, 0) => <PetriNet<String, GuardTag> as JsonSchema>::schema_id(),
        (0, 1) => <PetriNet<String, u16> as JsonSchema>::schema_id(),
        (0, 2) => <PetriNet<String, bool> as JsonSchema>::schema_id(),
        (0, _) => <PetriNet<String, CommaGuard> as JsonSchema>::schema_id(),
        (1, 0) => <PetriNet<u16, GuardTag> as JsonSchema>::schema_id(),
        (1, 1) => <PetriNet<u16, u16> as JsonSchema>::schema_id(),
        (1, 2) => <PetriNet<u16, bool> as JsonSchema>::schema_id(),
        (1, _) => <PetriNet<u16, CommaGuard> as JsonSchema>::schema_id(),
        (2, 0) => <PetriNet<bool, GuardTag> as JsonSchema>::schema_id(),
        (2, 1) => <PetriNet<bool, u16> as JsonSchema>::schema_id(),
        (2, 2) => <PetriNet<bool, bool> as JsonSchema>::schema_id(),
        (2, _) => <PetriNet<bool, CommaGuard> as JsonSchema>::schema_id(),
        (_, 0) => <PetriNet<CommaAction, GuardTag> as JsonSchema>::schema_id(),
        (_, 1) => <PetriNet<CommaAction, u16> as JsonSchema>::schema_id(),
        (_, 2) => <PetriNet<CommaAction, bool> as JsonSchema>::schema_id(),
        (_, _) => <PetriNet<CommaAction, CommaGuard> as JsonSchema>::schema_id(),
    }
}

mod transition_body {
    mod json_schema {
        mod schema_id {
            use super::super::super::*;

            proptest! {
                #[test]
                fn injective_across_parameter_pairs(
                    a1 in 0u8..4,
                    g1 in 0u8..4,
                    a2 in 0u8..4,
                    g2 in 0u8..4,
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
                    a1 in 0u8..4,
                    g1 in 0u8..4,
                    a2 in 0u8..4,
                    g2 in 0u8..4,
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
                    a1 in 0u8..4,
                    g1 in 0u8..4,
                    a2 in 0u8..4,
                    g2 in 0u8..4,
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
