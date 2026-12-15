//! Regression tests for generic `Pattern` `JsonSchema` identity and closed-schema export.

#![forbid(unsafe_code)]
#![cfg(feature = "schemars")]

use schemars::JsonSchema;
use serde_json::{Map, Value, json};
#[cfg(all(feature = "serde", feature = "routing"))]
use symbiote_atlas::builtin_sdlc_patterns;
use symbiote_atlas::{Pattern, pattern_json_schema};
#[cfg(feature = "routing")]
use symbiote_atlas::{WorkflowAction, WorkflowCostSummary};
use symbiote_petri::GuardTag;

fn resolve_def<'a>(root: &'a Value, reference: &str) -> Option<&'a Value> {
    if reference == "#" {
        return Some(root);
    }
    let name = reference.strip_prefix("#/$defs/")?;
    root.get("$defs")?.get(name)
}

fn type_matches(value: &Value, expected: &str) -> bool {
    match expected {
        "null" => value.is_null(),
        "boolean" => value.is_boolean(),
        "integer" => value.is_i64() || value.is_u64(),
        "number" => value.is_number(),
        "string" => value.is_string(),
        "array" => value.is_array(),
        "object" => value.is_object(),
        _ => false,
    }
}

fn validate_array(root: &Value, obj: &Map<String, Value>, arr: &[Value]) -> bool {
    if let Some(min_items) = obj.get("minItems").and_then(Value::as_u64)
        && (arr.len() as u64) < min_items
    {
        return false;
    }
    if let Some(max_items) = obj.get("maxItems").and_then(Value::as_u64)
        && (arr.len() as u64) > max_items
    {
        return false;
    }
    let prefix = obj.get("prefixItems").and_then(Value::as_array);
    for (idx, item) in arr.iter().enumerate() {
        if let Some(prefix_schema) = prefix.and_then(|list| list.get(idx)) {
            if !validate_against(root, prefix_schema, item) {
                return false;
            }
        } else if let Some(items_schema) = obj.get("items")
            && !validate_against(root, items_schema, item)
        {
            return false;
        }
    }
    true
}

fn validate_object(root: &Value, obj: &Map<String, Value>, map: &Map<String, Value>) -> bool {
    if let Some(required) = obj.get("required").and_then(Value::as_array) {
        for req in required.iter().filter_map(Value::as_str) {
            if !map.contains_key(req) {
                return false;
            }
        }
    }
    let props = obj.get("properties").and_then(Value::as_object);
    let additional = obj.get("additionalProperties");
    for (key, val) in map {
        if let Some(prop_schema) = props.and_then(|p| p.get(key)) {
            if !validate_against(root, prop_schema, val) {
                return false;
            }
        } else if let Some(add_schema) = additional
            && !validate_against(root, add_schema, val)
        {
            return false;
        }
    }
    true
}

fn validate_scalars(obj: &Map<String, Value>, instance: &Value) -> bool {
    if let Some(ty) = obj.get("type") {
        let matched = match ty {
            Value::String(single) => type_matches(instance, single),
            Value::Array(items) => {
                items.iter().filter_map(Value::as_str).any(|t| type_matches(instance, t))
            }
            _ => false,
        };
        if !matched {
            return false;
        }
    }
    if let Some(const_val) = obj.get("const")
        && instance != const_val
    {
        return false;
    }
    if let Some(enum_vals) = obj.get("enum").and_then(Value::as_array)
        && !enum_vals.iter().any(|candidate| candidate == instance)
    {
        return false;
    }
    if let Some(n) = instance.as_f64() {
        if let Some(min) = obj.get("minimum").and_then(Value::as_f64)
            && n < min
        {
            return false;
        }
        if let Some(max) = obj.get("maximum").and_then(Value::as_f64)
            && n > max
        {
            return false;
        }
    }
    if let Some(s) = instance.as_str() {
        let len = s.chars().count() as u64;
        if let Some(min_len) = obj.get("minLength").and_then(Value::as_u64)
            && len < min_len
        {
            return false;
        }
        if let Some(max_len) = obj.get("maxLength").and_then(Value::as_u64)
            && len > max_len
        {
            return false;
        }
    }
    true
}

