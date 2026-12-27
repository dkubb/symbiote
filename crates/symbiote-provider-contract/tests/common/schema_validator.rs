//! Shared JSON Schema validator and black-box deserialization helpers for
//! `symbiote-provider-contract` unit and property tests.

use serde::de::{Deserializer, MapAccess, Visitor};

pub(crate) fn validate_against_schema(root: &serde_json::Value, doc: &serde_json::Value) -> bool {
    validate_node(root, root, doc)
}

fn is_json_integer(value: &serde_json::Value) -> bool {
    value.is_i64()
        || value.is_u64()
        || value.as_f64().is_some_and(|n| n.is_finite() && n.fract() == 0.0)
}

fn compare_i128_with_f64(int_val: i128, float_val: f64) -> Option<core::cmp::Ordering> {
    if float_val.is_nan() {
        return None;
    }
    if float_val == 0.0 {
        return Some(int_val.cmp(&0));
    }
    let bits = float_val.to_bits();
    let neg = (bits >> 63) != 0;
    let exp_bits = i32::from(u16::try_from((bits >> 52) & 0x7ff).unwrap_or(0));
    let frac_bits = bits & 0x000f_ffff_ffff_ffff;
    if exp_bits == 0x7ff {
        return Some(if neg { core::cmp::Ordering::Greater } else { core::cmp::Ordering::Less });
    }
    if neg && int_val >= 0 {
        return Some(core::cmp::Ordering::Greater);
    }
    if !neg && int_val <= 0 {
        return Some(core::cmp::Ordering::Less);
    }
    let abs_int = int_val.unsigned_abs();
    if exp_bits == 0 {
        return Some(if neg { core::cmp::Ordering::Less } else { core::cmp::Ordering::Greater });
    }
    let mantissa = u128::from(frac_bits | (1u64 << 52));
    let exp = exp_bits - 1023 - 52;
    let mag_ord = if exp >= 0 {
        let shift = u32::try_from(exp).ok()?;
        if shift >= 75 { core::cmp::Ordering::Less } else { abs_int.cmp(&(mantissa << shift)) }
    } else {
        let rshift = u32::try_from(-exp).ok()?;
        if rshift > 52 {
            core::cmp::Ordering::Greater
        } else {
            let whole = mantissa >> rshift;
            let has_frac = (mantissa & ((1u128 << rshift) - 1)) != 0;
            match abs_int.cmp(&whole) {
                core::cmp::Ordering::Equal if has_frac => core::cmp::Ordering::Less,
                ord => ord,
            }
        }
    };
    Some(if neg { mag_ord.reverse() } else { mag_ord })
}

fn compare_json_numbers(
    lhs: &serde_json::Number,
    rhs: &serde_json::Number,
) -> Option<core::cmp::Ordering> {
    let lhs_int = lhs.as_i64().map(i128::from).or_else(|| lhs.as_u64().map(i128::from));
    let rhs_int = rhs.as_i64().map(i128::from).or_else(|| rhs.as_u64().map(i128::from));
    match (lhs_int, rhs_int) {
        (Some(a), Some(b)) => Some(a.cmp(&b)),
        (Some(a), None) => compare_i128_with_f64(a, rhs.as_f64()?),
        (None, Some(b)) => {
            compare_i128_with_f64(b, lhs.as_f64()?).map(core::cmp::Ordering::reverse)
        }
        (None, None) => lhs.as_f64()?.partial_cmp(&rhs.as_f64()?),
    }
}

fn matches_json_type(type_name: &str, value: &serde_json::Value) -> bool {
    match type_name {
        "object" => value.is_object(),
        "array" => value.is_array(),
        "string" => value.is_string(),
        "integer" => is_json_integer(value),
        "null" => value.is_null(),
        _ => false,
    }
}

fn matches_pattern_id_regex(pattern: &str, text: &str) -> bool {
    if pattern == r"^[\-/-9_a-z]*$" {
        return text.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_' | b'/')
        });
    }
    false
}

