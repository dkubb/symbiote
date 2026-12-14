//! Compact non-human-readable Serde round-trip tests for `verin::model` types.

#![forbid(unsafe_code)]
#![cfg(feature = "serde")]

use core::fmt;

use serde::de::{self, DeserializeSeed, SeqAccess, Visitor};
use serde::ser::{self, Serialize, SerializeMap, SerializeSeq, SerializeStruct, Serializer};
use symbiote_atlas::{
    ActionExecutionPlan, CapabilityClass, LlmTransition, ModelName, ModelRoute, NativeOperation,
    NativeTransition, ProviderFamily, RoutingPolicy, StepLabel, TokenBudget, WorkflowAction,
    WorkflowCostSummary,
};

#[derive(Debug, Clone, PartialEq, Eq)]
enum Value {
    U16(u16),
    U32(u32),
    U64(u64),
    Str(String),
    Seq(Vec<Value>),
    Fail,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Error(String);

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl core::error::Error for Error {}

impl ser::Error for Error {
    fn custom<T: fmt::Display>(msg: T) -> Self {
        Self(format!("{msg}"))
    }
}

impl de::Error for Error {
    fn custom<T: fmt::Display>(msg: T) -> Self {
        Self(format!("{msg}"))
    }
}

fn to_value<T: Serialize>(
    value: &T,
    human_readable: bool,
    fail_at: Option<usize>,
) -> Result<Value, Error> {
    value.serialize(CompactSerializer { human_readable, fail_at })
}

fn from_value<'de, T: serde::Deserialize<'de>>(
    value: Value,
    human_readable: bool,
) -> Result<T, Error> {
    T::deserialize(CompactDeserializer { value, human_readable })
}

struct CompactSerializer {
    human_readable: bool,
    fail_at: Option<usize>,
}

struct CompactSeq {
    items: Vec<Value>,
    human_readable: bool,
    fail_at: Option<usize>,
    step: usize,
}

impl CompactSeq {
    fn check_fail(&mut self) -> Result<(), Error> {
        let current = self.step;
        self.step += 1;
        if self.fail_at == Some(current) {
            return Err(Error(String::from("injected serialize failure")));
        }
        Ok(())
    }
}

impl SerializeSeq for CompactSeq {
    type Ok = Value;
    type Error = Error;

    fn serialize_element<T: ?Sized + Serialize>(&mut self, value: &T) -> Result<(), Error> {
        self.check_fail()?;
        self.items.push(
            value.serialize(CompactSerializer {
                human_readable: self.human_readable,
                fail_at: None,
            })?,
        );
        Ok(())
    }

    fn end(self) -> Result<Value, Error> {
        Ok(Value::Seq(self.items))
    }
}

impl SerializeMap for CompactSeq {
    type Ok = Value;
    type Error = Error;

    fn serialize_key<T: ?Sized + Serialize>(&mut self, key: &T) -> Result<(), Error> {
        self.check_fail()?;
        self.items.push(
            key.serialize(CompactSerializer {
                human_readable: self.human_readable,
                fail_at: None,
            })?,
        );
        Ok(())
    }

    fn serialize_value<T: ?Sized + Serialize>(&mut self, value: &T) -> Result<(), Error> {
        self.check_fail()?;
        self.items.push(
            value.serialize(CompactSerializer {
                human_readable: self.human_readable,
                fail_at: None,
            })?,
        );
        Ok(())
    }

    fn end(self) -> Result<Value, Error> {
        Ok(Value::Seq(self.items))
    }
}

impl SerializeStruct for CompactSeq {
    type Ok = Value;
    type Error = Error;

    fn serialize_field<T: ?Sized + Serialize>(
        &mut self,
        _key: &'static str,
        value: &T,
    ) -> Result<(), Error> {
        self.check_fail()?;
        self.items.push(
            value.serialize(CompactSerializer {
                human_readable: self.human_readable,
                fail_at: None,
            })?,
        );
        Ok(())
    }

