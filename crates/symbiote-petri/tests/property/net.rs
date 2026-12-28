#[cfg(feature = "schemars")]
use alloc::borrow::Cow;
use alloc::borrow::ToOwned;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use proptest::prelude::*;
#[cfg(feature = "schemars")]
use schemars::JsonSchema;

#[cfg(any(feature = "serde", feature = "schemars"))]
use symbiote_petri::TransitionBody;
use symbiote_petri::{
    GuardTag, InputPort, MAX_COMPOSITE_DEPTH, MAX_INPUT_PORTS, MAX_OUTPUT_PLACES, MAX_PLACES,
    MAX_TRANSITIONS, PetriNet, PetriNetError, PlaceId, Transition, TransitionError, TransitionId,
    TransitionOutputs, WorkflowNet,
};

fn simple_atomic_workflow(label: &str) -> Option<WorkflowNet<String, GuardTag>> {
    let p1 = PlaceId::const_new::<1>();
    let p2 = PlaceId::const_new::<2>();
    let tr = Transition::try_atomic(
        TransitionId::const_new::<1>(),
        vec![InputPort::dependency(p1, None)],
        vec![p2],
        label.to_owned(),
    )
    .ok()?;
    let net = PetriNet::try_new(vec![p1, p2], vec![tr]).ok()?;
    WorkflowNet::try_new(net, p1, p2, Vec::new()).ok()
}

