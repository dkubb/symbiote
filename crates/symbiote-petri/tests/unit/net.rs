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

#[cfg(feature = "schemars")]
mod transition_body {
    mod json_schema {
        mod schema_id {
            use alloc::string::String;
            use schemars::JsonSchema;

            use super::super::super::{
                CommaLeft, CommaRight, FramedLeft, FramedRight, PartA, PartAb, PartBc, PartC,
            };
            use symbiote_petri::GuardTag;
            use symbiote_petri::TransitionBody;

            #[test]
            fn delimits_action_and_guard_parameters_unambiguously() {
                let s_id = String::schema_id();
                let g_id = GuardTag::schema_id();
                let id = <TransitionBody<String, GuardTag> as JsonSchema>::schema_id();
                assert_eq!(
                    id.as_ref(),
                    alloc::format!(
                        "symbiote_petri::net::TransitionBody<{}:{s_id}, {}:{g_id}>",
                        s_id.len(),
                        g_id.len()
                    )
                );
                assert_ne!(
                    <TransitionBody<PartA, PartBc> as JsonSchema>::schema_id(),
                    <TransitionBody<PartAb, PartC> as JsonSchema>::schema_id()
                );
                assert_ne!(
                    <TransitionBody<CommaLeft, PartC> as JsonSchema>::schema_id(),
                    <TransitionBody<PartA, CommaRight> as JsonSchema>::schema_id()
                );
                assert_ne!(
                    <TransitionBody<FramedLeft, PartC> as JsonSchema>::schema_id(),
                    <TransitionBody<PartA, FramedRight> as JsonSchema>::schema_id()
                );
            }
        }
    }
}

mod transition {
    #[cfg(feature = "schemars")]
    mod json_schema {
        mod schema_id {
            use alloc::string::String;
            use schemars::JsonSchema;

            use super::super::super::{
                CommaLeft, CommaRight, FramedLeft, FramedRight, PartA, PartAb, PartBc, PartC,
            };
            use symbiote_petri::GuardTag;
            use symbiote_petri::Transition;

            #[test]
            fn delimits_action_and_guard_parameters_unambiguously() {
                let s_id = String::schema_id();
                let g_id = GuardTag::schema_id();
                let id = <Transition<String, GuardTag> as JsonSchema>::schema_id();
                assert_eq!(
                    id.as_ref(),
                    alloc::format!(
                        "symbiote_petri::net::Transition<{}:{s_id}, {}:{g_id}>",
                        s_id.len(),
                        g_id.len()
                    )
                );
                assert_ne!(
                    <Transition<PartA, PartBc> as JsonSchema>::schema_id(),
                    <Transition<PartAb, PartC> as JsonSchema>::schema_id()
                );
                assert_ne!(
                    <Transition<CommaLeft, PartC> as JsonSchema>::schema_id(),
                    <Transition<PartA, CommaRight> as JsonSchema>::schema_id()
                );
                assert_ne!(
                    <Transition<FramedLeft, PartC> as JsonSchema>::schema_id(),
                    <Transition<PartA, FramedRight> as JsonSchema>::schema_id()
                );
            }
        }
    }

    mod try_new {
        use alloc::boxed::Box;
        use alloc::vec;
        use alloc::vec::Vec;

        use symbiote_petri::InputPort;
        use symbiote_petri::WorkflowNet;
        use symbiote_petri::{GuardTag, PlaceId, TransitionId};
        use symbiote_petri::{
            MAX_COMPOSITE_DEPTH, MAX_INPUT_PORTS, MAX_OUTPUT_PLACES, PetriNet, Transition,
            TransitionBody, TransitionError,
        };