    fn end(self) -> Result<Value, Error> {
        Ok(Value::Seq(self.items))
    }
}

impl Serializer for CompactSerializer {
    type Ok = Value;
    type Error = Error;
    type SerializeSeq = CompactSeq;
    type SerializeTuple = ser::Impossible<Value, Error>;
    type SerializeTupleStruct = ser::Impossible<Value, Error>;
    type SerializeTupleVariant = ser::Impossible<Value, Error>;
    type SerializeMap = CompactSeq;
    type SerializeStruct = CompactSeq;
    type SerializeStructVariant = ser::Impossible<Value, Error>;

    fn is_human_readable(&self) -> bool {
        self.human_readable
    }

    fn serialize_bool(self, _v: bool) -> Result<Value, Error> {
        Err(Error(String::from("unsupported")))
    }
    fn serialize_i8(self, _v: i8) -> Result<Value, Error> {
        Err(Error(String::from("unsupported")))
    }
    fn serialize_i16(self, _v: i16) -> Result<Value, Error> {
        Err(Error(String::from("unsupported")))
    }
    fn serialize_i32(self, _v: i32) -> Result<Value, Error> {
        Err(Error(String::from("unsupported")))
    }
    fn serialize_i64(self, _v: i64) -> Result<Value, Error> {
        Err(Error(String::from("unsupported")))
    }
    fn serialize_u8(self, _v: u8) -> Result<Value, Error> {
        Err(Error(String::from("unsupported")))
    }
    fn serialize_u16(self, v: u16) -> Result<Value, Error> {
        Ok(Value::U16(v))
    }
    fn serialize_u32(self, v: u32) -> Result<Value, Error> {
        Ok(Value::U32(v))
    }
    fn serialize_u64(self, v: u64) -> Result<Value, Error> {
        Ok(Value::U64(v))
    }
    fn serialize_f32(self, _v: f32) -> Result<Value, Error> {
        Err(Error(String::from("unsupported")))
    }
    fn serialize_f64(self, _v: f64) -> Result<Value, Error> {
        Err(Error(String::from("unsupported")))
    }
    fn serialize_char(self, _v: char) -> Result<Value, Error> {
        Err(Error(String::from("unsupported")))
    }
    fn serialize_str(self, v: &str) -> Result<Value, Error> {
        Ok(Value::Str(String::from(v)))
    }
    fn serialize_bytes(self, _v: &[u8]) -> Result<Value, Error> {
        Err(Error(String::from("unsupported")))
    }
    fn serialize_none(self) -> Result<Value, Error> {
        Err(Error(String::from("unsupported")))
    }
    fn serialize_some<T: ?Sized + Serialize>(self, _v: &T) -> Result<Value, Error> {
        Err(Error(String::from("unsupported")))
    }
    fn serialize_unit(self) -> Result<Value, Error> {
        Err(Error(String::from("unsupported")))
    }
    fn serialize_unit_struct(self, _name: &'static str) -> Result<Value, Error> {
        Err(Error(String::from("unsupported")))
    }
    fn serialize_unit_variant(
        self,
        _name: &'static str,
        _idx: u32,
        _variant: &'static str,
    ) -> Result<Value, Error> {
        Err(Error(String::from("unsupported")))
    }
    fn serialize_newtype_struct<T: ?Sized + Serialize>(
        self,
        _name: &'static str,
        value: &T,
    ) -> Result<Value, Error> {
        value.serialize(self)
    }
    fn serialize_newtype_variant<T: ?Sized + Serialize>(
        self,
        _name: &'static str,
        _idx: u32,
        _variant: &'static str,
        _value: &T,
    ) -> Result<Value, Error> {
        Err(Error(String::from("unsupported")))
    }
    fn serialize_seq(self, len: Option<usize>) -> Result<Self::SerializeSeq, Error> {
        Ok(CompactSeq {
            items: Vec::with_capacity(len.unwrap_or(0)),
            human_readable: self.human_readable,
            fail_at: self.fail_at,
            step: 1,
        })
    }
    fn serialize_tuple(self, _len: usize) -> Result<Self::SerializeTuple, Error> {
        Err(Error(String::from("unsupported")))
    }
    fn serialize_tuple_struct(
        self,
        _name: &'static str,
        _len: usize,
    ) -> Result<Self::SerializeTupleStruct, Error> {
        Err(Error(String::from("unsupported")))
    }
    fn serialize_tuple_variant(
        self,
        _name: &'static str,
        _idx: u32,
        _variant: &'static str,
        _len: usize,
    ) -> Result<Self::SerializeTupleVariant, Error> {
        Err(Error(String::from("unsupported")))
    }
    fn serialize_map(self, len: Option<usize>) -> Result<Self::SerializeMap, Error> {
        if self.fail_at == Some(0) {
            return Err(Error(String::from("injected serialize_map failure")));
        }
        Ok(CompactSeq {
            items: Vec::with_capacity(len.unwrap_or(0)),
            human_readable: self.human_readable,
            fail_at: self.fail_at,
            step: 1,
        })
    }
    fn serialize_struct(
        self,
        _name: &'static str,
        len: usize,
    ) -> Result<Self::SerializeStruct, Error> {
        if self.fail_at == Some(0) {
            return Err(Error(String::from("injected serialize_struct failure")));
        }
        Ok(CompactSeq {
            items: Vec::with_capacity(len),
            human_readable: self.human_readable,
            fail_at: self.fail_at,
            step: 1,
        })
    }
    fn serialize_struct_variant(
        self,
        _name: &'static str,
        _idx: u32,
        _variant: &'static str,
        _len: usize,
    ) -> Result<Self::SerializeStructVariant, Error> {
        Err(Error(String::from("unsupported")))
    }
}

struct CompactDeserializer {
    value: Value,
    human_readable: bool,
}

struct CompactSeqAccess {
    iter: std::vec::IntoIter<Value>,
    human_readable: bool,
}

impl<'de> SeqAccess<'de> for CompactSeqAccess {
    type Error = Error;

