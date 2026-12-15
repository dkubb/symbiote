//! Regression tests for generic `JsonSchema` identity and schema closure in `symbiote-petri`.

#![forbid(unsafe_code)]
#![cfg(feature = "schemars")]

use schemars::JsonSchema;
use serde_json::{Map, Value, json};
use symbiote_petri::{
    ColoredToken, GuardTag, InputPort, MAX_INPUT_PORTS, MAX_OUTPUT_PLACES, MAX_PLACES,
    MAX_TRANSITIONS, PetriNet, Transition, TransitionBody, WorkflowNet,
};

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

fn sample_input_port_json(guard: Option<&Value>) -> Value {
    match guard {
        Some(g) => json!({"place": 1, "kind": "dependency", "guard": g}),
        None => json!({"place": 1, "kind": "dependency"}),
    }
}

fn sample_transition_json(action: &Value, guard: Option<&Value>) -> Value {
    json!({
        "id": 1,
        "inputs": [sample_input_port_json(guard)],
        "outputs": [2],
        "body": {"Atomic": action}
    })
}

fn sample_petri_net_json(action: &Value, guard: Option<&Value>) -> Value {
    json!({
        "places": [1, 2],
        "transitions": [sample_transition_json(action, guard)]
    })
}

fn sample_workflow_json(action: &Value, guard: Option<&Value>) -> Value {
    json!({
        "net": sample_petri_net_json(action, guard),
        "entry": 1,
        "exit": 2,
        "terminals": []
    })
}

#[test]
fn generic_petri_types_have_distinct_schema_ids_across_action_and_guard_params() {
    assert_ne!(
        <Transition<String, GuardTag> as JsonSchema>::schema_id(),
        <Transition<u16, GuardTag> as JsonSchema>::schema_id()
    );
    assert_ne!(
        <Transition<u16, GuardTag> as JsonSchema>::schema_id(),
        <Transition<u16, bool> as JsonSchema>::schema_id()
    );

    assert_ne!(
        <PetriNet<String, GuardTag> as JsonSchema>::schema_id(),
        <PetriNet<u16, GuardTag> as JsonSchema>::schema_id()
    );
    assert_ne!(
        <PetriNet<u16, GuardTag> as JsonSchema>::schema_id(),
        <PetriNet<u16, bool> as JsonSchema>::schema_id()
    );

    assert_ne!(
        <WorkflowNet<String, GuardTag> as JsonSchema>::schema_id(),
        <WorkflowNet<u16, GuardTag> as JsonSchema>::schema_id()
    );
    assert_ne!(
        <WorkflowNet<u16, GuardTag> as JsonSchema>::schema_id(),
        <WorkflowNet<u16, bool> as JsonSchema>::schema_id()
    );
}