        #[test]
        fn validates_inputs_outputs_and_composite_depth_bounds() {
            let p1 = PlaceId::const_new::<1>();
            let p2 = PlaceId::const_new::<2>();
            let t1 = TransitionId::const_new::<1>();

            assert_eq!(
                Transition::<u8, GuardTag>::try_new(
                    t1,
                    Vec::new(),
                    vec![p2],
                    TransitionBody::Atomic(1)
                ),
                Err(TransitionError::EmptyInputs)
            );
            assert_eq!(
                Transition::<u8, GuardTag>::try_new(
                    t1,
                    vec![InputPort::dependency(p1, None); MAX_INPUT_PORTS + 1],
                    vec![p2],
                    TransitionBody::Atomic(1),
                ),
                Err(TransitionError::TooManyInputs {
                    count: MAX_INPUT_PORTS + 1,
                    max: MAX_INPUT_PORTS,
                })
            );
            assert_eq!(
                Transition::<u8, GuardTag>::try_new(
                    t1,
                    vec![InputPort::dependency(p1, None)],
                    vec![p2; MAX_OUTPUT_PLACES + 1],
                    TransitionBody::Atomic(1),
                ),
                Err(TransitionError::TooManyOutputs {
                    count: MAX_OUTPUT_PLACES + 1,
                    max: MAX_OUTPUT_PLACES,
                })
            );

            let leaf_tr = Transition::<u8, GuardTag>::try_new(
                t1,
                vec![InputPort::dependency(p1, None)],
                vec![p2],
                TransitionBody::Atomic(1),
            );
            let mut wf = leaf_tr
                .ok()
                .and_then(|tr| PetriNet::try_new(vec![p1, p2], vec![tr]).ok())
                .and_then(|net| WorkflowNet::try_new(net, p1, p2, Vec::new()).ok());
            for _ in 0..MAX_COMPOSITE_DEPTH {
                wf = wf.and_then(|child| {
                    let tr = Transition::try_new(
                        t1,
                        vec![InputPort::dependency(p1, None)],
                        vec![p2],
                        TransitionBody::Composite(Box::new(child)),
                    )
                    .ok()?;
                    let net = PetriNet::try_new(vec![p1, p2], vec![tr]).ok()?;
                    WorkflowNet::try_new(net, p1, p2, Vec::new()).ok()
                });
            }
            assert!(wf.is_some());
            if let Some(deepest) = wf {
                assert_eq!(
                    Transition::try_new(
                        t1,
                        vec![InputPort::dependency(p1, None)],
                        vec![p2],
                        TransitionBody::Composite(Box::new(deepest)),
                    ),
                    Err(TransitionError::CompositeDepthExceeded {
                        depth: MAX_COMPOSITE_DEPTH + 1,
                        max: MAX_COMPOSITE_DEPTH,
                    })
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
            use symbiote_petri::Transition;

            #[test]
            fn round_trips_and_rejects_malformed_duplicate_unknown_or_missing_fields() {
                let valid = r#"{"id":1,"inputs":[{"place":1,"kind":"dependency"}],"outputs":[2],"body":{"Atomic":7}}"#;
                assert!(serde_json::from_str::<Transition<u8, GuardTag>>(valid).is_ok());

                for invalid in [
                    "123",
                    "{1: 2}",
                    r#"{"id":1,"id":2,"inputs":[{"place":1,"kind":"dependency"}],"outputs":[2],"body":{"Atomic":7}}"#,
                    r#"{"id":"bad","inputs":[{"place":1,"kind":"dependency"}],"outputs":[2],"body":{"Atomic":7}}"#,
                    r#"{"id":1,"inputs":[{"place":1,"kind":"dependency"}],"inputs":[],"outputs":[2],"body":{"Atomic":7}}"#,
                    r#"{"id":1,"inputs":"bad","outputs":[2],"body":{"Atomic":7}}"#,
                    r#"{"id":1,"inputs":[{"place":1,"kind":"dependency"}],"outputs":[2],"outputs":[2],"body":{"Atomic":7}}"#,
                    r#"{"id":1,"inputs":[{"place":1,"kind":"dependency"}],"outputs":"bad","body":{"Atomic":7}}"#,
                    r#"{"id":1,"inputs":[{"place":1,"kind":"dependency"}],"outputs":[2],"body":{"Atomic":7},"body":{"Atomic":8}}"#,
                    r#"{"id":1,"inputs":[{"place":1,"kind":"dependency"}],"outputs":[2],"body":"bad"}"#,
                    r#"{"id":1,"inputs":[{"place":1,"kind":"dependency"}],"outputs":[2],"body":{"Atomic":7},"extra":1}"#,
                    r#"{"inputs":[{"place":1,"kind":"dependency"}],"outputs":[2],"body":{"Atomic":7}}"#,
                    r#"{"id":1,"outputs":[2],"body":{"Atomic":7}}"#,
                    r#"{"id":1,"inputs":[{"place":1,"kind":"dependency"}],"body":{"Atomic":7}}"#,
                    r#"{"id":1,"inputs":[{"place":1,"kind":"dependency"}],"outputs":[2]}"#,
                    r#"{"id":1,"inputs":[],"outputs":[2],"body":{"Atomic":7}}"#,
                ] {
                    assert!(serde_json::from_str::<Transition<u8, GuardTag>>(invalid).is_err());
                }
            }
        }
    }
}

mod petri_net {
    #[cfg(feature = "schemars")]
    mod json_schema {
        mod schema_id {
            use alloc::string::String;
            use schemars::JsonSchema;