    fn next_element_seed<T: DeserializeSeed<'de>>(
        &mut self,
        seed: T,
    ) -> Result<Option<T::Value>, Error> {
        match self.iter.next() {
            Some(value) => seed
                .deserialize(CompactDeserializer { value, human_readable: self.human_readable })
                .map(Some),
            None => Ok(None),
        }
    }
}

impl<'de> de::Deserializer<'de> for CompactDeserializer {
    type Error = Error;

    fn is_human_readable(&self) -> bool {
        self.human_readable
    }

    fn deserialize_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        match self.value {
            Value::U16(v) => visitor.visit_u16(v),
            Value::U32(v) => visitor.visit_u32(v),
            Value::U64(v) => visitor.visit_u64(v),
            Value::Str(v) => visitor.visit_string(v),
            Value::Seq(items) => visitor.visit_seq(CompactSeqAccess {
                iter: items.into_iter(),
                human_readable: self.human_readable,
            }),
            Value::Fail => Err(Error(String::from("injected deserialize failure"))),
        }
    }

    serde::forward_to_deserialize_any! {
        bool i8 i16 i32 i64 u8 u16 u32 u64 f32 f64 char str string bytes
        byte_buf option unit unit_struct newtype_struct seq tuple tuple_struct
        map struct enum identifier ignored_any
    }
}

