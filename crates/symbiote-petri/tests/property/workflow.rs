use alloc::borrow::Cow;
use alloc::string::String;
use proptest::prelude::*;
use schemars::JsonSchema;

use super::WorkflowNet;
use crate::id::GuardTag;

fn pick_workflow_net_id(action: u8, guard: u8) -> Cow<'static, str> {
    match (action % 3, guard % 3) {
        (0, 0) => <WorkflowNet<String, GuardTag> as JsonSchema>::schema_id(),
        (0, 1) => <WorkflowNet<String, u16> as JsonSchema>::schema_id(),
        (0, _) => <WorkflowNet<String, bool> as JsonSchema>::schema_id(),
        (1, 0) => <WorkflowNet<u16, GuardTag> as JsonSchema>::schema_id(),
        (1, 1) => <WorkflowNet<u16, u16> as JsonSchema>::schema_id(),
        (1, _) => <WorkflowNet<u16, bool> as JsonSchema>::schema_id(),
        (_, 0) => <WorkflowNet<bool, GuardTag> as JsonSchema>::schema_id(),
        (_, 1) => <WorkflowNet<bool, u16> as JsonSchema>::schema_id(),
        (_, _) => <WorkflowNet<bool, bool> as JsonSchema>::schema_id(),
    }
}

mod workflow_net {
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
                    let id1 = pick_workflow_net_id(a1, g1);
                    let id2 = pick_workflow_net_id(a2, g2);
                    prop_assert_eq!(id1 == id2, (a1, g1) == (a2, g2));
                    prop_assert!(id1.starts_with("symbiote_petri::workflow::WorkflowNet<"));
                    prop_assert!(id1.contains(", "));
                    prop_assert!(id1.ends_with('>'));
                }
            }
        }
    }
}
