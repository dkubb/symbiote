//! Arity-driven compact binary test codec mirroring `bincode` 1.3.3 for Serde unit and property tests.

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

struct TokenSerializer<'a> {
    out: &'a mut Vec<BinToken>,
    human_readable: bool,
    fail_at: Option<usize>,
    step: &'a mut usize,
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

struct TokenCompound<'a, 'b> {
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

struct ArityBinaryDeserializer {
    tokens: Vec<BinToken>,
    pos: usize,
    human_readable: bool,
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

struct BinaryEnumAccess<'a> {
    de: &'a mut ArityBinaryDeserializer,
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
            BinToken::U64(n) => usize::try_from(n).unwrap_or(usize::MAX),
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

#[cfg(test)]
mod tests {
    use alloc::string::{String, ToString};
    use alloc::vec;
    use alloc::vec::Vec;
    use serde::de::{Deserializer as _, VariantAccess as _};
    use serde::ser::Serializer as _;

    use super::{
        ArityBinaryDeserializer, BinToken, BinaryEnumAccess, CodecError, TokenSerializer,
        decode_tokens, encode_tokens,
    };

    struct OneElemVisitor;

    impl<'de> serde::de::Visitor<'de> for OneElemVisitor {
        type Value = u32;

        fn expecting(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
            f.write_str("one u32")
        }

        fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<u32, A::Error> {
            seq.next_element::<u32>()?.ok_or_else(|| serde::de::Error::invalid_length(0, &self))
        }

        fn visit_newtype_struct<D: serde::de::Deserializer<'de>>(
            self,
            deserializer: D,
        ) -> Result<u32, D::Error> {
            serde::Deserialize::deserialize(deserializer)
        }
    }

    #[test]
    fn enforces_scalar_seq_and_tuple_codec_contract() {
        assert_eq!(<CodecError as serde::ser::Error>::custom("ser").to_string(), "ser");
        assert_eq!(<CodecError as serde::de::Error>::custom("de").to_string(), "de");
        assert_eq!(encode_tokens(&7u16, false, None), Ok(vec![BinToken::U16(7)]));
        assert_eq!(encode_tokens(&8u32, false, None), Ok(vec![BinToken::U32(8)]));
        assert_eq!(encode_tokens(&9u64, false, None), Ok(vec![BinToken::U64(9)]));
        assert_eq!(decode_tokens::<u16>(vec![BinToken::U16(7)]), Ok(7));
        assert_eq!(decode_tokens::<u32>(vec![BinToken::U32(8)]), Ok(8));
        assert_eq!(decode_tokens::<u64>(vec![BinToken::U64(9)]), Ok(9));
        assert_eq!(
            decode_tokens::<String>(vec![BinToken::Str(String::from("ok"))]),
            Ok(String::from("ok"))
        );
        assert!(decode_tokens::<u16>(vec![BinToken::U32(1)]).is_err());
        assert!(decode_tokens::<u32>(vec![BinToken::U16(1)]).is_err());
        assert!(decode_tokens::<u64>(vec![BinToken::U16(1)]).is_err());
        assert!(decode_tokens::<String>(vec![BinToken::U16(1)]).is_err());
        assert!(decode_tokens::<u16>(vec![]).is_err());
        assert!(decode_tokens::<u32>(vec![]).is_err());
        assert!(decode_tokens::<u64>(vec![]).is_err());
        assert!(decode_tokens::<String>(vec![]).is_err());
        assert!(decode_tokens::<Vec<u32>>(vec![]).is_err());
        assert!(decode_tokens::<u16>(vec![BinToken::U16(1), BinToken::U16(2)]).is_err());

        let seq_tokens = encode_tokens(&vec![1u32, 2u32], false, None);
        assert_eq!(seq_tokens, Ok(vec![BinToken::U64(2), BinToken::U32(1), BinToken::U32(2)]));
        assert_eq!(
            decode_tokens::<Vec<u32>>(vec![BinToken::U64(2), BinToken::U32(1), BinToken::U32(2)]),
            Ok(vec![1, 2])
        );
        assert_eq!(decode_tokens::<Vec<u32>>(vec![BinToken::U64(0)]), Ok(Vec::new()));
        assert!(decode_tokens::<Vec<u32>>(vec![BinToken::U32(1)]).is_err());
        assert!(encode_tokens(&vec![1u32], false, Some(0)).is_err());
        assert!(encode_tokens(&vec![1u32], false, Some(1)).is_err());

        let tup_tokens = encode_tokens(&(1u16, 2u32), false, None);
        assert_eq!(tup_tokens, Ok(vec![BinToken::U16(1), BinToken::U32(2)]));
        assert_eq!(
            decode_tokens::<(u16, u32)>(vec![BinToken::U16(1), BinToken::U32(2)]),
            Ok((1, 2))
        );
        assert!(encode_tokens(&(1u16, 2u32), false, Some(0)).is_err());
        assert!(encode_tokens(&(1u16, 2u32), false, Some(1)).is_err());
    }