fn validate_against(root: &Value, schema: &Value, instance: &Value) -> bool {
    if let Some(allowed) = schema.as_bool() {
        return allowed;
    }
    let Some(obj) = schema.as_object() else {
        return false;
    };

    if let Some(reference) = obj.get("$ref").and_then(Value::as_str) {
        let Some(target) = resolve_def(root, reference) else {
            return false;
        };
        if !validate_against(root, target, instance) {
            return false;
        }
    }
    if !validate_scalars(obj, instance) {
        return false;
    }
    if let Some(one_of) = obj.get("oneOf").and_then(Value::as_array)
        && one_of.iter().filter(|branch| validate_against(root, branch, instance)).count() != 1
    {
        return false;
    }
    if let Some(any_of) = obj.get("anyOf").and_then(Value::as_array)
        && !any_of.iter().any(|branch| validate_against(root, branch, instance))
    {
        return false;
    }
    if let Some(all_of) = obj.get("allOf").and_then(Value::as_array)
        && !all_of.iter().all(|branch| validate_against(root, branch, instance))
    {
        return false;
    }
    if let Some(arr) = instance.as_array()
        && !validate_array(root, obj, arr)
    {
        return false;
    }
    if let Some(map) = instance.as_object()
        && !validate_object(root, obj, map)
    {
        return false;
    }
    true
}

fn validate_schema(schema: &schemars::Schema, instance: &Value) -> bool {
    let root = schema.as_value();
    validate_against(root, root, instance)
}

fn sample_pattern_json(action: &Value, guard: Option<&Value>) -> Value {
    let input = match guard {
        Some(g) => json!({"place": 1, "kind": "dependency", "guard": g}),
        None => json!({"place": 1, "kind": "dependency"}),
    };
    json!({
        "id": "core/step",
        "version": 1,
        "workflow": {
            "net": {
                "places": [1, 2],
                "transitions": [{
                    "id": 1,
                    "inputs": [input],
                    "outputs": [2],
                    "body": {"Atomic": action}
                }]
            },
            "entry": 1,
            "exit": 2,
            "terminals": []
        }
    })
}

#[test]
fn generic_pattern_has_distinct_schema_ids_across_action_and_guard_params() {
    assert_ne!(
        <Pattern<String, GuardTag> as JsonSchema>::schema_id(),
        <Pattern<u16, GuardTag> as JsonSchema>::schema_id()
    );
    assert_ne!(
        <Pattern<u16, GuardTag> as JsonSchema>::schema_id(),
        <Pattern<u16, bool> as JsonSchema>::schema_id()
    );

    let single = pattern_json_schema::<String, GuardTag>();
    assert_eq!(single.as_value().get("title").and_then(Value::as_str), Some("Pattern"));
    assert!(
        single
            .as_value()
            .get("$defs")
            .and_then(Value::as_object)
            .is_some_and(|defs| defs.contains_key("WorkflowNet"))
    );
}

#[test]
fn mixed_pattern_pairs_generate_distinct_defs_and_validate_both_orders() {
    let str_pat = sample_pattern_json(&json!("work"), None);
    let num_pat = sample_pattern_json(&json!(7), None);

    let str_first = schemars::schema_for!((Pattern<String>, Pattern<u16>));
    let prefix = str_first.as_value().get("prefixItems").and_then(Value::as_array);
    assert_eq!(prefix.map(Vec::len), Some(2));
    assert_ne!(
        prefix.and_then(|p| p.first()).and_then(|s| s.get("$ref")),
        prefix.and_then(|p| p.get(1)).and_then(|s| s.get("$ref")),
    );
    assert!(validate_schema(&str_first, &json!([str_pat, num_pat])));
    assert!(!validate_schema(&str_first, &json!([str_pat, str_pat])));
    assert!(!validate_schema(&str_first, &json!([num_pat, num_pat])));

    let num_first = schemars::schema_for!((Pattern<u16>, Pattern<String>));
    let rev_prefix = num_first.as_value().get("prefixItems").and_then(Value::as_array);
    assert_eq!(rev_prefix.map(Vec::len), Some(2));
    assert_ne!(
        rev_prefix.and_then(|p| p.first()).and_then(|s| s.get("$ref")),
        rev_prefix.and_then(|p| p.get(1)).and_then(|s| s.get("$ref")),
    );
    assert!(validate_schema(&num_first, &json!([num_pat, str_pat])));
    assert!(!validate_schema(&num_first, &json!([num_pat, num_pat])));
    assert!(!validate_schema(&num_first, &json!([str_pat, str_pat])));

    let guard_pair = schemars::schema_for!((Pattern<u16, GuardTag>, Pattern<u16, bool>));
    let tag_pat = sample_pattern_json(&json!(7), Some(&json!(1)));
    let bool_pat = sample_pattern_json(&json!(7), Some(&json!(true)));
    assert!(validate_schema(&guard_pair, &json!([tag_pat, bool_pat])));
    assert!(!validate_schema(&guard_pair, &json!([tag_pat, tag_pat])));
    assert!(!validate_schema(&guard_pair, &json!([bool_pat, bool_pat])));

    #[cfg(feature = "serde")]
    {
        type StrNum = (Pattern<String>, Pattern<u16>);
        type NumStr = (Pattern<u16>, Pattern<String>);
        type GuardMix = (Pattern<u16, GuardTag>, Pattern<u16, bool>);
        assert!(serde_json::from_value::<StrNum>(json!([str_pat, num_pat])).is_ok());
        assert!(serde_json::from_value::<StrNum>(json!([str_pat, str_pat])).is_err());
        assert!(serde_json::from_value::<NumStr>(json!([num_pat, str_pat])).is_ok());
        assert!(serde_json::from_value::<NumStr>(json!([num_pat, num_pat])).is_err());
        assert!(serde_json::from_value::<GuardMix>(json!([tag_pat, bool_pat])).is_ok());
        assert!(serde_json::from_value::<GuardMix>(json!([tag_pat, tag_pat])).is_err());
    }
}