#[test]
fn native_and_llm_transitions_round_trip_compact_serde() -> Result<(), Box<dyn std::error::Error>> {
    let native = NativeTransition::new(
        StepLabel::try_new("format-check".to_owned())?,
        NativeOperation::FormatCheck,
    );
    let _hr_native = to_value(&native, true, None)?;
    for fail_step in 0..=4 {
        assert!(to_value(&native, true, Some(fail_step)).is_err());
    }
    for fail_step in 0..=2 {
        assert!(to_value(&native, false, Some(fail_step)).is_err());
    }
    let encoded_native = to_value(&native, false, None)?;
    assert_eq!(from_value::<NativeTransition>(encoded_native.clone(), false)?, native);
    assert!(from_value::<NativeTransition>(encoded_native.clone(), true).is_err());
    if let Value::Seq(mut extra) = encoded_native {
        extra.push(Value::Str("trailing".to_owned()));
        assert!(from_value::<NativeTransition>(Value::Seq(extra), false).is_err());
    }

    let llm =
        LlmTransition::new(StepLabel::try_new("implement".to_owned())?, CapabilityClass::Implement);
    let _hr_llm = to_value(&llm, true, None)?;
    for fail_step in 0..=4 {
        assert!(to_value(&llm, true, Some(fail_step)).is_err());
    }
    for fail_step in 0..=2 {
        assert!(to_value(&llm, false, Some(fail_step)).is_err());
    }
    let encoded_llm = to_value(&llm, false, None)?;
    assert_eq!(from_value::<LlmTransition>(encoded_llm.clone(), false)?, llm);
    assert!(from_value::<LlmTransition>(encoded_llm.clone(), true).is_err());
    if let Value::Seq(mut extra) = encoded_llm {
        extra.push(Value::Str("trailing".to_owned()));
        assert!(from_value::<LlmTransition>(Value::Seq(extra), false).is_err());
    }
    Ok(())
}

#[test]
fn workflow_actions_round_trip_compact_serde() -> Result<(), Box<dyn std::error::Error>> {
    let native_action = WorkflowAction::native(
        StepLabel::try_new("verify-gate".to_owned())?,
        NativeOperation::VerifyGate,
    );
    let _hr_native = to_value(&native_action, true, None)?;
    for fail_step in 0..=6 {
        assert!(to_value(&native_action, true, Some(fail_step)).is_err());
    }
    for fail_step in 0..=3 {
        assert!(to_value(&native_action, false, Some(fail_step)).is_err());
    }
    let encoded_native = to_value(&native_action, false, None)?;
    assert_eq!(from_value::<WorkflowAction>(encoded_native.clone(), false)?, native_action);
    assert!(from_value::<WorkflowAction>(encoded_native.clone(), true).is_err());
    assert!(from_value::<WorkflowAction>(Value::Seq(vec![]), false).is_err());
    assert!(from_value::<WorkflowAction>(Value::Seq(vec![Value::U32(1)]), false).is_err());
    assert!(
        from_value::<WorkflowAction>(Value::Seq(vec![Value::Str("native".to_owned())]), false)
            .is_err()
    );
    assert!(
        from_value::<WorkflowAction>(
            Value::Seq(vec![Value::Str("native".to_owned()), Value::Str(String::new())]),
            false
        )
        .is_err()
    );
    assert!(
        from_value::<WorkflowAction>(
            Value::Seq(
                vec![Value::Str("native".to_owned()), Value::Str("verify-gate".to_owned()),]
            ),
            false
        )
        .is_err()
    );
    assert!(
        from_value::<WorkflowAction>(
            Value::Seq(vec![
                Value::Str("native".to_owned()),
                Value::Str("verify-gate".to_owned()),
                Value::Str("bogus".to_owned()),
            ]),
            false
        )
        .is_err()
    );
    if let Value::Seq(mut extra) = encoded_native {
        let mut fail_trailing = extra.clone();
        fail_trailing.push(Value::Fail);
        assert!(from_value::<WorkflowAction>(Value::Seq(fail_trailing), false).is_err());
        extra.push(Value::Str("trailing".to_owned()));
        assert!(from_value::<WorkflowAction>(Value::Seq(extra), false).is_err());
    }

    let llm_action = WorkflowAction::llm(
        StepLabel::try_new("implement".to_owned())?,
        CapabilityClass::Implement,
    );
    let _hr_llm = to_value(&llm_action, true, None)?;
    for fail_step in 0..=6 {
        assert!(to_value(&llm_action, true, Some(fail_step)).is_err());
    }
    for fail_step in 0..=3 {
        assert!(to_value(&llm_action, false, Some(fail_step)).is_err());
    }
    let encoded_llm = to_value(&llm_action, false, None)?;
    assert_eq!(from_value::<WorkflowAction>(encoded_llm.clone(), false)?, llm_action);
    assert!(from_value::<WorkflowAction>(encoded_llm.clone(), true).is_err());
    assert!(
        from_value::<WorkflowAction>(
            Value::Seq(vec![Value::Str("llm".to_owned()), Value::Str("implement".to_owned())]),
            false
        )
        .is_err()
    );
    assert!(
        from_value::<WorkflowAction>(
            Value::Seq(vec![
                Value::Str("llm".to_owned()),
                Value::Str("implement".to_owned()),
                Value::Str("bogus".to_owned()),
            ]),
            false
        )
        .is_err()
    );
    if let Value::Seq(mut extra) = encoded_llm {
        extra.push(Value::Str("trailing".to_owned()));
        assert!(from_value::<WorkflowAction>(Value::Seq(extra), false).is_err());
    }
    Ok(())
}

