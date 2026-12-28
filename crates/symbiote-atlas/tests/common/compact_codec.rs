// Arity-driven compact binary test codec mirroring `bincode` 1.3.3 for Serde unit and property tests.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::fmt;

use serde::de::{self, DeserializeSeed, EnumAccess, SeqAccess, VariantAccess, Visitor};
use serde::ser::{
    self, Serialize, SerializeMap, SerializeSeq, SerializeStruct, SerializeStructVariant,
    SerializeTuple, SerializeTupleVariant, Serializer,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum BinToken {
    U16(u16),
    U32(u32),
    U64(u64),
    Str(String),
    NotEnum,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct CodecError(pub(crate) String);

impl fmt::Display for CodecError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl core::error::Error for CodecError {}

impl ser::Error for CodecError {
    fn custom<T: fmt::Display>(msg: T) -> Self {
        Self(format!("{msg}"))
    }
}

impl de::Error for CodecError {
    fn custom<T: fmt::Display>(msg: T) -> Self {
        Self(format!("{msg}"))
    }
}

pub(crate) fn encode_tokens<T: Serialize>(
    value: &T,
    human_readable: bool,
    fail_at: Option<usize>,
) -> Result<Vec<BinToken>, CodecError> {
    let mut out = Vec::new();
    let mut step = 0usize;
    value.serialize(&mut TokenSerializer {
        out: &mut out,
        human_readable,
        fail_at,
        step: &mut step,
    })?;
    Ok(out)
}

pub(crate) fn decode_tokens<'de, T: serde::Deserialize<'de>>(
    tokens: Vec<BinToken>,
) -> Result<T, CodecError> {
    decode_tokens_with_mode(tokens, false)
}

pub(crate) fn decode_tokens_with_mode<'de, T: serde::Deserialize<'de>>(
    tokens: Vec<BinToken>,
    human_readable: bool,
) -> Result<T, CodecError> {
    let mut de = ArityBinaryDeserializer { tokens, pos: 0, human_readable };
    let value = T::deserialize(&mut de)?;
    if de.pos != de.tokens.len() {
        return Err(CodecError(String::from("trailing compact tokens")));
    }
    Ok(value)
}

pub(super) struct TokenSerializer<'a> {
    pub(super) out: &'a mut Vec<BinToken>,
    pub(super) human_readable: bool,
    pub(super) fail_at: Option<usize>,
    pub(super) step: &'a mut usize,
}

impl TokenSerializer<'_> {
    fn check_fail(&mut self) -> Result<(), CodecError> {
        let current = *self.step;
        *self.step += 1;
        if self.fail_at == Some(current) {
            return Err(CodecError(String::from("injected serialize failure")));
        }
        Ok(())
    }
}

pub(super) struct TokenCompound<'a, 'b> {
    ser: &'a mut TokenSerializer<'b>,
}

impl SerializeSeq for TokenCompound<'_, '_> {
    type Ok = ();
    type Error = CodecError;

    fn serialize_element<T: ?Sized + Serialize>(&mut self, value: &T) -> Result<(), CodecError> {
        self.ser.check_fail()?;
        value.serialize(&mut *self.ser)
    }

    fn end(self) -> Result<(), CodecError> {
        Ok(())
    }
}

impl SerializeTuple for TokenCompound<'_, '_> {
    type Ok = ();
    type Error = CodecError;

    fn serialize_element<T: ?Sized + Serialize>(&mut self, value: &T) -> Result<(), CodecError> {
        self.ser.check_fail()?;
        value.serialize(&mut *self.ser)
    }

    fn end(self) -> Result<(), CodecError> {
        Ok(())
    }
}

impl SerializeMap for TokenCompound<'_, '_> {
    type Ok = ();
    type Error = CodecError;

    fn serialize_key<T: ?Sized + Serialize>(&mut self, key: &T) -> Result<(), CodecError> {
        self.ser.check_fail()?;
        key.serialize(&mut *self.ser)
    }

    fn serialize_value<T: ?Sized + Serialize>(&mut self, value: &T) -> Result<(), CodecError> {
        self.ser.check_fail()?;
        value.serialize(&mut *self.ser)
    }

    fn end(self) -> Result<(), CodecError> {
        Ok(())
    }
}