#[test]
fn mixed_transition_pairs_generate_distinct_defs_and_validate_both_orders() {
    let str_tr = sample_transition_json(&json!("work"), None);
    let num_tr = sample_transition_json(&json!(7), None);

    let str_first = schemars::schema_for!((Transition<String>, Transition<u16>));
    let prefix = str_first.as_value().get("prefixItems").and_then(Value::as_array);
    assert_eq!(prefix.map(Vec::len), Some(2));
    assert_ne!(
        prefix.and_then(|p| p.first()).and_then(|s| s.get("$ref")),
        prefix.and_then(|p| p.get(1)).and_then(|s| s.get("$ref")),
    );
    assert!(validate_schema(&str_first, &json!([str_tr, num_tr])));
    assert!(!validate_schema(&str_first, &json!([str_tr, str_tr])));
    assert!(!validate_schema(&str_first, &json!([num_tr, num_tr])));

    let num_first = schemars::schema_for!((Transition<u16>, Transition<String>));
    assert!(validate_schema(&num_first, &json!([num_tr, str_tr])));
    assert!(!validate_schema(&num_first, &json!([num_tr, num_tr])));
    assert!(!validate_schema(&num_first, &json!([str_tr, str_tr])));

    let guard_pair = schemars::schema_for!((Transition<u16, GuardTag>, Transition<u16, bool>));
    let tag_tr = sample_transition_json(&json!(7), Some(&json!(1)));
    let bool_tr = sample_transition_json(&json!(7), Some(&json!(true)));
    assert!(validate_schema(&guard_pair, &json!([tag_tr, bool_tr])));
    assert!(!validate_schema(&guard_pair, &json!([tag_tr, tag_tr])));
    assert!(!validate_schema(&guard_pair, &json!([bool_tr, bool_tr])));

    #[cfg(feature = "serde")]
    {
        type StrNum = (Transition<String>, Transition<u16>);
        type NumStr = (Transition<u16>, Transition<String>);
        type GuardMix = (Transition<u16, GuardTag>, Transition<u16, bool>);
        assert!(serde_json::from_value::<StrNum>(json!([str_tr, num_tr])).is_ok());
        assert!(serde_json::from_value::<StrNum>(json!([str_tr, str_tr])).is_err());
        assert!(serde_json::from_value::<NumStr>(json!([num_tr, str_tr])).is_ok());
        assert!(serde_json::from_value::<GuardMix>(json!([tag_tr, bool_tr])).is_ok());
        assert!(serde_json::from_value::<GuardMix>(json!([tag_tr, tag_tr])).is_err());
    }
}

#[test]
fn mixed_petri_net_pairs_generate_distinct_defs_and_validate_both_orders() {
    let str_net = sample_petri_net_json(&json!("work"), None);
    let num_net = sample_petri_net_json(&json!(7), None);

    let str_first = schemars::schema_for!((PetriNet<String>, PetriNet<u16>));
    let prefix = str_first.as_value().get("prefixItems").and_then(Value::as_array);
    assert_eq!(prefix.map(Vec::len), Some(2));
    assert_ne!(
        prefix.and_then(|p| p.first()).and_then(|s| s.get("$ref")),
        prefix.and_then(|p| p.get(1)).and_then(|s| s.get("$ref")),
    );
    assert!(validate_schema(&str_first, &json!([str_net, num_net])));
    assert!(!validate_schema(&str_first, &json!([str_net, str_net])));
    assert!(!validate_schema(&str_first, &json!([num_net, num_net])));

    let num_first = schemars::schema_for!((PetriNet<u16>, PetriNet<String>));
    assert!(validate_schema(&num_first, &json!([num_net, str_net])));
    assert!(!validate_schema(&num_first, &json!([num_net, num_net])));
    assert!(!validate_schema(&num_first, &json!([str_net, str_net])));

    let guard_pair = schemars::schema_for!((PetriNet<u16, GuardTag>, PetriNet<u16, bool>));
    let tag_net = sample_petri_net_json(&json!(7), Some(&json!(1)));
    let bool_net = sample_petri_net_json(&json!(7), Some(&json!(true)));
    assert!(validate_schema(&guard_pair, &json!([tag_net, bool_net])));
    assert!(!validate_schema(&guard_pair, &json!([tag_net, tag_net])));
    assert!(!validate_schema(&guard_pair, &json!([bool_net, bool_net])));

    #[cfg(feature = "serde")]
    {
        type StrNum = (PetriNet<String>, PetriNet<u16>);
        type NumStr = (PetriNet<u16>, PetriNet<String>);
        type GuardMix = (PetriNet<u16, GuardTag>, PetriNet<u16, bool>);
        assert!(serde_json::from_value::<StrNum>(json!([str_net, num_net])).is_ok());
        assert!(serde_json::from_value::<StrNum>(json!([str_net, str_net])).is_err());
        assert!(serde_json::from_value::<NumStr>(json!([num_net, str_net])).is_ok());
        assert!(serde_json::from_value::<GuardMix>(json!([tag_net, bool_net])).is_ok());
        assert!(serde_json::from_value::<GuardMix>(json!([tag_net, tag_net])).is_err());
    }
}