#[test]
fn routing_models_round_trip_compact_serde() -> Result<(), Box<dyn std::error::Error>> {
    let route = ModelRoute::new(
        ProviderFamily::OpenAi,
        ModelName::try_new("gpt-5.4".to_owned())?,
        TokenBudget::const_new::<64_000>(),
    );
    let _hr_route = to_value(&route, true, None)?;
    for fail_step in 0..=6 {
        assert!(to_value(&route, true, Some(fail_step)).is_err());
    }
    for fail_step in 0..=3 {
        assert!(to_value(&route, false, Some(fail_step)).is_err());
    }
    let encoded_route = to_value(&route, false, None)?;
    assert_eq!(from_value::<ModelRoute>(encoded_route.clone(), false)?, route);
    assert!(from_value::<ModelRoute>(encoded_route.clone(), true).is_err());
    if let Value::Seq(mut extra) = encoded_route {
        extra.push(Value::U32(1));
        assert!(from_value::<ModelRoute>(Value::Seq(extra), false).is_err());
    }

    let policy =
        RoutingPolicy::new(route.clone(), route.clone(), route.clone(), route.clone(), route);
    let _hr_policy = to_value(&policy, true, None)?;
    for fail_step in 0..=10 {
        assert!(to_value(&policy, true, Some(fail_step)).is_err());
    }
    for fail_step in 0..=5 {
        assert!(to_value(&policy, false, Some(fail_step)).is_err());
    }
    let encoded_policy = to_value(&policy, false, None)?;
    assert_eq!(from_value::<RoutingPolicy>(encoded_policy.clone(), false)?, policy);
    assert!(from_value::<RoutingPolicy>(encoded_policy.clone(), true).is_err());
    if let Value::Seq(mut extra) = encoded_policy {
        extra.push(Value::U32(1));
        assert!(from_value::<RoutingPolicy>(Value::Seq(extra), false).is_err());
    }

    let summary = WorkflowCostSummary::try_new(3, 1, 4, 64_000)?;
    let _hr_summary = to_value(&summary, true, None)?;
    for fail_step in 0..=8 {
        assert!(to_value(&summary, true, Some(fail_step)).is_err());
    }
    for fail_step in 0..=4 {
        assert!(to_value(&summary, false, Some(fail_step)).is_err());
    }
    let encoded_summary = to_value(&summary, false, None)?;
    assert_eq!(from_value::<WorkflowCostSummary>(encoded_summary.clone(), false)?, summary);
    assert!(from_value::<WorkflowCostSummary>(encoded_summary.clone(), true).is_err());
    if let Value::Seq(mut extra) = encoded_summary {
        extra.push(Value::U64(1));
        assert!(from_value::<WorkflowCostSummary>(Value::Seq(extra), false).is_err());
    }
    Ok(())
}

