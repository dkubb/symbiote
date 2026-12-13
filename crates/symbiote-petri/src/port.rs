//! Input arc specification for a `Transition`.

use crate::id::{GuardTag, PlaceId, PortKind};

/// Guarded input arc connecting a `Place` to a `Transition`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
pub struct InputPort<G = GuardTag> {
    place: PlaceId,
    kind: PortKind,
    #[cfg_attr(feature = "serde", serde(skip_serializing_if = "Option::is_none"))]
    guard: Option<G>,
}

#[cfg(feature = "serde")]
impl<'de, G> serde::Deserialize<'de> for InputPort<G>
where
    G: serde::Deserialize<'de>,
{
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct InputPortVisitor<G>(core::marker::PhantomData<G>);

        impl<'de, G> serde::de::Visitor<'de> for InputPortVisitor<G>
        where
            G: serde::Deserialize<'de>,
        {
            type Value = InputPort<G>;

            fn expecting(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
                f.write_str("a JSON object representing InputPort")
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: serde::de::MapAccess<'de>,
            {
                const FIELDS: &[&str] = &["place", "kind", "guard"];
                let mut place: Option<PlaceId> = None;
                let mut kind: Option<PortKind> = None;
                let mut guard: Option<G> = None;

                while let Some(key) = map.next_key::<alloc::borrow::Cow<'de, str>>()? {
                    match key.as_ref() {
                        "place" => {
                            if place.is_some() {
                                return Err(serde::de::Error::duplicate_field("place"));
                            }
                            place = Some(map.next_value()?);
                        }
                        "kind" => {
                            if kind.is_some() {
                                return Err(serde::de::Error::duplicate_field("kind"));
                            }
                            kind = Some(map.next_value()?);
                        }
                        "guard" => {
                            if guard.is_some() {
                                return Err(serde::de::Error::duplicate_field("guard"));
                            }
                            guard = Some(map.next_value()?);
                        }
                        other => return Err(serde::de::Error::unknown_field(other, FIELDS)),
                    }
                }

                let place = place.ok_or_else(|| serde::de::Error::missing_field("place"))?;
                let kind = kind.ok_or_else(|| serde::de::Error::missing_field("kind"))?;
                Ok(InputPort::new(place, kind, guard))
            }
        }

        deserializer.deserialize_map(InputPortVisitor(core::marker::PhantomData))
    }
}

impl<G> InputPort<G> {
    /// Create a new `InputPort` with an explicit `PlaceId`, `PortKind`, and optional guard.
    #[must_use]
    pub const fn new(place: PlaceId, kind: PortKind, guard: Option<G>) -> Self {
        Self { place, kind, guard }
    }

    /// Create a `Dependency` `InputPort` reading from `place`.
    #[must_use]
    pub const fn dependency(place: PlaceId, guard: Option<G>) -> Self {
        Self::new(place, PortKind::Dependency, guard)
    }

    /// Create a `Control` `InputPort` reading from `place`.
    #[must_use]
    pub const fn control(place: PlaceId, guard: Option<G>) -> Self {
        Self::new(place, PortKind::Control, guard)
    }

    /// Return the source `PlaceId` for this arc.
    #[must_use]
    pub const fn place(&self) -> PlaceId {
        self.place
    }

    /// Return the `PortKind` classification for this arc.
    #[must_use]
    pub const fn kind(&self) -> PortKind {
        self.kind
    }

    /// Return the optional guard predicate value for this arc.
    #[must_use]
    pub const fn guard(&self) -> Option<&G> {
        self.guard.as_ref()
    }

    /// Return `true` when this arc has kind `PortKind::Dependency`.
    #[must_use]
    pub const fn is_dependency(&self) -> bool {
        matches!(self.kind, PortKind::Dependency)
    }

    /// Return `true` when this arc has kind `PortKind::Control`.
    #[must_use]
    pub const fn is_control(&self) -> bool {
        matches!(self.kind, PortKind::Control)
    }
}

#[cfg(feature = "schemars")]
impl<G> schemars::JsonSchema for InputPort<G>
where
    G: schemars::JsonSchema,
{
    fn schema_name() -> alloc::borrow::Cow<'static, str> {
        alloc::borrow::Cow::Borrowed("InputPort")
    }

    fn schema_id() -> alloc::borrow::Cow<'static, str> {
        alloc::borrow::Cow::Owned(alloc::format!(
            "{}::InputPort<{}>",
            module_path!(),
            G::schema_id()
        ))
    }

    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        let place_schema = generator.subschema_for::<PlaceId>();
        let kind_schema = generator.subschema_for::<PortKind>();
        let guard_schema = generator.subschema_for::<G>();
        schemars::json_schema!({
            "type": "object",
            "properties": {
                "place": place_schema,
                "kind": kind_schema,
                "guard": guard_schema,
            },
            "required": ["place", "kind"],
            "additionalProperties": false,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::InputPort;
    use crate::id::{GuardTag, PlaceId, PortKind};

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
        assert_eq!(
            wire_none.as_deref().ok(),
            Some(r#"{"place":1,"kind":"dependency","guard":null}"#)
        );
        assert_eq!(wire_some.as_deref().ok(), Some(r#"{"place":1,"kind":"dependency","guard":5}"#));
        assert_eq!(
            wire_unguarded
                .ok()
                .and_then(|s| serde_json::from_str::<InputPort<Option<u8>>>(&s).ok()),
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
    }

    #[cfg(feature = "schemars")]
    mod input_port {
        mod json_schema {
            mod schema_id {
                use schemars::JsonSchema;

                use crate::id::GuardTag;
                use crate::port::InputPort;

                #[test]
                fn includes_guard_parameter_id() {
                    let id = <InputPort<GuardTag> as JsonSchema>::schema_id();
                    assert_eq!(
                        id.as_ref(),
                        alloc::format!(
                            "symbiote_petri::port::InputPort<{}>",
                            GuardTag::schema_id()
                        )
                    );
                    assert_ne!(id, <InputPort<bool> as JsonSchema>::schema_id());
                }
            }
        }
    }
}

#[cfg(all(test, any(feature = "serde", feature = "schemars")))]
mod proptests {
    #[cfg(feature = "serde")]
    use proptest::prelude::*;

    #[cfg(feature = "serde")]
    use super::InputPort;
    #[cfg(feature = "serde")]
    use crate::id::{PlaceId, PortKind};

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
            let place = PlaceId::try_new(place_raw);
            prop_assert!(place.is_ok());
            if let Ok(place) = place {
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
    }

    #[cfg(feature = "schemars")]
    mod input_port {
        mod json_schema {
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
}