#[test]
fn mixed_workflow_net_pairs_generate_distinct_defs_and_validate_both_orders() {
    let str_wf = sample_workflow_json(&json!("work"), None);
    let num_wf = sample_workflow_json(&json!(7), None);

    let str_first = schemars::schema_for!((WorkflowNet<String>, WorkflowNet<u16>));
    let prefix = str_first.as_value().get("prefixItems").and_then(Value::as_array);
    assert_eq!(prefix.map(Vec::len), Some(2));
    assert_ne!(
        prefix.and_then(|p| p.first()).and_then(|s| s.get("$ref")),
        prefix.and_then(|p| p.get(1)).and_then(|s| s.get("$ref")),
    );
    assert!(validate_schema(&str_first, &json!([str_wf, num_wf])));
    assert!(!validate_schema(&str_first, &json!([str_wf, str_wf])));
    assert!(!validate_schema(&str_first, &json!([num_wf, num_wf])));

    let num_first = schemars::schema_for!((WorkflowNet<u16>, WorkflowNet<String>));
    assert!(validate_schema(&num_first, &json!([num_wf, str_wf])));
    assert!(!validate_schema(&num_first, &json!([num_wf, num_wf])));
    assert!(!validate_schema(&num_first, &json!([str_wf, str_wf])));

    let guard_pair = schemars::schema_for!((WorkflowNet<u16, GuardTag>, WorkflowNet<u16, bool>));
    let tag_wf = sample_workflow_json(&json!(7), Some(&json!(1)));
    let bool_wf = sample_workflow_json(&json!(7), Some(&json!(true)));
    assert!(validate_schema(&guard_pair, &json!([tag_wf, bool_wf])));
    assert!(!validate_schema(&guard_pair, &json!([tag_wf, tag_wf])));
    assert!(!validate_schema(&guard_pair, &json!([bool_wf, bool_wf])));

    #[cfg(feature = "serde")]
    {
        type StrNum = (WorkflowNet<String>, WorkflowNet<u16>);
        type NumStr = (WorkflowNet<u16>, WorkflowNet<String>);
        type GuardMix = (WorkflowNet<u16, GuardTag>, WorkflowNet<u16, bool>);
        assert!(serde_json::from_value::<StrNum>(json!([str_wf, num_wf])).is_ok());
        assert!(serde_json::from_value::<StrNum>(json!([str_wf, str_wf])).is_err());
        assert!(serde_json::from_value::<NumStr>(json!([num_wf, str_wf])).is_ok());
        assert!(serde_json::from_value::<GuardMix>(json!([tag_wf, bool_wf])).is_ok());
        assert!(serde_json::from_value::<GuardMix>(json!([tag_wf, tag_wf])).is_err());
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
fn delimiter_free_concatenation_pairs_have_distinct_petri_defs_and_validate() {
    assert_ne!(
        <TransitionBody<Men, u16> as JsonSchema>::schema_id(),
        <TransitionBody<Menu, i16> as JsonSchema>::schema_id()
    );
    assert_ne!(
        <Transition<Men, u16> as JsonSchema>::schema_id(),
        <Transition<Menu, i16> as JsonSchema>::schema_id()
    );
    assert_ne!(
        <PetriNet<Men, u16> as JsonSchema>::schema_id(),
        <PetriNet<Menu, i16> as JsonSchema>::schema_id()
    );
    assert_ne!(
        <WorkflowNet<Men, u16> as JsonSchema>::schema_id(),
        <WorkflowNet<Menu, i16> as JsonSchema>::schema_id()
    );
    assert_ne!(
        <ColoredToken<Men, u16, bool> as JsonSchema>::schema_id(),
        <ColoredToken<Menu, i16, bool> as JsonSchema>::schema_id()
    );

    let wf_pair = schemars::schema_for!((WorkflowNet<Men, u16>, WorkflowNet<Menu, i16>));
    let prefix = wf_pair.as_value().get("prefixItems").and_then(Value::as_array);
    assert_eq!(prefix.map(Vec::len), Some(2));
    assert_ne!(
        prefix.and_then(|p| p.first()).and_then(|s| s.get("$ref")),
        prefix.and_then(|p| p.get(1)).and_then(|s| s.get("$ref")),
    );

    let first_wf = sample_workflow_json(&json!("alpha"), Some(&json!(42)));
    let second_wf = sample_workflow_json(&json!(7), Some(&json!(-3)));
    assert!(validate_schema(&wf_pair, &json!([first_wf, second_wf])));
    assert!(!validate_schema(&wf_pair, &json!([first_wf, first_wf])));
    assert!(!validate_schema(&wf_pair, &json!([second_wf, second_wf])));

    let body_pair = schemars::schema_for!((TransitionBody<Men, u16>, TransitionBody<Menu, i16>));
    let body_prefix = body_pair.as_value().get("prefixItems").and_then(Value::as_array);
    assert_eq!(body_prefix.map(Vec::len), Some(2));
    assert_ne!(
        body_prefix.and_then(|p| p.first()).and_then(|s| s.get("$ref")),
        body_prefix.and_then(|p| p.get(1)).and_then(|s| s.get("$ref")),
    );
    assert!(validate_schema(&body_pair, &json!([{"Atomic": "alpha"}, {"Atomic": 7}])));
    assert!(!validate_schema(&body_pair, &json!([{"Atomic": "alpha"}, {"Atomic": "beta"}])));

    let token_pair =
        schemars::schema_for!((ColoredToken<Men, u16, bool>, ColoredToken<Menu, i16, bool>));
    assert!(validate_schema(
        &token_pair,
        &json!([
            {"origin": "alpha", "data": 5, "tag": true},
            {"origin": 9, "data": -2, "tag": false}
        ])
    ));
    assert!(!validate_schema(
        &token_pair,
        &json!([
            {"origin": "alpha", "data": 5, "tag": true},
            {"origin": "beta", "data": 5, "tag": false}
        ])
    ));
}

struct CommaActionLeft;
impl JsonSchema for CommaActionLeft {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        std::borrow::Cow::Borrowed("CommaActionLeft")
    }
    fn schema_id() -> std::borrow::Cow<'static, str> {
        std::borrow::Cow::Borrowed("X, Y")
    }
    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        String::json_schema(generator)
    }
}

