//! Compact non-human-readable Serde round-trip tests for `verin::model` types.

#![forbid(unsafe_code)]
#![cfg(all(feature = "serde", feature = "routing"))]

use core::fmt;

use serde::de::{self, DeserializeSeed, EnumAccess, SeqAccess, VariantAccess, Visitor};
use serde::ser::{
    self, Serialize, SerializeMap, SerializeSeq, SerializeStruct, SerializeStructVariant,
    SerializeTupleVariant, Serializer,
};
use symbiote_atlas::{
    ActionExecutionPlan, CapabilityClass, LlmTransition, ModelName, ModelRoute, NativeOperation,
    NativeTransition, ProviderFamily, RoutingPolicy, StepLabel, TokenBudget, WorkflowAction,
    WorkflowCostSummary,
};

#[derive(Debug, Clone, PartialEq, Eq)]
enum BinToken {
    U16(u16),
    U32(u32),
    U64(u64),
    Str(String),
    NotEnum,
}

fn to_arity_tokens<T: Serialize>(
    value: &T,
    human_readable: bool,
    fail_at: Option<usize>,
) -> Result<Vec<BinToken>, Error> {
    let mut out = Vec::new();
    let mut step = 0usize;
    value.serialize(&mut ArityBinarySerializer {
        out: &mut out,
        human_readable,
        fail_at,
        step: &mut step,
    })?;
    Ok(out)
}

fn from_arity_tokens<'de, T: serde::Deserialize<'de>>(tokens: Vec<BinToken>) -> Result<T, Error> {
    let mut de = ArityBinaryDeserializer { tokens, pos: 0 };
    let value = T::deserialize(&mut de)?;
    if de.pos != de.tokens.len() {
        return Err(Error(String::from("trailing compact binary tokens")));
    }
    Ok(value)
}

struct ArityBinarySerializer<'a> {
    out: &'a mut Vec<BinToken>,
    human_readable: bool,
    fail_at: Option<usize>,
    step: &'a mut usize,
}

impl ArityBinarySerializer<'_> {
    fn check_fail(&mut self) -> Result<(), Error> {
        let current = *self.step;
        *self.step += 1;
        if self.fail_at == Some(current) {
            return Err(Error(String::from("injected serialize failure")));
        }
        Ok(())
    }
}

struct ArityCompound<'a, 'b> {
    ser: &'a mut ArityBinarySerializer<'b>,
}

impl SerializeSeq for ArityCompound<'_, '_> {
    type Ok = ();
    type Error = Error;

    fn serialize_element<T: ?Sized + Serialize>(&mut self, value: &T) -> Result<(), Error> {
        self.ser.check_fail()?;
        value.serialize(&mut *self.ser)
    }

    fn end(self) -> Result<(), Error> {
        Ok(())
    }
}

impl SerializeMap for ArityCompound<'_, '_> {
    type Ok = ();
    type Error = Error;

    fn serialize_key<T: ?Sized + Serialize>(&mut self, key: &T) -> Result<(), Error> {
        self.ser.check_fail()?;
        key.serialize(&mut *self.ser)
    }

    fn serialize_value<T: ?Sized + Serialize>(&mut self, value: &T) -> Result<(), Error> {
        self.ser.check_fail()?;
        value.serialize(&mut *self.ser)
    }

    fn end(self) -> Result<(), Error> {
        Ok(())
    }
}

impl SerializeStruct for ArityCompound<'_, '_> {
    type Ok = ();
    type Error = Error;

    fn serialize_field<T: ?Sized + Serialize>(
        &mut self,
        _key: &'static str,
        value: &T,
    ) -> Result<(), Error> {
        self.ser.check_fail()?;
        value.serialize(&mut *self.ser)
    }

    fn end(self) -> Result<(), Error> {
        Ok(())
    }
}

impl SerializeTupleVariant for ArityCompound<'_, '_> {
    type Ok = ();
    type Error = Error;

    fn serialize_field<T: ?Sized + Serialize>(&mut self, value: &T) -> Result<(), Error> {
        self.ser.check_fail()?;
        value.serialize(&mut *self.ser)
    }

    fn end(self) -> Result<(), Error> {
        Ok(())
    }
}

