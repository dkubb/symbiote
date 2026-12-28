#[cfg(feature = "schemars")]
use alloc::borrow::Cow;
#[cfg(feature = "schemars")]
use alloc::string::String;
#[cfg(feature = "schemars")]
use schemars::JsonSchema;

#[cfg(feature = "schemars")]
struct PartA;
#[cfg(feature = "schemars")]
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

#[cfg(feature = "schemars")]
struct PartBc;
#[cfg(feature = "schemars")]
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

#[cfg(feature = "schemars")]
struct PartAb;
#[cfg(feature = "schemars")]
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

#[cfg(feature = "schemars")]
struct PartC;
#[cfg(feature = "schemars")]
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

#[cfg(feature = "schemars")]
struct CommaLeft;
#[cfg(feature = "schemars")]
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

#[cfg(feature = "schemars")]
struct CommaRight;
#[cfg(feature = "schemars")]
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

#[cfg(feature = "schemars")]
struct FramedLeft;
#[cfg(feature = "schemars")]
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

#[cfg(feature = "schemars")]
struct FramedRight;
#[cfg(feature = "schemars")]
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
    #[cfg(feature = "schemars")]
    mod json_schema {
        mod schema_id {
            use alloc::string::String;
            use schemars::JsonSchema;

            use super::super::super::{
                CommaLeft, CommaRight, FramedLeft, FramedRight, PartA, PartAb, PartBc, PartC,
            };
            use symbiote_petri::GuardTag;
            use symbiote_petri::WorkflowNet;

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

    #[cfg(feature = "serde")]
    mod deserialize {
        #[expect(
            clippy::module_inception,
            reason = "RTI trait-method selector path mirrors Deserialize::deserialize"
        )]
        mod deserialize {
            use symbiote_petri::GuardTag;
            use symbiote_petri::WorkflowNet;

            #[test]
            fn round_trips_and_rejects_malformed_duplicate_unknown_or_missing_fields() {
                let net = r#"{"places":[1,2],"transitions":[{"id":1,"inputs":[{"place":1,"kind":"dependency"}],"outputs":[2],"body":{"Atomic":7}}]}"#;
                let valid = alloc::format!(r#"{{"net":{net},"entry":1,"exit":2,"terminals":[]}}"#);
                assert!(serde_json::from_str::<WorkflowNet<u8, GuardTag>>(&valid).is_ok());

                for invalid in [
                    alloc::string::String::from("123"),
                    alloc::string::String::from("{1: 2}"),
                    alloc::format!(
                        r#"{{"net":{net},"net":{net},"entry":1,"exit":2,"terminals":[]}}"#
                    ),
                    alloc::string::String::from(
                        r#"{"net":"bad","entry":1,"exit":2,"terminals":[]}"#,
                    ),
                    alloc::format!(
                        r#"{{"net":{net},"entry":1,"entry":1,"exit":2,"terminals":[]}}"#
                    ),
                    alloc::format!(r#"{{"net":{net},"entry":"bad","exit":2,"terminals":[]}}"#),
                    alloc::format!(r#"{{"net":{net},"entry":1,"exit":2,"exit":2,"terminals":[]}}"#),
                    alloc::format!(r#"{{"net":{net},"entry":1,"exit":"bad","terminals":[]}}"#),
                    alloc::format!(
                        r#"{{"net":{net},"entry":1,"exit":2,"terminals":[],"terminals":[]}}"#
                    ),
                    alloc::format!(r#"{{"net":{net},"entry":1,"exit":2,"terminals":"bad"}}"#),
                    alloc::format!(
                        r#"{{"net":{net},"entry":1,"exit":2,"terminals":[],"extra":1}}"#
                    ),
                    alloc::string::String::from(r#"{"entry":1,"exit":2,"terminals":[]}"#),
                    alloc::format!(r#"{{"net":{net},"exit":2,"terminals":[]}}"#),
                    alloc::format!(r#"{{"net":{net},"entry":1,"terminals":[]}}"#),
                    alloc::format!(r#"{{"net":{net},"entry":1,"exit":2}}"#),
                    alloc::format!(r#"{{"net":{net},"entry":1,"exit":1,"terminals":[]}}"#),
                ] {
                    assert!(serde_json::from_str::<WorkflowNet<u8, GuardTag>>(&invalid).is_err());
                }
            }
        }
    }

    mod debug {
        mod fmt {
            use symbiote_petri::InputPort;
            use symbiote_petri::WorkflowNet;
            use symbiote_petri::{PetriNet, Transition, TransitionBody};
            use symbiote_petri::{PlaceId, TransitionId};

            #[test]
            fn formats_net_endpoints_and_terminals_and_distinguishes_endpoints_in_eq() {
                let p1 = PlaceId::const_new::<1>();
                let p2 = PlaceId::const_new::<2>();
                let p3 = PlaceId::const_new::<3>();
                let p4 = PlaceId::const_new::<4>();
                let built = (|| -> Option<()> {
                    let net = PetriNet::try_new(
                        alloc::vec![p1, p2, p3, p4],
                        alloc::vec![
                            Transition::try_new(
                                TransitionId::const_new::<1>(),
                                alloc::vec![InputPort::dependency(p1, None)],
                                alloc::vec![p2, p3, p4],
                                TransitionBody::Atomic(1u8),
                            )
                            .ok()?,
                        ],
                    )
                    .ok()?;
                    let wf_a =
                        WorkflowNet::<u8, u8>::try_new(net.clone(), p1, p2, alloc::vec![p3, p4])
                            .ok()?;
                    let wf_b =
                        WorkflowNet::<u8, u8>::try_new(net.clone(), p1, p3, alloc::vec![p2, p4])
                            .ok()?;
                    let wf_c =
                        WorkflowNet::<u8, u8>::try_new(net, p1, p2, alloc::vec![p4, p3]).ok()?;
                    let other_net = PetriNet::try_new(
                        alloc::vec![p1, p2],
                        alloc::vec![
                            Transition::try_new(
                                TransitionId::const_new::<1>(),
                                alloc::vec![InputPort::dependency(p1, None)],
                                alloc::vec![p2],
                                TransitionBody::Atomic(2u8),
                            )
                            .ok()?,
                        ],
                    )
                    .ok()?;
                    let wf_other =
                        WorkflowNet::<u8, u8>::try_new(other_net, p1, p2, alloc::vec![]).ok()?;
                    let rendered = alloc::format!("{wf_a:?}");
                    assert!(rendered.contains("WorkflowNet"));
                    assert!(rendered.contains("endpoints"));
                    assert_ne!(wf_a, wf_other);
                    assert_ne!(wf_a, wf_b);
                    assert_ne!(wf_a, wf_c);
                    assert_eq!(wf_a, wf_a.clone());
                    Some(())
                })();
                assert_eq!(built, Some(()));
            }
        }
    }
}