struct CommaGuardRight;
impl JsonSchema for CommaGuardRight {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        std::borrow::Cow::Borrowed("CommaGuardRight")
    }
    fn schema_id() -> std::borrow::Cow<'static, str> {
        std::borrow::Cow::Borrowed("Y, Z")
    }
    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        bool::json_schema(generator)
    }
}

struct PlainX;
impl JsonSchema for PlainX {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        std::borrow::Cow::Borrowed("PlainX")
    }
    fn schema_id() -> std::borrow::Cow<'static, str> {
        std::borrow::Cow::Borrowed("X")
    }
    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        u16::json_schema(generator)
    }
}

struct PlainZ;
impl JsonSchema for PlainZ {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        std::borrow::Cow::Borrowed("PlainZ")
    }
    fn schema_id() -> std::borrow::Cow<'static, str> {
        std::borrow::Cow::Borrowed("Z")
    }
    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        u16::json_schema(generator)
    }
}

struct FramedActionLeft;
impl JsonSchema for FramedActionLeft {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        std::borrow::Cow::Borrowed("FramedActionLeft")
    }
    fn schema_id() -> std::borrow::Cow<'static, str> {
        std::borrow::Cow::Borrowed("1:X, 1:Y")
    }
    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        String::json_schema(generator)
    }
}

struct FramedGuardRight;
impl JsonSchema for FramedGuardRight {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        std::borrow::Cow::Borrowed("FramedGuardRight")
    }
    fn schema_id() -> std::borrow::Cow<'static, str> {
        std::borrow::Cow::Borrowed("1:Y, 1:Z")
    }
    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        bool::json_schema(generator)
    }
}

