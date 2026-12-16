//! Input arc specification for a `Transition`.

use crate::id::{GuardTag, PlaceId, PortKind};

verin::verus! {
    /// Guarded input arc connecting a `Place` to a `Transition`.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
    pub struct InputPort<G = GuardTag> {
        place: PlaceId,
        kind: PortKind,
        guard: Option<G>,
    }
}

#[cfg(feature = "serde")]
#[derive(serde::Serialize)]
struct InputPortWireRef<'a, G> {
    place: PlaceId,
    kind: PortKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    guard: &'a Option<G>,
}

#[cfg(feature = "serde")]
impl<G: serde::Serialize> serde::Serialize for InputPort<G> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        InputPortWireRef { place: self.place, kind: self.kind, guard: &self.guard }
            .serialize(serializer)
    }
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
}

verin::verus! {
    impl<G> InputPort<G> {
        /// Spec accessor for the `PortKind` classification of this arc.
        pub closed spec fn spec_kind(&self) -> PortKind {
            self.kind
        }

        /// Return `true` when this arc has kind `PortKind::Dependency`.
        #[must_use]
        pub const fn is_dependency(&self) -> (out: bool)
            ensures
                out <==> self.spec_kind() == PortKind::Dependency,
        {
            matches!(self.kind, PortKind::Dependency)
        }

        /// Return `true` when this arc has kind `PortKind::Control`.
        #[must_use]
        pub const fn is_control(&self) -> (out: bool)
            ensures
                out <==> self.spec_kind() == PortKind::Control,
        {
            matches!(self.kind, PortKind::Control)
        }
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
#[path = "../tests/unit/port.rs"]
mod tests;

#[cfg(test)]
#[cfg(any(feature = "serde", feature = "schemars"))]
#[path = "../tests/property/port.rs"]
mod proptests;