#[derive(Debug, Clone, PartialEq, Eq, schemars::JsonSchema)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[allow(dead_code, reason = "tuple fields exist for JsonSchema schema_id collision tests")]
struct Men(String);

#[derive(Debug, Clone, PartialEq, Eq, schemars::JsonSchema)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[allow(dead_code, reason = "tuple fields exist for JsonSchema schema_id collision tests")]
struct Menu(u16);

#[test]
fn delimiter_free_concatenation_pattern_pair_has_distinct_defs_and_validates() {
    assert_ne!(
        <Pattern<Men, u16> as JsonSchema>::schema_id(),
        <Pattern<Menu, i16> as JsonSchema>::schema_id()
    );

    let pair = schemars::schema_for!((Pattern<Men, u16>, Pattern<Menu, i16>));
    let prefix = pair.as_value().get("prefixItems").and_then(Value::as_array);
    assert_eq!(prefix.map(Vec::len), Some(2));
    assert_ne!(
        prefix.and_then(|p| p.first()).and_then(|s| s.get("$ref")),
        prefix.and_then(|p| p.get(1)).and_then(|s| s.get("$ref")),
    );

    let first_pat = sample_pattern_json(&json!("alpha"), Some(&json!(42)));
    let second_pat = sample_pattern_json(&json!(7), Some(&json!(-3)));
    assert!(validate_schema(&pair, &json!([first_pat, second_pat])));
    assert!(!validate_schema(&pair, &json!([first_pat, first_pat])));
    assert!(!validate_schema(&pair, &json!([second_pat, second_pat])));
}

#[test]
fn pattern_and_nested_object_schemas_close_additional_properties_without_serde() {
    let schema = pattern_json_schema::<String, GuardTag>();
    let root = schema.as_value();
    assert_eq!(root.get("additionalProperties").and_then(Value::as_bool), Some(false));

    let defs = root.get("$defs").and_then(Value::as_object);
    for def_name in ["InputPort", "PetriNet", "Transition", "WorkflowNet"] {
        assert_eq!(
            defs.and_then(|m| m.get(def_name))
                .and_then(|s| s.get("additionalProperties"))
                .and_then(Value::as_bool),
            Some(false),
            "expected additionalProperties: false on $defs/{def_name}"
        );
    }

    let valid = sample_pattern_json(&json!("work"), None);
    assert!(validate_schema(&schema, &valid));

    let mut top_extra = valid.clone();
    if let Some(obj) = top_extra.as_object_mut() {
        drop(obj.insert("extra".to_owned(), json!(true)));
    }
    assert!(!validate_schema(&schema, &top_extra));

    let mut nested_extra = valid;
    if let Some(port) = nested_extra.pointer_mut("/workflow/net/transitions/0/inputs/0")
        && let Some(obj) = port.as_object_mut()
    {
        drop(obj.insert("extra".to_owned(), json!(true)));
    }
    assert!(!validate_schema(&schema, &nested_extra));
}

