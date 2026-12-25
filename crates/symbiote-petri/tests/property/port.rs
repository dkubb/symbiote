use proptest::prelude::*;

use super::InputPort;
#[cfg(any(feature = "serde", feature = "schemars"))]
use crate::id::GuardTag;
use crate::id::{PlaceId, PortKind};

proptest! {
    #[test]
    fn constructors_and_kind_predicates_are_mutually_exclusive(
        place_raw in 1u16..=4096,
        guard_val in prop::option::of(1u16..=1024),
    ) {
        if let Some(place) = PlaceId::try_from_u16(place_raw) {
            let dep = InputPort::dependency(place, guard_val);
            prop_assert_eq!(dep.place(), place);
            prop_assert_eq!(dep.kind(), PortKind::Dependency);
            prop_assert_eq!(dep.guard(), guard_val.as_ref());
            prop_assert!(dep.is_dependency());
            prop_assert!(!dep.is_control());

            let ctrl = InputPort::control(place, guard_val);
            prop_assert_eq!(ctrl.place(), place);
            prop_assert_eq!(ctrl.kind(), PortKind::Control);
            prop_assert_eq!(ctrl.guard(), guard_val.as_ref());
            prop_assert!(!ctrl.is_dependency());
            prop_assert!(ctrl.is_control());
        }
    }
}

#[cfg(feature = "serde")]
proptest! {
    #[test]
    fn nullable_guard_round_trips_distinct_states(
        place_raw in 1u16..=4096,
        is_control in any::<bool>(),
        guard in prop_oneof![
            Just(None),
            Just(Some(None)),
            any::<u8>().prop_map(|v| Some(Some(v))),
        ],
    ) {
        let place = PlaceId::try_from_u16(place_raw);
        prop_assert!(place.is_some());
        if let Some(place) = place {
            let kind = if is_control { PortKind::Control } else { PortKind::Dependency };
            let port = InputPort::new(place, kind, guard);
            let encoded = serde_json::to_string(&port);
            prop_assert!(encoded.is_ok());
            if let Ok(wire) = encoded {
                prop_assert_eq!(wire.contains("\"guard\""), guard.is_some());
                let decoded = serde_json::from_str::<InputPort<Option<u8>>>(&wire);
                prop_assert_eq!(decoded.ok(), Some(port));
            }
        }
    }

    #[test]
    fn input_port_guard_tag_serde_rejects_positional_duplicate_missing_unknown_and_bad_values(
        place_raw in 1u16..=4096,
        guard_raw in prop::option::of(1u16..=1024),
        is_control in any::<bool>(),
    ) {
        if let Some(place) = PlaceId::try_from_u16(place_raw) {
            let guard = guard_raw.and_then(GuardTag::try_from_u16);
            let kind = if is_control { PortKind::Control } else { PortKind::Dependency };
            let port = InputPort::new(place, kind, guard);
            if let Ok(wire) = serde_json::to_string(&port) {
                prop_assert_eq!(serde_json::from_str::<InputPort<GuardTag>>(&wire).ok(), Some(port));
            }
            let invalid = [
                alloc::format!(r#"[{place_raw},"dependency",1]"#),
                "{1: 2}".into(),
                alloc::format!(r#"{{"place":{place_raw},"place":{place_raw},"kind":"dependency"}}"#),
                alloc::format!(r#"{{"place":{place_raw},"kind":"dependency","kind":"control"}}"#),
                alloc::format!(r#"{{"place":{place_raw},"kind":"dependency","guard":1,"guard":2}}"#),
                alloc::format!(r#"{{"place":{place_raw},"kind":"dependency","extra":1}}"#),
                r#"{"kind":"dependency"}"#.into(),
                alloc::format!(r#"{{"place":{place_raw}}}"#),
                r#"{"place":"bad","kind":"dependency"}"#.into(),
                alloc::format!(r#"{{"place":{place_raw},"kind":"bogus"}}"#),
                alloc::format!(r#"{{"place":{place_raw},"kind":"dependency","guard":0}}"#),
            ];
            for bad in invalid {
                prop_assert!(serde_json::from_str::<InputPort<GuardTag>>(&bad).is_err());
            }
        }
    }
}

#[cfg(feature = "schemars")]
mod input_port {
    mod json_schema {
        use proptest::prelude::*;
        use schemars::JsonSchema;

        use crate::id::GuardTag;
        use crate::port::InputPort;

        proptest! {
            #[test]
            fn exports_closed_object_schema(_dummy in 0u8..1) {
                prop_assert_eq!(<InputPort<GuardTag> as JsonSchema>::schema_name(), "InputPort");
                let schema = schemars::schema_for!(InputPort<GuardTag>).to_value();
                prop_assert_eq!(
                    schema.get("additionalProperties"),
                    Some(&serde_json::json!(false))
                );
            }
        }

        mod schema_id {
            use alloc::borrow::Cow;
            use proptest::prelude::*;
            use schemars::JsonSchema;

            use crate::id::GuardTag;
            use crate::port::InputPort;

            fn pick_port_id(kind: u8) -> Cow<'static, str> {
                match kind % 3 {
                    0 => <InputPort<GuardTag> as JsonSchema>::schema_id(),
                    1 => <InputPort<u16> as JsonSchema>::schema_id(),
                    _ => <InputPort<bool> as JsonSchema>::schema_id(),
                }
            }

            proptest! {
                #[test]
                fn injective_across_guard_types(a in 0u8..3, b in 0u8..3) {
                    let id_a = pick_port_id(a);
                    let id_b = pick_port_id(b);
                    prop_assert_eq!(id_a == id_b, a == b);
                    prop_assert!(id_a.starts_with("symbiote_petri::port::InputPort<"));
                    prop_assert!(id_a.ends_with('>'));
                }
            }
        }
    }
}
