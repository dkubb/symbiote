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
    assert_eq!(
        decode_tokens::<Vec<u32>>(vec![BinToken::U64(1u64 << 32)]),
        Err(CodecError(String::from("seq length overflow: 4294967296")))
    );
    assert!(decode_tokens::<Vec<u32>>(vec![BinToken::U32(1)]).is_err());
    assert!(encode_tokens(&vec![1u32], false, Some(0)).is_err());
    assert!(encode_tokens(&vec![1u32], false, Some(1)).is_err());

    let tup_tokens = encode_tokens(&(1u16, 2u32), false, None);
    assert_eq!(tup_tokens, Ok(vec![BinToken::U16(1), BinToken::U32(2)]));
    assert_eq!(decode_tokens::<(u16, u32)>(vec![BinToken::U16(1), BinToken::U32(2)]), Ok((1, 2)));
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
        decode_tokens::<alloc::collections::BTreeMap<u32, u32>>(vec![BinToken::U32(0)]).is_err()
    );

    let mut out = Vec::new();
    let mut step = 0usize;
    let mut ser =
        TokenSerializer { out: &mut out, human_readable: false, fail_at: None, step: &mut step };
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
    let mut de_nt =
        ArityBinaryDeserializer { tokens: vec![BinToken::U32(42)], pos: 0, human_readable: false };
    assert_eq!((&mut de_nt).deserialize_newtype_struct("NT", OneElemVisitor), Ok(42));
    let mut de_err =
        ArityBinaryDeserializer { tokens: vec![BinToken::U32(0)], pos: 0, human_readable: false };
    assert!((&mut de_err).deserialize_unit_struct("U", serde::de::IgnoredAny).is_err());
    assert!((&mut de_err).deserialize_tuple_struct("TS", 2, serde::de::IgnoredAny).is_err());
    assert!((&mut de_err).deserialize_bytes(serde::de::IgnoredAny).is_err());
    assert!((&mut de_err).deserialize_byte_buf(serde::de::IgnoredAny).is_err());
    let mut de_unit_v = ArityBinaryDeserializer { tokens: vec![], pos: 0, human_readable: false };
    assert!(BinaryEnumAccess { de: &mut de_unit_v }.unit_variant().is_err());
    let mut de_tup_v =
        ArityBinaryDeserializer { tokens: vec![BinToken::U32(7)], pos: 0, human_readable: false };
    assert_eq!(BinaryEnumAccess { de: &mut de_tup_v }.tuple_variant(1, OneElemVisitor), Ok(7));
    let mut de_tup_err =
        ArityBinaryDeserializer { tokens: vec![BinToken::U16(7)], pos: 0, human_readable: false };
    assert!(BinaryEnumAccess { de: &mut de_tup_err }.tuple_variant(1, OneElemVisitor).is_err());
    let mut de_tup_empty =
        ArityBinaryDeserializer { tokens: vec![], pos: 0, human_readable: false };
    assert!(BinaryEnumAccess { de: &mut de_tup_empty }.tuple_variant(0, OneElemVisitor).is_err());
    let mut de_struct_v =
        ArityBinaryDeserializer { tokens: vec![BinToken::U32(9)], pos: 0, human_readable: false };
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