#[cfg(feature = "routing")]
#[test]
fn workflow_action_pattern_schema_validates_native_and_llm_and_rejects_extra_fields() {
    let schema = pattern_json_schema::<WorkflowAction, GuardTag>();
    let native = sample_pattern_json(
        &json!({"kind": "native", "label": "format-check", "operation": "format_check"}),
        None,
    );
    let llm = sample_pattern_json(
        &json!({"kind": "llm", "label": "implement", "capability": "implement"}),
        None,
    );
    assert!(validate_schema(&schema, &native));
    assert!(validate_schema(&schema, &llm));

    let native_with_model = sample_pattern_json(
        &json!({
            "kind": "native",
            "label": "format-check",
            "operation": "format_check",
            "model": "gpt-5.4"
        }),
        None,
    );
    assert!(!validate_schema(&schema, &native_with_model));

    let llm_with_operation = sample_pattern_json(
        &json!({
            "kind": "llm",
            "label": "implement",
            "capability": "implement",
            "operation": "format_check"
        }),
        None,
    );
    assert!(!validate_schema(&schema, &llm_with_operation));

    #[cfg(feature = "serde")]
    {
        for pattern in builtin_sdlc_patterns() {
            let encoded = serde_json::to_value(&pattern);
            assert!(
                encoded.is_ok_and(|val| validate_schema(&schema, &val)),
                "built-in SDLC pattern `{}` must satisfy closed WorkflowAction Pattern JSON Schema",
                pattern.id().as_str()
            );
        }
    }
}

struct CommaLeftAction;
impl JsonSchema for CommaLeftAction {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        std::borrow::Cow::Borrowed("CommaLeftAction")
    }
    fn schema_id() -> std::borrow::Cow<'static, str> {
        std::borrow::Cow::Borrowed("X, Y")
    }
    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        String::json_schema(generator)
    }
}

struct CommaRightGuard;
impl JsonSchema for CommaRightGuard {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        std::borrow::Cow::Borrowed("CommaRightGuard")
    }
    fn schema_id() -> std::borrow::Cow<'static, str> {
        std::borrow::Cow::Borrowed("Y, Z")
    }
    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        bool::json_schema(generator)
    }
}

struct FramedLeftAction;
impl JsonSchema for FramedLeftAction {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        std::borrow::Cow::Borrowed("FramedLeftAction")
    }
    fn schema_id() -> std::borrow::Cow<'static, str> {
        std::borrow::Cow::Borrowed("1:X, 1:Y")
    }
    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        String::json_schema(generator)
    }
}

struct FramedRightGuard;
impl JsonSchema for FramedRightGuard {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        std::borrow::Cow::Borrowed("FramedRightGuard")
    }
    fn schema_id() -> std::borrow::Cow<'static, str> {
        std::borrow::Cow::Borrowed("1:Y, 1:Z")
    }
    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        bool::json_schema(generator)
    }
}

struct PlainAtomX;
impl JsonSchema for PlainAtomX {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        std::borrow::Cow::Borrowed("PlainAtomX")
    }
    fn schema_id() -> std::borrow::Cow<'static, str> {
        std::borrow::Cow::Borrowed("X")
    }
    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        u16::json_schema(generator)
    }
}

struct PlainAtomZ;
impl JsonSchema for PlainAtomZ {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        std::borrow::Cow::Borrowed("PlainAtomZ")
    }
    fn schema_id() -> std::borrow::Cow<'static, str> {
        std::borrow::Cow::Borrowed("Z")
    }
    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        u16::json_schema(generator)
    }
}