/// Bound to `spec/features/petri.feature` (`@PETRI-14`).
#[test]
fn comma_bearing_parameter_schema_ids_stay_disjoint_across_all_petri_types() {
    assert_eq!(
        <TransitionBody<CommaActionLeft, PlainZ> as JsonSchema>::schema_id().as_ref(),
        "symbiote_petri::net::TransitionBody<4:X, Y, 1:Z>"
    );
    assert_eq!(
        <Transition<CommaActionLeft, PlainZ> as JsonSchema>::schema_id().as_ref(),
        "symbiote_petri::net::Transition<4:X, Y, 1:Z>"
    );
    assert_eq!(
        <PetriNet<CommaActionLeft, PlainZ> as JsonSchema>::schema_id().as_ref(),
        "symbiote_petri::net::PetriNet<4:X, Y, 1:Z>"
    );
    assert_eq!(
        <WorkflowNet<CommaActionLeft, PlainZ> as JsonSchema>::schema_id().as_ref(),
        "symbiote_petri::workflow::WorkflowNet<4:X, Y, 1:Z>"
    );
    assert_eq!(
        <ColoredToken<CommaActionLeft, PlainZ, bool> as JsonSchema>::schema_id().as_ref(),
        "symbiote_petri::token::ColoredToken<4:X, Y, 1:Z, 7:boolean>"
    );

    assert_ne!(
        <TransitionBody<CommaActionLeft, PlainZ> as JsonSchema>::schema_id(),
        <TransitionBody<PlainX, CommaGuardRight> as JsonSchema>::schema_id()
    );
    assert_ne!(
        <Transition<CommaActionLeft, PlainZ> as JsonSchema>::schema_id(),
        <Transition<PlainX, CommaGuardRight> as JsonSchema>::schema_id()
    );
    assert_ne!(
        <PetriNet<CommaActionLeft, PlainZ> as JsonSchema>::schema_id(),
        <PetriNet<PlainX, CommaGuardRight> as JsonSchema>::schema_id()
    );
    assert_ne!(
        <WorkflowNet<CommaActionLeft, PlainZ> as JsonSchema>::schema_id(),
        <WorkflowNet<PlainX, CommaGuardRight> as JsonSchema>::schema_id()
    );
    assert_ne!(
        <ColoredToken<CommaActionLeft, PlainZ, bool> as JsonSchema>::schema_id(),
        <ColoredToken<PlainX, CommaGuardRight, bool> as JsonSchema>::schema_id()
    );

    assert_ne!(
        <TransitionBody<FramedActionLeft, PlainZ> as JsonSchema>::schema_id(),
        <TransitionBody<PlainX, FramedGuardRight> as JsonSchema>::schema_id()
    );
    assert_ne!(
        <Transition<FramedActionLeft, PlainZ> as JsonSchema>::schema_id(),
        <Transition<PlainX, FramedGuardRight> as JsonSchema>::schema_id()
    );
    assert_ne!(
        <PetriNet<FramedActionLeft, PlainZ> as JsonSchema>::schema_id(),
        <PetriNet<PlainX, FramedGuardRight> as JsonSchema>::schema_id()
    );
    assert_ne!(
        <WorkflowNet<FramedActionLeft, PlainZ> as JsonSchema>::schema_id(),
        <WorkflowNet<PlainX, FramedGuardRight> as JsonSchema>::schema_id()
    );
    assert_ne!(
        <ColoredToken<FramedActionLeft, PlainZ, bool> as JsonSchema>::schema_id(),
        <ColoredToken<PlainX, FramedGuardRight, bool> as JsonSchema>::schema_id()
    );

    let wf_pair = schemars::schema_for!((
        WorkflowNet<CommaActionLeft, PlainZ>,
        WorkflowNet<PlainX, CommaGuardRight>
    ));
    let first_wf = sample_workflow_json(&json!("alpha"), Some(&json!(1)));
    let second_wf = sample_workflow_json(&json!(7), Some(&json!(true)));
    assert!(validate_schema(&wf_pair, &json!([first_wf, second_wf])));
    assert!(!validate_schema(&wf_pair, &json!([first_wf, first_wf])));
    assert!(!validate_schema(&wf_pair, &json!([second_wf, second_wf])));

    let framed_pair = schemars::schema_for!((
        WorkflowNet<FramedActionLeft, PlainZ>,
        WorkflowNet<PlainX, FramedGuardRight>
    ));
    assert!(validate_schema(&framed_pair, &json!([first_wf, second_wf])));
    assert!(!validate_schema(&framed_pair, &json!([first_wf, first_wf])));
    assert!(!validate_schema(&framed_pair, &json!([second_wf, second_wf])));
}