#[test]
fn action_execution_plans_round_trip_compact_serde() -> Result<(), Box<dyn std::error::Error>> {
    let native_plan = ActionExecutionPlan::Native { operation: NativeOperation::FormatCheck };
    let _hr_native = to_value(&native_plan, true, None)?;
    for fail_step in 0..=4 {
        assert!(to_value(&native_plan, true, Some(fail_step)).is_err());
    }
    for fail_step in 0..=2 {
        assert!(to_value(&native_plan, false, Some(fail_step)).is_err());
    }
    let encoded_native = to_value(&native_plan, false, None)?;
    assert_eq!(from_value::<ActionExecutionPlan>(encoded_native.clone(), false)?, native_plan);
    assert!(from_value::<ActionExecutionPlan>(encoded_native.clone(), true).is_err());
    assert!(from_value::<ActionExecutionPlan>(Value::Seq(vec![]), false).is_err());
    assert!(from_value::<ActionExecutionPlan>(Value::Seq(vec![Value::U32(1)]), false).is_err());
    assert!(
        from_value::<ActionExecutionPlan>(Value::Seq(vec![Value::Str("native".to_owned())]), false)
            .is_err()
    );
    assert!(
        from_value::<ActionExecutionPlan>(
            Value::Seq(vec![Value::Str("native".to_owned()), Value::Str("bogus".to_owned())]),
            false
        )
        .is_err()
    );
    if let Value::Seq(mut extra) = encoded_native {
        let mut fail_trailing = extra.clone();
        fail_trailing.push(Value::Fail);
        assert!(from_value::<ActionExecutionPlan>(Value::Seq(fail_trailing), false).is_err());
        extra.push(Value::Str("trailing".to_owned()));
        assert!(from_value::<ActionExecutionPlan>(Value::Seq(extra), false).is_err());
    }

    let route = ModelRoute::new(
        ProviderFamily::Gemini,
        ModelName::try_new("gemini-2.5-pro".to_owned())?,
        TokenBudget::const_new::<96_000>(),
    );
    let llm_plan = ActionExecutionPlan::Llm { capability: CapabilityClass::Review, route };
    let _hr_llm = to_value(&llm_plan, true, None)?;
    for fail_step in 0..=6 {
        assert!(to_value(&llm_plan, true, Some(fail_step)).is_err());
    }
    for fail_step in 0..=3 {
        assert!(to_value(&llm_plan, false, Some(fail_step)).is_err());
    }
    let encoded_llm = to_value(&llm_plan, false, None)?;
    assert_eq!(from_value::<ActionExecutionPlan>(encoded_llm.clone(), false)?, llm_plan);
    assert!(from_value::<ActionExecutionPlan>(encoded_llm.clone(), true).is_err());
    assert!(
        from_value::<ActionExecutionPlan>(Value::Seq(vec![Value::Str("llm".to_owned())]), false)
            .is_err()
    );
    assert!(
        from_value::<ActionExecutionPlan>(
            Value::Seq(vec![Value::Str("llm".to_owned()), Value::Str("bogus".to_owned())]),
            false
        )
        .is_err()
    );
    assert!(
        from_value::<ActionExecutionPlan>(
            Value::Seq(vec![Value::Str("llm".to_owned()), Value::Str("review".to_owned())]),
            false
        )
        .is_err()
    );
    assert!(
        from_value::<ActionExecutionPlan>(
            Value::Seq(vec![
                Value::Str("llm".to_owned()),
                Value::Str("review".to_owned()),
                Value::U32(99),
            ]),
            false
        )
        .is_err()
    );
    if let Value::Seq(mut extra) = encoded_llm {
        extra.push(Value::Str("trailing".to_owned()));
        assert!(from_value::<ActionExecutionPlan>(Value::Seq(extra), false).is_err());
    }
    Ok(())
}