    #[test]
    fn rejects_ignored_any_and_unsupported_types_and_exercises_variants() {
        assert!(decode_tokens::<serde::de::IgnoredAny>(vec![BinToken::U32(0)]).is_err());
        assert!(decode_tokens::<bool>(vec![BinToken::U32(0)]).is_err());
        assert!(decode_tokens::<i8>(vec![BinToken::U32(0)]).is_err());
        assert!(decode_tokens::<i16>(vec![BinToken::U32(0)]).is_err());
        assert!(decode_tokens::<i32>(vec![BinToken::U32(0)]).is_err());
        assert!(decode_tokens::<i64>(vec![BinToken::U32(0)]).is_err());
        assert!(decode_tokens::<u8>(vec![BinToken::U32(0)]).is_err());
        assert!(decode_tokens::<f32>(vec![BinToken::U32(0)]).is_err());
        assert!(decode_tokens::<f64>(vec![BinToken::U32(0)]).is_err());
        assert!(decode_tokens::<char>(vec![BinToken::U32(0)]).is_err());
        assert!(decode_tokens::<Option<u32>>(vec![BinToken::U32(0)]).is_err());
        assert!(decode_tokens::<()>(vec![BinToken::U32(0)]).is_err());
        assert!(
            decode_tokens::<alloc::collections::BTreeMap<u32, u32>>(vec![BinToken::U32(0)])
                .is_err()
        );

        let mut out = Vec::new();
        let mut step = 0usize;
        let mut ser = TokenSerializer {
            out: &mut out,
            human_readable: false,
            fail_at: None,
            step: &mut step,
        };
        assert!((&mut ser).serialize_bool(true).is_err());
        assert!((&mut ser).serialize_i8(0).is_err());
        assert!((&mut ser).serialize_i16(0).is_err());
        assert!((&mut ser).serialize_i32(0).is_err());
        assert!((&mut ser).serialize_i64(0).is_err());
        assert!((&mut ser).serialize_u8(0).is_err());
        assert!((&mut ser).serialize_f32(0.0).is_err());
        assert!((&mut ser).serialize_f64(0.0).is_err());
        assert!((&mut ser).serialize_char('a').is_err());
        assert!((&mut ser).serialize_bytes(b"a").is_err());
        assert!((&mut ser).serialize_none().is_err());
        assert!((&mut ser).serialize_some(&1u32).is_err());
        assert!((&mut ser).serialize_unit().is_err());
        assert!((&mut ser).serialize_unit_struct("U").is_err());
        assert!((&mut ser).serialize_unit_variant("E", 0, "A").is_err());
        assert!((&mut ser).serialize_tuple_struct("TS", 1).is_err());
        assert!((&mut ser).serialize_seq(None).is_err());

        let tv = (&mut ser).serialize_tuple_variant("E", 0, "A", 1);
        assert!(
            tv.and_then(|mut s| {
                let first = serde::ser::SerializeTupleVariant::serialize_field(&mut s, &1u32);
                assert!(first.is_ok());
                serde::ser::SerializeTupleVariant::end(s)
            })
            .is_ok()
        );
        let sv = (&mut ser).serialize_struct_variant("E", 1, "B", 1);
        assert!(
            sv.and_then(|mut s| {
                let first = serde::ser::SerializeStructVariant::serialize_field(&mut s, "x", &2u32);
                assert!(first.is_ok());
                serde::ser::SerializeStructVariant::end(s)
            })
            .is_ok()
        );
        ser.fail_at = Some(*ser.step);
        assert!((&mut ser).serialize_tuple_variant("E", 0, "A", 1).is_err());
        ser.fail_at = Some(*ser.step);
        assert!((&mut ser).serialize_struct_variant("E", 1, "B", 1).is_err());
        ser.fail_at = Some(*ser.step + 1);
        assert!(
            (&mut ser)
                .serialize_tuple_variant("E", 0, "A", 1)
                .and_then(|mut s| serde::ser::SerializeTupleVariant::serialize_field(&mut s, &1u32))
                .is_err()
        );
        ser.fail_at = Some(*ser.step + 1);
        assert!(
            (&mut ser)
                .serialize_struct_variant("E", 1, "B", 1)
                .and_then(|mut s| {
                    serde::ser::SerializeStructVariant::serialize_field(&mut s, "x", &1u32)
                })
                .is_err()
        );

        assert!((&mut ser).serialize_newtype_struct("NT", &42u32).is_ok());
    }