#[test]
fn recursive_root_ref_validates_one_level_composite_workflow_schema() {
    let wf_schema = schemars::schema_for!(WorkflowNet<String, GuardTag>);
    let child_wf = sample_workflow_json(&json!("leaf"), Some(&json!(1)));
    let parent_wf = json!({
        "net": {
            "places": [1, 2],
            "transitions": [{
                "id": 1,
                "inputs": [{"place": 1, "kind": "dependency", "guard": 1}],
                "outputs": [2],
                "body": {"Composite": child_wf}
            }]
        },
        "entry": 1,
        "exit": 2,
        "terminals": []
    });
    assert!(validate_schema(&wf_schema, &parent_wf));

    let bad_child_wf = sample_workflow_json(&json!(999), Some(&json!(1)));
    let bad_parent_wf = json!({
        "net": {
            "places": [1, 2],
            "transitions": [{
                "id": 1,
                "inputs": [{"place": 1, "kind": "dependency", "guard": 1}],
                "outputs": [2],
                "body": {"Composite": bad_child_wf}
            }]
        },
        "entry": 1,
        "exit": 2,
        "terminals": []
    });
    assert!(!validate_schema(&wf_schema, &bad_parent_wf));
}

#[test]
fn all_petri_object_schemas_close_additional_properties_without_serde() {
    let port_schema = schemars::schema_for!(InputPort<GuardTag>);
    assert_eq!(
        port_schema.as_value().get("additionalProperties").and_then(Value::as_bool),
        Some(false)
    );
    assert!(validate_schema(&port_schema, &json!({"place": 1, "kind": "dependency"})));
    assert!(validate_schema(&port_schema, &json!({"place": 1, "kind": "dependency", "guard": 1})));
    assert!(!validate_schema(
        &port_schema,
        &json!({"place": 1, "kind": "dependency", "guard": null})
    ));
    assert!(!validate_schema(
        &port_schema,
        &json!({"place": 1, "kind": "dependency", "extra": true})
    ));

    let nullable_port_schema = schemars::schema_for!(InputPort<Option<u8>>);
    assert!(validate_schema(&nullable_port_schema, &json!({"place": 1, "kind": "dependency"})));
    assert!(validate_schema(
        &nullable_port_schema,
        &json!({"place": 1, "kind": "dependency", "guard": null})
    ));
    assert!(validate_schema(
        &nullable_port_schema,
        &json!({"place": 1, "kind": "dependency", "guard": 7})
    ));

    let token_schema = schemars::schema_for!(ColoredToken<u64, String, GuardTag>);
    assert_eq!(
        token_schema.as_value().get("additionalProperties").and_then(Value::as_bool),
        Some(false)
    );
    assert!(validate_schema(&token_schema, &json!({"origin": 1, "data": "ctx", "tag": 1})));
    assert!(!validate_schema(
        &token_schema,
        &json!({"origin": 1, "data": "ctx", "tag": 1, "extra": true})
    ));

    let tr_schema = schemars::schema_for!(Transition<String, GuardTag>);
    assert_eq!(
        tr_schema.as_value().get("additionalProperties").and_then(Value::as_bool),
        Some(false)
    );
    let mut tr_extra = sample_transition_json(&json!("work"), None);
    if let Some(obj) = tr_extra.as_object_mut() {
        drop(obj.insert("extra".to_owned(), json!(1)));
    }
    assert!(!validate_schema(&tr_schema, &tr_extra));

    let net_schema = schemars::schema_for!(PetriNet<String, GuardTag>);
    assert_eq!(
        net_schema.as_value().get("additionalProperties").and_then(Value::as_bool),
        Some(false)
    );
    let mut net_extra = sample_petri_net_json(&json!("work"), None);
    if let Some(obj) = net_extra.as_object_mut() {
        drop(obj.insert("extra".to_owned(), json!(1)));
    }
    assert!(!validate_schema(&net_schema, &net_extra));

    let wf_schema = schemars::schema_for!(WorkflowNet<String, GuardTag>);
    assert_eq!(
        wf_schema.as_value().get("additionalProperties").and_then(Value::as_bool),
        Some(false)
    );
    let mut wf_extra = sample_workflow_json(&json!("work"), None);
    if let Some(obj) = wf_extra.as_object_mut() {
        drop(obj.insert("extra".to_owned(), json!(1)));
    }
    assert!(!validate_schema(&wf_schema, &wf_extra));

    let defs = wf_schema.as_value().get("$defs").and_then(Value::as_object);
    for def_name in ["InputPort", "PetriNet", "Transition"] {
        assert_eq!(
            defs.and_then(|m| m.get(def_name))
                .and_then(|s| s.get("additionalProperties"))
                .and_then(Value::as_bool),
            Some(false),
            "expected additionalProperties: false on $defs/{def_name}"
        );
    }
}