fn validate_type_keyword(constraint: &serde_json::Value, value: &serde_json::Value) -> bool {
    if let Some(single) = constraint.as_str() {
        return matches_json_type(single, value);
    }
    constraint.as_array().is_some_and(|types| {
        types.iter().filter_map(serde_json::Value::as_str).any(|t| matches_json_type(t, value))
    })
}

fn validate_scalar_keyword(
    keyword: &str,
    constraint: &serde_json::Value,
    value: &serde_json::Value,
) -> Option<bool> {
    match keyword {
        "$schema" | "$defs" | "title" | "description" | "default" | "format" => Some(true),
        "type" => Some(validate_type_keyword(constraint, value)),
        "enum" => Some(
            constraint
                .as_array()
                .is_some_and(|allowed| allowed.iter().any(|candidate| candidate == value)),
        ),
        "minimum" => Some(match value.as_number() {
            None => true,
            Some(num) => constraint
                .as_number()
                .and_then(|min| compare_json_numbers(num, min))
                .is_some_and(core::cmp::Ordering::is_ge),
        }),
        "maximum" => Some(match value.as_number() {
            None => true,
            Some(num) => constraint
                .as_number()
                .and_then(|max| compare_json_numbers(num, max))
                .is_some_and(core::cmp::Ordering::is_le),
        }),
        "minLength" => Some(match value.as_str() {
            None => true,
            Some(text) => {
                constraint.as_u64().is_some_and(|min| (text.chars().count() as u64) >= min)
            }
        }),
        "maxLength" => Some(match value.as_str() {
            None => true,
            Some(text) => {
                constraint.as_u64().is_some_and(|max| (text.chars().count() as u64) <= max)
            }
        }),
        "pattern" => Some(match value.as_str() {
            None => true,
            Some(text) => {
                constraint.as_str().is_some_and(|pat| matches_pattern_id_regex(pat, text))
            }
        }),
        "minItems" => Some(match value.as_array() {
            None => true,
            Some(items) => constraint.as_u64().is_some_and(|min| (items.len() as u64) >= min),
        }),
        "maxItems" => Some(match value.as_array() {
            None => true,
            Some(items) => constraint.as_u64().is_some_and(|max| (items.len() as u64) <= max),
        }),
        _ => None,
    }
}

fn validate_structural_keyword(
    root: &serde_json::Value,
    obj: &serde_json::Map<String, serde_json::Value>,
    keyword: &str,
    constraint: &serde_json::Value,
    value: &serde_json::Value,
) -> bool {
    match keyword {
        "oneOf" => constraint.as_array().is_some_and(|branches| {
            branches.iter().filter(|branch| validate_node(root, branch, value)).count() == 1
        }),
        "anyOf" => constraint.as_array().is_some_and(|branches| {
            branches.iter().any(|branch| validate_node(root, branch, value))
        }),
        "items" => value
            .as_array()
            .is_none_or(|items| items.iter().all(|item| validate_node(root, constraint, item))),
        "required" => value.as_object().is_none_or(|map| {
            constraint.as_array().is_some_and(|req| {
                req.iter()
                    .filter_map(serde_json::Value::as_str)
                    .all(|field| map.contains_key(field))
            })
        }),
        "properties" => value.as_object().is_none_or(|map| {
            constraint.as_object().is_some_and(|prop_schemas| {
                map.iter().all(|(k, v)| {
                    prop_schemas
                        .get(k)
                        .is_none_or(|prop_schema| validate_node(root, prop_schema, v))
                })
            })
        }),
        "additionalProperties" => value.as_object().is_none_or(|map| {
            if constraint != &serde_json::Value::Bool(false) {
                return true;
            }
            let prop_schemas = obj.get("properties").and_then(serde_json::Value::as_object);
            map.keys().all(|k| prop_schemas.is_some_and(|props| props.contains_key(k)))
        }),
        _ => false,
    }
}

