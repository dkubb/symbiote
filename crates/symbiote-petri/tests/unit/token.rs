use super::{ColoredToken, GuardedToken};
use crate::id::GuardTag;

#[test]
fn colored_token_exposes_parts_and_matches_guard() {
    let g1 = GuardTag::const_new::<1>();
    let g2 = GuardTag::const_new::<2>();
    let token = ColoredToken::new(10u64, 20u64, g1);

    assert_eq!(*token.origin(), 10);
    assert_eq!(*token.data(), 20);
    assert_eq!(*token.tag(), g1);
    assert!(token.matches_guard(&g1));
    assert!(!token.matches_guard(&g2));
    assert_eq!(token.into_parts(), (10, 20, g1));
}

mod colored_token {
    #[cfg(feature = "schemars")]
    mod json_schema {
        mod schema_id {
            use alloc::borrow::Cow;
            use alloc::string::String;
            use schemars::JsonSchema;

            use crate::id::GuardTag;
            use crate::token::ColoredToken;

            struct PartA;
            impl JsonSchema for PartA {
                fn schema_name() -> Cow<'static, str> {
                    Cow::Borrowed("PartA")
                }
                fn schema_id() -> Cow<'static, str> {
                    Cow::Borrowed("A")
                }
                fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
                    String::json_schema(generator)
                }
            }

            struct PartBc;
            impl JsonSchema for PartBc {
                fn schema_name() -> Cow<'static, str> {
                    Cow::Borrowed("PartBc")
                }
                fn schema_id() -> Cow<'static, str> {
                    Cow::Borrowed("BC")
                }
                fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
                    u16::json_schema(generator)
                }
            }

            struct PartAb;
            impl JsonSchema for PartAb {
                fn schema_name() -> Cow<'static, str> {
                    Cow::Borrowed("PartAb")
                }
                fn schema_id() -> Cow<'static, str> {
                    Cow::Borrowed("AB")
                }
                fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
                    u16::json_schema(generator)
                }
            }

            struct PartC;
            impl JsonSchema for PartC {
                fn schema_name() -> Cow<'static, str> {
                    Cow::Borrowed("PartC")
                }
                fn schema_id() -> Cow<'static, str> {
                    Cow::Borrowed("C")
                }
                fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
                    String::json_schema(generator)
                }
            }

            struct CommaLeft;
            impl JsonSchema for CommaLeft {
                fn schema_name() -> Cow<'static, str> {
                    Cow::Borrowed("CommaLeft")
                }
                fn schema_id() -> Cow<'static, str> {
                    Cow::Borrowed("A, B")
                }
                fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
                    String::json_schema(generator)
                }
            }

            struct CommaRight;
            impl JsonSchema for CommaRight {
                fn schema_name() -> Cow<'static, str> {
                    Cow::Borrowed("CommaRight")
                }
                fn schema_id() -> Cow<'static, str> {
                    Cow::Borrowed("B, C")
                }
                fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
                    u16::json_schema(generator)
                }
            }

            struct FramedLeft;
            impl JsonSchema for FramedLeft {
                fn schema_name() -> Cow<'static, str> {
                    Cow::Borrowed("FramedLeft")
                }
                fn schema_id() -> Cow<'static, str> {
                    Cow::Borrowed("1:A, 1:B")
                }
                fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
                    String::json_schema(generator)
                }
            }

            struct FramedRight;
            impl JsonSchema for FramedRight {
                fn schema_name() -> Cow<'static, str> {
                    Cow::Borrowed("FramedRight")
                }
                fn schema_id() -> Cow<'static, str> {
                    Cow::Borrowed("1:B, 1:C")
                }
                fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
                    u16::json_schema(generator)
                }
            }

            #[test]
            fn delimits_origin_data_and_guard_parameters_unambiguously() {
                let r_id = u64::schema_id();
                let d_id = String::schema_id();
                let g_id = GuardTag::schema_id();
                let id = <ColoredToken<u64, String, GuardTag> as JsonSchema>::schema_id();
                assert_eq!(
                    id.as_ref(),
                    alloc::format!(
                        "symbiote_petri::token::ColoredToken<{}:{r_id}, {}:{d_id}, {}:{g_id}>",
                        r_id.len(),
                        d_id.len(),
                        g_id.len()
                    )
                );
                assert_ne!(
                    <ColoredToken<PartA, PartBc, bool> as JsonSchema>::schema_id(),
                    <ColoredToken<PartAb, PartC, bool> as JsonSchema>::schema_id()
                );
                assert_ne!(
                    <ColoredToken<CommaLeft, PartC, bool> as JsonSchema>::schema_id(),
                    <ColoredToken<PartA, CommaRight, bool> as JsonSchema>::schema_id()
                );
                assert_ne!(
                    <ColoredToken<bool, CommaLeft, PartC> as JsonSchema>::schema_id(),
                    <ColoredToken<bool, PartA, CommaRight> as JsonSchema>::schema_id()
                );
                assert_ne!(
                    <ColoredToken<FramedLeft, PartC, bool> as JsonSchema>::schema_id(),
                    <ColoredToken<PartA, FramedRight, bool> as JsonSchema>::schema_id()
                );
            }
        }

        mod required_fields {
            use alloc::string::String;
            use serde_json::Value;

            use crate::id::GuardTag;
            use crate::token::ColoredToken;

            #[test]
            fn requires_all_three_fields_even_when_option_typed() {
                let schema = schemars::schema_for!(
                    ColoredToken<Option<u64>, Option<String>, Option<GuardTag>>
                );
                let value = schema.as_value();
                assert_eq!(value.get("additionalProperties").and_then(Value::as_bool), Some(false));
                assert_eq!(
                    value.get("required"),
                    Some(&serde_json::json!(["origin", "data", "tag"]))
                );
            }
        }
    }

    #[cfg(feature = "serde")]
    mod deserialize {
        #[expect(
            clippy::module_inception,
            reason = "RTI trait-method selector path mirrors Deserialize::deserialize"
        )]
        mod deserialize {
            use crate::id::GuardTag;
            use crate::token::ColoredToken;

            #[test]
            fn round_trips_and_rejects_malformed_duplicate_or_missing_fields() {
                let valid = r#"{"origin":1,"data":2,"tag":3}"#;
                let decoded = serde_json::from_str::<ColoredToken<u64, u64, GuardTag>>(valid);
                assert_eq!(
                    decoded.ok(),
                    Some(ColoredToken::new(1u64, 2u64, GuardTag::const_new::<3>()))
                );

                for invalid in [
                    "123",
                    "{1: 2}",
                    r#"{"origin":1,"origin":2,"data":2,"tag":3}"#,
                    r#"{"origin":"bad","data":2,"tag":3}"#,
                    r#"{"origin":1,"data":2,"data":3,"tag":3}"#,
                    r#"{"origin":1,"data":"bad","tag":3}"#,
                    r#"{"origin":1,"data":2,"tag":3,"tag":4}"#,
                    r#"{"origin":1,"data":2,"tag":"bad"}"#,
                    r#"{"origin":1,"data":2,"tag":3,"extra":1}"#,
                    r#"{"data":2,"tag":3}"#,
                    r#"{"origin":1,"tag":3}"#,
                    r#"{"origin":1,"data":2}"#,
                ] {
                    assert!(
                        serde_json::from_str::<ColoredToken<u64, u64, GuardTag>>(invalid).is_err()
                    );
                }
            }
        }
    }
}
