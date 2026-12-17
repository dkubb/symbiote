//! Colored `Token` trait and generic reference-carrying implementation.

use crate::id::GuardTag;

/// Trait for a colored `Token` whose guard classification is a single total
/// projection into an equivalence-class guard domain `G: Eq`.
///
/// Because every `Token` exposes one canonical [`Self::guard_tag`] and `PetriNet`
/// firing matches guards strictly by `Eq` equality against that tag, distinct
/// guards (`g1 != g2`) on sibling transitions are mutually disjoint by
/// construction: no `Token` can satisfy two distinct guards simultaneously.
pub trait GuardedToken<G: Eq> {
    /// Return the single canonical guard tag carried by this `Token`.
    fn guard_tag(&self) -> &G;
}

/// Generic immutable colored `Token` carrying provenance, data reference, and guard tag.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
pub struct ColoredToken<R, D, G = GuardTag> {
    origin: R,
    data: D,
    tag: G,
}

#[cfg(feature = "serde")]
impl<'de, R, D, G> serde::Deserialize<'de> for ColoredToken<R, D, G>
where
    R: serde::Deserialize<'de>,
    D: serde::Deserialize<'de>,
    G: serde::Deserialize<'de>,
{
    fn deserialize<De>(deserializer: De) -> Result<Self, De::Error>
    where
        De: serde::Deserializer<'de>,
    {
        struct ColoredTokenVisitor<R, D, G>(core::marker::PhantomData<(R, D, G)>);

        impl<'de, R, D, G> serde::de::Visitor<'de> for ColoredTokenVisitor<R, D, G>
        where
            R: serde::Deserialize<'de>,
            D: serde::Deserialize<'de>,
            G: serde::Deserialize<'de>,
        {
            type Value = ColoredToken<R, D, G>;

            fn expecting(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
                f.write_str("a JSON object representing ColoredToken")
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: serde::de::MapAccess<'de>,
            {
                const FIELDS: &[&str] = &["origin", "data", "tag"];
                let mut origin: Option<R> = None;
                let mut data: Option<D> = None;
                let mut tag: Option<G> = None;

                while let Some(key) = map.next_key::<alloc::borrow::Cow<'de, str>>()? {
                    match key.as_ref() {
                        "origin" => {
                            if origin.is_some() {
                                return Err(serde::de::Error::duplicate_field("origin"));
                            }
                            origin = Some(map.next_value()?);
                        }
                        "data" => {
                            if data.is_some() {
                                return Err(serde::de::Error::duplicate_field("data"));
                            }
                            data = Some(map.next_value()?);
                        }
                        "tag" => {
                            if tag.is_some() {
                                return Err(serde::de::Error::duplicate_field("tag"));
                            }
                            tag = Some(map.next_value()?);
                        }
                        other => return Err(serde::de::Error::unknown_field(other, FIELDS)),
                    }
                }

                let origin = origin.ok_or_else(|| serde::de::Error::missing_field("origin"))?;
                let data = data.ok_or_else(|| serde::de::Error::missing_field("data"))?;
                let tag = tag.ok_or_else(|| serde::de::Error::missing_field("tag"))?;
                Ok(ColoredToken::new(origin, data, tag))
            }
        }

        deserializer.deserialize_map(ColoredTokenVisitor(core::marker::PhantomData))
    }
}

impl<R, D, G> ColoredToken<R, D, G> {
    /// Create a colored `Token` from an origin reference, a data reference, and a guard tag.
    #[must_use]
    pub const fn new(origin: R, data: D, tag: G) -> Self {
        Self { origin, data, tag }
    }

    /// Return the origin reference stored in this `Token`.
    #[must_use]
    pub const fn origin(&self) -> &R {
        &self.origin
    }

    /// Return the data reference stored in this `Token`.
    #[must_use]
    pub const fn data(&self) -> &D {
        &self.data
    }

    /// Return the guard tag stored in this `Token`.
    #[must_use]
    pub const fn tag(&self) -> &G {
        &self.tag
    }

    /// Consume this `Token` and return its `(origin, data, tag)` tuple.
    #[must_use]
    pub fn into_parts(self) -> (R, D, G) {
        (self.origin, self.data, self.tag)
    }
}

impl<R, D, G: Eq> ColoredToken<R, D, G> {
    /// Return `true` when this `Token`'s canonical guard tag equals `guard`.
    #[inline]
    #[must_use]
    pub fn matches_guard(&self, guard: &G) -> bool {
        self.guard_tag() == guard
    }
}

impl<R, D, G: Eq> GuardedToken<G> for ColoredToken<R, D, G> {
    #[inline]
    fn guard_tag(&self) -> &G {
        &self.tag
    }
}

#[cfg(feature = "schemars")]
impl<R, D, G> schemars::JsonSchema for ColoredToken<R, D, G>
where
    R: schemars::JsonSchema,
    D: schemars::JsonSchema,
    G: schemars::JsonSchema,
{
    fn schema_name() -> alloc::borrow::Cow<'static, str> {
        alloc::borrow::Cow::Borrowed("ColoredToken")
    }

    fn schema_id() -> alloc::borrow::Cow<'static, str> {
        let r_id = R::schema_id();
        let d_id = D::schema_id();
        let g_id = G::schema_id();
        alloc::borrow::Cow::Owned(alloc::format!(
            "{}::ColoredToken<{}:{}, {}:{}, {}:{}>",
            module_path!(),
            r_id.len(),
            r_id,
            d_id.len(),
            d_id,
            g_id.len(),
            g_id
        ))
    }

    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        let origin_schema = generator.subschema_for::<R>();
        let data_schema = generator.subschema_for::<D>();
        let tag_schema = generator.subschema_for::<G>();
        schemars::json_schema!({
            "type": "object",
            "properties": {
                "origin": origin_schema,
                "data": data_schema,
                "tag": tag_schema,
            },
            "required": ["origin", "data", "tag"],
            "additionalProperties": false,
        })
    }
}

#[cfg(test)]
#[path = "../tests/unit/token.rs"]
mod tests;

#[cfg(test)]
#[cfg(feature = "schemars")]
#[path = "../tests/property/token.rs"]
mod proptests;