/// Bound to `spec/features/atlas.feature` (`@ATLAS-20`).
#[test]
fn atlas_20_pattern_length_prefixed_schema_id_prevents_delimiter_collisions() {
    assert_eq!(
        <Pattern<CommaLeftAction, PlainAtomZ> as JsonSchema>::schema_id().as_ref(),
        "symbiote_atlas::pattern::Pattern<4:X, Y, 1:Z>"
    );
    assert_eq!(
        <Pattern<PlainAtomX, CommaRightGuard> as JsonSchema>::schema_id().as_ref(),
        "symbiote_atlas::pattern::Pattern<1:X, 4:Y, Z>"
    );
    assert_ne!(
        <Pattern<CommaLeftAction, PlainAtomZ> as JsonSchema>::schema_id(),
        <Pattern<PlainAtomX, CommaRightGuard> as JsonSchema>::schema_id()
    );
    assert_ne!(
        <Pattern<FramedLeftAction, PlainAtomZ> as JsonSchema>::schema_id(),
        <Pattern<PlainAtomX, FramedRightGuard> as JsonSchema>::schema_id()
    );

    let first_pat = sample_pattern_json(&json!("alpha"), Some(&json!(1)));
    let second_pat = sample_pattern_json(&json!(7), Some(&json!(true)));

    let comma_pair = schemars::schema_for!((
        Pattern<CommaLeftAction, PlainAtomZ>,
        Pattern<PlainAtomX, CommaRightGuard>
    ));
    assert!(validate_schema(&comma_pair, &json!([first_pat, second_pat])));
    assert!(!validate_schema(&comma_pair, &json!([first_pat, first_pat])));
    assert!(!validate_schema(&comma_pair, &json!([second_pat, second_pat])));

    let framed_pair = schemars::schema_for!((
        Pattern<FramedLeftAction, PlainAtomZ>,
        Pattern<PlainAtomX, FramedRightGuard>
    ));
    assert!(validate_schema(&framed_pair, &json!([first_pat, second_pat])));
    assert!(!validate_schema(&framed_pair, &json!([first_pat, first_pat])));
    assert!(!validate_schema(&framed_pair, &json!([second_pat, second_pat])));
}

#[cfg(feature = "routing")]
#[test]
fn workflow_cost_summary_schema_enforces_zero_budget_coupling_and_documents_arithmetic_boundary() {
    let schema = schemars::schema_for!(WorkflowCostSummary);

    let pure_native = json!({
        "native_transitions": 2,
        "llm_transitions": 0,
        "total_transitions": 2,
        "max_llm_token_budget": 0
    });
    let mixed = json!({
        "native_transitions": 2,
        "llm_transitions": 1,
        "total_transitions": 3,
        "max_llm_token_budget": 64_000
    });
    assert!(validate_schema(&schema, &pure_native));
    assert!(validate_schema(&schema, &mixed));

    let zero_llm_nonzero_budget = json!({
        "native_transitions": 2,
        "llm_transitions": 0,
        "total_transitions": 2,
        "max_llm_token_budget": 10
    });
    let positive_llm_zero_budget = json!({
        "native_transitions": 0,
        "llm_transitions": 1,
        "total_transitions": 1,
        "max_llm_token_budget": 0
    });
    let positive_llm_zero_total = json!({
        "native_transitions": 0,
        "llm_transitions": 1,
        "total_transitions": 0,
        "max_llm_token_budget": 100
    });
    let extra_field = json!({
        "native_transitions": 0,
        "llm_transitions": 0,
        "total_transitions": 0,
        "max_llm_token_budget": 0,
        "extra": true
    });
    assert!(!validate_schema(&schema, &zero_llm_nonzero_budget));
    assert!(!validate_schema(&schema, &positive_llm_zero_budget));
    assert!(!validate_schema(&schema, &positive_llm_zero_total));
    assert!(!validate_schema(&schema, &extra_field));

    // Arithmetic cross-field equality (`native + llm == total`) is beyond static
    // JSON Schema Draft 2020-12 and is rejected at domain/Serde deserialization.
    let arithmetic_mismatch = json!({
        "native_transitions": 2,
        "llm_transitions": 1,
        "total_transitions": 9,
        "max_llm_token_budget": 100
    });
    assert!(validate_schema(&schema, &arithmetic_mismatch));
    #[cfg(feature = "serde")]
    {
        assert!(serde_json::from_value::<WorkflowCostSummary>(pure_native).is_ok());
        assert!(serde_json::from_value::<WorkflowCostSummary>(mixed).is_ok());
        assert!(serde_json::from_value::<WorkflowCostSummary>(zero_llm_nonzero_budget).is_err());
        assert!(serde_json::from_value::<WorkflowCostSummary>(positive_llm_zero_budget).is_err());
        assert!(serde_json::from_value::<WorkflowCostSummary>(positive_llm_zero_total).is_err());
        assert!(serde_json::from_value::<WorkflowCostSummary>(extra_field).is_err());
        assert!(serde_json::from_value::<WorkflowCostSummary>(arithmetic_mismatch).is_err());
    }
}