fn validate_node(
    root: &serde_json::Value,
    schema: &serde_json::Value,
    value: &serde_json::Value,
) -> bool {
    if let Some(flag) = schema.as_bool() {
        return flag;
    }
    let Some(obj) = schema.as_object() else {
        return false;
    };

    if let Some(ref_path) = obj.get("$ref").and_then(serde_json::Value::as_str) {
        let Some(def_name) = ref_path.strip_prefix("#/$defs/") else {
            return false;
        };
        let Some(target) = root
            .get("$defs")
            .and_then(serde_json::Value::as_object)
            .and_then(|defs| defs.get(def_name))
        else {
            return false;
        };
        return validate_node(root, target, value);
    }

    obj.iter().all(|(keyword, constraint)| {
        validate_scalar_keyword(keyword, constraint, value)
            .unwrap_or_else(|| validate_structural_keyword(root, obj, keyword, constraint, value))
    })
}

fn node_allows_null(node: &serde_json::Value) -> bool {
    node.as_object().is_some_and(|map| {
        map.get("type").is_some_and(|ty| {
            ty.as_str() == Some("null")
                || ty
                    .as_array()
                    .is_some_and(|arr| arr.iter().any(|item| item.as_str() == Some("null")))
        }) || map
            .get("anyOf")
            .and_then(serde_json::Value::as_array)
            .is_some_and(|branches| branches.iter().any(node_allows_null))
    })
}

fn assert_no_double_null_wrapping(node: &serde_json::Value, path: &str) {
    if let Some(branches) = node.get("anyOf").and_then(serde_json::Value::as_array) {
        let null_allowing = branches.iter().filter(|b| node_allows_null(b)).count();
        assert!(null_allowing <= 1, "double-wrapped nullability in `anyOf` at {path}: {node}");
    }
}

