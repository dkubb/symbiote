use alloc::borrow::Cow;
use alloc::string::String;
use schemars::JsonSchema;

use super::WorkflowNet;
use crate::id::GuardTag;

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

mod workflow_net {
    mod json_schema {
        mod schema_id {
            use super::super::super::*;

            #[test]
            fn delimits_action_and_guard_parameters_unambiguously() {
                let s_id = String::schema_id();
                let g_id = GuardTag::schema_id();
                let id = <WorkflowNet<String, GuardTag> as JsonSchema>::schema_id();
                assert_eq!(
                    id.as_ref(),
                    alloc::format!(
                        "symbiote_petri::workflow::WorkflowNet<{}:{s_id}, {}:{g_id}>",
                        s_id.len(),
                        g_id.len()
                    )
                );
                assert_ne!(
                    <WorkflowNet<PartA, PartBc> as JsonSchema>::schema_id(),
                    <WorkflowNet<PartAb, PartC> as JsonSchema>::schema_id()
                );
                assert_ne!(
                    <WorkflowNet<CommaLeft, PartC> as JsonSchema>::schema_id(),
                    <WorkflowNet<PartA, CommaRight> as JsonSchema>::schema_id()
                );
                assert_ne!(
                    <WorkflowNet<FramedLeft, PartC> as JsonSchema>::schema_id(),
                    <WorkflowNet<PartA, FramedRight> as JsonSchema>::schema_id()
                );
            }
        }
    }
}
