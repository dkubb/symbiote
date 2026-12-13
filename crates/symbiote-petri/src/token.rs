//! Colored `Token` trait and generic reference-carrying implementation.

use crate::id::GuardTag;

/// Trait for a colored `Token` that matches input-arc guard values.
pub trait GuardedToken<G> {
    /// Return `true` when this `Token` satisfies `guard`.
    fn matches_guard(&self, guard: &G) -> bool;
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

impl<R, D, G: PartialEq> GuardedToken<G> for ColoredToken<R, D, G> {
    fn matches_guard(&self, guard: &G) -> bool {
        self.tag == *guard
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
mod tests {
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

    #[cfg(feature = "schemars")]
    mod colored_token {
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
                    assert_eq!(
                        value.get("additionalProperties").and_then(Value::as_bool),
                        Some(false)
                    );
                    assert_eq!(
                        value.get("required"),
                        Some(&serde_json::json!(["origin", "data", "tag"]))
                    );
                }
            }
        }
    }
}

#[cfg(all(test, feature = "schemars"))]
mod proptests {
    use alloc::borrow::Cow;
    use alloc::string::String;
    use proptest::prelude::*;
    use schemars::JsonSchema;

    use super::ColoredToken;
    use crate::id::GuardTag;

    fn pick_token_id(origin: u8, data: u8, guard: u8) -> Cow<'static, str> {
        match (origin % 2, data % 2, guard % 2) {
            (0, 0, 0) => <ColoredToken<u64, String, GuardTag> as JsonSchema>::schema_id(),
            (0, 0, _) => <ColoredToken<u64, String, bool> as JsonSchema>::schema_id(),
            (0, _, 0) => <ColoredToken<u64, u16, GuardTag> as JsonSchema>::schema_id(),
            (0, _, _) => <ColoredToken<u64, u16, bool> as JsonSchema>::schema_id(),
            (_, 0, 0) => <ColoredToken<u16, String, GuardTag> as JsonSchema>::schema_id(),
            (_, 0, _) => <ColoredToken<u16, String, bool> as JsonSchema>::schema_id(),
            (_, _, 0) => <ColoredToken<u16, u16, GuardTag> as JsonSchema>::schema_id(),
            (_, _, _) => <ColoredToken<u16, u16, bool> as JsonSchema>::schema_id(),
        }
    }

    mod colored_token {
        mod json_schema {
            mod schema_id {
                use super::super::super::*;

                proptest! {
                    #[test]
                    fn injective_across_parameter_triples(
                        r1 in 0u8..2,
                        d1 in 0u8..2,
                        g1 in 0u8..2,
                        r2 in 0u8..2,
                        d2 in 0u8..2,
                        g2 in 0u8..2,
                    ) {
                        let id1 = pick_token_id(r1, d1, g1);
                        let id2 = pick_token_id(r2, d2, g2);
                        prop_assert_eq!(id1 == id2, (r1, d1, g1) == (r2, d2, g2));
                        prop_assert!(id1.starts_with("symbiote_petri::token::ColoredToken<"));
                        prop_assert!(id1.ends_with('>'));
                    }
                }
            }

            mod required_fields {
                use alloc::string::String;
                use proptest::prelude::*;
                use serde_json::Value;

                use crate::id::GuardTag;
                use crate::token::ColoredToken;

                proptest! {
                    #[test]
                    fn always_marks_origin_data_and_tag_required_and_closed(kind in 0u8..4) {
                        let schema = match kind {
                            0 => schemars::schema_for!(ColoredToken<u64, String, GuardTag>),
                            1 => schemars::schema_for!(ColoredToken<Option<u64>, String, GuardTag>),
                            2 => schemars::schema_for!(ColoredToken<u64, Option<String>, GuardTag>),
                            _ => schemars::schema_for!(
                                ColoredToken<Option<u64>, Option<String>, Option<GuardTag>>
                            ),
                        };
                        let value = schema.as_value();
                        prop_assert_eq!(
                            value.get("additionalProperties").and_then(Value::as_bool),
                            Some(false)
                        );
                        prop_assert_eq!(
                            value.get("required"),
                            Some(&serde_json::json!(["origin", "data", "tag"]))
                        );
                    }
                }
            }
        }
    }
}