proptest! {
    #[test]
    fn transition_outputs_bounds_traits_and_serde_invariants(
        len in prop_oneof![0u16..=4, 63u16..=66],
    ) {
        let def = TransitionOutputs::default();
        prop_assert!(def.is_empty());
        prop_assert_eq!(def.len(), 0);
        prop_assert_eq!(&*def, &[] as &[PlaceId]);
        prop_assert_eq!(def.as_ref(), &[] as &[PlaceId]);

        let raw_places: Vec<PlaceId> = (1u16..=len).filter_map(PlaceId::try_from_u16).collect();
        let len_usize = usize::from(len);
        let res = TransitionOutputs::try_new(raw_places.clone());
        if len_usize > MAX_OUTPUT_PLACES {
            prop_assert_eq!(
                res,
                Err(TransitionError::TooManyOutputs { count: len_usize, max: MAX_OUTPUT_PLACES })
            );
        } else {
            prop_assert!(res.is_ok());
            if let Ok(outputs) = res {
                prop_assert_eq!(outputs.len(), raw_places.len());
                prop_assert_eq!(outputs.is_empty(), raw_places.is_empty());
                prop_assert_eq!(&*outputs, raw_places.as_slice());
                prop_assert_eq!(outputs.as_ref(), raw_places.as_slice());
                #[cfg(feature = "serde")]
                {
                    if let Ok(wire) = serde_json::to_string(&outputs) {
                        prop_assert_eq!(
                            serde_json::from_str::<TransitionOutputs>(&wire).ok(),
                            Some(outputs)
                        );
                    }
                }
            }
        }

        #[cfg(feature = "serde")]
        {
            prop_assert!(serde_json::from_str::<TransitionOutputs>("123").is_err());
            prop_assert!(serde_json::from_str::<TransitionOutputs>(r#"["bad"]"#).is_err());
            let too_many: Vec<u16> = (1..=65u16).collect();
            if let Ok(wire) = serde_json::to_string(&too_many) {
                prop_assert!(serde_json::from_str::<TransitionOutputs>(&wire).is_err());
            }
        }
    }

    #[test]
    fn transition_enforces_port_depth_partition_and_error_display_invariants(
        dep_count in 0usize..=4,
        ctrl_count in 0usize..=4,
        label in "[a-z]{1,8}",
    ) {
        let p1 = PlaceId::const_new::<1>();
        let p2 = PlaceId::const_new::<2>();
        let t1 = TransitionId::const_new::<1>();

        // Empty inputs rejected.
        let empty_err = Transition::<String, GuardTag>::try_atomic(t1, vec![], vec![p2], label.clone());
        prop_assert_eq!(&empty_err, &Err(TransitionError::EmptyInputs));
        if let Err(err) = empty_err {
            let msg = alloc::format!("{err}");
            prop_assert!(!msg.is_empty());
        }

        // Too many inputs rejected.
        let over_inputs = vec![InputPort::dependency(p1, None); MAX_INPUT_PORTS + 1];
        let over_in_err =
            Transition::<String, GuardTag>::try_atomic(t1, over_inputs, vec![p2], label.clone());
        prop_assert_eq!(
            &over_in_err,
            &Err(TransitionError::TooManyInputs {
                count: MAX_INPUT_PORTS + 1,
                max: MAX_INPUT_PORTS,
            })
        );
        if let Err(err) = over_in_err {
            let msg = alloc::format!("{err}");
            prop_assert!(!msg.is_empty());
        }

        // Too many outputs rejected via try_new.
        let over_outputs = vec![p2; MAX_OUTPUT_PLACES + 1];
        let over_out_err = Transition::<String, GuardTag>::try_atomic(
            t1,
            vec![InputPort::dependency(p1, None)],
            over_outputs,
            label.clone(),
        );
        prop_assert_eq!(
            &over_out_err,
            &Err(TransitionError::TooManyOutputs {
                count: MAX_OUTPUT_PLACES + 1,
                max: MAX_OUTPUT_PLACES,
            })
        );
        if let Err(err) = over_out_err {
            let msg = alloc::format!("{err}");
            prop_assert!(!msg.is_empty());
        }

        // Partition between dependency_inputs and control_inputs.
        if dep_count + ctrl_count > 0 {
            let mut inputs: Vec<InputPort<GuardTag>> = Vec::with_capacity(dep_count + ctrl_count);
            for _ in 0..dep_count {
                inputs.push(InputPort::dependency(p1, None));
            }
            for _ in 0..ctrl_count {
                inputs.push(InputPort::control(p1, None));
            }
            let tr = Transition::try_atomic(t1, inputs, vec![p2], label.clone());
            prop_assert!(tr.is_ok());
            if let Ok(tr) = tr {
                prop_assert!(tr.is_atomic());
                prop_assert!(!tr.is_composite());
                prop_assert_eq!(tr.dependency_inputs().count(), dep_count);
                prop_assert_eq!(tr.control_inputs().count(), ctrl_count);
            }
        }

        // Composite nesting up to MAX_COMPOSITE_DEPTH succeeds; +1 fails closed.
        if let Some(mut wf) = simple_atomic_workflow(&label) {
            for _ in 0..MAX_COMPOSITE_DEPTH {
                let comp = Transition::try_composite(
                    t1,
                    vec![InputPort::dependency(p1, None)],
                    vec![p2],
                    wf.clone(),
                );
                prop_assert!(comp.is_ok());
                if let Ok(comp) = comp {
                    prop_assert!(!comp.is_atomic());
                    prop_assert!(comp.is_composite());
                    #[cfg(feature = "serde")]
                    {
                        if let Ok(wire) = serde_json::to_string(comp.body()) {
                            prop_assert_eq!(
                                serde_json::from_str::<TransitionBody<String, GuardTag>>(&wire).ok(),
                                Some(comp.body().clone())
                            );
                        }
                        if let Ok(wire) = serde_json::to_string(&comp) {
                            prop_assert_eq!(
                                serde_json::from_str::<Transition<String, GuardTag>>(&wire).ok(),
                                Some(comp.clone())
                            );
                        }
                    }
                    if let Ok(net) = PetriNet::try_new(vec![p1, p2], vec![comp])
                        && let Ok(next_wf) = WorkflowNet::try_new(net, p1, p2, Vec::new())
                    {
                        wf = next_wf;
                    }
                }
            }
            let too_deep = Transition::try_composite(
                t1,
                vec![InputPort::dependency(p1, None)],
                vec![p2],
                wf,
            );
            prop_assert_eq!(
                &too_deep,
                &Err(TransitionError::CompositeDepthExceeded {
                    depth: MAX_COMPOSITE_DEPTH + 1,
                    max: MAX_COMPOSITE_DEPTH,
                })
            );
            if let Err(err) = too_deep {
                let msg = alloc::format!("{err}");
                prop_assert!(!msg.is_empty());
            }
        }
    }

    #[test]
    fn petri_net_enforces_structural_bounds_and_conflict_resolution(
        g1_raw in 1u16..=8,
        g2_raw in 1u16..=8,
    ) {
        let p1 = PlaceId::const_new::<1>();
        let p2 = PlaceId::const_new::<2>();
        let p3 = PlaceId::const_new::<3>();
        let t1 = TransitionId::const_new::<1>();
        let t2 = TransitionId::const_new::<2>();

        // Empty places.
        prop_assert_eq!(
            PetriNet::<String, GuardTag>::try_new(vec![], vec![]),
            Err(PetriNetError::EmptyPlaces)
        );
        // Too many places.
        let over_places: Vec<PlaceId> = (1u16..=1025u16)
            .filter_map(PlaceId::try_from_u16)
            .collect();
        prop_assert_eq!(
            PetriNet::<String, GuardTag>::try_new(over_places, vec![]),
            Err(PetriNetError::TooManyPlaces { count: MAX_PLACES + 1, max: MAX_PLACES })
        );
        // Too many transitions.
        let over_trs: Vec<Transition<String, GuardTag>> = (1u16..=1025u16)
            .filter_map(|i| {
                Transition::try_atomic(
                    TransitionId::try_from_u16(i)?,
                    vec![InputPort::dependency(p1, None)],
                    vec![p2],
                    "a".to_owned(),
                )
                .ok()
            })
            .collect();
        prop_assert_eq!(
            PetriNet::try_new(vec![p1, p2], over_trs),
            Err(PetriNetError::TooManyTransitions {
                count: MAX_TRANSITIONS + 1,
                max: MAX_TRANSITIONS,
            })
        );
        // Duplicate place.
        prop_assert_eq!(
            PetriNet::<String, GuardTag>::try_new(vec![p1, p1], vec![]),
            Err(PetriNetError::DuplicatePlace(p1))
        );

        if let (Ok(tr_a), Ok(tr_b), Some(g1), Some(g2)) = (
            Transition::try_atomic(t1, vec![InputPort::dependency(p1, None)], vec![p2], "a".to_owned()),
            Transition::try_atomic(t2, vec![InputPort::dependency(p1, None)], vec![p2], "b".to_owned()),
            GuardTag::try_from_u16(g1_raw),
            GuardTag::try_from_u16(g2_raw),
        ) {
            // Duplicate transition ID.
            prop_assert_eq!(
                PetriNet::try_new(vec![p1, p2], vec![tr_a.clone(), tr_a.clone()]),
                Err(PetriNetError::DuplicateTransition(t1))
            );
            // Unknown input place.
            if let Ok(bad_in) = Transition::try_atomic(
                t1,
                vec![InputPort::<GuardTag>::dependency(p3, None)],
                vec![p2],
                "a".to_owned(),
            ) {
                prop_assert_eq!(
                    PetriNet::try_new(vec![p1, p2], vec![bad_in]),
                    Err(PetriNetError::UnknownInputPlace { transition: t1, place: p3 })
                );
            }
            // Unknown output place.
            if let Ok(bad_out) = Transition::try_atomic(
                t1,
                vec![InputPort::<GuardTag>::dependency(p1, None)],
                vec![p3],
                "a".to_owned(),
            ) {
                prop_assert_eq!(
                    PetriNet::try_new(vec![p1, p2], vec![bad_out]),
                    Err(PetriNetError::UnknownOutputPlace { transition: t1, place: p3 })
                );
            }
            // Unguarded conflict: (None, None), (Some, None), (None, Some).
            prop_assert_eq!(
                PetriNet::try_new(vec![p1, p2], vec![tr_a.clone(), tr_b]),
                Err(PetriNetError::UnguardedConflict { place: p1, first: t1, second: t2 })
            );
            if let (Ok(g_t1), Ok(g_t2)) = (
                Transition::try_atomic(
                    t1,
                    vec![InputPort::dependency(p1, Some(g1))],
                    vec![p2],
                    "a".to_owned(),
                ),
                Transition::try_atomic(
                    t2,
                    vec![InputPort::dependency(p1, Some(g2))],
                    vec![p2],
                    "b".to_owned(),
                ),
            ) {
                // (Some, None) conflict.
                if let Ok(u_t2) = Transition::try_atomic(
                    t2,
                    vec![InputPort::dependency(p1, None)],
                    vec![p2],
                    "b".to_owned(),
                ) {
                    prop_assert_eq!(
                        PetriNet::try_new(vec![p1, p2], vec![g_t1.clone(), u_t2]),
                        Err(PetriNetError::UnguardedConflict { place: p1, first: t1, second: t2 })
                    );
                }
                // (None, Some) conflict.
                prop_assert_eq!(
                    PetriNet::try_new(vec![p1, p2], vec![tr_a, g_t2.clone()]),
                    Err(PetriNetError::UnguardedConflict { place: p1, first: t1, second: t2 })
                );
                // (Some(g1), Some(g2)) succeeds iff g1 != g2.
                let res = PetriNet::try_new(vec![p1, p2], vec![g_t1, g_t2]);
                if g1 == g2 {
                    prop_assert_eq!(
                        res,
                        Err(PetriNetError::DuplicateConflictGuard {
                            place: p1,
                            first: t1,
                            second: t2,
                        })
                    );
                } else {
                    prop_assert!(res.is_ok());
                }
            }
        }
    }
}

#[cfg(feature = "serde")]
proptest! {
    #[test]
    fn transition_body_transition_and_petri_net_serde_reject_malformed_wire_forms(
        tid_raw in 1u16..=64,
        label in "[a-z]{1,8}",
    ) {
        let tr_valid = alloc::format!(
            r#"{{"id":{tid_raw},"inputs":[{{"place":1,"kind":"dependency"}}],"outputs":[2],"body":{{"Atomic":"{label}"}}}}"#
        );
        prop_assert!(serde_json::from_str::<Transition<String, GuardTag>>(&tr_valid).is_ok());

        // Invalid TransitionBody.
        let bad_body = r#"{"Bogus":1}"#;
        prop_assert!(serde_json::from_str::<TransitionBody<String, GuardTag>>(bad_body).is_err());

        // Invalid Transition wire shapes.
        let bad_transitions = [
            alloc::format!(r#"[{tid_raw},[],[2],{{"Atomic":"{label}"}}]"#),
            "{1: 2}".to_owned(),
            alloc::format!(r#"{{"id":{tid_raw},"id":{tid_raw},"inputs":[{{"place":1,"kind":"dependency"}}],"outputs":[2],"body":{{"Atomic":"{label}"}}}}"#),
            alloc::format!(r#"{{"id":{tid_raw},"inputs":[{{"place":1,"kind":"dependency"}}],"inputs":[],"outputs":[2],"body":{{"Atomic":"{label}"}}}}"#),
            alloc::format!(r#"{{"id":{tid_raw},"inputs":[{{"place":1,"kind":"dependency"}}],"outputs":[2],"outputs":[2],"body":{{"Atomic":"{label}"}}}}"#),
            alloc::format!(r#"{{"id":{tid_raw},"inputs":[{{"place":1,"kind":"dependency"}}],"outputs":[2],"body":{{"Atomic":"{label}"}},"body":{{"Atomic":"{label}"}}}}"#),
            alloc::format!(r#"{{"id":{tid_raw},"inputs":[{{"place":1,"kind":"dependency"}}],"outputs":[2],"body":{{"Atomic":"{label}"}},"extra":1}}"#),
            alloc::format!(r#"{{"inputs":[{{"place":1,"kind":"dependency"}}],"outputs":[2],"body":{{"Atomic":"{label}"}}}}"#),
            alloc::format!(r#"{{"id":{tid_raw},"outputs":[2],"body":{{"Atomic":"{label}"}}}}"#),
            alloc::format!(r#"{{"id":{tid_raw},"inputs":[{{"place":1,"kind":"dependency"}}],"body":{{"Atomic":"{label}"}}}}"#),
            alloc::format!(r#"{{"id":{tid_raw},"inputs":[{{"place":1,"kind":"dependency"}}],"outputs":[2]}}"#),
            alloc::format!(r#"{{"id":"bad","inputs":[{{"place":1,"kind":"dependency"}}],"outputs":[2],"body":{{"Atomic":"{label}"}}}}"#),
            alloc::format!(r#"{{"id":{tid_raw},"inputs":"bad","outputs":[2],"body":{{"Atomic":"{label}"}}}}"#),
            alloc::format!(r#"{{"id":{tid_raw},"inputs":[{{"place":1,"kind":"dependency"}}],"outputs":"bad","body":{{"Atomic":"{label}"}}}}"#),
            alloc::format!(r#"{{"id":{tid_raw},"inputs":[{{"place":1,"kind":"dependency"}}],"outputs":[2],"body":"bad"}}"#),
            alloc::format!(r#"{{"id":{tid_raw},"inputs":[],"outputs":[2],"body":{{"Atomic":"{label}"}}}}"#),
        ];
        for bad in bad_transitions {
            prop_assert!(serde_json::from_str::<Transition<String, GuardTag>>(&bad).is_err());
        }

        // Invalid PetriNet wire shapes.
        let valid_net = alloc::format!(r#"{{"places":[1,2],"transitions":[{tr_valid}]}}"#);
        prop_assert!(serde_json::from_str::<PetriNet<String, GuardTag>>(&valid_net).is_ok());

        let bad_nets = [
            "[[1,2],[]]".to_owned(),
            "{1: 2}".to_owned(),
            r#"{"places":[1,2],"places":[1,2],"transitions":[]}"#.to_owned(),
            r#"{"places":[1,2],"transitions":[],"transitions":[]}"#.to_owned(),
            r#"{"places":[1,2],"transitions":[],"extra":1}"#.to_owned(),
            r#"{"transitions":[]}"#.to_owned(),
            r#"{"places":[1,2]}"#.to_owned(),
            r#"{"places":"bad","transitions":[]}"#.to_owned(),
            r#"{"places":[1,2],"transitions":"bad"}"#.to_owned(),
            r#"{"places":[],"transitions":[]}"#.to_owned(),
        ];
        for bad in bad_nets {
            prop_assert!(serde_json::from_str::<PetriNet<String, GuardTag>>(&bad).is_err());
        }
    }
}

#[cfg(feature = "schemars")]
struct CommaAction;
#[cfg(feature = "schemars")]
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

#[cfg(feature = "schemars")]
struct CommaGuard;
#[cfg(feature = "schemars")]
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

#[cfg(feature = "schemars")]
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

#[cfg(feature = "schemars")]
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

#[cfg(feature = "schemars")]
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

#[cfg(feature = "schemars")]
mod transition_outputs_schema {
    use super::*;

    proptest! {
        #[test]
        fn exports_bounded_place_id_array_schema(_dummy in 0u8..1) {
            prop_assert_eq!(<TransitionOutputs as JsonSchema>::schema_name(), "TransitionOutputs");
            prop_assert!(<TransitionOutputs as JsonSchema>::schema_id().contains("TransitionOutputs"));
            let schema = schemars::schema_for!(TransitionOutputs).to_value();
            prop_assert_eq!(schema.get("type"), Some(&serde_json::json!("array")));
        }
    }
}

#[cfg(feature = "schemars")]
mod transition_body {
    mod json_schema {
        use super::super::*;

        proptest! {
            #[test]
            fn exports_schema_with_expected_name(_dummy in 0u8..1) {
                prop_assert_eq!(
                    <TransitionBody<String, GuardTag> as JsonSchema>::schema_name(),
                    "TransitionBody"
                );
                let schema = schemars::schema_for!(TransitionBody<String, GuardTag>).to_value();
                prop_assert!(schema.is_object());
            }
        }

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

#[cfg(feature = "schemars")]
mod transition {
    mod json_schema {
        use super::super::*;

        proptest! {
            #[test]
            fn exports_schema_with_expected_name(_dummy in 0u8..1) {
                prop_assert_eq!(
                    <Transition<String, GuardTag> as JsonSchema>::schema_name(),
                    "Transition"
                );
                let schema = schemars::schema_for!(Transition<String, GuardTag>).to_value();
                prop_assert!(schema.is_object());
            }
        }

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
    mod try_new {
        use super::super::*;

        fn conflict_pair_case() -> impl Strategy<Value = (usize, usize, usize)> {
            (3usize..=5).prop_flat_map(|count| {
                (0..count - 1).prop_flat_map(move |first| {
                    ((first + 1)..count).prop_map(move |second| (count, first, second))
                })
            })
        }

        proptest! {
            #[test]
            fn petri_net_detects_conflict_at_any_pair_position(
                (count, first_idx, second_idx) in conflict_pair_case(),
            ) {
                let shared = PlaceId::const_new::<1>();
                let out = PlaceId::const_new::<2>();
                let check_pair = |total: usize, i: usize, j: usize| {
                    let mut places = vec![shared, out];
                    let mut transitions = Vec::with_capacity(total);
                    for idx in 0..total {
                        let tid_raw = u16::try_from(idx + 1).expect("bounded");
                        let tid = TransitionId::try_from_u16(tid_raw).expect("valid tid");
                        let input_place = if idx == i || idx == j {
                            shared
                        } else {
                            let pid_raw = u16::try_from(idx + 10).expect("bounded");
                            let pid = PlaceId::try_from_u16(pid_raw).expect("valid pid");
                            places.push(pid);
                            pid
                        };
                        let tr = Transition::try_atomic(
                            tid,
                            vec![InputPort::<GuardTag>::dependency(input_place, None)],
                            vec![out],
                            "a".to_owned(),
                        )
                        .expect("valid transition");
                        transitions.push(tr);
                    }
                    let first_tid =
                        TransitionId::try_from_u16(u16::try_from(i + 1).expect("bounded"))
                            .expect("valid first tid");
                    let second_tid =
                        TransitionId::try_from_u16(u16::try_from(j + 1).expect("bounded"))
                            .expect("valid second tid");
                    (
                        PetriNet::try_new(places, transitions),
                        Err(PetriNetError::UnguardedConflict {
                            place: shared,
                            first: first_tid,
                            second: second_tid,
                        }),
                    )
                };
                let (actual, expected) = check_pair(count, first_idx, second_idx);
                prop_assert_eq!(actual, expected);
                // Explicitly exercise 5-arc uneven partition conflict pairs (0, 3) and (0, 4).
                for (i, j) in [(0, 3), (0, 4)] {
                    let (a5, e5) = check_pair(5, i, j);
                    prop_assert_eq!(a5, e5);
                }
            }
        }
    }

    #[cfg(feature = "schemars")]
    mod json_schema {
        use super::super::*;

        proptest! {
            #[test]
            fn exports_schema_with_expected_name(_dummy in 0u8..1) {
                prop_assert_eq!(
                    <PetriNet<String, GuardTag> as JsonSchema>::schema_name(),
                    "PetriNet"
                );
                let schema = schemars::schema_for!(PetriNet<String, GuardTag>).to_value();
                prop_assert!(schema.is_object());
            }
        }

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