impl SerializeStructVariant for ArityCompound<'_, '_> {
    type Ok = ();
    type Error = Error;

    fn serialize_field<T: ?Sized + Serialize>(
        &mut self,
        _key: &'static str,
        value: &T,
    ) -> Result<(), Error> {
        self.ser.check_fail()?;
        value.serialize(&mut *self.ser)
    }

    fn end(self) -> Result<(), Error> {
        Ok(())
    }
}

impl<'a, 'b> Serializer for &'a mut ArityBinarySerializer<'b> {
    type Ok = ();
    type Error = Error;
    type SerializeSeq = ArityCompound<'a, 'b>;
    type SerializeTuple = ArityCompound<'a, 'b>;
    type SerializeTupleStruct = ser::Impossible<(), Error>;
    type SerializeTupleVariant = ArityCompound<'a, 'b>;
    type SerializeMap = ArityCompound<'a, 'b>;
    type SerializeStruct = ArityCompound<'a, 'b>;
    type SerializeStructVariant = ArityCompound<'a, 'b>;

    fn is_human_readable(&self) -> bool {
        self.human_readable
    }

    fn serialize_bool(self, _v: bool) -> Result<(), Error> {
        Err(Error(String::from("unsupported")))
    }
    fn serialize_i8(self, _v: i8) -> Result<(), Error> {
        Err(Error(String::from("unsupported")))
    }
    fn serialize_i16(self, _v: i16) -> Result<(), Error> {
        Err(Error(String::from("unsupported")))
    }
    fn serialize_i32(self, _v: i32) -> Result<(), Error> {
        Err(Error(String::from("unsupported")))
    }
    fn serialize_i64(self, _v: i64) -> Result<(), Error> {
        Err(Error(String::from("unsupported")))
    }
    fn serialize_u8(self, _v: u8) -> Result<(), Error> {
        Err(Error(String::from("unsupported")))
    }
    fn serialize_u16(self, v: u16) -> Result<(), Error> {
        self.out.push(BinToken::U16(v));
        Ok(())
    }
    fn serialize_u32(self, v: u32) -> Result<(), Error> {
        self.out.push(BinToken::U32(v));
        Ok(())
    }
    fn serialize_u64(self, v: u64) -> Result<(), Error> {
        self.out.push(BinToken::U64(v));
        Ok(())
    }
    fn serialize_f32(self, _v: f32) -> Result<(), Error> {
        Err(Error(String::from("unsupported")))
    }
    fn serialize_f64(self, _v: f64) -> Result<(), Error> {
        Err(Error(String::from("unsupported")))
    }
    fn serialize_char(self, _v: char) -> Result<(), Error> {
        Err(Error(String::from("unsupported")))
    }
    fn serialize_str(self, v: &str) -> Result<(), Error> {
        self.out.push(BinToken::Str(String::from(v)));
        Ok(())
    }
    fn serialize_bytes(self, _v: &[u8]) -> Result<(), Error> {
        Err(Error(String::from("unsupported")))
    }
    fn serialize_none(self) -> Result<(), Error> {
        Err(Error(String::from("unsupported")))
    }
    fn serialize_some<T: ?Sized + Serialize>(self, _v: &T) -> Result<(), Error> {
        Err(Error(String::from("unsupported")))
    }
    fn serialize_unit(self) -> Result<(), Error> {
        Err(Error(String::from("unsupported")))
    }
    fn serialize_unit_struct(self, _name: &'static str) -> Result<(), Error> {
        Err(Error(String::from("unsupported")))
    }
    fn serialize_unit_variant(
        self,
        _name: &'static str,
        _idx: u32,
        _variant: &'static str,
    ) -> Result<(), Error> {
        Err(Error(String::from("unsupported")))
    }
    fn serialize_newtype_struct<T: ?Sized + Serialize>(
        self,
        _name: &'static str,
        value: &T,
    ) -> Result<(), Error> {
        value.serialize(self)
    }
    fn serialize_newtype_variant<T: ?Sized + Serialize>(
        self,
        _name: &'static str,
        variant_index: u32,
        _variant: &'static str,
        value: &T,
    ) -> Result<(), Error> {
        self.check_fail()?;
        self.out.push(BinToken::U32(variant_index));
        value.serialize(self)
    }
    fn serialize_seq(self, len: Option<usize>) -> Result<Self::SerializeSeq, Error> {
        self.check_fail()?;
        let count = len.ok_or_else(|| Error(String::from("seq length required")))?;
        self.out.push(BinToken::U64(count as u64));
        Ok(ArityCompound { ser: self })
    }
    fn serialize_tuple(self, _len: usize) -> Result<Self::SerializeTuple, Error> {
        self.check_fail()?;
        Ok(ArityCompound { ser: self })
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
        variant_index: u32,
        _variant: &'static str,
        _len: usize,
    ) -> Result<Self::SerializeTupleVariant, Error> {
        self.check_fail()?;
        self.out.push(BinToken::U32(variant_index));
        Ok(ArityCompound { ser: self })
    }
    fn serialize_map(self, _len: Option<usize>) -> Result<Self::SerializeMap, Error> {
        self.check_fail()?;
        Ok(ArityCompound { ser: self })
    }
    fn serialize_struct(
        self,
        _name: &'static str,
        _len: usize,
    ) -> Result<Self::SerializeStruct, Error> {
        self.check_fail()?;
        Ok(ArityCompound { ser: self })
    }
    fn serialize_struct_variant(
        self,
        _name: &'static str,
        variant_index: u32,
        _variant: &'static str,
        _len: usize,
    ) -> Result<Self::SerializeStructVariant, Error> {
        self.check_fail()?;
        self.out.push(BinToken::U32(variant_index));
        Ok(ArityCompound { ser: self })
    }
}