impl SerializeStruct for TokenCompound<'_, '_> {
    type Ok = ();
    type Error = CodecError;

    fn serialize_field<T: ?Sized + Serialize>(
        &mut self,
        _key: &'static str,
        value: &T,
    ) -> Result<(), CodecError> {
        self.ser.check_fail()?;
        value.serialize(&mut *self.ser)
    }

    fn end(self) -> Result<(), CodecError> {
        Ok(())
    }
}

impl SerializeTupleVariant for TokenCompound<'_, '_> {
    type Ok = ();
    type Error = CodecError;

    fn serialize_field<T: ?Sized + Serialize>(&mut self, value: &T) -> Result<(), CodecError> {
        self.ser.check_fail()?;
        value.serialize(&mut *self.ser)
    }

    fn end(self) -> Result<(), CodecError> {
        Ok(())
    }
}

impl SerializeStructVariant for TokenCompound<'_, '_> {
    type Ok = ();
    type Error = CodecError;

    fn serialize_field<T: ?Sized + Serialize>(
        &mut self,
        _key: &'static str,
        value: &T,
    ) -> Result<(), CodecError> {
        self.ser.check_fail()?;
        value.serialize(&mut *self.ser)
    }

    fn end(self) -> Result<(), CodecError> {
        Ok(())
    }
}

fn unsupported<T>() -> Result<T, CodecError> {
    Err(CodecError(String::from("unsupported")))
}

impl<'a, 'b> Serializer for &'a mut TokenSerializer<'b> {
    type Ok = ();
    type Error = CodecError;
    type SerializeSeq = TokenCompound<'a, 'b>;
    type SerializeTuple = TokenCompound<'a, 'b>;
    type SerializeTupleStruct = ser::Impossible<(), CodecError>;
    type SerializeTupleVariant = TokenCompound<'a, 'b>;
    type SerializeMap = TokenCompound<'a, 'b>;
    type SerializeStruct = TokenCompound<'a, 'b>;
    type SerializeStructVariant = TokenCompound<'a, 'b>;

    fn is_human_readable(&self) -> bool {
        self.human_readable
    }

