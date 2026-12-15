use alloc::borrow::Cow;
use alloc::string::String;
use proptest::prelude::*;
use schemars::JsonSchema;

use super::ColoredToken;
use crate::id::GuardTag;

fn pick_token_id(origin: u8, data: u8, guard: u8) -> Cow<'static, str> {
    match (origin % 2, data % 2, guard % 2) {
        (0, 0, 0) => <ColoredToken<u64, String, GuardTag> as JsonSchema>::schema_id(),
        (0, 0, _) => <ColoredToken<u64, String, bool> as JsonSchema>::schema_id(),
        (0, _, 0) => <ColoredToken<u64, u16, GuardTag> as JsonSchema>::schema_id(),
        (0, _, _) => <ColoredToken<u64, u16, bool> as JsonSchema>::schema_id(),
        (_, 0, 0) => <ColoredToken<u16, String, GuardTag> as JsonSchema>::schema_id(),
        (_, 0, _) => <ColoredToken<u16, String, bool> as JsonSchema>::schema_id(),
        (_, _, 0) => <ColoredToken<u16, u16, GuardTag> as JsonSchema>::schema_id(),
        (_, _, _) => <ColoredToken<u16, u16, bool> as JsonSchema>::schema_id(),
    }
}

mod colored_token {
    mod json_schema {
        mod schema_id {
            use super::super::super::*;

            proptest! {
                #[test]
                fn injective_across_parameter_triples(
                    r1 in 0u8..2,
                    d1 in 0u8..2,
                    g1 in 0u8..2,
                    r2 in 0u8..2,
                    d2 in 0u8..2,
                    g2 in 0u8..2,
                ) {
                    let id1 = pick_token_id(r1, d1, g1);
                    let id2 = pick_token_id(r2, d2, g2);
                    prop_assert_eq!(id1 == id2, (r1, d1, g1) == (r2, d2, g2));
                    prop_assert!(id1.starts_with("symbiote_petri::token::ColoredToken<"));
                    prop_assert!(id1.ends_with('>'));
                }
            }
        }

        mod required_fields {
            use alloc::string::String;
            use proptest::prelude::*;
            use serde_json::Value;

            use crate::id::GuardTag;
            use crate::token::ColoredToken;

            proptest! {
                #[test]
                fn always_marks_origin_data_and_tag_required_and_closed(kind in 0u8..4) {
                    let schema = match kind {
                        0 => schemars::schema_for!(ColoredToken<u64, String, GuardTag>),
                        1 => schemars::schema_for!(ColoredToken<Option<u64>, String, GuardTag>),
                        2 => schemars::schema_for!(ColoredToken<u64, Option<String>, GuardTag>),
                        _ => schemars::schema_for!(
                            ColoredToken<Option<u64>, Option<String>, Option<GuardTag>>
                        ),
                    };
                    let value = schema.as_value();
                    prop_assert_eq!(
                        value.get("additionalProperties").and_then(Value::as_bool),
                        Some(false)
                    );
                    prop_assert_eq!(
                        value.get("required"),
                        Some(&serde_json::json!(["origin", "data", "tag"]))
                    );
                }
            }
        }
    }
}
