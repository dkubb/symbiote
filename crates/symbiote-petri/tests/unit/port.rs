use symbiote_petri::{GuardTag, InputPort, PlaceId, PortKind};

#[test]
fn input_port_constructors_preserve_fields() {
    let p1 = PlaceId::const_new::<1>();
    let p2 = PlaceId::const_new::<2>();
    let g1 = GuardTag::const_new::<7>();

    let dep = InputPort::dependency(p1, Some(g1));
    assert_eq!(dep.place(), p1);
    assert_eq!(dep.kind(), PortKind::Dependency);
    assert_eq!(dep.guard(), Some(&g1));
    assert!(dep.is_dependency());
    assert!(!dep.is_control());

    let ctrl: InputPort = InputPort::control(p2, None);
    assert_eq!(ctrl.place(), p2);
    assert_eq!(ctrl.kind(), PortKind::Control);
    assert_eq!(ctrl.guard(), None);
    assert!(!ctrl.is_dependency());
    assert!(ctrl.is_control());
}

#[cfg(feature = "serde")]
#[test]
fn serde_round_trip_distinguishes_absent_guard_from_present_nullable_and_unit_guards() {
    let p1 = PlaceId::const_new::<1>();

    let unguarded_opt: InputPort<Option<u8>> = InputPort::dependency(p1, None);
    let present_none: InputPort<Option<u8>> = InputPort::dependency(p1, Some(None));
    let present_some: InputPort<Option<u8>> = InputPort::dependency(p1, Some(Some(5)));

    let wire_unguarded = serde_json::to_string(&unguarded_opt);
    let wire_none = serde_json::to_string(&present_none);
    let wire_some = serde_json::to_string(&present_some);
    assert_eq!(wire_unguarded.as_deref().ok(), Some(r#"{"place":1,"kind":"dependency"}"#));
    assert_eq!(wire_none.as_deref().ok(), Some(r#"{"place":1,"kind":"dependency","guard":null}"#));
    assert_eq!(wire_some.as_deref().ok(), Some(r#"{"place":1,"kind":"dependency","guard":5}"#));
    assert_eq!(
        wire_unguarded.ok().and_then(|s| serde_json::from_str::<InputPort<Option<u8>>>(&s).ok()),
        Some(unguarded_opt)
    );
    assert_eq!(
        wire_none.ok().and_then(|s| serde_json::from_str::<InputPort<Option<u8>>>(&s).ok()),
        Some(present_none)
    );
    assert_eq!(
        wire_some.ok().and_then(|s| serde_json::from_str::<InputPort<Option<u8>>>(&s).ok()),
        Some(present_some)
    );

    let unguarded_unit: InputPort<()> = InputPort::control(p1, None);
    let present_unit: InputPort<()> = InputPort::control(p1, Some(()));
    let wire_unit_absent = serde_json::to_string(&unguarded_unit);
    let wire_unit_present = serde_json::to_string(&present_unit);
    assert_eq!(wire_unit_absent.as_deref().ok(), Some(r#"{"place":1,"kind":"control"}"#));
    assert_eq!(
        wire_unit_present.as_deref().ok(),
        Some(r#"{"place":1,"kind":"control","guard":null}"#)
    );
    assert_eq!(
        wire_unit_absent.ok().and_then(|s| serde_json::from_str::<InputPort<()>>(&s).ok()),
        Some(unguarded_unit)
    );
    assert_eq!(
        wire_unit_present.ok().and_then(|s| serde_json::from_str::<InputPort<()>>(&s).ok()),
        Some(present_unit)
    );

    // Non-nullable GuardTag rejects explicit `"guard": null` and omits absent guards.
    let unguarded_tag: InputPort<GuardTag> = InputPort::dependency(p1, None);
    let wire_tag_absent = serde_json::to_string(&unguarded_tag);
    assert_eq!(wire_tag_absent.as_deref().ok(), Some(r#"{"place":1,"kind":"dependency"}"#));
    assert_eq!(
        wire_tag_absent.ok().and_then(|s| serde_json::from_str::<InputPort<GuardTag>>(&s).ok()),
        Some(unguarded_tag)
    );
    assert!(
        serde_json::from_str::<InputPort<GuardTag>>(
            r#"{"place":1,"kind":"dependency","guard":null}"#
        )
        .is_err()
    );
    for invalid in [
        "{1: 2}",
        r#"{"place":"bad","kind":"dependency"}"#,
        r#"{"place":1,"place":2,"kind":"dependency"}"#,
        r#"{"place":1,"kind":"dependency","kind":"control"}"#,
        r#"{"place":1,"kind":"bogus"}"#,
        r#"{"place":1,"kind":"dependency","guard":1,"guard":2}"#,
        r#"{"place":1,"kind":"dependency","guard":"bad"}"#,
        r#"{"place":1,"kind":"dependency","extra":1}"#,
        r#"{"kind":"dependency"}"#,
        r#"{"place":1}"#,
    ] {
        assert!(serde_json::from_str::<InputPort<GuardTag>>(invalid).is_err());
    }
}

#[cfg(feature = "schemars")]
mod input_port {
    mod json_schema {
        mod schema_id {
            use schemars::JsonSchema;

            use symbiote_petri::GuardTag;
            use symbiote_petri::InputPort;

            #[test]
            fn includes_guard_parameter_id() {
                let id = <InputPort<GuardTag> as JsonSchema>::schema_id();
                assert_eq!(
                    id.as_ref(),
                    alloc::format!("symbiote_petri::port::InputPort<{}>", GuardTag::schema_id())
                );
                assert_ne!(id, <InputPort<bool> as JsonSchema>::schema_id());
            }
        }
    }
}