fn assert_openai_strict_node(
    root_defs: &serde_json::Map<String, serde_json::Value>,
    node: &serde_json::Value,
    is_root: bool,
    path: &str,
) {
    match node {
        serde_json::Value::Object(map) => {
            if !is_root {
                assert!(!map.contains_key("$defs"), "nested $defs forbidden at {path}");
            }
            for forbidden in [
                "$schema",
                "oneOf",
                "default",
                "minLength",
                "maxLength",
                "minItems",
                "maxItems",
                "minimum",
                "maximum",
                "pattern",
            ] {
                assert!(
                    !map.contains_key(forbidden),
                    "`{forbidden}` forbidden in OpenAI strict schema at {path}"
                );
            }
            assert_no_double_null_wrapping(node, path);
            if let Some(ref_str) = map.get("$ref").and_then(serde_json::Value::as_str) {
                assert_eq!(map.len(), 1, "$ref must have no siblings at {path}");
                let target = ref_str.strip_prefix("#/$defs/");
                assert!(
                    target.is_some_and(|name| root_defs.contains_key(name)),
                    "unresolved $ref `{ref_str}` at {path}"
                );
            }
            if let Some(props) = map.get("properties").and_then(serde_json::Value::as_object) {
                assert_eq!(
                    map.get("additionalProperties"),
                    Some(&serde_json::Value::Bool(false)),
                    "additionalProperties: false required at {path}"
                );
                let required: Vec<&str> = map
                    .get("required")
                    .and_then(serde_json::Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(serde_json::Value::as_str)
                    .collect();
                let expected: Vec<&str> = props.keys().map(String::as_str).collect();
                assert_eq!(required, expected, "all properties must be required at {path}");
                for (prop_name, prop_schema) in props {
                    assert_openai_strict_node(
                        root_defs,
                        prop_schema,
                        false,
                        &format!("{path}.properties.{prop_name}"),
                    );
                }
            }
            if is_root && let Some(defs) = map.get("$defs").and_then(serde_json::Value::as_object) {
                for (def_name, def_schema) in defs {
                    assert_openai_strict_node(
                        root_defs,
                        def_schema,
                        false,
                        &format!("$defs.{def_name}"),
                    );
                }
            }
            if let Some(any_of) = map.get("anyOf").and_then(serde_json::Value::as_array) {
                for (idx, branch) in any_of.iter().enumerate() {
                    assert_openai_strict_node(
                        root_defs,
                        branch,
                        false,
                        &format!("{path}.anyOf[{idx}]"),
                    );
                }
            }
            if let Some(items) = map.get("items") {
                assert_openai_strict_node(root_defs, items, false, &format!("{path}.items"));
            }
        }
        serde_json::Value::Array(items) => {
            for (idx, item) in items.iter().enumerate() {
                assert_openai_strict_node(root_defs, item, false, &format!("{path}[{idx}]"));
            }
        }
        _ => {}
    }
}

/// Recursively verify every `OpenAI` strict-mode JSON Schema structural invariant
/// and nullability guarantee on `strict`.
pub(crate) fn assert_openai_strict_schema_tree(strict: &serde_json::Value) {
    assert_eq!(strict.get("type").and_then(serde_json::Value::as_str), Some("object"));
    let defs = strict.get("$defs").and_then(serde_json::Value::as_object);
    assert!(defs.is_some(), "expected root `$defs` map in strict schema");
    if let Some(defs_map) = defs {
        assert_openai_strict_node(defs_map, strict, true, "root");
    }

    for ptr in [
        "/properties/expansion",
        "/$defs/ExpansionDto/anyOf/0/properties/PatternRef/properties/version",
        "/$defs/InputPort/properties/guard",
    ] {
        let prop_node = strict.pointer(ptr);
        assert!(prop_node.is_some_and(node_allows_null), "expected nullable field at {ptr}");
        if let Some(node) = prop_node {
            assert_no_double_null_wrapping(node, ptr);
        }
    }
}

/// Reader that always yields an `io::Error` so black-box tests can exercise
/// `serde_json::error::Category::Io` through `serde_json::from_reader`.
pub(crate) struct FailingReader;

impl std::io::Read for FailingReader {
    fn read(&mut self, _buf: &mut [u8]) -> std::io::Result<usize> {
        Err(std::io::Error::other("simulated reader failure"))
    }
}

/// Single-entry map deserializer yielding `{"InlineWorkflow": <inner>}` so
/// black-box tests can feed arbitrary Serde `Deserializer` values (such as
/// `BytesDeserializer` or `F64Deserializer(f64::NAN)`) through public
/// `ExpansionDto::deserialize`.
pub(crate) struct InlineWorkflowEnvelopeDeserializer<D> {
    value: Option<D>,
}

impl<D> InlineWorkflowEnvelopeDeserializer<D> {
    pub(crate) const fn new(value: D) -> Self {
        Self { value: Some(value) }
    }
}

impl<'de, D> MapAccess<'de> for InlineWorkflowEnvelopeDeserializer<D>
where
    D: Deserializer<'de, Error = serde::de::value::Error>,
{
    type Error = serde::de::value::Error;

    fn next_key_seed<K>(&mut self, seed: K) -> Result<Option<K::Value>, Self::Error>
    where
        K: serde::de::DeserializeSeed<'de>,
    {
        if self.value.is_some() {
            seed.deserialize(serde::de::value::StrDeserializer::new("InlineWorkflow")).map(Some)
        } else {
            Ok(None)
        }
    }

    fn next_value_seed<V>(&mut self, seed: V) -> Result<V::Value, Self::Error>
    where
        V: serde::de::DeserializeSeed<'de>,
    {
        let inner = self
            .value
            .take()
            .ok_or_else(|| serde::de::Error::custom("missing inline workflow value"))?;
        seed.deserialize(inner)
    }
}

impl<'de, D> Deserializer<'de> for InlineWorkflowEnvelopeDeserializer<D>
where
    D: Deserializer<'de, Error = serde::de::value::Error>,
{
    type Error = serde::de::value::Error;

    fn deserialize_any<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        visitor.visit_map(self)
    }

    serde::forward_to_deserialize_any! {
        bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string
        bytes byte_buf option unit unit_struct newtype_struct seq tuple
        tuple_struct map struct enum identifier ignored_any
    }
}