            use super::super::super::{
                CommaLeft, CommaRight, FramedLeft, FramedRight, PartA, PartAb, PartBc, PartC,
            };
            use symbiote_petri::GuardTag;
            use symbiote_petri::PetriNet;

            #[test]
            fn delimits_action_and_guard_parameters_unambiguously() {
                let s_id = String::schema_id();
                let g_id = GuardTag::schema_id();
                let id = <PetriNet<String, GuardTag> as JsonSchema>::schema_id();
                assert_eq!(
                    id.as_ref(),
                    alloc::format!(
                        "symbiote_petri::net::PetriNet<{}:{s_id}, {}:{g_id}>",
                        s_id.len(),
                        g_id.len()
                    )
                );
                assert_ne!(
                    <PetriNet<PartA, PartBc> as JsonSchema>::schema_id(),
                    <PetriNet<PartAb, PartC> as JsonSchema>::schema_id()
                );
                assert_ne!(
                    <PetriNet<CommaLeft, PartC> as JsonSchema>::schema_id(),
                    <PetriNet<PartA, CommaRight> as JsonSchema>::schema_id()
                );
                assert_ne!(
                    <PetriNet<FramedLeft, PartC> as JsonSchema>::schema_id(),
                    <PetriNet<PartA, FramedRight> as JsonSchema>::schema_id()
                );
            }
        }
    }

    mod try_new {
        use alloc::vec;

        use symbiote_petri::InputPort;
        use symbiote_petri::{GuardTag, PlaceId, TransitionId};
        use symbiote_petri::{PetriNet, PetriNetError, Transition};