#[test]
fn transition_and_petri_net_schemas_enforce_constructor_array_bounds() {
    let tr_schema = schemars::schema_for!(Transition<String, GuardTag>);
    let tr_val = tr_schema.as_value();
    assert_eq!(tr_val.pointer("/properties/inputs/minItems").and_then(Value::as_u64), Some(1));
    assert_eq!(
        tr_val.pointer("/properties/inputs/maxItems").and_then(Value::as_u64),
        Some(MAX_INPUT_PORTS as u64)
    );
    assert_eq!(tr_val.pointer("/properties/outputs/minItems"), None);
    assert_eq!(
        tr_val.pointer("/properties/outputs/maxItems").and_then(Value::as_u64),
        Some(MAX_OUTPUT_PLACES as u64)
    );

    let empty_inputs = json!({
        "id": 1,
        "inputs": [],
        "outputs": [2],
        "body": {"Atomic": "work"}
    });
    assert!(!validate_schema(&tr_schema, &empty_inputs));
    #[cfg(feature = "serde")]
    assert!(serde_json::from_value::<Transition<String, GuardTag>>(empty_inputs).is_err());

    let empty_outputs = json!({
        "id": 1,
        "inputs": [{"place": 1, "kind": "dependency"}],
        "outputs": [],
        "body": {"Atomic": "sink"}
    });
    assert!(validate_schema(&tr_schema, &empty_outputs));
    #[cfg(feature = "serde")]
    assert!(serde_json::from_value::<Transition<String, GuardTag>>(empty_outputs).is_ok());

    let too_many_inputs = json!({
        "id": 1,
        "inputs": vec![json!({"place": 1, "kind": "dependency"}); MAX_INPUT_PORTS + 1],
        "outputs": [2],
        "body": {"Atomic": "work"}
    });
    assert!(!validate_schema(&tr_schema, &too_many_inputs));
    #[cfg(feature = "serde")]
    assert!(serde_json::from_value::<Transition<String, GuardTag>>(too_many_inputs).is_err());

    let too_many_outputs = json!({
        "id": 1,
        "inputs": [{"place": 1, "kind": "dependency"}],
        "outputs": vec![2u16; MAX_OUTPUT_PLACES + 1],
        "body": {"Atomic": "work"}
    });
    assert!(!validate_schema(&tr_schema, &too_many_outputs));
    #[cfg(feature = "serde")]
    assert!(serde_json::from_value::<Transition<String, GuardTag>>(too_many_outputs).is_err());

    let net_schema = schemars::schema_for!(PetriNet<String, GuardTag>);
    let net_val = net_schema.as_value();
    assert_eq!(net_val.pointer("/properties/places/minItems").and_then(Value::as_u64), Some(1));
    assert_eq!(
        net_val.pointer("/properties/places/maxItems").and_then(Value::as_u64),
        Some(MAX_PLACES as u64)
    );
    assert_eq!(net_val.pointer("/properties/transitions/minItems"), None);
    assert_eq!(
        net_val.pointer("/properties/transitions/maxItems").and_then(Value::as_u64),
        Some(MAX_TRANSITIONS as u64)
    );

    let empty_places = json!({"places": [], "transitions": []});
    assert!(!validate_schema(&net_schema, &empty_places));
    #[cfg(feature = "serde")]
    assert!(serde_json::from_value::<PetriNet<String, GuardTag>>(empty_places).is_err());

    let single_place_no_tr = json!({"places": [1], "transitions": []});
    assert!(validate_schema(&net_schema, &single_place_no_tr));
    #[cfg(feature = "serde")]
    assert!(serde_json::from_value::<PetriNet<String, GuardTag>>(single_place_no_tr).is_ok());

    let too_many_places = json!({
        "places": (1..=u16::try_from(MAX_PLACES + 1).unwrap_or(u16::MAX)).collect::<Vec<u16>>(),
        "transitions": []
    });
    assert!(!validate_schema(&net_schema, &too_many_places));
    #[cfg(feature = "serde")]
    assert!(serde_json::from_value::<PetriNet<String, GuardTag>>(too_many_places).is_err());

    let too_many_transitions = json!({
        "places": [1, 2],
        "transitions": (1..=u16::try_from(MAX_TRANSITIONS + 1).unwrap_or(u16::MAX))
            .map(|id| json!({
                "id": id,
                "inputs": [{"place": 1, "kind": "dependency", "guard": ((id - 1) % 1024) + 1}],
                "outputs": [2],
                "body": {"Atomic": "work"}
            }))
            .collect::<Vec<Value>>()
    });
    assert!(!validate_schema(&net_schema, &too_many_transitions));
    #[cfg(feature = "serde")]
    assert!(serde_json::from_value::<PetriNet<String, GuardTag>>(too_many_transitions).is_err());
}