impl ser::SerializeTuple for ArityCompound<'_, '_> {
    type Ok = ();
    type Error = Error;

    fn serialize_element<T: ?Sized + Serialize>(&mut self, value: &T) -> Result<(), Error> {
        self.ser.check_fail()?;
        value.serialize(&mut *self.ser)
    }

    fn end(self) -> Result<(), Error> {
        Ok(())
    }
}

/// Genuine arity-driven compact binary deserializer mirroring `bincode` 1.3.3:
/// - `deserialize_struct` reads strictly `fields.len()` elements without peeking length.
/// - `deserialize_enum` reads the variant discriminator followed by exact variant arity.
/// - `deserialize_any` and `deserialize_ignored_any` are explicitly rejected.
struct ArityBinaryDeserializer {
    tokens: Vec<BinToken>,
    pos: usize,
}

impl ArityBinaryDeserializer {
    fn next_token(&mut self) -> Result<BinToken, Error> {
        if self.pos < self.tokens.len() {
            let tok = self.tokens[self.pos].clone();
            self.pos += 1;
            Ok(tok)
        } else {
            Err(Error(String::from("unexpected end of compact stream")))
        }
    }
}

struct AritySeqAccess<'a> {
    de: &'a mut ArityBinaryDeserializer,
    remaining: usize,
}

impl<'de> SeqAccess<'de> for AritySeqAccess<'_> {
    type Error = Error;

    fn next_element_seed<T: DeserializeSeed<'de>>(
        &mut self,
        seed: T,
    ) -> Result<Option<T::Value>, Error> {
        if self.remaining > 0 {
            self.remaining -= 1;
            seed.deserialize(&mut *self.de).map(Some)
        } else {
            Ok(None)
        }
    }
}

struct ArityEnumAccess<'a> {
    de: &'a mut ArityBinaryDeserializer,
}

impl<'de> EnumAccess<'de> for ArityEnumAccess<'_> {
    type Error = Error;
    type Variant = Self;

    fn variant_seed<V: DeserializeSeed<'de>>(
        self,
        seed: V,
    ) -> Result<(V::Value, Self::Variant), Error> {
        let variant = seed.deserialize(&mut *self.de)?;
        Ok((variant, self))
    }
}

impl<'de> VariantAccess<'de> for ArityEnumAccess<'_> {
    type Error = Error;

    fn unit_variant(self) -> Result<(), Error> {
        Err(Error(String::from("unexpected unit variant")))
    }

    fn newtype_variant_seed<T: DeserializeSeed<'de>>(self, seed: T) -> Result<T::Value, Error> {
        seed.deserialize(&mut *self.de)
    }

    fn tuple_variant<V: Visitor<'de>>(self, len: usize, visitor: V) -> Result<V::Value, Error> {
        de::Deserializer::deserialize_tuple(&mut *self.de, len, visitor)
    }

    fn struct_variant<V: Visitor<'de>>(
        self,
        fields: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Error> {
        de::Deserializer::deserialize_tuple(&mut *self.de, fields.len(), visitor)
    }
}