    #[test]
    fn exercises_enum_variant_and_error_deserialization_paths() {
        let mut de_nt = ArityBinaryDeserializer {
            tokens: vec![BinToken::U32(42)],
            pos: 0,
            human_readable: false,
        };
        assert_eq!((&mut de_nt).deserialize_newtype_struct("NT", OneElemVisitor), Ok(42));
        let mut de_err = ArityBinaryDeserializer {
            tokens: vec![BinToken::U32(0)],
            pos: 0,
            human_readable: false,
        };
        assert!((&mut de_err).deserialize_unit_struct("U", serde::de::IgnoredAny).is_err());
        assert!((&mut de_err).deserialize_tuple_struct("TS", 2, serde::de::IgnoredAny).is_err());
        assert!((&mut de_err).deserialize_bytes(serde::de::IgnoredAny).is_err());
        assert!((&mut de_err).deserialize_byte_buf(serde::de::IgnoredAny).is_err());
        let mut de_unit_v =
            ArityBinaryDeserializer { tokens: vec![], pos: 0, human_readable: false };
        assert!(BinaryEnumAccess { de: &mut de_unit_v }.unit_variant().is_err());
        let mut de_tup_v = ArityBinaryDeserializer {
            tokens: vec![BinToken::U32(7)],
            pos: 0,
            human_readable: false,
        };
        assert_eq!(BinaryEnumAccess { de: &mut de_tup_v }.tuple_variant(1, OneElemVisitor), Ok(7));
        let mut de_tup_err = ArityBinaryDeserializer {
            tokens: vec![BinToken::U16(7)],
            pos: 0,
            human_readable: false,
        };
        assert!(BinaryEnumAccess { de: &mut de_tup_err }.tuple_variant(1, OneElemVisitor).is_err());
        let mut de_tup_empty =
            ArityBinaryDeserializer { tokens: vec![], pos: 0, human_readable: false };
        assert!(
            BinaryEnumAccess { de: &mut de_tup_empty }.tuple_variant(0, OneElemVisitor).is_err()
        );
        let mut de_struct_v = ArityBinaryDeserializer {
            tokens: vec![BinToken::U32(9)],
            pos: 0,
            human_readable: false,
        };
        assert_eq!(
            BinaryEnumAccess { de: &mut de_struct_v }.struct_variant(&["x"], OneElemVisitor),
            Ok(9)
        );
        let mut de_id = ArityBinaryDeserializer {
            tokens: vec![
                BinToken::U32(0),
                BinToken::Str(String::from("k")),
                BinToken::U16(1),
                BinToken::U64(9),
                BinToken::NotEnum,
            ],
            pos: 0,
            human_readable: false,
        };
        for _ in 0..5 {
            assert!((&mut de_id).deserialize_identifier(serde::de::IgnoredAny).is_ok());
        }
        assert!((&mut de_id).deserialize_identifier(serde::de::IgnoredAny).is_err());
        let mut de_str = ArityBinaryDeserializer {
            tokens: vec![BinToken::U32(0), BinToken::Str(String::from("hi"))],
            pos: 0,
            human_readable: false,
        };
        assert!((&mut de_str).deserialize_str(serde::de::IgnoredAny).is_err());
        assert!((&mut de_str).deserialize_str(serde::de::IgnoredAny).is_ok());
        assert!((&mut de_str).deserialize_str(serde::de::IgnoredAny).is_err());
    }
}