/// Bound to `spec/features/petri.feature` (`@PETRI-15`).
#[test]
fn colored_token_schema_and_deserialize_agree_on_required_option_fields() {
    type OptToken = ColoredToken<Option<u64>, Option<String>, Option<GuardTag>>;
    let schema = schemars::schema_for!(OptToken);
    let schema_val = schema.as_value();
    assert_eq!(schema_val.get("required"), Some(&json!(["origin", "data", "tag"])));
    assert_eq!(schema_val.get("additionalProperties").and_then(Value::as_bool), Some(false));

    let accepted = [
        json!({"origin": null, "data": null, "tag": null}),
        json!({"origin": 1, "data": null, "tag": 2}),
        json!({"origin": null, "data": "ctx", "tag": null}),
        json!({"origin": 7, "data": "ctx", "tag": 1}),
    ];
    for candidate in &accepted {
        assert!(validate_schema(&schema, candidate), "schema should accept {candidate}");
        #[cfg(feature = "serde")]
        {
            let decoded = serde_json::from_value::<OptToken>(candidate.clone());
            assert!(decoded.is_ok(), "deserialize should accept {candidate}");
            if let Ok(tok) = decoded {
                let reencoded = serde_json::to_value(&tok);
                assert_eq!(reencoded.ok().as_ref(), Some(candidate));
            }
        }
    }

    let rejected = [
        json!({}),
        json!({"origin": 1, "data": "ctx"}),
        json!({"origin": 1, "tag": 1}),
        json!({"data": "ctx", "tag": 1}),
        json!({"origin": null, "data": null, "tag": null, "extra": true}),
    ];
    for candidate in &rejected {
        assert!(!validate_schema(&schema, candidate), "schema should reject {candidate}");
        #[cfg(feature = "serde")]
        assert!(
            serde_json::from_value::<OptToken>(candidate.clone()).is_err(),
            "deserialize should reject {candidate}"
        );
    }
}