        #[test]
        fn rejects_guarded_against_unguarded_conflict_and_duplicate_guards() {
            let p1 = PlaceId::const_new::<1>();
            let p2 = PlaceId::const_new::<2>();
            let t1 = TransitionId::const_new::<1>();
            let t2 = TransitionId::const_new::<2>();
            let g1 = GuardTag::const_new::<1>();
            let g2 = GuardTag::const_new::<2>();

            let guarded_t1 = Transition::try_atomic(
                t1,
                vec![InputPort::dependency(p1, Some(g1))],
                vec![p2],
                1u8,
            );
            let unguarded_t2 =
                Transition::try_atomic(t2, vec![InputPort::dependency(p1, None)], vec![p2], 2u8);
            let unguarded_t1 =
                Transition::try_atomic(t1, vec![InputPort::dependency(p1, None)], vec![p2], 1u8);
            let same_guard_t2 = Transition::try_atomic(
                t2,
                vec![InputPort::dependency(p1, Some(g1))],
                vec![p2],
                2u8,
            );
            let distinct_guard_t2 = Transition::try_atomic(
                t2,
                vec![InputPort::dependency(p1, Some(g2))],
                vec![p2],
                2u8,
            );

            let checked = guarded_t1
                .ok()
                .zip(unguarded_t2.ok())
                .zip(unguarded_t1.ok())
                .zip(same_guard_t2.ok())
                .zip(distinct_guard_t2.ok())
                .map(|((((gt1, ut2), ut1), st2), dt2)| {
                    // Guarded first, unguarded second hits `a.2.is_none() == false && b.2.is_none() == true`.
                    assert_eq!(
                        PetriNet::try_new(vec![p1, p2], vec![gt1.clone(), ut2.clone()]),
                        Err(PetriNetError::UnguardedConflict { place: p1, first: t1, second: t2 })
                    );
                    assert_eq!(
                        PetriNet::try_new(vec![p1, p2], vec![ut1, ut2]),
                        Err(PetriNetError::UnguardedConflict { place: p1, first: t1, second: t2 })
                    );
                    assert_eq!(
                        PetriNet::try_new(vec![p1, p2], vec![gt1.clone(), st2]),
                        Err(PetriNetError::DuplicateConflictGuard {
                            place: p1,
                            first: t1,
                            second: t2,
                        })
                    );
                    assert!(PetriNet::try_new(vec![p1, p2], vec![gt1, dt2]).is_ok());
                });
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn rejects_unguarded_conflicts_across_three_four_and_five_arc_partitions() {
            let shared = PlaceId::const_new::<1>();
            let out = PlaceId::const_new::<2>();
            for (total, i, j) in [(3usize, 0usize, 2usize), (4, 1, 3), (5, 0, 3), (5, 0, 4)] {
                let mut places = vec![shared, out];
                let mut transitions = alloc::vec::Vec::with_capacity(total);
                for idx in 0..total {
                    let tid = u16::try_from(idx + 1).ok().and_then(TransitionId::try_from_u16);
                    let input_place = if idx == i || idx == j {
                        Some(shared)
                    } else {
                        let pid = u16::try_from(idx + 10).ok().and_then(PlaceId::try_from_u16);
                        if let Some(pid) = pid {
                            places.push(pid);
                        }
                        pid
                    };
                    let built = tid.zip(input_place).and_then(|(tid, place)| {
                        Transition::try_atomic(
                            tid,
                            vec![InputPort::<GuardTag>::dependency(place, None)],
                            vec![out],
                            1u8,
                        )
                        .ok()
                    });
                    assert!(built.is_some());
                    if let Some(tr) = built {
                        transitions.push(tr);
                    }
                }
                let first = u16::try_from(i + 1).ok().and_then(TransitionId::try_from_u16);
                let second = u16::try_from(j + 1).ok().and_then(TransitionId::try_from_u16);
                assert_eq!(
                    first.zip(second).map(|(first, second)| {
                        assert_eq!(
                            PetriNet::try_new(places, transitions),
                            Err(PetriNetError::UnguardedConflict { place: shared, first, second })
                        );
                    }),
                    Some(())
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
            use symbiote_petri::PetriNet;

            #[test]
            fn round_trips_and_rejects_malformed_duplicate_unknown_or_missing_fields() {
                let valid = r#"{"places":[1,2],"transitions":[{"id":1,"inputs":[{"place":1,"kind":"dependency"}],"outputs":[2],"body":{"Atomic":7}}]}"#;
                assert!(serde_json::from_str::<PetriNet<u8, GuardTag>>(valid).is_ok());

                for invalid in [
                    "123",
                    "{1: 2}",
                    r#"{"places":[1,2],"places":[1,2],"transitions":[]}"#,
                    r#"{"places":"bad","transitions":[]}"#,
                    r#"{"places":[1,2],"transitions":[],"transitions":[]}"#,
                    r#"{"places":[1,2],"transitions":"bad"}"#,
                    r#"{"places":[1,2],"transitions":[],"extra":1}"#,
                    r#"{"transitions":[]}"#,
                    r#"{"places":[1,2]}"#,
                    r#"{"places":[],"transitions":[]}"#,
                ] {
                    assert!(serde_json::from_str::<PetriNet<u8, GuardTag>>(invalid).is_err());
                }
            }
        }
    }
}

mod transition_outputs {
    use alloc::vec;

    use symbiote_petri::InputPort;
    use symbiote_petri::{
        EXPECTED_MAX_OUTPUT_PLACES, MAX_OUTPUT_PLACES, Transition, TransitionBody, TransitionError,
        TransitionOutputs,
    };
    use symbiote_petri::{GuardTag, PlaceId, TransitionId};

    #[test]
    fn enforces_bound_supports_constructors_accessors_and_remap() {
        assert_eq!(EXPECTED_MAX_OUTPUT_PLACES * 2, MAX_OUTPUT_PLACES);

        let empty = TransitionOutputs::default();
        assert!(empty.is_empty());
        assert_eq!(empty.len(), 0);
        assert_eq!(empty.as_slice(), &[]);
        assert_eq!(&*empty, &[]);
        assert_eq!(empty.as_ref(), &[]);

        let p1 = PlaceId::const_new::<1>();
        let p2 = PlaceId::const_new::<2>();
        let single = TransitionOutputs::singleton(p1);
        assert!(!single.is_empty());
        assert_eq!(single.len(), 1);
        assert_eq!(single.as_slice(), &[p1]);
        assert_eq!(single.clone(), single);

        let at_cap = TransitionOutputs::try_new(vec![p1; MAX_OUTPUT_PLACES]);
        assert!(at_cap.is_ok());
        if let Ok(at_cap) = at_cap {
            assert_eq!(at_cap.len(), MAX_OUTPUT_PLACES);
            assert_eq!(
                at_cap.try_push(p2),
                Err(TransitionError::TooManyOutputs {
                    count: MAX_OUTPUT_PLACES + 1,
                    max: MAX_OUTPUT_PLACES,
                })
            );
        }

        assert_eq!(
            TransitionOutputs::try_new(vec![p1; MAX_OUTPUT_PLACES + 1]),
            Err(TransitionError::TooManyOutputs {
                count: MAX_OUTPUT_PLACES + 1,
                max: MAX_OUTPUT_PLACES,
            })
        );

        let pushed = TransitionOutputs::empty().try_push(p1).and_then(|o| o.try_push(p2));
        assert!(pushed.is_ok());
        if let Ok(outputs) = pushed {
            assert_eq!(outputs.as_slice(), &[p1, p2]);
            let tr = Transition::try_with_outputs(
                TransitionId::const_new::<1>(),
                vec![InputPort::dependency(p1, None::<GuardTag>)],
                outputs.clone(),
                TransitionBody::Atomic(1u8),
            );
            assert!(tr.is_ok());
            if let Ok(tr) = tr {
                assert_eq!(tr.output_places(), &outputs);
                assert_eq!(tr.outputs(), &[p1, p2]);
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
            use alloc::vec;

            use symbiote_petri::PlaceId;
            use symbiote_petri::{MAX_OUTPUT_PLACES, TransitionOutputs};

            #[test]
            fn round_trips_and_rejects_oversized_or_wrong_type_wire_values() {
                let p1 = PlaceId::const_new::<1>();
                let valid = TransitionOutputs::try_new(vec![p1; MAX_OUTPUT_PLACES]);
                assert!(valid.is_ok());
                if let Ok(valid) = valid {
                    let encoded = serde_json::to_string(&valid);
                    assert!(encoded.is_ok());
                    if let Ok(encoded) = encoded {
                        let decoded = serde_json::from_str::<TransitionOutputs>(&encoded);
                        assert_eq!(decoded.ok(), Some(valid));
                    }
                }

                let oversized = serde_json::to_string(&vec![1u16; MAX_OUTPUT_PLACES + 1]);
                assert!(oversized.is_ok());
                if let Ok(oversized) = oversized {
                    assert!(serde_json::from_str::<TransitionOutputs>(&oversized).is_err());
                }
                assert!(serde_json::from_str::<TransitionOutputs>("123").is_err());
                assert!(serde_json::from_str::<TransitionOutputs>("[0]").is_err());
            }

            #[test]
            fn deserializes_atomic_composite_and_rejects_malformed_transition_body() {
                use symbiote_petri::GuardTag;
                use symbiote_petri::TransitionBody;

                let atomic =
                    serde_json::from_str::<TransitionBody<u8, GuardTag>>(r#"{"Atomic":7}"#);
                assert!(atomic.is_ok());
                if let Ok(atomic) = atomic {
                    assert!(serde_json::to_string(&atomic).is_ok());
                }
                let composite_json = r#"{"Composite":{"net":{"places":[1,2],"transitions":[{"id":1,"inputs":[{"place":1,"kind":"dependency"}],"outputs":[2],"body":{"Atomic":3}}]},"entry":1,"exit":2,"terminals":[]}}"#;
                let composite =
                    serde_json::from_str::<TransitionBody<u8, GuardTag>>(composite_json);
                assert!(composite.is_ok());
                if let Ok(composite) = composite {
                    assert!(serde_json::to_string(&composite).is_ok());
                }
                assert!(
                    serde_json::from_str::<TransitionBody<u8, GuardTag>>(r#"{"Unknown":1}"#)
                        .is_err()
                );
            }
        }
    }

    #[cfg(feature = "schemars")]
    mod json_schema {
        use schemars::JsonSchema;

        use symbiote_petri::TransitionOutputs;

        #[test]
        fn exports_bounded_array_schema_with_stable_name_and_id() {
            assert_eq!(TransitionOutputs::schema_name(), "TransitionOutputs");
            assert!(TransitionOutputs::schema_id().ends_with("::TransitionOutputs"));
            let schema = schemars::schema_for!(TransitionOutputs);
            let serialized = serde_json::to_string(&schema);
            assert!(serialized.as_ref().is_ok_and(|raw| raw.contains("\"maxItems\":64")));
        }
    }
}