    fn serialize_bool(self, _v: bool) -> Result<(), CodecError> {
        unsupported()
    }
    fn serialize_i8(self, _v: i8) -> Result<(), CodecError> {
        unsupported()
    }
    fn serialize_i16(self, _v: i16) -> Result<(), CodecError> {
        unsupported()
    }
    fn serialize_i32(self, _v: i32) -> Result<(), CodecError> {
        unsupported()
    }
    fn serialize_i64(self, _v: i64) -> Result<(), CodecError> {
        unsupported()
    }
    fn serialize_u8(self, _v: u8) -> Result<(), CodecError> {
        unsupported()
    }
    fn serialize_u16(self, v: u16) -> Result<(), CodecError> {
        self.out.push(BinToken::U16(v));
        Ok(())
    }
    fn serialize_u32(self, v: u32) -> Result<(), CodecError> {
        self.out.push(BinToken::U32(v));
        Ok(())
    }
    fn serialize_u64(self, v: u64) -> Result<(), CodecError> {
        self.out.push(BinToken::U64(v));
        Ok(())
    }
    fn serialize_f32(self, _v: f32) -> Result<(), CodecError> {
        unsupported()
    }
    fn serialize_f64(self, _v: f64) -> Result<(), CodecError> {
        unsupported()
    }
    fn serialize_char(self, _v: char) -> Result<(), CodecError> {
        unsupported()
    }
    fn serialize_str(self, v: &str) -> Result<(), CodecError> {
        self.out.push(BinToken::Str(String::from(v)));
        Ok(())
    }
    fn serialize_bytes(self, _v: &[u8]) -> Result<(), CodecError> {
        unsupported()
    }
    fn serialize_none(self) -> Result<(), CodecError> {
        unsupported()
    }
    fn serialize_some<T: ?Sized + Serialize>(self, _v: &T) -> Result<(), CodecError> {
        unsupported()
    }
    fn serialize_unit(self) -> Result<(), CodecError> {
        unsupported()
    }
    fn serialize_unit_struct(self, _name: &'static str) -> Result<(), CodecError> {
        unsupported()
    }
    fn serialize_unit_variant(
        self,
        _name: &'static str,
        _idx: u32,
        _variant: &'static str,
    ) -> Result<(), CodecError> {
        unsupported()
    }
    fn serialize_newtype_struct<T: ?Sized + Serialize>(
        self,
        _name: &'static str,
        value: &T,
    ) -> Result<(), CodecError> {
        value.serialize(self)
    }
    fn serialize_newtype_variant<T: ?Sized + Serialize>(
        self,
        _name: &'static str,
        variant_index: u32,
        _variant: &'static str,
        value: &T,
    ) -> Result<(), CodecError> {
        self.check_fail()?;
        self.out.push(BinToken::U32(variant_index));
        value.serialize(self)
    }
    fn serialize_seq(self, len: Option<usize>) -> Result<Self::SerializeSeq, CodecError> {
        self.check_fail()?;
        let count = len.ok_or_else(|| CodecError(String::from("seq length required")))?;
        self.out.push(BinToken::U64(count as u64));
        Ok(TokenCompound { ser: self })
    }
    fn serialize_tuple(self, _len: usize) -> Result<Self::SerializeTuple, CodecError> {
        self.check_fail()?;
        Ok(TokenCompound { ser: self })
    }
    fn serialize_tuple_struct(
        self,
        _name: &'static str,
        _len: usize,
    ) -> Result<Self::SerializeTupleStruct, CodecError> {
        unsupported()
    }
    fn serialize_tuple_variant(
        self,
        _name: &'static str,
        variant_index: u32,
        _variant: &'static str,
        _len: usize,
    ) -> Result<Self::SerializeTupleVariant, CodecError> {
        self.check_fail()?;
        self.out.push(BinToken::U32(variant_index));
        Ok(TokenCompound { ser: self })
    }
    fn serialize_map(self, _len: Option<usize>) -> Result<Self::SerializeMap, CodecError> {
        self.check_fail()?;
        Ok(TokenCompound { ser: self })
    }
    fn serialize_struct(
        self,
        _name: &'static str,
        _len: usize,
    ) -> Result<Self::SerializeStruct, CodecError> {
        self.check_fail()?;
        Ok(TokenCompound { ser: self })
    }
    fn serialize_struct_variant(
        self,
        _name: &'static str,
        variant_index: u32,
        _variant: &'static str,
        _len: usize,
    ) -> Result<Self::SerializeStructVariant, CodecError> {
        self.check_fail()?;
        self.out.push(BinToken::U32(variant_index));
        Ok(TokenCompound { ser: self })
    }
}

pub(super) struct ArityBinaryDeserializer {
    pub(super) tokens: Vec<BinToken>,
    pub(super) pos: usize,
    pub(super) human_readable: bool,
}

impl ArityBinaryDeserializer {
    fn next_token(&mut self) -> Result<BinToken, CodecError> {
        if self.pos < self.tokens.len() {
            let tok = self.tokens[self.pos].clone();
            self.pos += 1;
            Ok(tok)
        } else {
            Err(CodecError(String::from("unexpected end of compact stream")))
        }
    }
}

struct AritySeqAccess<'a> {
    de: &'a mut ArityBinaryDeserializer,
    remaining: usize,
}

impl<'de> SeqAccess<'de> for AritySeqAccess<'_> {
    type Error = CodecError;

    fn next_element_seed<T: DeserializeSeed<'de>>(
        &mut self,
        seed: T,
    ) -> Result<Option<T::Value>, CodecError> {
        if self.remaining > 0 {
            self.remaining -= 1;
            seed.deserialize(&mut *self.de).map(Some)
        } else {
            Ok(None)
        }
    }
}

pub(super) struct BinaryEnumAccess<'a> {
    pub(super) de: &'a mut ArityBinaryDeserializer,
}

impl<'de> EnumAccess<'de> for BinaryEnumAccess<'_> {
    type Error = CodecError;
    type Variant = Self;

    fn variant_seed<V: DeserializeSeed<'de>>(
        self,
        seed: V,
    ) -> Result<(V::Value, Self::Variant), CodecError> {
        let variant = seed.deserialize(&mut *self.de)?;
        Ok((variant, self))
    }
}