impl<'de> de::Deserializer<'de> for &mut ArityBinaryDeserializer {
    type Error = Error;

    fn is_human_readable(&self) -> bool {
        false
    }

    fn deserialize_any<V: Visitor<'de>>(self, _visitor: V) -> Result<V::Value, Error> {
        Err(Error(String::from("deserialize_any is not supported")))
    }

    fn deserialize_u16<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        match self.next_token()? {
            BinToken::U16(v) => visitor.visit_u16(v),
            other => Err(Error(format!("expected u16, got {other:?}"))),
        }
    }

    fn deserialize_u32<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        match self.next_token()? {
            BinToken::U32(v) => visitor.visit_u32(v),
            other => Err(Error(format!("expected u32, got {other:?}"))),
        }
    }

    fn deserialize_u64<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        match self.next_token()? {
            BinToken::U64(v) => visitor.visit_u64(v),
            other => Err(Error(format!("expected u64, got {other:?}"))),
        }
    }

    fn deserialize_str<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        match self.next_token()? {
            BinToken::Str(s) => visitor.visit_str(&s),
            other => Err(Error(format!("expected str, got {other:?}"))),
        }
    }

    fn deserialize_string<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        match self.next_token()? {
            BinToken::Str(s) => visitor.visit_string(s),
            other => Err(Error(format!("expected string, got {other:?}"))),
        }
    }

    fn deserialize_identifier<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        match self.next_token()? {
            BinToken::U32(v) => visitor.visit_u32(v),
            BinToken::Str(s) => visitor.visit_str(&s),
            BinToken::U16(v) => visitor.visit_u16(v),
            BinToken::U64(v) => visitor.visit_u64(v),
            BinToken::NotEnum => visitor.visit_unit(),
        }
    }

    fn deserialize_newtype_struct<V: Visitor<'de>>(
        self,
        _name: &'static str,
        visitor: V,
    ) -> Result<V::Value, Error> {
        visitor.visit_newtype_struct(self)
    }

    fn deserialize_seq<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        let len = match self.next_token()? {
            BinToken::U64(n) => usize::try_from(n).map_err(|e| Error(format!("{e}")))?,
            other => return Err(Error(format!("expected seq length u64, got {other:?}"))),
        };
        visitor.visit_seq(AritySeqAccess { de: self, remaining: len })
    }

    fn deserialize_tuple<V: Visitor<'de>>(self, len: usize, visitor: V) -> Result<V::Value, Error> {
        visitor.visit_seq(AritySeqAccess { de: self, remaining: len })
    }

    fn deserialize_struct<V: Visitor<'de>>(
        self,
        _name: &'static str,
        fields: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Error> {
        self.deserialize_tuple(fields.len(), visitor)
    }

    fn deserialize_enum<V: Visitor<'de>>(
        self,
        _name: &'static str,
        _variants: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Error> {
        if matches!(self.tokens.get(self.pos), Some(BinToken::NotEnum)) {
            self.pos += 1;
            return visitor.visit_unit();
        }
        visitor.visit_enum(ArityEnumAccess { de: self })
    }

    fn deserialize_ignored_any<V: Visitor<'de>>(self, _visitor: V) -> Result<V::Value, Error> {
        Err(Error(String::from("deserialize_ignored_any is not supported")))
    }

    serde::forward_to_deserialize_any! {
        bool i8 i16 i32 i64 u8 f32 f64 char bytes byte_buf option unit
        unit_struct tuple_struct map
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Value {
    U16(u16),
    U32(u32),
    U64(u64),
    Str(String),
    Seq(Vec<Value>),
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
    let _hr_native = to_arity_tokens(&native, true, None)?;
    for fail_step in 0..=4 {
        assert!(to_arity_tokens(&native, true, Some(fail_step)).is_err());
    }
    for fail_step in 0..=2 {
        assert!(to_arity_tokens(&native, false, Some(fail_step)).is_err());
    }
    let arity_native = to_arity_tokens(&native, false, None)?;
    assert_eq!(from_arity_tokens::<NativeTransition>(arity_native)?, native);
    let encoded_native = to_value(&native, false, None)?;
    assert_eq!(from_value::<NativeTransition>(encoded_native.clone(), false)?, native);
    assert!(from_value::<NativeTransition>(encoded_native.clone(), true).is_err());
    if let Value::Seq(mut extra) = encoded_native {
        extra.push(Value::Str("trailing".to_owned()));
        assert!(from_value::<NativeTransition>(Value::Seq(extra), false).is_err());
    }

    let llm =
        LlmTransition::new(StepLabel::try_new("implement".to_owned())?, CapabilityClass::Implement);
    let _hr_llm = to_arity_tokens(&llm, true, None)?;
    for fail_step in 0..=4 {
        assert!(to_arity_tokens(&llm, true, Some(fail_step)).is_err());
    }
    for fail_step in 0..=2 {
        assert!(to_arity_tokens(&llm, false, Some(fail_step)).is_err());
    }
    let arity_llm = to_arity_tokens(&llm, false, None)?;
    assert_eq!(from_arity_tokens::<LlmTransition>(arity_llm)?, llm);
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
    let _hr_native = to_arity_tokens(&native_action, true, None)?;
    for fail_step in 0..=6 {
        assert!(to_arity_tokens(&native_action, true, Some(fail_step)).is_err());
    }
    for fail_step in 0..=3 {
        assert!(to_arity_tokens(&native_action, false, Some(fail_step)).is_err());
    }
    let encoded_native = to_arity_tokens(&native_action, false, None)?;
    assert_eq!(
        encoded_native,
        vec![
            BinToken::U32(0),
            BinToken::Str("verify-gate".to_owned()),
            BinToken::Str("verify_gate".to_owned()),
        ]
    );
    assert_eq!(from_arity_tokens::<WorkflowAction>(encoded_native.clone())?, native_action);
    let mut extra_native = encoded_native;
    extra_native.push(BinToken::Str("trailing".to_owned()));
    assert!(from_arity_tokens::<WorkflowAction>(extra_native).is_err());

    let llm_action = WorkflowAction::llm(
        StepLabel::try_new("implement".to_owned())?,
        CapabilityClass::Implement,
    );
    let _hr_llm = to_arity_tokens(&llm_action, true, None)?;
    for fail_step in 0..=6 {
        assert!(to_arity_tokens(&llm_action, true, Some(fail_step)).is_err());
    }
    for fail_step in 0..=3 {
        assert!(to_arity_tokens(&llm_action, false, Some(fail_step)).is_err());
    }
    let encoded_llm = to_arity_tokens(&llm_action, false, None)?;
    assert_eq!(
        encoded_llm,
        vec![
            BinToken::U32(1),
            BinToken::Str("implement".to_owned()),
            BinToken::Str("implement".to_owned()),
        ]
    );
    assert_eq!(from_arity_tokens::<WorkflowAction>(encoded_llm.clone())?, llm_action);
    let mut extra_llm = encoded_llm;
    extra_llm.push(BinToken::Str("trailing".to_owned()));
    assert!(from_arity_tokens::<WorkflowAction>(extra_llm).is_err());

    // Back-to-back stream round-trip proves exact arity framing with no delimiters.
    let pair = vec![native_action, llm_action];
    let encoded_pair = to_arity_tokens(&pair, false, None)?;
    assert_eq!(from_arity_tokens::<Vec<WorkflowAction>>(encoded_pair)?, pair);
    Ok(())
}

#[test]
fn workflow_actions_reject_invalid_compact_and_numeric_discriminators() {
    assert!(from_arity_tokens::<WorkflowAction>(vec![]).is_err());
    assert!(from_arity_tokens::<WorkflowAction>(vec![BinToken::NotEnum]).is_err());
    // Replace only the discriminator in an otherwise complete valid payload sequence.
    assert!(
        from_arity_tokens::<WorkflowAction>(vec![
            BinToken::U32(2),
            BinToken::Str("verify-gate".to_owned()),
            BinToken::Str("verify_gate".to_owned()),
        ])
        .is_err()
    );
    assert!(
        from_arity_tokens::<WorkflowAction>(vec![
            BinToken::U16(0),
            BinToken::Str("verify-gate".to_owned()),
            BinToken::Str("verify_gate".to_owned()),
        ])
        .is_err()
    );
    assert!(
        from_arity_tokens::<WorkflowAction>(vec![
            BinToken::Str("x".repeat(256)),
            BinToken::Str("verify-gate".to_owned()),
            BinToken::Str("verify_gate".to_owned()),
        ])
        .is_err()
    );
    assert!(
        serde_json::from_str::<WorkflowAction>(
            r#"{"kind":0,"label":"verify-gate","operation":"verify_gate"}"#
        )
        .is_err()
    );
    assert!(
        serde_json::from_str::<WorkflowAction>(
            r#"{"kind":1,"label":"implement","capability":"implement"}"#
        )
        .is_err()
    );
    assert!(from_arity_tokens::<WorkflowAction>(vec![BinToken::U32(0)]).is_err());
    assert!(
        from_arity_tokens::<WorkflowAction>(vec![
            BinToken::U32(0),
            BinToken::Str(String::new()),
            BinToken::Str("verify_gate".to_owned()),
        ])
        .is_err()
    );
    assert!(
        from_arity_tokens::<WorkflowAction>(vec![
            BinToken::U32(0),
            BinToken::Str("verify-gate".to_owned()),
        ])
        .is_err()
    );
    assert!(
        from_arity_tokens::<WorkflowAction>(vec![
            BinToken::U32(0),
            BinToken::Str("verify-gate".to_owned()),
            BinToken::Str("bogus".to_owned()),
        ])
        .is_err()
    );
    assert!(
        from_arity_tokens::<WorkflowAction>(vec![
            BinToken::U32(1),
            BinToken::Str("implement".to_owned()),
        ])
        .is_err()
    );
    assert!(
        from_arity_tokens::<WorkflowAction>(vec![
            BinToken::U32(1),
            BinToken::Str("implement".to_owned()),
            BinToken::Str("bogus".to_owned()),
        ])
        .is_err()
    );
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
    let arity_route = to_arity_tokens(&route, false, None)?;
    assert_eq!(from_arity_tokens::<ModelRoute>(arity_route)?, route);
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
    let arity_policy = to_arity_tokens(&policy, false, None)?;
    assert_eq!(from_arity_tokens::<RoutingPolicy>(arity_policy)?, policy);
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
    let arity_summary = to_arity_tokens(&summary, false, None)?;
    assert_eq!(from_arity_tokens::<WorkflowCostSummary>(arity_summary)?, summary);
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
    let _hr_native = to_arity_tokens(&native_plan, true, None)?;
    for fail_step in 0..=4 {
        assert!(to_arity_tokens(&native_plan, true, Some(fail_step)).is_err());
    }
    assert!(to_arity_tokens(&native_plan, false, Some(0)).is_err());
    let encoded_native = to_arity_tokens(&native_plan, false, None)?;
    assert_eq!(encoded_native, vec![BinToken::U32(0), BinToken::Str("format_check".to_owned())]);
    assert_eq!(from_arity_tokens::<ActionExecutionPlan>(encoded_native.clone())?, native_plan);
    let mut extra_native = encoded_native;
    extra_native.push(BinToken::Str("trailing".to_owned()));
    assert!(from_arity_tokens::<ActionExecutionPlan>(extra_native).is_err());

    let route = ModelRoute::new(
        ProviderFamily::Gemini,
        ModelName::try_new("gemini-2.5-pro".to_owned())?,
        TokenBudget::const_new::<96_000>(),
    );
    let llm_plan = ActionExecutionPlan::Llm { capability: CapabilityClass::Review, route };
    let _hr_llm = to_arity_tokens(&llm_plan, true, None)?;
    for fail_step in 0..=6 {
        assert!(to_arity_tokens(&llm_plan, true, Some(fail_step)).is_err());
    }
    for fail_step in 0..=2 {
        assert!(to_arity_tokens(&llm_plan, false, Some(fail_step)).is_err());
    }
    let encoded_llm = to_arity_tokens(&llm_plan, false, None)?;
    assert_eq!(
        encoded_llm,
        vec![
            BinToken::U32(1),
            BinToken::Str("review".to_owned()),
            BinToken::Str("gemini".to_owned()),
            BinToken::Str("gemini-2.5-pro".to_owned()),
            BinToken::U32(96_000),
        ]
    );
    assert_eq!(from_arity_tokens::<ActionExecutionPlan>(encoded_llm.clone())?, llm_plan);
    let mut extra_llm = encoded_llm;
    extra_llm.push(BinToken::Str("trailing".to_owned()));
    assert!(from_arity_tokens::<ActionExecutionPlan>(extra_llm).is_err());

    // Back-to-back mixed stream round-trip proves exact arity framing across variants.
    let pair = vec![native_plan.clone(), llm_plan.clone()];
    let encoded_pair = to_arity_tokens(&pair, false, None)?;
    assert_eq!(from_arity_tokens::<Vec<ActionExecutionPlan>>(encoded_pair)?, pair);

    let action = WorkflowAction::native(
        StepLabel::try_new("format-check".to_owned())?,
        NativeOperation::FormatCheck,
    );
    let mixed = (action, native_plan, llm_plan);
    let encoded_mixed = to_arity_tokens(&mixed, false, None)?;
    assert_eq!(
        from_arity_tokens::<(WorkflowAction, ActionExecutionPlan, ActionExecutionPlan)>(
            encoded_mixed
        )?,
        mixed
    );
    Ok(())
}

#[test]
fn action_execution_plans_reject_invalid_compact_and_numeric_discriminators() {
    assert!(from_arity_tokens::<ActionExecutionPlan>(vec![]).is_err());
    assert!(from_arity_tokens::<ActionExecutionPlan>(vec![BinToken::NotEnum]).is_err());
    // Replace only the discriminator in an otherwise complete valid payload sequence.
    assert!(
        from_arity_tokens::<ActionExecutionPlan>(vec![
            BinToken::U32(2),
            BinToken::Str("format_check".to_owned()),
        ])
        .is_err()
    );
    assert!(
        from_arity_tokens::<ActionExecutionPlan>(vec![
            BinToken::U16(0),
            BinToken::Str("format_check".to_owned()),
        ])
        .is_err()
    );
    assert!(
        from_arity_tokens::<ActionExecutionPlan>(vec![
            BinToken::Str("x".repeat(256)),
            BinToken::Str("format_check".to_owned()),
        ])
        .is_err()
    );
    assert!(
        serde_json::from_str::<ActionExecutionPlan>(r#"{"kind":0,"operation":"format_check"}"#)
            .is_err()
    );
    assert!(
        serde_json::from_str::<ActionExecutionPlan>(
            r#"{"kind":1,"capability":"review","route":{"provider":"gemini","model":"gemini-2.5-pro","token_budget":96000}}"#
        )
        .is_err()
    );
    assert!(from_arity_tokens::<ActionExecutionPlan>(vec![BinToken::U32(0)]).is_err());
    assert!(
        from_arity_tokens::<ActionExecutionPlan>(vec![
            BinToken::U32(0),
            BinToken::Str("bogus".to_owned()),
        ])
        .is_err()
    );
    let valid_llm_tokens = vec![
        BinToken::U32(1),
        BinToken::Str("review".to_owned()),
        BinToken::Str("gemini".to_owned()),
        BinToken::Str("gemini-2.5-pro".to_owned()),
        BinToken::U32(96_000),
    ];
    let mut bad_llm_capability = valid_llm_tokens.clone();
    bad_llm_capability[1] = BinToken::Str("bogus".to_owned());
    let mut bad_llm_provider = valid_llm_tokens;
    bad_llm_provider[2] = BinToken::U32(99);

    assert!(from_arity_tokens::<ActionExecutionPlan>(vec![BinToken::U32(1)]).is_err());
    assert!(from_arity_tokens::<ActionExecutionPlan>(bad_llm_capability).is_err());
    assert!(
        from_arity_tokens::<ActionExecutionPlan>(vec![
            BinToken::U32(1),
            BinToken::Str("review".to_owned()),
        ])
        .is_err()
    );
    assert!(from_arity_tokens::<ActionExecutionPlan>(bad_llm_provider).is_err());
}