impl<'de> VariantAccess<'de> for BinaryEnumAccess<'_> {
    type Error = CodecError;

    fn unit_variant(self) -> Result<(), CodecError> {
        unsupported()
    }

    fn newtype_variant_seed<T: DeserializeSeed<'de>>(
        self,
        seed: T,
    ) -> Result<T::Value, CodecError> {
        seed.deserialize(&mut *self.de)
    }

    fn tuple_variant<V: Visitor<'de>>(
        self,
        len: usize,
        visitor: V,
    ) -> Result<V::Value, CodecError> {
        de::Deserializer::deserialize_tuple(&mut *self.de, len, visitor)
    }

    fn struct_variant<V: Visitor<'de>>(
        self,
        fields: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, CodecError> {
        de::Deserializer::deserialize_tuple(&mut *self.de, fields.len(), visitor)
    }
}

impl<'de> de::Deserializer<'de> for &mut ArityBinaryDeserializer {
    type Error = CodecError;

    fn is_human_readable(&self) -> bool {
        self.human_readable
    }

    fn deserialize_any<V: Visitor<'de>>(self, _visitor: V) -> Result<V::Value, CodecError> {
        Err(CodecError(String::from("deserialize_any is not supported")))
    }

    fn deserialize_u16<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, CodecError> {
        match self.next_token()? {
            BinToken::U16(v) => visitor.visit_u16(v),
            other => Err(CodecError(format!("expected u16, got {other:?}"))),
        }
    }

    fn deserialize_u32<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, CodecError> {
        match self.next_token()? {
            BinToken::U32(v) => visitor.visit_u32(v),
            other => Err(CodecError(format!("expected u32, got {other:?}"))),
        }
    }

    fn deserialize_u64<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, CodecError> {
        match self.next_token()? {
            BinToken::U64(v) => visitor.visit_u64(v),
            other => Err(CodecError(format!("expected u64, got {other:?}"))),
        }
    }

    fn deserialize_str<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, CodecError> {
        match self.next_token()? {
            BinToken::Str(s) => visitor.visit_str(&s),
            other => Err(CodecError(format!("expected str, got {other:?}"))),
        }
    }

    fn deserialize_string<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, CodecError> {
        match self.next_token()? {
            BinToken::Str(s) => visitor.visit_string(s),
            other => Err(CodecError(format!("expected string, got {other:?}"))),
        }
    }

    fn deserialize_identifier<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, CodecError> {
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
    ) -> Result<V::Value, CodecError> {
        visitor.visit_newtype_struct(self)
    }

    fn deserialize_seq<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, CodecError> {
        let len = match self.next_token()? {
            BinToken::U64(n) => {
                let len_u32 = u32::try_from(n)
                    .map_err(|_| CodecError(format!("seq length overflow: {n}")))?;
                usize::try_from(len_u32)
                    .map_err(|_| CodecError(format!("seq length overflow: {n}")))?
            }
            other => return Err(CodecError(format!("expected seq length u64, got {other:?}"))),
        };
        visitor.visit_seq(AritySeqAccess { de: self, remaining: len })
    }

    fn deserialize_tuple<V: Visitor<'de>>(
        self,
        len: usize,
        visitor: V,
    ) -> Result<V::Value, CodecError> {
        visitor.visit_seq(AritySeqAccess { de: self, remaining: len })
    }

    fn deserialize_struct<V: Visitor<'de>>(
        self,
        _name: &'static str,
        fields: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, CodecError> {
        self.deserialize_tuple(fields.len(), visitor)
    }

    fn deserialize_enum<V: Visitor<'de>>(
        self,
        _name: &'static str,
        _variants: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, CodecError> {
        if matches!(self.tokens.get(self.pos), Some(BinToken::NotEnum)) {
            self.pos += 1;
            return visitor.visit_unit();
        }
        visitor.visit_enum(BinaryEnumAccess { de: self })
    }

    fn deserialize_ignored_any<V: Visitor<'de>>(self, _visitor: V) -> Result<V::Value, CodecError> {
        Err(CodecError(String::from("deserialize_ignored_any is not supported")))
    }

    serde::forward_to_deserialize_any! {
        bool i8 i16 i32 i64 u8 f32 f64 char bytes byte_buf option unit
        unit_struct tuple_struct map
    }
}
